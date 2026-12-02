// SPDX-License-Identifier: AGPL-3.0-only
//! Leases and the containers they name: [`Fleet`] is what one router knows of the fleet, shared by
//! the request path, the pool and the reconcile loop. It claims a container for a slot (with the
//! generation rule, the cap on new containers and the cap per user), waits for a container
//! within the request's deadline, finishes a claim as an owned task, and runs "Mark gone".
//!
//! A slot is what one container serves: a user's own container (`Slot::User`), or the
//! container of one isolated or shared app (`Slot::Store`), which counts toward its owner's
//! `containers.max_per_user`.
//!
//! A claim runs in four steps: (1) pick a ready container of the claim build; (2) write the
//! lease `claiming` and the container `claimed` in one write; (3) send the container its
//! claim; (4) set the lease `warm`. "Mark gone" also runs in four: (1) stop the container
//! if it still runs, after writing why; (2) decide how it ended; then in one write (3) the
//! container record `gone` and (4) the lease that names it parked.
//!
//! Every lease change is a conditional write on the record's version, and every write
//! that ties a lease to a container changes both records in one write.

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Limited};
use knoggin_core::{StoreId, UserId};
use knoggin_http::ApiError;
use knoggin_http::Code;
use knoggin_state::meta::{SystemJob, SystemJobs};
use knoggin_state::record::{
    BuildSpec, Container, ContainerState, EndKind, Holder, LEASE_WINDOW_MS, Lease, LeaseState,
    ParkReason, Slot, StopReason, StoreRecord, cond_of,
};
use knoggin_state::{
    Clock, Cond, Containers, FieldKeys, Leases, Meta, Removal, StateDb, StateError, Stores,
    Versioned,
};
use serde::Serialize;
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use crate::broker::PeerLimits;
use crate::launcher::{BuildInfo, ContainerInfo, LaunchError, LaunchHandle, Launcher, LogLevel};
use crate::link::api::{
    self, ClaimRequest, ClaimSettings, ParkRequest, StatusAnswer, StoreCall, StoreCallAnswer,
    StoreCallState, StoreVerb,
};
use crate::link::{
    CertPin, ForwardClient, InternalSecret, MAX_ANSWER_BYTES, Peer, Peers, continue_client,
    forwarding_client, fresh_client, write_router_call,
};
use crate::pool::LaunchGate;
use crate::settings::ContainerSettings;
use crate::storage::ObjectStorage;

/// The reason of a claim refused for the bounds per user on app containers.
pub const CONTAINERS_PER_USER: &str = "containers_per_user";

/// How long a request waits between two looks at a lease that is not ready.
pub const POLL: Duration = Duration::from_millis(250);

/// The time limit of a `claim` call.
pub const CLAIM_LIMIT: Duration = Duration::from_secs(10);

/// What a router needs to run its part of the fleet, beside the state database and the
/// launcher.
#[derive(Debug, Clone)]
pub struct FleetConfig {
    /// Hosted maintenance authority for this router.
    pub maintenance: crate::maintenance::HostedMaintenance,
    /// This router's ID, a UUIDv7 made when the process starts.
    pub router_id: Uuid,
    /// This router's build.
    pub build: BuildInfo,
    /// This router's own spec (`launcher.ecs.task_definition`; empty on one host).
    pub spec: String,
    /// One host: the claim build is the router's own, and a container the launcher no
    /// longer knows has ended.
    pub one_host: bool,
    /// Whether this router runs in test mode; a container whose `hello` differs is stopped.
    pub test_mode: bool,
    /// `containers.*`.
    pub containers: ContainerSettings,
    /// What every claim tells its container.
    pub claim: ClaimSettings,
    /// `internal.secret`.
    pub secret: InternalSecret,
    /// `KNOGGIN_ROUTER_URL` for new containers (`internal.router_url`; on one host the
    /// launcher sets its own).
    pub router_url: String,
    /// The pin of the routers' internal certificate.
    pub router_pin: CertPin,
    /// `KNOGGIN_LOG__LEVEL` for new containers.
    pub log_level: LogLevel,
    /// `rollout.allow_downgrade`.
    pub allow_downgrade: bool,
    /// `launcher.kubernetes.namespace`, where user pods run; `None` off Kubernetes. When
    /// set, the start-check warnings of a container's `hello` are counted and logged.
    pub namespace: Option<String>,
    /// `limits.shared_apps_per_user`, for handing a removed owner's shared apps on.
    pub shared_apps_per_user: u32,
}

/// One read of every container record, shared.
type Records = Arc<Vec<Versioned<Container>>>;

/// What one router knows of the fleet: the state database's leases and container
/// records, the launcher, the pinned clients to containers and the router's own tasks.
pub struct Fleet {
    pub(crate) config: FleetConfig,
    pub(crate) db: Arc<dyn StateDb>,
    pub(crate) leases: Leases,
    pub(crate) containers: Containers,
    pub(crate) meta: Meta,
    pub(crate) stores: Stores,
    /// Finishes the hand-overs that removals left undone (the reconcile loop).
    pub(crate) removal: Removal,
    pub(crate) launcher: Arc<dyn Launcher>,
    pub(crate) storage: Arc<dyn ObjectStorage>,
    pub(crate) peers: Arc<Peers>,
    pub(crate) client: ForwardClient<Body>,
    pub(crate) continue_client: ForwardClient<Body>,
    fresh: ForwardClient<Body>,
    pub(crate) clock: Clock,
    tasks: Mutex<JoinSet<()>>,
    pub(crate) gate: Mutex<LaunchGate>,
    pub(crate) limits: Arc<PeerLimits>,
    /// Request bodies buffered for a resend: all of them and per user.
    pub(crate) buffered: Mutex<(u64, HashMap<UserId, u64>)>,
    /// The last read of the container records for claims, and when it was made.
    claim_records: Mutex<Option<(Instant, Records)>>,
    /// Recently delivered move requests; reconciler retries a delivery that did not park.
    delivered_moves: Mutex<HashMap<Uuid, Instant>>,
    /// The totals each claimed container last reported (the reconcile loop's counters).
    pub(crate) reported: Mutex<crate::reconcile::Reported>,
    /// Set once the router's shutdown has begun: from then on nothing is claimed.
    stopping: std::sync::atomic::AtomicBool,
    mixed_store_jobs: tokio::sync::Semaphore,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet")
            .field("router_id", &self.config.router_id)
            .field("build", &self.config.build)
            .finish_non_exhaustive()
    }
}

/// What failed in "Mark gone". Nothing was freed.
#[derive(Debug, thiserror::Error)]
pub enum GoneError {
    /// The launcher could not be reached or the stop failed.
    #[error("the launcher: {0}")]
    Launcher(#[from] LaunchError),
    /// The state database failed.
    #[error("the state database: {0}")]
    State(#[from] StateError),
}

/// Where "Mark gone" stands after one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    /// The record is `gone` and the lease that named it is parked.
    Gone,
    /// The container still runs (a stop was asked for, or none was wanted); nothing freed.
    Running,
    /// The launcher does not know the container and only the reconcile loop may decide.
    Unknown,
}

/// Who runs "Mark gone".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// A request, a claim or a launch.
    Request,
    /// The reconcile loop; `unseen` is true when the launcher's list has not shown the
    /// container on two passes in a row.
    Reconcile {
        /// Missed by two lists in a row.
        unseen: bool,
    },
}

