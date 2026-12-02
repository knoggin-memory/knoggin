// SPDX-License-Identifier: AGPL-3.0-only
//! The admin commands on a server (restore, the bucket self-test, `retire-before` and
//! key rotation), in process: the state file in
//! memory, `MemoryStorage`, and for the restore the real container role and broker.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use http::{Method, StatusCode};
use knoggin_core::snapshot::SnapshotName;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_crypto::source::{FileRule, create_key_file, read_key_file};
use knoggin_crypto::testing::test_provider;
use knoggin_crypto::{KeyProvider, LocalKeyProvider, MasterKeySet};
use knoggin_server::admin::{
    Admin, AdminError, BucketStep, CONTAINERS_RUN, ItemKey, MasterKey, NOT_PREPARED, RestoreFlags,
    RestoreOutcome, RetireBefore, Rotated, STOP_ALL_WAIT, StopAll, bucket_selftest, cannot_write,
    finish_key_set, nothing_to_clear, prepare_rotation, replace_key_set, rotate_master_key,
    selftest, stop_all,
};
use knoggin_server::launcher::{ContainerEnv, ContainerSpec, Launcher, LogLevel};
use knoggin_server::link::{CertPin, InternalSecret};
use knoggin_server::storage::{
    Fault, MemoryStorage, ObjectInfo, ObjectStorage, SignedRequest, StorageError, Weakness, names,
};
use knoggin_server::testing::{FakeLauncher, StubControl, stub_runner};
use knoggin_state::record::{
    AbandonedRange, Actor, ApiKey, BuildSpec, Container, ContainerState, LeaseState, ParkReason,
    Permission, RestoreState, StoreRecord, User,
};
use knoggin_state::testing::{StopsAfter, TestClock};
use knoggin_state::{
    ApiKeys, Cond, Containers, FieldKeys, Item, LocalFileDb, Meta, NewApiKey, NewStore, NewUser,
    Sessions, StateDb, StateError, Stores, Users,
};
use support::{Options, Rig, eventually, quick, settings};
use uuid::Uuid;

const GIB: u64 = 1 << 30;
const SECONDS: Duration = Duration::from_secs(10);
const NO_FLAGS: RestoreFlags = RestoreFlags {
    undo_forgets: false,
    below_floor: false,
};

/// The target of the restore that waits, as a name.
fn target_of(record: &knoggin_state::record::StoreRecord) -> Option<SnapshotName> {
    record.restore.and_then(|r| r.target.name())
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn admin_of(rig: &Rig) -> Admin {
    Admin::new(
        rig.db.clone(),
        Arc::new(knoggin_state::testing::test_field_keys()),
        Arc::new(rig.storage.without_delete()),
        rig.clock.clock(),
    )
}

fn summaries(body: &[u8]) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["summary"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_bucket_self_test_passes_and_fails_at_each_broken_property() {
    let clock = TestClock::new();
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    // The router's handle: its deletes are refused.
    let router = storage.without_delete();
    let now = || Timestamp::from_millis(clock.now());
    bucket_selftest(&router, &http(), now(), false)
        .await
        .unwrap();
    // A run leaves only its own uploads, under `selftest/`.
    assert!(
        storage
            .keys()
            .iter()
            .all(|k| k.starts_with(names::SELFTEST))
    );
    assert_eq!(storage.keys().len(), 1);

    storage.set_fault(Fault::Fail).await.unwrap();
    assert_eq!(
        bucket_selftest(&router, &http(), now(), false)
            .await
            .unwrap_err()
            .step,
        BucketStep::Upload
    );
    storage.set_fault(Fault::None).await.unwrap();
    for (weakness, step) in [
        (Weakness::Overwrites, BucketStep::CreateOnly),
        (Weakness::Unsigned, BucketStep::Signed),
        (Weakness::NoExpiry, BucketStep::Expiry),
        (Weakness::StaleListing, BucketStep::Listing),
        (Weakness::RouterMayDelete, BucketStep::NoDelete),
    ] {
        storage.weaken(Some(weakness));
        let failure = bucket_selftest(&router, &http(), now(), false)
            .await
            .unwrap_err();
        assert_eq!(failure.step, step, "{weakness:?}: {failure}");
        storage.weaken(None);
    }
    bucket_selftest(&router, &http(), now(), false)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_router_key_that_can_delete_fails_the_bucket_self_test() {
    let clock = TestClock::new();
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    let now = Timestamp::from_millis(clock.now());
    let failure = bucket_selftest(&storage, &http(), now, false)
        .await
        .unwrap_err();
    assert_eq!(failure.step, BucketStep::NoDelete);
    assert_eq!(
        failure.to_string(),
        "bucket check no_delete failed: the router's bucket key may delete objects: give it \
         read, list and create-only upload, and nothing else"
    );
    // The check deleted the object it uploaded, not some other name.
    assert!(storage.keys().is_empty());
}

/// The stand-in bucket, whose delete call gives a fixed answer.
struct DeleteAnswers(MemoryStorage, StorageError);
#[async_trait::async_trait]
impl ObjectStorage for DeleteAnswers {
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.0.list(prefix).await
    }
    async fn presign_get(
        &self,
        key: &str,
        ttl: Duration,
        now: Timestamp,
    ) -> Result<SignedRequest, StorageError> {
        self.0.presign_get(key, ttl, now).await
    }
    async fn presign_put_new(
        &self,
        key: &str,
        len: u64,
        ttl: Duration,
        now: Timestamp,
    ) -> Result<SignedRequest, StorageError> {
        self.0.presign_put_new(key, len, ttl, now).await
    }
    async fn delete(&self, _: &[String]) -> Result<(), StorageError> {
        Err(self.1.clone())
    }
}

#[tokio::test]
async fn a_refusal_other_than_access_denied_fails_the_delete_check() {
    let clock = TestClock::new();
    let storage = DeleteAnswers(
        MemoryStorage::start(clock.clock()).await.unwrap(),
        StorageError::Refused("NotImplemented".into()),
    );
    let now = Timestamp::from_millis(clock.now());
    let failure = bucket_selftest(&storage, &http(), now, false)
        .await
        .unwrap_err();
    assert_eq!(
        (failure.step, failure.reason.as_str()),
        (
            BucketStep::NoDelete,
            "the bucket refused the delete with NotImplemented, not AccessDenied, so the check \
             cannot tell whether the router's bucket key may delete objects; if this bucket cannot \
                 separate the rights, set storage.router_may_delete = true"
        )
    );
}

#[tokio::test]
async fn an_outage_at_the_delete_check_fails_the_bucket_self_test() {
    let clock = TestClock::new();
    let storage = DeleteAnswers(
        MemoryStorage::start(clock.clock()).await.unwrap(),
        StorageError::Unavailable,
    );
    let now = Timestamp::from_millis(clock.now());
    let failure = bucket_selftest(&storage, &http(), now, false)
        .await
        .unwrap_err();
    assert_eq!(
        (failure.step, failure.reason.as_str()),
        (BucketStep::NoDelete, "the bucket cannot be reached")
    );
}

#[tokio::test]
async fn the_override_lets_a_router_key_that_can_delete_pass_with_a_warning() {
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
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let clock = TestClock::new();
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    let now = Timestamp::from_millis(clock.now());
    bucket_selftest(&storage, &http(), now, true).await.unwrap();
    // Nothing was deleted: the check does not run under the override.
    assert_eq!(storage.keys().len(), 1);
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<_> = log
        .lines()
        .filter(|l| l.contains("WARN") && l.contains("storage.router_may_delete"))
        .collect();
    assert_eq!(warnings.len(), 1, "{log}");
}

#[tokio::test]
async fn the_admin_self_test_checks_the_database_the_key_provider_and_the_bucket() {
    let clock = TestClock::new();
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    let router = storage.without_delete();
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let keys = knoggin_crypto::testing::test_provider();
    let now = Timestamp::from_millis(clock.now());
    let report = selftest(db.clone(), &keys, &router, &http(), now, false, false).await;
    assert!(report.passed(), "{report:?}");
    storage.weaken(Some(Weakness::NoExpiry));
    let report = selftest(db, &keys, &router, &http(), now, false, false).await;
    assert!(!report.passed());
    assert!(report.database.is_ok() && report.key_provider.is_ok());
    assert_eq!(report.bucket.unwrap_err().step, BucketStep::Expiry);
}

#[tokio::test]
async fn retire_before_sets_and_clears_the_time_and_counts_active_leases() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    // No router has written the rollout record yet.
    assert!(admin.retire_before(RetireBefore::Now).await.is_err());
    let meta = Meta::new(rig.db.clone());
    let own = BuildSpec {
        build: "0.1.0".into(),
        spec: String::new(),
    };
    knoggin_server::rollout::at_start(&meta, &own, false)
        .await
        .unwrap();
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    rig.lease(a.slot(), &c, rig.generation()).await;
    assert_eq!(admin.retire_before(RetireBefore::Now).await.unwrap(), 1);
    let record = meta.rollout().await.unwrap().unwrap().value;
    assert_eq!(record.retire_before_ms, Some(rig.clock.now()));
    assert_eq!(record.claim, own);
    let at = Timestamp::parse_rfc3339("2026-11-23T10:00:00Z").unwrap();
    admin.retire_before(RetireBefore::At(at)).await.unwrap();
    assert_eq!(
        meta.rollout()
            .await
            .unwrap()
            .unwrap()
            .value
            .retire_before_ms,
        Some(at.millis())
    );
    admin.retire_before(RetireBefore::Clear).await.unwrap();
    assert_eq!(
        meta.rollout()
            .await
            .unwrap()
            .unwrap()
            .value
            .retire_before_ms,
        None
    );
}

/// An admin over a database in memory, for the tests that run on paused time.
async fn bare_admin(clock: &TestClock) -> (Admin, Containers) {
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    let admin = Admin::new(
        db.clone(),
        Arc::new(knoggin_state::testing::test_field_keys()),
        Arc::new(storage.without_delete()),
        clock.clock(),
    );
    (admin, Containers::new(db))
}

/// Writes a container record in `state` that started at `started_ms`.
async fn container_record(containers: &Containers, state: ContainerState, started_ms: i64) -> Uuid {
    let id = Uuid::now_v7();
    let mut c = Container::starting(id, "0.1.0".into(), String::new(), started_ms, i64::MAX);
    c.state = state;
    containers.put(&c, Cond::Absent).await.unwrap();
    id
}

#[tokio::test(start_paused = true)]
async fn retire_before_wait_ends_when_the_last_older_container_is_gone() {
    let clock = TestClock::new();
    let (admin, containers) = bare_admin(&clock).await;
    let before = Timestamp::from_millis(1_000_000);
    for state in [
        ContainerState::Starting,
        ContainerState::Ready,
        ContainerState::Claimed,
    ] {
        container_record(&containers, state, 999_999).await;
    }
    // Gone, or started at or after the time: not waited for.
    container_record(&containers, ContainerState::Gone, 1).await;
    container_record(&containers, ContainerState::Claimed, 1_000_000).await;
    let started = tokio::time::Instant::now();
    assert_eq!(
        admin
            .wait_retired(before, Duration::from_secs(10))
            .await
            .unwrap(),
        3
    );
    // At the deadline, not a look later.
    assert_eq!(started.elapsed(), Duration::from_secs(10));

    // The last older container goes 5 s in: the wait returns at the next look.
    let last = container_record(&containers, ContainerState::Claimed, 0).await;
    for c in containers.list().await.unwrap() {
        if c.value.started_ms < before.millis() && c.value.id != last {
            let mut gone = c.value.clone();
            gone.state = ContainerState::Gone;
            containers.put(&gone, c.cond()).await.unwrap();
        }
    }
    let ending = {
        let containers = containers.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let c = containers.get(last).await.unwrap().unwrap();
            let mut gone = c.value.clone();
            gone.state = ContainerState::Gone;
            containers.put(&gone, c.cond()).await.unwrap();
        })
    };
    let started = tokio::time::Instant::now();
    assert_eq!(
        admin
            .wait_retired(before, Duration::from_secs(300))
            .await
            .unwrap(),
        0
    );
    assert_eq!(started.elapsed(), Duration::from_secs(6));
    ending.await.unwrap();
}

/// `retire-before --stop-all` stops launches in the rollout record; another time keeps
/// them stopped, and only `retire-before clear` lets them start again.
#[tokio::test]
async fn stop_launches_holds_until_retire_before_clear() {
    let clock = TestClock::new();
    let (admin, _) = bare_admin(&clock).await;
    let meta = Meta::new(admin.db.clone());
    let read = || async { meta.rollout().await.unwrap().unwrap().value };
    // No router has written the rollout record yet.
    assert!(matches!(
        admin.stop_launches().await,
        Err(AdminError::Refused(_))
    ));
    let own = BuildSpec {
        build: "0.1.0".into(),
        spec: String::new(),
    };
    knoggin_server::rollout::at_start(&meta, &own, false)
        .await
        .unwrap();
    assert!(!read().await.launches_stopped);

    admin.retire_before(RetireBefore::Now).await.unwrap();
    admin.stop_launches().await.unwrap();
    let record = read().await;
    assert!(record.launches_stopped);
    assert_eq!(record.retire_before_ms, Some(clock.now()));
    assert_eq!(record.claim, own);

    let at = Timestamp::parse_rfc3339("2026-11-23T10:00:00Z").unwrap();
    admin.retire_before(RetireBefore::At(at)).await.unwrap();
    let record = read().await;
    assert!(record.launches_stopped);
    assert_eq!(record.retire_before_ms, Some(at.millis()));

    admin.retire_before(RetireBefore::Clear).await.unwrap();
    let record = read().await;
    assert!(!record.launches_stopped);
    assert_eq!(record.retire_before_ms, None);
}

