// SPDX-License-Identifier: AGPL-3.0-only
//! The reconcile loop: one router at a time leads,
//! through the record `leader/reconcile`, taken when absent or expired or when this
//! router's build is newer than the holder's, and renewed every 10 seconds. Every 30
//! seconds the leader runs one pass of fifteen steps, each safe to repeat, and then, with
//! a WorkOS API key, the identity provider's event sync. When the launcher cannot be
//! reached, the steps that need it are skipped.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream;
use knoggin_core::StoreId;
use knoggin_core::snapshot::HOUR_MS;
use knoggin_http::edge::EdgeState;
use knoggin_http::edge::snapshots::drive_waiting_restores;
use knoggin_http::error::Code;
use knoggin_state::erase::maintenance_store_ids;
use knoggin_state::record::{
    CleanupReason, Container, ContainerState, FullCopyResult, Leader, Lease, LeaseState,
    ParkReason, Slot, StopReason,
};
use knoggin_state::{Cond, StateError, Versioned};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::launcher::{BuildInfo, ContainerInfo};
use crate::lease::{
    Caller, Fleet, STORE_CALL_UNANSWERED, SYSTEM_JOB_BUSY, SYSTEM_JOBS, StoreCallFailed, peer_of,
    reason_str, runs,
};
use crate::link::api::{ContainerPhase, Counters, StoreCallState, StoreVerb};
use crate::provider_events::ProviderEvents;
use crate::rollout::batch;
use crate::storage::names;

/// How often a router tries to take or renew leadership.
pub const RENEW_EVERY: Duration = Duration::from_secs(10);
/// How long leadership lasts without renewal.
pub const LEADER_MS: i64 = 30_000;
/// How often the leader runs a pass.
pub const PASS_EVERY: Duration = Duration::from_secs(30);

const CLAIM_MS: i64 = 60_000;
const PARK_REQUEST_MS: i64 = 2 * 3_600_000;
const GONE_KEEP_MS: i64 = 3_600_000;
const STATUS_LIMIT: Duration = Duration::from_secs(5);
/// How often step 14 looks for hand-overs that removals left undone.
const REPAIR_EVERY_MS: i64 = 3_600_000;

/// What one pass read at its start.
#[derive(Debug, Default)]
pub(crate) struct Pass {
    /// What the launcher runs; `None` when it cannot be reached.
    pub(crate) listed: Option<Vec<ContainerInfo>>,
    /// Every container record.
    pub(crate) records: Vec<Versioned<Container>>,
    /// Every lease that is not parked.
    pub(crate) active: Vec<(Slot, Versioned<Lease>)>,
}

impl Pass {
    pub(crate) fn record(&self, id: Uuid) -> Option<&Versioned<Container>> {
        self.records.iter().find(|c| c.value.id == id)
    }

    pub(crate) fn by_handle(&self, handle: &str) -> Option<&Versioned<Container>> {
        self.records
            .iter()
            .find(|c| c.value.handle.as_deref() == Some(handle))
    }

    /// The launcher's facts of a record: by its handle, or without one by its ID tag.
    fn info(&self, c: &Container) -> Option<&ContainerInfo> {
        let listed = self.listed.as_ref()?;
        match &c.handle {
            Some(h) => listed.iter().find(|i| i.handle.0 == *h),
            None => listed.iter().find(|i| i.container_id == Some(c.id)),
        }
    }
}

/// What the leader keeps in memory between passes. A new leader starts afresh.
#[derive(Debug, Default)]
pub struct Reconciler {
    /// Passes in a row whose list did not show a record's container.
    unseen: HashMap<Uuid, u32>,
    /// The counters step of the last pass, if it still runs.
    counters: Option<JoinHandle<()>>,
    /// When step 14 last looked for undone hand-overs.
    repaired_ms: Option<i64>,
    full_copy_scan_ms: Option<i64>,
    full_copy_jobs_ms: Option<i64>,
}

impl Drop for Reconciler {
    fn drop(&mut self) {
        if let Some(h) = self.counters.take() {
            h.abort();
        }
    }
}

/// How often the leader looks for restores that still wait.
const RESTORES_EVERY: Duration = Duration::from_secs(5 * 60);

fn clear_full_copy_gauge() {
    metrics::gauge!("knoggin_forget_cleanup_overdue").set(0.0);
}

