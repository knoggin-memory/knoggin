// SPDX-License-Identifier: AGPL-3.0-only
//! The `knoggin serve` role: one user container. It listens on the
//! internal link with a certificate it made itself, proves itself in `hello`, takes one
//! user in `claim`, serves the store layer for that user behind the router token, saves
//! through [`RouterBackend`], and parks (saves, reports `parked`, returns) after its idle
//! time, on the router's `park` call or on a stop signal.
//!
//! The role never exits the process: [`serve`] returns its exit code and why it ended,
//! and `main` (or the fleet tests' fake launcher) acts on that.

mod backend;
mod routes;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use knoggin_core::StoreId;
use knoggin_core::embed::{EmbeddingProvider, ModelIdentity};
use knoggin_core::ops::{ModelState, ModelStatus};
use knoggin_core::testing::FakeProvider;
use knoggin_http::host::{BackendError, Providers, StoreHost};
use knoggin_state::record::Slot;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OnceCell, Semaphore, watch};
use tokio::time::Instant;
use uuid::Uuid;

pub use backend::RouterBackend;

use self::backend::Link;
use crate::launcher::{BuildInfo, ContainerEnv};
use crate::link::{ServerIdentity, Token, router_client, serve_tls, server_config};
use crate::lock;

/// Request bodies a container holds in flight at most.
pub const BODY_BYTES_IN_FLIGHT: u32 = 64 * 1024 * 1024;
/// While an open store has embedding work, an idle park waits at most this long after the
/// last request.
const EMBED_ALLOWANCE: Duration = Duration::from_secs(30 * 60);
/// How often an idle container whose park waits for the embedding queue looks again.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// The cloud metadata address a fenced container must not reach.
const METADATA: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 80);
/// How long one connect of the reach check may take; a timeout counts as blocked.
const REACH_TIMEOUT: Duration = Duration::from_secs(1);
/// The pause between two rounds of the reach check.
const REACH_PAUSE: Duration = Duration::from_secs(1);
/// Rounds of the reach check while something is reachable. A new pod can be open for a
/// moment until its network policies land, so one reachable round is not yet a warning.
// ponytail: fixed at 10 rounds (about 10 s per pod start on an unfenced cluster); make it a
// setting if start time on unfenced clusters turns out to matter.
const REACH_ROUNDS: u32 = 10;

/// The embedding model as the role gets it: the binary's model loop, or the fake one of
/// test mode.
pub struct ServeModel {
    /// The running model's identity.
    pub identity: ModelIdentity,
    /// The Model state; `hello` answers once it is `ready`.
    pub state: watch::Receiver<ModelState>,
    /// Filled with the two providers once they have loaded.
    pub providers: Arc<OnceCell<Providers>>,
    /// Held for the role's life when the role owns the sender (the fake model): once
    /// every sender is gone, a wait on the channel returns at once and spins.
    _keep: Option<watch::Sender<ModelState>>,
}

impl std::fmt::Debug for ServeModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeModel")
            .field("identity", &self.identity.id)
            .finish_non_exhaustive()
    }
}

impl ServeModel {
    /// The binary's model; the caller keeps the state's sender alive.
    pub fn new(
        identity: ModelIdentity,
        state: watch::Receiver<ModelState>,
        providers: Arc<OnceCell<Providers>>,
    ) -> Self {
        Self {
            identity,
            state,
            providers,
            _keep: None,
        }
    }

    /// Test mode: the fake provider on both threads, `ready` at once.
    pub fn fake() -> Self {
        let fake = FakeProvider::new();
        let identity = fake.identity().clone();
        let (tx, rx) = watch::channel(ModelState {
            state: ModelStatus::Ready,
            identity: identity.id.clone(),
            name: "Fake model".into(),
            bytes_done: None,
            bytes_total: None,
            reason: None,
        });
        let cell = OnceCell::new();
        let _ = cell.set(Providers {
            query: Arc::new(FakeProvider::new()),
            document: Arc::new(fake),
        });
        Self {
            identity,
            state: rx,
            providers: Arc::new(cell),
            _keep: Some(tx),
        }
    }
}