/// `retire-before clear` before any router has started (the chart runs it on every install,
/// maybe before the routers): nothing to clear, and nothing is written, in memory and in a
/// state file. A time still needs a router's record.
#[tokio::test]
async fn retire_before_clear_before_any_router_has_nothing_to_clear_and_writes_nothing() {
    let clock = TestClock::new();
    let dir = tempfile::tempdir().unwrap();
    let keys = knoggin_crypto::testing::test_provider();
    let file = LocalFileDb::create(dir.path(), &keys, clock.clock())
        .await
        .unwrap();
    let file_sequence = file.sequence();
    let in_memory: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    for (db, sequence) in [
        (in_memory, None),
        (Arc::new(file) as Arc<dyn StateDb>, Some(file_sequence)),
    ] {
        let before = sequence.as_ref().map(|s| *s.borrow());
        assert!(nothing_to_clear(db.clone()).await.unwrap());
        let storage = MemoryStorage::start(clock.clock()).await.unwrap();
        let admin = Admin::new(
            db.clone(),
            Arc::new(knoggin_state::testing::test_field_keys()),
            Arc::new(storage.without_delete()),
            clock.clock(),
        );
        assert_eq!(admin.retire_before(RetireBefore::Clear).await.unwrap(), 0);
        for sk in ["rollout", "schema", "field-key"] {
            assert!(db.get("meta", sk).await.unwrap().is_none(), "{sk}");
        }
        assert!(matches!(
            admin.retire_before(RetireBefore::Now).await,
            Err(AdminError::Refused(_))
        ));
        // No new state file.
        assert_eq!(sequence.as_ref().map(|s| *s.borrow()), before);
        let meta = Meta::new(db.clone());
        let own = BuildSpec {
            build: "0.1.0".into(),
            spec: String::new(),
        };
        knoggin_server::rollout::at_start(&meta, &own, false)
            .await
            .unwrap();
        assert!(!nothing_to_clear(db).await.unwrap());
    }
}

/// `retire-before --stop-all` as the command runs it: launches stop before the wait, so
/// no pool pod appears while users park, then every listed pod is stopped and launches
/// stay stopped. Without `--stop-all` launches go on.
#[tokio::test(start_paused = true)]
async fn retire_and_stop_stops_launches_before_the_wait_and_the_pods() {
    let clock = TestClock::new();
    let (admin, containers) = bare_admin(&clock).await;
    let meta = Meta::new(admin.db.clone());
    let stopped = || async {
        meta.rollout()
            .await
            .unwrap()
            .unwrap()
            .value
            .launches_stopped
    };
    let own = BuildSpec {
        build: "0.1.0".into(),
        spec: String::new(),
    };
    knoggin_server::rollout::at_start(&meta, &own, false)
        .await
        .unwrap();
    let control = Arc::new(StubControl::default());
    let fake = FakeLauncher::new(stub_runner("0.1.0", true, control), clock.clock());
    for _ in 0..2 {
        fake.launch(&user_container()).await.unwrap();
    }

    let done = admin
        .retire_and_stop(RetireBefore::Now, Some(Duration::from_secs(1)), None)
        .await
        .unwrap();
    assert!(done.stopped.is_none());
    assert!(!stopped().await);
    assert_eq!(fake.running(), 2);

    let older = container_record(&containers, ContainerState::Claimed, 0).await;
    let at = RetireBefore::At(Timestamp::from_millis(1_000_000));
    let (done, ()) = tokio::join!(
        admin.retire_and_stop(at, Some(Duration::from_secs(300)), Some(&*fake)),
        async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            // Still waiting: launches have stopped, and no pod has been stopped yet.
            assert!(stopped().await);
            assert_eq!(fake.running(), 2);
            let c = containers.get(older).await.unwrap().unwrap();
            let mut gone = c.value.clone();
            gone.state = ContainerState::Gone;
            containers.put(&gone, c.cond()).await.unwrap();
        }
    );
    let done = done.unwrap();
    assert!(matches!(done.running, Some(Ok(0))));
    assert_eq!(
        done.stopped,
        Some(StopAll {
            stopped: 2,
            left: Some(0)
        })
    );
    assert_eq!(fake.running(), 0);
    assert!(stopped().await);

    admin.retire_before(RetireBefore::Clear).await.unwrap();
    assert!(!stopped().await);
}

/// A database whose reads fail while `down` is set: a failover or a dropped connection.
#[derive(Debug)]
struct Flaky {
    inner: Arc<dyn StateDb>,
    down: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl StateDb for Flaky {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.inner.get(pk, sk).await
    }
    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StateError::Unavailable("the connection dropped".into()));
        }
        self.inner.query(pk, sk_prefix, limit, after).await
    }
    async fn write(&self, writes: Vec<knoggin_state::Write>) -> Result<(), StateError> {
        self.inner.write(writes).await
    }
}

#[tokio::test(start_paused = true)]
async fn retire_before_wait_looks_again_after_a_failed_read() {
    let clock = TestClock::new();
    let inner: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let down = Arc::new(AtomicBool::new(true));
    let storage = MemoryStorage::start(clock.clock()).await.unwrap();
    let admin = Admin::new(
        Arc::new(Flaky {
            inner: inner.clone(),
            down: down.clone(),
        }),
        Arc::new(knoggin_state::testing::test_field_keys()),
        Arc::new(storage.without_delete()),
        clock.clock(),
    );
    let containers = Containers::new(inner);
    let before = Timestamp::from_millis(1_000_000);
    let old = container_record(&containers, ContainerState::Claimed, 0).await;
    // The database is back 5 s in, and the old container is gone by then.
    let back = {
        let (containers, down) = (containers.clone(), down.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let c = containers.get(old).await.unwrap().unwrap();
            let mut gone = c.value.clone();
            gone.state = ContainerState::Gone;
            containers.put(&gone, c.cond()).await.unwrap();
            down.store(false, Ordering::SeqCst);
        })
    };
    let started = tokio::time::Instant::now();
    assert_eq!(
        admin
            .wait_retired(before, Duration::from_secs(300))
            .await
            .unwrap(),
        0
    );
    assert_eq!(started.elapsed(), Duration::from_secs(6));
    back.await.unwrap();

    // Still down at the deadline: an error, at the deadline and not before.
    down.store(true, Ordering::SeqCst);
    let started = tokio::time::Instant::now();
    assert!(matches!(
        admin.wait_retired(before, Duration::from_secs(10)).await,
        Err(AdminError::State(StateError::Unavailable(_)))
    ));
    assert_eq!(started.elapsed(), Duration::from_secs(10));
}

/// A user container's launch for the fake launcher.
fn user_container() -> ContainerSpec {
    let id = Uuid::now_v7();
    ContainerSpec {
        container_id: id,
        spec: String::new(),
        env: ContainerEnv {
            container_id: id,
            launch_secret: InternalSecret::from_bytes([3; 32]).launch_secret(id),
            router_url: "https://ignored.example:8443".into(),
            router_cert_sha256: CertPin::of(b"internal cert"),
            log_level: LogLevel::Warn,
        },
    }
}

#[tokio::test]
async fn stop_all_stops_every_listed_container() {
    let clock = TestClock::new();
    let control = Arc::new(StubControl::default());
    let fake = FakeLauncher::new(stub_runner("0.1.0", true, control), clock.clock());
    for _ in 0..3 {
        fake.launch(&user_container()).await.unwrap();
    }
    assert_eq!(fake.running(), 3);
    let done = stop_all(&*fake, STOP_ALL_WAIT).await;
    assert_eq!(
        done,
        StopAll {
            stopped: 3,
            left: Some(0)
        }
    );
    assert_eq!(fake.running(), 0);
    assert!(fake.list().await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stop_all_reports_the_containers_left_after_150_seconds() {
    let clock = TestClock::new();
    let control = Arc::new(StubControl::default());
    let fake = FakeLauncher::new(stub_runner("0.1.0", true, control), clock.clock());
    for _ in 0..2 {
        fake.launch(&user_container()).await.unwrap();
    }
    fake.fail_stop.store(true, Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    assert_eq!(
        stop_all(&*fake, STOP_ALL_WAIT).await,
        StopAll {
            stopped: 0,
            left: Some(2)
        }
    );
    assert_eq!(started.elapsed(), STOP_ALL_WAIT);
    // A launcher that cannot be reached at the last look.
    fake.unreachable.store(true, Ordering::Relaxed);
    assert_eq!(
        stop_all(&*fake, Duration::from_secs(4)).await,
        StopAll {
            stopped: 0,
            left: None
        }
    );
    fake.fail_stop.store(false, Ordering::Relaxed);
    fake.unreachable.store(false, Ordering::Relaxed);
    assert_eq!(stop_all(&*fake, STOP_ALL_WAIT).await.left, Some(0));
}

/// A state key set file over a database in memory, as Postgres's would be: the database
/// opens for a router only under the key that sealed its schema record, which the end of a
/// rotation seals again under the current key. In re-seal mode it opens while that key is
/// still in the file.
struct FileItemKey {
    db: Arc<dyn StateDb>,
    file: PathBuf,
    sealed_with: Mutex<String>,
}

impl FileItemKey {
    fn new(db: Arc<dyn StateDb>, file: PathBuf) -> Self {
        let sealed_with = Mutex::new(current_id(&file));
        Self {
            db,
            file,
            sealed_with,
        }
    }

    /// What a router's start sees: the schema record opens, and no rotation is unfinished.
    async fn a_router_starts(&self) -> bool {
        let keys = test_provider();
        let db = self.open(&keys, false).await.unwrap();
        Meta::new(db).schema_opens().await.is_ok()
    }
}

fn current_id(file: &Path) -> String {
    read_key_file(file, FileRule::NotWritableByOthers)
        .unwrap()
        .current_kek_id()
}

/// Whether the key set file holds the key `id`.
fn holds(file: &Path, id: &str) -> bool {
    let id = id.strip_prefix("local:").unwrap();
    std::fs::read_to_string(file).unwrap().contains(id)
}

#[async_trait::async_trait]
impl ItemKey for FileItemKey {
    async fn open(
        &self,
        _: &dyn KeyProvider,
        reseal: bool,
    ) -> Result<Arc<dyn StateDb>, AdminError> {
        let sealed_with = self.sealed_with.lock().unwrap().clone();
        if current_id(&self.file) == sealed_with || (reseal && holds(&self.file, &sealed_with)) {
            return Ok(self.db.clone());
        }
        Ok(Arc::new(Closed))
    }

    async fn replace(&self, _: &dyn KeyProvider) -> Result<(), AdminError> {
        let mut set = read_key_file(&self.file, FileRule::NotWritableByOthers).unwrap();
        set.rotate().unwrap();
        replace_key_set(&self.file, &set).map_err(|e| cannot_write(&self.file, &e))
    }

    async fn finish(&self, _: &dyn KeyProvider) -> Result<Vec<String>, AdminError> {
        let set = read_key_file(&self.file, FileRule::NotWritableByOthers).unwrap();
        *self.sealed_with.lock().unwrap() = set.current_kek_id();
        Ok(finish_key_set(&self.file, set))
    }

    fn in_file(&self) -> bool {
        true
    }
}

/// A state key kept in the database, as DynamoDB's state key record is: a rotation
/// replaces it there, whatever the key files allow. Keys are numbered; the database opens
/// for a router only under the one that sealed its schema record.
struct TableItemKey {
    db: Arc<dyn StateDb>,
    current: Mutex<u32>,
    sealed_with: Mutex<u32>,
}

impl TableItemKey {
    fn new(db: Arc<dyn StateDb>) -> Self {
        Self {
            db,
            current: Mutex::new(1),
            sealed_with: Mutex::new(1),
        }
    }

    async fn a_router_starts(&self) -> bool {
        let db = self.open(&test_provider(), false).await.unwrap();
        Meta::new(db).schema_opens().await.is_ok()
    }
}

#[async_trait::async_trait]
impl ItemKey for TableItemKey {
    async fn open(
        &self,
        _: &dyn KeyProvider,
        reseal: bool,
    ) -> Result<Arc<dyn StateDb>, AdminError> {
        if reseal || *self.current.lock().unwrap() == *self.sealed_with.lock().unwrap() {
            return Ok(self.db.clone());
        }
        Ok(Arc::new(Closed))
    }

    async fn replace(&self, _: &dyn KeyProvider) -> Result<(), AdminError> {
        *self.current.lock().unwrap() += 1;
        Ok(())
    }

    async fn finish(&self, _: &dyn KeyProvider) -> Result<Vec<String>, AdminError> {
        *self.sealed_with.lock().unwrap() = *self.current.lock().unwrap();
        Ok(Vec::new())
    }

    fn in_file(&self) -> bool {
        false
    }
}

/// A database whose every item is sealed under another key.
#[derive(Debug)]
struct Closed;

#[async_trait::async_trait]
impl StateDb for Closed {
    async fn get(&self, _: &str, _: &str) -> Result<Option<Item>, StateError> {
        Err(StateError::Corrupt("an item does not open"))
    }
    async fn query(
        &self,
        _: &str,
        _: &str,
        _: usize,
        _: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        Err(StateError::Corrupt("an item does not open"))
    }
    async fn write(&self, _: Vec<knoggin_state::Write>) -> Result<(), StateError> {
        Err(StateError::Corrupt("an item does not open"))
    }
}

/// A server's state in memory with a master key file and a state key file in `dir`, one
/// person with a personal store, an app, an API key and a session, and the rollout record
/// a router writes.
struct Deployment {
    clock: TestClock,
    db: Arc<dyn StateDb>,
    master: PathBuf,
    state: PathBuf,
    user: UserId,
    app: StoreId,
    key_hash: [u8; 32],
    session: [u8; 32],
    /// The person, their stores and the API key as they read before any rotation.
    before: (User, Vec<StoreRecord>, ApiKey),
}

impl Deployment {
    async fn new(dir: &Path) -> Self {
        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let master = dir.join("master_key");
        let state = dir.join("state_key");
        create_key_file(&master, &knoggin_crypto::testing::test_key_set()).unwrap();
        create_key_file(&state, &MasterKeySet::generate().unwrap()).unwrap();
        let meta = Meta::new(db.clone());
        meta.check_schema().await.unwrap();
        let spec = BuildSpec {
            build: "0.1.0".into(),
            spec: String::new(),
        };
        knoggin_server::rollout::at_start(&meta, &spec, false)
            .await
            .unwrap();
        let fields = Arc::new(meta.field_keys(&test_provider()).await.unwrap());
        let user = UserId::from_uuid(uuid::Uuid::now_v7());
        Users::new(db.clone(), fields.clone())
            .create(
                NewUser {
                    id: user,
                    issuer: "https://issuer.test".into(),
                    subject: Sensitive::new("subject".into()),
                    email: Some(Sensitive::new("marker@example.com".into())),
                    email_verified: true,
                    name: None,
                },
                NewStore {
                    id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                    name: Sensitive::new("Personal".into()),
                },
                clock.now(),
            )
            .await
            .unwrap();
        let app = Stores::new(db.clone(), fields.clone())
            .create_app(
                user,
                NewStore {
                    id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                    name: Sensitive::new("Notes".into()),
                },
                clock.now(),
            )
            .await
            .unwrap()
            .value
            .id;
        let (_, key_hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
        ApiKeys::new(db.clone(), fields.clone())
            .create(
                user,
                user,
                app,
                NewApiKey {
                    id: uuid::Uuid::now_v7(),
                    hash: key_hash,
                    prefix,
                    key_expires_ms: clock.now() + 86_400_000,
                },
                Sensitive::new("laptop".into()),
                vec![Permission::Read],
                clock.now(),
            )
            .await
            .unwrap();
        let session = [3; 32];
        Sessions::new(db.clone(), fields.clone())
            .create(&session, user, clock.now(), 86_400_000, None, None)
            .await
            .unwrap();
        let before = records(&db, fields, user, &key_hash).await;
        Self {
            clock,
            db,
            master,
            state,
            user,
            app,
            key_hash,
            session,
            before,
        }
    }

    fn item_key(&self) -> FileItemKey {
        FileItemKey::new(self.db.clone(), self.state.clone())
    }

    async fn rotate(&self, key: &dyn ItemKey, prepared: bool) -> Result<Rotated, AdminError> {
        rotate_master_key(
            key,
            MasterKey::File(&self.master),
            prepared,
            self.clock.clock(),
            7,
        )
        .await
    }

    fn master_set(&self) -> MasterKeySet {
        read_key_file(&self.master, FileRule::NotWritableByOthers).unwrap()
    }

    /// Everything reads with the field key the current master key set opens, as it read
    /// before: the person by their sign-in and by their email (both indexes named under the
    /// new field key), their stores, the API key. The session is gone.
    async fn reads_everything(&self) {
        let provider = LocalKeyProvider::new(self.master_set());
        let fields = Arc::new(
            Meta::new(self.db.clone())
                .field_keys(&provider)
                .await
                .unwrap(),
        );
        let found = Users::new(self.db.clone(), fields.clone())
            .find("https://issuer.test", "subject")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.value.id, self.user);
        let email = found.value.email.as_ref().unwrap().expose().clone();
        let by_email = Users::new(self.db.clone(), fields.clone())
            .find_by_email(&email)
            .await
            .unwrap();
        assert_eq!(by_email.len(), 1);
        assert_eq!(by_email[0].value.id, self.user);
        let (mut user, stores, key) =
            records(&self.db, fields.clone(), self.user, &self.key_hash).await;
        let (user_before, stores_before, key_before) = &self.before;
        assert_ne!(user.sub_hash, user_before.sub_hash);
        user.sub_hash.clone_from(&user_before.sub_hash);
        assert!(user_before.email_hash.is_some());
        assert_ne!(user.email_hash, user_before.email_hash);
        user.email_hash.clone_from(&user_before.email_hash);
        assert_eq!(&user, user_before);
        assert_eq!(&stores, stores_before);
        assert_eq!(stores.len(), 2);
        assert_eq!(&key, key_before);
        assert!(
            Sessions::new(self.db.clone(), fields)
                .get(&self.session)
                .await
                .unwrap()
                .is_none()
        );
    }
}

/// The person `user`, their stores in key order and the API key, as `fields` reads them.
async fn records(
    db: &Arc<dyn StateDb>,
    fields: Arc<FieldKeys>,
    user: UserId,
    key_hash: &[u8; 32],
) -> (User, Vec<StoreRecord>, ApiKey) {
    let person = Users::new(db.clone(), fields.clone())
        .get(user)
        .await
        .unwrap()
        .unwrap()
        .value;
    let mut stores: Vec<StoreRecord> = Stores::new(db.clone(), fields.clone())
        .list(user)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.value)
        .collect();
    stores.sort_by_key(|s| s.id);
    let key = ApiKeys::new(db.clone(), fields)
        .get(key_hash)
        .await
        .unwrap()
        .unwrap()
        .value;
    (person, stores, key)
}

/// Rotation replaces the master key, the state key and the field key, seals every record
/// again and ends every session. Old master keys stay, so a snapshot header written before
/// still opens; the state key set keeps only its new key.
#[tokio::test]
async fn a_rotation_replaces_every_key_and_signs_everyone_out() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    let old_kek = d.master_set().current_kek_id();
    let old_state = current_id(&d.state);
    let field_before = d.db.get("meta", "field-key").await.unwrap().unwrap().doc;
    let scope = knoggin_crypto::KeyScope {
        store: d.app,
        generation: 7,
    };
    let (old_snapshot_key, wrapped) = test_provider().generate(scope).await.unwrap();
    let key = d.item_key();

    let r = d.rotate(&key, false).await.unwrap();
    let set = d.master_set();
    assert_eq!(r.kek_id, set.current_kek_id());
    assert_ne!(r.kek_id, old_kek);
    assert_eq!(set.len(), 2);
    assert_eq!(
        std::fs::metadata(&d.master).unwrap().permissions().mode() & 0o777,
        0o444
    );
    let same = LocalKeyProvider::new(set)
        .unwrap(scope, &wrapped)
        .await
        .unwrap();
    assert_eq!(same.expose(), old_snapshot_key.expose());
    // The state key set holds one key, a new one.
    let state = read_key_file(&d.state, FileRule::NotWritableByOthers).unwrap();
    assert_eq!(state.len(), 1);
    assert_ne!(state.current_kek_id(), old_state);
    assert!(r.removable_state_keys.is_empty());
    // A new field key, wrapped under the new master key, and nothing left of the old one.
    let field = d.db.get("meta", "field-key").await.unwrap().unwrap().doc;
    assert_eq!(field["kek_id"], r.kek_id.as_str());
    assert_ne!(field["wrapped_key"], field_before["wrapped_key"]);
    assert_eq!(field["previous"], serde_json::Value::Null);
    assert_eq!(r.walk.sessions_ended, 1);
    assert!(r.walk.items_resealed > 0);
    assert!(!r.finished_earlier);
    assert_eq!(
        r.older_snapshots_readable_until.millis(),
        d.clock.now() + 7 * 86_400_000
    );
    d.reads_everything().await;
    assert!(key.a_router_starts().await);
}

#[tokio::test]
async fn one_host_rotation_retires_every_container() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    d.clock.advance(5_000);
    d.rotate(&d.item_key(), false).await.unwrap();
    let rollout = Meta::new(d.db.clone()).rollout().await.unwrap().unwrap();
    assert_eq!(rollout.value.retire_before_ms, Some(d.clock.now()));
}

