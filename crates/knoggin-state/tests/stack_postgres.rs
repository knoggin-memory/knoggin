// SPDX-License-Identifier: AGPL-3.0-only
//! The state conformance suite against `PostgresDb` on a real Postgres container, plus what
//! only Postgres has: sealed rows, a row moved to another key or given another expiry,
//! expired-row housekeeping, writes that name the same items in opposite orders, and the
//! row-level policy that keeps a login other than the owner from deleting `meta` rows. And a
//! key rotation's walk with the state key set: after it, only the new key opens anything.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use knoggin_crypto::MasterKeySet;
use knoggin_crypto::testing::{test_key_set, test_provider};
use knoggin_state::testing::{TestClock, conformance, walk_conformance};
use knoggin_state::{Cond, Item, Meta, PostgresDb, StateDb, StateError, Write, reseal};
use serde_json::{Value, json};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

/// `<repository>@sha256:<digest>` from `tests/images.toml`.
fn pinned_image(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/images.toml");
    let file: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    file["images"][name].as_str().unwrap().to_owned()
}

/// A Postgres container, its superuser's URL, and the router's `PostgresDb` over it with the
/// migration applied.
async fn postgres(
    clock: &TestClock,
) -> (
    testcontainers::ContainerAsync<GenericImage>,
    String,
    Arc<PostgresDb>,
) {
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
    // The server restarts once after its init scripts; wait until it takes connections.
    let deadline = Instant::now() + Duration::from_secs(60);
    let db = loop {
        match PostgresDb::connect(&url, &test_key_set(), clock.clock()).await {
            Ok(db) => break Arc::new(db),
            Err(e) if Instant::now() < deadline => {
                eprintln!("waiting for postgres: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => panic!("postgres did not start: {e}"),
        }
    };
    db.migrate().await.unwrap();
    db.migrate().await.unwrap(); // a second router start finds it applied
    (container, url, db)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn conformance_on_postgres() {
    let clock = TestClock::new();
    let (container, url, db) = postgres(&clock).await;
    conformance(db.clone(), &clock).await;

    let raw = sqlx::PgPool::connect(&url).await.unwrap();

    // Every document is sealed: none parses as JSON and none shows a field name.
    let docs: Vec<(String, String, Vec<u8>)> =
        sqlx::query_as("SELECT pk, sk, doc FROM knoggin_state")
            .fetch_all(&raw)
            .await
            .unwrap();
    assert!(docs.len() > 50, "{} rows", docs.len());
    for (pk, sk, doc) in &docs {
        assert!(serde_json::from_slice::<Value>(doc).is_err(), "{pk} {sk}");
        assert!(!doc.windows(9).any(|w| w == b"\"user_id\""), "{pk} {sk}");
    }

    // Housekeeping deletes exactly the expired rows.
    let now = clock.now();
    db.write(vec![
        Write::put(
            Item::new("hk", "old", json!({})).expiring(Some(now + 5)),
            Cond::Absent,
        ),
        Write::put(
            Item::new("hk", "new", json!({})).expiring(Some(now + 50)),
            Cond::Absent,
        ),
    ])
    .await
    .unwrap();
    clock.advance(5);
    assert!(db.delete_expired().await.unwrap() >= 1);
    let (expired,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM knoggin_state WHERE expires_ms <= $1")
            .bind(clock.now())
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(expired, 0);
    assert!(db.get("hk", "new").await.unwrap().is_some());

    // Writes that name the same items in opposite orders lock them in one order: no deadlock.
    let tasks: Vec<_> = (0..20)
        .map(|n| {
            let db = db.clone();
            tokio::spawn(async move {
                let mut writes = vec![
                    Write::put(Item::new("dl", "a", json!({ "n": n })), Cond::Any),
                    Write::put(Item::new("dl", "b", json!({ "n": n })), Cond::Any),
                    Write::put(Item::new("dl", "c", json!({ "n": n })), Cond::Any),
                ];
                if n % 2 == 1 {
                    writes.reverse();
                }
                db.write(writes).await
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert_eq!(db.get("dl", "a").await.unwrap().unwrap().version, 20);

    raw.close().await;
    container.rm().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn a_row_moved_or_extended_does_not_open() {
    let clock = TestClock::new();
    let (container, url, db) = postgres(&clock).await;
    let now = clock.now();
    db.write(vec![
        Write::put(
            Item::new("meta", "schema", json!({ "version": 1 })),
            Cond::Absent,
        ),
        Write::put(
            Item::new("session#a", "-", json!({ "user_id": "u" })).expiring(Some(now + 1_000)),
            Cond::Absent,
        ),
    ])
    .await
    .unwrap();
    let raw = sqlx::PgPool::connect(&url).await.unwrap();

    // A sealed document copied to another row does not open there, and the read fails.
    sqlx::query(
        "INSERT INTO knoggin_state (pk, sk, version, doc) \
         SELECT 'moved', '-', 1, doc FROM knoggin_state WHERE pk = 'meta' AND sk = 'schema'",
    )
    .execute(&raw)
    .await
    .unwrap();
    assert!(db.get("meta", "schema").await.unwrap().is_some());
    assert!(matches!(
        db.get("moved", "-").await,
        Err(StateError::Corrupt("an item does not open"))
    ));
    assert!(matches!(
        db.query("moved", "", 10, None).await,
        Err(StateError::Corrupt("an item does not open"))
    ));

    // A session whose expiry was pushed out, or removed, does not open either.
    for (expiry, statement) in [
        (
            "later",
            "UPDATE knoggin_state SET expires_ms = expires_ms + 86400000 WHERE pk = 'session#a'",
        ),
        (
            "none",
            "UPDATE knoggin_state SET expires_ms = NULL WHERE pk = 'session#a'",
        ),
    ] {
        sqlx::query(statement).execute(&raw).await.unwrap();
        assert!(
            matches!(
                db.get("session#a", "-").await,
                Err(StateError::Corrupt("an item does not open"))
            ),
            "{expiry}"
        );
        sqlx::query("UPDATE knoggin_state SET expires_ms = $1 WHERE pk = 'session#a'")
            .bind(now + 1_000)
            .execute(&raw)
            .await
            .unwrap();
        assert!(db.get("session#a", "-").await.unwrap().is_some());
    }
    raw.close().await;
    container.rm().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn the_lifecycle_login_cannot_delete_meta() {
    let clock = TestClock::new();
    let (container, url, db) = postgres(&clock).await;
    db.write(vec![
        Write::put(
            Item::new("meta", "schema", json!({ "version": 1 })),
            Cond::Absent,
        ),
        Write::put(Item::new("user#a", "-", json!({})), Cond::Absent),
    ])
    .await
    .unwrap();
    // The lifecycle login as `deploy/docker/db-init.sh` makes it: SELECT and DELETE only.
    let raw = sqlx::PgPool::connect(&url).await.unwrap();
    for statement in [
        "CREATE ROLE lifecycle LOGIN PASSWORD 'lifecycle-test'",
        "GRANT SELECT, DELETE ON knoggin_state TO lifecycle",
    ] {
        sqlx::query(statement).execute(&raw).await.unwrap();
    }
    let lifecycle_url = url.replace("postgres:knoggin-test@", "lifecycle:lifecycle-test@");
    let lifecycle = PostgresDb::connect(&lifecycle_url, &test_key_set(), clock.clock())
        .await
        .unwrap();
    // It reads every row.
    assert!(lifecycle.get("meta", "schema").await.unwrap().is_some());
    assert!(lifecycle.get("user#a", "-").await.unwrap().is_some());
    // Its delete of a `meta` row removes nothing; outside `meta` it deletes.
    lifecycle
        .write(vec![
            Write::delete("meta", "schema", Cond::Any),
            Write::delete("user#a", "-", Cond::Any),
        ])
        .await
        .unwrap();
    assert!(db.get("meta", "schema").await.unwrap().is_some());
    assert!(db.get("user#a", "-").await.unwrap().is_none());
    let lc_raw = sqlx::PgPool::connect(&lifecycle_url).await.unwrap();
    let done = sqlx::query("DELETE FROM knoggin_state WHERE pk = 'meta'")
        .execute(&lc_raw)
        .await
        .unwrap();
    assert_eq!(done.rows_affected(), 0);
    // And it cannot write at all.
    assert!(
        sqlx::query("UPDATE knoggin_state SET version = version + 1")
            .execute(&lc_raw)
            .await
            .is_err()
    );
    lc_raw.close().await;
    raw.close().await;
    container.rm().await.unwrap();
}

fn copy(set: &MasterKeySet) -> MasterKeySet {
    MasterKeySet::from_json(set.to_json().as_bytes()).unwrap()
}

/// The state key set with one more key, which becomes the current one.
fn plus_one(set: &MasterKeySet) -> MasterKeySet {
    let mut next = copy(set);
    next.rotate().unwrap();
    next
}

/// `set` with only its current key.
fn only_current(set: &MasterKeySet) -> MasterKeySet {
    let mut next = copy(set);
    next.keep_only_current();
    next
}

/// Every item's key, read in re-seal mode.
async fn all_keys(db: &dyn StateDb) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    loop {
        let after = out.last().cloned();
        let page = db
            .scan(after.as_ref().map(|(p, s)| (p.as_str(), s.as_str())), 100)
            .await
            .unwrap();
        let done = page.len() < 100;
        out.extend(page.into_iter().map(|i| (i.pk, i.sk)));
        if done {
            return out;
        }
    }
}

/// The two records a rotation writes last.
fn last(pk: &str, sk: &str) -> bool {
    pk == "meta" && (sk == "schema" || sk == "field-key")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn the_walk_on_postgres() {
    let clock = TestClock::new();
    let (container, url, fill) = postgres(&clock).await;
    // Re-seal mode chooses its keys by the schema record: write it first.
    Meta::new(fill.clone()).check_schema().await.unwrap();
    let keys = plus_one(&test_key_set());
    let walk = PostgresDb::connect_resealing(&url, &keys, clock.clock())
        .await
        .unwrap();
    let walk: Arc<dyn StateDb> = Arc::new(walk);
    walk_conformance(fill.clone(), walk.clone(), &clock).await;
    // after_the_walk_everything_opens_under_the_new_keys_only: with the new key alone every
    // item opens but the two the rotation writes last; with the old key alone, only those.
    let new = PostgresDb::connect(&url, &only_current(&keys), clock.clock())
        .await
        .unwrap();
    let items = all_keys(&*walk).await;
    assert!(items.len() > 10, "{items:?}");
    for (pk, sk) in &items {
        assert_eq!(new.get(pk, sk).await.is_ok(), !last(pk, sk), "{pk} {sk}");
        assert_eq!(fill.get(pk, sk).await.is_ok(), last(pk, sk), "{pk} {sk}");
    }
    container.rm().await.unwrap();
}

/// A rotation by its steps, as `admin rotate-master-key` runs them, from the state key set
/// `from` to `to` (which holds `from`'s keys and a new current one).
async fn rotate(url: &str, to: &MasterKeySet, clock: &TestClock) -> Result<(), StateError> {
    let db: Arc<dyn StateDb> =
        Arc::new(PostgresDb::connect_resealing(url, to, clock.clock()).await?);
    let meta = Meta::new(db.clone());
    db.mark_rotation().await?;
    let field = meta.replace_field_key(&test_provider()).await?;
    reseal::run(&*db, &field.old, &field.new).await?;
    meta.reseal_schema().await?;
    meta.end_field_key_rotation().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn an_item_sealed_with_a_replaced_key_is_refused_by_the_next_rotation() {
    let clock = TestClock::new();
    let (container, url, old) = postgres(&clock).await;
    let meta = Meta::new(old.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    let first = plus_one(&test_key_set());
    rotate(&url, &first, &clock).await.unwrap();
    // The end of that rotation keeps only the new key. Whoever kept the old one writes a
    // record with it.
    let kept = only_current(&first);
    old.write(vec![Write::put(
        Item::new("users", "planted", json!({})),
        Cond::Any,
    )])
    .await
    .unwrap();
    // Where the end of that rotation could not trim the set, re-seal mode still reads with
    // the new key and the one the schema record is under, never with the older one.
    let untrimmed = PostgresDb::connect_resealing(&url, &plus_one(&first), clock.clock())
        .await
        .unwrap();
    assert!(matches!(
        untrimmed.get("users", "planted").await,
        Err(StateError::Corrupt(_))
    ));
    assert!(untrimmed.get("meta", "schema").await.unwrap().is_some());
    // The next rotation reads with the kept key and its own new one: the planted record
    // opens under neither, and the dry pass stops the walk.
    let r = rotate(&url, &plus_one(&kept), &clock).await;
    assert!(matches!(r, Err(StateError::Corrupt(_))), "{r:?}");
    container.rm().await.unwrap();
}

/// The router's start check (`Meta::schema_opens`) refuses from the moment the state key
/// is replaced until the rotation's last step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn a_router_refuses_to_start_on_an_unfinished_rotation() {
    let clock = TestClock::new();
    let (container, url, old) = postgres(&clock).await;
    let meta = Meta::new(old.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    let keys = plus_one(&test_key_set());
    let router = |set: MasterKeySet| {
        let url = url.clone();
        let clock = clock.clone();
        async move {
            let db: Arc<dyn StateDb> = Arc::new(
                PostgresDb::connect(&url, &set, clock.clock())
                    .await
                    .unwrap(),
            );
            Meta::new(db).schema_opens().await
        }
    };
    let walk: Arc<dyn StateDb> = Arc::new(
        PostgresDb::connect_resealing(&url, &keys, clock.clock())
            .await
            .unwrap(),
    );
    let meta = Meta::new(walk.clone());
    // The new state key is in the file: the schema record does not open with it.
    assert!(matches!(
        router(only_current(&keys)).await,
        Err(StateError::Corrupt(_))
    ));
    let field = meta.replace_field_key(&test_provider()).await.unwrap();
    // With the old key the schema record opens, but the field key record does not.
    assert!(matches!(
        router(test_key_set()).await,
        Err(StateError::Corrupt(_))
    ));
    reseal::run(&*walk, &field.old, &field.new).await.unwrap();
    meta.reseal_schema().await.unwrap();
    assert!(matches!(
        router(only_current(&keys)).await,
        Err(StateError::RotationUnfinished)
    ));
    meta.end_field_key_rotation().await.unwrap();
    router(only_current(&keys)).await.unwrap();
    container.rm().await.unwrap();
}

/// Re-seal mode never reads with every key of the set. On an empty table it reads with the
/// current key alone; on a table that holds rows but no live schema record (deleted, or
/// given an expiry that has passed) it refuses, so a record planted with a key that a
/// rotation replaced cannot be passed off as one to seal again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn reseal_mode_refuses_a_table_without_its_schema_record() {
    let clock = TestClock::new();
    let (container, url, old) = postgres(&clock).await;
    let first = plus_one(&test_key_set());
    let empty = PostgresDb::connect_resealing(&url, &first, clock.clock())
        .await
        .unwrap();
    old.write(vec![Write::put(
        Item::new("users", "early", json!({})),
        Cond::Any,
    )])
    .await
    .unwrap();
    assert!(matches!(
        empty.get("users", "early").await,
        Err(StateError::Corrupt(_))
    ));
    old.write(vec![Write::delete("users", "early", Cond::Any)])
        .await
        .unwrap();

    let meta = Meta::new(old.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    rotate(&url, &first, &clock).await.unwrap();
    // Whoever kept the replaced key plants a record with it, and hides the schema record.
    old.write(vec![
        Write::put(Item::new("users", "planted", json!({})), Cond::Any),
        Write::delete("meta", "schema", Cond::Any),
    ])
    .await
    .unwrap();
    let untrimmed = plus_one(&plus_one(&first));
    let refused = |r: Result<PostgresDb, StateError>| {
        assert!(matches!(r, Err(StateError::SchemaMissing)), "{r:?}");
    };
    refused(PostgresDb::connect_resealing(&url, &untrimmed, clock.clock()).await);
    let router = PostgresDb::connect(&url, &only_current(&first), clock.clock())
        .await
        .unwrap();
    router
        .write(vec![Write::put(
            Item::new("meta", "schema", json!({ "version": 1 })).expiring(Some(clock.now())),
            Cond::Any,
        )])
        .await
        .unwrap();
    refused(PostgresDb::connect_resealing(&url, &untrimmed, clock.clock()).await);
    // Put back from a backup: re-seal mode reads again, never with the replaced key.
    router
        .write(vec![Write::put(
            Item::new("meta", "schema", json!({ "version": 1 })),
            Cond::Any,
        )])
        .await
        .unwrap();
    let walk = PostgresDb::connect_resealing(&url, &untrimmed, clock.clock())
        .await
        .unwrap();
    assert!(walk.get("meta", "schema").await.unwrap().is_some());
    assert!(matches!(
        walk.get("users", "planted").await,
        Err(StateError::Corrupt(_))
    ));
    container.rm().await.unwrap();
}