/// How a container ended, which "Mark gone" decides before it writes the records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// It parked itself (exit code 0).
    Parked,
    /// A router stopped it for a reason other than `unresponsive`.
    Stopped,
    /// Killed for memory.
    Memory,
    /// Any other end.
    Failed,
}

impl End {
    fn abnormal(self) -> Option<EndKind> {
        match self {
            Self::Memory => Some(EndKind::Memory),
            Self::Failed => Some(EndKind::Failed),
            Self::Parked | Self::Stopped => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::Stopped => "stopped",
            Self::Memory => "memory",
            Self::Failed => "failed",
        }
    }

    /// The end that a record's `stop_reason` gives, whoever finishes the routine.
    fn of_reason(reason: StopReason) -> Self {
        if reason == StopReason::Unresponsive {
            Self::Failed
        } else {
            Self::Stopped
        }
    }

    /// The end the launcher's answer gives, without a `stop_reason`: the exit code decides.
    fn of_info(info: &ContainerInfo) -> Self {
        match info.ended {
            Some(e) if e.reason == crate::launcher::EndReason::Memory => Self::Memory,
            Some(e) if e.exit_code == Some(0) => Self::Parked,
            _ => Self::Failed,
        }
    }
}

/// What a failed call to a container was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallFailed {
    /// No answer, a broken link, or an answer too large or too slow.
    Link,
}

/// Why a store call has no answer.
#[derive(Debug)]
pub enum StoreCallFailed {
    /// The container parks, which saves and closes every store it holds: a `close` got no
    /// answer in time (the container was asked to park), or a `save` or `close` found it
    /// parking already. The store is closed once it has parked.
    Parking,
    /// Refused, or no container could be reached or claimed. For `save` and `close` this
    /// includes a save that failed and a container that lost its lease (it ends without
    /// saving): nothing was saved by the call.
    Refused(ApiError),
}

impl From<ApiError> for StoreCallFailed {
    fn from(e: ApiError) -> Self {
        Self::Refused(e)
    }
}

/// Deployment-wide bound for system opens and full copies.
pub const SYSTEM_JOBS: usize = 4;
const JOB_RESERVATION_MS: i64 = 180_000;
const JOB_EXECUTION_MS: i64 = 300_000;

pub(crate) const STORE_CALL_UNANSWERED: &str = "store_call_unanswered";
pub(crate) const SYSTEM_JOB_BUSY: &str = "system_job_busy";

/// A target-aware view of the current claim.
pub(crate) enum StoreObservation {
    Cold,
    Uncertain,
    Report(Box<StatusAnswer>),
}

impl StoreObservation {
    pub(crate) fn context(&self, store: StoreId) -> (bool, bool) {
        match self {
            Self::Cold => (false, false),
            Self::Uncertain => (true, false),
            Self::Report(status) => (
                status.opening.contains(&store)
                    || status.stores.iter().any(|s| s.store_id == store),
                status.locks.iter().any(|lock| lock.store_id == store),
            ),
        }
    }
}

/// What the request loop does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Read the lease again at once.
    Again,
    /// Wait 250 ms, then read again.
    Wait,
}

/// `stop_reason` as written in logs and to the launcher.
pub(crate) fn reason_str(r: StopReason) -> &'static str {
    match r {
        StopReason::Unresponsive => "unresponsive",
        StopReason::ParkTimeout => "park_timeout",
        StopReason::Lifetime => "lifetime",
        StopReason::Drain => "drain",
        StopReason::Rollout => "rollout",
        StopReason::Surplus => "surplus",
        StopReason::Stray => "stray",
        StopReason::ClaimFailed => "claim_failed",
        StopReason::LaunchFailed => "launch_failed",
    }
}

/// The state database's failures on the request path: `unavailable`.
pub(crate) fn db_error(e: StateError) -> ApiError {
    tracing::warn!(kind = "state_db", error = %e, "the state database failed");
    ApiError::unavailable(2)
}

/// The address and pin a record names, once its `hello` was checked.
pub(crate) fn peer_of(address: Option<&str>, pin: Option<&str>) -> Option<Peer> {
    Some(Peer {
        address: address?.parse::<SocketAddrV4>().ok()?,
        pin: pin?.parse().ok()?,
    })
}

impl Fleet {
    /// The fleet of one router.
    pub fn new(
        config: FleetConfig,
        db: Arc<dyn StateDb>,
        field_keys: Arc<FieldKeys>,
        launcher: Arc<dyn Launcher>,
        storage: Arc<dyn ObjectStorage>,
        clock: Clock,
    ) -> Result<Arc<Self>, crate::link::LinkError> {
        let peers = Arc::new(Peers::default());
        let limits = PeerLimits::new(clock.clone());
        Ok(Arc::new(Self {
            client: forwarding_client(peers.clone())?,
            continue_client: continue_client(peers.clone())?,
            fresh: fresh_client(peers.clone())?,
            peers,
            leases: Leases::new(db.clone()),
            containers: Containers::new(db.clone()),
            meta: Meta::new(db.clone()),
            stores: Stores::new(db.clone(), field_keys.clone()),
            removal: Removal::new(db.clone(), field_keys, config.shared_apps_per_user),
            db,
            launcher,
            storage,
            clock,
            tasks: Mutex::new(JoinSet::new()),
            gate: Mutex::new(LaunchGate::default()),
            limits,
            buffered: Mutex::new((0, HashMap::new())),
            claim_records: Mutex::new(None),
            delivered_moves: Mutex::default(),
            reported: Mutex::default(),
            stopping: std::sync::atomic::AtomicBool::new(false),
            mixed_store_jobs: tokio::sync::Semaphore::new(SYSTEM_JOBS),
            config,
        }))
    }

    /// The settings.
    pub fn config(&self) -> &FleetConfig {
        &self.config
    }

    /// The internal listener's counts per peer address, shared by the listener's `admit`
    /// and the broker's token checks.
    pub fn limits(&self) -> &Arc<PeerLimits> {
        &self.limits
    }

