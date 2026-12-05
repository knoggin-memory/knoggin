// SPDX-License-Identifier: AGPL-3.0-only
//! The router's lease, claim, "Mark gone", pool, reconcile, rollout and forwarding rules
//! run against stub containers that the fake
//! launcher starts in this process, over one shared in-memory state database.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use futures_util::StreamExt;
use http::{StatusCode, header};
use http_body_util::BodyExt;
use knoggin_core::{StoreId, UserId};
use knoggin_http::ctx::{CredentialKind, CredentialRef, Permissions, Serving};
use knoggin_http::{Code, RequestContext};
use knoggin_server::admin::{Admin, RetireBefore, STOP_ALL_WAIT, StopAll, stop_all};
use knoggin_server::launcher::{
    BuildInfo, ContainerInfo, ContainerSpec, LaunchError, LaunchHandle, Launcher, LogLevel,
};
use knoggin_server::lease::{Caller, Fleet, FleetConfig, Marked};
use knoggin_server::link::api::{ClaimLimits, ClaimSettings};
use knoggin_server::link::{InternalSecret, ServerIdentity};
use knoggin_server::reconcile::Reconciler;
use knoggin_server::router::forward::{Timing, forwarder};
use knoggin_server::settings::ContainerSettings;
use knoggin_server::storage::MemoryStorage;
use knoggin_server::testing::{Behaviour, FakeLauncher, FlakyDb, StubControl, stub_runner};
use knoggin_state::record::{
    BuildSpec, ContainerState, Lease, LeaseState, ParkReason, Slot, StopReason,
};
use knoggin_state::testing::{TestClock, test_field_keys};
use knoggin_state::{
    Containers, Item, Leases, LocalFileDb, Members, Meta, NewStore, NewUser, StateDb, StateError,
    Stores, Users, Write,
};
use tower::ServiceExt;
use uuid::Uuid;

const BUILD: &str = "0.1.0";

struct World {
    clock: TestClock,
    db: Arc<dyn StateDb>,
    /// The same database, whose writes a test can make fail.
    flaky: Arc<FlakyDb>,
    launcher: Arc<FakeLauncher>,
    control: Arc<StubControl>,
    storage: Arc<MemoryStorage>,
}

impl World {
    async fn new() -> Self {
        let clock = TestClock::new();
        clock.advance(1_800_000_000_000);
        let flaky = FlakyDb::new(Arc::new(LocalFileDb::in_memory(clock.clock())));
        let db: Arc<dyn StateDb> = flaky.clone();
        let control = Arc::new(StubControl::default());
        let launcher = FakeLauncher::new(stub_runner(BUILD, true, control.clone()), clock.clock());
        let storage = Arc::new(MemoryStorage::start(clock.clock()).await.unwrap());
        Self {
            clock,
            db,
            flaky,
            launcher,
            control,
            storage,
        }
    }

    fn fleet(&self, build: &str, one_host: bool, f: impl FnOnce(&mut FleetConfig)) -> Arc<Fleet> {
        self.fleet_on(self.launcher.clone(), build, one_host, f)
    }

    /// The same, over another launcher.
    fn fleet_on(
        &self,
        launcher: Arc<dyn Launcher>,
        build: &str,
        one_host: bool,
        f: impl FnOnce(&mut FleetConfig),
    ) -> Arc<Fleet> {
        let pin = ServerIdentity::for_container(Uuid::now_v7()).unwrap().pin();
        let mut config = FleetConfig {
            maintenance: knoggin_server::testing::hosted_maintenance(),
            router_id: Uuid::now_v7(),
            build: BuildInfo::new(build),
            spec: String::new(),
            one_host,
            test_mode: true,
            containers: ContainerSettings {
                pool_target: 0,
                claim_wait_ms: 8_000,
                ..ContainerSettings::default()
            },
            claim: ClaimSettings {
                idle_seconds: 600,
                memory_limit_bytes: 1 << 30,
                public_url: "http://127.0.0.1:1".into(),
                source_url: "https://example.invalid".into(),
                limits: ClaimLimits {
                    body_bytes: 10 << 20,
                    request_timeout_ms: 30_000,
                    store_concurrency: 64,
                },
            },
            secret: InternalSecret::from_bytes([7u8; 32]),
            router_url: "https://127.0.0.1:1".into(),
            router_pin: pin,
            log_level: LogLevel::Info,
            allow_downgrade: false,
            namespace: None,
            shared_apps_per_user: 5,
        };
        f(&mut config);
        Fleet::new(
            config,
            self.db.clone(),
            Arc::new(test_field_keys()),
            launcher,
            Arc::new(self.storage.without_delete()),
            self.clock.clock(),
        )
        .unwrap()
    }

    fn leases(&self) -> Leases {
        Leases::new(self.db.clone())
    }

    fn containers(&self) -> Containers {
        Containers::new(self.db.clone())
    }

    /// An app of `owner`, isolated or shared as asked, written through the state layer.
    async fn app(
        &self,
        owner: UserId,
        isolated: bool,
        shared: bool,
    ) -> knoggin_state::record::StoreRecord {
        let stores = Stores::new(self.db.clone(), Arc::new(test_field_keys()));
        let id = StoreId::from_uuid(Uuid::now_v7());
        let new = NewStore {
            id,
            name: knoggin_core::Sensitive::new(id.to_string()),
        };
        stores
            .create_app(owner, new, self.clock.now())
            .await
            .unwrap();
        let (_, after) = stores
            .update(owner, id, |r| {
                r.isolated = isolated;
                r.shared = shared;
                Ok::<_, knoggin_state::StateError>(())
            })
            .await
            .unwrap();
        after.value
    }

    async fn lease_of(&self, slot: Slot) -> Lease {
        self.leases()
            .get(slot)
            .await
            .unwrap()
            .map(|l| l.value)
            .unwrap_or_default()
    }

    async fn lease(&self, user: UserId) -> Lease {
        self.leases()
            .get(Slot::User(user))
            .await
            .unwrap()
            .map(|l| l.value)
            .unwrap_or_default()
    }

    async fn state(&self, id: Uuid) -> ContainerState {
        self.containers()
            .get(id)
            .await
            .unwrap()
            .unwrap()
            .value
            .state
    }

    async fn count(&self, state: ContainerState) -> usize {
        self.containers()
            .list()
            .await
            .unwrap()
            .iter()
            .filter(|c| c.value.state == state)
            .count()
    }
}

fn user() -> UserId {
    UserId::from_uuid(Uuid::now_v7())
}

async fn warm(fleet: &Arc<Fleet>, user: UserId) -> Uuid {
    let l = fleet
        .acquire(Slot::User(user), user, Duration::from_secs(8))
        .await
        .unwrap();
    assert_eq!(l.value.state, LeaseState::Warm);
    l.value.container_id.unwrap()
}

async fn wait_ready(world: &World, n: usize) {
    for _ in 0..80 {
        if world.count(ContainerState::Ready).await >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("no ready container");
}

#[tokio::test]
async fn two_routers_race_to_claim_one_user_and_both_are_served() {
    let w = World::new().await;
    let (a, b) = (w.fleet(BUILD, true, |_| {}), w.fleet(BUILD, true, |_| {}));
    let u = user();
    let (x, y) = tokio::join!(
        a.acquire(Slot::User(u), u, Duration::from_secs(8)),
        b.acquire(Slot::User(u), u, Duration::from_secs(8))
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(x.value.container_id, y.value.container_id);
    let lease = w.lease(u).await;
    assert_eq!(lease.claims(w.clock.now()), 1, "exactly one claim won");
    assert_eq!(w.count(ContainerState::Claimed).await, 1);
}

/// Log lines written into a shared buffer.
#[derive(Clone, Default)]
struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_hello_with_start_check_warnings_still_gives_a_ready_container() {
    // The current-thread runtime runs the fleet's tasks on this thread, so they see the
    // local recorder and subscriber.
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let count = |check: &str| {
        let prefix = format!("knoggin_isolation_warnings_total{{check=\"{check}\"}} ");
        metrics
            .render()
            .lines()
            .find_map(|l| l.strip_prefix(prefix.as_str())?.parse::<u64>().ok())
    };
    let lines = || {
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter(|l| l.contains(" WARN ") && l.contains("isolation_not_enforced"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    let w = World::new().await;
    *w.control.warnings.lock().unwrap() =
        vec!["cluster_api_reachable".into(), "swap_enabled".into()];
    let f = w.fleet(BUILD, true, |c| c.namespace = Some("knoggin-users".into()));
    // Two containers start with the same warnings, within one log window.
    for _ in 0..2 {
        let spec = BuildSpec {
            build: BUILD.into(),
            spec: String::new(),
        };
        assert!(f.launch(spec).await.unwrap());
    }
    wait_ready(&w, 2).await;
    assert_eq!(w.count(ContainerState::Ready).await, 2);
    // The report runs right after the record turns ready; let the launch tasks finish.
    for _ in 0..80 {
        if count("swap_enabled") == Some(2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(count("cluster_api_reachable"), Some(2));
    assert_eq!(count("swap_enabled"), Some(2));
    assert_eq!(count("metadata_reachable"), None);
    let logged = lines();
    assert_eq!(logged.len(), 2, "{logged:?}");
    assert!(
        logged[0].contains(
            "a user container can reach the cluster API. NetworkPolicy is not enforced in \
             namespace knoggin-users"
        ),
        "{logged:?}"
    );
    assert!(
        logged[1].contains("a user container may swap."),
        "{logged:?}"
    );
}

#[tokio::test]
async fn a_router_off_kubernetes_ignores_start_check_warnings() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let w = World::new().await;
    *w.control.warnings.lock().unwrap() = vec!["cluster_api_reachable".into()];
    let f = w.fleet(BUILD, true, |_| {});
    warm(&f, user()).await;
    assert_eq!(w.count(ContainerState::Claimed).await, 1);
    assert!(
        !metrics
            .render()
            .contains("knoggin_isolation_warnings_total"),
        "{}",
        metrics.render()
    );
}

#[tokio::test]
async fn two_routers_claim_one_ready_container_for_two_users_and_the_loser_keeps_it() {
    let w = World::new().await;
    let (a, b) = (w.fleet(BUILD, true, |_| {}), w.fleet(BUILD, true, |_| {}));
    assert!(
        a.launch(BuildSpec {
            build: BUILD.into(),
            spec: String::new()
        })
        .await
        .unwrap()
    );
    wait_ready(&w, 1).await;
    w.launcher.refuse.store(true, Ordering::Relaxed);
    let (u1, u2) = (user(), user());
    let (x, y) = tokio::join!(
        a.acquire(Slot::User(u1), u1, Duration::from_secs(2)),
        b.acquire(Slot::User(u2), u2, Duration::from_secs(2))
    );
    assert!(x.is_ok() != y.is_ok(), "exactly one user got the container");
    let named = [w.lease(u1).await, w.lease(u2).await]
        .iter()
        .filter(|l| l.state != LeaseState::Parked)
        .count();
    assert_eq!(named, 1);
    assert_eq!(
        w.count(ContainerState::Claimed).await,
        1,
        "the loser did not mark it gone"
    );
}

#[tokio::test]
async fn while_the_launcher_starts_another_build_a_waiting_request_launches_once_a_minute() {
    let w = World::new().await;
    // One host: the launcher's containers report 0.2.0, the router is 0.1.0.
    w.launcher
        .set_runner(stub_runner("0.2.0", true, w.control.clone()));
    let f = w.fleet(BUILD, true, |_| {});
    let e = {
        let u = user();
        f.acquire(Slot::User(u), u, Duration::from_secs(4))
    }
    .await
    .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    // The first launch shows the other build; after it, one launch in the minute.
    let launched = w.launcher.handles().len();
    assert!((1..=2).contains(&launched), "{launched} launches");
}

#[tokio::test]
async fn waiting_requests_share_one_listing_of_the_container_records() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    // No container comes: every request looks again every 250 ms for 2 seconds.
    w.launcher.refuse.store(true, Ordering::Relaxed);
    let before = w.flaky.queries.load(Ordering::Relaxed);
    let waits = (0..20).map(|_| {
        let u = user();
        f.acquire(Slot::User(u), u, Duration::from_secs(2))
    });
    for r in futures_util::future::join_all(waits).await {
        assert_eq!(r.unwrap_err().code, Code::Unavailable);
    }
    // 20 requests looking 8 times each would list 160 times.
    let lists = w.flaky.queries.load(Ordering::Relaxed) - before;
    assert!(lists <= 20, "{lists} listings");
}

#[tokio::test]
async fn a_failed_claim_marks_the_container_gone_and_does_not_count_against_the_user() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 1_500);
    w.control.refuse_claim.store(true, Ordering::Relaxed);
    let u = user();
    let e = f
        .acquire(Slot::User(u), u, Duration::from_millis(1_500))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    let lease = w.lease(u).await;
    assert_eq!(lease.claims(w.clock.now()), 0);
    assert!(lease.abnormal_ends(w.clock.now()).is_empty());
    let gone = w.containers().list().await.unwrap();
    assert!(
        gone.iter()
            .any(|c| c.value.stop_reason() == Some(StopReason::ClaimFailed))
    );
}

#[tokio::test]
async fn a_claim_after_the_generation_was_set_back_still_rises_above_the_clock() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let mut back = Lease::default();
    back.generation = 3;
    w.leases()
        .put(Slot::User(u), &back, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    warm(&f, u).await;
    let g = w.lease(u).await.generation;
    assert!(g >= u64::try_from(w.clock.now() / 1000).unwrap(), "{g}");
}

#[tokio::test]
async fn three_abnormal_ends_pause_the_user_and_the_pause_ends_by_itself() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    for memory in [false, false, true] {
        let id = warm(&f, u).await;
        w.launcher.kill(&w.launcher.handle_of(id).unwrap(), memory);
        assert_eq!(
            f.mark_gone(id, None, Caller::Request).await.unwrap(),
            Marked::Gone
        );
    }
    let e = f
        .acquire(Slot::User(u), u, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::Unavailable, Some("out_of_memory"), Some(60))
    );
    w.clock.advance(600_001);
    warm(&f, u).await;
}

#[tokio::test]
async fn a_hung_container_stopped_by_a_router_counts_as_an_abnormal_end() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    // The stop ends it cleanly, but the record's reason decides.
    let m = f
        .mark_gone(id, Some(StopReason::Unresponsive), Caller::Request)
        .await
        .unwrap();
    assert_eq!(m, Marked::Gone);
    let ends = w.lease(u).await.abnormal_ends(w.clock.now());
    assert_eq!(ends.len(), 1);
}

