// SPDX-License-Identifier: AGPL-3.0-only
//! The binary's AWS wiring against a moto container: `knoggin admin selftest` with
//! `state.backend = "dynamodb"` and `keys.provider = "kms"` opens the table with the state key
//! a router made, reads and writes it (the schema record, sealed) and makes and unwraps a data
//! key; `knoggin admin rotate-master-key` replaces the state key and the field key there. The
//! child process finds moto through `AWS_ENDPOINT_URL` alone, with dummy keys, no shared
//! config or credentials file and no instance metadata. An admin command never makes a state
//! key: on a table without one it stops, and `retire-before clear` finds nothing to clear.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::Home;
use testcontainers::GenericImage;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;

/// `<repository>@sha256:<digest>` from `tests/images.toml`.
fn pinned_image(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/images.toml");
    let file: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    file["images"][name].as_str().unwrap().to_owned()
}

/// One JSON call to moto; moto takes the service from the credential scope and checks no
/// signature.
async fn call(
    http: &reqwest::Client,
    endpoint: &str,
    service: &str,
    target: &str,
    body: Value,
) -> Value {
    let version = if service == "dynamodb" { "1.0" } else { "1.1" };
    let answer = http
        .post(endpoint)
        .header(
            "Authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential=testing/20261126/us-east-1/{service}/aws4_request, \
                 SignedHeaders=host, Signature=0"
            ),
        )
        .header("X-Amz-Target", target)
        .header("Content-Type", format!("application/x-amz-json-{version}"))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert!(
        answer.status().is_success(),
        "{target}: {}",
        answer.status()
    );
    answer.json().await.unwrap()
}

/// A running moto with the state table and a KMS key.
struct Moto {
    container: testcontainers::ContainerAsync<GenericImage>,
    endpoint: String,
    http: reqwest::Client,
    arn: String,
}