/// The waits of the park sequence. Tests shorten them; everything else uses the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeTimings {
    /// How long a park waits for the requests in flight before it cuts them off (30 s).
    pub drain: Duration,
    /// How often a failed park is tried again while a router's park request stands (60 s).
    pub park_retry: Duration,
    /// Time after a stop signal for draining, saving and reporting parked. The default
    /// leaves time for the listener and runtime to exit within the launcher's 120 s grace.
    pub stop_wait: Duration,
}

impl Default for ServeTimings {
    fn default() -> Self {
        Self {
            drain: Duration::from_secs(30),
            park_retry: Duration::from_secs(60),
            stop_wait: Duration::from_secs(110),
        }
    }
}

/// Start checks whose results `hello` reports as warnings. Nothing is refused for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartChecks {
    /// Addresses a fenced container must not reach: (warning name, address).
    pub must_not_reach: Vec<(&'static str, SocketAddr)>,
    /// True when the cgroup allows swap and the node has swap.
    pub swap_enabled: bool,
}

impl StartChecks {
    /// The checks of a container on Kubernetes: the cluster API at `host` and `port`
    /// (`KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`, 443 when the port is not
    /// given) and the cloud metadata address.
    pub fn kubernetes(host: &str, port: Option<&str>, swap_enabled: bool) -> Self {
        let port = port.and_then(|p| p.parse().ok()).unwrap_or(443);
        let api = host
            .parse()
            .ok()
            .map(|ip| ("cluster_api_reachable", SocketAddr::new(ip, port)));
        Self {
            must_not_reach: api
                .into_iter()
                .chain([("metadata_reachable", METADATA)])
                .collect(),
            swap_enabled,
        }
    }
}

/// Whether the container may swap: the cgroup's `memory.swap.max` is there and not `0`,
/// and `/proc/meminfo` shows a `SwapTotal` above 0. A missing file means no.
pub fn swap_enabled(swap_max: Option<&str>, meminfo: Option<&str>) -> bool {
    let cgroup = swap_max.is_some_and(|t| t.trim() != "0");
    let node = meminfo.is_some_and(|m| {
        m.lines()
            .filter_map(|l| l.strip_prefix("SwapTotal:"))
            .filter_map(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .any(|kib| kib > 0)
    });
    cgroup && node
}

/// The cgroup memory limit in bytes from the text of `memory.max`; `None` for `max` or a
/// missing file.
pub fn memory_max(text: Option<&str>) -> Option<u64> {
    text?.trim().parse().ok()
}

/// What the container role is started with. No role function reads the environment.
#[derive(Debug)]
pub struct ServeConfig {
    /// The five values the launcher set.
    pub env: ContainerEnv,
    /// This build, reported in `hello` and `status`.
    pub build: BuildInfo,
    /// Test mode, reported in `hello`.
    pub test_mode: bool,
    /// The local address of the client to the router; only the fleet tests set it.
    pub local_address: Option<IpAddr>,
    /// The embedding model.
    pub model: ServeModel,
    /// The park sequence's waits.
    pub timings: ServeTimings,
    /// Start checks whose results `hello` reports. Empty outside Kubernetes.
    pub checks: StartChecks,
    /// The cgroup memory limit in bytes, when there is one.
    pub memory_max: Option<u64>,
}

/// Why a container role ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// It saved every store and reported `parked` (or tried to).
    Parked,
    /// A pool container that was never claimed got a stop signal or a park call.
    Stopped,
    /// The broker answered `lease_lost`: it stopped at once and wrote nothing more.
    LeaseLost,
    /// It could not start or could not finish saving before its stop deadline.
    Failed,
}

/// What [`serve`] returns: the exit code for `main` and why the role ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeEnd {
    /// The process's exit code: 0 after a park or a clean stop, 1 otherwise.
    pub exit_code: i32,
    /// Why.
    pub reason: EndReason,
}