#[tokio::test]
async fn rotation_refuses_while_containers_run() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    let mut lease = knoggin_state::record::Lease::default();
    lease.set_state(LeaseState::Warm, d.clock.now());
    knoggin_state::Leases::new(d.db.clone())
        .put(
            knoggin_state::record::Slot::User(d.user),
            &lease,
            knoggin_state::Cond::Any,
        )
        .await
        .unwrap();
    let master = std::fs::read(&d.master).unwrap();
    let field = d.db.get("meta", "field-key").await.unwrap().unwrap();
    match d.rotate(&d.item_key(), false).await {
        Err(AdminError::Refused(m)) => assert_eq!(m, CONTAINERS_RUN),
        other => panic!("{other:?}"),
    }
    assert_eq!(std::fs::read(&d.master).unwrap(), master);
    let after = d.db.get("meta", "field-key").await.unwrap().unwrap();
    assert_eq!(after.version, field.version);
}

/// A rotation that stops after any number of writes keeps the routers out, and running it
/// again finishes it. Each round is a new rotation over the last one's keys. A clean
/// rotation's last write retires the containers: only a rotation that stopped right before
/// that write lets a router start, and only one that stopped after the new field key was
/// written and before the old one was dropped is finished by the next run with the keys it
/// made.
#[tokio::test]
async fn an_interrupted_rotation_keeps_the_routers_out_until_it_is_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    let mut started = Vec::new();
    let mut finished_earlier = Vec::new();
    let mut writes = 0;
    loop {
        assert!(writes < 100, "the rotation never finished");
        d.clock.advance(1);
        let stopping = FileItemKey::new(StopsAfter::new(d.db.clone(), writes), d.state.clone());
        if d.rotate(&stopping, false).await.is_ok() {
            break;
        }
        let key = d.item_key();
        // The database was sealed under the state key before this rotation started.
        *key.sealed_with.lock().unwrap() = stopping.sealed_with.lock().unwrap().clone();
        if key.a_router_starts().await {
            started.push(writes);
        }
        let again = d.rotate(&key, false).await.unwrap();
        if again.finished_earlier {
            finished_earlier.push(writes);
        }
        assert!(key.a_router_starts().await, "after {writes} writes");
        d.reads_everything().await;
        writes += 1;
    }
    // A clean rotation took `writes` writes: the rotation marker, the new field key, the
    // walk, the schema record, the end of the field key rotation, the retirement. A run that
    // stopped at the marker made no field key, so the next run is a rotation of its own.
    assert!(writes > 6, "{writes}");
    assert_eq!(started, [writes - 1]);
    assert_eq!(finished_earlier, (2..writes - 1).collect::<Vec<_>>());
}

/// A database that holds records but no schema record does not say which state key it is
/// under: a rotation, plain or `--prepared`, refuses before it changes any key file or
/// record, and runs once the record is put back.
#[tokio::test]
async fn a_rotation_refuses_while_the_schema_record_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    let key = d.item_key();
    let schema = d.db.get("meta", "schema").await.unwrap().unwrap();
    d.db.write(vec![knoggin_state::Write::delete(
        "meta",
        "schema",
        knoggin_state::Cond::Any,
    )])
    .await
    .unwrap();
    let files = || {
        (
            std::fs::read(&d.master).unwrap(),
            std::fs::read(&d.state).unwrap(),
        )
    };
    let items = || async {
        d.db.scan(None, 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|i| (i.pk, i.sk, i.version))
            .collect::<Vec<_>>()
    };
    let refused = |r: Result<Rotated, AdminError>| match r {
        Err(e @ AdminError::State(StateError::SchemaMissing)) => assert_eq!(
            e.to_string(),
            "the state database: the schema record is missing: restore it from a backup \
             before rotating"
        ),
        other => panic!("{other:?}"),
    };
    let (before, records) = (files(), items().await);
    refused(d.rotate(&key, false).await);
    assert_eq!(files(), before);
    prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    let prepared = files();
    refused(d.rotate(&key, true).await);
    assert_eq!(files(), prepared);
    assert_eq!(items().await, records);

    d.db.write(vec![knoggin_state::Write::put(
        Item::new("meta", "schema", schema.doc),
        knoggin_state::Cond::Absent,
    )])
    .await
    .unwrap();
    let r = d.rotate(&key, true).await.unwrap();
    assert!(!r.finished_earlier);
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
}

/// Where the key files are a read-only mount: the rotation refuses and names both flags,
/// `--prepare` (where the files can be written) adds the keys, and `--prepared` rotates with
/// the files as they are. The state key set keeps its old keys; the next round adds one
/// more and rotates from the key the database is under.
#[tokio::test]
async fn read_only_key_files_rotate_in_two_steps() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let d = Deployment::new(&keys).await;
    let key = d.item_key();
    let read_only = |yes: bool| {
        let mode = if yes { 0o500 } else { 0o700 };
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let field = d.db.get("meta", "field-key").await.unwrap().unwrap();
    read_only(true);
    match d.rotate(&key, false).await {
        Err(AdminError::Refused(m)) => {
            assert!(
                m.contains("--prepare\"") && m.contains("--prepared\""),
                "{m}"
            );
        }
        other => panic!("{other:?}"),
    }
    match d.rotate(&key, true).await {
        Err(AdminError::Refused(m)) => assert_eq!(m, NOT_PREPARED),
        other => panic!("{other:?}"),
    }
    let after = d.db.get("meta", "field-key").await.unwrap().unwrap();
    assert_eq!(after.version, field.version);
    assert_eq!(d.master_set().len(), 1);

    read_only(false);
    let old_state = current_id(&d.state);
    let prepared = prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    read_only(true);
    assert_eq!(
        prepared.master_kek_id,
        Some(d.master_set().current_kek_id())
    );
    assert_eq!(prepared.state_key_id, Some(current_id(&d.state)));
    assert!(!key.a_router_starts().await);

    let r = d.rotate(&key, true).await.unwrap();
    assert_eq!(Some(r.kek_id.clone()), prepared.master_kek_id);
    assert_eq!(r.removable_state_keys, std::slice::from_ref(&old_state));
    assert_eq!(d.master_set().len(), 2);
    let state = read_key_file(&d.state, FileRule::NotWritableByOthers).unwrap();
    assert_eq!(
        state.len(),
        2,
        "the old state key stays until the next prepare"
    );
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
    // With nothing new in the files, `--prepared` refuses.
    match d.rotate(&key, true).await {
        Err(AdminError::Refused(m)) => assert_eq!(m, NOT_PREPARED),
        other => panic!("{other:?}"),
    }

    // The next prepare keeps every state key and adds a new one.
    read_only(false);
    let next = prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    let state_ids = [&old_state, prepared.state_key_id.as_ref().unwrap()];
    assert!(state_ids.iter().all(|id| holds(&d.state, id)));
    assert_eq!(next.state_key_id, Some(current_id(&d.state)));
    assert!(!state_ids.contains(&next.state_key_id.as_ref().unwrap()));
    assert_eq!(
        read_key_file(&d.state, FileRule::NotWritableByOthers)
            .unwrap()
            .len(),
        3
    );
    read_only(true);
    let r = d.rotate(&key, true).await.unwrap();
    read_only(false);
    assert_eq!(Some(r.kek_id), next.master_kek_id);
    assert!(!r.finished_earlier);
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
    // Every key of the file but the new one is listed, and removed by hand nothing is
    // lost.
    let mut listed = r.removable_state_keys;
    listed.sort();
    let mut replaced = state_ids.map(String::clone).to_vec();
    replaced.sort();
    assert_eq!(listed, replaced);
    let mut set = read_key_file(&d.state, FileRule::NotWritableByOthers).unwrap();
    set.keep_only_current();
    replace_key_set(&d.state, &set).unwrap();
    assert_eq!(Some(current_id(&d.state)), next.state_key_id);
    assert!(listed.iter().all(|id| !holds(&d.state, id)));
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
}

/// Running `--prepare` twice before `--prepared` only adds keys: the state key the database
/// is still under stays in the file, and `--prepared` rotates from it.
#[tokio::test]
async fn preparing_twice_before_prepared_still_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let d = Deployment::new(&keys).await;
    let key = d.item_key();
    let old_state = current_id(&d.state);
    let first = prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    let prepared = prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    assert!(holds(&d.state, &old_state));
    assert_eq!(d.master_set().len(), 3);
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = d.rotate(&key, true).await;
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700)).unwrap();
    let r = r.unwrap();
    assert_eq!(Some(r.kek_id), prepared.master_kek_id);
    assert!(!r.finished_earlier);
    let mut replaced = vec![old_state, first.state_key_id.unwrap()];
    replaced.sort();
    assert_eq!(r.removable_state_keys, replaced);
    assert_eq!(Some(current_id(&d.state)), prepared.state_key_id);
    assert_eq!(
        read_key_file(&d.state, FileRule::NotWritableByOthers)
            .unwrap()
            .len(),
        3
    );
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
}