#[tokio::test]
async fn a_container_that_parks_after_every_request_caps_its_user_at_the_seventh_claim() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    for _ in 0..6 {
        let id = warm(&f, u).await;
        let c = w.containers().get(id).await.unwrap().unwrap().value;
        let peer = knoggin_server::link::Peer {
            address: c.address.unwrap().parse().unwrap(),
            pin: c.cert_sha256.unwrap().parse().unwrap(),
        };
        assert!(f.park(id, peer, ParkReason::Lifetime).await);
        f.finish_parked(id).await.unwrap();
        assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    }
    let e = f
        .acquire(Slot::User(u), u, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::Unavailable, Some("crashed"), Some(60))
    );
    warm(&f, user()).await;
}

#[tokio::test]
async fn with_the_launcher_unreachable_mark_gone_frees_no_lease() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    w.launcher.unreachable.store(true, Ordering::Relaxed);
    assert!(
        f.mark_gone(id, Some(StopReason::Unresponsive), Caller::Request)
            .await
            .is_err()
    );
    assert_eq!(w.lease(u).await.state, LeaseState::Warm);
    let c = w.containers().get(id).await.unwrap().unwrap().value;
    assert_eq!(
        c.stop_reason(),
        None,
        "the launcher could not even be asked"
    );
    // A failed stop keeps the reason; the loop asks again.
    w.launcher.unreachable.store(false, Ordering::Relaxed);
    w.launcher.fail_stop.store(true, Ordering::Relaxed);
    assert!(
        f.mark_gone(id, Some(StopReason::Unresponsive), Caller::Request)
            .await
            .is_err()
    );
    assert_eq!(w.lease(u).await.state, LeaseState::Warm);
    let c = w.containers().get(id).await.unwrap().unwrap().value;
    assert_eq!(c.stop_reason(), Some(StopReason::Unresponsive));
    w.launcher.fail_stop.store(false, Ordering::Relaxed);
    let mut r = Reconciler::default();
    f.take_leadership().await.unwrap();
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.launcher.running(), 0, "the loop repeated the stop");
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
}

#[tokio::test]
async fn reconcile_resolves_stuck_claims_and_leaves_a_launch_in_progress_alone() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    // A router that died after the claim call: the lease stays claiming.
    let read = w.leases().get(Slot::User(u)).await.unwrap().unwrap();
    let mut stuck = read.value.clone();
    stuck.set_state(LeaseState::Claiming, w.clock.now());
    w.leases()
        .put(Slot::User(u), &stuck, read.cond())
        .await
        .unwrap();
    // A launch in progress: a starting record of a moment ago.
    let starting = knoggin_state::record::Container::starting(
        Uuid::now_v7(),
        BUILD.into(),
        String::new(),
        w.clock.now(),
        i64::MAX,
    );
    w.containers()
        .put(&starting, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(
        w.lease(u).await.state,
        LeaseState::Claiming,
        "not yet 60 seconds"
    );
    w.clock.advance(61_000);
    f.pass(&mut r).await.unwrap();
    let l = w.lease(u).await;
    assert_eq!((l.state, l.container_id), (LeaseState::Warm, Some(id)));
    let s = w
        .containers()
        .get(starting.id)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        s.state,
        ContainerState::Starting,
        "a launch in progress is not touched"
    );
    w.clock.advance(120_000);
    f.pass(&mut r).await.unwrap();
    let s = w
        .containers()
        .get(starting.id)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(s.state, ContainerState::Gone);
}

#[tokio::test]
async fn a_starting_record_whose_launch_never_happened_ends_and_claims_go_on() {
    let w = World::new().await;
    // ECS: a task the launcher does not know is not ended on the request path.
    let f = w.fleet(BUILD, false, |_| {});
    // A router died between writing `starting` and calling `launch`.
    let orphan = knoggin_state::record::Container::starting(
        Uuid::now_v7(),
        BUILD.into(),
        String::new(),
        w.clock.now(),
        i64::MAX,
    );
    w.containers()
        .put(&orphan, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    let u = user();
    let e = f
        .acquire(Slot::User(u), u, Duration::from_millis(600))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable, "claims wait for the start");
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    w.clock.advance(121_000);
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    let c = w.containers().get(orphan.id).await.unwrap().unwrap().value;
    assert_eq!(c.state, ContainerState::Gone);
    warm(&f, u).await;
}

#[tokio::test]
async fn the_reconcile_loop_ends_a_stuck_start_after_the_start_limit_setting() {
    let w = World::new().await;
    let f = w.fleet(BUILD, false, |c| c.containers.start_seconds = 300);
    let orphan = knoggin_state::record::Container::starting(
        Uuid::now_v7(),
        BUILD.into(),
        String::new(),
        w.clock.now(),
        i64::MAX,
    );
    w.containers()
        .put(&orphan, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    // Past the default 120 seconds, within the 300 set.
    w.clock.advance(121_000);
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.state(orphan.id).await, ContainerState::Starting);
    w.clock.advance(180_000);
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.state(orphan.id).await, ContainerState::Gone);
}

/// A launcher whose containers start but never report an address.
#[derive(Debug)]
struct NoAddress;

#[async_trait::async_trait]
impl Launcher for NoAddress {
    async fn launch(&self, _: &ContainerSpec) -> Result<LaunchHandle, LaunchError> {
        Ok(LaunchHandle("no-address".into()))
    }
    async fn describe(&self, _: &[LaunchHandle]) -> Result<Vec<ContainerInfo>, LaunchError> {
        Ok(vec![])
    }
    async fn list(&self) -> Result<Vec<ContainerInfo>, LaunchError> {
        Ok(vec![])
    }
    async fn stop(&self, _: &LaunchHandle, _: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn the_pool_waits_for_a_launch_as_long_as_the_start_limit_setting() {
    let w = World::new().await;
    // On one host a container the launcher does not know is gone at once, so the record
    // shows when the launch was given up.
    let f = w.fleet_on(Arc::new(NoAddress), BUILD, true, |c| {
        c.containers.start_seconds = 300;
    });
    assert!(
        f.launch(BuildSpec {
            build: BUILD.into(),
            spec: String::new()
        })
        .await
        .unwrap()
    );
    let id = w.containers().list().await.unwrap()[0].value.id;
    // Past the default 120 seconds, within the 300 set.
    tokio::time::sleep(Duration::from_secs(121)).await;
    assert_eq!(w.state(id).await, ContainerState::Starting);
    tokio::time::sleep(Duration::from_secs(178)).await;
    assert_eq!(w.state(id).await, ContainerState::Starting);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(w.state(id).await, ContainerState::Gone);
}

#[tokio::test]
async fn a_step_the_state_database_fails_does_not_stop_the_pass() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.pool_target = 1);
    let u = user();
    let id = warm(&f, u).await;
    // The lifetime step must ask this lease to park, and every lease write fails.
    let rec = w.containers().get(id).await.unwrap().unwrap();
    let mut old = rec.value.clone();
    old.retire_at_ms = 0;
    w.containers().put(&old, rec.cond()).await.unwrap();
    *w.flaky.fail.lock().unwrap() = Some("lease#");
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), None);
    // The pool step after it still ran.
    wait_ready(&w, 1).await;
    *w.flaky.fail.lock().unwrap() = None;
}

#[tokio::test]
async fn a_pass_with_the_launcher_unreachable_skips_its_steps_and_does_the_rest() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.pool_target = 1);
    // A container that died (finding it needs the launcher's list).
    let (dead_user, alive_user) = (user(), user());
    let dead = warm(&f, dead_user).await;
    w.launcher.kill(&w.launcher.handle_of(dead).unwrap(), false);
    // A warm lease whose container record is gone and an hour old (lease and cleanup passes).
    let lost = warm(&f, alive_user).await;
    let rec = w.containers().get(lost).await.unwrap().unwrap();
    let mut gone = rec.value.clone();
    gone.state = ContainerState::Gone;
    gone.gone_ms = Some(w.clock.now() - 3_600_001);
    w.containers().put(&gone, rec.cond()).await.unwrap();
    // A start past its limit (the stuck-start pass).
    let stuck = knoggin_state::record::Container::starting(
        Uuid::now_v7(),
        BUILD.into(),
        String::new(),
        w.clock.now() - 121_000,
        i64::MAX,
    );
    w.containers()
        .put(&stuck, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    let launched = w.launcher.handles().len();
    w.launcher.unreachable.store(true, Ordering::Relaxed);
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    // Done without the launcher: the lease parked, the old record deleted.
    assert_eq!(w.lease(alive_user).await.state, LeaseState::Parked);
    assert!(w.containers().get(lost).await.unwrap().is_none());
    // Skipped: no container marked gone, no start ended, no pool launch.
    assert_eq!(w.lease(dead_user).await.state, LeaseState::Warm);
    assert_eq!(w.state(dead).await, ContainerState::Claimed);
    assert_eq!(w.state(stuck.id).await, ContainerState::Starting);
    assert_eq!(w.launcher.handles().len(), launched);
    // With the launcher back, the next pass does them.
    w.launcher.unreachable.store(false, Ordering::Relaxed);
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.lease(dead_user).await.state, LeaseState::Parked);
    assert_eq!(w.state(stuck.id).await, ContainerState::Gone);
    // That pass still counted the start; the next one fills the pool.
    f.pass(&mut r).await.unwrap();
    wait_ready(&w, 1).await;
}

#[tokio::test]
async fn a_stuck_claim_whose_container_reports_another_generation_is_marked_gone() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    // The lease names a later claim than the one the container took, a minute ago.
    let read = w.leases().get(Slot::User(u)).await.unwrap().unwrap();
    let mut stuck = read.value.clone();
    stuck.set_state(LeaseState::Claiming, w.clock.now() - 61_000);
    stuck.generation += 1;
    w.leases()
        .put(Slot::User(u), &stuck, read.cond())
        .await
        .unwrap();
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    let c = w.containers().get(id).await.unwrap().unwrap().value;
    assert_eq!(
        (c.state, c.stop_reason()),
        (ContainerState::Gone, Some(StopReason::ClaimFailed))
    );
    let l = w.lease(u).await;
    assert_eq!(l.state, LeaseState::Parked);
    assert!(
        l.abnormal_ends(w.clock.now()).is_empty(),
        "it was never warm"
    );
}

#[tokio::test]
async fn a_container_that_ignores_park_is_stopped_after_two_hours() {
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    f.request_park(Slot::User(u), ParkReason::Restore)
        .await
        .unwrap();
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(
        w.lease(u).await.state,
        LeaseState::Warm,
        "asked, and ignored"
    );
    // The limit is 2 hours; the test clock moves past it (the bucket answers).
    w.clock.advance(2 * 3_600_000 + 1);
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    let c = w.containers().get(id).await.unwrap().unwrap().value;
    assert_eq!(
        (c.state, c.stop_reason()),
        (ContainerState::Gone, Some(StopReason::ParkTimeout))
    );
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    assert_eq!(w.launcher.running(), 0);
}

