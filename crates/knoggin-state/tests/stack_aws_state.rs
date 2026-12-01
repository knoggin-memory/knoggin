// SPDX-License-Identifier: AGPL-3.0-only
//! The state conformance suite against `DynamoDb` on a moto container, plus what only
//! DynamoDB shows: the stored attributes (the sealed document as binary, `expires_ms` and the
//! time-to-live `expires` in seconds rounded up), the read-side expiry check on an item that
//! DynamoDB still holds, that an item written or copied without the key does not open, and
//! that two routers opening an empty table share one state key; and a key rotation's walk
//! with the state key record, after which only the new key opens anything. No AWS account: dummy
//! credentials and moto's address are set here, on the client, and nowhere else.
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

use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_dynamodb::primitives::Blob;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, TimeToLiveSpecification,
};
use knoggin_crypto::testing::test_provider;
use knoggin_state::testing::{TestClock, conformance, walk_conformance};
use knoggin_state::{Cond, DynamoDb, Item, Meta, StateDb, StateError, Write, reseal};
use serde_json::{Value, json};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const TABLE: &str = "knoggin-state";

/// `<repository>@sha256:<digest>` from `tests/images.toml`.
fn pinned_image(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/images.toml");
    let file: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    file["images"][name].as_str().unwrap().to_owned()
}

#[allow(deprecated, reason = "the dated version the binary uses")]
fn behavior_version() -> BehaviorVersion {
    BehaviorVersion::v2026_11_17()
}

/// A client config for moto alone: its address, a region and dummy credentials.
fn moto_config(endpoint: &str) -> aws_sdk_dynamodb::config::Builder {
    aws_sdk_dynamodb::config::Builder::new()
        .behavior_version(behavior_version())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("testing", "testing", None, None, "moto"))
        .endpoint_url(endpoint)
}

/// A moto container with the table as the AWS module (`knoggin-memory/terraform-aws-knoggin`) makes it: on demand, `pk` and `sk`,
/// time-to-live on `expires`.
struct Moto {
    container: ContainerAsync<GenericImage>,
    endpoint: String,
    raw: aws_sdk_dynamodb::Client,
}