    /// Milliseconds since 1970.
    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Runs `task` as one of the router's own tasks, which outlive the request that
    /// started them and end at shutdown.
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = crate::lock(&self.tasks);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
    }

    /// The router's shutdown has begun: no container is claimed from now on, so the
    /// requests still in flight cannot take a ready container while everyone parks.
    pub fn begin_shutdown(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stops every task the fleet runs (launches, claims, "Mark gone" after a silent
    /// answer) and waits until they have ended.
    pub async fn shutdown(&self) {
        let mut tasks = std::mem::take(&mut *crate::lock(&self.tasks));
        tasks.shutdown().await;
    }

    /// The build claims use, `retire_before_ms` and `launches_stopped`: on one host the
    /// router's own build; elsewhere the rollout record's `claim`.
    pub(crate) async fn claim_build(&self) -> Result<(BuildSpec, Option<i64>, bool), StateError> {
        let own = BuildSpec {
            build: self.config.build.version.clone(),
            spec: self.config.spec.clone(),
        };
        let record = self.meta.rollout().await?;
        let retire = record.as_ref().and_then(|r| r.value.retire_before_ms);
        let stopped = record.as_ref().is_some_and(|r| r.value.launches_stopped);
        let claim = match record {
            Some(r) if !self.config.one_host => r.value.claim,
            _ => own,
        };
        Ok((claim, retire, stopped))
    }

    /// How many times one lease may become warm in 10 minutes.
    fn claim_cap(&self) -> usize {
        let by_idle = 1200 / self.config.containers.idle_seconds.max(1);
        usize::try_from(by_idle).unwrap_or(usize::MAX).max(6)
    }

    /// Waits until the slot's lease is `warm`, claiming a container if it is parked, for
    /// at most `wait`. A store slot charges its current owner, even if the request read
    /// an earlier owner. The answer when time runs out is `upgrading` while the
    /// lease asks for an upgrade, else `unavailable`, both with `Retry-After: 2`.
    pub async fn acquire(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        wait: Duration,
    ) -> Result<Versioned<Lease>, ApiError> {
        self.acquire_until(slot, owner, Instant::now() + wait).await
    }

    pub(crate) async fn acquire_until(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        deadline: Instant,
    ) -> Result<Versioned<Lease>, ApiError> {
        self.acquire_as(slot, owner, deadline, false).await
    }

    /// `acquire`; a `system` job's claim (the store call's `open` and `compact`) is not
    /// refused by `owner`'s bounds on app containers. The container is still charged to
    /// `owner`: once the job is done it serves their requests, and counts toward them.
    async fn acquire_as(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        deadline: Instant,
        system: bool,
    ) -> Result<Versioned<Lease>, ApiError> {
        let mut upgrading;
        loop {
            let read = self.leases.get(slot).await.map_err(db_error)?;
            let lease = read.as_ref().map(|r| r.value.clone()).unwrap_or_default();
            let now = self.now();
            if let Some(e) = paused(&lease, now) {
                return Err(e);
            }
            upgrading = lease.park_requested() == Some(ParkReason::Upgrade);
            let step = match (lease.state, read) {
                (LeaseState::Warm, Some(read)) => {
                    if self.can_serve_warm(slot, &lease, Some(deadline)).await? {
                        return Ok(read);
                    }
                    if lease.park_requested() == Some(ParkReason::Moved) {
                        self.deliver_move(&lease);
                    }
                    Step::Wait
                }
                (LeaseState::Parked, read) => {
                    self.try_claim(slot, owner, read.as_ref(), system).await?
                }
                _ => Step::Wait,
            };
            let pause = if step == Step::Wait {
                POLL
            } else {
                Duration::ZERO
            };
            if Instant::now() + pause >= deadline {
                break;
            }
            tokio::time::sleep(pause).await;
        }
        Err(if upgrading {
            ApiError::new(
                Code::Upgrading,
                "Knoggin is being upgraded; try again shortly",
            )
            .with_retry_after(2)
        } else {
            ApiError::unavailable(2)
        })
    }

    /// An app lease can still carry an earlier park reason after a hand-over. Check
    /// the current owner against the container's charge before admitting new work.
    pub(crate) async fn can_serve_warm(
        &self,
        slot: Slot,
        lease: &Lease,
        deadline: Option<Instant>,
    ) -> Result<bool, ApiError> {
        let (Slot::Store(store), Some(reason)) = (slot, lease.park_requested()) else {
            return Ok(true);
        };
        if reason == ParkReason::Moved {
            return Ok(false);
        }
        let Some(id) = lease.container_id else {
            // The caller handles a malformed lease without a container ID.
            return Ok(true);
        };
        let owner_matches = async {
            let Some(charged_to) = self
                .containers
                .get(id)
                .await
                .map_err(db_error)?
                .and_then(|c| c.value.charged_to)
            else {
                return Ok(false);
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(false);
            }
            Ok(self
                .stores
                .claim_owner(store)
                .await
                .map_err(db_error)?
                .is_some_and(|(owner, _)| owner == charged_to))
        };
        let Some(deadline) = deadline else {
            return owner_matches.await;
        };
        if Instant::now() >= deadline {
            return Ok(false);
        }
        // The two reads share the claim deadline. A read that is ready when polled
        // after the deadline still cannot admit the request.
        match tokio::time::timeout_at(deadline, owner_matches).await {
            Ok(result) if Instant::now() < deadline => result,
            _ => Ok(false),
        }
    }

    /// Claim steps 1 and 2: picks a ready container of the claim build and launch spec and
    /// writes the lease `claiming` and the container `claimed` in one write; steps 3 and 4
    /// run as a task of the router's own.
    async fn try_claim(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        read: Option<&Versioned<Lease>>,
        system: bool,
    ) -> Result<Step, ApiError> {
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            // A stopping router claims nothing; the router that starts next serves it.
            return Err(ApiError::unavailable(2));
        }
        let now = self.now();
        let lease = read.map(|r| r.value.clone()).unwrap_or_default();
        if lease.claims(now) >= self.claim_cap() {
            metrics::counter!("knoggin_claims_total", "outcome" => "capped").increment(1);
            return Err(ApiError::unavailable(60).with_reason("crashed"));
        }
        let (build, retire_before, launches_stopped) =
            self.claim_build().await.map_err(db_error)?;
        let (owner, ownership) = match slot {
            Slot::Store(id) => {
                let (current, check) = self
                    .stores
                    .claim_owner(id)
                    .await
                    .map_err(db_error)?
                    .ok_or_else(|| ApiError::not_found("No such store"))?;
                (current, Some(check))
            }
            Slot::User(_) => (owner, None),
        };
        let records = self.claim_records().await.map_err(db_error)?;
        if let Slot::Store(_) = slot
            && !system
        {
            self.user_bounds(owner, &records, now)?;
        }
        let candidate = records.iter().find(|c| {
            c.value.state == ContainerState::Ready
                && c.value.build == build.build
                && c.value.spec == build.spec
                && c.value.stop_reason().is_none()
                && retire_before.is_none_or(|t| c.value.started_ms >= t)
                && peer_of(c.value.address.as_deref(), c.value.cert_sha256.as_deref()).is_some()
        });
        let Some(found) = candidate else {
            let starting = records.iter().any(|c| {
                c.value.state == ContainerState::Starting
                    && c.value.build == build.build
                    && c.value.spec == build.spec
            });
            if starting {
                return Ok(Step::Wait);
            }
            // No room, or an uninstall stops every user container: no launch.
            if launches_stopped || self.at_max(&records) {
                return Err(ApiError::unavailable(30));
            }
            // While the launcher's containers report another build than this router's,
            // no launch can bring a claimable container: one a minute, as the pool does.
            let launched = if self.launches_mismatch() {
                self.launch_slowly(build).await
            } else {
                self.launch(build).await
            };
            if launched.map_err(db_error)? {
                self.forget_records();
            }
            return Ok(Step::Wait);
        };
        let generation = lease.next_generation(now);
        let mut next = lease;
        next.set_state(LeaseState::Claiming, now);
        next.generation = generation;
        next.container_id = Some(found.value.id);
        next.handle.clone_from(&found.value.handle);
        next.address.clone_from(&found.value.address);
        next.cert_sha256.clone_from(&found.value.cert_sha256);
        next.build = Some(found.value.build.clone());
        next.claimed_by = Some(self.config.router_id.to_string());
        let mut container = found.value.clone();
        container.state = ContainerState::Claimed;
        container.slot = Some(slot);
        // A system job's container is charged like any other: the job is not refused by the
        // bounds, but what the container serves after it counts toward them.
        container.charged_to = Some(owner);
        container.claimed_ms = Some(now);
        let mut writes = Leases::writes(slot, &next, cond_of(read)).map_err(db_error)?;
        writes.push(Containers::write(&container, found.cond()).map_err(db_error)?);
        writes.extend(ownership);
        let started = Instant::now();
        let written = self.db.write(writes).await;
        self.forget_records();
        match written {
            Ok(()) => {
                let fleet = self.clone();
                self.spawn(async move {
                    fleet.finish_claim(slot, container, generation).await;
                    metrics::histogram!("knoggin_claim_seconds")
                        .record(started.elapsed().as_secs_f64());
                });
                Ok(Step::Again)
            }
            // Another router got there first, or the lease changed: look again.
            Err(StateError::Conflict) => Ok(Step::Again),
            Err(e) => Err(db_error(e)),
        }
    }

    /// The bounds per user on the containers of their isolated and shared apps (a claim
    /// for a user's own slot is never refused by them): at most `max_per_user - 1` claimed
    /// at once, and at most `max(6, 3 * (max_per_user - 1))` claims in 10 minutes, counted
    /// from container records (ended ones are kept for an hour). Off when `max_per_user`
    /// is 0.
    fn user_bounds(
        &self,
        owner: UserId,
        records: &[Versioned<Container>],
        now: i64,
    ) -> Result<(), ApiError> {
        let max = self.config.containers.max_per_user;
        if max == 0 {
            return Ok(());
        }
        // ponytail: a soft cap; routers racing can pass it by one each. A per-user counter
        // record if an exact bound is ever needed.
        let apps = u64::from(max - 1);
        let charged = || {
            records.iter().filter(|c| {
                matches!(c.value.slot, Some(Slot::Store(_))) && c.value.charged_to == Some(owner)
            })
        };
        let open = charged()
            .filter(|c| c.value.state == ContainerState::Claimed)
            .count() as u64;
        if open >= apps {
            metrics::counter!("knoggin_claims_total", "outcome" => "user_cap").increment(1);
            return Err(ApiError::new(
                Code::RateLimited,
                "This app cannot start right now because its owner has too many apps running. Try again in a few minutes.",
            ).with_reason(CONTAINERS_PER_USER).with_retry_after(30));
        }
        let recent = charged()
            .filter(|c| {
                c.value
                    .claimed_ms
                    .is_some_and(|t| t > now - LEASE_WINDOW_MS)
            })
            .count() as u64;
        if recent >= apps.saturating_mul(3).max(6) {
            metrics::counter!("knoggin_claims_total", "outcome" => "user_churn").increment(1);
            return Err(ApiError::new(
                Code::RateLimited,
                "This app cannot start right now because its owner has reached the limit for recent app starts. Try again in a few minutes.",
            ).with_reason(CONTAINERS_PER_USER).with_retry_after(60));
        }
        Ok(())
    }

    /// The container records for claims: one read serves every request of this router for
    /// up to 250 ms (each waiting request looks every 250 ms), and a claim or a launch
    /// drops it.
    async fn claim_records(&self) -> Result<Records, StateError> {
        if let Some((at, records)) = &*crate::lock(&self.claim_records)
            && at.elapsed() < POLL
        {
            return Ok(records.clone());
        }
        let records = Arc::new(self.containers.list().await?);
        *crate::lock(&self.claim_records) = Some((Instant::now(), records.clone()));
        Ok(records)
    }

    fn forget_records(&self) {
        *crate::lock(&self.claim_records) = None;
    }

    /// Whether `containers.max` is reached by the records that are not `gone`.
    pub(crate) fn at_max(&self, records: &[Versioned<Container>]) -> bool {
        let max = self.config.containers.max;
        max > 0
            && records
                .iter()
                .filter(|c| c.value.state != ContainerState::Gone)
                .count()
                >= max as usize
    }

    /// Claim steps 3 and 4.
    pub(crate) async fn finish_claim(
        self: Arc<Self>,
        slot: Slot,
        container: Container,
        generation: u64,
    ) {
        let body = ClaimRequest {
            slot,
            generation,
            settings: self.config.claim.clone(),
        };
        let accepted = match peer_of(
            container.address.as_deref(),
            container.cert_sha256.as_deref(),
        ) {
            Some(peer) => matches!(
                self.call(
                    container.id,
                    peer,
                    Method::POST,
                    api::paths::CLAIM,
                    Some(&body),
                    CLAIM_LIMIT,
                    false
                )
                .await,
                Ok((StatusCode::OK, _, _))
            ),
            None => false,
        };
        if !accepted {
            metrics::counter!("knoggin_claims_total", "outcome" => "failed").increment(1);
            tracing::warn!(kind = "claim_failed", container_id = %container.id, "a container refused or missed its claim");
            if let Err(e) = self
                .mark_gone(container.id, Some(StopReason::ClaimFailed), Caller::Request)
                .await
            {
                tracing::warn!(kind = "mark_gone", error = %e, "a failed claim was not tidied up");
            }
            return;
        }
        metrics::counter!("knoggin_claims_total", "outcome" => "ok").increment(1);
        if let Err(e) = self.set_warm(slot, container.id, generation).await {
            tracing::warn!(kind = "claim", error = %e, "a claimed lease was not set warm");
        }
    }

    /// Claim step 4 (and the reconcile loop's stuck claims): the lease becomes `warm` and
    /// records the claim, if it is still `claiming` with this generation and this container.
    pub(crate) async fn set_warm(
        &self,
        slot: Slot,
        container: Uuid,
        generation: u64,
    ) -> Result<bool, StateError> {
        for _ in 0..5 {
            let Some(read) = self.leases.get(slot).await? else {
                return Ok(false);
            };
            let l = &read.value;
            if l.state != LeaseState::Claiming
                || l.generation != generation
                || l.container_id != Some(container)
            {
                return Ok(false);
            }
            let now = self.now();
            let mut next = l.clone();
            next.set_state(LeaseState::Warm, now);
            next.add_claim(now);
            match self.leases.put(slot, &next, read.cond()).await {
                Ok(()) => return Ok(true),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the lease kept changing".into()))
    }

    /// Records a park request on the slot's lease (it keeps one that is already there).
    pub async fn request_park(&self, slot: Slot, reason: ParkReason) -> Result<(), StateError> {
        self.record_park(slot, reason).await.map(|_| ())
    }

    /// `request_park`, and whether this call recorded the request.
    async fn record_park(&self, slot: Slot, reason: ParkReason) -> Result<bool, StateError> {
        for _ in 0..5 {
            let Some(read) = self.leases.get(slot).await? else {
                return Ok(false);
            };
            if read.value.state == LeaseState::Parked {
                return Ok(false);
            }
            let mut next = read.value.clone();
            if !next.request_park(reason, self.now()) {
                return Ok(false);
            }
            match self.leases.put(slot, &next, read.cond()).await {
                Ok(()) => return Ok(true),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the lease kept changing".into()))
    }

    /// Takes back a standing `Restore` park request of the slot's container while it is
    /// warm under `generation`: that container answered a store's close itself, so it serves
    /// and the close the request stood for has run. A park that fails leaves no request
    /// that stops the container 2 hours later. If the app changed owners, the previous
    /// owner's container now parks for the move.
    pub async fn withdraw_restore_park(self: &Arc<Self>, slot: Slot, generation: u64) {
        for _ in 0..5 {
            let Ok(Some(read)) = self.leases.get(slot).await else {
                return;
            };
            let mut next = read.value.clone();
            if next.state != LeaseState::Warm
                || next.generation != generation
                || !next.withdraw_park(ParkReason::Restore)
            {
                return;
            }
            let updated = async {
                let ownership = if let Slot::Store(store) = slot {
                    let (owner, check) = self
                        .stores
                        .claim_owner(store)
                        .await?
                        .ok_or(StateError::NotFound)?;
                    let id = next.container_id.ok_or(StateError::NotFound)?;
                    let charged_to = self
                        .containers
                        .get(id)
                        .await?
                        .and_then(|c| c.value.charged_to);
                    if charged_to != Some(owner) {
                        next.request_park(ParkReason::Moved, self.now());
                    }
                    // A transfer can leave the restore park in place without changing
                    // the lease version. Check ownership in the same write.
                    Some(check)
                } else {
                    None
                };
                let mut writes = Leases::writes(slot, &next, read.cond())?;
                writes.extend(ownership);
                self.db.write(writes).await
            }
            .await;
            match updated {
                Ok(()) => {
                    if next.park_requested() == Some(ParkReason::Moved) {
                        self.deliver_move(&next);
                    }
                    return;
                }
                Err(StateError::Conflict) => {}
                Err(e) => {
                    tracing::warn!(kind = "lease", slot = %slot, error = %e, "a park request was not taken back");
                    return;
                }
            }
        }
    }

    /// The broker's way to ask a slot's container to park: records the request on the
    /// lease, then sends `park` to the container at once as one of the router's own tasks
    /// (a recorded request alone reaches it only at the reconcile loop's next pass). An
    /// open retried while a store moves asks again each time: `park` is sent only by the
    /// call that recorded the request; sending it again is left to the reconcile loop,
    /// which delivers recorded requests on every pass. False when the request could not be
    /// recorded.
    pub async fn ask_park(self: &Arc<Self>, slot: Slot, reason: ParkReason) -> bool {
        match self.record_park(slot, reason).await {
            Ok(true) => {}
            Ok(false) => return true,
            Err(e) => {
                tracing::warn!(kind = "lease", slot = %slot, error = %e, "a park request was not recorded");
                return false;
            }
        }
        let Ok(Some(lease)) = self.leases.get(slot).await else {
            return true;
        };
        self.send_park(&lease.value, reason);
        true
    }

    /// Delivers a move already recorded by a hand-over.
    pub(crate) async fn deliver_recorded_move(self: &Arc<Self>, slot: Slot) {
        if let Ok(Some(lease)) = self.leases.get(slot).await
            && lease.value.park_requested() == Some(ParkReason::Moved)
        {
            self.deliver_move(&lease.value);
        }
    }

    fn deliver_move(self: &Arc<Self>, lease: &Lease) {
        // A claiming container cannot act on a park yet. The first warm read can deliver it.
        if lease.state != LeaseState::Warm {
            return;
        }
        let Some(id) = lease.container_id else { return };
        let now = Instant::now();
        let mut delivered = crate::lock(&self.delivered_moves);
        delivered.retain(|_, at| now.duration_since(*at) < Duration::from_secs(30));
        if delivered.contains_key(&id) {
            return;
        }
        delivered.insert(id, now);
        drop(delivered);
        self.send_park(lease, ParkReason::Moved);
    }

    fn send_park(self: &Arc<Self>, l: &Lease, reason: ParkReason) {
        if l.state == LeaseState::Parked {
            return;
        }
        if let (Some(id), Some(peer)) = (
            l.container_id,
            peer_of(l.address.as_deref(), l.cert_sha256.as_deref()),
        ) {
            let fleet = self.clone();
            self.spawn(async move {
                if !fleet.park(id, peer, reason).await {
                    tracing::debug!(kind = "park", container_id = %id, "a park was left to the reconcile loop");
                }
            });
        }
    }

    /// "Mark gone" for a container. `reason` is written and the container stopped if it
    /// still runs; with `None` a running container is left alone. A `ready` container is
    /// first written `gone` (a racing claim loses), then stopped.
    pub async fn mark_gone(
        &self,
        id: Uuid,
        reason: Option<StopReason>,
        caller: Caller,
    ) -> Result<Marked, GoneError> {
        for _ in 0..5 {
            let Some(rec) = self.containers.get(id).await? else {
                self.peers.remove(id);
                return Ok(Marked::Gone);
            };
            match rec.value.state {
                ContainerState::Gone => {
                    self.peers.remove(id);
                    return Ok(Marked::Gone);
                }
                ContainerState::Ready => {
                    if let Some(r) = reason {
                        match self.retire_ready(&rec, r).await {
                            Err(GoneError::State(StateError::Conflict)) => continue,
                            other => return other.map(|()| Marked::Gone),
                        }
                    }
                }
                ContainerState::Starting | ContainerState::Claimed => {}
            }
            let mut info = self.find(&rec.value).await?;
            if info.as_ref().is_some_and(runs) {
                let Some(r) = reason else {
                    return Ok(Marked::Running);
                };
                let mut written = rec.value.clone();
                if written.set_stop_reason(r) {
                    match self.containers.put(&written, rec.cond()).await {
                        Ok(()) => {}
                        Err(StateError::Conflict) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                let Some(handle) = info.as_ref().map(|i| i.handle.clone()) else {
                    return Ok(Marked::Running);
                };
                let why = written.stop_reason().map_or("", reason_str);
                self.launcher.stop(&handle, why).await?;
                info = self.find(&written).await?;
                if info.as_ref().is_some_and(runs) {
                    return Ok(Marked::Running);
                }
                return self.end(id, info.as_ref(), caller).await;
            }
            return self.end(id, info.as_ref(), caller).await;
        }
        Err(StateError::Unavailable("the container record kept changing".into()).into())
    }

    /// Steps 2 to 4 once the container no longer runs.
    async fn end(
        &self,
        id: Uuid,
        info: Option<&ContainerInfo>,
        caller: Caller,
    ) -> Result<Marked, GoneError> {
        let Some(rec) = self.containers.get(id).await? else {
            return Ok(Marked::Gone);
        };
        // On ECS a task the API does not know is unknown on the request path; only the
        // reconcile loop decides, once two lists in a row have missed it.
        if info.is_none()
            && !self.config.one_host
            && !matches!(caller, Caller::Reconcile { unseen: true })
        {
            return Ok(Marked::Unknown);
        }
        let end = match (rec.value.stop_reason(), info) {
            (Some(r), _) => End::of_reason(r),
            (None, Some(info)) => End::of_info(info),
            // On one host a clean exit is removed at once, so an unknown container parked.
            (None, None) if self.config.one_host => End::Parked,
            (None, None) => End::Failed,
        };
        self.finish(id, end).await?;
        Ok(Marked::Gone)
    }

    /// The `ready` order of "Mark gone": the write from `ready` to `gone` first, then the
    /// stop. A stop that fails is repeated by the reconcile loop (the record is `gone`).
    pub(crate) async fn retire_ready(
        &self,
        rec: &Versioned<Container>,
        reason: StopReason,
    ) -> Result<(), GoneError> {
        let mut c = rec.value.clone();
        c.set_stop_reason(reason);
        c.state = ContainerState::Gone;
        c.gone_ms = Some(self.now());
        self.containers.put(&c, rec.cond()).await?;
        self.peers.remove(c.id);
        let why = c.stop_reason().map_or("", reason_str);
        if let Some(h) = &c.handle
            && let Err(e) = self.launcher.stop(&LaunchHandle(h.clone()), why).await
        {
            tracing::warn!(kind = "stop", error = %e, "a retired pool container was not stopped yet");
        }
        Ok(())
    }

    /// The launcher's facts of a container: by its handle, or without one (the router
    /// died before storing it) by the ID tag in the launcher's list.
    async fn find(&self, c: &Container) -> Result<Option<ContainerInfo>, LaunchError> {
        match &c.handle {
            Some(h) => Ok(self
                .launcher
                .describe(&[LaunchHandle(h.clone())])
                .await?
                .into_iter()
                .find(|i| i.handle.0 == *h)),
            None => Ok(self
                .launcher
                .list()
                .await?
                .into_iter()
                .find(|i| i.container_id == Some(c.id))),
        }
    }

    /// Steps 3 and 4: in one write, the record `gone` and the lease that names it parked
    /// (with an abnormal end of a warm lease added).
    pub(crate) async fn finish(&self, id: Uuid, end: End) -> Result<(), StateError> {
        for _ in 0..5 {
            let Some(rec) = self.containers.get(id).await? else {
                return Ok(());
            };
            if rec.value.state == ContainerState::Gone {
                self.peers.remove(id);
                return Ok(());
            }
            let now = self.now();
            let mut c = rec.value.clone();
            c.state = ContainerState::Gone;
            c.gone_ms = Some(now);
            let mut writes = vec![Containers::write(&c, rec.cond())?];
            if let Some(slot) = c.slot
                && let Some(l) = self.leases.get(slot).await?
                && l.value.container_id == Some(id)
                && l.value.state != LeaseState::Parked
            {
                let mut next = l.value.clone();
                if next.state == LeaseState::Warm
                    && let Some(kind) = end.abnormal()
                {
                    next.add_abnormal_end(now, kind);
                }
                next.set_state(LeaseState::Parked, now);
                writes.extend(Leases::writes(slot, &next, l.cond())?);
            }
            match self.db.write(writes).await {
                Ok(()) => {
                    self.peers.remove(id);
                    metrics::counter!("knoggin_container_ends_total", "reason" => end.as_str())
                        .increment(1);
                    return Ok(());
                }
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the records kept changing".into()))
    }

    /// The broker's `parked`: steps 2 to 4 of "Mark gone" with the end `parked` (or the
    /// record's `stop_reason`), then a stop in case the container lingers.
    pub async fn finish_parked(&self, id: Uuid) -> Result<(), StateError> {
        let Some(rec) = self.containers.get(id).await? else {
            return Ok(());
        };
        let end = rec.value.stop_reason().map_or(End::Parked, End::of_reason);
        self.finish(id, end).await?;
        if let Some(h) = &rec.value.handle
            && self
                .launcher
                .stop(&LaunchHandle(h.clone()), "parked")
                .await
                .is_err()
        {
            tracing::debug!(
                kind = "stop",
                "a parked container's stop is left to the reconcile loop"
            );
        }
        Ok(())
    }

    /// One call to a container's internal route, with the router token, read in full (at
    /// most 1 MiB) within `limit`. `fresh` opens a new connection for it.
    #[expect(clippy::too_many_arguments, reason = "one call's whole description")]
    pub(crate) async fn call<T: Serialize>(
        &self,
        id: Uuid,
        peer: Peer,
        method: Method,
        path: &str,
        body: Option<&T>,
        limit: Duration,
        fresh: bool,
    ) -> Result<(StatusCode, HeaderMap, Bytes), CallFailed> {
        self.peers.set(id, peer);
        let uri = format!("https://{id}:{}{path}", peer.address.port());
        let mut builder = Request::builder().method(method).uri(uri);
        let mut headers = HeaderMap::new();
        write_router_call(
            &mut headers,
            &self.config.secret.launch_secret(id).router_token(),
        );
        let body = match body {
            Some(b) => {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                Body::from(serde_json::to_vec(b).map_err(|_| CallFailed::Link)?)
            }
            None => Body::empty(),
        };
        if let Some(h) = builder.headers_mut() {
            h.extend(headers);
        }
        let request = builder.body(body).map_err(|_| CallFailed::Link)?;
        let client = if fresh { &self.fresh } else { &self.client };
        let call = async {
            let response = client
                .request(request)
                .await
                .map_err(|_| CallFailed::Link)?;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = Limited::new(response.into_body(), MAX_ANSWER_BYTES)
                .collect()
                .await
                .map_err(|_| CallFailed::Link)?
                .to_bytes();
            Ok((status, headers, bytes))
        };
        tokio::time::timeout(limit, call)
            .await
            .map_err(|_| CallFailed::Link)?
    }

    /// The container's `status`, on a new connection, within `limit`; `None` when it does
    /// not answer in time or answers something else.
    pub async fn status(
        &self,
        id: Uuid,
        peer: Peer,
        store: Option<StoreId>,
        limit: Duration,
    ) -> Option<StatusAnswer> {
        let path = match store {
            Some(s) => format!("{}?store={s}", api::paths::STATUS),
            None => api::paths::STATUS.to_owned(),
        };
        match self
            .call::<()>(id, peer, Method::GET, &path, None, limit, true)
            .await
        {
            Ok((StatusCode::OK, _, body)) => serde_json::from_slice(&body).ok(),
            _ => None,
        }
    }

    /// Checks the current slot and holder, then asks that exact claim about this store.
    pub(crate) async fn observe_store(
        &self,
        record: &StoreRecord,
        retry_lock: bool,
    ) -> Result<StoreObservation, StateError> {
        let slot = record.slot();
        let Some(lease) = self.leases.get(slot).await? else {
            return Ok(StoreObservation::Cold);
        };
        let l = &lease.value;
        if l.state == LeaseState::Parked {
            return Ok(StoreObservation::Cold);
        }
        let (Some(id), Some(peer)) = (
            l.container_id,
            peer_of(l.address.as_deref(), l.cert_sha256.as_deref()),
        ) else {
            return Ok(StoreObservation::Uncertain);
        };
        if l.state != LeaseState::Warm || l.park_requested().is_some() {
            return Ok(StoreObservation::Uncertain);
        }
        let Some(status) = self
            .status(
                id,
                peer,
                retry_lock.then_some(record.id),
                Duration::from_secs(2),
            )
            .await
        else {
            return Ok(StoreObservation::Uncertain);
        };
        if status.slot != Some(slot)
            || status.generation != Some(l.generation)
            || status.state != api::ContainerPhase::Claimed
            || self
                .leases
                .get(slot)
                .await?
                .is_none_or(|current| current.version != lease.version)
        {
            return Ok(StoreObservation::Uncertain);
        }
        if status.stores.iter().any(|s| s.store_id == record.id)
            && self.stores.get(record.id).await?.is_none_or(|r| {
                r.value.slot() != slot
                    || r.value.holder
                        != Some(Holder {
                            slot,
                            generation: l.generation,
                        })
            })
        {
            // A stale report cannot establish a live writer or permit a new dispatch.
            return Ok(StoreObservation::Uncertain);
        }
        Ok(StoreObservation::Report(Box::new(status)))
    }

    async fn edit_system_jobs<R>(
        &self,
        mut edit: impl FnMut(&mut SystemJobs) -> Option<R>,
    ) -> Result<Option<R>, StateError> {
        for _ in 0..12 {
            let read = self.meta.system_jobs().await?;
            let (mut jobs, cond) = match read {
                Some(r) => (r.value.clone(), r.cond()),
                None => (SystemJobs::default(), Cond::Absent),
            };
            let Some(result) = edit(&mut jobs) else {
                return Ok(None);
            };
            match self.meta.put_system_jobs(&jobs, cond).await {
                Ok(()) => return Ok(Some(result)),
                Err(StateError::Conflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable(
            "the system jobs kept changing".into(),
        ))
    }

    async fn release_system_job(&self, id: Uuid) -> Result<(), StateError> {
        self.edit_system_jobs(|r| {
            let i = r.jobs.iter().position(|j| j.id == id)?;
            r.jobs.remove(i);
            Some(())
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn reap_system_jobs(&self) -> Result<(), StateError> {
        let Some(read) = self.meta.system_jobs().await? else {
            return Ok(());
        };
        for job in read.value.jobs {
            if job.until_ms > self.now() {
                continue;
            }
            let container = if job.reaping {
                job.container
            } else {
                self.edit_system_jobs(|r| {
                    let i = r
                        .jobs
                        .iter()
                        .position(|j| j.id == job.id && j.until_ms <= self.now())?;
                    let container = r.jobs[i].container;
                    if container.is_some() {
                        r.jobs[i].reaping = true;
                    } else {
                        r.jobs.remove(i);
                    }
                    Some(container)
                })
                .await?
                .flatten()
            };
            if let Some(container) = container
                && self.system_job_settled(container, job).await?
            {
                self.release_system_job(job.id).await?;
            }
        }
        Ok(())
    }

    async fn system_job_settled(
        &self,
        container: Uuid,
        job: SystemJob,
    ) -> Result<bool, StateError> {
        // The admission is already fenced in state. A delayed call must register locally
        // before it can receive permission to run, so absence now settles the exact job.
        if let Some(record) = self.containers.get(container).await?
            && record.value.state == ContainerState::Claimed
            && let Some(peer) = peer_of(
                record.value.address.as_deref(),
                record.value.cert_sha256.as_deref(),
            )
        {
            let path = api::paths::system_job(job.id, job.store);
            match self
                .call::<()>(container, peer, Method::GET, &path, None, CLAIM_LIMIT, true)
                .await
            {
                Ok((StatusCode::NO_CONTENT, _, _)) => return Ok(true),
                Ok((StatusCode::OK, _, _)) => return Ok(false),
                _ => {}
            }
        }
        match self.mark_gone(container, None, Caller::Request).await {
            Ok(marked) => Ok(matches!(marked, Marked::Gone)),
            Err(e) => {
                tracing::warn!(container_id = %container, error = %e,
                    "the expired system job's worker could not be checked");
                Ok(false)
            }
        }
    }

    /// The store call: save and close use an existing claim. An open or compact
    /// reserves a deployment-wide job before claiming, and runs independently of the
    /// caller so a cancelled request cannot free a job that still runs.
    pub async fn store_call(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        store: StoreId,
        verb: StoreVerb,
    ) -> Result<StoreCallAnswer, StoreCallFailed> {
        if matches!(verb, StoreVerb::Open | StoreVerb::Compact) {
            if !self.config.maintenance.enabled() {
                let _permit = self
                    .mixed_store_jobs
                    .acquire()
                    .await
                    .map_err(|_| ApiError::unavailable(2))?;
                let lease = self
                    .acquire_as(slot, owner, Instant::now() + verb.limit(), true)
                    .await?;
                return self
                    .send_store_call(slot, store, verb, &lease.value, api::paths::STORE, None)
                    .await;
            }
            return match self
                .system_store_call(slot, owner, store, verb, None, false)
                .await
            {
                Err(StoreCallFailed::Refused(e))
                    if matches!(e.reason, Some(SYSTEM_JOB_BUSY | STORE_CALL_UNANSWERED)) =>
                {
                    Err(ApiError::unavailable(2).into())
                }
                other => other,
            };
        }
        let read = self.leases.get(slot).await.map_err(db_error)?;
        match read {
            Some(l) if l.value.state == LeaseState::Warm => {
                self.send_store_call(slot, store, verb, &l.value, api::paths::STORE, None)
                    .await
            }
            _ => Ok(StoreCallAnswer {
                state: StoreCallState::Closed,
                committed: None,
                reason: None,
            }),
        }
    }

    pub(crate) async fn system_store_call(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        store: StoreId,
        verb: StoreVerb,
        request: Option<Uuid>,
        cold: bool,
    ) -> Result<StoreCallAnswer, StoreCallFailed> {
        if !self.config.maintenance.enabled() {
            return Err(ApiError::unavailable(2).into());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let fleet = self.clone();
        self.spawn(async move {
            if !tx.is_closed() {
                let result = fleet
                    .run_system_job(slot, owner, store, verb, request, cold)
                    .await;
                let _ = tx.send(result);
            }
        });
        rx.await
            .map_err(|_| ApiError::unavailable(2).with_reason(STORE_CALL_UNANSWERED))?
    }

    async fn run_system_job(
        self: &Arc<Self>,
        slot: Slot,
        owner: UserId,
        store: StoreId,
        verb: StoreVerb,
        request: Option<Uuid>,
        cold: bool,
    ) -> Result<StoreCallAnswer, StoreCallFailed> {
        let id = Uuid::now_v7();
        let busy = || ApiError::unavailable(2).with_reason(SYSTEM_JOB_BUSY);
        self.reap_system_jobs().await.map_err(db_error)?;
        self.edit_system_jobs(|r| {
            if r.jobs.len() >= SYSTEM_JOBS || r.jobs.iter().any(|j| j.store == store) {
                return None;
            }
            r.jobs.push(SystemJob {
                id,
                store,
                container: None,
                until_ms: self.now().saturating_add(JOB_RESERVATION_MS),
                started: false,
                reaping: false,
            });
            Some(())
        })
        .await
        .map_err(db_error)?
        .ok_or_else(busy)?;
        let mut path = format!("{}?job={id}", api::paths::STORE);
        if let Some(request) = request {
            path.push_str(&format!("&request={request}"));
        } else if cold {
            path.push_str("&cold=true");
        }
        let mut dispatched = false;
        let run = async {
            let lease = self
                .acquire_as(slot, owner, Instant::now() + verb.limit(), true)
                .await?;
            let Some(record) = self
                .stores
                .get(store)
                .await
                .map_err(db_error)?
                .map(|r| r.value)
            else {
                return Err(busy().into());
            };
            if record.user_id != owner
                || record.slot() != slot
                || record.deleted_at_ms.is_some()
                || (cold
                    && self
                        .observe_store(&record, false)
                        .await
                        .map_err(db_error)?
                        .context(store)
                        .0)
            {
                return Err(busy().into());
            }
            if let Some(req) = request
                && self
                    .stores
                    .snapshot_cleanup(&record)
                    .await
                    .map_err(db_error)?
                    .full_copy
                    .is_none_or(|copy| copy.request.id != req || copy.request.result.is_some())
            {
                return Err(busy().into());
            }
            let worker = lease
                .value
                .container_id
                .ok_or_else(|| ApiError::unavailable(2))?;
            self.edit_system_jobs(|r| {
                let j = r
                    .jobs
                    .iter_mut()
                    .find(|j| j.id == id && j.until_ms > self.now())?;
                j.container = Some(worker);
                j.until_ms = self.now().saturating_add(JOB_EXECUTION_MS);
                Some(())
            })
            .await
            .map_err(db_error)?
            .ok_or_else(busy)?;
            if self
                .leases
                .get(slot)
                .await
                .map_err(db_error)?
                .is_none_or(|l| l.version != lease.version)
            {
                return Err(busy().into());
            }
            dispatched = true;
            self.send_store_call(slot, store, verb, &lease.value, &path, Some(id))
                .await
        }
        .await;
        // An ordinary store answer also settles legacy workers. Without that answer,
        // the bound worker or the reaper must determine what actually happened.
        if (!dispatched || run.is_ok())
            && let Err(e) = self.release_system_job(id).await
        {
            tracing::warn!(store_id = %store, error = %e, "the system job could not be released");
        }
        run
    }

    async fn send_store_call(
        self: &Arc<Self>,
        slot: Slot,
        store: StoreId,
        verb: StoreVerb,
        lease: &Lease,
        path: &str,
        job: Option<Uuid>,
    ) -> Result<StoreCallAnswer, StoreCallFailed> {
        let (Some(id), Some(peer)) = (
            lease.container_id,
            peer_of(lease.address.as_deref(), lease.cert_sha256.as_deref()),
        ) else {
            return Err(ApiError::unavailable(2).into());
        };
        let call = StoreCall {
            store_id: store,
            verb,
        };
        let answered = self
            .call(
                id,
                peer,
                Method::POST,
                path,
                Some(&call),
                verb.limit(),
                false,
            )
            .await;
        match answered {
            Ok((StatusCode::OK, _, body)) => serde_json::from_slice(&body)
                .map_err(|_| StoreCallFailed::Refused(ApiError::unavailable(2))),
            // A parking container saves and closes every store it holds: what `save` and
            // `close` ask for happens anyway.
            Ok((StatusCode::SERVICE_UNAVAILABLE, h, _))
                if matches!(verb, StoreVerb::Save | StoreVerb::Close)
                    && h.get(knoggin_http::ctx::headers::INTERNAL_STATUS)
                        .is_some_and(|v| v == api::paths::PARKING) =>
            {
                Err(StoreCallFailed::Parking)
            }
            // A save refused for the storage allowance or the upload budget: the caller
            // learns why.
            Ok((status, h, body))
                if matches!(
                    verb,
                    StoreVerb::Save | StoreVerb::Close | StoreVerb::Compact
                ) && matches!(
                    status,
                    StatusCode::INSUFFICIENT_STORAGE | StatusCode::TOO_MANY_REQUESTS
                ) =>
            {
                let error = save_refused(status, &h, &body);
                let error = if verb == StoreVerb::Compact && status == StatusCode::TOO_MANY_REQUESTS
                {
                    error.with_reason(crate::broker::api::UPLOAD_BUDGET)
                } else {
                    error
                };
                Err(error.into())
            }
            Ok((status, _, _)) => {
                tracing::warn!(
                    kind = "store_call",
                    status = status.as_u16(),
                    "a store call was refused"
                );
                Err(ApiError::unavailable(2).into())
            }
            // Parking stands for the close only once the park is asked for.
            Err(CallFailed::Link) if verb == StoreVerb::Close => {
                if self.ask_park(slot, ParkReason::Restore).await {
                    Err(StoreCallFailed::Parking)
                } else {
                    Err(ApiError::unavailable(2).into())
                }
            }
            Err(CallFailed::Link) if job.is_some() => Err(ApiError::unavailable(2)
                .with_reason(STORE_CALL_UNANSWERED)
                .into()),
            Err(CallFailed::Link) => Err(ApiError::unavailable(2).into()),
        }
    }

    /// Asks a container to park; whether it accepted.
    pub async fn park(&self, id: Uuid, peer: Peer, reason: ParkReason) -> bool {
        matches!(
            self.call(
                id,
                peer,
                Method::POST,
                api::paths::PARK,
                Some(&ParkRequest { reason }),
                CLAIM_LIMIT,
                false
            )
            .await,
            Ok((StatusCode::ACCEPTED | StatusCode::OK, _, _))
        )
    }
}

/// A container's refusal of a store call's save, for the storage allowance (507, reason
/// `quota`) or the upload budget (429 with `Retry-After`), with the container's message.
fn save_refused(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> ApiError {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: Message,
    }
    #[derive(serde::Deserialize)]
    struct Message {
        message: String,
    }
    let message = serde_json::from_slice::<Envelope>(body)
        .map(|e| e.error.message)
        .unwrap_or_default();
    if status == StatusCode::INSUFFICIENT_STORAGE {
        return ApiError::new(Code::ResourceExhausted, message)
            .with_reason(knoggin_http::error::QUOTA);
    }
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .unwrap_or(60);
    ApiError::new(Code::RateLimited, message).with_retry_after(retry_after)
}

/// Whether the launcher reports a container as still running (or about to).
pub(crate) fn runs(info: &ContainerInfo) -> bool {
    !matches!(info.state, crate::launcher::RunState::Ended)
}

/// The back-off for abnormal ends: while three lie within the last 10 minutes, the slot's
/// requests answer `unavailable` with `Retry-After: 60`.
fn paused(lease: &Lease, now: i64) -> Option<ApiError> {
    let ends = lease.abnormal_ends(now);
    if ends.len() < 3 {
        return None;
    }
    let reason = match ends.last().map(|e| e.kind) {
        Some(EndKind::Memory) => "out_of_memory",
        _ => "crashed",
    };
    Some(ApiError::unavailable(60).with_reason(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_needs_three_ends_and_names_the_newest() {
        let mut l = Lease::default();
        l.add_abnormal_end(1_000, EndKind::Failed);
        l.add_abnormal_end(2_000, EndKind::Failed);
        assert!(paused(&l, 3_000).is_none());
        l.add_abnormal_end(3_000, EndKind::Memory);
        let e = paused(&l, 3_000).unwrap();
        assert_eq!(
            (e.code, e.reason, e.retry_after),
            (Code::Unavailable, Some("out_of_memory"), Some(60))
        );
        // It ends by itself once the oldest is 10 minutes old.
        assert!(paused(&l, 1_000 + 600_000).is_none());
    }
}