/// A launcher whose `list` takes `delay`; it counts the lists begun and those dropped
/// before they finished.
#[derive(Debug)]
struct SlowList {
    delay: Duration,
    begun: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

struct Unfinished(Arc<AtomicUsize>, bool);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl Launcher for SlowList {
    async fn launch(&self, _: &ContainerSpec) -> Result<LaunchHandle, LaunchError> {
        Err(LaunchError::Refused("test"))
    }
    async fn describe(&self, _: &[LaunchHandle]) -> Result<Vec<ContainerInfo>, LaunchError> {
        Ok(vec![])
    }
    async fn list(&self) -> Result<Vec<ContainerInfo>, LaunchError> {
        self.begun.fetch_add(1, Ordering::SeqCst);
        let mut guard = Unfinished(self.dropped.clone(), false);
        tokio::time::sleep(self.delay).await;
        guard.1 = true;
        Ok(vec![])
    }
    async fn stop(&self, _: &LaunchHandle, _: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_pass_longer_than_the_leader_record_keeps_it_renewed_and_ends_on_loss_or_stop() {
    let w = World::new().await;
    let slow = Arc::new(SlowList {
        delay: Duration::from_secs(45),
        begun: AtomicUsize::new(0),
        dropped: Arc::new(AtomicUsize::new(0)),
    });
    let a = w.fleet_on(slow.clone(), BUILD, true, |_| {});
    let b = w.fleet(BUILD, true, |_| {});
    let meta = Meta::new(w.db.clone());
    // The test clock follows Tokio's paused time.
    let pass_time = |secs: u64| {
        let clock = w.clock.clone();
        async move {
            for _ in 0..secs {
                tokio::time::sleep(Duration::from_secs(1)).await;
                clock.advance(1_000);
            }
        }
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(knoggin_server::reconcile::run(
        a.clone(),
        None,
        None,
        async {
            let _ = stopped.await;
        },
    ));
    // A pass of 45 seconds outlives the record's 30: it is renewed meanwhile.
    pass_time(35).await;
    assert_eq!(
        slow.begun.load(Ordering::SeqCst),
        1,
        "the pass is in its list"
    );
    assert!(
        !b.take_leadership().await.unwrap(),
        "the record is still held"
    );
    let leader = meta.leader().await.unwrap().unwrap().value;
    assert_eq!(leader.router_id, a.config().router_id.to_string());
    assert!(leader.until_ms > w.clock.now());
    // Another router takes the record: the next renewal fails and the pass stops.
    let other = knoggin_state::record::Leader {
        router_id: "other".into(),
        build: "9.0.0".into(),
        until_ms: w.clock.now() + 600_000,
    };
    meta.put_leader(&other, knoggin_state::Cond::Any)
        .await
        .unwrap();
    pass_time(11).await;
    assert_eq!(
        slow.dropped.load(Ordering::SeqCst),
        1,
        "the pass was given up"
    );
    assert!(!task.is_finished());
    // It leads again once that record has expired, and a stop ends its pass at once.
    let expired = knoggin_state::record::Leader {
        until_ms: w.clock.now() - 1,
        ..other
    };
    meta.put_leader(&expired, knoggin_state::Cond::Any)
        .await
        .unwrap();
    pass_time(11).await;
    assert_eq!(slow.begun.load(Ordering::SeqCst), 2);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_millis(100), task)
        .await
        .expect("the stop was seen in the middle of the pass")
        .unwrap();
    assert_eq!(slow.dropped.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_container_the_launcher_stops_listing_is_marked_gone_on_the_second_pass() {
    let w = World::new().await;
    let f = w.fleet(BUILD, false, |_| {});
    Meta::new(w.db.clone())
        .put_rollout(
            &knoggin_state::record::Rollout {
                claim: BuildSpec {
                    build: BUILD.into(),
                    spec: String::new(),
                },
                desired: BuildSpec {
                    build: BUILD.into(),
                    spec: String::new(),
                },
                retire_before_ms: None,
                launches_stopped: false,
            },
            knoggin_state::Cond::Absent,
        )
        .await
        .unwrap();
    let u = user();
    let id = warm(&f, u).await;
    w.launcher.forget(&w.launcher.handle_of(id).unwrap());
    // On ECS the request path leaves an unknown task alone.
    assert_eq!(
        f.mark_gone(id, None, Caller::Request).await.unwrap(),
        Marked::Unknown
    );
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    assert_eq!(
        w.lease(u).await.state,
        LeaseState::Warm,
        "one pass is not enough"
    );
    f.pass(&mut r).await.unwrap();
    let l = w.lease(u).await;
    assert_eq!(l.state, LeaseState::Parked);
    assert_eq!(l.abnormal_ends(w.clock.now()).len(), 1, "counted as failed");
}

#[tokio::test]
async fn the_pool_is_kept_at_its_target_and_strays_are_stopped() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.pool_target = 2);
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    wait_ready(&w, 2).await;
    // A container no record names is a stray.
    let other = w.fleet(BUILD, true, |_| {});
    other
        .launch(BuildSpec {
            build: BUILD.into(),
            spec: String::new(),
        })
        .await
        .unwrap();
    wait_ready(&w, 3).await;
    let records = w.containers().list().await.unwrap();
    let newest = records
        .iter()
        .max_by_key(|c| c.value.started_ms)
        .unwrap()
        .value
        .id;
    let h = w.launcher.handle_of(newest).unwrap();
    w.containers()
        .delete(newest, knoggin_state::Cond::Any)
        .await
        .unwrap();
    f.pass(&mut r).await.unwrap();
    assert_eq!(w.launcher.running(), 2);
    assert!(!w.launcher.handles().is_empty());
    let _ = h;
}

#[tokio::test]
async fn an_older_router_takes_the_lease_only_when_no_newer_router_holds_it() {
    let w = World::new().await;
    let new = w.fleet("0.2.0", true, |_| {});
    let old = w.fleet("0.1.0", true, |_| {});
    assert!(new.take_leadership().await.unwrap());
    assert!(!old.take_leadership().await.unwrap());
    // The old router led first: a newer one takes over at once.
    let w2 = World::new().await;
    let (old2, new2) = (
        w2.fleet("0.1.0", true, |_| {}),
        w2.fleet("0.2.0", true, |_| {}),
    );
    assert!(old2.take_leadership().await.unwrap());
    assert!(new2.take_leadership().await.unwrap());
    assert!(!old2.take_leadership().await.unwrap());
    // When the newer router stops renewing, the old one leads again within 30 seconds.
    w2.clock.advance(30_001);
    assert!(old2.take_leadership().await.unwrap());
}

#[tokio::test]
async fn the_rollout_record_at_start() {
    let w = World::new().await;
    let meta = Meta::new(w.db.clone());
    let spec = |b: &str, s: &str| BuildSpec {
        build: b.into(),
        spec: s.into(),
    };
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0", "td:1"), false)
        .await
        .unwrap();
    let r = meta.rollout().await.unwrap().unwrap().value;
    assert_eq!(
        (r.claim.build.as_str(), r.desired.build.as_str()),
        ("0.1.0", "0.1.0")
    );
    knoggin_server::rollout::at_start(&meta, &spec("0.2.0", "td:2"), false)
        .await
        .unwrap();
    let r = meta.rollout().await.unwrap().unwrap().value;
    assert_eq!(
        (r.claim.build.as_str(), r.desired.build.as_str()),
        ("0.1.0", "0.2.0")
    );
    // An older router leaves the record alone, unless downgrades are allowed.
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0", "td:1"), false)
        .await
        .unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.desired.build,
        "0.2.0"
    );
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0", "td:1"), true)
        .await
        .unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.desired.build,
        "0.1.0"
    );
    // The same build with another spec becomes desired.
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0", "td:9"), false)
        .await
        .unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.desired.spec,
        "td:9"
    );
}

#[tokio::test]
async fn claims_switch_only_after_a_new_build_container_is_ready() {
    let w = World::new().await;
    let meta = Meta::new(w.db.clone());
    let spec = |b: &str| BuildSpec {
        build: b.into(),
        spec: format!("td:{b}"),
    };
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0"), false)
        .await
        .unwrap();
    let old = w.fleet("0.1.0", false, |c| {
        c.spec = "td:0.1.0".into();
        c.containers.pool_target = 1
    });
    let mut r = Reconciler::default();
    assert!(old.take_leadership().await.unwrap());
    old.pass(&mut r).await.unwrap();
    wait_ready(&w, 1).await;
    // A new router whose containers never become ready (they report the old build's
    // test mode the wrong way) does not take over claims.
    knoggin_server::rollout::at_start(&meta, &spec("0.2.0"), false)
        .await
        .unwrap();
    let new = w.fleet("0.2.0", false, |c| {
        c.spec = "td:0.2.0".into();
        c.containers.pool_target = 1
    });
    w.launcher
        .set_runner(stub_runner("0.2.0", false, w.control.clone()));
    let mut r2 = Reconciler::default();
    assert!(new.take_leadership().await.unwrap());
    new.pass(&mut r2).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    new.pass(&mut r2).await.unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.claim.build,
        "0.1.0"
    );
    // A good build becomes ready and claims switch to it.
    w.launcher
        .set_runner(stub_runner("0.2.0", true, w.control.clone()));
    w.clock.advance(61_000);
    new.pass(&mut r2).await.unwrap();
    for _ in 0..50 {
        if w.containers()
            .list()
            .await
            .unwrap()
            .iter()
            .any(|c| c.value.build == "0.2.0" && c.value.state == ContainerState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    new.pass(&mut r2).await.unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.claim.build,
        "0.2.0"
    );
    // The old build's ready container is stopped by the pool step.
    new.pass(&mut r2).await.unwrap();
    let old_ready = w
        .containers()
        .list()
        .await
        .unwrap()
        .iter()
        .filter(|c| c.value.build == "0.1.0" && c.value.state == ContainerState::Ready)
        .count();
    assert_eq!(old_ready, 0);
}

#[tokio::test]
async fn a_rollout_where_only_the_launch_spec_changes_moves_claims_to_the_new_spec() {
    let w = World::new().await;
    let meta = Meta::new(w.db.clone());
    let spec = |s: &str| BuildSpec {
        build: BUILD.into(),
        spec: s.into(),
    };
    async fn ready(w: &World) -> Vec<String> {
        let mut specs: Vec<String> = w
            .containers()
            .list()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.value.state == ContainerState::Ready)
            .map(|c| c.value.spec)
            .collect();
        specs.sort();
        specs
    }
    knoggin_server::rollout::at_start(&meta, &spec("mem:1536"), false)
        .await
        .unwrap();
    let old = w.fleet(BUILD, false, |c| {
        c.spec = "mem:1536".into();
        c.containers.pool_target = 1
    });
    let mut r = Reconciler::default();
    assert!(old.take_leadership().await.unwrap());
    old.pass(&mut r).await.unwrap();
    wait_ready(&w, 1).await;
    // A router of the same build whose containers get more memory starts, and leads once
    // the old router's leadership runs out.
    knoggin_server::rollout::at_start(&meta, &spec("mem:2048"), false)
        .await
        .unwrap();
    let new = w.fleet(BUILD, false, |c| {
        c.spec = "mem:2048".into();
        c.containers.pool_target = 1
    });
    w.clock.advance(61_000);
    let mut r2 = Reconciler::default();
    assert!(new.take_leadership().await.unwrap());
    new.pass(&mut r2).await.unwrap();
    for _ in 0..50 {
        if ready(&w).await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(ready(&w).await, ["mem:1536", "mem:2048"]);
    // Claims switch, and the pool stops the old spec's container, not the new one.
    new.pass(&mut r2).await.unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.claim,
        spec("mem:2048")
    );
    assert_eq!(ready(&w).await, ["mem:2048"]);
    new.pass(&mut r2).await.unwrap();
    assert_eq!(ready(&w).await, ["mem:2048"]);
    let claimed = warm(&new, user()).await;
    assert_eq!(
        w.containers()
            .get(claimed)
            .await
            .unwrap()
            .unwrap()
            .value
            .spec,
        "mem:2048"
    );
}

#[tokio::test]
async fn a_container_of_the_old_launch_spec_is_never_claimed_after_a_switch() {
    let w = World::new().await;
    let meta = Meta::new(w.db.clone());
    let spec = |s: &str| BuildSpec {
        build: BUILD.into(),
        spec: s.into(),
    };
    let spec_of = |id: Uuid| {
        let containers = w.containers();
        async move { containers.get(id).await.unwrap().unwrap().value.spec }
    };
    knoggin_server::rollout::at_start(&meta, &spec("mem:2048"), false)
        .await
        .unwrap();
    let f = w.fleet(BUILD, false, |c| c.spec = "mem:2048".into());
    // A start of the old spec that never ends does not make claims wait for it.
    let stuck = knoggin_state::record::Container::starting(
        Uuid::now_v7(),
        BUILD.into(),
        "mem:1536".into(),
        w.clock.now(),
        i64::MAX,
    );
    w.containers()
        .put(&stuck, knoggin_state::Cond::Absent)
        .await
        .unwrap();
    assert_eq!(spec_of(warm(&f, user()).await).await, "mem:2048");
    // A launch of the old spec, begun before the switch, becomes ready after it.
    assert!(f.launch(spec("mem:1536")).await.unwrap());
    wait_ready(&w, 1).await;
    let old = w
        .containers()
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.value.state == ContainerState::Ready)
        .unwrap()
        .value;
    assert_eq!(old.spec, "mem:1536");
    assert_eq!(spec_of(warm(&f, user()).await).await, "mem:2048");
    assert_eq!(
        w.state(old.id).await,
        ContainerState::Ready,
        "never claimed"
    );
}

#[tokio::test]
async fn a_refused_launch_of_the_desired_build_sets_the_stalled_metric() {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .unwrap();
    let w = World::new().await;
    let meta = Meta::new(w.db.clone());
    let spec = |b: &str| BuildSpec {
        build: b.into(),
        spec: format!("td:{b}"),
    };
    knoggin_server::rollout::at_start(&meta, &spec("0.1.0"), false)
        .await
        .unwrap();
    let old = w.fleet("0.1.0", false, |c| {
        c.spec = "td:0.1.0".into();
        c.containers.pool_target = 1
    });
    let mut r = Reconciler::default();
    assert!(old.take_leadership().await.unwrap());
    old.pass(&mut r).await.unwrap();
    wait_ready(&w, 1).await;
    // The new build's launches are refused.
    knoggin_server::rollout::at_start(&meta, &spec("0.2.0"), false)
        .await
        .unwrap();
    let new = w.fleet("0.2.0", false, |c| {
        c.spec = "td:0.2.0".into();
        c.containers.pool_target = 1
    });
    w.launcher.refuse.store(true, Ordering::Relaxed);
    let mut r2 = Reconciler::default();
    assert!(new.take_leadership().await.unwrap());
    new.pass(&mut r2).await.unwrap();
    for _ in 0..50 {
        let gone = w
            .containers()
            .list()
            .await
            .unwrap()
            .iter()
            .any(|c| c.value.build == "0.2.0" && c.value.state == ContainerState::Gone);
        if gone {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    new.pass(&mut r2).await.unwrap();
    let text = metrics.render();
    assert!(text.contains("knoggin_rollout_stalled 1"), "{text}");
}

#[tokio::test]
async fn retire_before_parks_in_batches_of_a_tenth() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let mut users = Vec::new();
    for _ in 0..12 {
        let u = user();
        warm(&f, u).await;
        users.push(u);
    }
    let meta = Meta::new(w.db.clone());
    let own = BuildSpec {
        build: BUILD.into(),
        spec: String::new(),
    };
    knoggin_server::rollout::at_start(&meta, &own, false)
        .await
        .unwrap();
    let r = meta.rollout().await.unwrap().unwrap();
    let mut next = r.value.clone();
    next.retire_before_ms = Some(w.clock.now() + 1);
    meta.put_rollout(&next, r.cond()).await.unwrap();
    // Ten more leases whose containers started after that time.
    w.clock.advance(10_000);
    let mut newer = Vec::new();
    for _ in 0..10 {
        let u = user();
        warm(&f, u).await;
        newer.push(u);
    }
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let mut rec = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut rec).await.unwrap();
    let mut asked = 0;
    for u in &users {
        if w.lease(*u).await.park_requested() == Some(ParkReason::Upgrade) {
            asked += 1;
        }
    }
    assert_eq!(asked, 1, "12 old leases: a tenth of them, at least one");
    for u in &newer {
        assert_eq!(w.lease(*u).await.park_requested(), None);
    }
}

