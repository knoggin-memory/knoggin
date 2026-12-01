// SPDX-License-Identifier: AGPL-3.0-only
//! The storage cap on the one-host stack (lowered to 4 MiB for this test): one
//! person fills their allowance and is refused, another is not; an isolated app of the
//! first counts toward them and is refused at once; a shared app of theirs fills its own
//! allowance while theirs stays as it was; a forget makes room; and no object in the
//! bucket passes the hard line.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

#[path = "support/stack.rs"]
mod stack;

use std::sync::Arc;
use std::time::Duration;

use knoggin_core::{StoreId, UserId};
use knoggin_crypto::{LocalKeyProvider, MasterKeySet};
use knoggin_state::{Meta, PostgresDb, StateError, Stores};
use reqwest::Method;
use serde_json::json;
use stack::{Answer, Cred, Stack, text};

/// The cap this test gives the stack, and its hard line.
const LIMIT: u64 = 4 << 20;
const HARD_LINE: u64 = LIMIT + (64 << 20);

/// Saves one memory of 60,000 bytes of text.
async fn save_big(s: &Stack, cred: &Cred, store: Option<&str>, i: usize) -> Answer {
    let headers: Vec<(&str, &str)> = store.map(|s| ("knoggin-store", s)).into_iter().collect();
    s.call(
        Method::POST,
        "/v1/memories",
        cred,
        &headers,
        Some(json!({ "summary": format!("memory {i}"), "fullText": "x".repeat(60_000) })),
    )
    .await
}

fn is_quota(a: &Answer) -> bool {
    a.status == 507 && a.code() == "resource_exhausted" && a.json()["error"]["reason"] == "quota"
}

/// The stack's store records through the state layer, with the stack's own key files. The
/// database is on an internal network: a busybox `nc` in its container's network namespace
/// relays each connection.
async fn stores(s: &Stack) -> Stores {
    let dir = s.secrets_dir();
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut args = stack::probe_args(&format!("container:{}", s.service_id("db")), None);
    args.insert(1, "-i".into());
    args.extend([
        stack::pinned_image("busybox"),
        "nc".into(),
        "127.0.0.1".into(),
        "5432".into(),
    ]);
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let mut relay = tokio::process::Command::new("docker")
                .args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            tokio::spawn(async move {
                let mut io =
                    tokio::io::join(relay.stdout.take().unwrap(), relay.stdin.take().unwrap());
                let _ = tokio::io::copy_bidirectional(&mut conn, &mut io).await;
                drop(relay);
            });
        }
    });
    let url = read("postgres_url")
        .trim()
        .replace("@db:5432/", &format!("@127.0.0.1:{port}/"));
    let state_keys = MasterKeySet::from_json(read("state_key").as_bytes()).unwrap();
    let db: Arc<dyn knoggin_state::StateDb> = Arc::new(
        PostgresDb::connect(&url, &state_keys, knoggin_state::system_clock())
            .await
            .unwrap(),
    );
    let provider =
        LocalKeyProvider::new(MasterKeySet::from_json(read("master_key").as_bytes()).unwrap());
    let fields = Meta::new(db.clone()).field_keys(&provider).await.unwrap();
    Stores::new(db, Arc::new(fields))
}

/// The `quota` figures of `GET /v1/session`, or of one item of `GET /v1/stores`.
async fn used(s: &Stack, cred: &Cred, store: Option<&str>) -> (u64, u64) {
    let quota = match store {
        None => s
            .call(Method::GET, "/v1/session", cred, &[], None)
            .await
            .json()["quota"]
            .clone(),
        Some(id) => {
            let list = s
                .call(Method::GET, "/v1/stores", cred, &[], None)
                .await
                .json();
            let items = list["items"].as_array().unwrap();
            let item = items.iter().find(|i| i["id"] == id).unwrap();
            item["quota"].clone()
        }
    };
    (
        quota["usedBytes"].as_u64().unwrap(),
        quota["limitBytes"].as_u64().unwrap(),
    )
}

