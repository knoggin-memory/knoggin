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
use std::sync::atomic::Ordering;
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
    Admin, AdminError, BucketStep, CONTAINERS_RUN, ItemKey, MasterKey, NOT_PREPARED,
    RestoreOutcome, RetireBefore, Rotated, bucket_selftest, cannot_write, finish_key_set,
    prepare_rotation, replace_key_set, rotate_master_key, selftest,
};
use knoggin_server::storage::{
    Fault, MemoryStorage, ObjectInfo, ObjectStorage, SignedRequest, StorageError, Weakness, names,
};
use knoggin_state::record::{
    ApiKey, BuildSpec, LeaseState, ParkReason, Permission, StoreRecord, User,
};
use knoggin_state::testing::{StopsAfter, TestClock};
use knoggin_state::{
    ApiKeys, FieldKeys, Item, LocalFileDb, Meta, NewApiKey, NewStore, NewUser, Sessions, StateDb,
    StateError, Stores, Users,
};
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