/// An admin over the world's database, with the rollout record a router writes at start.
async fn admin_with_rollout(w: &World) -> Admin {
    let own = BuildSpec {
        build: BUILD.into(),
        spec: String::new(),
    };
    knoggin_server::rollout::at_start(&Meta::new(w.db.clone()), &own, false)
        .await
        .unwrap();
    Admin::new(
        w.db.clone(),
        Arc::new(test_field_keys()),
        Arc::new(w.storage.without_delete()),
        w.clock.clock(),
    )
}

/// An uninstall: `retire-before --stop-all` stops launches, then every user container. The
/// pool refills none of them over the passes that follow, and fills again once
/// `retire-before clear` lets the routers launch.
#[tokio::test]
async fn while_launches_are_stopped_the_pool_launches_nothing_until_clear() {
    let w = World::new().await;
    let admin = admin_with_rollout(&w).await;
    let f = w.fleet(BUILD, false, |c| c.containers.pool_target = 2);
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    wait_ready(&w, 2).await;

    admin.stop_launches().await.unwrap();
    assert_eq!(
        stop_all(&*w.launcher, STOP_ALL_WAIT).await,
        StopAll {
            stopped: 2,
            left: Some(0)
        }
    );
    for _ in 0..3 {
        f.pass(&mut r).await.unwrap();
        assert!(w.launcher.list().await.unwrap().is_empty());
        assert_eq!(w.count(ContainerState::Starting).await, 0);
    }
    assert_eq!(w.count(ContainerState::Ready).await, 0);
    // A launch asked for directly is held back too.
    assert!(
        !f.launch(BuildSpec {
            build: BUILD.into(),
            spec: String::new(),
        })
        .await
        .unwrap()
    );
    assert!(w.launcher.list().await.unwrap().is_empty());

    admin.retire_before(RetireBefore::Clear).await.unwrap();
    f.pass(&mut r).await.unwrap();
    wait_ready(&w, 2).await;
    assert_eq!(w.launcher.running(), 2);
}

/// While launches are stopped a running container is still served and still parks; a
/// request that then needs a new container gets `unavailable` with `Retry-After: 30`, and
/// nothing is launched for it.
#[tokio::test]
async fn while_launches_are_stopped_a_request_that_needs_a_new_container_is_refused() {
    let w = World::new().await;
    let admin = admin_with_rollout(&w).await;
    let f = w.fleet(BUILD, false, |_| {});
    let u = user();
    let id = warm(&f, u).await;

    admin.stop_launches().await.unwrap();
    assert_eq!(warm(&f, u).await, id, "the running container still serves");
    let c = w.containers().get(id).await.unwrap().unwrap().value;
    let peer = knoggin_server::link::Peer {
        address: c.address.unwrap().parse().unwrap(),
        pin: c.cert_sha256.unwrap().parse().unwrap(),
    };
    assert!(
        f.park(id, peer, ParkReason::Upgrade).await,
        "it still parks"
    );
    f.finish_parked(id).await.unwrap();
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    let records = w.containers().list().await.unwrap().len();

    for who in [u, user()] {
        let e = f
            .acquire(Slot::User(who), who, Duration::from_secs(8))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.reason, e.retry_after),
            (Code::Unavailable, None, Some(30))
        );
    }
    assert_eq!(w.containers().list().await.unwrap().len(), records);

    admin.retire_before(RetireBefore::Clear).await.unwrap();
    warm(&f, u).await;
}

/// After an uninstall the stop stays in the kept state database. A fleet started over that
/// state on a reinstall launches nothing, for the pool or for a claim, until
/// `retire-before clear` runs; then the same fleet fills its pool and serves a claim.
#[tokio::test]
async fn a_new_fleet_over_a_kept_stop_launches_nothing_until_clear() {
    let w = World::new().await;
    let admin = admin_with_rollout(&w).await;
    admin.stop_launches().await.unwrap();

    let f = w.fleet(BUILD, false, |c| c.containers.pool_target = 2);
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    for _ in 0..3 {
        f.pass(&mut r).await.unwrap();
        assert!(w.launcher.list().await.unwrap().is_empty());
        assert_eq!(w.count(ContainerState::Starting).await, 0);
    }
    let who = user();
    let e = f
        .acquire(Slot::User(who), who, Duration::from_secs(8))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::Unavailable, None, Some(30))
    );
    assert!(w.launcher.list().await.unwrap().is_empty());

    admin.retire_before(RetireBefore::Clear).await.unwrap();
    f.pass(&mut r).await.unwrap();
    wait_ready(&w, 2).await;
    warm(&f, who).await;
}

// ---- Forwarding -----------------------------------------------------------------------

fn ctx(user: UserId) -> RequestContext {
    RequestContext {
        request_id: Uuid::now_v7(),
        user_id: user,
        store_id: StoreId::from_uuid(Uuid::now_v7()),
        permissions: Permissions::READ_WRITE,
        credential: CredentialRef {
            kind: CredentialKind::None,
            id: None,
        },
        default_namespace: None,
        client: None,
        create_namespace: false,
    }
}

async fn send(f: &Arc<Fleet>, user: UserId, request: Request) -> Response {
    let serving = Serving {
        slot: Slot::User(user),
        owner: user,
    };
    send_as(f, ctx(user), serving, request).await
}

/// A request with its own context and the store record's slot and owner.
async fn send_as(
    f: &Arc<Fleet>,
    ctx: RequestContext,
    serving: Serving,
    request: Request,
) -> Response {
    let timing = Timing {
        silence: Duration::from_millis(500),
        events_silence: Duration::from_millis(500),
        status_limit: Duration::from_millis(300),
        ..Timing::default()
    };
    let mut request = request;
    request.extensions_mut().insert(ctx);
    request.extensions_mut().insert(serving);
    forwarder(
        f.clone(),
        Duration::from_secs(if timeout_short(&request) { 2 } else { 20 }),
        timing,
    )
    .oneshot(request)
    .await
    .unwrap()
}

/// The hanging-request test wants the limit short; the others want room for a resend.
fn timeout_short(r: &Request) -> bool {
    r.headers().contains_key("x-short-limit")
}

async fn body_json(r: Response) -> serde_json::Value {
    let b = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null)
}

#[tokio::test]
async fn a_forwarded_request_carries_no_client_credential_and_comes_back_filtered() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let r = send(
        &f,
        u,
        Request::post("/v1/memories?x=1")
            .header(header::AUTHORIZATION, "Bearer client-secret")
            .header(header::COOKIE, "__Host-session=abc")
            .header(header::CONNECTION, "knoggin-user-id")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers().get("x-not-passed").is_none());
    assert_eq!(r.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        r.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
        "default-src 'none'; sandbox"
    );
    let v = body_json(r).await;
    assert_eq!(v["path"], "/v1/memories");
    let seen = w.control.seen.lock().unwrap().pop().unwrap();
    assert!(seen.get(header::COOKIE).is_none());
    assert_ne!(
        seen.get(header::AUTHORIZATION).unwrap(),
        "Bearer client-secret"
    );
    assert_eq!(
        seen.get("knoggin-user-id").unwrap().to_str().unwrap(),
        u.to_string()
    );
}

#[tokio::test]
async fn the_create_namespace_switch_reaches_the_container_and_only_from_the_context() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let post = || {
        Request::post("/v1/memories")
            .header(header::CONTENT_TYPE, "application/json")
            .header("knoggin-create-namespace", "true")
            .body(Body::from("{}"))
            .unwrap()
    };
    let serving = || Serving {
        slot: Slot::User(u),
        owner: u,
    };
    for create in [true, false] {
        let ctx = RequestContext {
            create_namespace: create,
            ..ctx(u)
        };
        let r = send_as(&f, ctx, serving(), post()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let seen = w.control.seen.lock().unwrap().pop().unwrap();
        let values: Vec<_> = seen.get_all("knoggin-create-namespace").iter().collect();
        if create {
            assert_eq!(values, ["true"]);
        } else {
            assert!(values.is_empty(), "the client's own header never travels");
        }
    }
}

#[tokio::test]
async fn a_hostile_container_cannot_speak_to_the_client() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    warm(&f, u).await;
    let get = || Request::get("/v1/tags").body(Body::empty()).unwrap();
    *w.control.behaviour.lock().unwrap() = Behaviour::Hostile;
    let r = send(&f, u, get()).await;
    assert_eq!(r.status(), StatusCode::OK);
    for h in [
        header::SET_COOKIE,
        header::LOCATION,
        header::WWW_AUTHENTICATE,
    ] {
        assert!(r.headers().get(&h).is_none(), "{h}");
    }
    for b in [
        Behaviour::Html,
        Behaviour::Redirect,
        Behaviour::Unauthorized,
    ] {
        *w.control.behaviour.lock().unwrap() = b;
        let r = send(&f, u, get()).await;
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR, "{b:?}");
    }
}

#[tokio::test]
async fn the_router_answers_the_event_stream_and_mcp_without_waking_anything() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let r = send(
        &f,
        u,
        Request::get("/v1/ui/events").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(&f, u, Request::get("/mcp").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers().get(header::ALLOW).unwrap(), "POST, DELETE");
    let r = send(&f, u, Request::delete("/mcp").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(w.launcher.handles().len(), 0, "nothing was launched");
}

#[tokio::test]
async fn an_ordinary_request_past_its_limit_times_out_and_the_container_stays() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let id = warm(&f, u).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    let r = send(
        &f,
        u,
        Request::get("/v1/tags")
            .header("x-short-limit", "1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(body_json(r).await["error"]["code"], "timeout");
    assert_eq!(
        w.containers().get(id).await.unwrap().unwrap().value.state,
        ContainerState::Claimed
    );
}

#[tokio::test]
async fn a_container_that_stops_answering_status_is_marked_gone_and_a_get_is_sent_once_more() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let first = warm(&f, u).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Dead;
    // The resend reaches a new container, which is also dead: answered unavailable.
    let r = send(&f, u, Request::get("/v1/tags").body(Body::empty()).unwrap()).await;
    let v = body_json(r).await;
    assert_eq!(v["error"]["code"], "unavailable");
    let c = w.containers().get(first).await.unwrap().unwrap().value;
    assert_eq!(
        (c.state, c.stop_reason()),
        (ContainerState::Gone, Some(StopReason::Unresponsive))
    );
    let ends = w.lease(u).await.abnormal_ends(w.clock.now());
    assert_eq!(ends.len(), 2, "sent once more, at most");
}

/// A write whose first container went silent after taking it, sent once more to a new
/// container that answers as `next` does.
async fn resent_write(next: Behaviour) -> (Response, usize) {
    resent(next, idempotent_write()).await
}

/// `request`, whose first container went silent, sent once more to a container that answers
/// as `next` does.
async fn resent(next: Behaviour, request: Request) -> (Response, usize) {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let first = warm(&f, u).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Dead;
    let control = Arc::new(StubControl::default());
    *control.behaviour.lock().unwrap() = next;
    w.launcher
        .set_runner(stub_runner(BUILD, true, control.clone()));
    let r = send(&f, u, request).await;
    let c = w.containers().get(first).await.unwrap().unwrap().value;
    assert_eq!(c.state, ContainerState::Gone);
    let resends = control.seen.lock().unwrap().len();
    (r, resends)
}

fn idempotent_write() -> Request {
    Request::post("/v1/memories")
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", "0193a1f2-7c3e-7b1a-9f00-2b6f3c1d9e10")
        .body(Body::from("{}"))
        .unwrap()
}

#[tokio::test]
async fn a_refusal_of_a_write_sent_once_more_answers_unavailable() {
    // The first try may have been applied, so neither refusal says what happened.
    for (next, retry_after) in [(Behaviour::RateLimited, "7"), (Behaviour::StorageFull, "2")] {
        let (r, resends) = resent_write(next).await;
        assert_eq!(resends, 1, "{next:?}: sent once more");
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{next:?}");
        assert_eq!(
            r.headers().get(header::RETRY_AFTER).unwrap(),
            retry_after,
            "{next:?}"
        );
        assert_eq!(
            body_json(r).await["error"]["code"],
            "unavailable",
            "{next:?}"
        );
    }
}

#[tokio::test]
async fn a_read_sent_once_more_is_answered_as_it_is() {
    // A read changes nothing, so its refusal is the truth.
    for (next, status, code) in [
        (Behaviour::NotFound, StatusCode::NOT_FOUND, "not_found"),
        (
            Behaviour::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        ),
    ] {
        let get = Request::get("/v1/tags").body(Body::empty()).unwrap();
        let (r, resends) = resent(next, get).await;
        assert_eq!(resends, 1, "{next:?}: sent once more");
        assert_eq!(r.status(), status, "{next:?}");
        assert_eq!(body_json(r).await["error"]["code"], code, "{next:?}");
    }
}

#[tokio::test]
async fn an_unavailable_answer_to_a_write_sent_once_more_keeps_its_reason() {
    let (r, resends) = resent_write(Behaviour::NotSaved).await;
    assert_eq!(resends, 1);
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers().get(header::RETRY_AFTER).unwrap(), "3");
    let v = body_json(r).await;
    assert_eq!(
        (v["error"]["code"].as_str(), v["error"]["reason"].as_str()),
        (Some("unavailable"), Some("not_saved"))
    );
}