impl ServeEnd {
    fn of(reason: EndReason) -> Self {
        let exit_code = match reason {
            EndReason::Parked | EndReason::Stopped => 0,
            EndReason::LeaseLost | EndReason::Failed => 1,
        };
        Self { exit_code, reason }
    }
}

/// Where the container stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Claimed,
    Parking,
}

/// The slot a container was claimed for, and the host that serves it.
struct Claim {
    slot: Slot,
    generation: u64,
    host: Arc<StoreHost>,
    store: Router,
    idle: Duration,
    /// `limits.body_bytes`: what a body of unknown length reserves of the 64 MiB.
    body_bytes: u64,
}

/// Requests that count as activity: how many are in flight and when one last started or
/// finished.
#[derive(Debug)]
struct Activity {
    in_flight: u64,
    last: Instant,
    maintenance: u64,
    jobs: HashMap<Uuid, StoreId>,
}

/// The role's state, shared by its routes and its main loop.
pub(crate) struct Shared {
    env: ContainerEnv,
    router_token: Token,
    build: BuildInfo,
    test_mode: bool,
    model: ServeModel,
    cert_der: Vec<u8>,
    timings: ServeTimings,
    /// The cgroup memory limit; the memory budget follows the smaller of it and the claim's.
    memory_max: Option<u64>,
    /// The start checks' warnings, once they are done; `hello` answers 503 until then.
    warnings: OnceLock<Vec<String>>,
    link: Arc<Link>,
    phase: Mutex<Phase>,
    claim: OnceLock<Arc<Claim>>,
    activity: Mutex<Activity>,
    bodies: Arc<Semaphore>,
    /// A router's park request stands.
    park_reason: Mutex<Option<knoggin_state::record::ParkReason>>,
    /// Wakes the main loop: a claim, a park call, a request that finished.
    wake: Notify,
    /// True while a park cuts off the requests that outlived its wait.
    cut: watch::Sender<bool>,
    /// The last `hello` nonces, refused if sent again.
    nonces: Mutex<VecDeque<String>>,
}

/// Counts one request as activity until dropped.
pub(crate) struct ActivityGuard(Arc<Shared>);

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        {
            let mut a = lock(&self.0.activity);
            a.in_flight = a.in_flight.saturating_sub(1);
            a.last = Instant::now();
        }
        self.0.wake.notify_one();
    }
}

struct MaintenanceGuard {
    activity: ActivityGuard,
    job: Option<Uuid>,
}

impl Drop for MaintenanceGuard {
    fn drop(&mut self) {
        let mut a = lock(&self.activity.0.activity);
        a.maintenance -= 1;
        if let Some(job) = self.job {
            a.jobs.remove(&job);
        }
    }
}

impl Shared {
    fn phase(&self) -> Phase {
        *lock(&self.phase)
    }

    fn set_phase(&self, phase: Phase) {
        *lock(&self.phase) = phase;
    }

    fn begin(self: &Arc<Self>) -> ActivityGuard {
        let mut a = lock(&self.activity);
        a.in_flight += 1;
        a.last = Instant::now();
        drop(a);
        ActivityGuard(self.clone())
    }

