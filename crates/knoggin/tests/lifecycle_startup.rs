// SPDX-License-Identifier: AGPL-3.0-only
//! The real lifecycle command against a loopback DynamoDB table and bucket.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use aws_sdk_dynamodb::config::{BehaviorVersion, Builder, Credentials, Region};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use knoggin_crypto::{KeyProvider, KeyScope, LocalKeyProvider, MasterKeySet, WrappedKey};
use knoggin_state::{DynamoDb, Meta, system_clock};
use serde_json::{Value, json};
use support::Home;
use tokio::sync::Mutex;

#[derive(Default)]
struct Fixture {
    items: HashMap<(String, String), Value>,
    calls: Vec<String>,
    next_state_key: Option<Value>,
    seeding: bool,
}

async fn respond(
    State(fixture): State<Arc<Mutex<Fixture>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut fixture = fixture.lock().await;
    if method == Method::GET && uri.query().is_some_and(|q| q.contains("prefix=selftest")) {
        fixture.calls.push("list selftest".into());
        return ([("content-type", "application/xml")], "<ListBucketResult/>").into_response();
    }
    let target = headers
        .get("x-amz-target")
        .and_then(|t| t.to_str().ok())
        .and_then(|t| t.strip_prefix("DynamoDB_20120810."));
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let key_part = |part| body["Key"][part]["S"].as_str().unwrap_or_default();
    let key = (key_part("pk").to_owned(), key_part("sk").to_owned());
    let answer = match target {
        Some("GetItem") => {
            assert_eq!(body["ConsistentRead"], true);
            fixture.calls.push(format!("get {}/{}", key.0, key.1));
            let answer = fixture
                .items
                .get(&key)
                .map_or(json!({}), |v| json!({"Item": v}));
            if key.0 == "state-key"
                && let Some(next) = fixture.next_state_key.take()
            {
                fixture.items.insert(key, next);
            }
            answer
        }
        Some("UpdateItem") if fixture.seeding && key.0 == "meta" => {
            let row = json!({
                "pk": body["Key"]["pk"], "sk": body["Key"]["sk"],
                "version": {"N": "1"}, "doc": body["ExpressionAttributeValues"][":doc"],
            });
            fixture.items.insert(key, row);
            json!({})
        }
        Some("Query") => {
            assert_eq!(body["ExpressionAttributeValues"][":pk"]["S"], "users");
            fixture.calls.push("query users".into());
            json!({"Items": []})
        }
        _ => {
            fixture
                .calls
                .push(format!("unexpected {method} {uri} {target:?}"));
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    (
        [("content-type", "application/x-amz-json-1.0")],
        answer.to_string(),
    )
        .into_response()
}

fn state_row(wrapped: &WrappedKey) -> Value {
    json!({
        "pk": {"S": "state-key"}, "sk": {"S": "-"},
        "wrapped": {"B": STANDARD.encode(&wrapped.blob)}, "kek_id": {"S": wrapped.kek_id},
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialized_dynamo_lifecycle_checks_the_managed_key_before_cleanup() {
    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(respond)
        .with_state(fixture.clone());
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = Home::new()
        .with("AWS_ENDPOINT_URL", &endpoint)
        .with("AWS_REGION", "us-east-1")
        .with("AWS_ACCESS_KEY_ID", "fixture")
        .with("AWS_SECRET_ACCESS_KEY", "fixture")
        .with("AWS_EC2_METADATA_DISABLED", "true");
    let key_file = home.dir.path().join("items.key");
    let master = MasterKeySet::generate().unwrap();
    knoggin_crypto::source::create_key_file(&key_file, &master).unwrap();
    let items = LocalKeyProvider::new(master);
    let (_, wrapped) = items.generate(KeyScope::ITEMS).await.unwrap();
    let current = state_row(&wrapped);
    let key = ("state-key".to_owned(), "-".to_owned());
    {
        let mut f = fixture.lock().await;
        f.items.insert(key.clone(), current.clone());
        f.seeding = true;
    }
    let db = DynamoDb::open(
        Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .endpoint_url(&endpoint)
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new(
                "fixture", "fixture", None, None, "fixture",
            )),
        "fixture",
        system_clock(),
        &items,
        false,
    )
    .await
    .unwrap();
    let meta = Meta::new(Arc::new(db));
    meta.check_schema().await.unwrap();
    // Lifecycle has the Items key. A different master protects the field key, so the
    // healthy run also proves lifecycle can start without unwrapping the field key.
    let fields = LocalKeyProvider::new(MasterKeySet::generate().unwrap());
    meta.field_keys(&fields).await.unwrap();
    let (_, replacement) = items.generate(KeyScope::ITEMS).await.unwrap();
    let mut rotating = current.clone();
    rotating["wrapped_prev"] = current["wrapped"].clone();
    rotating["kek_id_prev"] = current["kek_id"].clone();
    let preflight = [
        "get state-key/-",
        "get meta/schema",
        "get meta/rotation",
        "get meta/field-key",
        "get state-key/-",
    ];
    let cleanup = ["query users", "query users", "list selftest"];
    let config = home.dir.path().join("lifecycle.toml");
    for (name, initialize, first, next, error, expected) in [
        (
            "healthy",
            false,
            current.clone(),
            None,
            None,
            [&preflight[..], &cleanup].concat(),
        ),
        (
            "previous key",
            false,
            rotating.clone(),
            None,
            Some("a key rotation did not finish"),
            preflight.to_vec(),
        ),
        (
            "key replaced after open",
            false,
            current.clone(),
            Some(state_row(&replacement)),
            Some("the state key changed"),
            preflight.to_vec(),
        ),
        (
            "legacy",
            true,
            rotating,
            None,
            None,
            [
                &["get state-key/-", "get meta/schema", "get meta/field-key"][..],
                &cleanup,
            ]
            .concat(),
        ),
    ] {
        {
            let mut f = fixture.lock().await;
            f.seeding = false;
            f.items.insert(key.clone(), first);
            f.next_state_key = next;
            f.calls.clear();
        }
        std::fs::write(&config, format!(
            "[state]\nbackend = \"dynamodb\"\ndynamodb_table = \"fixture\"\ndynamodb_initialize = {initialize}\n\
            [keys]\nprovider = \"key_file\"\nmaster_key_file = {:?}\n\
            [storage]\nbucket = \"fixture\"\nregion = \"us-east-1\"\nendpoint_url = {endpoint:?}\nforce_path_style = true\n",
            key_file.display().to_string(),
        )).unwrap();
        let out = tokio::task::block_in_place(|| {
            home.run(&["--config", config.to_str().unwrap(), "lifecycle"])
        });
        assert_eq!(
            out.code,
            i32::from(error.is_some()),
            "{name}: {}",
            out.stderr
        );
        if let Some(error) = error {
            assert!(
                out.stderr.contains("the initialized state database"),
                "{name}: {}",
                out.stderr
            );
            assert!(out.stderr.contains(error), "{name}: {}", out.stderr);
        }
        assert_eq!(fixture.lock().await.calls, expected, "{name}");
    }
    serving.abort();
}