/// `--prepared` takes the key files as they are, so it refuses unless each holds its new
/// key: a master key file put back from before `--prepare` (its current key still wraps the
/// field key), or a state key file put back (its current key still opens the database),
/// stops it before it writes anything.
#[tokio::test]
async fn prepared_refuses_unless_every_key_file_holds_its_new_key() {
    let dir = tempfile::tempdir().unwrap();
    let d = Deployment::new(dir.path()).await;
    let key = d.item_key();
    let read = |path: &Path| std::fs::read(path).unwrap();
    let put = |path: &Path, bytes: &[u8]| {
        std::fs::remove_file(path).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let (master_before, state_before) = (read(&d.master), read(&d.state));
    prepare_rotation(Some(&d.master), Some(&d.state))
        .await
        .unwrap();
    let (master_new, state_new) = (read(&d.master), read(&d.state));
    let field = d.db.get("meta", "field-key").await.unwrap().unwrap();
    for (master, state) in [(&master_before, &state_new), (&master_new, &state_before)] {
        put(&d.master, master);
        put(&d.state, state);
        match d.rotate(&key, true).await {
            Err(AdminError::Refused(m)) => assert_eq!(m, NOT_PREPARED),
            other => panic!("{other:?}"),
        }
    }
    let after = d.db.get("meta", "field-key").await.unwrap().unwrap();
    assert_eq!(after.version, field.version);
    put(&d.master, &master_new);
    put(&d.state, &state_new);
    let r = d.rotate(&key, true).await.unwrap();
    assert_eq!(r.kek_id, d.master_set().current_kek_id());
    assert!(r.removable_state_keys.is_empty());
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
}

/// A state key kept in the database (AWS) with a master key file on a read-only mount:
/// `--prepare` adds only the master key, and `--prepared` replaces the database's state key
/// itself.
#[tokio::test]
async fn prepared_replaces_a_state_key_kept_in_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let d = Deployment::new(&keys).await;
    let key = TableItemKey::new(d.db.clone());
    let read_only = |yes: bool| {
        let mode = if yes { 0o500 } else { 0o700 };
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    read_only(true);
    match d.rotate(&key, false).await {
        Err(AdminError::Refused(m)) => {
            assert!(
                m.contains("--prepare\"") && m.contains("--prepared\""),
                "{m}"
            );
        }
        other => panic!("{other:?}"),
    }
    match d.rotate(&key, true).await {
        Err(AdminError::Refused(m)) => assert_eq!(m, NOT_PREPARED),
        other => panic!("{other:?}"),
    }
    assert_eq!(*key.current.lock().unwrap(), 1);
    read_only(false);
    let prepared = prepare_rotation(Some(&d.master), None).await.unwrap();
    assert_eq!(prepared.state_key_id, None);
    read_only(true);
    assert!(key.a_router_starts().await);
    let r = d.rotate(&key, true).await.unwrap();
    read_only(false);
    assert_eq!(Some(r.kek_id.clone()), prepared.master_kek_id);
    assert!(!r.finished_earlier);
    assert_eq!(*key.current.lock().unwrap(), 2);
    assert_eq!(*key.sealed_with.lock().unwrap(), 2);
    assert!(key.a_router_starts().await);
    d.reads_everything().await;
}

/// Restore end to end: the admin command writes the request, the old container's final
/// snapshot does not cancel it, the next container opens the chosen snapshot, saves it
/// at once (with no change), refuses writes until that commit has gone through, and the
/// commit clears the restore. Nothing is deleted.
#[tokio::test]
async fn a_restore_opens_the_chosen_snapshot_and_saves_it_before_any_write() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;

    // c1 saves "first" and parks: the snapshot to restore.
    let mut c1 = rig.container(quick()).await;
    let g1 = rig.generation();
    rig.lease(a.slot(), &c1, g1).await;
    assert_eq!(
        c1.claim(a.slot(), g1, settings(600, GIB)).await,
        StatusCode::OK
    );
    assert_eq!(c1.save(a, "first").await, StatusCode::CREATED);
    assert_eq!(c1.park(ParkReason::Drain).await, StatusCode::ACCEPTED);
    c1.end(SECONDS).await;
    let chosen = SnapshotName::new(g1, 1).unwrap();

    // c2 saves "second" and is still running when the admin asks.
    rig.clock.advance(5_000);
    let mut c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    assert_eq!(
        c2.claim(a.slot(), g2, settings(600, GIB)).await,
        StatusCode::OK
    );
    assert_eq!(c2.save(a, "second").await, StatusCode::CREATED);

    // The admin accepts an unpadded name; a missing snapshot is refused.
    let missing = knoggin_server::admin::parse_snapshot(&format!("{g1}-9")).unwrap();
    assert!(
        admin
            .restore(a.store, missing, NO_FLAGS, Duration::from_millis(10))
            .await
            .is_err()
    );
    let parsed = knoggin_server::admin::parse_snapshot(&format!("{g1}-1")).unwrap();
    assert_eq!(parsed, chosen);
    let outcome = admin
        .restore(a.store, parsed, NO_FLAGS, Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(outcome, RestoreOutcome::Waiting);
    let lease = rig.lease_of(a.slot()).await;
    assert_eq!(lease.park_requested(), Some(ParkReason::Restore));
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(target_of(&record.value), Some(chosen));

    // The reconcile loop would send `park`: c2's final snapshot does not cancel it.
    assert_eq!(c2.park(ParkReason::Restore).await, StatusCode::ACCEPTED);
    c2.end(SECONDS).await;
    assert_eq!(rig.lease_of(a.slot()).await.state, LeaseState::Parked);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(target_of(&record.value), Some(chosen));
    assert_eq!(
        record.value.newest.map(|n| (n.generation, n.sequence)),
        Some((g2, 1))
    );
    // A second restore while one waits is refused.
    let refused = admin
        .restore(a.store, chosen, NO_FLAGS, SECONDS)
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        knoggin_server::admin::RESTORE_WAITING,
        "{refused}"
    );
    // Cancelled and asked again, with the lease parked the command returns at once.
    admin.cancel_restore(a.store).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let last = record.value.last_restore.unwrap();
    assert_eq!(
        (record.value.restore, last.by, last.state),
        (None, Actor::Operator, RestoreState::Cancelled)
    );
    assert_eq!(
        admin
            .restore(a.store, chosen, NO_FLAGS, SECONDS)
            .await
            .unwrap(),
        RestoreOutcome::Parked
    );

    // c3: its first commits fail, so the restored store stays closed to writes a while.
    rig.fail_commits.store(2, Ordering::SeqCst);
    rig.clock.advance(5_000);
    let mut c3 = rig.container(quick()).await;
    let g3 = rig.generation();
    rig.lease(a.slot(), &c3, g3).await;
    assert_eq!(
        c3.claim(a.slot(), g3, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, body) = c3
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(summaries(&body), ["first"], "the chosen snapshot's content");
    let (status, headers, _) = c3
        .forward(
            a.user,
            a.store,
            Method::POST,
            "/v1/memories",
            r#"{"summary":"too early"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(headers.contains_key("retry-after"));

    // Saved at once under c3's generation, though nothing changed; the commit that goes
    // through records the restore.
    let restored = || async {
        rig.stores
            .get_of(a.user, a.store)
            .await
            .unwrap()
            .unwrap()
            .value
            .restore
            .is_none()
    };
    assert!(eventually(Duration::from_secs(15), restored).await);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(
        record.value.newest.map(|n| n.generation),
        Some(g3),
        "the restored snapshot was saved under the new generation"
    );
    assert_eq!(rig.fail_commits.load(Ordering::SeqCst), 0);
    // The broker clears the restore before the container has its answer (and after a
    // retried commit the container saves once more under the next sequence), so the
    // container's own block lifts a little later: until then a write is still refused.
    let accepted = || async {
        let status = c3.save(a, "after").await;
        assert!(
            status == StatusCode::CREATED || status == StatusCode::SERVICE_UNAVAILABLE,
            "{status}"
        );
        status == StatusCode::CREATED
    };
    assert!(eventually(Duration::from_secs(15), accepted).await);
    let (_, _, body) = c3
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    let mut got = summaries(&body);
    got.sort();
    assert_eq!(got, ["after", "first"]);
    c3.stop();
    c3.end(SECONDS).await;

    // Every object is kept: the restore deletes nothing.
    let keys = support::snapshots(&rig, a.store);
    for name in [chosen, SnapshotName::new(g2, 1).unwrap()] {
        assert!(keys.contains(&names::snapshot_key(a.store, name)), "{name}");
    }

    // A cancel clears a request.
    admin
        .restore(a.store, chosen, NO_FLAGS, SECONDS)
        .await
        .unwrap();
    admin.cancel_restore(a.store).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None);
    // An unknown store is refused.
    assert!(
        admin
            .cancel_restore(StoreId::from_uuid(uuid::Uuid::now_v7()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_admin_snapshot_list_labels_every_object() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let now = rig.clock.now();
    for seq in 1..=2 {
        rig.storage.insert(
            &names::snapshot_key(a.store, SnapshotName::new(7, seq).unwrap()),
            vec![0u8; 9],
            Timestamp::from_millis(now - 1_000),
        );
    }
    let list = admin.snapshots(a.store, 7).await.unwrap();
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["sequence"], 2, "newest first");
    assert_eq!(items[0]["retainedBecause"], "newest");
    assert_eq!(items[0]["sizeBytes"], 9);
    assert_eq!(items[1]["retainedBecause"], serde_json::Value::Null);
    for (item, seq) in items.iter().zip([2, 1]) {
        assert_eq!(item["removeAt"], serde_json::Value::Null);
        assert_eq!(item["removeBecause"], serde_json::Value::Null);
        assert_eq!(item["holdsForgotten"], false);
        // Where it is: the object's path, a full copy built on nothing.
        assert_eq!(
            item["path"],
            names::snapshot_key(a.store, SnapshotName::new(7, seq).unwrap())
        );
        assert_eq!(item["storage"], "full");
        assert_eq!(item["prev"], serde_json::Value::Null);
    }
}

/// A warm lease of `slot` naming a container that is not there, as a claim would leave it.
async fn warm(rig: &Rig, slot: knoggin_state::record::Slot) {
    let mut lease = knoggin_state::record::Lease::default();
    lease.generation = rig.generation();
    lease.container_id = Some(uuid::Uuid::now_v7());
    lease.set_state(LeaseState::Warm, rig.clock.now());
    rig.leases
        .put(slot, &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_restore_parks_only_that_slot() {
    use knoggin_state::record::Slot;
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let x = rig.app(a.user, "isolated").await;
    rig.set_slot_flags(x, true, false).await;
    let g = rig.generation();
    for store in [a.store, x] {
        rig.storage.insert(
            &names::snapshot_key(store, SnapshotName::new(g, 1).unwrap()),
            bytes::Bytes::from_static(b"s"),
            Timestamp::from_millis(rig.clock.now()),
        );
    }
    warm(&rig, a.slot()).await;
    warm(&rig, Slot::Store(x)).await;
    let name = SnapshotName::new(g, 1).unwrap();
    // The isolated app's container parks; the user's own keeps serving.
    let outcome = admin
        .restore(x, name, NO_FLAGS, Duration::from_millis(10))
        .await
        .unwrap();
    assert_eq!(outcome, RestoreOutcome::Waiting);
    assert_eq!(
        rig.lease_of(Slot::Store(x)).await.park_requested(),
        Some(ParkReason::Restore)
    );
    assert_eq!(rig.lease_of(a.slot()).await.park_requested(), None);
    // And the other way round.
    admin.cancel_restore(x).await.unwrap();
    let mut other = rig.lease_of(Slot::Store(x)).await;
    other.set_state(LeaseState::Parked, rig.clock.now());
    rig.leases
        .put(Slot::Store(x), &other, knoggin_state::Cond::Any)
        .await
        .unwrap();
    warm(&rig, Slot::Store(x)).await;
    admin
        .restore(a.store, name, NO_FLAGS, Duration::from_millis(10))
        .await
        .unwrap();
    assert_eq!(
        rig.lease_of(a.slot()).await.park_requested(),
        Some(ParkReason::Restore)
    );
    assert_eq!(rig.lease_of(Slot::Store(x)).await.park_requested(), None);
}

/// An operator's restore and its cancel in a shared app are in the app's changes, as a
/// server admin's with no person and no key, in the same write as the restore.
#[tokio::test]
async fn an_operators_restore_and_cancel_are_in_a_shared_apps_changes() {
    use knoggin_state::record::AppAction;
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let app = rig.app(a.user, "team").await;
    rig.stores
        .update(a.user, app, |r| {
            r.shared = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let name = SnapshotName::new(rig.generation(), 1).unwrap();
    rig.storage.insert(
        &names::snapshot_key(app, name),
        bytes::Bytes::from_static(b"s"),
        Timestamp::from_millis(rig.clock.now()),
    );
    admin
        .restore(app, name, NO_FLAGS, Duration::from_millis(10))
        .await
        .unwrap();
    let restore = rig
        .stores
        .get_of(a.user, app)
        .await
        .unwrap()
        .unwrap()
        .value
        .last_restore
        .unwrap()
        .id;
    admin.cancel_restore(app).await.unwrap();
    let events = admin.members.events(app, 10, None).await.unwrap();
    let actions: Vec<AppAction> = events.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        [AppAction::RestoreStarted, AppAction::RestoreCancelled]
    );
    for e in &events {
        assert_eq!(
            (e.actor, e.actor_key, e.as_server_admin),
            (None, None, true)
        );
    }
    let detail: serde_json::Value =
        serde_json::from_str(events[0].detail.as_ref().unwrap().expose()).unwrap();
    assert_eq!(detail["snapshot"], name.to_string());
    assert_eq!(detail["restore"], restore.to_string());
}

/// A store in the middle of a slot change: the restore parks the container that serves it
/// and the one that still holds it, and is done only once both are.
#[tokio::test]
async fn a_restore_in_the_middle_of_a_move_parks_the_holder_too() {
    use knoggin_state::record::{Holder, Slot};
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let x = rig.app(a.user, "moving").await;
    let g = rig.generation();
    rig.storage.insert(
        &names::snapshot_key(x, SnapshotName::new(g, 1).unwrap()),
        bytes::Bytes::from_static(b"s"),
        Timestamp::from_millis(rig.clock.now()),
    );
    warm(&rig, a.slot()).await;
    warm(&rig, Slot::Store(x)).await;
    // Opened by the user's container, then made isolated.
    let generation = rig.lease_of(a.slot()).await.generation;
    rig.stores
        .update(a.user, x, |r| {
            r.holder = Some(Holder {
                slot: Slot::User(a.user),
                generation,
            });
            r.isolated = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let name = SnapshotName::new(g, 1).unwrap();
    let short = Duration::from_millis(10);
    assert_eq!(
        admin.restore(x, name, NO_FLAGS, short).await.unwrap(),
        RestoreOutcome::Waiting
    );
    // Asked again (a second restore while one waits is refused, so cancel it first).
    let again = || {
        let admin = &admin;
        async move {
            admin.cancel_restore(x).await.unwrap();
            admin.restore(x, name, NO_FLAGS, short).await.unwrap()
        }
    };
    for slot in [Slot::Store(x), a.slot()] {
        assert_eq!(
            rig.lease_of(slot).await.park_requested(),
            Some(ParkReason::Restore),
            "{slot}"
        );
    }
    let park = |slot| {
        let rig = &rig;
        async move {
            let mut l = rig.lease_of(slot).await;
            l.set_state(LeaseState::Parked, rig.clock.now());
            rig.leases
                .put(slot, &l, knoggin_state::Cond::Any)
                .await
                .unwrap();
        }
    };
    // The app's own container parked; the holder has not: not done yet.
    park(Slot::Store(x)).await;
    assert_eq!(again().await, RestoreOutcome::Waiting);
    park(a.slot()).await;
    assert_eq!(again().await, RestoreOutcome::Parked);
}

const HOUR_MS: i64 = 3_600_000;

fn newest(g: u64, s: u64) -> knoggin_state::record::Newest {
    knoggin_state::record::Newest {
        generation: g,
        sequence: s,
    }
}

fn refusal(e: knoggin_server::admin::AdminError) -> String {
    e.to_string()
}

const UNDO: RestoreFlags = RestoreFlags {
    undo_forgets: true,
    below_floor: false,
};

/// The lifecycle task over the rig's bucket and records.
fn lifecycle_of(rig: &Rig) -> knoggin_server::lifecycle::Lifecycle {
    knoggin_server::lifecycle::Lifecycle {
        db: rig.db.clone(),
        postgres: None,
        storage: rig.storage.clone(),
        retention: knoggin_server::settings::RetentionSettings {
            days: 7,
            soft_delete_days: 7,
        },
    }
}

#[tokio::test]
async fn a_restore_from_before_a_forget_needs_the_flag_and_none_after_the_window() {
    use knoggin_server::admin::{RESTORE_BELOW_FLOOR, RESTORE_UNDOES_FORGETS};
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let now = rig.clock.now();
    for s in 1..=2 {
        rig.storage.insert(
            &names::snapshot_key(a.store, SnapshotName::new(7, s).unwrap()),
            vec![0u8; 9],
            Timestamp::from_millis(now),
        );
    }
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(newest(7, 2));
            r.note_forget(newest(7, 2), 1, now, true);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let before = SnapshotName::new(7, 1).unwrap();
    let short = Duration::from_millis(10);
    // The list says what goes when, and which snapshot holds forgotten memories.
    let list = admin.snapshots(a.store, 7).await.unwrap();
    let items = list["items"].as_array().unwrap();
    let due = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .pending_purges[0]
        .due_ms
        .unwrap();
    assert_eq!(items[1]["name"], before.to_string());
    assert_eq!(items[1]["retainedBecause"], "undo");
    assert_eq!(
        items[1]["removeAt"],
        Timestamp::from_millis(due).to_rfc3339().unwrap()
    );
    assert_eq!(items[1]["removeBecause"], "forget");
    assert_eq!(items[1]["holdsForgotten"], true);
    assert_eq!(items[0]["retainedBecause"], "newest");
    assert_eq!(items[0]["removeAt"], serde_json::Value::Null);
    assert_eq!(items[0]["holdsForgotten"], false);

    // Within the day: refused without the flag, accepted with it.
    let e = admin
        .restore(a.store, before, NO_FLAGS, short)
        .await
        .unwrap_err();
    assert_eq!(refusal(e), RESTORE_UNDOES_FORGETS);
    admin.restore(a.store, before, UNDO, short).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let restore = record.value.restore.unwrap();
    assert_eq!(
        (restore.target, restore.forget_epoch, restore.undo_forgets),
        (newest(7, 1), 1, true)
    );
    assert_eq!(restore.requested_ms, rig.clock.now());
    // A cancel leaves the scheduled purge.
    admin.cancel_restore(a.store).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None);
    assert_eq!(record.value.pending_purges.len(), 1);

    // After the window: refused either way...
    rig.clock.advance(25 * HOUR_MS);
    for flags in [NO_FLAGS, UNDO] {
        let e = admin
            .restore(a.store, before, flags, short)
            .await
            .unwrap_err();
        assert_eq!(refusal(e), RESTORE_BELOW_FLOOR);
    }
    // ...except for a snapshot brought back from bucket versions, which lowers the floor;
    // the next lifecycle pass keeps it as the restore target.
    let back = RestoreFlags {
        undo_forgets: true,
        below_floor: true,
    };
    admin.restore(a.store, before, back, short).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.floor_at(rig.clock.now()), Some(newest(7, 1)));
    // Nothing is folded by the operator's clock: the due purge drops to the target at its
    // own time, and the old floor comes back a day later.
    assert_eq!(record.value.purge_below, None);
    let purges = &record.value.pending_purges;
    assert_eq!(purges.len(), 1);
    assert_eq!(
        (purges[0].first, purges[0].below, purges[0].due_ms.unwrap()),
        (newest(7, 1), newest(7, 1), due)
    );
    let floor_again = record.value.floor_again.unwrap();
    assert_eq!(
        (floor_again.first, floor_again.below),
        (newest(7, 2), newest(7, 2))
    );
    let again = floor_again.due_ms.unwrap();
    assert!(again > rig.clock.now() + 24 * HOUR_MS && again <= rig.clock.now() + 25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    let list = admin.snapshots(a.store, 7).await.unwrap();
    assert_eq!(list["items"][1]["name"], before.to_string());
    assert_eq!(list["items"][1]["retainedBecause"], "restore");
    assert_eq!(list["items"][1]["holdsForgotten"], true);
}

/// A container for the account's slot under a fresh generation, claimed.
async fn claimed(rig: &Rig, a: support::Account) -> support::Container {
    rig.clock.advance(5_000);
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    c
}

/// Saves a memory through `c`; its ID.
async fn saved(c: &support::Container, a: support::Account, summary: &str) -> String {
    let body = serde_json::json!({ "summary": summary }).to_string();
    let (status, _, bytes) = c
        .forward(a.user, a.store, Method::POST, "/v1/memories", body)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["id"].as_str().unwrap().to_owned()
}

/// Forgets a memory through `c`; the status.
async fn forgot(c: &support::Container, a: support::Account, id: &str) -> StatusCode {
    c.forward(
        a.user,
        a.store,
        Method::DELETE,
        &format!("/v1/memories/{id}"),
        Body::empty(),
    )
    .await
    .0
}

/// Parks `c` with a final save and waits for it to end.
async fn parked(c: &mut support::Container, reason: ParkReason) {
    assert_eq!(c.park(reason).await, StatusCode::ACCEPTED);
    c.end(SECONDS).await;
}

/// The operator's restore of `name`, carried out: the container serving the store parks,
/// the next one opens the snapshot, commits it, and takes writes again.
async fn restore_through(
    rig: &Rig,
    admin: &Admin,
    a: support::Account,
    serving: &mut support::Container,
    name: knoggin_state::record::Newest,
    flags: RestoreFlags,
) -> support::Container {
    let name = name.name().unwrap();
    admin
        .restore(a.store, name, flags, Duration::from_millis(10))
        .await
        .unwrap();
    parked(serving, ParkReason::Restore).await;
    let next = claimed(rig, a).await;
    let committed = || async {
        let (status, _, _) = next
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        assert_eq!(status, StatusCode::OK);
        rig.stores
            .get_of(a.user, a.store)
            .await
            .unwrap()
            .unwrap()
            .value
            .restore
            .is_none()
    };
    assert!(eventually(Duration::from_secs(15), committed).await);
    let writable = || async {
        let body = r#"{"summary":"written after a restore"}"#;
        let (status, _, _) = next
            .forward(a.user, a.store, Method::POST, "/v1/memories", body)
            .await;
        status == StatusCode::CREATED
    };
    assert!(eventually(Duration::from_secs(15), writable).await);
    next
}

/// The newest snapshot the record names.
async fn recorded(rig: &Rig, a: support::Account) -> knoggin_state::record::Newest {
    rig.stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .newest
        .unwrap()
}

/// Opens every snapshot object of the store with its own key: whether any holds one of
/// `markers`.
fn any_object_holds(rig: &Rig, a: support::Account, markers: &[&str]) -> Vec<String> {
    let mut holding = Vec::new();
    let keys = support::snapshots(rig, a.store);
    assert!(!keys.is_empty());
    for key in keys {
        let bytes = rig.storage.get(&key).unwrap();
        let (header, content) = knoggin_crypto::testing::open_snapshot(&bytes).unwrap();
        let store = knoggin_core::Store::decode(header.content_format, &content).unwrap();
        if store
            .memories()
            .any(|m| markers.contains(&m.summary.as_str()))
        {
            holding.push(key);
        }
    }
    holding
}

/// Forget a marked memory, restore to before the forget with the flag, write, restore back
/// to a snapshot from the time the forget held, and let the day pass: no object left in
/// the bucket holds the memory.
#[tokio::test]
async fn going_back_and_forth_cannot_keep_a_forgotten_memory() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(&rig, a).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    let forget = recorded(&rig, a).await;
    // Undo the forget, then write while the memory is back.
    let mut c3 = restore_through(&rig, &admin, a, &mut c2, before, UNDO).await;
    assert!(
        rig.stores
            .get_of(a.user, a.store)
            .await
            .unwrap()
            .unwrap()
            .value
            .pending_purges
            .is_empty(),
        "the undone forget has no purge"
    );
    saved(&c3, a, "while it was back").await;
    // A day on, so that a daily window would keep the copies made while it was back.
    rig.clock.advance(26 * HOUR_MS);
    // Back to where the memory is forgotten: no flag needed, and it counts as a forget.
    let mut c4 = restore_through(&rig, &admin, a, &mut c3, forget, NO_FLAGS).await;
    parked(&mut c4, ParkReason::Drain).await;
    assert!(!any_object_holds(&rig, a, &["the marker"]).is_empty());
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(
        any_object_holds(&rig, a, &["the marker"]),
        Vec::<String>::new()
    );
}

/// The same with two forgets in one hour, restoring to the snapshot between them.
#[tokio::test]
async fn going_back_and_forth_between_two_forgets_of_one_hour() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    let first = saved(&c1, a, "first marker").await;
    let second = saved(&c1, a, "second marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &first).await, StatusCode::OK);
    let between = recorded(&rig, a).await;
    assert_eq!(forgot(&c2, a, &second).await, StatusCode::OK);
    let both = recorded(&rig, a).await;
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.pending_purges.len(), 1, "one hour, one purge");
    // Between the two: the second forget is undone, the purge stays for the first.
    let mut c3 = restore_through(&rig, &admin, a, &mut c2, between, UNDO).await;
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.pending_purges.len(), 1);
    assert_eq!(record.value.left_behind.len(), 1);
    saved(&c3, a, "while it was back").await;
    rig.clock.advance(26 * HOUR_MS);
    let mut c4 = restore_through(&rig, &admin, a, &mut c3, both, NO_FLAGS).await;
    parked(&mut c4, ParkReason::Drain).await;
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(
        any_object_holds(&rig, a, &["first marker", "second marker"]),
        Vec::<String>::new()
    );
}

/// Forget, undo through the operator's restore, forget again: one purge, for the second
/// forget. This holds only because the counter is raised at every open.
#[tokio::test]
async fn a_forget_after_an_undo_schedules_its_own_purge() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    let marker = saved(&c1, a, "the marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(&rig, a).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    let mut c3 = restore_through(&rig, &admin, a, &mut c2, before, UNDO).await;
    assert_eq!(forgot(&c3, a, &marker).await, StatusCode::OK);
    let again = recorded(&rig, a).await;
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let purges = record.value.pending_purges;
    assert_eq!(purges.len(), 1, "{purges:?}");
    assert_eq!((purges[0].first, purges[0].below), (again, again));
    parked(&mut c3, ParkReason::Drain).await;
}

/// A container that dies between its upload and its commit: the next one loads the
/// uploaded snapshot, and its first commit schedules the purge.
#[tokio::test]
async fn the_commit_after_a_lost_one_schedules_the_purge() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c1 = claimed(&rig, a).await;
    let marker = saved(&c1, a, "the marker").await;
    let committed = || async {
        rig.stores
            .get_of(a.user, a.store)
            .await
            .unwrap()
            .unwrap()
            .value
            .newest
            .is_some()
    };
    assert!(eventually(Duration::from_secs(15), committed).await);
    // Every commit fails from here: the forget's snapshot is uploaded, never committed.
    rig.fail_commits.store(1_000, Ordering::SeqCst);
    assert_eq!(
        forgot(&c1, a, &marker).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert!(record.value.pending_purges.is_empty());
    // A successor takes the lease (the first container is cut off), and commits work again.
    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    rig.fail_commits.store(0, Ordering::SeqCst);
    assert_eq!(
        c2.claim(a.slot(), g2, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (_, _, body) = c2
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert!(
        summaries(&body).is_empty(),
        "the uploaded forget was loaded"
    );
    saved(&c2, a, "after").await;
    let scheduled = || async {
        let r = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
        r.value.pending_purges.len() == 1 && r.value.pending_purges[0].first.generation == g2
    };
    assert!(eventually(Duration::from_secs(15), scheduled).await);
}

/// A marked memory forgotten, then a restore to before the forget (with the flag) loaded
/// by a container whose commits all fail, so its restored copy is uploaded and never
/// committed. Returns that container, the forget snapshot and the container's generation.
async fn restore_uploaded_not_committed(
    rig: &Rig,
    admin: &Admin,
    a: support::Account,
) -> (support::Container, knoggin_state::record::Newest, u64) {
    let mut c1 = claimed(rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    embedded(&c1, a).await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(rig, a).await;
    let mut c2 = claimed(rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    let forget = recorded(rig, a).await;
    admin
        .restore(
            a.store,
            before.name().unwrap(),
            UNDO,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    parked(&mut c2, ParkReason::Restore).await;
    let objects = support::snapshots(rig, a.store).len();
    rig.fail_commits.store(1_000, Ordering::SeqCst);
    let c3 = claimed(rig, a).await;
    let (status, _, body) = c3
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut got = summaries(&body);
    got.sort();
    assert_eq!(got, ["kept", "the marker"], "the restore is loaded");
    let uploaded = || async { support::snapshots(rig, a.store).len() > objects };
    assert!(eventually(Duration::from_secs(15), uploaded).await);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let generation = record.value.holder.unwrap().generation;
    assert_eq!(
        record
            .value
            .restore
            .unwrap()
            .opened_after
            .map(|n| n.generation),
        Some(generation)
    );
    assert_eq!(record.value.newest, Some(forget), "nothing committed");
    (c3, forget, generation)
}

/// Waits until `c` has embedded every memory of the store. A container that parks before
/// then leaves the embeddings to the next one, which saves them on its own timer or park:
/// a commit the test did not make.
async fn embedded(c: &support::Container, a: support::Account) {
    let done = || async {
        let (status, _, body) = c
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        status == StatusCode::OK
            && v["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["embedding"] == "ready")
    };
    assert!(eventually(Duration::from_secs(15), done).await);
}

/// A container for the account's slot under a fresh generation that cuts off the one
/// before, claimed once commits work again.
async fn successor(rig: &Rig, a: support::Account) -> (support::Container, u64) {
    rig.clock.advance(5_000);
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    rig.fail_commits.store(0, Ordering::SeqCst);
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    (c, g)
}

/// The summaries the store answers through `c`.
async fn listed(c: &support::Container, a: support::Account) -> Vec<String> {
    let (status, _, body) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut got = summaries(&body);
    got.sort();
    got
}

/// A restore cancelled after its container uploaded the restored copy, and that container
/// gone before any commit: the next container opens the newest commit, so the forgotten
/// memory stays gone. What the cancelled restore's open could write is kept apart, from
/// that open's first name up to the next open's, past the next commit too.
#[tokio::test]
async fn a_restore_cancelled_after_its_upload_is_never_loaded() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (_cut_off, forget, g3) = restore_uploaded_not_committed(&rig, &admin, a).await;
    admin.cancel_restore(a.store).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None);
    let [range] = record.value.abandoned[..] else {
        panic!("{:?}", record.value.abandoned);
    };
    assert_eq!((range.from.generation, range.to), (g3, None));
    let (c4, g4) = successor(&rig, a).await;
    assert_eq!(
        listed(&c4, a).await,
        ["kept"],
        "the forgotten memory stays gone"
    );
    assert_eq!(recorded(&rig, a).await, forget);
    saved(&c4, a, "after").await;
    let committed = || async {
        let r = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
        r.value.newest.unwrap().generation == g4
    };
    assert!(eventually(Duration::from_secs(15), committed).await);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(
        record.value.abandoned,
        [AbandonedRange {
            to: Some(newest(g4, 1)),
            ..range
        }],
        "its copy still holds the forgotten memory"
    );
    assert_eq!(listed(&c4, a).await, ["after", "kept"]);
}

/// The upload of a cancelled undo restore, the successor parked before any write: listed
/// as holding the forgotten memory, restoring it needs `--undo-forgets` inside the day,
/// and the lifecycle pass after the day removes it though it is the highest name. Brought
/// back from bucket versions, it is refused either way.
#[tokio::test]
async fn a_cancelled_restores_upload_goes_with_its_target_and_is_never_restored_after_the_day() {
    use knoggin_server::admin::{RESTORE_BELOW_FLOOR, RESTORE_UNDOES_FORGETS};
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (_cut_off, _, g3) = restore_uploaded_not_committed(&rig, &admin, a).await;
    admin.cancel_restore(a.store).await.unwrap();
    let (mut c4, _) = successor(&rig, a).await;
    assert_eq!(listed(&c4, a).await, ["kept"]);
    parked(&mut c4, ParkReason::Drain).await;
    let list = admin.snapshots(a.store, 7).await.unwrap();
    let top = &list["items"][0];
    assert_eq!(top["generation"], g3, "the copy is the highest name");
    assert_eq!(top["holdsForgotten"], true);
    let copy: SnapshotName = top["name"].as_str().unwrap().parse().unwrap();
    let key = names::snapshot_key(a.store, copy);
    let bytes = rig.storage.get(&key).unwrap();
    let short = Duration::from_millis(10);
    let e = admin
        .restore(a.store, copy, NO_FLAGS, short)
        .await
        .unwrap_err();
    assert_eq!(refusal(e), RESTORE_UNDOES_FORGETS);
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(!support::snapshots(&rig, a.store).contains(&key), "removed");
    assert!(any_object_holds(&rig, a, &["the marker"]).is_empty());
    assert!(admin.restore(a.store, copy, UNDO, short).await.is_err());
    rig.storage
        .insert(&key, bytes, Timestamp::from_millis(rig.clock.now()));
    for flags in [NO_FLAGS, UNDO] {
        let e = admin
            .restore(a.store, copy, flags, short)
            .await
            .unwrap_err();
        assert_eq!(refusal(e), RESTORE_BELOW_FLOOR);
    }
}

/// The same container retries the commit of a cancelled restore: it is refused as
/// `restore_changed`, the container drops the store, and its next request opens the store
/// again under the same generation, from the newest commit, not from its own upload.
#[tokio::test]
async fn a_restore_whose_commit_is_refused_after_a_cancel_reopens_without_its_upload() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (c3, forget, g3) = restore_uploaded_not_committed(&rig, &admin, a).await;
    admin.cancel_restore(a.store).await.unwrap();
    rig.fail_commits.store(0, Ordering::SeqCst);
    let reopened = || async {
        let (status, _, body) = c3
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && summaries(&body) == ["kept"]
    };
    assert!(eventually(Duration::from_secs(30), reopened).await);
    let refused = rig
        .commits
        .lock()
        .unwrap()
        .iter()
        .any(|c| c["restored"].is_object());
    assert!(refused, "the restore's commit reached the broker");
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.newest, Some(forget));
    let [range] = record.value.abandoned[..] else {
        panic!("{:?}", record.value.abandoned);
    };
    assert_eq!(
        record.value.holder.unwrap().generation,
        g3,
        "the same container"
    );
    // The reopen closed the range at its own first name, above the upload.
    let reopened_at = range.to.unwrap();
    assert_eq!(reopened_at.generation, g3);
    assert!(range.from < reopened_at);
    // Its next save is named above the upload: the store's own.
    saved(&c3, a, "after").await;
    let saved_again = || async {
        let r = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
        r.value.newest.is_some_and(|n| n >= reopened_at)
    };
    assert!(eventually(Duration::from_secs(15), saved_again).await);
    assert_eq!(listed(&c3, a).await, ["after", "kept"]);
}

/// After a refused restore commit, the container reopens the store under the same
/// generation; what it uploads from then on is the store's own: a save whose commit is
/// lost is what its successor loads.
#[tokio::test]
async fn a_reopen_after_a_refused_restore_commit_keeps_its_own_later_uploads() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (c3, forget, _) = restore_uploaded_not_committed(&rig, &admin, a).await;
    admin.cancel_restore(a.store).await.unwrap();
    rig.fail_commits.store(0, Ordering::SeqCst);
    let reopened = || async {
        let (status, _, body) = c3
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && summaries(&body) == ["kept"]
    };
    assert!(eventually(Duration::from_secs(30), reopened).await);
    saved(&c3, a, "after").await;
    let committed = || async { recorded(&rig, a).await > forget };
    assert!(eventually(Duration::from_secs(15), committed).await);
    // A forget whose snapshot is uploaded but never committed.
    let gone = saved(&c3, a, "forgotten, commit lost").await;
    rig.fail_commits.store(1_000, Ordering::SeqCst);
    assert_eq!(forgot(&c3, a, &gone).await, StatusCode::SERVICE_UNAVAILABLE);
    let (c4, _) = successor(&rig, a).await;
    assert_eq!(
        listed(&c4, a).await,
        ["after", "kept"],
        "the successor loaded the upload"
    );
}

/// A restore loaded inside the day whose first save is retried through an outage until
/// after the purge fell due: its commit is refused and the restore dropped, the forgotten
/// memory stays gone, and the next lifecycle pass removes what it uploaded.
#[tokio::test]
async fn a_restore_saved_only_after_the_day_never_takes_effect() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (c3, forget, g3) = restore_uploaded_not_committed(&rig, &admin, a).await;
    rig.clock.advance(25 * HOUR_MS);
    rig.fail_commits.store(0, Ordering::SeqCst);
    let dropped = || async {
        let r = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
        r.value.restore.is_none()
    };
    assert!(eventually(Duration::from_secs(30), dropped).await);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.newest, Some(forget), "nothing committed");
    assert_eq!(record.value.abandoned.len(), 1);
    assert_eq!(record.value.abandoned[0].from.generation, g3);
    let reopened = || async {
        let (status, _, body) = c3
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && summaries(&body) == ["kept"]
    };
    assert!(eventually(Duration::from_secs(30), reopened).await);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(any_object_holds(&rig, a, &["the marker"]).is_empty());
}

/// Captures every log line of the process (nextest runs each test in a process of its
/// own).
fn capture_logs() -> Arc<std::sync::Mutex<Vec<u8>>> {
    #[derive(Clone)]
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
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Sink(logs.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    logs
}

/// The old container forgets a memory the target holds after an undo restore was asked
/// for, before it parks, and that forget answers: the restore is dropped at the next open
/// and logged, the memory stays forgotten with its purge, and the restore asked for again
/// afterwards undoes both forgets.
#[tokio::test]
async fn an_undo_restore_asked_before_a_forget_is_dropped_and_can_be_asked_again() {
    let logs = capture_logs();
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    let later = saved(&c1, a, "forgotten after the request").await;
    embedded(&c1, a).await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(&rig, a).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    admin
        .restore(
            a.store,
            before.name().unwrap(),
            UNDO,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    // Still the holder until it parks.
    assert_eq!(forgot(&c2, a, &later).await, StatusCode::OK);
    let second = recorded(&rig, a).await;
    parked(&mut c2, ParkReason::Restore).await;
    let mut c3 = claimed(&rig, a).await;
    assert_eq!(listed(&c3, a).await, ["kept"], "both stay forgotten");
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None, "dropped at open");
    let last = record.value.last_restore.clone().unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref()),
        (RestoreState::Failed, Some("forgot_meanwhile"))
    );
    assert_eq!(record.value.newest, Some(second));
    assert!(
        record
            .value
            .pending_purges
            .iter()
            .any(|p| p.below >= second && p.due_ms.unwrap() > rig.clock.now()),
        "{:?}",
        record.value.pending_purges
    );
    let log = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("restore_dropped") && l.contains("forgot_meanwhile")),
        "{log}"
    );
    // Asked for again, it undoes both forgets.
    let c4 = restore_through(&rig, &admin, a, &mut c3, before, UNDO).await;
    assert_eq!(
        listed(&c4, a).await,
        [
            "forgotten after the request",
            "kept",
            "the marker",
            "written after a restore"
        ]
    );
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert!(record.value.pending_purges.is_empty());
    assert_eq!(record.value.last_restore.unwrap().state, RestoreState::Done);
}