#[tokio::test]
async fn an_invalid_write_sent_once_more_is_relayed_as_it_is() {
    let (r, resends) = resent_write(Behaviour::Invalid).await;
    assert_eq!(resends, 1);
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(r).await["error"]["code"], "invalid_argument");
}

#[tokio::test]
async fn a_refused_write_sent_once_is_relayed_as_it_is() {
    for (next, status, code) in [
        (
            Behaviour::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        ),
        (
            Behaviour::StorageFull,
            StatusCode::INSUFFICIENT_STORAGE,
            "resource_exhausted",
        ),
    ] {
        let w = World::new().await;
        let f = w.fleet(BUILD, true, |_| {});
        let u = user();
        warm(&f, u).await;
        *w.control.behaviour.lock().unwrap() = next;
        let r = send(&f, u, idempotent_write()).await;
        assert_eq!(r.status(), status, "{next:?}");
        assert_eq!(body_json(r).await["error"]["code"], code, "{next:?}");
    }
}

#[tokio::test]
async fn a_hostile_status_answer_is_cut_off_and_other_users_are_served() {
    for hostile in [Behaviour::BigStatus, Behaviour::DripStatus] {
        let w = World::new().await;
        *w.control.behaviour.lock().unwrap() = hostile;
        let f = w.fleet(BUILD, true, |_| {});
        let (a, b) = (user(), user());
        let bad = warm(&f, a).await;
        // Containers launched from now on behave.
        w.launcher
            .set_runner(stub_runner(BUILD, true, Arc::new(StubControl::default())));
        warm(&f, b).await;
        let started = std::time::Instant::now();
        let post = || {
            Request::post("/v1/memories")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap()
        };
        let (h, o) = tokio::join!(send(&f, a, post()), send(&f, b, post()));
        assert_eq!(o.status(), StatusCode::OK, "{hostile:?}");
        // The request went silent, `status` was cut off twice: the container is gone.
        assert_eq!(h.status(), StatusCode::SERVICE_UNAVAILABLE, "{hostile:?}");
        let c = w.containers().get(bad).await.unwrap().unwrap().value;
        assert_eq!(
            (c.state, c.stop_reason()),
            (ContainerState::Gone, Some(StopReason::Unresponsive)),
            "{hostile:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{hostile:?}");
        // The router stopped reading at its cap: far less than the 1 GiB offered.
        let sent = w.control.status_sent.load(Ordering::Relaxed);
        assert!(sent < 32 << 20, "{hostile:?}: {sent} bytes");
    }
}

#[tokio::test]
async fn a_killed_container_is_found_gone_and_a_get_is_served_by_a_new_one() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let first = warm(&f, u).await;
    w.launcher
        .kill(&w.launcher.handle_of(first).unwrap(), false);
    let r = send(&f, u, Request::get("/v1/tags").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = body_json(r).await;
    assert_ne!(v["container"].as_str().unwrap(), first.to_string());
    // A write without an idempotency key is not sent again.
    let second: Uuid = v["container"].as_str().unwrap().parse().unwrap();
    w.launcher
        .kill(&w.launcher.handle_of(second).unwrap(), false);
    let r = send(
        &f,
        u,
        Request::post("/v1/memories")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(body_json(r).await["error"]["code"], "unavailable");
}

#[tokio::test]
async fn a_parking_container_makes_the_request_wait() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 1_000);
    let u = user();
    warm(&f, u).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Parking;
    let started = std::time::Instant::now();
    let r = send(&f, u, Request::get("/v1/tags").body(Body::empty()).unwrap()).await;
    assert_eq!(body_json(r).await["error"]["code"], "unavailable");
    assert!(started.elapsed() >= Duration::from_millis(700));
}

#[tokio::test]
async fn every_store_route_pattern_is_one_the_store_layer_serves() {
    let dir = tempfile::tempdir().unwrap();
    let host = knoggin_http::testing::TestHost::new(
        dir.path(),
        knoggin_http::testing::fake_config(),
        true,
        knoggin_http::host::EmbedWaits::default(),
    )
    .await;
    let layer = knoggin_http::store_layer(host.host.clone());
    // Without a request context a route of the store layer answers `internal` (or 405
    // for another method); a path it does not serve answers 404.
    for p in knoggin_server::router::forward::STORE_ROUTES {
        let path = p
            .replace("{id}", &Uuid::now_v7().to_string())
            .replace("{name}", "default");
        let r = layer
            .clone()
            .oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_ne!(
            r.status(),
            StatusCode::NOT_FOUND,
            "{path} is no store route"
        );
    }
    let r = layer
        .oneshot(Request::get("/v1/nothing").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

// ---- Slots and the containers per user --------------------------------------------------

fn ctx_for(user: UserId, store: StoreId) -> RequestContext {
    RequestContext {
        store_id: store,
        ..ctx(user)
    }
}

fn serving(record: &knoggin_state::record::StoreRecord) -> Serving {
    Serving {
        slot: record.slot(),
        owner: record.user_id,
    }
}

async fn echoed_container(r: Response) -> String {
    assert_eq!(r.status(), StatusCode::OK);
    body_json(r).await["container"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn normal_stores_share_the_users_container() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let personal = StoreId::from_uuid(Uuid::now_v7());
    let normal = w.app(u, false, false).await;
    assert_eq!(normal.slot(), Slot::User(u));
    let mut seen = Vec::new();
    for store in [personal, normal.id] {
        let r = send_as(
            &f,
            ctx_for(u, store),
            Serving {
                slot: Slot::User(u),
                owner: u,
            },
            Request::get("/v1/memories").body(Body::empty()).unwrap(),
        )
        .await;
        seen.push(echoed_container(r).await);
    }
    assert_eq!(seen[0], seen[1], "one container serves both");
    assert_eq!(w.count(ContainerState::Claimed).await, 1);
    let c = w.containers().list().await.unwrap();
    let claimed = c
        .iter()
        .find(|c| c.value.state == ContainerState::Claimed)
        .unwrap();
    assert_eq!(claimed.value.slot, Some(Slot::User(u)));
    assert_eq!(claimed.value.charged_to, Some(u));
    assert_eq!(claimed.value.claimed_ms, Some(w.clock.now()));
}

/// Two people in a shared app and one of its keys all land in the app's own container.
#[tokio::test]
async fn two_members_and_a_key_reach_one_container() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let owner = user();
    let shared = w.app(owner, false, true).await;
    assert_eq!(shared.slot(), Slot::Store(shared.id));
    let (p1, p2) = (user(), user());
    // A key acts for its store, and so for the store's owner.
    let key = RequestContext {
        credential: CredentialRef {
            kind: CredentialKind::ApiKey,
            id: Some(Uuid::now_v7()),
        },
        ..ctx_for(owner, shared.id)
    };
    let mut seen = Vec::new();
    for ctx in [ctx_for(p1, shared.id), ctx_for(p2, shared.id), key] {
        let r = send_as(
            &f,
            ctx,
            serving(&shared),
            Request::get("/v1/memories").body(Body::empty()).unwrap(),
        )
        .await;
        seen.push(echoed_container(r).await);
    }
    assert!(
        seen.iter().all(|c| *c == seen[0]),
        "all reach the app's own container: {seen:?}"
    );
    let claimed: Vec<_> = w
        .containers()
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.value.state == ContainerState::Claimed)
        .collect();
    assert_eq!(claimed.len(), 1, "no person's own container was claimed");
    assert_eq!(claimed[0].value.slot, Some(Slot::Store(shared.id)));
    assert_eq!(
        claimed[0].value.charged_to,
        Some(owner),
        "charged to the owner"
    );
    for u in [owner, p1, p2] {
        assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    }
    assert_eq!(
        w.lease_of(Slot::Store(shared.id)).await.state,
        LeaseState::Warm
    );
}

/// A shared app's container, started by a member's request, counts toward its owner's
/// limit: with room for one app beside the owner's own container, the owner's isolated app
/// is then refused.
#[tokio::test]
async fn the_container_cap_counts_a_shared_app_toward_its_owner() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.max_per_user = 2);
    let owner = user();
    let (shared, isolated) = (
        w.app(owner, false, true).await,
        w.app(owner, true, false).await,
    );
    let r = send_as(
        &f,
        ctx_for(user(), shared.id),
        serving(&shared),
        Request::get("/v1/memories").body(Body::empty()).unwrap(),
    )
    .await;
    echoed_container(r).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let e = f
        .acquire(isolated.slot(), owner, Duration::from_secs(8))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::RateLimited, Some("containers_per_user"))
    );
}

#[tokio::test]
async fn the_per_user_cap_refuses_one_more_isolated_app() {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .unwrap();
    let w = World::new().await;
    // At most 3 containers for one user: their own and 2 apps.
    let f = w.fleet(BUILD, true, |c| c.containers.max_per_user = 3);
    let owner = user();
    let apps = [
        w.app(owner, true, false).await,
        w.app(owner, false, true).await,
        w.app(owner, true, false).await,
    ];
    for app in &apps[..2] {
        f.acquire(app.slot(), owner, Duration::from_secs(8))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let e = f
        .acquire(apps[2].slot(), owner, Duration::from_secs(8))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::RateLimited, Some("containers_per_user"), Some(30))
    );
    assert_eq!(
        w.lease_of(apps[2].slot()).await.state,
        LeaseState::Parked,
        "nothing was claimed for it"
    );
    // The user's own container is never refused by it, also when it must be claimed now.
    assert_eq!(w.lease(owner).await.state, LeaseState::Parked);
    let r = send(
        &f,
        owner,
        Request::get("/v1/memories").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    // Another owner's apps are counted for that owner.
    let other = user();
    let theirs = w.app(other, true, false).await;
    f.acquire(theirs.slot(), other, Duration::from_secs(8))
        .await
        .unwrap();
    // A forwarded request to the refused app answers the same refusal.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = send_as(
        &f,
        ctx_for(owner, apps[2].id),
        serving(&apps[2]),
        Request::get("/v1/memories").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers().get(header::RETRY_AFTER).unwrap(), "30");
    let error = body_json(r).await;
    assert_eq!(error["error"]["reason"], "containers_per_user");
    assert_eq!(
        error["error"]["message"],
        "This app cannot start right now because its owner has too many apps running. Try again in a few minutes."
    );
    assert_eq!(
        claims_counted(&metrics.render(), "user_cap"),
        Some(2),
        "each refusal is counted"
    );
    // With no bound, one more is served.
    let open = w.fleet(BUILD, true, |c| c.containers.max_per_user = 0);
    open.acquire(apps[2].slot(), owner, Duration::from_secs(8))
        .await
        .unwrap();
}

#[tokio::test]
async fn claim_churn_is_bounded_per_user() {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .unwrap();
    let w = World::new().await;
    // One app container at a time; at most max(6, 3) app claims in 10 minutes.
    let routers = [
        w.fleet(BUILD, true, |c| c.containers.max_per_user = 2),
        w.fleet(BUILD, true, |c| c.containers.max_per_user = 2),
    ];
    let owner = user();
    let claim_and_end = |f: Arc<Fleet>, slot: Slot| async move {
        let lease = f.acquire(slot, owner, Duration::from_secs(8)).await?;
        let id = lease.value.container_id.unwrap();
        assert_eq!(
            f.mark_gone(id, Some(StopReason::Lifetime), Caller::Request)
                .await
                .unwrap(),
            Marked::Gone
        );
        Ok::<_, knoggin_http::ApiError>(())
    };
    for i in 0..6 {
        let app = w.app(owner, true, false).await;
        // Each router reads the records afresh: past its 250 ms reuse.
        tokio::time::sleep(Duration::from_millis(300)).await;
        claim_and_end(routers[i % 2].clone(), app.slot())
            .await
            .unwrap();
    }
    let app = w.app(owner, true, false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for f in &routers {
        let e = f
            .acquire(app.slot(), owner, Duration::from_secs(8))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.reason, e.retry_after),
            (Code::RateLimited, Some("containers_per_user"), Some(60))
        );
        assert_eq!(
            e.message,
            "This app cannot start right now because its owner has reached the limit for recent app starts. Try again in a few minutes."
        );
    }
    assert_eq!(claims_counted(&metrics.render(), "user_churn"), Some(2));
    assert_eq!(claims_counted(&metrics.render(), "user_cap"), None);
    // The user's own container is not bounded by it.
    warm(&routers[0], owner).await;
    // Ten minutes later the old claims no longer count.
    w.clock.advance(10 * 60 * 1000 + 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    claim_and_end(routers[1].clone(), app.slot()).await.unwrap();
}

/// The value of `knoggin_claims_total{outcome="<outcome>"}` in a Prometheus rendering.
fn claims_counted(text: &str, outcome: &str) -> Option<u64> {
    let name = format!("knoggin_claims_total{{outcome=\"{outcome}\"}} ");
    text.lines()
        .find_map(|l| l.strip_prefix(&name))
        .map(|v| v.trim().parse().unwrap())
}

