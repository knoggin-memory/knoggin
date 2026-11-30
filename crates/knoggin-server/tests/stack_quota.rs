// SPDX-License-Identifier: AGPL-3.0-only
//! The storage cap on the one-host stack (`config.test.toml` gives each person 4 MiB): one
//! person fills their allowance and is refused, another is not; an isolated app of the
//! first counts toward them and is refused at once; a forget makes room; and no object in
//! the bucket passes the hard line.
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

use reqwest::Method;
use serde_json::json;
use stack::{Answer, Cred, Stack, text};

/// The cap of `config.test.toml`, and its hard line.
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
    let s = Stack::up().await;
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
    for store in [&u.personal, &app, &other.personal] {
        for size in sizes(&s, store) {
            assert!(size <= HARD_LINE, "{store}: an object of {size} bytes");
        }
    }
}