impl Moto {
    async fn start() -> Self {
        let image = pinned_image("moto");
        // testcontainers joins name and tag with `:`, which turns this back into `<repo>@sha256:<hex>`.
        let (name, digest) = image.rsplit_once(':').unwrap();
        // moto's server answers each request on its own thread and checks a condition
        // apart from the write it guards; DynamoDB applies each write to an item at once.
        // One request at a time gives moto that atomicity; the writers still race.
        let container = GenericImage::new(name, digest)
            .with_exposed_port(5000.tcp())
            .with_wait_for(WaitFor::message_on_stderr("Running on"))
            .with_entrypoint("python")
            .with_cmd([
                "-c",
                "import moto.server as m; r = m.run_simple; \
                 m.run_simple = lambda *a, **k: r(*a, **{**k, 'threaded': False}); \
                 m.main(['-H', '0.0.0.0'])",
            ])
            .start()
            .await
            .unwrap();
        let port = container.get_host_port_ipv4(5000).await.unwrap();
        let endpoint = format!("http://127.0.0.1:{port}");
        let raw = aws_sdk_dynamodb::Client::from_conf(moto_config(&endpoint).build());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let made = raw
                .create_table()
                .table_name(TABLE)
                .billing_mode(BillingMode::PayPerRequest)
                .attribute_definitions(attr("pk"))
                .attribute_definitions(attr("sk"))
                .key_schema(key("pk", KeyType::Hash))
                .key_schema(key("sk", KeyType::Range))
                .send()
                .await;
            match made {
                Ok(_) => break,
                Err(e) if Instant::now() < deadline => {
                    eprintln!("waiting for moto: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => panic!("moto did not start: {e:?}"),
            }
        }
        raw.update_time_to_live()
            .table_name(TABLE)
            .time_to_live_specification(
                TimeToLiveSpecification::builder()
                    .attribute_name("expires")
                    .enabled(true)
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();
        Self {
            container,
            endpoint,
            raw,
        }
    }

    /// The table as a router opens it (`create`) or another role does.
    async fn open(&self, clock: &TestClock, create: bool) -> Result<DynamoDb, StateError> {
        DynamoDb::open(
            moto_config(&self.endpoint),
            TABLE,
            clock.clock(),
            &test_provider(),
            create,
        )
        .await
    }

    /// Writes an item past Knoggin, as whoever can write the table can.
    async fn raw_put(&self, item: std::collections::HashMap<String, AttributeValue>) {
        self.raw
            .put_item()
            .table_name(TABLE)
            .set_item(Some(item))
            .send()
            .await
            .unwrap();
    }

    /// The table in a key rotation's re-seal mode.
    async fn resealing(&self, clock: &TestClock) -> DynamoDb {
        DynamoDb::open_resealing(
            moto_config(&self.endpoint),
            TABLE,
            clock.clock(),
            &test_provider(),
        )
        .await
        .unwrap()
    }

    async fn stop(self) {
        self.container.rm().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn conformance_on_dynamodb() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let db = Arc::new(moto.open(&clock, true).await.unwrap());
    conformance(db.clone(), &clock).await;

    // DynamoDB removes expired items late: one it still holds is gone for every read.
    let now = clock.now();
    db.write(vec![Write::put(
        Item::new("late", "a", json!({})).expiring(Some(now + 10)),
        Cond::Absent,
    )])
    .await
    .unwrap();
    clock.advance(10);
    assert!(raw_item(&moto.raw, "late", "a").await.is_some());
    assert!(db.get("late", "a").await.unwrap().is_none());
    assert!(db.query("late", "", 10, None).await.unwrap().is_empty());

    // Another role opens the same table with the same key, and never makes one.
    let lifecycle = moto.open(&clock, false).await.unwrap();
    assert!(lifecycle.get("meta", "schema").await.unwrap().is_some());

    moto.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn the_doc_attribute_is_binary() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let db = moto.open(&clock, true).await.unwrap();
    // What is stored: the sealed document as binary, `expires_ms` and `expires` (seconds,
    // rounded up), and nothing else.
    let now = clock.now();
    let doc = json!({ "s": "marker Grüße", "n": [1, null] });
    db.write(vec![Write::put(
        Item::new("attrs", "-", doc.clone()).expiring(Some(now + 1_500)),
        Cond::Absent,
    )])
    .await
    .unwrap();
    let stored = raw_item(&moto.raw, "attrs", "-").await.unwrap();
    let mut names: Vec<&str> = stored.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["doc", "expires", "expires_ms", "pk", "sk", "version"]
    );
    let sealed = stored["doc"].as_b().unwrap().as_ref();
    assert_eq!(sealed[0], 1, "the format byte");
    assert!(!sealed.windows(6).any(|w| w == b"marker"));
    assert!(serde_json::from_slice::<Value>(sealed).is_err());
    assert_eq!(db.get("attrs", "-").await.unwrap().unwrap().doc, doc);
    assert_eq!(
        stored["expires_ms"].as_n().unwrap(),
        &(now + 1_500).to_string()
    );
    assert_eq!(
        stored["expires"].as_n().unwrap(),
        &(now / 1000 + 2).to_string()
    );
    assert_eq!(stored["version"].as_n().unwrap(), "1");
    // A put without an expiry removes both expiry attributes.
    db.write(vec![Write::put(
        Item::new("attrs", "-", doc),
        Cond::Version(1),
    )])
    .await
    .unwrap();
    let stored = raw_item(&moto.raw, "attrs", "-").await.unwrap();
    assert!(!stored.contains_key("expires_ms") && !stored.contains_key("expires"));
    assert_eq!(stored["version"].as_n().unwrap(), "2");
    // The state key record is the one unsealed item, and no read returns it.
    let record = raw_item(&moto.raw, "state-key", "-").await.unwrap();
    assert!(record["wrapped"].as_b().is_ok());
    assert!(record["kek_id"].as_s().is_ok());
    assert!(db.get("state-key", "-").await.unwrap().is_none());
    moto.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn a_forged_session_does_not_open() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let db = moto.open(&clock, true).await.unwrap();
    let session = |doc: AttributeValue| {
        std::collections::HashMap::from([
            ("pk".to_owned(), AttributeValue::S("session#forged".into())),
            ("sk".to_owned(), AttributeValue::S("-".into())),
            ("version".to_owned(), AttributeValue::N("1".into())),
            ("doc".to_owned(), doc),
        ])
    };
    let forged = json!({ "user_id": "018bcfe5-6800-7000-8000-000000000001",
                         "created_ms": clock.now(), "last_seen_ms": clock.now() });
    // The document as JSON text, as it was stored before items were sealed.
    moto.raw_put(session(AttributeValue::S(forged.to_string())))
        .await;
    assert!(matches!(
        db.get("session#forged", "-").await,
        Err(StateError::Corrupt(_))
    ));
    // As binary in the sealed layout, but without the key.
    let mut bytes = vec![1];
    bytes.extend_from_slice(&[0; 12]);
    bytes.extend_from_slice(forged.to_string().as_bytes());
    bytes.extend_from_slice(&[0; 16]);
    moto.raw_put(session(AttributeValue::B(Blob::new(bytes))))
        .await;
    assert!(matches!(
        db.get("session#forged", "-").await,
        Err(StateError::Corrupt("an item does not open"))
    ));
    moto.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn an_item_copied_to_another_key_does_not_open() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let db = moto.open(&clock, true).await.unwrap();
    db.write(vec![Write::put(
        Item::new("user#a", "-", json!({ "issuer": "https://issuer.test" })),
        Cond::Absent,
    )])
    .await
    .unwrap();
    let mut copy = raw_item(&moto.raw, "user#a", "-").await.unwrap();
    copy.insert("pk".to_owned(), AttributeValue::S("user#b".into()));
    moto.raw_put(copy.clone()).await;
    assert!(matches!(
        db.get("user#b", "-").await,
        Err(StateError::Corrupt("an item does not open"))
    ));
    // One such item fails the whole query; it is never skipped.
    assert!(matches!(
        db.query("user#b", "", 10, None).await,
        Err(StateError::Corrupt("an item does not open"))
    ));
    // Nor does the same item given a later expiry.
    let mut extended = raw_item(&moto.raw, "user#a", "-").await.unwrap();
    extended.insert(
        "expires_ms".to_owned(),
        AttributeValue::N((clock.now() + 1_000_000).to_string()),
    );
    moto.raw_put(extended).await;
    assert!(matches!(
        db.get("user#a", "-").await,
        Err(StateError::Corrupt("an item does not open"))
    ));
    moto.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn two_routers_opening_an_empty_table_share_one_state_key() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let (a, b) = tokio::join!(moto.open(&clock, true), moto.open(&clock, true));
    let (a, b) = (a.unwrap(), b.unwrap());
    a.write(vec![Write::put(
        Item::new("shared", "-", json!({ "n": 1 })),
        Cond::Absent,
    )])
    .await
    .unwrap();
    assert_eq!(
        b.get("shared", "-").await.unwrap().unwrap().doc,
        json!({ "n": 1 })
    );
    // Over existing data, a missing record is refused, never replaced by a new key.
    moto.raw
        .delete_item()
        .table_name(TABLE)
        .key("pk", AttributeValue::S("state-key".into()))
        .key("sk", AttributeValue::S("-".into()))
        .send()
        .await
        .unwrap();
    a.write(vec![Write::put(
        Item::new("meta", "schema", json!({ "version": 1 })),
        Cond::Any,
    )])
    .await
    .unwrap();
    assert!(matches!(
        moto.open(&clock, true).await,
        Err(StateError::StateKeyMissing)
    ));
    assert!(raw_item(&moto.raw, "state-key", "-").await.is_none());
    moto.stop().await;
}

fn attr(name: &str) -> AttributeDefinition {
    AttributeDefinition::builder()
        .attribute_name(name)
        .attribute_type(ScalarAttributeType::S)
        .build()
        .unwrap()
}

fn key(name: &str, kind: KeyType) -> KeySchemaElement {
    KeySchemaElement::builder()
        .attribute_name(name)
        .key_type(kind)
        .build()
        .unwrap()
}

async fn raw_item(
    raw: &aws_sdk_dynamodb::Client,
    pk: &str,
    sk: &str,
) -> Option<std::collections::HashMap<String, AttributeValue>> {
    raw.get_item()
        .table_name(TABLE)
        .key("pk", AttributeValue::S(pk.into()))
        .key("sk", AttributeValue::S(sk.into()))
        .consistent_read(true)
        .send()
        .await
        .unwrap()
        .item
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
async fn the_walk_on_dynamodb() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let fill: Arc<dyn StateDb> = Arc::new(moto.open(&clock, true).await.unwrap());
    // Re-seal mode chooses its keys by the schema record: write it first.
    Meta::new(fill.clone()).check_schema().await.unwrap();
    // The rotation's new state key: the record keeps the one before. A second call, as a
    // run that stopped after this step makes, changes nothing.
    moto.resealing(&clock)
        .await
        .replace_state_key(&test_provider())
        .await
        .unwrap();
    let record = raw_item(&moto.raw, "state-key", "-").await.unwrap();
    assert!(record.contains_key("wrapped_prev") && record.contains_key("kek_id_prev"));
    assert_ne!(record["wrapped"], record["wrapped_prev"]);
    moto.resealing(&clock)
        .await
        .replace_state_key(&test_provider())
        .await
        .unwrap();
    assert_eq!(raw_item(&moto.raw, "state-key", "-").await.unwrap(), record);
    let walk = Arc::new(moto.resealing(&clock).await);
    walk_conformance(fill.clone(), walk.clone(), &clock).await;
    // after_the_walk_everything_opens_under_the_new_keys_only: with the new key alone every
    // item opens but the two the rotation writes last; with the old key alone, only those.
    let new = moto.open(&clock, false).await.unwrap();
    let items = all_keys(&*walk).await;
    assert!(items.len() > 10, "{items:?}");
    for (pk, sk) in &items {
        assert_eq!(new.get(pk, sk).await.is_ok(), !last(pk, sk), "{pk} {sk}");
        assert_eq!(fill.get(pk, sk).await.is_ok(), last(pk, sk), "{pk} {sk}");
    }
    // The end of the rotation drops the previous key: re-seal mode reads with one key, so
    // the schema record, still under the old one here, opens under no key the record holds
    // and re-seal mode refuses, naming the record.
    walk.drop_previous_state_key().await.unwrap();
    let record = raw_item(&moto.raw, "state-key", "-").await.unwrap();
    assert!(!record.contains_key("wrapped_prev") && !record.contains_key("kek_id_prev"));
    let r = DynamoDb::open_resealing(
        moto_config(&moto.endpoint),
        TABLE,
        clock.clock(),
        &test_provider(),
    )
    .await
    .err();
    assert!(
        matches!(
            r,
            Some(StateError::SchemaKeyMissing("the table's state-key item"))
        ),
        "{r:?}"
    );
    moto.stop().await;
}

/// The router's start check (`Meta::schema_opens`) refuses from the moment the state key
/// is replaced until the rotation's last step; a record sealed with a replaced key stops
/// the next rotation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn a_router_refuses_to_start_on_an_unfinished_rotation() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let old: Arc<dyn StateDb> = Arc::new(moto.open(&clock, true).await.unwrap());
    let meta = Meta::new(old.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    let router = || async {
        let db: Arc<dyn StateDb> = Arc::new(moto.open(&clock, true).await.unwrap());
        Meta::new(db).schema_opens().await
    };
    let rotation = moto.resealing(&clock).await;
    rotation.replace_state_key(&test_provider()).await.unwrap();
    assert!(matches!(router().await, Err(StateError::Corrupt(_))));
    let walk: Arc<dyn StateDb> = Arc::new(moto.resealing(&clock).await);
    let meta = Meta::new(walk.clone());
    let field = meta.replace_field_key(&test_provider()).await.unwrap();
    reseal::run(&*walk, &field.old, &field.new).await.unwrap();
    meta.reseal_schema().await.unwrap();
    assert!(matches!(
        router().await,
        Err(StateError::RotationUnfinished)
    ));
    rotation.drop_previous_state_key().await.unwrap();
    assert!(matches!(
        router().await,
        Err(StateError::RotationUnfinished)
    ));
    meta.end_field_key_rotation().await.unwrap();
    router().await.unwrap();

    // an_item_sealed_with_a_replaced_key_is_refused_by_the_next_rotation: whoever kept the
    // old key writes a record with it; the next rotation's dry pass stops at it.
    old.write(vec![Write::put(
        Item::new("users", "planted", json!({})),
        Cond::Any,
    )])
    .await
    .unwrap();
    moto.resealing(&clock)
        .await
        .replace_state_key(&test_provider())
        .await
        .unwrap();
    let walk: Arc<dyn StateDb> = Arc::new(moto.resealing(&clock).await);
    let field = Meta::new(walk.clone())
        .replace_field_key(&test_provider())
        .await
        .unwrap();
    let r = reseal::run(&*walk, &field.old, &field.new).await;
    assert!(matches!(r, Err(StateError::Corrupt(_))), "{r:?}");
    moto.stop().await;
}

/// Re-seal mode never reads with every key the state key record holds. On a table with
/// nothing but that record it reads with the state key alone; on one that holds data but no
/// live schema record (deleted, or given an expiry that has passed) it refuses, so a record
/// planted with the previous key cannot be passed off as one to seal again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs docker"]
async fn reseal_mode_refuses_a_table_without_its_schema_record() {
    let moto = Moto::start().await;
    let clock = TestClock::new();
    let old: Arc<dyn StateDb> = Arc::new(moto.open(&clock, true).await.unwrap());
    // The state key record alone: the state key alone, also after a new one replaced it.
    moto.resealing(&clock)
        .await
        .replace_state_key(&test_provider())
        .await
        .unwrap();
    let empty = moto.resealing(&clock).await;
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
    // The schema record under the previous key, a record planted with it, and the schema
    // record hidden: refused, whether it is gone or expired.
    let meta = Meta::new(old.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    old.write(vec![Write::put(
        Item::new("users", "planted", json!({})),
        Cond::Any,
    )])
    .await
    .unwrap();
    let schema = raw_item(&moto.raw, "meta", "schema").await.unwrap();
    moto.raw
        .delete_item()
        .table_name(TABLE)
        .key("pk", AttributeValue::S("meta".into()))
        .key("sk", AttributeValue::S("schema".into()))
        .send()
        .await
        .unwrap();
    let provider = test_provider();
    let open =
        || DynamoDb::open_resealing(moto_config(&moto.endpoint), TABLE, clock.clock(), &provider);
    assert!(matches!(open().await, Err(StateError::SchemaMissing)));
    let mut expired = schema.clone();
    expired.insert(
        "expires_ms".into(),
        AttributeValue::N(clock.now().to_string()),
    );
    moto.raw_put(expired).await;
    assert!(matches!(open().await, Err(StateError::SchemaMissing)));
    // Put back as it was: both keys read again, as the schema record is under the previous
    // one, the one the table is still under.
    moto.raw_put(schema).await;
    let walk = open().await.unwrap();
    assert!(walk.get("users", "planted").await.unwrap().is_some());
    moto.stop().await;
}