/// A store that moves makes its new container's opens ask the old one to park, again and
/// again while the client retries; the old container gets one `park` from them however
/// long that goes on. Sending it again is the reconcile loop's.
#[tokio::test]
async fn repeated_asks_to_park_during_a_move_send_one_park() {
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    warm(&f, u).await;
    let parks_after = |n: usize| {
        let w = &w;
        async move {
            for _ in 0..50 {
                if w.control.parks.load(Ordering::SeqCst) >= n {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Room for a late extra call to show up.
            tokio::time::sleep(Duration::from_millis(200)).await;
            w.control.parks.load(Ordering::SeqCst)
        }
    };
    for _ in 0..5 {
        f.ask_park(Slot::User(u), ParkReason::Moved).await;
    }
    assert_eq!(parks_after(1).await, 1);
    assert_eq!(w.lease(u).await.park_requested(), Some(ParkReason::Moved));
    // Retries over a long time behind a container that does not park send nothing more.
    for step in [10_000, 60_000, 3_600_000] {
        w.clock.advance(step);
        for _ in 0..3 {
            f.ask_park(Slot::User(u), ParkReason::Moved).await;
        }
    }
    assert_eq!(parks_after(2).await, 1, "one park from all the asks");
}

/// Once the router's shutdown has begun it claims nothing: a request waiting in the
/// forwarder behind a parking container gets `unavailable` when that container has
/// parked, instead of a ready container, and the pool stays as it was for the router
/// that starts next.
#[tokio::test]
async fn a_stopping_router_claims_nothing_for_a_request_in_flight() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 8_000);
    let u = user();
    let old = warm(&f, u).await;
    for _ in 0..2 {
        assert!(
            f.launch(BuildSpec {
                build: BUILD.into(),
                spec: String::new()
            })
            .await
            .unwrap()
        );
    }
    wait_ready(&w, 2).await;
    let pool: Vec<Uuid> = w
        .containers()
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.value.state == ContainerState::Ready)
        .map(|c| c.value.id)
        .collect();
    assert_eq!(pool.len(), 2);
    // The user's container parks while a request is in flight.
    *w.control.behaviour.lock().unwrap() = Behaviour::Parking;
    let waiting = {
        let f = f.clone();
        tokio::spawn(async move {
            send(&f, u, Request::get("/v1/tags").body(Body::empty()).unwrap()).await
        })
    };
    tokio::time::sleep(Duration::from_millis(600)).await;
    f.begin_shutdown();
    f.finish_parked(old).await.unwrap();
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    let started = std::time::Instant::now();
    let r = waiting.await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers().get(header::RETRY_AFTER).unwrap(), "2");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "answered at once, not after the claim wait"
    );
    // Nor does a new request claim one.
    let e = f
        .acquire(Slot::User(u), u, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
    let records = w.containers().list().await.unwrap();
    for id in &pool {
        let c = records.iter().find(|c| c.value.id == *id).unwrap();
        assert_eq!(
            c.value.state,
            ContainerState::Ready,
            "the pool is untouched"
        );
        assert_eq!(c.value.slot, None);
    }
    assert_eq!(w.count(ContainerState::Claimed).await, 0);
}

// The store call: one verb on one store, sent to the container whose lease is warm.

/// The store call's answer, or why it has none.
type StoreCalled =
    Result<knoggin_server::link::api::StoreCallAnswer, knoggin_server::lease::StoreCallFailed>;

fn refused(called: StoreCalled) -> Code {
    match called {
        Err(knoggin_server::lease::StoreCallFailed::Refused(e)) => e.code,
        other => panic!("not refused: {other:?}"),
    }
}

fn parking(called: &StoreCalled) -> bool {
    matches!(called, Err(knoggin_server::lease::StoreCallFailed::Parking))
}

/// With no warm container, `save` and `close` are done already and claim nothing. `open`
/// claims one as a system job: not refused by the owner's bound on app containers, but
/// charged to the owner, so what that container serves afterwards counts toward it.
#[tokio::test]
async fn a_store_call_claims_only_to_open_and_its_container_counts_toward_the_owner_after() {
    use knoggin_server::link::api::{StoreCallState, StoreVerb};
    let w = World::new().await;
    // One app container at a time for this owner.
    let f = w.fleet(BUILD, true, |c| c.containers.max_per_user = 2);
    let owner = user();
    let apps = [
        w.app(owner, true, false).await,
        w.app(owner, true, false).await,
        w.app(owner, true, false).await,
    ];
    for verb in [StoreVerb::Save, StoreVerb::Close] {
        let answer = f
            .store_call(apps[0].slot(), owner, apps[0].id, verb)
            .await
            .unwrap();
        assert_eq!(answer.state, StoreCallState::Closed);
    }
    assert_eq!(w.lease_of(apps[0].slot()).await.state, LeaseState::Parked);
    assert_eq!(w.count(ContainerState::Claimed).await, 0, "nothing claimed");
    // The owner's one app container goes to a request; a request for another is refused,
    // the store call's `open` of it is not.
    let first = f
        .acquire(apps[1].slot(), owner, Duration::from_secs(8))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let e = f
        .acquire(apps[2].slot(), owner, Duration::from_secs(8))
        .await
        .unwrap_err();
    assert_eq!(e.reason, Some("containers_per_user"));
    let opened = f
        .store_call(apps[2].slot(), owner, apps[2].id, StoreVerb::Open)
        .await
        .unwrap();
    assert_eq!(opened.state, StoreCallState::Open);
    let lease = w.lease_of(apps[2].slot()).await;
    assert_eq!(lease.state, LeaseState::Warm);
    let record = w
        .containers()
        .get(lease.container_id.unwrap())
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        (record.slot, record.charged_to),
        (Some(apps[2].slot()), Some(owner))
    );
    // With the request's container gone, the system job's container alone still fills
    // the owner's bound.
    let gone = first.value.container_id.unwrap();
    assert_eq!(
        f.mark_gone(gone, Some(StopReason::Lifetime), Caller::Request)
            .await
            .unwrap(),
        Marked::Gone
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let e = f
        .acquire(apps[0].slot(), owner, Duration::from_secs(8))
        .await
        .unwrap_err();
    assert_eq!(e.reason, Some("containers_per_user"));
}

/// A `close` with no answer in 10 seconds asks the container to park, as a restore does
/// when one store cannot be closed alone.
#[tokio::test]
async fn a_close_with_no_answer_asks_the_container_to_park() {
    use knoggin_server::link::api::StoreVerb;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    warm(&f, u).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    let store = StoreId::from_uuid(Uuid::now_v7());
    let started = std::time::Instant::now();
    let called = f
        .store_call(Slot::User(u), u, store, StoreVerb::Close)
        .await;
    assert!(parking(&called), "{called:?}");
    assert!(started.elapsed() >= StoreVerb::Close.limit());
    assert_eq!(w.lease(u).await.park_requested(), Some(ParkReason::Restore));
}

/// A container that parks already answers `save` and `close` with the park, which saves
/// and closes the store anyway: nothing more is asked of it. A failed save is refused.
#[tokio::test]
async fn a_store_call_tells_a_parking_container_from_a_failed_save() {
    use knoggin_server::link::api::{StoreCallState, StoreVerb};
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    warm(&f, u).await;
    let slot = Slot::User(u);
    let store = StoreId::from_uuid(Uuid::now_v7());
    *w.control.behaviour.lock().unwrap() = Behaviour::Parking;
    for verb in [StoreVerb::Save, StoreVerb::Close] {
        let called = f.store_call(slot, u, store, verb).await;
        assert!(parking(&called), "{verb:?}: {called:?}");
    }
    // An `open` of a parking container is tried again later.
    assert_eq!(
        refused(f.store_call(slot, u, store, StoreVerb::Open).await),
        Code::Unavailable
    );
    assert_eq!(w.lease(u).await.park_requested(), None);
    assert_eq!(w.control.parks.load(Ordering::SeqCst), 0);
    *w.control.behaviour.lock().unwrap() = Behaviour::NotSaved;
    for verb in [StoreVerb::Save, StoreVerb::Close] {
        assert_eq!(
            refused(f.store_call(slot, u, store, verb).await),
            Code::Unavailable
        );
    }
    *w.control.behaviour.lock().unwrap() = Behaviour::Echo;
    let answer = f
        .store_call(slot, u, store, StoreVerb::Close)
        .await
        .unwrap();
    assert_eq!(answer.state, StoreCallState::Closed);
}

/// The restore's open, sent while it waits and still waiting after a while, as the
/// container that holds the store parks.
async fn open_waits(
    place: &Arc<knoggin_server::router::place::RouterPlace>,
    store: StoreId,
) -> tokio::task::JoinHandle<Result<(), knoggin_http::ApiError>> {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    let opening = tokio::spawn({
        let place = place.clone();
        async move { place.call(store, StoreVerb::Open).await }
    });
    tokio::time::sleep(Duration::from_millis(750)).await;
    assert!(
        !opening.is_finished(),
        "the open waits until the container that held the store has parked"
    );
    opening
}

/// The restore's open, sent while it waits, and the container that holds `held`, parked.
async fn open_after_park(
    f: &Arc<Fleet>,
    place: &Arc<knoggin_server::router::place::RouterPlace>,
    store: StoreId,
    held: Uuid,
) {
    let opening = open_waits(place, store).await;
    f.finish_parked(held).await.unwrap();
    opening.await.unwrap().unwrap();
}

/// A container that began parking on its own (its idle time was up) answers a restore's
/// close with its park. No park is asked for on its strength, and the restore's open waits
/// until it is done, then opens the store in the next container.
#[tokio::test]
async fn a_restores_open_waits_for_a_park_the_container_began_itself() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    let held = warm(&f, u).await;
    assert_eq!(w.lease(u).await.park_requested(), None);
    let place = Arc::new(RouterPlace::new(f.clone()));
    *w.control.parking.lock().unwrap() = Some(held);
    place.call(app.id, StoreVerb::Close).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), None);
    open_after_park(&f, &place, app.id, held).await;
    let after = w.lease(u).await;
    assert_eq!(after.state, LeaseState::Warm);
    assert_ne!(
        after.container_id,
        Some(held),
        "opened in the next container"
    );
}

/// A restore of a store whose slot changed while its old holder still runs closes the
/// store there too, and opens it only once that container has parked.
#[tokio::test]
async fn a_restore_closes_the_store_where_its_old_holder_still_runs() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    // Isolated since the owner's own container opened it.
    let app = w.app(u, true, false).await;
    let held = warm(&f, u).await;
    let generation = w.lease(u).await.generation;
    Stores::new(w.db.clone(), Arc::new(test_field_keys()))
        .update(u, app.id, |r| {
            r.holder = Some(knoggin_state::record::Holder {
                slot: Slot::User(u),
                generation,
            });
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let place = Arc::new(RouterPlace::new(f.clone()));
    *w.control.parking.lock().unwrap() = Some(held);
    place.call(app.id, StoreVerb::Close).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), None);
    open_after_park(&f, &place, app.id, held).await;
    assert_eq!(
        w.lease_of(Slot::Store(app.id)).await.state,
        LeaseState::Warm
    );
    assert_eq!(w.lease(u).await.state, LeaseState::Parked);
}

/// The container with unsaved changes that refused to save them serves on, past the
/// 2 hours a park request may stand.
async fn still_serves(w: &World, f: &Arc<Fleet>, u: UserId, held: Uuid) {
    let lease = w.lease(u).await;
    assert_eq!(
        (lease.state, lease.container_id, lease.park_requested()),
        (LeaseState::Warm, Some(held), None)
    );
    w.clock.advance(2 * 3_600_000 + 1);
    let mut r = Reconciler::default();
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut r).await.unwrap();
    let c = w.containers().get(held).await.unwrap().unwrap().value;
    assert_eq!((c.state, c.stop_reason()), (ContainerState::Claimed, None));
    assert_eq!(w.lease(u).await.state, LeaseState::Warm);
}

/// A container that began parking on its own answers a restore's close with its park. The
/// park fails on a save the storage allowance refuses, and the container serves again:
/// the restore's open sends the close again, which runs there and says why, so the
/// restore ends with that reason. Nothing stops the container that holds the unsaved
/// changes.
#[tokio::test]
async fn a_self_park_that_fails_on_storage_ends_the_restores_open_and_stops_nothing() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    let held = warm(&f, u).await;
    let place = Arc::new(RouterPlace::new(f.clone()));
    *w.control.parking.lock().unwrap() = Some(held);
    place.call(app.id, StoreVerb::Close).await.unwrap();
    let opening = open_waits(&place, app.id).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::StorageFull;
    *w.control.parking.lock().unwrap() = None;
    let e = opening.await.unwrap().unwrap_err();
    assert_eq!((e.code, e.reason), (Code::ResourceExhausted, Some("quota")));
    still_serves(&w, &f, u, held).await;
}

/// A close with no answer asks the container to park. Should that park fail and the
/// container serve again, the next close runs there and takes the request back: a save it
/// refuses ends the restore, and the request does not stop the container 2 hours later.
#[tokio::test]
async fn a_close_answered_after_a_failed_park_takes_the_park_request_back() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    let held = warm(&f, u).await;
    let place = RouterPlace::new(f.clone());
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    place.call(app.id, StoreVerb::Close).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), Some(ParkReason::Restore));
    *w.control.behaviour.lock().unwrap() = Behaviour::RateLimited;
    let e = place.call(app.id, StoreVerb::Open).await.unwrap_err();
    assert_eq!((e.code, e.retry_after), (Code::RateLimited, Some(7)));
    still_serves(&w, &f, u, held).await;
}

/// A close with no answer asks the container to park. Should that park fail and the
/// container serve again, a close it refuses for any other reason (a save that failed,
/// say) still takes the request back: the container answered, so it serves, and the request
/// does not stop it with its unsaved changes 2 hours later.
#[tokio::test]
async fn a_close_refused_after_a_failed_park_takes_the_park_request_back() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    let held = warm(&f, u).await;
    let place = RouterPlace::new(f.clone());
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    place.call(app.id, StoreVerb::Close).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), Some(ParkReason::Restore));
    *w.control.behaviour.lock().unwrap() = Behaviour::NotSaved;
    let e = place.call(app.id, StoreVerb::Close).await.unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    still_serves(&w, &f, u, held).await;
}

/// A close with no answer asks the container to park. Once the restore it was for no
/// longer waits (it was cancelled while the container parked, say), the request is taken
/// back: should that park fail and the container serve again, nothing stops it with its
/// unsaved changes 2 hours later.
#[tokio::test]
async fn a_restore_that_ends_takes_back_the_park_its_close_asked_for() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    w.control.exit_on_park.store(false, Ordering::Relaxed);
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    let held = warm(&f, u).await;
    let place = RouterPlace::new(f.clone());
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    place.call(app.id, StoreVerb::Close).await.unwrap();
    assert_eq!(w.lease(u).await.park_requested(), Some(ParkReason::Restore));
    place.restore_ended(app.id).await;
    *w.control.behaviour.lock().unwrap() = Behaviour::Echo;
    still_serves(&w, &f, u, held).await;
}

