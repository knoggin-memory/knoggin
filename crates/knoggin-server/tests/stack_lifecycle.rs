// SPDX-License-Identifier: AGPL-3.0-only
//! The one-host stack's lifecycle: a request
//! claims a container, which serves and parks when idle; a container that crashes after
//! its snapshot loses nothing, one that crashes before it loses that write and the store
//! still loads; an admin restore brings back an older snapshot; a forget outlives a kill
//! right after its answer; the bucket self-test
//! passes against SeaweedFS through the bucket gate, its no-delete check included; and the
//! lifecycle task runs, keeping a forget's undo point for a day beside what routine
//! thinning keeps, as the bucket's own listing shows.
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

use std::time::Duration;

use reqwest::Method;
use serde_json::Value;
use stack::{Stack, docker, docker_ok, eventually, text};

/// `knoggin admin snapshots --json` for the store.
fn listing(s: &Stack, store: &str) -> Value {
    let out = s.knoggin(&["admin", "snapshots", "--store", store, "--json"]);
    assert!(out.status.success(), "admin snapshots: {}", text(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The store's snapshot names, newest first, from `knoggin admin snapshots`.
fn snapshots(s: &Stack, store: &str) -> Vec<String> {
    listing(s, store)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn claim_serve_park_crash_and_restore() {
    let s = Stack::up().await;
    let u = s.sign_in("lena").await;
    let limit = Duration::from_secs(90);

    // The bucket self-test passes on SeaweedFS through the gate (the router ran it at
    // start too), with the no-delete check: the router's key cannot delete there.
    let selftest = s.knoggin(&["admin", "selftest"]);
    println!("admin selftest:\n{}", text(&selftest));
    assert!(selftest.status.success(), "{}", text(&selftest));
    for (what, out) in [
        ("admin selftest", text(&selftest)),
        ("the router's log", s.logs("router")),
    ] {
        assert!(
            !out.contains("storage.router_may_delete"),
            "{what}: the no-delete check was skipped"
        );
    }

    // Claim and serve.
    let saved = s.save(&u.token, None, "first memory").await;
    assert_eq!(saved.status, 201, "{}", saved.body);
    let first = s
        .container_of(&u)
        .expect("a container claimed for the user");

    // Idle: the container parks, exits 0, and the launcher removes it and its network.
    assert!(
        eventually(limit, || async {
            !s.user_containers()
                .iter()
                .any(|c| c.docker_id == first.docker_id)
                && !s.user_networks().contains(&first.network)
        })
        .await,
        "the idle container was not parked and removed"
    );
    assert_eq!(
        snapshots(&s, &u.personal).len(),
        1,
        "the park saved one snapshot"
    );

    // The next request claims a new container, which loads the snapshot.
    assert_eq!(
        s.summaries(&u.token, None).await,
        (200, vec!["first memory".to_owned()])
    );
    let second = s.container_of(&u).unwrap();
    assert_ne!(second.knoggin_id, first.knoggin_id, "never reused");

    // A crash after the snapshot loses nothing.
    let before = snapshots(&s, &u.personal).len();
    let alive = s.keep_alive(vec![u.token.clone()]);
    assert_eq!(s.save(&u.token, None, "second memory").await.status, 201);
    assert!(
        eventually(limit, || async {
            snapshots(&s, &u.personal).len() > before
        })
        .await,
        "the write was never saved"
    );
    docker_ok(&["kill", &second.docker_id]);
    drop(alive);
    assert_eq!(
        s.summaries(&u.token, None).await,
        (
            200,
            vec!["second memory".to_owned(), "first memory".to_owned()]
        )
    );

    // A crash before the snapshot loses that write, and the store still loads.
    let third = s.container_of(&u).unwrap();
    assert_eq!(s.save(&u.token, None, "lost memory").await.status, 201);
    docker_ok(&["kill", &third.docker_id]);
    assert_eq!(
        s.summaries(&u.token, None).await,
        (
            200,
            vec!["second memory".to_owned(), "first memory".to_owned()]
        )
    );

    // A forget on this store, saved in a snapshot first, with no crash: three crashes of
    // one slot within 10 minutes pause it.
    let before = snapshots(&s, &u.personal).len();
    let alive = s.keep_alive(vec![u.token.clone()]);
    let doomed = s.save(&u.token, None, "forgotten first").await;
    assert_eq!(doomed.status, 201, "{}", doomed.body);
    assert!(
        eventually(limit, || async {
            snapshots(&s, &u.personal).len() > before
        })
        .await,
        "the write was never saved"
    );
    let id = doomed.json()["id"].as_str().unwrap().to_owned();
    let forgot = s
        .call(
            Method::DELETE,
            &format!("/v1/memories/{id}"),
            &u.token,
            &[],
            None,
        )
        .await;
    assert_eq!(forgot.status, 200, "{}", forgot.body);
    drop(alive);
    assert_eq!(
        s.summaries(&u.token, None).await,
        (
            200,
            vec!["second memory".to_owned(), "first memory".to_owned()]
        )
    );

    // Restore the first snapshot, from before the forget, so it needs a person's yes: the
    // command parks the container and waits for it.
    let listed = snapshots(&s, &u.personal);
    let oldest = listed.last().unwrap().clone();
    // The snapshot the restore replaces: its commit marks it as the before-restore one.
    let replaced = listed[0].clone();
    let refused = s.knoggin(&[
        "admin",
        "restore",
        "--store",
        &u.personal,
        "--snapshot",
        &oldest,
    ]);
    assert!(
        !refused.status.success() && text(&refused).contains("--undo-forgets"),
        "admin restore: {}",
        text(&refused)
    );
    let restore = s.knoggin(&[
        "admin",
        "restore",
        "--store",
        &u.personal,
        "--snapshot",
        &oldest,
        "--undo-forgets",
    ]);
    assert!(
        restore.status.success(),
        "admin restore: {}",
        text(&restore)
    );
    assert_eq!(
        s.summaries(&u.token, None).await,
        (200, vec!["first memory".to_owned()])
    );
    let names = snapshots(&s, &u.personal);
    assert!(names.contains(&oldest), "a restore deletes nothing");

    // A forget answers once it is saved: a kill right after the answer keeps it forgotten.
    // On another user's slot: three crashes of one slot within 10 minutes pause it. The
    // memory is in a snapshot first, so that only the forget's own save keeps it out, and
    // the memory saved after it may be in no other save.
    let v = s.sign_in("mira").await;
    let alive = s.keep_alive(vec![v.token.clone()]);
    let doomed = s.save(&v.token, None, "forgotten memory").await;
    assert_eq!(doomed.status, 201, "{}", doomed.body);
    assert!(
        eventually(limit, || async { !snapshots(&s, &v.personal).is_empty() }).await,
        "the write was never saved"
    );
    assert_eq!(s.save(&v.token, None, "kept memory").await.status, 201);
    let id = doomed.json()["id"].as_str().unwrap().to_owned();
    let forgot = s
        .call(
            Method::DELETE,
            &format!("/v1/memories/{id}"),
            &v.token,
            &[],
            None,
        )
        .await;
    assert_eq!(forgot.status, 200, "{}", forgot.body);
    let killed = s.container_of(&v).unwrap();
    docker_ok(&["kill", "-s", "KILL", &killed.docker_id]);
    drop(alive);
    assert_eq!(
        s.summaries(&v.token, None).await,
        (200, vec!["kept memory".to_owned()])
    );

    // The router's Compose health check (`knoggin healthcheck --url .../readyz`) passes.
    let router = s.service_id("router");
    assert!(
        eventually(limit, || async {
            docker_ok(&["inspect", "--format", "{{.State.Health.Status}}", &router]).trim()
                == "healthy"
        })
        .await,
        "the router's health check never passed"
    );

    // One more forget, saved in a snapshot first.
    let before = snapshots(&s, &u.personal).len();
    let alive = s.keep_alive(vec![u.token.clone()]);
    let doomed = s.save(&u.token, None, "forgotten later").await;
    assert_eq!(doomed.status, 201, "{}", doomed.body);
    assert!(
        eventually(limit, || async {
            snapshots(&s, &u.personal).len() > before
        })
        .await,
        "the write was never saved"
    );
    let older = snapshots(&s, &u.personal);
    let id = doomed.json()["id"].as_str().unwrap().to_owned();
    let forgot = s
        .call(
            Method::DELETE,
            &format!("/v1/memories/{id}"),
            &u.token,
            &[],
            None,
        )
        .await;
    assert_eq!(forgot.status, 200, "{}", forgot.body);
    drop(alive);
    let listed = listing(&s, &u.personal);

    // The lifecycle task runs once, exits 0 and says so in its own log.
    let name = format!("{}-lifecycle-once", s.project);
    let run = s.compose(&[
        "run",
        "-T",
        "--no-deps",
        "--name",
        &name,
        "lifecycle",
        "lifecycle",
    ]);
    let log = text(&docker(&["logs", &name]));
    let _ = docker(&["rm", "-f", &name]);
    assert!(run.status.success(), "lifecycle: {}{log}", text(&run));
    assert!(
        log.contains("a lifecycle pass ended"),
        "lifecycle: {}{log}",
        text(&run)
    );
    // A forget holds back no routine thinning: of the snapshots from before it, the pass
    // keeps its undo point (the highest of them), the snapshot the restore replaced
    // (marked as the one from before the restore), and what the windows keep, which for
    // snapshots of the last hour is the highest name of each 10-minute window they were
    // written in. The forget undone by the restore keeps nothing. Exactly those are left,
    // each from before the forget removed about a day from now, and the bucket's own
    // listing agrees.
    let mut windows = std::collections::BTreeMap::new();
    for i in listed["items"].as_array().unwrap() {
        let name: knoggin_core::snapshot::SnapshotName =
            i["name"].as_str().unwrap().parse().unwrap();
        let at = knoggin_core::Timestamp::parse_rfc3339(i["lastModified"].as_str().unwrap())
            .unwrap()
            .millis();
        let top = windows.entry(at.div_euclid(600_000)).or_insert(name);
        *top = (*top).max(name);
    }
    let undo = older[0].clone();
    let mut expected: Vec<String> = windows.into_values().map(|n| n.to_string()).collect();
    expected.push(undo.clone());
    expected.push(replaced.clone());
    expected.sort();
    expected.dedup();
    let v = listing(&s, &u.personal);
    let items = v["items"].as_array().unwrap();
    let mut names: Vec<String> = items
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, expected, "before the pass: {listed}\nafter it: {v}");
    let now = knoggin_state::system_clock()();
    for item in items
        .iter()
        .filter(|i| older.iter().any(|n| i["name"] == n.as_str()))
    {
        if item["name"] == undo.as_str() {
            assert_eq!(item["retainedBecause"], "undo", "{item}");
        }
        if item["name"] == replaced.as_str() {
            assert_eq!(item["retainedBecause"], "before_restore", "{item}");
        }
        assert_eq!(item["holdsForgotten"], true, "{item}");
        let at = knoggin_core::Timestamp::parse_rfc3339(item["removeAt"].as_str().unwrap())
            .unwrap()
            .millis();
        let hours = (at - now) / 3_600_000;
        assert!((23..=25).contains(&hours), "{item}");
        assert_eq!(item["removeBecause"], "forget", "{item}");
    }
    assert_eq!(bucket_snapshots(&s, &u.personal), names);
}

/// The store's snapshot names, sorted, from the bucket itself: the bundled bucket's own
/// directory listing, read from a probe on the bucket's network.
fn bucket_snapshots(s: &Stack, store: &str) -> Vec<String> {
    let out = s.probe(
        &s.network("bucket"),
        &format!(
            "wget -q -O- --header 'Accept: application/json' \
             'http://s3:8888/buckets/knoggin/stores/{store}/snap/?limit=10000'"
        ),
    );
    let mut names: Vec<String> = out
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
        .filter_map(|word| knoggin_core::snapshot::SnapshotName::from_file_name(word).ok())
        .map(|n| n.to_string())
        .collect();
    names.sort();
    names.dedup();
    assert!(!names.is_empty(), "the bucket lists no snapshot: {out}");
    names
}

/// With sign-in on, no allow-list and open sign-up not chosen, a router started on the stack's
/// own database and bucket exits with code 1 and says that nobody may use sign-in.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn a_router_with_sign_in_and_nobody_allowed_exits_1_and_says_so() {
    let s = Stack::up().await;
    let name = format!("{}-router-nobody", s.project);
    let run = s.compose(&[
        "run",
        "-T",
        "--no-deps",
        "--name",
        &name,
        "-e",
        "KNOGGIN_AUTH__ALLOWED_EMAIL_DOMAINS=",
        "-e",
        "KNOGGIN_AUTH__ALLOWED_EMAILS=",
        "router",
    ]);
    let log = text(&docker(&["logs", &name]));
    let _ = docker(&["rm", "-f", &name]);
    assert_eq!(run.status.code(), Some(1), "{}{log}", text(&run));
    assert!(
        log.contains("sign-in is on but nobody may use it"),
        "{}{log}",
        text(&run)
    );
}
