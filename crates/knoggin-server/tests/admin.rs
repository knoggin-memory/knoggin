// SPDX-License-Identifier: AGPL-3.0-only
//! The admin commands on a server (restore, the bucket self-test, `retire-before` and
//! master-key rotation), in process: the state file in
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

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use http::{Method, StatusCode};
use knoggin_core::snapshot::SnapshotName;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_crypto::KeyProvider;
use knoggin_crypto::source::{FileRule, create_key_file, read_key_file};
use knoggin_server::admin::{
    Admin, BucketStep, RestoreOutcome, RetireBefore, bucket_selftest, rotate_master_key, selftest,
};
use knoggin_server::storage::{
    Fault, MemoryStorage, ObjectInfo, ObjectStorage, SignedRequest, StorageError, Weakness, names,
};
use knoggin_state::record::{BuildSpec, LeaseState, ParkReason};
use knoggin_state::testing::TestClock;
use knoggin_state::{LocalFileDb, Meta, NewStore, NewUser, StateDb, Stores, Users};
use support::{Options, Rig, eventually, quick, settings};

const GIB: u64 = 1 << 30;
const SECONDS: Duration = Duration::from_secs(10);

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
    let report = selftest(db.clone(), &keys, &router, &http(), now, false).await;
    assert!(report.passed(), "{report:?}");
    storage.weaken(Some(Weakness::NoExpiry));
    let report = selftest(db, &keys, &router, &http(), now, false).await;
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

/// Rotation adds a new current master key and wraps the field key again. Store records hold
/// no key, so nothing else is re-wrapped: the old key stays in the set, so a snapshot header
/// written before still opens, and the next open makes its key under the new one.
#[tokio::test]
async fn rotating_the_master_key_rewraps_the_field_key_and_keeps_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("master_key");
    let set = knoggin_crypto::testing::test_key_set();
    let old_kek = set.current_kek_id();
    create_key_file(&file, &set).unwrap();
    let clock = TestClock::new();
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let provider = knoggin_crypto::LocalKeyProvider::new(set);
    // The field key is made on the empty deployment, as a router's start does.
    let fields = Arc::new(Meta::new(db.clone()).field_keys(&provider).await.unwrap());
    let users = Users::new(db.clone(), fields.clone());
    let stores = Stores::new(db.clone(), fields);
    let user = UserId::from_uuid(uuid::Uuid::now_v7());
    let store = StoreId::from_uuid(uuid::Uuid::now_v7());
    // The key of a snapshot written before the rotation, as its header carries it.
    let scope = knoggin_crypto::KeyScope {
        store,
        generation: 7,
    };
    let (old_key, wrapped) = provider.generate(scope).await.unwrap();
    users
        .create(
            NewUser {
                id: user,
                issuer: "https://issuer.test".into(),
                subject: Sensitive::new("s".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            NewStore {
                id: store,
                name: Sensitive::new("Personal".into()),
            },
            clock.now(),
        )
        .await
        .unwrap();
    let before = stores.get_of(user, store).await.unwrap().unwrap().value;

    let kek = rotate_master_key(db.clone(), &file).await.unwrap();
    assert_ne!(kek, old_kek);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o444
    );
    let rotated = read_key_file(&file, FileRule::NotWritableByOthers).unwrap();
    assert_eq!(rotated.current_kek_id(), kek);
    let new_provider = knoggin_crypto::LocalKeyProvider::new(rotated);
    // The old key is still in the set: an old snapshot header still opens.
    let same = new_provider.unwrap(scope, &wrapped).await.unwrap();
    assert_eq!(same.expose(), old_key.expose());
    // A key made now is wrapped under the new master key.
    let (_, fresh) = new_provider
        .generate(knoggin_crypto::KeyScope {
            store,
            generation: 8,
        })
        .await
        .unwrap();
    assert_eq!(fresh.kek_id, kek);
    // The field key is wrapped under the new master key, opens under the new set, and the
    // store record reads as it was.
    let record = db.get("meta", "field-key").await.unwrap().unwrap().doc;
    assert_eq!(record["kek_id"], kek.as_str());
    let fields = Arc::new(
        Meta::new(db.clone())
            .field_keys(&new_provider)
            .await
            .unwrap(),
    );
    let after = Stores::new(db, fields)
        .get_of(user, store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(after, before);
}

/// Restore end to end: the admin command writes the request, the old container's final
/// snapshot does not cancel it, the next container opens the chosen snapshot, saves it
/// at once (with no change), refuses writes until that commit has gone through, and the
/// commit clears `restore_from`. Nothing is deleted.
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
            .restore(a.store, missing, Duration::from_millis(10))
            .await
            .is_err()
    );
    let parsed = knoggin_server::admin::parse_snapshot(&format!("{g1}-1")).unwrap();
    assert_eq!(parsed, chosen);
    let outcome = admin
        .restore(a.store, parsed, Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(outcome, RestoreOutcome::Waiting);
    let lease = rig.lease_of(a.slot()).await;
    assert_eq!(lease.park_requested(), Some(ParkReason::Restore));
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore_from, Some(chosen.to_string()));

    // The reconcile loop would send `park`: c2's final snapshot does not cancel it.
    assert_eq!(c2.park(ParkReason::Restore).await, StatusCode::ACCEPTED);
    c2.end(SECONDS).await;
    assert_eq!(rig.lease_of(a.slot()).await.state, LeaseState::Parked);
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore_from, Some(chosen.to_string()));
    assert_eq!(
        record.value.newest.map(|n| (n.generation, n.sequence)),
        Some((g2, 1))
    );
    // With the lease parked the command returns at once.
    assert_eq!(
        admin.restore(a.store, chosen, SECONDS).await.unwrap(),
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
            .restore_from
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
    // The broker clears `restore_from` before the container has its answer (and after a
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
    admin.restore(a.store, chosen, SECONDS).await.unwrap();
    admin.cancel_restore(a.store).await.unwrap();
    let record = rig.stores.get_of(a.user, a.store).await.unwrap().unwrap();
    assert_eq!(record.value.restore_from, None);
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
    assert_eq!(items[0]["keptBecause"], "newest");
    assert_eq!(items[0]["sizeBytes"], 9);
    assert_eq!(items[1]["keptBecause"], serde_json::Value::Null);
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
        .restore(x, name, Duration::from_millis(10))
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
        .restore(a.store, name, Duration::from_millis(10))
        .await
        .unwrap();
    assert_eq!(
        rig.lease_of(a.slot()).await.park_requested(),
        Some(ParkReason::Restore)
    );
    assert_eq!(rig.lease_of(Slot::Store(x)).await.park_requested(), None);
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
        admin.restore(x, name, short).await.unwrap(),
        RestoreOutcome::Waiting
    );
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
    assert_eq!(
        admin.restore(x, name, short).await.unwrap(),
        RestoreOutcome::Waiting
    );
    park(a.slot()).await;
    assert_eq!(
        admin.restore(x, name, short).await.unwrap(),
        RestoreOutcome::Parked
    );
}