/// A close with no answer whose park request cannot be recorded fails `unavailable`
/// instead of waiting for a park nobody asked for: the restore's open tries again.
#[tokio::test]
async fn a_close_with_no_answer_and_no_recorded_park_fails() {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    use knoggin_server::router::place::RouterPlace;
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    let app = w.app(u, false, false).await;
    warm(&f, u).await;
    let place = RouterPlace::new(f.clone());
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    *w.flaky.fail.lock().unwrap() = Some("lease#");
    let e = place.call(app.id, StoreVerb::Close).await.unwrap_err();
    *w.flaky.fail.lock().unwrap() = None;
    assert_eq!(e.code, Code::Unavailable);
    assert_eq!(w.lease(u).await.park_requested(), None);
}

/// A save that a container refuses for the storage allowance or the upload budget reaches
/// the store call's caller as that refusal, not as a plain `unavailable`.
#[tokio::test]
async fn a_store_calls_save_refused_for_storage_or_uploads_says_why() {
    use knoggin_server::lease::StoreCallFailed;
    use knoggin_server::link::api::StoreVerb;
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let u = user();
    warm(&f, u).await;
    let slot = Slot::User(u);
    let store = StoreId::from_uuid(Uuid::now_v7());
    for verb in [StoreVerb::Save, StoreVerb::Close] {
        *w.control.behaviour.lock().unwrap() = Behaviour::StorageFull;
        match f.store_call(slot, u, store, verb).await {
            Err(StoreCallFailed::Refused(e)) => {
                assert_eq!((e.code, e.reason), (Code::ResourceExhausted, Some("quota")));
            }
            other => panic!("{verb:?}: {other:?}"),
        }
        *w.control.behaviour.lock().unwrap() = Behaviour::RateLimited;
        match f.store_call(slot, u, store, verb).await {
            Err(StoreCallFailed::Refused(e)) => {
                assert_eq!((e.code, e.retry_after), (Code::RateLimited, Some(7)));
            }
            other => panic!("{verb:?}: {other:?}"),
        }
    }
}

/// At most `SYSTEM_JOBS` of the store call's `open` and `compact` run at once on a
/// router: the next claims nothing until one ends.
#[tokio::test]
async fn system_jobs_run_four_at_a_time() {
    use knoggin_server::lease::SYSTEM_JOBS;
    use knoggin_server::link::api::StoreVerb;
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    let owner = user();
    let mut apps = Vec::new();
    for _ in 0..=SYSTEM_JOBS {
        apps.push(w.app(owner, true, false).await);
    }
    let mut calls = tokio::task::JoinSet::new();
    for (i, app) in apps.iter().enumerate() {
        let (f, slot, id) = (f.clone(), app.slot(), app.id);
        let verb = if i % 2 == 0 {
            StoreVerb::Open
        } else {
            StoreVerb::Compact
        };
        calls.spawn(async move { f.store_call(slot, owner, id, verb).await });
    }
    let warm = || async {
        let mut n = 0;
        for app in &apps {
            if w.lease_of(app.slot()).await.state == LeaseState::Warm {
                n += 1;
            }
        }
        n
    };
    for _ in 0..100 {
        if warm().await >= SYSTEM_JOBS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Room for a fifth claim to show up.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(warm().await, SYSTEM_JOBS);
    assert_eq!(w.count(ContainerState::Claimed).await, SYSTEM_JOBS);
    calls.abort_all();
}

/// A shared app of a new person, with a second person as its app admin: the owner, the
/// app admin and the app.
async fn app_with_an_admin(
    w: &World,
    keys: &Arc<knoggin_state::FieldKeys>,
) -> (UserId, UserId, knoggin_state::record::StoreRecord) {
    use knoggin_state::record::{AppAction, AppEvent, Member, MemberRole};

    let users = Users::new(w.db.clone(), keys.clone());
    let now = w.clock.now();
    let mut people = Vec::new();
    for subject in ["owner", "admin"] {
        let new = NewUser {
            id: user(),
            issuer: "https://issuer.example".into(),
            subject: knoggin_core::Sensitive::new(subject.into()),
            email: None,
            email_verified: false,
            name: None,
        };
        let personal = NewStore {
            id: StoreId::from_uuid(Uuid::now_v7()),
            name: knoggin_core::Sensitive::new("Personal".into()),
        };
        people.push(users.create(new, personal, now).await.unwrap().0.value.id);
    }
    let (owner, admin) = (people[0], people[1]);
    let app = w.app(owner, false, true).await;
    let event = AppEvent {
        id: Uuid::now_v7(),
        at_ms: now,
        actor: Some(owner),
        actor_key: None,
        as_server_admin: false,
        action: AppAction::MemberAdded,
        subject: Some(admin),
        detail: None,
    };
    let member = Member {
        store_id: app.id,
        user_id: admin,
        role: MemberRole::Admin,
        joined_ms: now,
        role_since_ms: now,
        added_by: Some(owner),
    };
    Members::new(w.db.clone(), keys.clone())
        .add(&member, &event)
        .await
        .unwrap();
    (owner, admin, app)
}

/// A removal that marked its person but handed nothing on, and that nobody uses: the
/// reconcile loop's next pass hands the shared app to its app admin.
#[tokio::test]
async fn the_reconcile_loop_finishes_a_hand_over_a_removal_left_undone() {
    use knoggin_state::record::DeletedBy;

    let w = World::new().await;
    let keys = Arc::new(test_field_keys());
    let (owner, admin, app) = app_with_an_admin(&w, &keys).await;
    let now = w.clock.now();
    Users::new(w.db.clone(), keys.clone())
        .update(owner, |u| {
            u.deleted_at_ms = Some(now);
            u.deleted_by = Some(DeletedBy::Admin);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let f = w.fleet(BUILD, true, |_| {});
    f.take_leadership().await.unwrap();
    f.pass(&mut Reconciler::default()).await.unwrap();
    let stores = Stores::new(w.db.clone(), keys);
    let record = stores.get(app.id).await.unwrap().unwrap().value;
    assert_eq!(record.user_id, admin);
    assert_eq!(record.deleted_at_ms, None);
}

/// Its owner is removed while the app's container runs: the hand-over parks that container
/// once, and the next request is served by a new one charged to the new owner.
#[tokio::test]
async fn a_hand_over_parks_the_apps_container_once_and_the_next_request_is_served() {
    hand_over_and_reclaim(false).await;
}

#[tokio::test]
async fn reconcile_recovers_an_existing_move_with_no_park_request() {
    hand_over_and_reclaim(true).await;
}

#[tokio::test]
async fn a_standing_upgrade_park_cannot_serve_new_requests_after_hand_over() {
    use knoggin_state::record::DeletedBy;
    use knoggin_state::removal::{self, Removal};

    let w = World::new().await;
    let keys = Arc::new(test_field_keys());
    let (owner, admin, app) = app_with_an_admin(&w, &keys).await;
    let slot = app.slot();
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 5_000);
    let get = || Request::get("/v1/memories").body(Body::empty()).unwrap();
    let first = echoed_container(send_as(&f, ctx_for(admin, app.id), serving(&app), get()).await)
        .await
        .parse()
        .unwrap();
    let requested_at = w.clock.now();
    // Record the park while leaving its delivery pending. The old peer still serves.
    removal::request_park(&w.leases(), slot, ParkReason::Upgrade, requested_at)
        .await
        .unwrap();
    w.clock.advance(1_000);
    let state = Removal::new(w.db.clone(), keys.clone(), 5);
    removal::remove_user(&state, owner, DeletedBy::Admin, None, w.clock.now())
        .await
        .unwrap();
    let moved = Stores::new(w.db.clone(), keys)
        .get(app.id)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(moved.user_id, admin);
    let lease = w.lease_of(slot).await;
    assert_eq!(lease.state, LeaseState::Warm);
    assert_eq!(lease.park_requested(), Some(ParkReason::Upgrade));
    assert_eq!(lease.park_requested_ms(), Some(requested_at));
    assert_eq!(
        w.containers()
            .get(first)
            .await
            .unwrap()
            .unwrap()
            .value
            .charged_to,
        Some(owner)
    );

    // Exercise a request whose routing context was prepared before the move.
    let waiting = send_as(&f, ctx_for(admin, app.id), serving(&app), get());
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(5_100)).await;
    tokio::time::resume();
    let r = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "2");
    assert_eq!(body_json(r).await["error"]["code"], "upgrading");
    let events = Request::get("/v1/ui/events").body(Body::empty()).unwrap();
    let r = send_as(&f, ctx_for(admin, app.id), serving(&moved), events).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "2");
    assert_eq!(w.control.seen.lock().unwrap().len(), 1);
    assert_eq!(w.control.parks.load(Ordering::SeqCst), 0);
    assert_eq!(w.lease_of(slot).await, lease);

    f.finish_parked(first).await.unwrap();
    let parked = w.lease_of(slot).await;
    assert_eq!(parked.state, LeaseState::Parked);
    assert_eq!(parked.park_requested(), None);
    let r = send_as(&f, ctx_for(admin, app.id), serving(&moved), get()).await;
    let next = w.lease_of(slot).await;
    let next_id = next.container_id.unwrap();
    assert_eq!(echoed_container(r).await, next_id.to_string());
    assert_ne!(next_id, first);
    assert!(next.generation > lease.generation);
    assert_eq!(
        w.containers()
            .get(next_id)
            .await
            .unwrap()
            .unwrap()
            .value
            .charged_to,
        Some(admin)
    );
}

#[tokio::test]
async fn ending_a_restore_after_hand_over_keeps_the_old_peer_parked_for_the_move() {
    use knoggin_http::edge::snapshots::SnapshotPlace;
    use knoggin_server::router::place::RouterPlace;
    use knoggin_state::record::DeletedBy;
    use knoggin_state::removal::{self, Removal};

    let w = World::new().await;
    let keys = Arc::new(test_field_keys());
    let (owner, admin, app) = app_with_an_admin(&w, &keys).await;
    let slot = app.slot();
    w.control.exit_on_park.store(false, Ordering::SeqCst);
    let f = w.fleet(BUILD, true, |_| {});
    let old = f
        .acquire(slot, owner, Duration::from_secs(8))
        .await
        .unwrap()
        .value;
    let id = old.container_id.unwrap();
    let state = Removal::new(w.db.clone(), keys, 5);
    let place = RouterPlace::new(f.clone());
    removal::request_park(&w.leases(), slot, ParkReason::Restore, w.clock.now())
        .await
        .unwrap();
    place.restore_ended(app.id).await;
    assert_eq!(w.lease_of(slot).await, old);

    removal::request_park(&w.leases(), slot, ParkReason::Restore, w.clock.now())
        .await
        .unwrap();
    removal::remove_user(&state, owner, DeletedBy::Admin, None, w.clock.now())
        .await
        .unwrap();
    assert_eq!(
        w.lease_of(slot).await.park_requested(),
        Some(ParkReason::Restore)
    );

    place.restore_ended(app.id).await;
    let lease = w.lease_of(slot).await;
    assert_eq!(lease.generation, old.generation);
    assert_eq!(lease.container_id, Some(id));
    assert_eq!(lease.park_requested(), Some(ParkReason::Moved));
    let events = Request::get("/v1/ui/events").body(Body::empty()).unwrap();
    let r = send_as(&f, ctx_for(admin, app.id), serving(&app), events).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(w.control.seen.lock().unwrap().is_empty());

    f.finish_parked(id).await.unwrap();
    let fresh = f
        .acquire(slot, owner, Duration::from_secs(8))
        .await
        .unwrap()
        .value;
    assert!(fresh.generation > old.generation);
    assert_ne!(fresh.container_id, Some(id));
    assert_eq!(
        w.containers()
            .get(fresh.container_id.unwrap())
            .await
            .unwrap()
            .unwrap()
            .value
            .charged_to,
        Some(admin)
    );
}

#[derive(Debug)]
struct SlowWarmLookup {
    db: Arc<dyn StateDb>,
    container: String,
    store: String,
    owner_reads: AtomicUsize,
}

#[async_trait::async_trait]
impl StateDb for SlowWarmLookup {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        if pk == self.store {
            self.owner_reads.fetch_add(1, Ordering::SeqCst);
        }
        if (pk == "containers" && sk == self.container) || pk == self.store {
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        self.db.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        self.db.query(pk, prefix, limit, after).await
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        self.db.write(writes).await
    }
}