    fn begin_maintenance(
        self: &Arc<Self>,
        job: Option<Uuid>,
        store: StoreId,
    ) -> Option<MaintenanceGuard> {
        let activity = self.begin();
        let mut a = lock(&self.activity);
        if let Some(job) = job {
            match a.jobs.entry(job) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(store);
                }
                std::collections::hash_map::Entry::Occupied(_) => return None,
            }
        }
        a.maintenance += 1;
        Some(MaintenanceGuard { activity, job })
    }

    /// Requests in flight, and when one last started or finished.
    fn activity(&self) -> (u64, Instant) {
        let a = lock(&self.activity);
        (a.in_flight, a.last)
    }

    /// Whole seconds since the last activity; 0 while a request is in flight.
    fn idle_seconds(&self) -> u64 {
        match self.activity() {
            (0, last) => last.elapsed().as_secs(),
            _ => 0,
        }
    }

    fn lease_lost(&self) -> bool {
        *self.link.lost.borrow()
    }

    /// Records the start checks' result: the names still reachable, and `swap_enabled`.
    fn checked(&self, reachable: Vec<&'static str>, swap_enabled: bool) {
        let mut warnings: Vec<String> = reachable.into_iter().map(String::from).collect();
        if swap_enabled {
            warnings.push("swap_enabled".into());
        }
        if !warnings.is_empty() {
            tracing::warn!(
                kind = "isolation_not_enforced",
                container_id = %self.env.container_id,
                warnings = %warnings.join(", "),
                "the start checks found that this container is not fenced as it should be"
            );
        }
        let _ = self.warnings.set(warnings);
    }

    /// When an idle park is due, given the last failed park.
    fn idle_at(&self, claim: &Claim, failed_at: Option<Instant>) -> Instant {
        let (in_flight, last) = self.activity();
        let since = failed_at.map_or(last, |f| f.max(last));
        if in_flight > 0 {
            Instant::now() + claim.idle
        } else {
            since + claim.idle
        }
    }

    /// Whether an idle park is due: nothing in flight for `idleSeconds`, and no store
    /// with embedding work unless 30 minutes have passed since the last request.
    fn idle_due(&self, claim: &Claim, failed_at: Option<Instant>) -> bool {
        let now = Instant::now();
        if self.phase() != Phase::Claimed || now < self.idle_at(claim, failed_at) {
            return false;
        }
        let (_, last) = self.activity();
        let queued = claim
            .host
            .report()
            .stores
            .iter()
            .any(|s| s.pending_embeddings > 0);
        !queued || now >= last + EMBED_ALLOWANCE
    }

    /// Whether a router's park request is due: at once, or a minute after a failed park.
    fn requested_due(&self, failed_at: Option<Instant>) -> bool {
        lock(&self.park_reason).is_some()
            && failed_at.is_none_or(|f| Instant::now() >= f + self.timings.park_retry)
    }

    /// When the main loop looks again by itself.
    fn next_check(&self, failed_at: Option<Instant>) -> Instant {
        let now = Instant::now();
        let mut at = now + Duration::from_secs(24 * 3600);
        if lock(&self.park_reason).is_some() {
            at = at.min(failed_at.map_or(now, |f| f + self.timings.park_retry));
        }
        if let Some(claim) = self.claim.get() {
            let idle = self.idle_at(claim, failed_at);
            at = at.min(if idle > now { idle } else { now + IDLE_RECHECK });
        }
        at
    }
}

/// The runtime `knoggin serve` runs on: multi-threaded, with at most 128 blocking
/// threads, because a user container may hold only 256 processes and threads.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(128)
        .build()
}

/// Runs the container role on `listen` (`0.0.0.0:8443` in the binary) until it parks,
/// loses its lease, or, unclaimed, gets `stop`. `stop` is the stop signal: a claimed
/// container then saves within its stop deadline.
pub async fn serve(
    listen: SocketAddr,
    config: ServeConfig,
    stop: impl Future<Output = ()> + Send,
) -> ServeEnd {
    match TcpListener::bind(listen).await {
        Ok(listener) => serve_on(listener, config, stop).await,
        Err(e) => {
            tracing::error!(kind = ?e.kind(), "the container cannot listen");
            ServeEnd::of(EndReason::Failed)
        }
    }
}