impl Moto {
    /// A home whose child processes reach moto alone.
    fn home(&self) -> Home {
        Home::new()
            .with("AWS_ENDPOINT_URL", &self.endpoint)
            .with("AWS_REGION", "us-east-1")
            .with("AWS_ACCESS_KEY_ID", "testing")
            .with("AWS_SECRET_ACCESS_KEY", "testing")
            .with("AWS_CONFIG_FILE", "/dev/null")
            .with("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
            .with("AWS_EC2_METADATA_DISABLED", "true")
    }

    /// The SDK config of a process in `home` that reaches moto.
    async fn sdk(&self, home: &Home) -> knoggin_server::aws::SdkConfig {
        let creds = home.dir.path().join("aws-credentials");
        std::fs::write(
            &creds,
            "[default]\naws_access_key_id = testing\naws_secret_access_key = testing\n",
        )
        .unwrap();
        knoggin_server::aws::sdk_config(Some("us-east-1"), Some(&creds))
            .await
            .to_builder()
            .endpoint_url(&self.endpoint)
            .build()
    }

    /// The table as a router opens it (`create`) or as an admin command does.
    async fn open(&self, home: &Home, create: bool) -> knoggin_state::DynamoDb {
        let sdk = self.sdk(home).await;
        let kms = knoggin_server::kms::KmsKeyProvider::new(&sdk, &self.arn);
        knoggin_state::DynamoDb::open(
            aws_sdk_dynamodb::config::Builder::from(&sdk),
            "knoggin-state",
            knoggin_state::system_clock(),
            &kms,
            create,
        )
        .await
        .unwrap()
    }

    /// The field keys under the KMS key, made on first use as a router makes them.
    async fn fields(
        &self,
        home: &Home,
        db: std::sync::Arc<dyn knoggin_state::StateDb>,
    ) -> knoggin_state::FieldKeys {
        let kms = knoggin_server::kms::KmsKeyProvider::new(&self.sdk(home).await, &self.arn);
        knoggin_state::Meta::new(db).field_keys(&kms).await.unwrap()
    }
}

async fn moto() -> Moto {
    let image = pinned_image("moto");
    let (name, digest) = image.rsplit_once(':').unwrap();
    let container = GenericImage::new(name, digest)
        .with_exposed_port(5000.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Running on"))
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5000).await.unwrap();
    let endpoint = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while http
        .get(format!("{endpoint}/moto-api/"))
        .send()
        .await
        .is_err()
    {
        assert!(Instant::now() < deadline, "moto did not start");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    call(
        &http,
        &endpoint,
        "dynamodb",
        "DynamoDB_20120810.CreateTable",
        json!({
            "TableName": "knoggin-state",
            "BillingMode": "PAY_PER_REQUEST",
            "AttributeDefinitions": [
                { "AttributeName": "pk", "AttributeType": "S" },
                { "AttributeName": "sk", "AttributeType": "S" },
            ],
            "KeySchema": [
                { "AttributeName": "pk", "KeyType": "HASH" },
                { "AttributeName": "sk", "KeyType": "RANGE" },
            ],
        }),
    )
    .await;
    let key = call(&http, &endpoint, "kms", "TrentService.CreateKey", json!({})).await;
    let arn = key["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    Moto {
        container,
        endpoint,
        http,
        arn,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn admin_selftest_on_dynamodb_and_kms() {
    let m = moto().await;
    let (http, endpoint, arn) = (m.http.clone(), m.endpoint.clone(), m.arn.clone());
    let home = m.home();
    // An admin command on a table without a state key stops: only a router makes one.
    let (config_path, home) = write_config(home, &arn, &endpoint);
    let (o, home) = selftest(home, config_path.clone()).await;
    assert_ne!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stderr.contains("state key record is missing"),
        "{}",
        o.stderr
    );

    // The state key as a router makes it at its first start.
    m.open(&home, true).await;

    let (o, home) = selftest(home, config_path).await;
    let report = o.json();
    // The bucket check is not this test's: moto's S3 has no bucket here.
    assert_eq!(report["stateDatabase"], "ok", "{}", o.stderr);
    assert_eq!(report["keyProvider"], "ok", "{}", o.stderr);

    // The schema record the self-test wrote is in moto's table, sealed.
    let item = call(
        &http,
        &endpoint,
        "dynamodb",
        "DynamoDB_20120810.GetItem",
        json!({
            "TableName": "knoggin-state",
            "Key": { "pk": { "S": "meta" }, "sk": { "S": "schema" } },
            "ConsistentRead": true,
        }),
    )
    .await;
    assert_eq!(item["Item"]["version"]["N"], "1");
    assert!(item["Item"]["doc"]["B"].is_string(), "{item}");
    // Opened with the state key, the record says schema version 1.
    let db = m.open(&home, false).await;
    drop(home);
    let schema = knoggin_state::StateDb::get(&db, "meta", "schema")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(schema.doc["version"], 1);

    m.container.rm().await.unwrap();
}

/// `admin retire-before clear` on a table no router has opened yet, as the chart runs it on
/// every install: nothing to clear, exit 0, and the table stays empty (no state key).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn retire_before_clear_on_a_table_no_router_opened_has_nothing_to_clear() {
    let m = moto().await;
    let (config, home) = write_config(m.home(), &m.arn, &m.endpoint);
    let o = tokio::task::spawn_blocking(move || {
        home.run(&[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "admin",
            "retire-before",
            "clear",
        ])
    })
    .await
    .unwrap();
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json(), json!({ "nothingToClear": true }));
    let scan = call(
        &m.http,
        &m.endpoint,
        "dynamodb",
        "DynamoDB_20120810.Scan",
        json!({ "TableName": "knoggin-state" }),
    )
    .await;
    assert_eq!(scan["Count"], 0, "{scan}");
    m.container.rm().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn admin_users_remove_by_subject_or_email_on_dynamodb() {
    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::record::DeletedBy;
    use knoggin_state::{NewStore, NewUser, Sessions, StateDb, Stores, Users};
    use std::sync::Arc;

    let m = moto().await;
    let home = m.home();
    let db: Arc<dyn StateDb> = Arc::new(m.open(&home, true).await);
    let fields = Arc::new(m.fields(&home, db.clone()).await);
    let users = Users::new(db.clone(), fields.clone());
    let issuer = "https://example-name-12.authkit.app";
    let mut people = Vec::new();
    for (subject, email) in [
        ("user_bob", "Bob@Example.com"),
        ("user_ann", "ann@example.com"),
    ] {
        let id = UserId::from_uuid(uuid::Uuid::now_v7());
        users
            .create(
                NewUser {
                    id,
                    issuer: issuer.into(),
                    subject: Sensitive::new(subject.into()),
                    email: Some(Sensitive::new(email.into())),
                    email_verified: true,
                    name: None,
                },
                NewStore {
                    id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                    name: Sensitive::new("Personal".into()),
                },
                knoggin_state::system_clock()(),
            )
            .await
            .unwrap();
        Sessions::new(db.clone(), fields.clone())
            .create(
                &[people.len() as u8 + 1; 32],
                id,
                knoggin_state::system_clock()(),
                86_400_000,
                None,
                None,
            )
            .await
            .unwrap();
        people.push(id);
    }
    let (config_path, home) = write_config(home, &m.arn, &m.endpoint);
    let mut text = std::fs::read_to_string(&config_path).unwrap();
    text.push_str(&format!("[auth]\nissuer = \"{issuer}\"\n"));
    std::fs::write(&config_path, text).unwrap();
    let run = |home: Home, args: Vec<String>| async move {
        tokio::task::spawn_blocking(move || {
            let config = config_path_of(&home);
            let mut all = vec!["--json".to_owned(), "--config".to_owned(), config];
            all.extend(args);
            let all: Vec<&str> = all.iter().map(String::as_str).collect();
            (home.run(&all), home)
        })
        .await
        .unwrap()
    };
    let removed = |o: &support::Out| o.json()["removed"].clone();
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    // By subject, as the admin route does: marked by an admin, stores marked, sessions gone.
    let (o, home) = run(
        home,
        args(&["admin", "users", "remove", "--subject", "user_bob"]),
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(removed(&o), json!([people[0].to_string()]));
    let check = |id: UserId| {
        let (users, db, fields) = (users.clone(), db.clone(), fields.clone());
        async move {
            let u = users.get(id).await.unwrap().unwrap().value;
            let stores = Stores::new(db.clone(), fields).list(id).await.unwrap();
            let sessions = db
                .query(&format!("user-sessions#{id}"), "", 10, None)
                .await
                .unwrap();
            (
                u.deleted_by == Some(DeletedBy::Admin) && u.deleted_at_ms.is_some(),
                stores.iter().all(|s| s.value.deleted_at_ms.is_some()),
                sessions.is_empty(),
            )
        }
    };
    assert_eq!(check(people[0]).await, (true, true, true));
    assert_eq!(check(people[1]).await, (false, false, false));
    // A second run finds the person removed already and exits 0.
    let (o, home) = run(
        home,
        args(&["admin", "users", "remove", "--subject", "user_bob"]),
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    // By email, ignoring letter case.
    let (o, home) = run(
        home,
        args(&["admin", "users", "remove", "--email", "ANN@example.COM"]),
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(removed(&o), json!([people[1].to_string()]));
    assert_eq!(check(people[1]).await, (true, true, true));
    // Nobody with that sign-in: exit 1.
    let mut home = home;
    for who in [
        ["--subject", "user_nobody"],
        ["--email", "nobody@example.com"],
    ] {
        let mut a = args(&["admin", "users", "remove"]);
        a.extend(args(&who));
        let (o, back) = run(home, a).await;
        home = back;
        assert_eq!(o.code, 1, "{who:?}: {}", o.stderr);
        assert!(
            o.stderr.contains("nobody here has that sign-in"),
            "{}",
            o.stderr
        );
    }
    drop(home);
    m.container.rm().await.unwrap();
}

/// `admin rotate-master-key` with KMS: a new state key in the table and a new field key,
/// every record sealed again, every session ended; the routers' start check passes after
/// it, and the person is found by their sign-in under the new field key only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn admin_rotate_master_key_on_dynamodb_and_kms() {
    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::{NewStore, NewUser, Sessions, StateDb, Users};
    use std::sync::Arc;

    let m = moto().await;
    let home = m.home();
    let db: Arc<dyn StateDb> = Arc::new(m.open(&home, true).await);
    // The schema record, as a router's start writes it.
    knoggin_state::Meta::new(db.clone())
        .check_schema()
        .await
        .unwrap();
    let fields = Arc::new(m.fields(&home, db.clone()).await);
    let id = UserId::from_uuid(uuid::Uuid::now_v7());
    let issuer = "https://issuer.example";
    Users::new(db.clone(), fields.clone())
        .create(
            NewUser {
                id,
                issuer: issuer.into(),
                subject: Sensitive::new("user_ann".into()),
                email: Some(Sensitive::new("ann@example.com".into())),
                email_verified: true,
                name: None,
            },
            NewStore {
                id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                name: Sensitive::new("Personal".into()),
            },
            knoggin_state::system_clock()(),
        )
        .await
        .unwrap();
    Sessions::new(db.clone(), fields.clone())
        .create(
            &[1; 32],
            id,
            knoggin_state::system_clock()(),
            86_400_000,
            None,
            None,
        )
        .await
        .unwrap();
    let state_key = call(
        &m.http,
        &m.endpoint,
        "dynamodb",
        "DynamoDB_20120810.GetItem",
        json!({
            "TableName": "knoggin-state",
            "Key": { "pk": { "S": "state-key" }, "sk": { "S": "-" } },
            "ConsistentRead": true,
        }),
    )
    .await;
    let (config_path, home) = write_config(home, &m.arn, &m.endpoint);
    let (o, home) = tokio::task::spawn_blocking(move || {
        let o = home.run(&[
            "--json",
            "--config",
            config_path.to_str().unwrap(),
            "admin",
            "rotate-master-key",
        ]);
        (o, home)
    })
    .await
    .unwrap();
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let r = o.json();
    assert_eq!(r["fieldKey"], "replaced");
    assert_eq!(r["stateKey"], "replaced");
    assert_eq!(r["sessionsEnded"], 1);
    assert_eq!(r["containersRetired"], true);
    let after = call(
        &m.http,
        &m.endpoint,
        "dynamodb",
        "DynamoDB_20120810.GetItem",
        json!({
            "TableName": "knoggin-state",
            "Key": { "pk": { "S": "state-key" }, "sk": { "S": "-" } },
            "ConsistentRead": true,
        }),
    )
    .await;
    assert_ne!(after["Item"]["wrapped"], state_key["Item"]["wrapped"]);
    assert!(after["Item"].get("wrapped_prev").is_none(), "{after}");
    // A router's start check passes, and the person is found under the new field key only.
    let db: Arc<dyn StateDb> = Arc::new(m.open(&home, false).await);
    knoggin_state::Meta::new(db.clone())
        .schema_opens()
        .await
        .unwrap();
    let new = Arc::new(m.fields(&home, db.clone()).await);
    let found = Users::new(db.clone(), new.clone())
        .find(issuer, "user_ann")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.value.id, id);
    assert!(
        Users::new(db.clone(), fields)
            .find(issuer, "user_ann")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        Sessions::new(db, new)
            .get(&[1; 32])
            .await
            .unwrap()
            .is_none()
    );
    drop(home);
    m.container.rm().await.unwrap();
}

/// A rotation that stopped part-way keeps the other admin commands out with a message that
/// names the command; `admin rotate-master-key` gets past that check and finishes it with
/// the keys the stopped run made. First stopped right after the new state key and field
/// key, then after the walk and the schema record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs docker"]
async fn an_interrupted_rotation_on_dynamodb_is_finished_by_running_the_command_again() {
    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::{DynamoDb, Meta, NewStore, NewUser, Sessions, StateDb, Users, reseal};
    use std::sync::Arc;

    let m = moto().await;
    let home = m.home();
    let db: Arc<dyn StateDb> = Arc::new(m.open(&home, true).await);
    Meta::new(db.clone()).check_schema().await.unwrap();
    let fields = Arc::new(m.fields(&home, db.clone()).await);
    let id = UserId::from_uuid(uuid::Uuid::now_v7());
    let issuer = "https://issuer.example";
    let now = knoggin_state::system_clock()();
    Users::new(db.clone(), fields.clone())
        .create(
            NewUser {
                id,
                issuer: issuer.into(),
                subject: Sensitive::new("user_ann".into()),
                email: None,
                email_verified: false,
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
    Sessions::new(db.clone(), fields)
        .create(&[1; 32], id, now, 86_400_000, None, None)
        .await
        .unwrap();
    let (config, home) = write_config(home, &m.arn, &m.endpoint);
    let sdk = m.sdk(&home).await;
    let kms = knoggin_server::kms::KmsKeyProvider::new(&sdk, &m.arn);
    let resealing = || async {
        DynamoDb::open_resealing(
            aws_sdk_dynamodb::config::Builder::from(&sdk),
            "knoggin-state",
            knoggin_state::system_clock(),
            &kms,
        )
        .await
        .unwrap()
    };
    let admin = |args: &[&str]| {
        let mut all = vec!["--json", "--config", config.to_str().unwrap(), "admin"];
        all.extend_from_slice(args);
        tokio::task::block_in_place(|| home.run(&all))
    };
    let finish = |sessions: u64| {
        let o = admin(&["rotate-master-key"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        let r = o.json();
        assert_eq!(r["fieldKey"], "replaced by an earlier run");
        assert_eq!(r["stateKey"], "replaced by an earlier run");
        assert_eq!(r["sessionsEnded"], sessions);
        let o = admin(&["selftest"]);
        assert_eq!(o.json()["stateDatabase"], "ok", "{}", o.stderr);
    };

    // Stopped after the new state key and the new field key.
    resealing().await.replace_state_key(&kms).await.unwrap();
    let walk: Arc<dyn StateDb> = Arc::new(resealing().await);
    walk.mark_rotation().await.unwrap();
    Meta::new(walk).replace_field_key(&kms).await.unwrap();
    let o = admin(&["selftest"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains(
            "does not open with the current state key; if a key rotation was interrupted, run \
             \"knoggin admin rotate-master-key\" again"
        ),
        "{}",
        o.stderr
    );
    finish(1);

    // Stopped after the walk and the schema record, before the field key record forgot the
    // old field key.
    resealing().await.replace_state_key(&kms).await.unwrap();
    let walk: Arc<dyn StateDb> = Arc::new(resealing().await);
    walk.mark_rotation().await.unwrap();
    let meta = Meta::new(walk.clone());
    let field = meta.replace_field_key(&kms).await.unwrap();
    reseal::run(&*walk, &field.old, &field.new).await.unwrap();
    meta.reseal_schema().await.unwrap();
    let o = admin(&["selftest"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains(
            "a key rotation did not finish: run \"knoggin admin rotate-master-key\" again"
        ),
        "{}",
        o.stderr
    );
    finish(0);

    // The person is found under the field key the table holds now.
    let db: Arc<dyn StateDb> = Arc::new(m.open(&home, false).await);
    let fields = Arc::new(m.fields(&home, db.clone()).await);
    let found = Users::new(db, fields)
        .find(issuer, "user_ann")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.value.id, id);
    drop(home);
    m.container.rm().await.unwrap();
}

fn config_path_of(home: &Home) -> String {
    home.dir
        .path()
        .join("server.toml")
        .to_str()
        .unwrap()
        .to_owned()
}

/// Writes the server config into `home`; returns its path and the home.
fn write_config(home: Home, arn: &str, endpoint: &str) -> (std::path::PathBuf, Home) {
    let config = home.dir.path().join("server.toml");
    std::fs::write(
        &config,
        format!(
            "[state]\nbackend = \"dynamodb\"\ndynamodb_table = \"knoggin-state\"\n\
             [keys]\nprovider = \"kms\"\nkms_key_id = \"{arn}\"\n\
             [storage]\nbucket = \"snapshots\"\nregion = \"us-east-1\"\n\
             endpoint_url = \"{endpoint}\"\nforce_path_style = true\n"
        ),
    )
    .unwrap();
    (config, home)
}

/// `knoggin --json admin selftest` in `home`.
async fn selftest(home: Home, config: std::path::PathBuf) -> (support::Out, Home) {
    tokio::task::spawn_blocking(move || {
        let o = home.run(&[
            "--json",
            "--config",
            config.to_str().unwrap(),
            "admin",
            "selftest",
        ]);
        (o, home)
    })
    .await
    .unwrap()
}