#[tokio::test]
async fn warm_app_park_ownership_reads_share_the_claim_deadline() {
    use tokio::time::{advance, pause, resume};

    for (reason, code) in [
        (ParkReason::Upgrade, "upgrading"),
        (ParkReason::Restore, "unavailable"),
    ] {
        let mut w = World::new().await;
        let owner = user();
        let app = w.app(owner, false, true).await;
        let slot = app.slot();
        let f = w.fleet(BUILD, true, |_| {});
        let id = f
            .acquire(slot, owner, Duration::from_secs(8))
            .await
            .unwrap()
            .value
            .container_id
            .unwrap();
        // A park which has not closed the peer. Its owner and container charge still agree.
        knoggin_state::removal::request_park(&w.leases(), slot, reason, w.clock.now())
            .await
            .unwrap();
        let lease = w.lease_of(slot).await;
        assert_eq!(lease.park_requested(), Some(reason));
        let db = Arc::new(SlowWarmLookup {
            db: w.db.clone(),
            container: id.to_string(),
            store: format!("store#{}", app.id),
            owner_reads: AtomicUsize::new(0),
        });
        w.db = db.clone();
        let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 100);
        let send = |f: Arc<Fleet>, path| {
            let req = Request::get(path).body(Body::empty()).unwrap();
            let ctx = ctx_for(owner, app.id);
            let target = serving(&app);
            async move { send_as(&f, ctx, target, req).await }
        };

        pause();
        let waiting = send(f.clone(), "/v1/memories");
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert_eq!(db.owner_reads.load(Ordering::SeqCst), 0);
        advance(Duration::from_millis(65)).await;
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert_eq!(db.owner_reads.load(Ordering::SeqCst), 1);
        advance(Duration::from_millis(40)).await;
        let std::task::Poll::Ready(r) = futures_util::poll!(&mut waiting) else {
            panic!("{reason:?}: the claim deadline passed during the owner lookup");
        };
        resume();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.headers()[header::RETRY_AFTER], "2");
        assert_eq!(body_json(r).await["error"]["code"], code);
        assert!(w.control.seen.lock().unwrap().is_empty());
        assert_eq!(w.lease_of(slot).await, lease);

        // The same reads finish in a longer claim window, and event streams still
        // follow their own warm-only path even with the shorter setting.
        let long = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 5_000);
        assert_eq!(
            echoed_container(send(long, "/v1/memories").await).await,
            id.to_string()
        );
        assert_eq!(
            echoed_container(send(f, "/v1/ui/events").await).await,
            id.to_string()
        );
        assert_eq!(db.owner_reads.load(Ordering::SeqCst), 3);
        assert_eq!(w.lease_of(slot).await, lease);
    }
}

async fn hand_over_and_reclaim(legacy_missing_park: bool) {
    use knoggin_state::record::DeletedBy;
    use knoggin_state::removal::{self, Removal};

    let w = World::new().await;
    let keys = Arc::new(test_field_keys());
    let (owner, admin, app) = app_with_an_admin(&w, &keys).await;
    w.control.exit_on_park.store(false, Ordering::SeqCst);
    let f = w.fleet(BUILD, true, |_| {});
    let get = || Request::get("/v1/memories").body(Body::empty()).unwrap();
    let r = send_as(&f, ctx_for(admin, app.id), serving(&app), get()).await;
    let first = echoed_container(r).await;
    let original = w.lease_of(app.slot()).await;
    let state = Removal::new(w.db.clone(), keys.clone(), 5);
    removal::remove_user(&state, owner, DeletedBy::Admin, None, w.clock.now())
        .await
        .unwrap();
    let moved = Stores::new(w.db.clone(), keys)
        .get(app.id)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!((moved.user_id, moved.deleted_at_ms), (admin, None));
    let recorded = w.leases().get(app.slot()).await.unwrap().unwrap();
    assert_eq!(recorded.value.park_requested(), Some(ParkReason::Moved));
    if legacy_missing_park {
        // Older state could commit an owner change without recording a park.
        w.leases()
            .put(app.slot(), &original, recorded.cond())
            .await
            .unwrap();
    }
    assert!(f.take_leadership().await.unwrap());
    f.pass(&mut Reconciler::default()).await.unwrap();
    assert_eq!(
        w.lease_of(app.slot()).await.park_requested(),
        Some(ParkReason::Moved)
    );
    assert_eq!(w.control.parks.load(Ordering::SeqCst), 1, "asked to park");
    // The stand-in reports that its save and park finished.
    w.clock.advance(1_000);
    f.finish_parked(first.parse().unwrap()).await.unwrap();
    assert_eq!(w.lease_of(app.slot()).await.state, LeaseState::Parked);
    // The request captured the old owner. Its new claim still charges the current owner.
    let r = send_as(&f, ctx_for(admin, app.id), serving(&app), get()).await;
    let next = echoed_container(r).await;
    assert_ne!(next, first, "a new container serves it");
    assert_eq!(w.control.parks.load(Ordering::SeqCst), 1, "parked once");
    let claimed: Vec<_> = w
        .containers()
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.value.state == ContainerState::Claimed)
        .collect();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].value.charged_to, Some(admin));
}

#[tokio::test]
async fn a_streamed_request_waits_for_a_container_that_accepts_its_body() {
    let w = World::new().await;
    let f = w.fleet(BUILD, true, |_| {});
    let owner = user();
    let app = w.app(owner, false, true).await;
    let previous = f
        .acquire(app.slot(), owner, Duration::from_secs(8))
        .await
        .unwrap();
    *w.control.behaviour.lock().unwrap() = Behaviour::Parking;
    let produced = Arc::new(AtomicUsize::new(0));
    let count = produced.clone();
    let body = Body::from_stream(futures_util::stream::iter(0..3).map(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'x'; 512 * 1024]))
    }));
    let req = Request::post("/v1/import").body(body).unwrap();
    let arrival = w.control.forward_seen.notified();
    let forwarded = send_as(&f, ctx_for(owner, app.id), serving(&app), req);
    tokio::pin!(forwarded);
    tokio::select! {
        () = arrival => {}
        r = &mut forwarded => panic!("the forwarder answered before waiting: {}", r.status()),
    }
    assert_eq!(
        produced.load(Ordering::SeqCst),
        0,
        "a parking reply consumes no client bytes"
    );
    // The stub remains reachable long enough for its parking answer to arrive. The
    // parked lease is the acknowledgement the router waits for before making a claim.
    *w.control.behaviour.lock().unwrap() = Behaviour::Echo;
    let mut parked = previous.value.clone();
    w.clock.advance(1_000);
    parked.set_state(LeaseState::Parked, w.clock.now());
    w.leases()
        .put(app.slot(), &parked, previous.cond())
        .await
        .unwrap();
    let r = forwarded.await;
    assert_eq!(r.status(), StatusCode::OK);
    let answer = body_json(r).await;
    assert_eq!(answer["bodyBytes"], 3 * 512 * 1024);
    assert_ne!(
        answer["container"],
        previous.value.container_id.unwrap().to_string()
    );
    assert_eq!(
        produced.load(Ordering::SeqCst),
        3,
        "the body was read only once"
    );
    assert_eq!(w.control.seen.lock().unwrap().len(), 2);
    f.finish_parked(previous.value.container_id.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_deferred_body_keeps_the_original_claim_deadline_until_admission() {
    use tokio::time::{advance, pause, resume};

    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 10_000);
    let owner = user();
    let app = w.app(owner, false, true).await;
    f.acquire(app.slot(), owner, Duration::from_secs(8))
        .await
        .unwrap();
    *w.control.behaviour.lock().unwrap() = Behaviour::Parking;
    let produced = Arc::new(AtomicUsize::new(0));
    let count = produced.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        count.fetch_add(1, Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"import contents"))
    }));
    let req = Request::post("/v1/import").body(body).unwrap();
    let forwarded = send_as(&f, ctx_for(owner, app.id), serving(&app), req);
    tokio::pin!(forwarded);
    tokio::select! {
        () = w.control.forward_seen.notified() => {}
        r = &mut forwarded => panic!("the first attempt should be refused: {}", r.status()),
    }
    // The next attempt reaches a warm, reachable peer which has yet to read the body.
    *w.control.behaviour.lock().unwrap() = Behaviour::Hang;
    pause();
    advance(Duration::from_secs(8)).await;
    resume();
    tokio::select! {
        () = w.control.forward_seen.notified() => {}
        r = &mut forwarded => panic!("the second attempt should wait: {}", r.status()),
    }
    assert!(futures_util::poll!(&mut forwarded).is_pending());
    assert_eq!(produced.load(Ordering::SeqCst), 0);

    pause();
    advance(Duration::from_secs(3)).await;
    let std::task::Poll::Ready(r) = futures_util::poll!(&mut forwarded) else {
        panic!("the original claim deadline passed before admission");
    };
    resume();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "2");
    assert_eq!(body_json(r).await["error"]["code"], "unavailable");
    assert_eq!(produced.load(Ordering::SeqCst), 0);
    assert_eq!(w.control.seen.lock().unwrap().len(), 2);
    assert_eq!(w.lease_of(app.slot()).await.state, LeaseState::Warm);
}

#[derive(Debug)]
struct HeldStop {
    inner: Arc<FakeLauncher>,
    stopping: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Launcher for HeldStop {
    async fn launch(&self, spec: &ContainerSpec) -> Result<LaunchHandle, LaunchError> {
        self.inner.launch(spec).await
    }

    async fn describe(&self, handles: &[LaunchHandle]) -> Result<Vec<ContainerInfo>, LaunchError> {
        self.inner.describe(handles).await
    }

    async fn list(&self) -> Result<Vec<ContainerInfo>, LaunchError> {
        self.inner.list().await
    }

    async fn stop(&self, handle: &LaunchHandle, reason: &str) -> Result<(), LaunchError> {
        assert_eq!(reason, "unresponsive");
        self.stopping.notify_one();
        self.release.notified().await;
        self.inner.stop(handle, reason).await
    }
}

#[tokio::test]
async fn an_unadmitted_request_expires_while_the_dead_peer_is_still_being_stopped() {
    use tokio::time::{Instant, advance, pause, resume, sleep_until};

    let w = World::new().await;
    let launcher = Arc::new(HeldStop {
        inner: w.launcher.clone(),
        stopping: Default::default(),
        release: Default::default(),
    });
    let claim_wait = Duration::from_secs(10);
    let f = w.fleet_on(launcher.clone(), BUILD, true, |c| {
        c.containers.claim_wait_ms = claim_wait.as_millis().try_into().unwrap();
    });
    let owner = user();
    let app = w.app(owner, false, true).await;
    let slot = app.slot();
    let old = f.acquire(slot, owner, claim_wait).await.unwrap().value;
    let first = old.container_id.unwrap();
    *w.control.behaviour.lock().unwrap() = Behaviour::Dead;

    let produced = Arc::new(AtomicUsize::new(0));
    let count = produced.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        count.fetch_add(1, Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"import contents"))
    }));
    let req = Request::post("/v1/import").body(body).unwrap();
    let waiting = send_as(&f, ctx_for(owner, app.id), serving(&app), req);
    tokio::pin!(waiting);
    // The forwarder starts the claim window in its first poll. Let the real loopback
    // traffic reach the held stop, then drive the already-running clock to expiry.
    let started = Instant::now();
    assert!(futures_util::poll!(&mut waiting).is_pending());
    let just_after = Instant::now() + claim_wait + Duration::from_millis(5);
    let just_before = started + claim_wait - Duration::from_millis(25);
    tokio::select! {
        () = launcher.stopping.notified() => {}
        r = &mut waiting => panic!("the request answered before cleanup started: {}", r.status()),
        () = sleep_until(just_before) => panic!("cleanup did not start during the claim window"),
    }
    let record = w.containers().get(first).await.unwrap().unwrap().value;
    assert_eq!(record.state, ContainerState::Claimed);
    assert_eq!(record.stop_reason(), Some(StopReason::Unresponsive));
    assert_eq!(w.lease_of(slot).await, old);
    pause();
    advance(just_before.saturating_duration_since(Instant::now())).await;
    assert!(futures_util::poll!(&mut waiting).is_pending());
    advance(just_after.saturating_duration_since(Instant::now())).await;
    let std::task::Poll::Ready(r) = futures_util::poll!(&mut waiting) else {
        panic!("cleanup held the request past the original claim deadline");
    };
    resume();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "2");
    assert_eq!(body_json(r).await["error"]["code"], "unavailable");
    assert_eq!(produced.load(Ordering::SeqCst), 0);
    assert_eq!(w.lease_of(slot).await, old);

    launcher.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while w.lease_of(slot).await.state != LeaseState::Parked {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(w.state(first).await, ContainerState::Gone);
    let parked = w.lease_of(slot).await;
    assert_eq!(parked.generation, old.generation);
    assert_eq!(parked.abnormal_ends(w.clock.now()).len(), 1);
    *w.control.behaviour.lock().unwrap() = Behaviour::Echo;
    let get = Request::get("/v1/memories").body(Body::empty()).unwrap();
    let r = send_as(&f, ctx_for(owner, app.id), serving(&app), get).await;
    let next = w.lease_of(slot).await;
    let next_id = next.container_id.unwrap();
    assert_eq!(echoed_container(r).await, next_id.to_string());
    assert_ne!(next_id, first);
    assert_eq!(next.state, LeaseState::Warm);
    assert!(next.generation > old.generation);
    assert_eq!(w.control.seen.lock().unwrap().len(), 2);
    assert_eq!(produced.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_admitted_deferred_body_keeps_the_ordinary_operation_timeout() {
    use tokio::time::{advance, pause, resume};

    let w = World::new().await;
    let f = w.fleet(BUILD, true, |c| c.containers.claim_wait_ms = 1_000);
    let owner = user();
    let app = w.app(owner, false, true).await;
    f.acquire(app.slot(), owner, Duration::from_secs(8))
        .await
        .unwrap();
    let (admitted, admission) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        admitted.send(()).unwrap();
        std::future::pending::<Result<bytes::Bytes, std::io::Error>>().await
    }));
    let req = Request::post("/v1/memories")
        .header("x-short-limit", "1")
        .body(body)
        .unwrap();
    let forwarded = send_as(&f, ctx_for(owner, app.id), serving(&app), req);
    tokio::pin!(forwarded);
    tokio::select! {
        result = admission => result.unwrap(),
        r = &mut forwarded => panic!("the peer should read the body: {}", r.status()),
    }
    pause();
    advance(Duration::from_millis(1_100)).await;
    assert!(futures_util::poll!(&mut forwarded).is_pending());
    advance(Duration::from_secs(1)).await;
    let std::task::Poll::Ready(r) = futures_util::poll!(&mut forwarded) else {
        panic!("the ordinary operation deadline passed");
    };
    resume();
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body_json(r).await["error"]["code"], "timeout");
    assert_eq!(w.control.seen.lock().unwrap().len(), 1);
}