/// Runs the loop until `stop` resolves. Leadership is renewed every 10 seconds also while
/// a pass runs; a pass ends at once when a renewal fails (another router may lead from
/// then on) or when `stop` resolves. `events` is the identity provider's event sync, the
/// last step of each pass. With `restores`, the edge of the router, the leader drives the
/// open of restores that still wait every 5 minutes, after the pass
/// (`drive_waiting_restores`): their router may have stopped.
pub async fn run(
    fleet: Arc<Fleet>,
    events: Option<Arc<ProviderEvents>>,
    restores: Option<EdgeState>,
    stop: impl Future<Output = ()>,
) {
    let mut stop = std::pin::pin!(stop);
    let mut state = Reconciler::default();
    let mut last_pass: Option<Instant> = None;
    let mut last_restores: Option<Instant> = None;
    let mut tick = tokio::time::interval(RENEW_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            () = &mut stop => { clear_full_copy_gauge(); return; },
        }
        if !leads(&fleet).await {
            if last_pass.is_some() {
                clear_full_copy_gauge();
            }
            state = Reconciler::default();
            last_pass = None;
            continue;
        }
        if last_pass.is_some_and(|t| t.elapsed() < PASS_EVERY) {
            continue;
        }
        last_pass = Some(Instant::now());
        let started = std::time::Instant::now();
        let mut lost = false;
        let restores = restores
            .as_ref()
            .filter(|_| last_restores.is_none_or(|t| t.elapsed() >= RESTORES_EVERY));
        if restores.is_some() {
            last_restores = Some(Instant::now());
        }
        {
            let pass = async {
                let result = fleet.pass(&mut state).await;
                if let Some(events) = &events {
                    events.pass().await;
                }
                if let Some(edge) = restores {
                    drive_waiting_restores(edge).await;
                }
                result
            };
            tokio::pin!(pass);
            loop {
                tokio::select! {
                    result = &mut pass => {
                        if let Err(e) = result {
                            tracing::warn!(kind = "reconcile", error = %e, "a reconcile pass stopped early");
                        }
                        break;
                    }
                    _ = tick.tick() => {
                        if !leads(&fleet).await {
                            tracing::warn!(kind = "leader", "leadership was lost during a pass; the pass stops");
                            lost = true;
                            break;
                        }
                    }
                    () = &mut stop => { clear_full_copy_gauge(); return; },
                }
            }
        }
        metrics::histogram!("knoggin_reconcile_seconds").record(started.elapsed().as_secs_f64());
        if lost {
            clear_full_copy_gauge();
            state = Reconciler::default();
            last_pass = None;
        }
    }
}

/// Takes or renews the reconcile lease; a failure to check counts as not leading.
async fn leads(fleet: &Fleet) -> bool {
    match fleet.take_leadership().await {
        Ok(lead) => lead,
        Err(e) => {
            tracing::warn!(kind = "leader", error = %e, "leadership could not be checked");
            false
        }
    }
}