/// Every snapshot object of a store, by size, from `knoggin admin snapshots`.
fn sizes(s: &Stack, store: &str) -> Vec<u64> {
    let out = s.knoggin(&["admin", "snapshots", "--store", store, "--json"]);
    assert!(out.status.success(), "admin snapshots: {}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["sizeBytes"].as_u64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn an_account_fills_to_its_cap_and_a_forget_makes_room() {
    let limit = LIMIT.to_string();
    let s = Stack::up_with_env(&[
        ("KNOGGIN_LIMITS__STORED_BYTES_PER_USER", &limit),
        ("KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP", &limit),
    ])
    .await;
    let u = s.sign_in("quota-a").await;
    let other = s.sign_in("quota-b").await;

    // One person fills their allowance.
    let mut ids = Vec::new();
    let refused = loop {
        assert!(ids.len() < 300, "never refused");
        let a = save_big(&s, &u.session, None, ids.len()).await;
        if a.status != 201 {
            break a;
        }
        ids.push(a.json()["id"].as_str().unwrap().to_owned());
    };
    assert!(is_quota(&refused), "{}", refused.body);
    let session = s
        .call(Method::GET, "/v1/session", &u.session, &[], None)
        .await
        .json();
    assert_eq!(session["quota"]["limitBytes"], LIMIT, "{session}");

    // Another person is not touched.
    assert_eq!(save_big(&s, &other.session, None, 0).await.status, 201);

    // An isolated app of the first counts toward them: refused at once.
    let made = s
        .call(
            Method::POST,
            "/v1/stores",
            &u.session,
            &[],
            Some(json!({ "name": "isolated", "isolated": true })),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let app = made.json()["id"].as_str().unwrap().to_owned();
    let first = save_big(&s, &u.session, Some(&app), 0).await;
    assert!(is_quota(&first), "{}", first.body);

    // A shared app of theirs (the flag set through the state layer, before it is first
    // opened) fills its own allowance; theirs stays as it was.
    let shared = s.app(&u, "shared").await;
    let records = stores(&s).await;
    let user_id = UserId::from_uuid(uuid::Uuid::parse_str(&u.id).unwrap());
    let shared_id = StoreId::from_uuid(uuid::Uuid::parse_str(&shared).unwrap());
    records
        .update(user_id, shared_id, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let (owner_before, _) = used(&s, &u.session, None).await;
    // Its container waits for the isolated app's to park: one app container at a time.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let first = loop {
        let a = save_big(&s, &u.session, Some(&shared), 0).await;
        if a.status != 429 || std::time::Instant::now() >= deadline {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(first.status, 201, "{}", first.body);
    let mut n = 1;
    let refused = loop {
        assert!(n < 300, "the shared app was never refused");
        let a = save_big(&s, &u.session, Some(&shared), n).await;
        if a.status != 201 {
            break a;
        }
        n += 1;
    };
    assert!(is_quota(&refused), "{}", refused.body);
    let (shared_used, shared_limit) = used(&s, &u.session, Some(&shared)).await;
    assert_eq!(shared_limit, LIMIT);
    assert!(
        shared_used >= LIMIT / 2,
        "the shared app counts {shared_used}"
    );
    let (owner_after, _) = used(&s, &u.session, None).await;
    assert!(
        owner_after < owner_before + LIMIT / 2,
        "the owner went from {owner_before} to {owner_after}"
    );

    // A forget makes room for the next write.
    let forgotten = s
        .call(
            Method::DELETE,
            &format!("/v1/memories/{}", ids[0]),
            &u.session,
            &[],
            None,
        )
        .await;
    assert_eq!(forgotten.status, 200, "{}", forgotten.body);
    assert_eq!(save_big(&s, &u.session, None, 1_000).await.status, 201);

    // No object in the bucket passes the hard line.
    for store in [&u.personal, &app, &shared, &other.personal] {
        for size in sizes(&s, store) {
            assert!(size <= HARD_LINE, "{store}: an object of {size} bytes");
        }
    }
}