/// [`serve`] on a listener the caller bound (the fleet tests bind port 0 and read it).
pub async fn serve_on(
    listener: TcpListener,
    mut config: ServeConfig,
    stop: impl Future<Output = ()> + Send,
) -> ServeEnd {
    let checks = std::mem::take(&mut config.checks);
    let Some((shared, tls)) = build(config) else {
        return ServeEnd::of(EndReason::Failed);
    };
    // Without addresses to try the result is known at once, before `hello` can be asked.
    let checking = if checks.must_not_reach.is_empty() {
        shared.checked(Vec::new(), checks.swap_enabled);
        None
    } else {
        let s = shared.clone();
        Some(tokio::spawn(async move {
            let reachable = reach_check(&checks.must_not_reach).await;
            s.checked(reachable, checks.swap_enabled);
        }))
    };
    let (stop_server, server_stopped) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(serve_tls(
        listener,
        tls,
        routes::app(shared.clone()),
        |_| Some(()),
        async {
            let _ = server_stopped.await;
        },
    ));
    let end = drive(&shared, stop).await;
    if let Some(checking) = checking {
        checking.abort();
    }
    if let Some(claim) = shared.claim.get() {
        claim.host.shutdown();
    }
    // After a lost lease the listener stops at once: nothing it left behind may still
    // answer or upload. Otherwise the requests in flight get a few seconds.
    let graceful = end.reason != EndReason::LeaseLost && {
        let _ = stop_server.send(());
        tokio::time::timeout(Duration::from_secs(5), &mut server)
            .await
            .is_ok()
    };
    if !graceful {
        server.abort();
        let _ = server.await;
    }
    tracing::info!(
        container_id = %shared.env.container_id,
        code = end.exit_code,
        "the container ends"
    );
    end
}

fn build(config: ServeConfig) -> Option<(Arc<Shared>, Arc<rustls::ServerConfig>)> {
    let ServeConfig {
        env,
        build,
        test_mode,
        local_address,
        model,
        timings,
        checks: _,
        memory_max,
    } = config;
    let identity = ServerIdentity::for_container(env.container_id).ok()?;
    let tls = server_config(&identity).ok()?;
    let client = router_client(env.router_cert_sha256, local_address).ok()?;
    let bucket = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(crate::link::CONNECT_TIMEOUT)
        .build()
        .ok()?;
    let link = Arc::new(Link {
        client,
        bucket,
        router_url: env.router_url.trim_end_matches('/').to_owned(),
        launch: env.launch_secret.clone(),
        container_id: env.container_id,
        lost: watch::Sender::new(false),
    });
    let shared = Arc::new(Shared {
        router_token: env.launch_secret.router_token(),
        env,
        build,
        test_mode,
        model,
        cert_der: identity.cert_der().to_vec(),
        timings,
        memory_max,
        warnings: OnceLock::new(),
        link,
        phase: Mutex::new(Phase::Ready),
        claim: OnceLock::new(),
        activity: Mutex::new(Activity {
            in_flight: 0,
            maintenance: 0,
            jobs: HashMap::new(),
            last: Instant::now(),
        }),
        bodies: Arc::new(Semaphore::new(BODY_BYTES_IN_FLIGHT as usize)),
        park_reason: Mutex::new(None),
        wake: Notify::new(),
        cut: watch::Sender::new(false),
        nonces: Mutex::new(VecDeque::new()),
    });
    Some((shared, tls))
}