impl Fleet {
    /// Takes or renews the reconcile lease; whether this router leads now.
    pub async fn take_leadership(&self) -> Result<bool, StateError> {
        let me = Leader {
            router_id: self.config.router_id.to_string(),
            build: self.config.build.version.clone(),
            until_ms: self.now() + LEADER_MS,
        };
        let cond = match self.meta.leader().await? {
            None => Cond::Absent,
            Some(l) if l.value.router_id == me.router_id => l.cond(),
            Some(l)
                if self
                    .config
                    .build
                    .is_newer_than(&BuildInfo::new(l.value.build.clone())) =>
            {
                l.cond()
            }
            Some(_) => return Ok(false),
        };
        match self.meta.put_leader(&me, cond).await {
            Ok(()) => Ok(true),
            Err(StateError::Conflict) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Reads what a pass works on.
    async fn read_pass(&self) -> Result<Pass, StateError> {
        let listed = match self.launcher.list().await {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!(kind = "launcher", error = %e, "the launcher cannot be reached; its steps are skipped");
                None
            }
        };
        let records = self.containers.list().await?;
        let mut active = Vec::new();
        let mut after = None;
        loop {
            let page = self.leases.list_active(100, after).await?;
            for &slot in &page {
                if let Some(l) = self.leases.get(slot).await? {
                    active.push((slot, l));
                }
            }
            match page.last() {
                Some(last) if page.len() == 100 => after = Some(*last),
                _ => break,
            }
        }
        Ok(Pass {
            listed,
            records,
            active,
        })
    }

    /// One pass of the loop, in order: (1) list; (2) records whose container does not
    /// run; (3) strays; (4) stuck starts; (5) stuck claims; (6) leases without a
    /// container; (7) park requests; (8) lifetime; (9) draining hosts; (10) rollout;
    /// (11) the pool; (12) counters; (13) cleanup; (14) once an hour, the shared apps of
    /// removed people that were not handed on; (15) forget clean-up status and full-copy jobs.
    pub async fn pass(self: &Arc<Self>, state: &mut Reconciler) -> Result<(), StateError> {
        // 1. List.
        let pass = self.read_pass().await?;
        let up = pass.listed.is_some();
        let now = self.now();
        for state_name in [
            ContainerState::Starting,
            ContainerState::Ready,
            ContainerState::Claimed,
        ] {
            let n = pass
                .records
                .iter()
                .filter(|c| c.value.state == state_name)
                .count();
            metrics::gauge!("knoggin_containers", "state" => state_label(state_name)).set(n as f64);
        }
        if up {
            self.gone_containers(&pass, state).await;
            self.strays(&pass).await;
            // 4. Stuck starts. One the launcher has not listed twice in a row has ended (a
            // router that died before `launch` leaves such a record on ECS).
            let start_ms = i64::try_from(self.config.containers.start_seconds.saturating_mul(1000))
                .unwrap_or(i64::MAX);
            for c in &pass.records {
                if c.value.state == ContainerState::Starting && now - c.value.started_ms > start_ms
                {
                    let unseen = state.unseen.get(&c.value.id).is_some_and(|n| *n >= 2);
                    self.gone_as(
                        c.value.id,
                        Some(StopReason::LaunchFailed),
                        Caller::Reconcile { unseen },
                    )
                    .await;
                }
            }
            self.stuck_claims(&pass).await;
        }
        self.leases_without_container(&pass).await;
        self.park_requests(&pass, up).await;
        if up {
            if let Err(e) = self.lifetime(&pass).await {
                step_failed("lifetime", &e);
            }
            if let Err(e) = self.draining(&pass).await {
                step_failed("draining", &e);
            }
        }
        let view = self.rollout_steps(&pass, up).await.unwrap_or_else(|e| {
            step_failed("rollout", &e);
            crate::rollout::RolloutView::default()
        });
        if up
            && let Some(claim) = view.claim
            && let Err(e) = self.pool(&pass, &claim, view.slowly).await
        {
            step_failed("pool", &e);
        }
        // 12. Counters, beside the others.
        if state.counters.as_ref().is_none_or(JoinHandle::is_finished) {
            let fleet = self.clone();
            let claimed: Vec<Container> = pass
                .records
                .iter()
                .filter(|c| c.value.state == ContainerState::Claimed)
                .map(|c| c.value.clone())
                .collect();
            state.counters = Some(tokio::spawn(async move { fleet.counters(claimed).await }));
        }
        // 13. Cleanup.
        for c in &pass.records {
            if c.value.state == ContainerState::Gone
                && c.value.gone_ms.is_some_and(|t| now - t > GONE_KEEP_MS)
                && let Err(e) = self.containers.delete(c.value.id, c.cond()).await
                && !matches!(e, StateError::Conflict)
            {
                tracing::warn!(kind = "cleanup", error = %e, "a gone record was not deleted");
            }
        }
        // 14. Hand-overs that a removal left undone, which a key or a person in the app
        // would otherwise finish only when they next use it.
        if state.repaired_ms.is_none_or(|t| now - t >= REPAIR_EVERY_MS) {
            state.repaired_ms = Some(now);
            match knoggin_state::removal::repair_all(&self.removal, now).await {
                Ok(done) => {
                    if done.people > 0 {
                        tracing::info!(
                            kind = "hand_over_repaired",
                            people = done.people,
                            "shared apps of removed people were handed on"
                        );
                    }
                    if done.failed > 0 {
                        let e = format!("{} removed people were not handed on", done.failed);
                        step_failed("hand_over", &StateError::Unavailable(e));
                    }
                }
                Err(e) => step_failed("hand_over", &e),
            }
        }
        if self.config.maintenance.enabled()
            && state
                .full_copy_scan_ms
                .is_none_or(|t| now.saturating_sub(t) >= 30_000)
        {
            match self.full_copy_pass(state, up, now).await {
                Ok(()) => state.full_copy_scan_ms = Some(now),
                Err(e) => step_failed("full_copy", &e),
            }
        }
        Ok(())
    }

    async fn full_copy_pass(
        self: &Arc<Self>,
        state: &mut Reconciler,
        launcher_up: bool,
        now: i64,
    ) -> Result<(), StateError> {
        let due = launcher_up
            && state
                .full_copy_jobs_ms
                .is_none_or(|t| now.saturating_sub(t) >= HOUR_MS);
        if let Err(e) = self.reap_system_jobs().await {
            step_failed("system_jobs", &e);
        }
        let mut overdue = 0;
        let mut jobs = Vec::new();
        for id in maintenance_store_ids(&*self.db).await? {
            let target = match self.stores.get(id).await {
                Ok(Some(target)) if target.value.deleted_at_ms.is_none() => target.value,
                Ok(_) => continue,
                Err(e) => {
                    step_failed("full_copy_record", &e);
                    continue;
                }
            };
            let cleanup = match self.stores.snapshot_cleanup(&target).await {
                Ok(cleanup) => cleanup,
                Err(e) => {
                    step_failed("full_copy_record", &e);
                    continue;
                }
            };
            let manual = cleanup
                .full_copy
                .map(|copy| copy.request)
                .filter(|r| r.result.is_none());
            let automatic = due && target.rebase.is_some_and(|r| r.job_due(now));
            let late = target.rebase.filter(|r| r.overdue(now));
            if late.is_none() && manual.is_none() && !automatic {
                continue;
            }
            let (live, locked) = match self.observe_store(&target, false).await {
                Ok(observation) => observation.context(id),
                Err(e) => {
                    step_failed("full_copy_status", &e);
                    (true, false)
                }
            };
            if let Some(late) = late {
                overdue += 1;
                if cleanup
                    .notice(&target)
                    .and_then(|note| note.alerted_ms)
                    .is_none_or(|t| now.saturating_sub(t) >= HOUR_MS)
                {
                    let outcome = self
                        .stores
                        .update_current_cleanup(id, |r, cleanup| {
                            let waiting = cleanup
                                .wait(r)
                                .filter(|w| w.overdue(now))
                                .filter(|w| {
                                    r.deleted_at_ms.is_none()
                                        && target.forget_epoch == r.forget_epoch
                                        && late.since_ms == w.since_ms
                                        && target.holder == r.holder
                                        && target.slot() == r.slot()
                                })
                                .filter(|_| {
                                    cleanup
                                        .notice(r)
                                        .and_then(|n| n.alerted_ms)
                                        .is_none_or(|t| now.saturating_sub(t) >= HOUR_MS)
                                });
                            if let Some(wait) = waiting {
                                cleanup.notice_mut(r.forget_epoch, wait.since_ms).alerted_ms =
                                    Some(now);
                            }
                            Ok(waiting.map(|w| w.cleanup_reason(live, locked)))
                        })
                        .await;
                    match outcome {
                        Ok(Some(Some(reason))) => tracing::error!(kind = "forget_cleanup_overdue",
                            store_id = %id, reason = reason.as_str(), "clean-up after a forget is delayed"),
                        Ok(_) => {}
                        Err(e) => step_failed("full_copy_alert", &e),
                    }
                }
            }
            if (manual.is_some() && (launcher_up || live)) || (automatic && !live) {
                jobs.push((id, manual.map(|r| r.id), automatic));
            }
        }
        metrics::gauge!("knoggin_forget_cleanup_overdue").set(overdue as f64);
        if due {
            state.full_copy_jobs_ms = Some(now);
        }
        stream::iter(jobs)
            .for_each_concurrent(SYSTEM_JOBS, |(id, request, automatic)| async move {
                if let Err(e) = self.full_copy(id, request, automatic).await {
                    step_failed("full_copy", &e);
                }
            })
            .await;
        Ok(())
    }

    async fn full_copy(
        self: &Arc<Self>,
        id: StoreId,
        request: Option<Uuid>,
        automatic: bool,
    ) -> Result<(), StateError> {
        let Some(found) = self.stores.get(id).await? else {
            return Ok(());
        };
        let r = found.value;
        let now = self.now();
        if r.deleted_at_ms.is_some() {
            return Ok(());
        }
        let cleanup = self.stores.snapshot_cleanup(&r).await?;
        let manual = request.is_some_and(|id| {
            cleanup
                .full_copy
                .is_some_and(|p| p.request.id == id && p.request.result.is_none())
        });
        if !manual {
            if !automatic || !r.rebase.is_some_and(|w| w.job_due(now)) {
                return Ok(());
            }
            if self.observe_store(&r, false).await?.context(id).0 {
                return Ok(());
            }
        }
        let request = request.filter(|_| manual);
        let failure = match self
            .system_store_call(
                r.slot(),
                r.user_id,
                id,
                StoreVerb::Compact,
                request,
                !manual,
            )
            .await
        {
            Ok(answer) if answer.state == StoreCallState::Locked => {
                Some(CleanupReason::StoreLocked)
            }
            Ok(_) if manual => None,
            Ok(_) => Some(CleanupReason::Unknown),
            Err(StoreCallFailed::Refused(e))
                if matches!(e.reason, Some(SYSTEM_JOB_BUSY | STORE_CALL_UNANSWERED)) =>
            {
                return Ok(());
            }
            Err(StoreCallFailed::Refused(e))
                if e.reason == Some(crate::broker::api::UPLOAD_BUDGET) =>
            {
                Some(CleanupReason::UploadBudget)
            }
            Err(StoreCallFailed::Refused(e)) if e.code == Code::StoreLocked => {
                Some(CleanupReason::StoreLocked)
            }
            Err(StoreCallFailed::Refused(e)) if e.code == Code::Unavailable && manual => None,
            Err(StoreCallFailed::Refused(e)) if e.code == Code::Unavailable => {
                Some(CleanupReason::StorageUnavailable)
            }
            _ => Some(CleanupReason::Unknown),
        };
        let now = self.now();
        let outcome = self
            .stores
            .update_current_cleanup(id, |current, cleanup| {
                if current.deleted_at_ms.is_some() || current.slot() != r.slot() {
                    return Ok("skipped");
                }
                let same_wait = current
                    .rebase
                    .zip(r.rebase)
                    .is_some_and(|(a, b)| a.since_ms == b.since_ms)
                    && current.forget_epoch == r.forget_epoch;
                if let Some(reason) = failure
                    && same_wait
                    && let Some(wait) = cleanup.wait(current)
                {
                    let notice = cleanup.notice_mut(current.forget_epoch, wait.since_ms);
                    let reason = if reason == CleanupReason::Unknown {
                        wait.reason.unwrap_or(reason)
                    } else {
                        reason
                    };
                    notice.reason = Some(reason);
                    if let Some(current_wait) = current.rebase.as_mut() {
                        current_wait.back_off(now, reason);
                    }
                }
                if let Some(p) = cleanup
                    .full_copy
                    .as_mut()
                    .filter(|p| request == Some(p.request.id))
                {
                    // Only the broker proof can succeed an explicit request. An older
                    // worker can answer Open without making a full copy.
                    if p.request.result.is_none()
                        && let Some(reason) = failure
                    {
                        p.finish(FullCopyResult::Failed(reason), now);
                    }
                    return Ok(match p.request.result {
                        Some(FullCopyResult::Done {
                            committed: Some(_),
                            verified: true,
                        }) => "done",
                        Some(_) => "failed",
                        None => "pending",
                    });
                }
                Ok(if same_wait { "failed" } else { "done" })
            })
            .await?
            .unwrap_or("skipped");
        metrics::counter!("knoggin_full_copy_jobs_total", "outcome" => outcome).increment(1);
        Ok(())
    }

    /// "Mark gone" from the loop, which logs what it could not finish.
    async fn gone(&self, id: Uuid, reason: Option<StopReason>) {
        self.gone_as(id, reason, Caller::Reconcile { unseen: false })
            .await;
    }

    async fn gone_as(&self, id: Uuid, reason: Option<StopReason>, caller: Caller) {
        if let Err(e) = self.mark_gone(id, reason, caller).await {
            tracing::warn!(kind = "mark_gone", container_id = %id, error = %e, "mark gone did not finish; the next pass tries again");
        }
    }

    /// Step 2: records `ready` or `claimed` whose container does not run. The passes that
    /// missed a record are counted for `starting` records too, which step 4 ends.
    async fn gone_containers(&self, pass: &Pass, state: &mut Reconciler) {
        let mut seen = HashSet::new();
        for c in &pass.records {
            if c.value.state == ContainerState::Gone {
                continue;
            }
            seen.insert(c.value.id);
            if c.value.state == ContainerState::Starting {
                if pass.info(&c.value).is_some() {
                    state.unseen.remove(&c.value.id);
                } else {
                    *state.unseen.entry(c.value.id).or_insert(0) += 1;
                }
                continue;
            }
            match pass.info(&c.value) {
                Some(i) if runs(i) => {
                    state.unseen.remove(&c.value.id);
                }
                Some(_) => self.gone(c.value.id, None).await,
                None => {
                    let n = state.unseen.entry(c.value.id).or_insert(0);
                    *n += 1;
                    let unseen = *n >= 2;
                    self.gone_as(c.value.id, None, Caller::Reconcile { unseen })
                        .await;
                }
            }
        }
        state.unseen.retain(|id, _| seen.contains(id));
    }

    /// Step 3: strays, claimed containers that no lease names, and stops asked for again.
    async fn strays(&self, pass: &Pass) {
        let Some(listed) = &pass.listed else {
            return;
        };
        for i in listed.iter().filter(|i| runs(i)) {
            match pass.by_handle(&i.handle.0) {
                None => {
                    let launching =
                        i.container_id
                            .and_then(|id| pass.record(id))
                            .is_some_and(|c| {
                                c.value.state == ContainerState::Starting
                                    && c.value.handle.is_none()
                            });
                    if !launching {
                        self.stop_stray(&i.handle).await;
                    }
                }
                Some(c) if i.container_id.is_some_and(|t| t != c.value.id) => {
                    tracing::error!(kind = "stray", container_id = %c.value.id, "a running container's tag names another record than its handle's; left alone");
                }
                Some(c) if c.value.state == ContainerState::Gone => {
                    self.stop_stray(&i.handle).await
                }
                Some(c) => {
                    if let Some(r) = c.value.stop_reason()
                        && let Err(e) = self.launcher.stop(&i.handle, reason_str(r)).await
                    {
                        tracing::warn!(kind = "stop", error = %e, "a stop asked for again failed");
                    }
                }
            }
        }
        for c in &pass.records {
            if c.value.state != ContainerState::Claimed {
                continue;
            }
            let Some(slot) = c.value.slot else {
                self.gone(c.value.id, Some(StopReason::Stray)).await;
                continue;
            };
            let names_it = pass
                .active
                .iter()
                .find(|(u, _)| *u == slot)
                .is_some_and(|(_, l)| l.value.container_id == Some(c.value.id));
            if !names_it {
                // The pass's lease list may be older than the record: read again.
                let current = self.leases.get(slot).await.ok().flatten();
                if current.is_some_and(|l| {
                    l.value.container_id == Some(c.value.id) && l.value.state != LeaseState::Parked
                }) {
                    continue;
                }
                self.gone(c.value.id, Some(StopReason::Stray)).await;
            }
        }
    }

    /// Step 5: leases `claiming` for more than 60 seconds.
    async fn stuck_claims(&self, pass: &Pass) {
        let now = self.now();
        for (slot, lease) in &pass.active {
            let l = &lease.value;
            if l.state != LeaseState::Claiming || now - l.state_since_ms <= CLAIM_MS {
                continue;
            }
            let Some(id) = l.container_id else {
                continue;
            };
            let record = pass.record(id);
            let answer = match peer_of(l.address.as_deref(), l.cert_sha256.as_deref()) {
                Some(peer) => self.status(id, peer, None, STATUS_LIMIT).await,
                None => None,
            };
            let claimed = answer.is_some_and(|a| {
                a.state == ContainerPhase::Claimed
                    && a.slot == Some(*slot)
                    && a.generation == Some(l.generation)
            });
            if claimed && record.is_some_and(|c| c.value.stop_reason().is_none()) {
                if let Err(e) = self.set_warm(*slot, id, l.generation).await {
                    tracing::warn!(kind = "stuck_claim", error = %e, "a stuck claim was not set warm");
                }
            } else {
                self.gone(id, Some(StopReason::ClaimFailed)).await;
            }
        }
    }

    /// Step 6: leases whose container record is `gone` or missing.
    async fn leases_without_container(&self, pass: &Pass) {
        for (slot, lease) in &pass.active {
            let missing = lease.value.container_id.is_none_or(|id| {
                pass.record(id)
                    .is_none_or(|c| c.value.state == ContainerState::Gone)
            });
            if !missing {
                continue;
            }
            let mut next = lease.value.clone();
            next.set_state(LeaseState::Parked, self.now());
            match self.leases.put(*slot, &next, lease.cond()).await {
                Ok(()) | Err(StateError::Conflict) => {}
                Err(e) => {
                    tracing::warn!(kind = "lease", error = %e, "a lease without a container stays")
                }
            }
        }
    }

    /// Step 7: park requests, and the 2-hour limit after the router's own bucket check.
    async fn park_requests(&self, pass: &Pass, up: bool) {
        let now = self.now();
        for (slot, lease) in &pass.active {
            let mut l = lease.value.clone();
            let Some(id) = l.container_id else {
                continue;
            };
            // A router that stopped between handing over the store and recording its
            // park may have left an active lease charged to the previous owner.
            if l.park_requested().is_none()
                && let Slot::Store(store) = *slot
                && let Some(charged) = pass.record(id).and_then(|c| c.value.charged_to)
            {
                match self.stores.claim_owner(store).await {
                    Ok(Some((owner, _))) if owner != charged => {
                        l.request_park(ParkReason::Moved, now);
                        match self.leases.put(*slot, &l, lease.cond()).await {
                            Ok(()) => {}
                            Err(StateError::Conflict) => continue,
                            Err(e) => {
                                tracing::warn!(kind = "lease", slot = %slot, error = %e, "a move's park could not be recorded");
                                continue;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(kind = "lease", slot = %slot, error = %e, "the app's owner could not be checked")
                    }
                }
            }
            let Some(reason) = l.park_requested() else {
                continue;
            };
            if reason == ParkReason::Moved && l.state == LeaseState::Claiming {
                continue;
            }
            if l.park_requested_ms()
                .is_some_and(|t| now - t >= PARK_REQUEST_MS)
            {
                if up && self.bucket_answers(*slot).await {
                    tracing::warn!(kind = "park_timeout", container_id = %id, "a container that did not park in 2 hours is stopped");
                    self.gone(id, Some(StopReason::ParkTimeout)).await;
                }
                continue;
            }
            if let Some(peer) = peer_of(l.address.as_deref(), l.cert_sha256.as_deref())
                && !self.park(id, peer, reason).await
            {
                tracing::debug!(kind = "park", container_id = %id, "a park call was not accepted");
            }
        }
    }

    /// Whether the router itself reaches the bucket: a listing of the snapshot folder of
    /// one of the slot's stores within 5 seconds.
    async fn bucket_answers(&self, slot: Slot) -> bool {
        let store = match slot {
            Slot::Store(store) => store,
            Slot::User(user) => {
                let Ok(stores) = self.stores.list(user).await else {
                    return false;
                };
                let Some(store) = stores.first() else {
                    return true;
                };
                store.value.id
            }
        };
        let prefix = names::snapshot_prefix(store);
        matches!(
            tokio::time::timeout(STATUS_LIMIT, self.storage.list(&prefix)).await,
            Ok(Ok(_))
        )
    }

    /// Step 8: lifetime and `retire_before_ms`.
    async fn lifetime(&self, pass: &Pass) -> Result<(), StateError> {
        let now = self.now();
        let retire_before = self
            .meta
            .rollout()
            .await?
            .and_then(|r| r.value.retire_before_ms);
        for c in &pass.records {
            let v = &c.value;
            match v.state {
                ContainerState::Claimed if now > v.retire_at_ms => {
                    if let Some(slot) = v.slot
                        && let Err(e) = self.request_park(slot, ParkReason::Lifetime).await
                    {
                        step_failed("lifetime", &e);
                    }
                }
                ContainerState::Ready if now > v.retire_at_ms => {
                    self.retire(c, StopReason::Lifetime).await;
                }
                ContainerState::Ready if retire_before.is_some_and(|t| v.started_ms < t) => {
                    self.retire(c, StopReason::Rollout).await;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn retire(&self, c: &Versioned<Container>, reason: StopReason) {
        if let Err(e) = self.retire_ready(c, reason).await {
            tracing::debug!(kind = "retire", error = %e, "a pool container was claimed or changed first");
        }
    }

    /// Step 9: containers on draining hosts.
    async fn draining(&self, pass: &Pass) -> Result<(), StateError> {
        let Some(listed) = &pass.listed else {
            return Ok(());
        };
        let hosts: HashSet<&str> = listed
            .iter()
            .filter(|i| i.draining)
            .filter_map(|i| i.host.as_deref())
            .collect();
        metrics::gauge!("knoggin_hosts_draining").set(hosts.len() as f64);
        let mut budget = batch(pass.active.len());
        for c in &pass.records {
            let draining = pass.info(&c.value).is_some_and(|i| i.draining);
            if !draining {
                continue;
            }
            match c.value.state {
                ContainerState::Ready => self.retire(c, StopReason::Drain).await,
                ContainerState::Claimed if budget > 0 => {
                    if let Some(slot) = c.value.slot {
                        let asked = pass
                            .active
                            .iter()
                            .any(|(u, l)| *u == slot && l.value.park_requested().is_some());
                        if !asked {
                            match self.request_park(slot, ParkReason::Drain).await {
                                Ok(()) => budget -= 1,
                                Err(e) => step_failed("draining", &e),
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Step 11: launches up to the target (at most 10 per pass, never past
    /// `containers.max`), and retires ready containers of other builds or launch specs and
    /// beyond it. A rollout that changes only the launch spec (a task definition, or a
    /// pod's size, image or runtime) moves users like one that changes the build.
    async fn pool(
        self: &Arc<Self>,
        pass: &Pass,
        claim: &knoggin_state::record::BuildSpec,
        slowly: bool,
    ) -> Result<(), StateError> {
        let of_claim =
            |c: &&Versioned<Container>| c.value.build == claim.build && c.value.spec == claim.spec;
        let mut ready: Vec<&Versioned<Container>> = pass
            .records
            .iter()
            .filter(|c| c.value.state == ContainerState::Ready && c.value.stop_reason().is_none())
            .collect();
        for c in ready.iter().filter(|c| !of_claim(c)) {
            self.retire(c, StopReason::Rollout).await;
        }
        ready.retain(of_claim);
        let starting = pass
            .records
            .iter()
            .filter(|c| c.value.state == ContainerState::Starting && of_claim(c))
            .count();
        let target = self.config.containers.pool_target as usize;
        let have = ready.len() + starting;
        if have < target {
            let max = self.config.containers.max as usize;
            let live = pass
                .records
                .iter()
                .filter(|c| c.value.state != ContainerState::Gone)
                .count();
            let room = if max == 0 {
                usize::MAX
            } else {
                max.saturating_sub(live)
            };
            let n = (target - have).min(10).min(room);
            for _ in 0..n {
                let launched = if slowly {
                    self.launch_slowly(claim.clone()).await?
                } else {
                    self.launch(claim.clone()).await?
                };
                if !launched {
                    break;
                }
            }
        } else if ready.len() > target {
            ready.sort_by_key(|c| std::cmp::Reverse(c.value.started_ms));
            let surplus = ready.len() - target;
            for c in ready.into_iter().take(surplus) {
                self.retire(c, StopReason::Surplus).await;
            }
        }
        Ok(())
    }

    /// Step 12: the claimed containers' counters, 16 at a time.
    async fn counters(self: Arc<Self>, claimed: Vec<Container>) {
        let ids: HashSet<Uuid> = claimed.iter().map(|c| c.id).collect();
        let answers: Vec<_> = stream::iter(claimed)
            .map(|c| {
                let fleet = self.clone();
                async move {
                    let peer = peer_of(c.address.as_deref(), c.cert_sha256.as_deref())?;
                    let a = fleet.status(c.id, peer, None, STATUS_LIMIT).await?;
                    Some((c.id, a))
                }
            })
            .buffer_unordered(16)
            .collect()
            .await;
        let (mut open, mut queue) = (0u64, 0u64);
        let mut totals = Vec::new();
        for (id, a) in answers.into_iter().flatten() {
            open = open.saturating_add(a.stores.len() as u64);
            queue = a
                .stores
                .iter()
                .fold(queue, |q, s| q.saturating_add(s.pending_embeddings));
            totals.push((id, a.counters, a.snapshot_failures));
        }
        let mut reported = crate::lock(&self.reported);
        publish_totals(&mut reported, &ids, totals);
        metrics::gauge!("knoggin_container_open_stores").set(open as f64);
        metrics::gauge!("knoggin_container_embed_queue_depth").set(queue as f64);
    }
}

/// Per container, the counters and snapshot failures it last reported.
pub(crate) type Reported = HashMap<Uuid, (Counters, u64)>;

/// Adds to the router's counters what each container did since its last report, so they
/// only go up and keep the work of containers that have ended. A container's first
/// report, or one in which a total went down, counts from zero. Containers no longer
/// claimed are forgotten.
fn publish_totals(
    reported: &mut Reported,
    claimed: &HashSet<Uuid>,
    totals: Vec<(Uuid, Counters, u64)>,
) {
    let (mut grew, mut failed) = (Counters::default(), 0u64);
    for (id, now, failures) in totals {
        let (before, failures_before) = reported.insert(id, (now, failures)).unwrap_or_default();
        let (more, more_failed) =
            if before.saturating_sub(now) == Counters::default() && failures >= failures_before {
                (now.saturating_sub(before), failures - failures_before)
            } else {
                (now, failures)
            };
        grew = grew.saturating_add(more);
        failed = failed.saturating_add(more_failed);
    }
    reported.retain(|id, _| claimed.contains(id));
    metrics::counter!("knoggin_container_requests_total").increment(grew.requests);
    metrics::counter!("knoggin_container_embed_count_total").increment(grew.embed_count);
    metrics::counter!("knoggin_container_embed_millis_total").increment(grew.embed_millis);
    metrics::counter!("knoggin_container_snapshot_count_total").increment(grew.snapshot_count);
    metrics::counter!("knoggin_container_snapshot_millis_total").increment(grew.snapshot_millis);
    metrics::counter!("knoggin_container_snapshot_bytes_total").increment(grew.snapshot_bytes);
    metrics::counter!("knoggin_container_snapshot_failures_total").increment(failed);
}

/// A step, or one item of it, that the state database failed: logged and counted
/// (`knoggin_reconcile_errors_total`), and the pass goes on.
pub(crate) fn step_failed(step: &'static str, e: &StateError) {
    tracing::warn!(kind = "reconcile", step, error = %e, "a reconcile step failed; the pass goes on");
    metrics::counter!("knoggin_reconcile_errors_total", "step" => step).increment(1);
}

fn state_label(s: ContainerState) -> &'static str {
    match s {
        ContainerState::Starting => "starting",
        ContainerState::Ready => "ready",
        ContainerState::Claimed => "claimed",
        ContainerState::Gone => "gone",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(n: u64) -> Counters {
        Counters {
            requests: n,
            ..Counters::default()
        }
    }

    #[test]
    fn container_counters_keep_growing_when_a_container_ends() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let read = |name: &str| -> u64 {
            let text = handle.render();
            let line = text.lines().find(|l| l.starts_with(&format!("{name} ")));
            line.map_or(0, |l| l.rsplit(' ').next().unwrap().parse().unwrap())
        };
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let mut reported = Reported::new();
        let mut pass = |claimed: &[Uuid], totals: Vec<(Uuid, Counters, u64)>| {
            let claimed = claimed.iter().copied().collect();
            metrics::with_local_recorder(&recorder, || {
                publish_totals(&mut reported, &claimed, totals);
            });
        };
        pass(&[a], vec![(a, requests(100), 2)]);
        pass(&[a], vec![(a, requests(150), 2)]);
        assert_eq!(read("knoggin_container_requests_total"), 150);
        // A ends; B starts with lower totals, and B's status fails once.
        pass(&[b], vec![]);
        pass(&[b], vec![(b, requests(10), 1)]);
        assert_eq!(read("knoggin_container_requests_total"), 160);
        assert_eq!(read("knoggin_container_snapshot_failures_total"), 3);
        // A total that goes down counts from zero.
        pass(&[b], vec![(b, requests(5), 0)]);
        assert_eq!(read("knoggin_container_requests_total"), 165);
        assert_eq!(reported.keys().collect::<Vec<_>>(), [&b]);
    }
}
