// SPDX-License-Identifier: AGPL-3.0-only
//! `knoggin admin rotate-master-key` on one host's Postgres, through the binary, with the
//! master key file and the state key set file beside it: a rotation with key files it can
//! write, the same on a read-only mount in two steps (`--prepare`, then `--prepared`), and
//! a rotation that stopped part-way, which keeps the other admin commands out until the
//! command is run again, and the old state keys a read-only mount keeps, which open
//! nothing.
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
use std::sync::Arc;
use std::time::{Duration, Instant};

use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::source::{FileRule, create_key_file, read_key_file};
use knoggin_crypto::{LocalKeyProvider, MasterKeySet};
use knoggin_server::admin::replace_key_set;
use knoggin_state::record::{BuildSpec, Container, ContainerState};
use knoggin_state::{
    Cond, Containers, Item, Meta, NewStore, NewUser, PostgresDb, Sessions, StateDb, StateError,
    Users, Write, reseal,
};
use support::{Home, Out};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const ISSUER: &str = "https://issuer.example";
const SESSION: [u8; 32] = [1; 32];

/// `<repository>@sha256:<digest>` from `tests/images.toml`.
fn pinned_image(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/images.toml");
    let file: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    file["images"][name].as_str().unwrap().to_owned()
}

/// A Postgres container and its superuser's URL, once it takes connections.
async fn postgres() -> (ContainerAsync<GenericImage>, String) {
    let image = pinned_image("postgres");
    // testcontainers joins name and tag with `:`, which turns this back into `<repo>@sha256:<hex>`.
    let (name, digest) = image.rsplit_once(':').unwrap();
    let container = GenericImage::new(name, digest)
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stdout(
            "PostgreSQL init process complete",
        ))
        .with_env_var("POSTGRES_PASSWORD", "knoggin-test")
        .with_cmd(["postgres", "-c", "fsync=off"])
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let url = format!("postgres://postgres:knoggin-test@127.0.0.1:{port}/postgres?sslmode=disable");
    (container, url)
}

/// One host's admin side: a home whose commands reach the Postgres at `url`, the two key
/// files in `keys/`, and the config that names them.
struct Server {
    home: Home,
    url: String,
    keys: PathBuf,
    master: PathBuf,
    state: PathBuf,
    config: PathBuf,
}