/// Tries a TCP connect to every address at once, each bounded by a second. Only a completed
/// connect counts as reachable. Done at the first round where nothing is reachable;
/// otherwise again after a second, at most [`REACH_ROUNDS`] rounds. Returns the names still
/// reachable in the last round.
async fn reach_check(targets: &[(&'static str, SocketAddr)]) -> Vec<&'static str> {
    let mut round = 1;
    loop {
        let reachable: Vec<&'static str> =
            futures_util::future::join_all(targets.iter().map(|&(name, address)| async move {
                let connect = tokio::time::timeout(REACH_TIMEOUT, TcpStream::connect(address));
                matches!(connect.await, Ok(Ok(_))).then_some(name)
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
        if reachable.is_empty() || round == REACH_ROUNDS {
            return reachable;
        }
        round += 1;
        tokio::time::sleep(REACH_PAUSE).await;
    }
}

/// The main loop: waits for a claim, then for a park trigger, and runs the park sequence:
/// (1) end the event streams and wait for the requests in flight, cutting off the rest;
/// (2) save every store; (3) report `parked`; (4) if a save failed, serve again.
async fn drive(s: &Arc<Shared>, stop: impl Future<Output = ()> + Send) -> ServeEnd {
    let mut lost = s.link.lost.subscribe();
    let deadline = tokio::select! {
        biased;
        _ = lost.wait_for(|l| *l) => return ServeEnd::of(EndReason::LeaseLost),
        () = stop => {
            let deadline = Instant::now() + s.timings.stop_wait;
            s.set_phase(Phase::Parking);
            Some(deadline)
        },
        reason = park_requested(s) => {
            if reason == EndReason::Stopped {
                return ServeEnd::of(reason);
            }
            None
        }
    };
    let Some(claim) = s.claim.get() else {
        return ServeEnd::of(EndReason::Stopped);
    };
    if let Some(deadline) = deadline {
        claim.host.end_event_streams();
        tokio::select! {
            biased;
            _ = lost.wait_for(|l| *l) => return ServeEnd::of(EndReason::LeaseLost),
            saved = tokio::time::timeout_at(deadline, save_before_stop(s, claim, deadline)) => {
                if saved.is_err() {
                    tracing::warn!(container_id = %s.env.container_id, "the container did not finish parking before its stop deadline");
                    return ServeEnd::of(EndReason::Failed);
                }
            }
        }
    }
    let reported = async {
        let call = s.link.parked(claim.slot);
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, call)
                .await
                .unwrap_or(false),
            None => call.await,
        }
    };
    let reported = tokio::select! {
        biased;
        _ = lost.wait_for(|l| *l) => return ServeEnd::of(EndReason::LeaseLost),
        reported = reported => reported,
    };
    if !reported {
        tracing::warn!(container_id = %s.env.container_id, "parked could not be reported");
    }
    if s.lease_lost() {
        return ServeEnd::of(EndReason::LeaseLost);
    }
    ServeEnd::of(EndReason::Parked)
}

async fn park_requested(s: &Arc<Shared>) -> EndReason {
    let mut failed_at: Option<Instant> = None;
    loop {
        let wake_at = s.next_check(failed_at);
        tokio::select! {
            () = s.wake.notified() => {}
            () = tokio::time::sleep_until(wake_at) => {}
        }
        let Some(claim) = s.claim.get().cloned() else {
            // A pool container holds nothing: it leaves at once.
            if lock(&s.park_reason).is_some() {
                return EndReason::Stopped;
            }
            continue;
        };
        if !(s.requested_due(failed_at) || s.idle_due(&claim, failed_at)) {
            continue;
        }
        tracing::info!(container_id = %s.env.container_id, slot = %claim.slot, "parking");
        s.set_phase(Phase::Parking);
        claim.host.end_event_streams();
        // A move leaves the store live. Let admitted requests finish under their own
        // time limits. The lease and shutdown deadlines still govern the container.
        while matches!(claim.slot, Slot::Store(_))
            && *lock(&s.park_reason) == Some(knoggin_state::record::ParkReason::Moved)
            && s.activity().0 > 0
        {
            s.wake.notified().await;
        }
        if park(s, &claim).await {
            return EndReason::Parked;
        }
        // Step 4: serve again, and try again at the next idle moment or every minute
        // while a router's park request stands.
        tracing::warn!(container_id = %s.env.container_id, "a park failed; serving again");
        failed_at = Some(Instant::now());
        s.cut.send_replace(false);
        s.set_phase(Phase::Claimed);
    }
}

/// Steps 1 and 2 of an ordinary park. Resume service when maintenance is still active.
async fn park(s: &Arc<Shared>, claim: &Claim) -> bool {
    let deadline = Instant::now() + s.timings.drain;
    while s.activity().0 > 0 && Instant::now() < deadline {
        tokio::select! {
            () = s.wake.notified() => {}
            () = tokio::time::sleep_until(deadline) => {}
        }
    }
    // Maintenance can be waiting for an open that survives its HTTP request. Save
    // only after that load and any copy have settled, or resume service and try again.
    if lock(&s.activity).maintenance > 0 {
        return false;
    }
    if s.activity().0 > 0 {
        s.cut.send_replace(true);
    }
    claim
        .host
        .save_all()
        .await
        .into_iter()
        .all(|(_, e)| e == BackendError::Deleted)
}

async fn save_before_stop(s: &Shared, claim: &Claim, deadline: Instant) {
    let requests = || {
        let activity = lock(&s.activity);
        activity.in_flight > activity.maintenance
    };
    let drain_until = (Instant::now() + s.timings.drain).min(deadline);
    while requests() && Instant::now() < drain_until {
        tokio::select! {
            () = s.wake.notified() => {}
            () = tokio::time::sleep_until(drain_until) => {}
        }
    }
    if requests() {
        s.cut.send_replace(true);
    }
    if lock(&s.activity).maintenance == 0 {
        claim.host.save_all_retrying().await;
        return;
    }
    // Opening entries are absent from the first pass. An open or copy keeps its guard
    // and admission until it settles, while ready siblings can save on their own.
    tokio::join!(claim.host.save_all_retrying(), async {
        while lock(&s.activity).maintenance > 0 {
            s.wake.notified().await;
        }
        // Catch the stores that finished loading after the first pass started.
        claim.host.save_all_retrying().await;
    });
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn swap_needs_both_the_cgroup_and_the_node() {
        let swap =
            "MemTotal:        8000000 kB\nSwapTotal:       2097148 kB\nSwapFree: 2097148 kB\n";
        let no_swap = "MemTotal:        8000000 kB\nSwapTotal:             0 kB\n";
        assert!(swap_enabled(Some("max\n"), Some(swap)));
        assert!(swap_enabled(Some("1048576\n"), Some(swap)));
        assert!(
            !swap_enabled(Some("0\n"), Some(swap)),
            "the cgroup allows none"
        );
        assert!(
            !swap_enabled(None, Some(swap)),
            "no swap file in the cgroup"
        );
        assert!(
            !swap_enabled(Some("max\n"), Some(no_swap)),
            "the node has none"
        );
        assert!(!swap_enabled(Some("max\n"), None));
        assert!(!swap_enabled(None, None));
    }

    #[test]
    fn memory_max_is_a_number_or_nothing() {
        assert_eq!(memory_max(Some("1610612736\n")), Some(1_610_612_736));
        assert_eq!(memory_max(Some("max\n")), None);
        assert_eq!(memory_max(None), None);
    }

    #[test]
    fn on_kubernetes_the_cluster_api_and_the_metadata_address_are_checked() {
        let checks = StartChecks::kubernetes("10.96.0.1", Some("6443"), true);
        assert_eq!(
            checks.must_not_reach,
            [
                ("cluster_api_reachable", "10.96.0.1:6443".parse().unwrap()),
                ("metadata_reachable", "169.254.169.254:80".parse().unwrap()),
            ]
        );
        assert!(checks.swap_enabled);
        let checks = StartChecks::kubernetes("fd00::1", None, false);
        assert_eq!(
            checks.must_not_reach[0],
            ("cluster_api_reachable", "[fd00::1]:443".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn a_closed_port_is_blocked_at_once() {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let started = Instant::now();
        assert!(
            reach_check(&[("metadata_reachable", address)])
                .await
                .is_empty()
        );
        assert!(started.elapsed() < REACH_PAUSE, "no second round");
    }

    #[tokio::test]
    async fn an_address_that_closes_after_two_rounds_gives_no_warning() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let _ = listener.accept().await;
            }
        });
        let started = Instant::now();
        assert!(
            reach_check(&[("cluster_api_reachable", address)])
                .await
                .is_empty()
        );
        let took = started.elapsed();
        assert!(took >= REACH_PAUSE * 2, "three rounds, {took:?}");
        assert!(took < REACH_PAUSE * 4, "{took:?}");
    }
}