/// A restore whose container uploaded the restored copy and died, then dropped at the
/// next open because a day on its target is below the floor: that open loads the newest
/// commit, never the upload.
#[tokio::test]
async fn a_restore_dropped_at_open_after_its_upload_is_never_loaded() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (_cut_off, forget, g3) = restore_uploaded_not_committed(&rig, &admin, a).await;
    rig.clock.advance(25 * HOUR_MS);
    let (c4, _) = successor(&rig, a).await;
    assert_eq!(
        listed(&c4, a).await,
        ["kept"],
        "the forgotten memory stays gone"
    );
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None, "dropped as expired");
    assert_eq!(
        record.value.last_restore.clone().unwrap().state,
        RestoreState::Expired
    );
    let [range] = record.value.abandoned[..] else {
        panic!("{:?}", record.value.abandoned);
    };
    assert_eq!(range.from.generation, g3);
    assert!(
        range.to.is_some_and(|to| to.generation > g3),
        "closed by that open"
    );
    assert_eq!(record.value.newest, Some(forget));
}

/// A marked memory forgotten, then nine undo restores of the snapshot from before the
/// forget, each cancelled after its container uploaded the restored copy, that container
/// then stopped. Returns that snapshot and the first upload of each restore. With
/// `hold_back_first`, what the first restore uploaded is taken out of the bucket and
/// returned with its bytes, as if it were still on its way.
async fn nine_cancelled_undo_restores(
    rig: &Rig,
    admin: &Admin,
    a: support::Account,
    hold_back_first: bool,
) -> (SnapshotName, Vec<String>, Vec<(String, bytes::Bytes)>) {
    let mut c1 = claimed(rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(rig, a).await.name().unwrap();
    let mut c2 = claimed(rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    parked(&mut c2, ParkReason::Drain).await;
    let short = Duration::from_millis(10);
    let mut copies = Vec::new();
    let mut held_back = Vec::new();
    for i in 0..9 {
        admin.restore(a.store, before, UNDO, short).await.unwrap();
        let objects = support::snapshots(rig, a.store);
        rig.fail_commits.store(1_000, Ordering::SeqCst);
        let mut c = claimed(rig, a).await;
        assert_eq!(listed(&c, a).await, ["kept", "the marker"], "loaded");
        let uploaded = || async { support::snapshots(rig, a.store).len() > objects.len() };
        assert!(eventually(Duration::from_secs(15), uploaded).await);
        let copy = support::snapshots(rig, a.store)
            .into_iter()
            .find(|k| !objects.contains(k))
            .unwrap();
        copies.push(copy);
        admin.cancel_restore(a.store).await.unwrap();
        // Its commit is refused now, and it stops.
        rig.fail_commits.store(0, Ordering::SeqCst);
        c.stop();
        c.end(SECONDS).await;
        if hold_back_first && i == 0 {
            for k in support::snapshots(rig, a.store) {
                if !objects.contains(&k) {
                    held_back.push((k.clone(), rig.storage.get(&k).unwrap()));
                    rig.storage.remove(&k);
                }
            }
        }
    }
    (before, copies, held_back)
}

/// Nine undo restores in a row, each cancelled after its container uploaded the restored
/// copy: none is refused, the store keeps eight copies apart, the oldest copy goes at the
/// next lifecycle pass and its range at the open after that, and a restore of the newest
/// copy still works.
#[tokio::test]
async fn nine_cancelled_restores_keep_eight_copies_apart_and_a_restore_still_works() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (_, copies, _) = nine_cancelled_undo_restores(&rig, &admin, a, false).await;
    let (mut c, _) = successor(&rig, a).await;
    assert_eq!(
        listed(&c, a).await,
        ["kept"],
        "the forgotten memory stays gone"
    );
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let evicted: Vec<bool> = record.value.abandoned.iter().map(|r| r.evicted()).collect();
    assert_eq!(evicted, [[true].as_slice(), &[false; 8]].concat());
    // The oldest copy goes at once, whatever a window would keep; the others with their
    // target.
    let list = admin.snapshots(a.store, 7).await.unwrap();
    let now = Timestamp::from_millis(rig.clock.now())
        .to_rfc3339()
        .unwrap();
    let prefix = names::snapshot_prefix(a.store);
    let remove_at = |key: &str| {
        let name = names::name_in(&prefix, key).unwrap().name.to_string();
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name.as_str())
            .map(|i| i["removeAt"].clone())
            .unwrap()
    };
    assert_eq!(remove_at(&copies[0]), now.as_str());
    assert_ne!(remove_at(&copies[8]), now.as_str());
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    let left = support::snapshots(&rig, a.store);
    assert!(!left.contains(&copies[0]), "the oldest copy is gone");
    assert!(left.contains(&copies[8]));
    // Once an upload on its way when it was pushed out has landed (the rig's upload links
    // last 5 minutes), the next open sees it gone and drops its range.
    rig.clock.advance(6 * 60_000);
    parked(&mut c, ParkReason::Drain).await;
    let mut c = claimed(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"]);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.abandoned.len(), 8);
    assert!(record.value.abandoned.iter().all(|r| !r.evicted()));
    // A restore of the newest copy still works: it counts as its target.
    let newest_copy = names::name_in(&prefix, &copies[8]).unwrap().name;
    let newest_copy = knoggin_state::record::Newest::from(newest_copy);
    let c = restore_through(&rig, &admin, a, &mut c, newest_copy, UNDO).await;
    assert_eq!(
        listed(&c, a).await,
        ["kept", "the marker", "written after a restore"]
    );
}

/// Nine undo restores, each cancelled after its container uploaded the restored copy: the
/// oldest copy, pushed out, is no restore target whatever the flags, before and after the
/// next open, and the next lifecycle pass removes it; the snapshot it was copied from can be
/// restored instead. A day after the forget, no object holds the forgotten memory.
#[tokio::test]
async fn a_copy_pushed_out_by_a_ninth_cancelled_restore_is_never_restored() {
    use knoggin_server::admin::RESTORE_EVICTED;
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (before, copies, _) = nine_cancelled_undo_restores(&rig, &admin, a, false).await;
    let prefix = names::snapshot_prefix(a.store);
    let oldest = names::name_in(&prefix, &copies[0]).unwrap().name;
    let short = Duration::from_millis(10);
    let every_flag = [
        NO_FLAGS,
        UNDO,
        RestoreFlags {
            undo_forgets: true,
            below_floor: true,
        },
    ];
    for flags in every_flag {
        let e = admin
            .restore(a.store, oldest, flags, short)
            .await
            .unwrap_err();
        assert_eq!(refusal(e), RESTORE_EVICTED, "{flags:?}");
    }
    let (c, _) = successor(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"]);
    for flags in every_flag {
        let e = admin
            .restore(a.store, oldest, flags, short)
            .await
            .unwrap_err();
        assert_eq!(refusal(e), RESTORE_EVICTED, "{flags:?}");
    }
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(!support::snapshots(&rig, a.store).contains(&copies[0]));
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None);
    // The snapshot it was copied from instead, inside the day.
    admin.restore(a.store, before, UNDO, short).await.unwrap();
    admin.cancel_restore(a.store).await.unwrap();
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(
        any_object_holds(&rig, a, &["the marker"]),
        Vec::<String>::new()
    );
}

/// The first of nine cancelled undo restores still has its upload on its way when the ninth
/// pushes its range out. Opens keep the range, though their listings show none of its
/// names, while an upload signed before the eviction may land: the late upload is never
/// loaded, is no restore target, and goes at the next lifecycle pass. Past the upload-link
/// lifetime and a minute, an open drops the range. A day after the forget, no object holds
/// the forgotten memory.
#[tokio::test]
async fn a_late_upload_into_a_pushed_out_range_is_never_loaded() {
    use knoggin_server::admin::RESTORE_EVICTED;
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (_, _, held_back) = nine_cancelled_undo_restores(&rig, &admin, a, true).await;
    assert!(!held_back.is_empty());
    let ranges = || async {
        let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
        let evicted = record
            .value
            .abandoned
            .iter()
            .filter(|r| r.evicted())
            .count();
        (record.value.abandoned.len(), evicted)
    };
    let (mut c, _) = successor(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"]);
    assert_eq!(
        ranges().await,
        (9, 1),
        "kept though none of its names is listed"
    );
    // The late upload lands.
    for (key, bytes) in &held_back {
        let at = Timestamp::from_millis(rig.clock.now());
        rig.storage.insert(key, bytes.clone(), at);
    }
    parked(&mut c, ParkReason::Drain).await;
    let mut c = claimed(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"], "never loaded");
    assert_eq!(ranges().await, (9, 1));
    let prefix = names::snapshot_prefix(a.store);
    let late = names::name_in(&prefix, &held_back[0].0).unwrap().name;
    let e = admin
        .restore(a.store, late, UNDO, Duration::from_millis(10))
        .await
        .unwrap_err();
    assert_eq!(refusal(e), RESTORE_EVICTED);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    let left = support::snapshots(&rig, a.store);
    assert!(held_back.iter().all(|(key, _)| !left.contains(key)), "gone");
    // Past the rig's 5-minute upload links and a minute, the next open drops the range.
    rig.clock.advance(6 * 60_000);
    parked(&mut c, ParkReason::Drain).await;
    let c = claimed(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"]);
    assert_eq!(ranges().await, (8, 0));
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(
        any_object_holds(&rig, a, &["the marker"]),
        Vec::<String>::new()
    );
}

/// Nine undo restores cancelled from a machine whose clock is hours behind or ahead of the
/// router's: the cancel that pushes the oldest range out leaves its time to the router's
/// next open. Three minutes after that open, by the router's clock, an open keeps the range
/// though its listing shows none of its names, and the first restore's late upload is
/// never loaded; past the upload-link lifetime and a minute, an open drops it.
#[tokio::test]
async fn a_cancel_on_another_clock_never_shortens_the_wait_for_a_late_upload() {
    for skew in [-5 * HOUR_MS, 5 * HOUR_MS] {
        let rig = Rig::start(Options::default()).await;
        let router = rig.clock.clock();
        let admin = Admin::new(
            rig.db.clone(),
            Arc::new(knoggin_state::testing::test_field_keys()),
            Arc::new(rig.storage.without_delete()),
            Arc::new(move || router() + skew),
        );
        let a = rig.account().await;
        let (_, _, held_back) = nine_cancelled_undo_restores(&rig, &admin, a, true).await;
        assert!(!held_back.is_empty());
        let pushed_out = || async {
            let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
            let evicted: Vec<_> = record
                .value
                .abandoned
                .iter()
                .filter(|r| r.evicted())
                .map(|r| r.evicted_ms)
                .collect();
            (record.value.abandoned.len(), evicted)
        };
        assert_eq!(pushed_out().await, (9, vec![None]), "{skew}: no time yet");
        let (mut c, _) = successor(&rig, a).await;
        assert_eq!(listed(&c, a).await, ["kept"]);
        let stamped = rig.clock.now();
        assert_eq!(
            pushed_out().await,
            (9, vec![Some(stamped)]),
            "{skew}: the router's time"
        );
        rig.clock.advance(3 * 60_000);
        parked(&mut c, ParkReason::Drain).await;
        let mut c = claimed(&rig, a).await;
        assert_eq!(listed(&c, a).await, ["kept"]);
        assert_eq!(pushed_out().await, (9, vec![Some(stamped)]), "{skew}");
        // The late upload lands.
        for (key, bytes) in &held_back {
            let at = Timestamp::from_millis(rig.clock.now());
            rig.storage.insert(key, bytes.clone(), at);
        }
        parked(&mut c, ParkReason::Drain).await;
        let mut c = claimed(&rig, a).await;
        assert_eq!(listed(&c, a).await, ["kept"], "{skew}: never loaded");
        lifecycle_of(&rig)
            .run_once(Timestamp::from_millis(rig.clock.now()))
            .await
            .unwrap();
        let left = support::snapshots(&rig, a.store);
        assert!(held_back.iter().all(|(key, _)| !left.contains(key)), "gone");
        rig.clock.advance(stamped + 6 * 60_000 - rig.clock.now());
        parked(&mut c, ParkReason::Drain).await;
        let c = claimed(&rig, a).await;
        assert_eq!(listed(&c, a).await, ["kept"]);
        assert_eq!(pushed_out().await, (8, vec![]), "{skew}: dropped");
    }
}

/// A waiting restore of a copy a ninth cancelled restore pushed out, already loaded, as a
/// router that did not refuse such a restore wrote it; its container uploaded and was cut
/// off, and the lifecycle removed the copy. The next open, past the upload-link lifetime
/// and a minute, drops the restore as expired before it drops the pushed-out range, so the
/// upload counts as the snapshot from before the forget: it shows the forgotten memory and
/// is restored only with --undo-forgets.
#[tokio::test]
async fn an_upload_for_a_restore_of_a_pushed_out_copy_counts_as_the_snapshot_it_holds() {
    use knoggin_server::admin::RESTORE_UNDOES_FORGETS;
    use knoggin_state::record::{Newest, Restore};
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (before, copies, _) = nine_cancelled_undo_restores(&rig, &admin, a, false).await;
    let (cut_off, g) = successor(&rig, a).await;
    assert_eq!(listed(&cut_off, a).await, ["kept"]);
    let prefix = names::snapshot_prefix(a.store);
    let oldest = Newest::from(names::name_in(&prefix, &copies[0]).unwrap().name);
    let upload = newest(g, 1_000);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.restore = Some(Restore {
                target: oldest,
                forget_epoch: r.forget_epoch,
                undo_forgets: true,
                requested_ms: now,
                opened_after: Some(newest(g, 999)),
            });
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let bytes = rig.storage.get(&copies[1]).unwrap();
    let key = names::snapshot_key(a.store, upload.name().unwrap());
    rig.storage.insert(&key, bytes, Timestamp::from_millis(now));
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(!support::snapshots(&rig, a.store).contains(&copies[0]));
    rig.clock.advance(6 * 60_000);
    let (c, _) = successor(&rig, a).await;
    assert_eq!(listed(&c, a).await, ["kept"]);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore, None, "dropped");
    assert!(!record.value.abandoned(oldest), "its range is dropped");
    assert_eq!(record.value.counts_as(upload), Newest::from(before));
    assert!(record.value.holds_forgotten(upload));
    let e = admin
        .restore(
            a.store,
            upload.name().unwrap(),
            NO_FLAGS,
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal(e), RESTORE_UNDOES_FORGETS);
}

/// The account's user keeps snapshot `name` of its store until released.
async fn keep(rig: &Rig, a: support::Account, name: knoggin_state::record::Newest) {
    let now = rig.clock.now();
    let keeper = knoggin_state::record::Keeper {
        by: knoggin_state::record::KeeperId::User(a.user),
        operator: false,
        at_ms: now,
        until_ms: None,
        request_id: None,
    };
    rig.stores
        .update(a.user, a.store, |r| {
            r.keep(name, keeper, 0, now).unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

/// The store's object of snapshot `name` is still in the bucket.
fn stored(rig: &Rig, a: support::Account, name: knoggin_state::record::Newest) -> bool {
    rig.storage
        .get(&names::snapshot_key(a.store, name.name().unwrap()))
        .is_some()
}

/// Forget a memory, restore to before the forget, keep a snapshot from while the memory
/// was back, then undo the restore (back to its undo point): 25 hours on, no stored file
/// holds the memory, the kept one included.
#[tokio::test]
async fn forget_restore_keep_undo_leaves_nothing_after_25_hours() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(&rig, a).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    let forget = recorded(&rig, a).await;
    let mut c3 = restore_through(&rig, &admin, a, &mut c2, before, UNDO).await;
    // The restore's commit names the snapshot newest until then as its undo point.
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let last = record.value.last_restore.clone().unwrap();
    assert_eq!(
        (last.state, last.before),
        (RestoreState::Done, Some(forget))
    );
    let restored = record.value.newest.unwrap();
    assert!(restored > forget);
    // Keep the restored snapshot, which holds the memory.
    keep(&rig, a, restored).await;
    // Undo: back to the undo point.
    let mut c4 = restore_through(&rig, &admin, a, &mut c3, forget, NO_FLAGS).await;
    parked(&mut c4, ParkReason::Drain).await;
    // A pass right away removes nothing kept: the kept copy still holds the memory.
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(stored(&rig, a, restored));
    assert!(!any_object_holds(&rig, a, &["the marker"]).is_empty());
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(!stored(&rig, a, restored), "a forget beats a kept snapshot");
    assert_eq!(
        any_object_holds(&rig, a, &["the marker"]),
        Vec::<String>::new()
    );
}

/// Two forgets in one hour share one purge; a restore to the snapshot between them undoes
/// only the second, and its purge stays. The names it jumped over are still remembered,
/// so going back to after both counts as a forget: 25 hours on, nothing holds the second
/// memory, not even a snapshot kept while it was back.
#[tokio::test]
async fn a_restore_between_two_forgets_of_one_hour_is_still_remembered() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    let first = saved(&c1, a, "first marker").await;
    let second = saved(&c1, a, "second marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &first).await, StatusCode::OK);
    let between = recorded(&rig, a).await;
    assert_eq!(forgot(&c2, a, &second).await, StatusCode::OK);
    let both = recorded(&rig, a).await;
    let mut c3 = restore_through(&rig, &admin, a, &mut c2, between, UNDO).await;
    assert!(listed(&c3, a).await.contains(&"second marker".to_owned()));
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    let restored = record.newest.unwrap();
    assert_eq!(record.pending_purges.len(), 1, "the hour's purge stays");
    assert_eq!(
        record.left_behind,
        [knoggin_state::record::NameRange {
            from: between,
            to: restored
        }],
        "remembered though no purge was removed"
    );
    keep(&rig, a, restored).await;
    let mut c4 = restore_through(&rig, &admin, a, &mut c3, both, NO_FLAGS).await;
    parked(&mut c4, ParkReason::Drain).await;
    rig.clock.advance(25 * HOUR_MS);
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(!stored(&rig, a, restored));
    assert_eq!(
        any_object_holds(&rig, a, &["first marker", "second marker"]),
        Vec::<String>::new()
    );
}

/// A restore asked for inside the day on a closed store, whose next open comes only after
/// the purge fell due: the open ends it as expired and the forgotten memory stays gone.
#[tokio::test]
async fn a_waiting_restore_never_brings_a_memory_back_after_the_purge_time() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "kept").await;
    let marker = saved(&c1, a, "the marker").await;
    parked(&mut c1, ParkReason::Drain).await;
    let before = recorded(&rig, a).await;
    let mut c2 = claimed(&rig, a).await;
    assert_eq!(forgot(&c2, a, &marker).await, StatusCode::OK);
    parked(&mut c2, ParkReason::Drain).await;
    // Closed: the restore waits for the next open.
    admin
        .restore(
            a.store,
            before.name().unwrap(),
            UNDO,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    rig.clock.advance(25 * HOUR_MS);
    let c3 = claimed(&rig, a).await;
    assert_eq!(listed(&c3, a).await, ["kept"]);
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(record.restore, None);
    assert_eq!(
        record.last_restore.map(|l| l.state),
        Some(RestoreState::Expired)
    );
    lifecycle_of(&rig)
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(
        any_object_holds(&rig, a, &["the marker"]),
        Vec::<String>::new()
    );
}

/// A restore cancelled while its container has loaded it: that container's commit is
/// refused, it opens the store again, and the store is as it was before the restore.
#[tokio::test]
async fn cancel_during_a_load_keeps_the_state_from_before() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (c3, forget, _) = restore_uploaded_not_committed(&rig, &admin, a).await;
    let asked = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .last_restore
        .unwrap()
        .id;
    admin.cancel_restore(a.store).await.unwrap();
    rig.fail_commits.store(0, Ordering::SeqCst);
    let reopened = || async {
        let (status, _, body) = c3
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && summaries(&body) == ["kept"]
    };
    assert!(eventually(Duration::from_secs(30), reopened).await);
    let named = rig
        .commits
        .lock()
        .unwrap()
        .iter()
        .any(|c| c["restored"]["id"] == asked.to_string());
    assert!(named, "the loaded restore's commit reached the broker");
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(record.newest, Some(forget));
    let last = record.last_restore.unwrap();
    assert_eq!((last.id, last.state), (asked, RestoreState::Cancelled));
}

/// A restore loaded by a container, cancelled, and a second restore of the same snapshot
/// asked before that container's commit: the commit names the first restore and is
/// refused. The store keeps its state until the second restore is loaded afresh and
/// committed under its own ID.
#[tokio::test]
async fn two_overlapping_restores_keep_the_state_from_before() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let (c3, forget, _) = restore_uploaded_not_committed(&rig, &admin, a).await;
    let id_of = || async {
        rig.stores
            .get_of(a.user, a.store)
            .await
            .unwrap()
            .unwrap()
            .value
            .last_restore
            .unwrap()
    };
    let first = id_of().await;
    admin.cancel_restore(a.store).await.unwrap();
    admin
        .restore(
            a.store,
            first.target.name().unwrap(),
            UNDO,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    let second = id_of().await;
    assert_ne!(first.id, second.id);
    assert_eq!(first.target, second.target);
    rig.fail_commits.store(0, Ordering::SeqCst);
    let done = || async { id_of().await.state == RestoreState::Done };
    let served = || async {
        let (status, _, _) = c3
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && done().await
    };
    assert!(eventually(Duration::from_secs(30), served).await);
    let commits = rig.commits.lock().unwrap().clone();
    let named = |id: Uuid| {
        commits
            .iter()
            .filter(|c| c["restored"]["id"] == id.to_string())
            .count()
    };
    assert!(named(first.id) >= 1, "the first restore's commit was sent");
    let last = id_of().await;
    assert_eq!(
        (last.id, last.state, last.before),
        (second.id, RestoreState::Done, Some(forget))
    );
    assert_eq!(listed(&c3, a).await, ["kept", "the marker"]);
}

/// A crash between an upload and its commit leaves the store's live state above the
/// recorded newest: the next open loads that upload. A restore then names that upload as
/// its undo point, not the recorded newest, so the undo brings back what the store held.
/// The operator's undo names the restore; operators are not held to the restore rate.
#[tokio::test]
async fn a_restores_undo_point_is_what_the_store_held_even_uncommitted() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "first").await;
    embedded(&c1, a).await;
    parked(&mut c1, ParkReason::Drain).await;
    let first = recorded(&rig, a).await;
    // Every commit fails: what the next container saves is uploaded, never committed.
    rig.fail_commits.store(1_000, Ordering::SeqCst);
    let objects = support::snapshots(&rig, a.store).len();
    let c2 = claimed(&rig, a).await;
    saved(&c2, a, "second").await;
    embedded(&c2, a).await;
    let uploaded = || async { support::snapshots(&rig, a.store).len() > objects };
    assert!(eventually(Duration::from_secs(15), uploaded).await);
    let prefix = names::snapshot_prefix(a.store);
    let upload = support::snapshots(&rig, a.store)
        .iter()
        .filter_map(|k| names::name_in(&prefix, k).map(|f| f.name))
        .max()
        .unwrap();
    assert_eq!(recorded(&rig, a).await, first, "nothing committed");
    // The next container opens the upload, changes nothing, and is restored.
    let (mut c3, _) = successor(&rig, a).await;
    assert_eq!(listed(&c3, a).await, ["first", "second"]);
    let c4 = restore_through(&rig, &admin, a, &mut c3, first, NO_FLAGS).await;
    let mut got = listed(&c4, a).await;
    got.retain(|s| s != "written after a restore");
    assert_eq!(got, ["first"]);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let last = record.value.last_restore.clone().unwrap();
    assert_eq!(last.by, Actor::Operator);
    assert_eq!(last.before.and_then(|b| b.name()), Some(upload));
    let mark = record
        .value
        .marks
        .iter()
        .find(|m| m.name.name() == Some(upload))
        .unwrap();
    assert_eq!(mark.kind, knoggin_core::snapshot::MarkKind::BeforeRestore);
    // The operator's undo names the restore, and brings "second" back at once, though
    // a person would wait out the restore rate.
    let (back, _) = admin
        .undo_restore(a.store, last.id, NO_FLAGS, Duration::from_millis(10))
        .await
        .unwrap();
    assert_eq!(back, upload);
    let again = admin
        .undo_restore(a.store, last.id, NO_FLAGS, Duration::from_millis(10))
        .await;
    assert!(
        matches!(again, Err(AdminError::Refused(_))),
        "a restore already waits"
    );
    let mut c4 = c4;
    parked(&mut c4, ParkReason::Restore).await;
    let c5 = claimed(&rig, a).await;
    let restored = || async {
        listed(&c5, a).await.contains(&"second".to_owned())
            && rig
                .stores
                .get_of(a.user, a.store)
                .await
                .unwrap()
                .unwrap()
                .value
                .restore
                .is_none()
    };
    assert!(eventually(Duration::from_secs(15), restored).await);
    admin
        .restore(
            a.store,
            first.name().unwrap(),
            NO_FLAGS,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    // `--at` picks the newest snapshot at or before a time.
    let newest = support::snapshots(&rig, a.store)
        .iter()
        .filter_map(|k| names::name_in(&prefix, k).map(|f| f.name))
        .max()
        .unwrap();
    assert_eq!(
        admin
            .pick_at(a.store, Timestamp::from_millis(rig.clock.now()), 7)
            .await
            .unwrap(),
        newest
    );
    assert!(matches!(
        admin.pick_at(a.store, Timestamp::from_millis(0), 7).await,
        Err(AdminError::Refused(_))
    ));
}

/// A restore whose snapshot cannot be read fails, and the store opens from its newest at
/// once: the container reports it on the link (`restore-failed`), and nothing is locked.
#[tokio::test]
async fn an_unreadable_restore_snapshot_fails_and_the_store_opens_from_its_newest() {
    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let mut c1 = claimed(&rig, a).await;
    saved(&c1, a, "kept").await;
    embedded(&c1, a).await;
    let broken = SnapshotName::new(1, 1).unwrap();
    rig.storage.insert(
        &names::snapshot_key(a.store, broken),
        vec![7u8; 4096],
        Timestamp::from_millis(rig.clock.now()),
    );
    admin
        .restore(a.store, broken, NO_FLAGS, Duration::from_millis(10))
        .await
        .unwrap();
    parked(&mut c1, ParkReason::Restore).await;
    let c2 = claimed(&rig, a).await;
    assert_eq!(listed(&c2, a).await, ["kept"]);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    let last = record.value.last_restore.clone().unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref(), record.value.restore),
        (RestoreState::Failed, Some("snapshot_unreadable"), None)
    );
    let (status, _, _) = c2
        .forward(
            a.user,
            a.store,
            Method::POST,
            "/v1/memories",
            r#"{"summary":"still writable"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_admin_snapshot_list_prints_the_restore_path() {
    use knoggin_core::snapshot::SnapshotFile;

    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let now = Timestamp::from_millis(rig.clock.now());
    let base = SnapshotName::new(7, 1).unwrap();
    let mid = SnapshotName::new(7, 2).unwrap();
    let tip = SnapshotName::new(8, 1).unwrap();
    let path = [
        names::snapshot_key(a.store, base),
        names::file_key(
            a.store,
            SnapshotFile {
                name: mid,
                prev: Some(base),
            },
        ),
        names::file_key(
            a.store,
            SnapshotFile {
                name: tip,
                prev: Some(mid),
            },
        ),
    ];
    for key in &path {
        rig.storage.insert(key, vec![1; 9], now);
    }
    let list = admin.snapshots(a.store, 7).await.unwrap();
    let latest = &list["items"][0];
    assert_eq!(latest["storage"], "changes");
    assert_eq!(latest["prev"], mid.to_string());
    assert_eq!(latest["chain"], serde_json::json!(path));
    rig.storage.remove(&path[0]);
    let list = admin.snapshots(a.store, 7).await.unwrap();
    assert_eq!(list["items"][0]["chain"], serde_json::Value::Null);
}

#[tokio::test]
async fn an_operator_can_restore_and_undo_one_users_scope_with_no_router() {
    use knoggin_server::admin::ScopeOperation;
    use knoggin_state::snapshots::SnapshotScope;

    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let a = rig.account().await;
    let b = rig.account().await;
    rig.clock.advance(2 * 3_600_000);
    let now = rig.clock.now();
    let older = SnapshotName::new(1, 1).unwrap();
    let newest = SnapshotName::new(1, 2).unwrap();
    for user in [a, b] {
        for (name, at) in [(older, now - 3_600_000), (newest, now)] {
            rig.storage.insert(
                &names::snapshot_key(user.store, name),
                vec![1; 10],
                Timestamp::from_millis(at),
            );
        }
        rig.stores
            .update(user.user, user.store, |r| {
                r.newest = Some(newest.into());
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }
    let scope = SnapshotScope::User(a.user);
    let list = admin.scope_snapshots(scope, 7).await.unwrap();
    assert_eq!(list["stores"].as_array().unwrap().len(), 1);
    assert_eq!(list["stores"][0]["storeId"], serde_json::json!(a.store));
    assert_eq!(
        list["stores"][0]["items"][0]["path"],
        names::snapshot_key(a.store, newest)
    );

    let run = admin
        .restore_scope(
            scope,
            ScopeOperation::At(Timestamp::from_millis(now - 1_800_000)),
            NO_FLAGS,
            7,
        )
        .await
        .unwrap();
    assert_eq!(run["totals"]["waiting"], 1, "{run}");
    let id = run["id"].as_str().unwrap().parse().unwrap();
    let first = rig.stores.get(a.store).await.unwrap().unwrap().value;
    let second = rig.stores.get(b.store).await.unwrap().unwrap().value;
    assert_eq!(target_of(&first), Some(older));
    assert_eq!(first.last_restore.unwrap().scope_restore, Some(id));
    assert!(second.last_restore.is_none());

    let undo = admin
        .restore_scope(scope, ScopeOperation::Undo(id), NO_FLAGS, 7)
        .await
        .unwrap();
    assert_eq!(undo["stores"][0]["state"], "cancelled");
    rig.clock.advance(3_600_001);
    let replay = admin
        .restore_scope(scope, ScopeOperation::Undo(id), NO_FLAGS, 7)
        .await
        .unwrap();
    assert_eq!(replay["id"], undo["id"]);
    assert_eq!(replay["stores"][0]["state"], "cancelled");
    let r = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(r.last_restore.unwrap().state, RestoreState::Cancelled);
}

#[tokio::test]
async fn an_offline_scope_forget_override_reports_the_online_path_without_a_child() {
    use knoggin_server::admin::ScopeOperation;
    use knoggin_state::record::PendingPurge;
    use knoggin_state::snapshots::SnapshotScope;

    let rig = Rig::start(Options::default()).await;
    let admin = admin_of(&rig);
    let account = rig.account().await;
    rig.clock.advance(3_600_000);
    let now = rig.clock.now();
    let older = SnapshotName::new(1, 1).unwrap();
    let newer = SnapshotName::new(1, 2).unwrap();
    for (name, at) in [(older, now - 60_000), (newer, now)] {
        rig.storage.insert(
            &names::snapshot_key(account.store, name),
            vec![1],
            Timestamp::from_millis(at),
        );
    }
    rig.stores
        .update(account.user, account.store, |r| {
            r.newest = Some(newer.into());
            r.pending_purges.push(PendingPurge {
                first: newer.into(),
                below: newer.into(),
                due_ms: Some(now + 60_000),
                last_epoch: 1,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let result = admin
        .restore_scope(
            SnapshotScope::User(account.user),
            ScopeOperation::At(Timestamp::from_millis(now - 30_000)),
            RestoreFlags {
                undo_forgets: true,
                below_floor: false,
            },
            7,
        )
        .await
        .unwrap();
    assert_eq!(result["totals"]["failed"], 1, "{result}");
    assert_eq!(
        result["stores"][0]["reason"],
        "forget_override_requires_online_restore"
    );
    assert!(
        result["stores"][0]["hint"]
            .as_str()
            .unwrap()
            .contains("running server")
    );
    let record = rig.stores.get(account.store).await.unwrap().unwrap().value;
    assert!(record.last_restore.is_none());
    assert!(record.restore.is_none());
}