impl Server {
    fn new(url: &str) -> Self {
        let home = Home::new()
            .with("KNOGGIN_STATE__POSTGRES_URL", url)
            .with("AWS_REGION", "us-east-1")
            .with("AWS_ACCESS_KEY_ID", "testing")
            .with("AWS_SECRET_ACCESS_KEY", "testing")
            .with("AWS_CONFIG_FILE", "/dev/null")
            .with("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
            .with("AWS_EC2_METADATA_DISABLED", "true");
        let keys = home.dir.path().join("keys");
        std::fs::create_dir(&keys).unwrap();
        let (master, state) = (keys.join("master_key"), keys.join("state_key"));
        for f in [&master, &state] {
            create_key_file(f, &MasterKeySet::generate().unwrap()).unwrap();
        }
        let config = home.dir.path().join("server.toml");
        // The bucket is never reached by these commands.
        std::fs::write(
            &config,
            format!(
                "[keys]\nprovider = \"key_file\"\nmaster_key_file = \"{}\"\n\
                 [state]\nbackend = \"postgres\"\npostgres_doc_key_file = \"{}\"\n\
                 [storage]\nbucket = \"snapshots\"\nregion = \"us-east-1\"\n\
                 endpoint_url = \"http://127.0.0.1:9\"\nforce_path_style = true\n",
                master.display(),
                state.display()
            ),
        )
        .unwrap();
        Self {
            home,
            url: url.to_owned(),
            keys,
            master,
            state,
            config,
        }
    }

    /// `knoggin --json admin <args>`.
    fn admin(&self, args: &[&str]) -> Out {
        let mut all = vec!["--json", "--config", self.config.to_str().unwrap(), "admin"];
        all.extend_from_slice(args);
        tokio::task::block_in_place(|| self.home.run(&all))
    }

    fn set(path: &Path) -> MasterKeySet {
        read_key_file(path, FileRule::NotWritableByOthers).unwrap()
    }

    fn master_set(&self) -> MasterKeySet {
        Self::set(&self.master)
    }

    fn state_set(&self) -> MasterKeySet {
        Self::set(&self.state)
    }

    fn read_only(&self, yes: bool) {
        let mode = if yes { 0o500 } else { 0o700 };
        std::fs::set_permissions(&self.keys, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The database as a router's first start leaves it: migrated, with the schema record,
    /// the field key and the rollout record, and nobody in it.
    async fn start(&self) -> Arc<dyn StateDb> {
        let db = self.connect().await;
        db.migrate().await.unwrap();
        let db: Arc<dyn StateDb> = Arc::new(db);
        let meta = Meta::new(db.clone());
        meta.check_schema().await.unwrap();
        meta.field_keys(&LocalKeyProvider::new(self.master_set()))
            .await
            .unwrap();
        let own = BuildSpec {
            build: env!("CARGO_PKG_VERSION").into(),
            spec: String::new(),
        };
        knoggin_server::rollout::at_start(&meta, &own, false)
            .await
            .unwrap();
        db
    }

    /// The database as it is, once it takes connections.
    async fn connect(&self) -> PostgresDb {
        let deadline = Instant::now() + Duration::from_secs(60);
        // The server restarts once after its init scripts; wait until it takes connections.
        loop {
            match PostgresDb::connect(&self.url, &self.state_set(), knoggin_state::system_clock())
                .await
            {
                Ok(db) => break db,
                Err(e) if Instant::now() < deadline => {
                    eprintln!("waiting for postgres: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => panic!("postgres did not start: {e}"),
            }
        }
    }

    /// The database as a router opens it with the state key file, with the schema record,
    /// the field key, one person and their session.
    async fn fill(&self) -> UserId {
        let db = self.start().await;
        let provider = LocalKeyProvider::new(self.master_set());
        let fields = Arc::new(Meta::new(db.clone()).field_keys(&provider).await.unwrap());
        let id = UserId::from_uuid(uuid::Uuid::now_v7());
        let now = knoggin_state::system_clock()();
        Users::new(db.clone(), fields.clone())
            .create(
                NewUser {
                    id,
                    issuer: ISSUER.into(),
                    subject: Sensitive::new("user_ann".into()),
                    email: Some(Sensitive::new("ann@example.com".into())),
                    email_verified: true,
                    name: None,
                },
                NewStore {
                    id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                    name: Sensitive::new("Personal".into()),
                },
                now,
            )
            .await
            .unwrap();
        Sessions::new(db, fields)
            .create(&SESSION, id, now, 86_400_000, None, None)
            .await
            .unwrap();
        id
    }

    /// The database opens as a router opens it, with the current state key alone; the
    /// person is found by their sign-in under the field key the master key file opens, and
    /// the session is gone. The other admin commands start again.
    async fn opens(&self, id: UserId) {
        let db: Arc<dyn StateDb> = Arc::new(
            PostgresDb::connect(&self.url, &self.state_set(), knoggin_state::system_clock())
                .await
                .unwrap(),
        );
        Meta::new(db.clone()).schema_opens().await.unwrap();
        let provider = LocalKeyProvider::new(self.master_set());
        let fields = Arc::new(Meta::new(db.clone()).field_keys(&provider).await.unwrap());
        let found = Users::new(db.clone(), fields.clone())
            .find(ISSUER, "user_ann")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.value.id, id);
        assert!(
            Sessions::new(db, fields)
                .get(&SESSION)
                .await
                .unwrap()
                .is_none()
        );
        // No container runs, so the wait ends at its first look.
        let o = self.admin(&["retire-before", "now", "--wait", "5"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert_eq!(
            o.json(),
            serde_json::json!({ "activeLeases": 0, "running": 0 })
        );
    }

    /// A rotation's first steps, as a run that stopped makes them: a new current key in the
    /// state key set file and a new field key beside the old one. Returns the database in
    /// re-seal mode and the two field keys.
    async fn start_rotation(&self) -> (Arc<dyn StateDb>, knoggin_state::FieldKeyRotation) {
        let mut set = self.state_set();
        set.rotate().unwrap();
        replace_key_set(&self.state, &set).unwrap();
        self.stopped_run().await
    }

    /// The steps a run makes with the key files as they are, up to the new field key: the
    /// database in re-seal mode, the rotation marker, the new field key beside the old one.
    /// Returns the database and the two field keys.
    async fn stopped_run(&self) -> (Arc<dyn StateDb>, knoggin_state::FieldKeyRotation) {
        let db: Arc<dyn StateDb> = Arc::new(
            PostgresDb::connect_resealing(
                &self.url,
                &self.state_set(),
                knoggin_state::system_clock(),
            )
            .await
            .unwrap(),
        );
        db.mark_rotation().await.unwrap();
        let provider = LocalKeyProvider::new(self.master_set());
        let field = Meta::new(db.clone())
            .replace_field_key(&provider)
            .await
            .unwrap();
        (db, field)
    }

    /// Connected as a router is with the state key file as it is now, and stays so when the
    /// file changes.
    async fn router(&self) -> PostgresDb {
        PostgresDb::connect(&self.url, &self.state_set(), knoggin_state::system_clock())
            .await
            .unwrap()
    }

    /// `--prepare` where the key files can be written, then the mount read-only again.
    fn prepare(&self) {
        self.read_only(false);
        let o = self.admin(&["rotate-master-key", "--prepare"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        self.read_only(true);
    }

    /// `--prepared` on the read-only mount, which finishes.
    fn prepared(&self) -> serde_json::Value {
        let o = self.admin(&["rotate-master-key", "--prepared"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        o.json()
    }
}

fn assert_refused(o: &Out, text: &str) {
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains(text), "{}", o.stderr);
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

const SCHEMA_MISSING: &str =
    "the schema record is missing: restore it from a backup before rotating";

const STATE_KEY_WRONG: &str = "does not open with the current state key; if a key rotation was \
     interrupted, run \"knoggin admin rotate-master-key\" again";

/// With key files it can write, one run replaces every key; on a read-only mount it refuses
/// and names both flags, and `--prepare` (where the files can be written) then `--prepared`
/// rotate with the files as they are. Until `--prepared` has run, the new state key keeps
/// the other commands out. The state key file keeps the replaced key, which no reader
/// accepts, and the command lists it as one to remove; where it could trim the file, it
/// lists none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn admin_rotate_master_key_on_postgres_and_on_read_only_key_files() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let id = s.fill().await;
    let (master_before, state_before) = (s.master_set(), s.state_set());

    let o = s.admin(&["rotate-master-key"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let r = o.json();
    assert_eq!(r["fieldKey"], "replaced");
    assert_eq!(r["stateKey"], "replaced");
    assert_eq!(r["sessionsEnded"], 1);
    assert_eq!(r["containersRetired"], true);
    assert_eq!(r["removableStateKeys"], serde_json::json!([]));
    let (master, state) = (s.master_set(), s.state_set());
    let replaced = state.current_kek_id();
    assert_eq!(r["kekId"], master.current_kek_id().as_str());
    assert_ne!(master.current_kek_id(), master_before.current_kek_id());
    assert_eq!(master.len(), 2);
    assert_ne!(state.current_kek_id(), state_before.current_kek_id());
    assert_eq!(state.len(), 1);
    assert_eq!((mode(&s.master), mode(&s.state)), (0o444, 0o444));
    s.opens(id).await;

    // A read-only mount: the rotation refuses and names both flags, and `--prepared` with
    // nothing new in the files refuses too. Neither changes anything.
    s.read_only(true);
    let o = s.admin(&["rotate-master-key"]);
    assert_refused(&o, "--prepare\"");
    assert_refused(&o, "--prepared\"");
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(&o, "--prepared: a key file does not hold its new key");
    assert_eq!(s.master_set().len(), 2);
    s.opens(id).await;

    s.read_only(false);
    let o = s.admin(&["rotate-master-key", "--prepare"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let p = o.json();
    s.read_only(true);
    let (master, state) = (s.master_set(), s.state_set());
    assert_eq!(p["masterKekId"], master.current_kek_id().as_str());
    assert_eq!(p["stateKeyId"], state.current_kek_id().as_str());
    assert_eq!((master.len(), state.len()), (3, 2));
    let o = s.admin(&["retire-before", "now"]);
    assert_refused(&o, STATE_KEY_WRONG);

    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let r = o.json();
    assert_eq!(r["removableStateKeys"], serde_json::json!([replaced]));
    assert_eq!(r["fieldKey"], "replaced");
    assert_eq!(r["kekId"], p["masterKekId"]);
    assert_eq!(r["sessionsEnded"], 0);
    let state = s.state_set();
    assert_eq!(state.len(), 2);
    assert_eq!(p["stateKeyId"], state.current_kek_id().as_str());
    s.opens(id).await;
    s.read_only(false);
    container.rm().await.unwrap();
}

/// A rotation that stopped part-way keeps the other admin commands out with a message that
/// names the command; `admin rotate-master-key` gets past that check and finishes it with
/// the keys the stopped run made. First stopped right after the new state key and field
/// key, then after the walk and the schema record, before the field key record forgot the
/// old field key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn an_interrupted_rotation_on_postgres_is_finished_by_running_the_command_again() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let id = s.fill().await;
    let finish = |sessions: u64| {
        let o = s.admin(&["rotate-master-key"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        let r = o.json();
        assert_eq!(r["fieldKey"], "replaced by an earlier run");
        assert_eq!(r["stateKey"], "replaced by an earlier run");
        assert_eq!(r["sessionsEnded"], sessions);
        r
    };

    let (_, field) = s.start_rotation().await;
    let made = s.state_set().current_kek_id();
    let o = s.admin(&["retire-before", "now"]);
    assert_refused(&o, STATE_KEY_WRONG);
    let r = finish(1);
    assert_eq!(r["kekId"], field.kek_id.as_str());
    let state = s.state_set();
    assert_eq!((state.len(), state.current_kek_id()), (1, made));
    s.opens(id).await;

    let (db, field) = s.start_rotation().await;
    let meta = Meta::new(db.clone());
    reseal::run(&*db, &field.old, &field.new).await.unwrap();
    meta.reseal_schema().await.unwrap();
    let o = s.admin(&["retire-before", "now"]);
    assert_refused(
        &o,
        "a key rotation did not finish: run \"knoggin admin rotate-master-key\" again",
    );
    finish(0);
    assert_eq!(s.state_set().len(), 1);
    s.opens(id).await;
    container.rm().await.unwrap();
}

/// Running `--prepare` twice before `--prepared` only adds keys, so `--prepared` rotates
/// from the state key the database is still under and everything opens. The state key file
/// keeps the keys before, and they open nothing: a record sealed with one of them is refused
/// by a router's reads and stops the next rotation's walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn preparing_twice_still_rotates_and_the_old_state_keys_open_nothing() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let id = s.fill().await;
    let clock = knoggin_state::system_clock;
    // Whoever keeps the first state key.
    let old = PostgresDb::connect(&url, &s.state_set(), clock())
        .await
        .unwrap();
    for _ in 0..2 {
        let o = s.admin(&["rotate-master-key", "--prepare"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    }
    let master = s.master_set();
    assert_eq!((master.len(), s.state_set().len()), (3, 3));

    s.read_only(true);
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let r = o.json();
    assert_eq!(r["fieldKey"], "replaced");
    assert_eq!(r["kekId"], master.current_kek_id().as_str());
    assert_eq!(r["sessionsEnded"], 1);
    assert_eq!(s.state_set().len(), 3);
    s.opens(id).await;

    old.write(vec![Write::put(
        Item::new("users", "planted", serde_json::json!({})),
        Cond::Any,
    )])
    .await
    .unwrap();
    let router = PostgresDb::connect(&url, &s.state_set(), clock())
        .await
        .unwrap();
    assert!(matches!(
        router.get("users", "planted").await,
        Err(StateError::Corrupt(_))
    ));
    s.read_only(false);
    let o = s.admin(&["rotate-master-key", "--prepare"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    s.read_only(true);
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(&o, "an item does not open");
    s.read_only(false);
    container.rm().await.unwrap();
}

/// A database as a router's first start leaves it rotates. Then whoever kept a state key
/// that a two-step rotation replaced (the read-only mount keeps it in the file) plants a
/// record with it and hides the schema record: `--prepared` and a plain rotation both refuse
/// and seal nothing again. With the schema record put back, the planted record still opens
/// under no key the rotation reads with; without it, the rotation finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn a_rotation_refuses_while_the_schema_record_is_missing() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    s.start().await;
    let o = s.admin(&["rotate-master-key"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    // The rollout record.
    assert_eq!(o.json()["itemsResealed"], 1);
    let id = s.fill().await;
    let kept = s.router().await;
    s.prepare();
    s.prepared();
    s.read_only(false);
    let router = s.router().await;
    kept.write(vec![
        Write::put(
            Item::new("users", "planted", serde_json::json!({})),
            Cond::Any,
        ),
        Write::delete("meta", "schema", Cond::Any),
    ])
    .await
    .unwrap();
    let person = format!("user#{id}");
    let versions = || async {
        let mut v = Vec::new();
        for (pk, sk) in [("meta", "field-key"), (person.as_str(), "-")] {
            v.push(router.get(pk, sk).await.unwrap().unwrap().version);
        }
        v
    };
    let before = versions().await;
    s.prepare();
    let sets = (s.master_set().len(), s.state_set().len());
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(&o, SCHEMA_MISSING);
    s.read_only(false);
    let o = s.admin(&["rotate-master-key"]);
    assert_refused(&o, SCHEMA_MISSING);
    assert_eq!((s.master_set().len(), s.state_set().len()), sets);
    assert_eq!(versions().await, before);

    router
        .write(vec![Write::put(
            Item::new("meta", "schema", serde_json::json!({ "version": 1 })),
            Cond::Any,
        )])
        .await
        .unwrap();
    s.read_only(true);
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(&o, "an item does not open");
    router
        .write(vec![Write::delete("users", "planted", Cond::Any)])
        .await
        .unwrap();
    let r = s.prepared();
    assert_eq!(r["fieldKey"], "replaced by an earlier run");
    s.opens(id).await;
    s.read_only(false);
    container.rm().await.unwrap();
}

/// `--prepare`, a `--prepared` that stopped after its walk and before it sealed the schema
/// record again, `--prepare` once more, then `--prepared`: the last run reads what the
/// stopped one sealed under the key it made, finishes, and everything opens under the
/// newest key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn a_prepared_run_that_stopped_is_finished_after_another_prepare() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let id = s.fill().await;
    s.prepare();
    s.read_only(false);
    let (db, field) = s.stopped_run().await;
    let walk = reseal::run(&*db, &field.old, &field.new).await.unwrap();
    assert_eq!(walk.sessions_ended, 1);
    let o = s.admin(&["retire-before", "now"]);
    assert_refused(&o, STATE_KEY_WRONG);
    s.prepare();
    assert_eq!(s.state_set().len(), 3);
    let r = s.prepared();
    assert_eq!(r["fieldKey"], "replaced by an earlier run");
    assert_eq!(r["kekId"], field.kek_id.as_str());
    s.opens(id).await;
    s.read_only(false);
    container.rm().await.unwrap();
}

/// A rotation marker forged with a state key that a rotation replaced names nothing: the
/// record planted with that key stops the next rotation, and once it is gone the rotation
/// finishes. A marker that names a state key the file no longer holds refuses with a
/// message that says to put the file back, and so does a file without the key the schema
/// record is under; with it back, the rotation finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn a_forged_rotation_marker_is_ignored_and_a_missing_key_refuses() {
    use knoggin_state::seal::{ITEM_KEY_INFO, item_key_id};

    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let id = s.fill().await;
    let leaked = s.state_set();
    let kept = s.router().await;
    s.prepare();
    s.prepared();
    let leaked_id = item_key_id(&leaked.derive_current(ITEM_KEY_INFO).unwrap());
    kept.write(vec![
        Write::put(
            Item::new("users", "planted", serde_json::json!({})),
            Cond::Any,
        ),
        Write::put(
            Item::new(
                "meta",
                "rotation",
                serde_json::json!({ "targets": [leaked_id] }),
            ),
            Cond::Any,
        ),
    ])
    .await
    .unwrap();
    s.prepare();
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(&o, "an item does not open");
    kept.write(vec![Write::delete("users", "planted", Cond::Any)])
        .await
        .unwrap();
    let r = s.prepared();
    assert_eq!(r["fieldKey"], "replaced by an earlier run");
    s.opens(id).await;

    // A run that stopped after it sealed the new field key under the key it made, then the
    // state key file from before that key.
    s.read_only(false);
    let before = std::fs::read(&s.state).unwrap();
    s.prepare();
    s.read_only(false);
    let after = std::fs::read(&s.state).unwrap();
    s.stopped_run().await;
    let put = |bytes: &[u8]| {
        std::fs::remove_file(&s.state).unwrap();
        std::fs::write(&s.state, bytes).unwrap();
    };
    put(&before);
    s.read_only(true);
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(
        &o,
        "missing from the state key file (state.postgres_doc_key_file): put the state keys \
         that run used back in it",
    );
    s.read_only(false);
    put(MasterKeySet::generate().unwrap().to_json().as_bytes());
    s.read_only(true);
    let o = s.admin(&["rotate-master-key", "--prepared"]);
    assert_refused(
        &o,
        "the schema record opens under no state key in the state key file \
         (state.postgres_doc_key_file): put the state keys the database is under in it",
    );
    s.read_only(false);
    put(&after);
    s.read_only(true);
    let r = s.prepared();
    assert_eq!(r["fieldKey"], "replaced by an earlier run");
    s.opens(id).await;
    s.read_only(false);
    container.rm().await.unwrap();
}

/// `admin retire-before now --wait`: an older container that keeps running fails the
/// command at its deadline, with the count in the text; once it is gone the command
/// passes, and with `--json` prints one document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn admin_retire_before_wait_exits_1_while_an_older_container_runs() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let containers = Containers::new(s.start().await);
    let id = uuid::Uuid::now_v7();
    let mut c = Container::starting(id, "0.1.0".into(), String::new(), 0, i64::MAX);
    c.state = ContainerState::Ready;
    containers.put(&c, Cond::Absent).await.unwrap();

    let config = s.config.to_str().unwrap();
    let o = tokio::task::block_in_place(|| {
        s.home.run(&[
            "--config",
            config,
            "admin",
            "retire-before",
            "now",
            "--wait",
            "2",
        ])
    });
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", o.stdout);
    assert_eq!(lines[0], "0 leases are still active.");
    let at = lines[1]
        .strip_prefix("1 containers started before ")
        .and_then(|rest| rest.strip_suffix(" are still running after 2 s"))
        .unwrap_or_else(|| panic!("{}", o.stdout));
    assert!(knoggin_core::Timestamp::parse_rfc3339(at).is_ok(), "{at}");

    let read = containers.get(id).await.unwrap().unwrap();
    let mut gone = read.value.clone();
    gone.state = ContainerState::Gone;
    containers.put(&gone, read.cond()).await.unwrap();
    let o = s.admin(&["retire-before", "now", "--wait", "2"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(
        o.json(),
        serde_json::json!({ "activeLeases": 0, "running": 0 })
    );
    container.rm().await.unwrap();
}

/// `admin retire-before clear` before any router has started, as the chart runs it on every
/// install: nothing to clear, exit 0, and the database is left as it was. It is not
/// migrated, and once migrated by a router that has not written its records yet, no field
/// key or schema record is made. A time still needs a router.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn retire_before_clear_before_any_router_has_nothing_to_clear() {
    let (container, url) = postgres().await;
    let s = Server::new(&url);
    let db = s.connect().await;
    let nothing = |o: &Out| {
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert_eq!(o.json(), serde_json::json!({ "nothingToClear": true }));
    };
    nothing(&s.admin(&["retire-before", "clear"]));
    assert!(!db.migrated().await.unwrap());

    db.migrate().await.unwrap();
    nothing(&s.admin(&["retire-before", "clear"]));
    for sk in ["rollout", "schema", "field-key"] {
        assert!(db.get("meta", sk).await.unwrap().is_none(), "{sk}");
    }
    let o = s.admin(&["retire-before", "now"]);
    assert_refused(&o, "no router has started against this database yet");

    let db = s.start().await;
    let o = s.admin(&["retire-before", "clear"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json(), serde_json::json!({ "activeLeases": 0 }));
    drop(db);
    container.rm().await.unwrap();
}
