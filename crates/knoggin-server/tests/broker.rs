// SPDX-License-Identifier: AGPL-3.0-only
//! The broker in process, called the way a container calls it: its routes, its limits and
//! the one-host blob route, and that no container reaches another user's stores, uses
//! another container's identity, or keeps working once replaced. The test
//! holds containers' tokens itself, as the fleet tests may.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use axum::body::Body;
use bytes::Bytes;
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use knoggin_core::snapshot::SnapshotName;
use knoggin_core::{StoreId, Timestamp};
use knoggin_crypto::container::{self, Header};
use knoggin_crypto::testing::seal_to_vec;
use knoggin_crypto::{DataKey, KeyScope, WrappedKey};
use knoggin_server::broker::api::{OpenAnswer, UploadLink, paths};
use knoggin_server::link::write_container_call;
use knoggin_server::storage::names;
use knoggin_state::record::{AbandonedRange, Lease, LeaseState, Newest, ParkReason, Restore, Slot};
use knoggin_state::{Cond, StateError};
use support::{Account, Options, Rig};
use uuid::Uuid;

/// A container identity with a warm lease of `slot` at 127.0.0.1, the test's own address.
async fn warm_lease(rig: &Rig, slot: Slot, generation: u64) -> Uuid {
    let id = Uuid::now_v7();
    let old = rig.leases.get(slot).await.unwrap();
    let mut lease = old.as_ref().map(|l| l.value.clone()).unwrap_or_default();
    lease.generation = generation;
    lease.container_id = Some(id);
    lease.address = Some("127.0.0.1:8443".into());
    lease.set_state(LeaseState::Warm, rig.clock.now());
    let cond = old.map_or(Cond::Absent, |l| l.cond());
    rig.leases.put(slot, &lease, cond).await.unwrap();
    id
}

fn put(rig: &Rig, store: StoreId, g: u64, s: u64, bytes: &'static [u8]) -> String {
    let key = names::snapshot_key(store, SnapshotName::new(g, s).unwrap());
    rig.storage.insert(
        &key,
        Bytes::from_static(bytes),
        Timestamp::from_millis(rig.clock.now()),
    );
    key
}

/// A snapshot of `store` at `(g, s)` as a container writes it: sealed under a new data key
/// made for that store and generation, which its header carries. Returns that key.
async fn put_sealed(rig: &Rig, store: StoreId, g: u64, s: u64, content: Vec<u8>) -> DataKey {
    let (key, wrapped) = rig
        .keys
        .generate(KeyScope {
            store,
            generation: g,
        })
        .await
        .unwrap();
    let header = Header::new(store, g, s, 0, 1, wrapped);
    put_bytes(rig, store, g, s, seal_to_vec(header, key.clone(), content));
    key
}

fn put_bytes(rig: &Rig, store: StoreId, g: u64, s: u64, bytes: Vec<u8>) {
    let key = names::snapshot_key(store, SnapshotName::new(g, s).unwrap());
    rig.storage
        .insert(&key, bytes, Timestamp::from_millis(rig.clock.now()));
}

/// The write key of an open answer, wrapped.
fn wrapped_of(answer: &OpenAnswer) -> WrappedKey {
    use base64::Engine as _;
    WrappedKey {
        kek_id: answer.kek_id.clone(),
        blob: base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&answer.wrapped_key)
            .unwrap(),
    }
}

/// A restore of `(g, s)` asked for at `now`, with no forget since and no yes to undo one.
fn restore_of(g: u64, s: u64, now: i64) -> Restore {
    Restore {
        target: Newest {
            generation: g,
            sequence: s,
        },
        forget_epoch: 0,
        undo_forgets: false,
        requested_ms: now,
        opened_after: None,
    }
}

fn code(body: &Bytes) -> (String, Option<String>) {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    (
        v["error"]["code"].as_str().unwrap().to_owned(),
        v["error"]["reason"].as_str().map(str::to_owned),
    )
}

async fn open(rig: &Rig, id: Uuid, a: Account, body: &str) -> (StatusCode, Bytes) {
    let (status, _, bytes) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::open(a.store),
            body.to_owned(),
        )
        .await;
    (status, bytes)
}

#[tokio::test]
async fn every_call_proves_its_container_and_its_lease() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let g = rig.generation();
    let id_a = warm_lease(&rig, a.slot(), g).await;
    let id_b = warm_lease(&rig, b.slot(), g).await;
    let (status, _) = open(&rig, id_a, a, "").await;
    assert_eq!(status, StatusCode::OK);

    let send = |launch_of: Uuid, slot: Slot, named: Uuid, path: String| {
        let rig = &rig;
        async move {
            let mut req = http::Request::post(format!("{}{path}", rig.router_url))
                .body(Body::from("{}"))
                .unwrap();
            write_container_call(
                req.headers_mut(),
                &rig.secret.launch_secret(launch_of),
                slot,
                named,
            );
            let answer = rig.broker_client().request(req).await.unwrap();
            let status = answer.status();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (status, body)
        }
    };
    // A wrong token: B's launch secret naming A's container.
    let (status, body) = send(id_b, a.slot(), id_a, paths::open(a.store)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body).0, "lease_lost");
    // No container uses another's identity: A's user with B's whole valid identity; A's lease names
    // another container.
    let (status, body) = send(id_b, a.slot(), id_b, paths::open(a.store)).await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::CONFLICT, "lease_lost")
    );
    // No container reaches another user's stores: B's container asks for A's store on
    // every store route.
    for path in [
        paths::open(a.store),
        paths::snapshots(a.store),
        paths::commit(a.store, 1),
    ] {
        let (status, _, body) = rig
            .broker_call(
                id_b,
                b.slot(),
                Method::POST,
                &path,
                r#"{"sequence":1,"sizeBytes":1}"#,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(code(&body).0, "not_found");
    }
    // No protocol header: `internal`.
    let mut bare = http::Request::post(format!("{}{}", rig.router_url, paths::open(a.store)))
        .body(Body::empty())
        .unwrap();
    write_container_call(
        bare.headers_mut(),
        &rig.secret.launch_secret(id_a),
        a.slot(),
        id_a,
    );
    bare.headers_mut().remove("knoggin-protocol");
    let answer = rig.broker_client().request(bare).await.unwrap();
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
    // Malformed requests.
    let bad = |path: String, body: &'static str| {
        let rig = &rig;
        async move {
            rig.broker_call(id_a, a.slot(), Method::POST, &path, body)
                .await
                .0
        }
    };
    assert_eq!(
        bad("/internal/v1/stores/not-a-uuid/open".into(), "").await,
        StatusCode::BAD_REQUEST
    );
    let huge = r#"{"sequence":1,"sizeBytes":1000000000000}"#;
    assert_eq!(
        bad(paths::snapshots(a.store), huge).await,
        StatusCode::BAD_REQUEST
    );
    let far = r#"{"sequence":10000000000,"sizeBytes":1}"#;
    assert_eq!(
        bad(paths::snapshots(a.store), far).await,
        StatusCode::BAD_REQUEST
    );
    let commit = r#"{"memoryCount":1,"namespaceCount":1,"sizeBytes":1}"#;
    assert_eq!(
        bad(
            format!(
                "/internal/v1/stores/{}/snapshots/10000000000/commit",
                a.store
            ),
            commit
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        bad(paths::open(a.store), r#"{"unknown":1}"#).await,
        StatusCode::BAD_REQUEST
    );
    // A public route on the internal listener.
    let (status, _, _) = rig
        .broker_call(id_a, a.slot(), Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The blob route is off without one host... and on here.
    assert_ne!(
        rig.broker_call(
            id_a,
            a.slot(),
            Method::GET,
            "/internal/v1/blob/x",
            Body::empty()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Once the lease names another container, the old one gets lease_lost.
    let _new = warm_lease(&rig, a.slot(), g + 1).await;
    let (status, body) = open(&rig, id_a, a, "").await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::CONFLICT, "lease_lost")
    );
    // And a parked lease names no one.
    let mut lease: Lease = rig.lease_of(b.slot()).await;
    lease.set_state(LeaseState::Parked, rig.clock.now());
    rig.leases.put(b.slot(), &lease, Cond::Any).await.unwrap();
    let b_open = rig
        .broker_call(id_b, b.slot(), Method::POST, &paths::open(b.store), "")
        .await;
    assert_eq!(b_open.0, StatusCode::CONFLICT);

    // A valid identity from another address than the lease's.
    if cfg!(target_os = "linux") {
        let id_c = warm_lease(&rig, b.slot(), g).await;
        let client = knoggin_server::link::router_client::<Body>(
            rig.router_pin,
            Some(std::net::IpAddr::from([127, 0, 0, 2])),
        )
        .unwrap();
        let mut req = http::Request::post(format!("{}{}", rig.router_url, paths::open(b.store)))
            .body(Body::empty())
            .unwrap();
        write_container_call(
            req.headers_mut(),
            &rig.secret.launch_secret(id_c),
            b.slot(),
            id_c,
        );
        let answer = client.request(req).await.unwrap();
        assert_eq!(answer.status(), StatusCode::CONFLICT);
    } else {
        println!("skipped: only Linux gives every 127.0.0.x to a test without setup");
    }
}

#[tokio::test]
async fn open_picks_the_snapshot_the_rules_name() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    // A new store.
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!((answer.generation, answer.next_sequence), (g, 1));
    assert!(answer.snapshot.is_none() && !answer.restore);
    assert!(answer.read_key.is_none());
    let scope = KeyScope {
        store: a.store,
        generation: g,
    };
    let key = rig.keys.unwrap(scope, &wrapped_of(&answer)).await.unwrap();
    assert_eq!(*answer.data_key.0, *key.to_base64url());

    // The newest, the next sequence under the lease's generation, and the fall-back.
    put(&rig, a.store, g - 1, 5, b"old");
    put(&rig, a.store, g, 1, b"one");
    put(&rig, a.store, g, 3, b"three");
    let (_, body) = open(&rig, id, a, "").await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    let link = answer.snapshot.unwrap();
    assert_eq!((link.generation, link.sequence, link.size_bytes), (g, 3, 5));
    assert_eq!(answer.next_sequence, 4);
    // A path of the blob route, with no host: each container sends it to its own router
    // address.
    assert!(link.url.starts_with(paths::BLOB_PREFIX), "{}", link.url);
    let after = format!(r#"{{"after":{{"generation":{g},"sequence":3}}}}"#);
    let (_, body) = open(&rig, id, a, &after).await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.snapshot.unwrap().sequence, 1);

    // Never below the recorded newest.
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(knoggin_state::record::Newest {
                generation: g,
                sequence: 3,
            });
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = open(&rig, id, a, &after).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(code(&body).1.as_deref(), Some("snapshot_unreadable"));

    // A restore below the recorded newest opens, with `restore`.
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(restore_of(g, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert!(answer.restore);
    assert_eq!(answer.snapshot.unwrap().sequence, 1);
    rig.stores
        .update(a.user, a.store, |r| {
            r.restore = None;
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();

    // The recorded newest is missing: locked, nothing older is served.
    rig.storage.remove(&names::snapshot_key(
        a.store,
        SnapshotName::new(g, 3).unwrap(),
    ));
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(code(&body).1.as_deref(), Some("snapshot_unreadable"));

    // A name above the lease's generation locks the store; once real time has passed it,
    // the lease is asked to park for `lifetime` and the open waits for the next claim.
    let b = rig.account().await;
    let id_b = warm_lease(&rig, b.slot(), g).await;
    put(&rig, b.store, g + 5, 1, b"ahead");
    let (status, body) = open(&rig, id_b, b, "").await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::LOCKED, Some("snapshot_unreadable"))
    );
    assert_eq!(rig.lease_of(b.slot()).await.park_requested(), None);
    rig.clock.advance(6_000);
    let (status, body) = open(&rig, id_b, b, "").await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
    assert_eq!(
        rig.lease_of(b.slot()).await.park_requested(),
        Some(ParkReason::Lifetime)
    );
    assert!(
        rig.asked
            .lock()
            .unwrap()
            .contains(&(b.slot(), ParkReason::Lifetime)),
        "the container is asked at once"
    );

    // A snapshot whose header names a master key the key set lacks.
    let c = rig.account().await;
    let id_c = warm_lease(&rig, c.slot(), g).await;
    let unknown = WrappedKey {
        kek_id: "local:00000000000000ff".into(),
        blob: vec![0; 60],
    };
    let header = Header::new(c.store, g, 1, 0, 1, unknown);
    let sealed = seal_to_vec(header, DataKey::from_bytes([1; 32]), b"x".to_vec());
    put_bytes(&rig, c.store, g, 1, sealed);
    let (status, body) = open(&rig, id_c, c, "").await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::LOCKED, Some("master_key_missing"))
    );
}

#[tokio::test]
async fn open_answers_a_new_data_key_every_time() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    let first = opened(&open(&rig, id, a, "").await.1);
    let second = opened(&open(&rig, id, a, "").await.1);
    assert_ne!(*first.data_key.0, *second.data_key.0);
    assert_ne!(first.wrapped_key, second.wrapped_key);
    let scope = |store, generation| KeyScope { store, generation };
    for answer in [&first, &second] {
        let wrapped = wrapped_of(answer);
        let key = rig.keys.unwrap(scope(a.store, g), &wrapped).await.unwrap();
        assert_eq!(*answer.data_key.0, *key.to_base64url());
        // Made for this store and this lease's generation only.
        assert!(
            rig.keys
                .unwrap(scope(a.store, g + 1), &wrapped)
                .await
                .is_err()
        );
        assert!(rig.keys.unwrap(scope(b.store, g), &wrapped).await.is_err());
    }
    // The record holds no key: nothing in it changes from one open to the next.
    let before = rig.stores.get(a.store).await.unwrap().unwrap().value;
    open(&rig, id, a, "").await;
    assert_eq!(
        rig.stores.get(a.store).await.unwrap().unwrap().value,
        before
    );
}

#[tokio::test]
async fn the_read_key_opens_the_chosen_snapshot() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let old = put_sealed(&rig, a.store, g - 7, 1, b"older".to_vec()).await;
    let newest = put_sealed(&rig, a.store, g - 2, 4, b"newest".to_vec()).await;
    let id = warm_lease(&rig, a.slot(), g).await;
    for (body, want, content) in [
        (String::new(), &newest, &b"newest"[..]),
        (
            format!(r#"{{"after":{{"generation":{},"sequence":4}}}}"#, g - 2),
            &old,
            &b"older"[..],
        ),
    ] {
        let (status, bytes) = open(&rig, id, a, &body).await;
        assert_eq!(status, StatusCode::OK);
        let answer = opened(&bytes);
        let read = answer.read_key.as_ref().expect("a read key");
        assert_eq!(*read.0, *want.to_base64url());
        // It opens the snapshot the answer links, as the container downloads it.
        let link = answer.snapshot.unwrap();
        let (status, sealed) = send_link(
            &rig,
            id,
            a.slot(),
            Method::GET,
            &link.url,
            &link.headers,
            b"",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (header, n) = container::read_header(&sealed).unwrap();
        let key = DataKey::from_base64url(&read.0).unwrap();
        let read_back = container::open(&header, &key, &sealed[n..], u64::MAX).unwrap();
        assert_eq!(read_back, content);
        // The key to write with is another one.
        assert_ne!(*answer.data_key.0, *read.0);
    }
}

#[tokio::test]
async fn the_router_reads_only_the_header_range() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    put_sealed(&rig, a.store, g, 1, vec![7; 200 * 1024]).await;
    let object = names::snapshot_key(a.store, SnapshotName::new(g, 1).unwrap());
    let id = warm_lease(&rig, a.slot(), g).await;
    let answer = opened(&open(&rig, id, a, "").await.1);
    assert!(answer.read_key.is_some());
    let reads: Vec<_> = rig
        .storage
        .seen()
        .into_iter()
        .filter(|r| r.key == object)
        .map(|r| (r.method, r.range, r.status))
        .collect();
    assert_eq!(
        reads,
        [("GET".to_owned(), Some("bytes=0-4095".to_owned()), 206)]
    );
}

#[tokio::test]
async fn a_header_from_another_store_gives_no_read_key() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    let no_read_key = || async {
        let (status, body) = open(&rig, id, a, "").await;
        assert_eq!(status, StatusCode::OK);
        let answer = opened(&body);
        assert!(answer.snapshot.is_some());
        answer.read_key.is_none()
    };
    // B's snapshot, copied under A's name: its header names B.
    put_sealed(&rig, b.store, g - 1, 1, b"b's".to_vec()).await;
    let b_key = names::snapshot_key(b.store, SnapshotName::new(g - 1, 1).unwrap());
    put_bytes(
        &rig,
        a.store,
        g - 1,
        1,
        rig.storage.get(&b_key).unwrap().to_vec(),
    );
    assert!(no_read_key().await, "another store");
    // A's own snapshot under another sequence of A.
    put_sealed(&rig, a.store, g - 1, 2, b"a's".to_vec()).await;
    let a_key = names::snapshot_key(a.store, SnapshotName::new(g - 1, 2).unwrap());
    put_bytes(
        &rig,
        a.store,
        g - 1,
        3,
        rig.storage.get(&a_key).unwrap().to_vec(),
    );
    assert!(no_read_key().await, "another sequence");
    // A header that names the snapshot but holds a key made for another generation.
    let (key, wrapped) = rig
        .keys
        .generate(KeyScope {
            store: a.store,
            generation: g - 9,
        })
        .await
        .unwrap();
    let header = Header::new(a.store, g - 1, 4, 0, 1, wrapped);
    put_bytes(
        &rig,
        a.store,
        g - 1,
        4,
        seal_to_vec(header, key, b"x".to_vec()),
    );
    assert!(no_read_key().await, "a key of another generation");
    // Not a snapshot at all.
    put_bytes(&rig, a.store, g - 1, 5, Vec::new());
    assert!(no_read_key().await, "an empty object");
    // The bucket down: an outage, never an unreadable snapshot.
    rig.storage
        .set_fault(knoggin_server::storage::Fault::Answer(500))
        .await
        .unwrap();
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
}

async fn upload_link(
    rig: &Rig,
    id: Uuid,
    a: Account,
    sequence: u64,
    len: u64,
) -> (StatusCode, Bytes) {
    let body = format!(r#"{{"sequence":{sequence},"sizeBytes":{len}}}"#);
    let (status, _, bytes) = rig
        .broker_call(id, a.slot(), Method::POST, &paths::snapshots(a.store), body)
        .await;
    (status, bytes)
}

/// Sends a signed request over the link with `id`'s identity, as a container does: a link
/// of the blob route goes to the router.
async fn send_link(
    rig: &Rig,
    id: Uuid,
    slot: Slot,
    method: Method,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    body: &[u8],
) -> (StatusCode, Bytes) {
    let url = if url.starts_with(paths::BLOB_PREFIX) {
        format!("{}{url}", rig.router_url)
    } else {
        url.to_owned()
    };
    let mut req = http::Request::builder()
        .method(method)
        .uri(url)
        .body(Body::from(body.to_vec()))
        .unwrap();
    for (n, v) in headers {
        req.headers_mut().insert(
            http::HeaderName::from_bytes(n.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    write_container_call(req.headers_mut(), &rig.secret.launch_secret(id), slot, id);
    let answer = rig.broker_client().request(req).await.unwrap();
    let status = answer.status();
    (
        status,
        answer.into_body().collect().await.unwrap().to_bytes(),
    )
}

#[tokio::test]
async fn uploads_are_create_only_commits_only_raise_newest_and_the_budget_holds() {
    const BUDGET: u64 = 100;
    let rig = Rig::start(Options {
        upload_bytes_per_hour: BUDGET,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    // Only the container that opened a store may save it.
    assert_eq!(
        upload_link(&rig, id, a, 2, 5).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    let (status, body) = upload_link(&rig, id, a, 2, 5).await;
    assert_eq!(status, StatusCode::OK);
    let link: UploadLink = serde_json::from_slice(&body).unwrap();
    assert_eq!(link.method, "PUT");
    assert_eq!(link.headers["content-length"], "5");
    assert_eq!(link.headers["if-none-match"], "*");
    assert!(link.url.contains("x-id=PutObject"));
    assert!(link.expires_at.ends_with('Z'));
    let (status, _) = send_link(
        &rig,
        id,
        a.slot(),
        Method::PUT,
        &link.url,
        &link.headers,
        b"hello",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let key = names::snapshot_key(a.store, SnapshotName::new(g, 2).unwrap());
    assert_eq!(rig.storage.get(&key).unwrap(), Bytes::from_static(b"hello"));
    // The same link again: the name is taken.
    let (status, _) = send_link(
        &rig,
        id,
        a.slot(),
        Method::PUT,
        &link.url,
        &link.headers,
        b"again",
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);

    // Commits.
    let restore = SnapshotName::new(g - 1, 1).unwrap().to_string();
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let commit = |sequence: u64, body: String| {
        let rig = &rig;
        async move {
            rig.broker_call(
                id,
                a.slot(),
                Method::POST,
                &paths::commit(a.store, sequence),
                body,
            )
            .await
        }
    };
    let body = format!(
        r#"{{"memoryCount":7,"namespaceCount":2,"lastWriteAt":"2026-11-23T10:15:30.123Z","lastWriteClient":"claude","sizeBytes":5,"restored":"{restore}"}}"#
    );
    assert_eq!(commit(2, body).await.0, StatusCode::OK);
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        record.newest.map(|n| (n.generation, n.sequence)),
        Some((g, 2))
    );
    assert_eq!((record.memory_count, record.namespace_count), (7, 2));
    assert_eq!(record.last_write_client.unwrap().expose(), "claude");
    assert_eq!(record.restore, None);
    // A lower name is answered as done and changes nothing.
    let lower = r#"{"memoryCount":1,"namespaceCount":1,"sizeBytes":5}"#.to_owned();
    assert_eq!(commit(1, lower).await.0, StatusCode::OK);
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        (record.newest.unwrap().sequence, record.memory_count),
        (2, 7)
    );
    // Bounds.
    let many = r#"{"memoryCount":1000000001,"namespaceCount":1,"sizeBytes":5}"#.to_owned();
    assert_eq!(commit(3, many).await.0, StatusCode::BAD_REQUEST);
    let long = format!(
        r#"{{"memoryCount":1,"namespaceCount":1,"sizeBytes":5,"lastWriteAt":"2026-11-23T10:15:30.123Z","lastWriteClient":"{}"}}"#,
        "c".repeat(65)
    );
    assert_eq!(commit(3, long).await.0, StatusCode::BAD_REQUEST);

    // The hourly upload budget: 5 of 100 bytes used.
    let (status, body) = upload_link(&rig, id, a, 3, 96).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        code(&body),
        ("rate_limited".into(), Some("upload_budget".into()))
    );
    assert_eq!(upload_link(&rig, id, a, 3, 95).await.0, StatusCode::OK);
    rig.clock.advance(3_600_000);
    assert_eq!(upload_link(&rig, id, a, 4, 96).await.0, StatusCode::OK);

    // A deleted store: 410 on every route.
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let body = r#"{"memoryCount":1,"namespaceCount":1,"sizeBytes":5}"#.to_owned();
    let (status, _, body) = commit(5, body).await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::GONE, "store_deleting")
    );
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::GONE);
}

#[tokio::test]
async fn the_blob_route_forwards_only_the_callers_own_objects_and_signed_headers() {
    let rig = Rig::start(Options {
        upload_bytes_per_hour: 1_000,
        ..Options::default()
    })
    .await;
    let (a, b) = (rig.account().await, rig.account().await);
    let g = rig.generation();
    let id_a = warm_lease(&rig, a.slot(), g).await;
    let id_b = warm_lease(&rig, b.slot(), g).await;
    let key = put(&rig, a.store, g, 1, b"snapshot bytes");
    let (_, body) = open(&rig, id_a, a, "").await;
    let link = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .snapshot
        .unwrap();
    let mut extra = link.headers.clone();
    extra.insert("x-extra".into(), "1".into());
    let (status, bytes) =
        send_link(&rig, id_a, a.slot(), Method::GET, &link.url, &extra, b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, Bytes::from_static(b"snapshot bytes"));
    let seen = rig.storage.seen();
    let last = seen.last().unwrap();
    assert_eq!(last.key, key);
    for name in &last.header_names {
        assert!(
            ["host", "accept", "user-agent"].contains(&name.as_str()),
            "{name} reached the bucket"
        );
    }

    // B's container with a link to A's object: refused before the bucket.
    let (status, _) = send_link(
        &rig,
        id_b,
        b.slot(),
        Method::GET,
        &link.url,
        &link.headers,
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (path, query) = link.url.split_once('?').unwrap();
    let prefix = paths::BLOB_PREFIX;
    let at = |p: &str, q: &str| format!("{prefix}{p}?{q}");
    let raw = path.strip_prefix(prefix).unwrap();
    for (bad, why) in [
        (
            at(&raw.replace("/snap/", "/snap/../snap/"), query),
            "dot segments",
        ),
        (
            at(&raw.replace("/snap/", "%2Fsnap/"), query),
            "encoded slash",
        ),
        (
            at(&raw.replace("/snap/", "%252Fsnap/"), query),
            "encoded twice",
        ),
        (at(&format!("{raw}%3F"), query), "encoded ?"),
        (at(&format!("{raw}%23"), query), "encoded #"),
        (at(&raw.replace("/snap/", "%5Csnap/"), query), "backslash"),
        (at(raw, &format!("{query}&extra=1")), "extra parameter"),
        (
            at(raw, &format!("{query}&X-Amz-Date=20260101T000000Z")),
            "repeated parameter",
        ),
        (
            at(raw, &query.replace("GetObject", "PutObject")),
            "x-id of another method",
        ),
    ] {
        let (status, _) =
            send_link(&rig, id_a, a.slot(), Method::GET, &bad, &link.headers, b"").await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{why}: {status}"
        );
    }
    assert_eq!(
        rig.storage.seen().len(),
        seen.len(),
        "nothing more reached the bucket"
    );

    // Uploads: the signed length or nothing.
    let (_, body) = upload_link(&rig, id_a, a, 2, 5).await;
    let up: UploadLink = serde_json::from_slice(&body).unwrap();
    let mut longer = up.headers.clone();
    longer.insert("content-length".into(), "6".into());
    let (status, body) = send_link(
        &rig,
        id_a,
        a.slot(),
        Method::PUT,
        &up.url,
        &longer,
        b"sixsix",
    )
    .await;
    assert_eq!(
        rig.storage.seen().last().unwrap().status,
        403,
        "the bucket refuses another length"
    );
    // A bucket's refusal reaches the container as the broker's own `unavailable`.
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
    let mut chunked = http::Request::put(format!("{}{}", rig.router_url, up.url))
        .header("if-none-match", "*")
        .body(Body::from_stream(futures_util::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(b"12345"))
        })))
        .unwrap();
    write_container_call(
        chunked.headers_mut(),
        &rig.secret.launch_secret(id_a),
        a.slot(),
        id_a,
    );
    let answer = rig.broker_client().request(chunked).await.unwrap();
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "no length");
    let mut over = up.headers.clone();
    over.insert("content-length".into(), (u64::MAX / 4).to_string());
    let pending = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
    let mut req = http::Request::put(format!("{}{}", rig.router_url, up.url))
        .body(Body::from_stream(pending))
        .unwrap();
    for (n, v) in &over {
        req.headers_mut().insert(
            http::HeaderName::from_bytes(n.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    write_container_call(
        req.headers_mut(),
        &rig.secret.launch_secret(id_a),
        a.slot(),
        id_a,
    );
    let answer = rig.broker_client().request(req).await.unwrap();
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "over the bound");

    // Downloads beyond the hourly budget (1,000 bytes; 14 used).
    rig.storage.insert(
        &names::snapshot_key(a.store, SnapshotName::new(g, 3).unwrap()),
        vec![0u8; 1_000],
        Timestamp::from_millis(rig.clock.now()),
    );
    let (_, body) = open(&rig, id_a, a, "").await;
    let big = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .snapshot
        .unwrap();
    let (status, _) = send_link(
        &rig,
        id_a,
        a.slot(),
        Method::GET,
        &big.url,
        &big.headers,
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_link(
        &rig,
        id_a,
        a.slot(),
        Method::GET,
        &big.url,
        &big.headers,
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // A replaced container with a link that is still valid.
    let _next = warm_lease(&rig, a.slot(), g + 1).await;
    let (status, _) = send_link(
        &rig,
        id_a,
        a.slot(),
        Method::GET,
        &link.url,
        &link.headers,
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// No container reaches another user's stores on the blob route: another user's container, with its
/// own valid lease, holding valid links to A's objects, is refused with `not_found` before anything
/// reaches the bucket, for a download and an upload alike.
#[tokio::test]
async fn the_blob_route_refuses_another_users_objects_before_the_bucket() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let g = rig.generation();
    let id_a = warm_lease(&rig, a.slot(), g).await;
    let id_b = warm_lease(&rig, b.slot(), g).await;
    let key = put(&rig, a.store, g, 1, b"a's snapshot");
    let (_, body) = open(&rig, id_a, a, "").await;
    let get = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .snapshot
        .unwrap();
    let (_, body) = upload_link(&rig, id_a, a, 2, 3).await;
    let up: UploadLink = serde_json::from_slice(&body).unwrap();
    let keys = rig.storage.keys();
    let seen = rig.storage.seen().len();
    for (method, url, headers, bytes) in [
        (Method::GET, &get.url, &get.headers, &b""[..]),
        (Method::PUT, &up.url, &up.headers, &b"b's"[..]),
    ] {
        let (status, body) =
            send_link(&rig, id_b, b.slot(), method.clone(), url, headers, bytes).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::NOT_FOUND, ("not_found".to_owned(), None)),
            "{method}"
        );
    }
    assert_eq!(rig.storage.seen().len(), seen, "nothing reached the bucket");
    assert_eq!(rig.storage.keys(), keys, "no object was written");
    assert_eq!(
        rig.storage.get(&key).unwrap(),
        Bytes::from_static(b"a's snapshot")
    );
}

#[tokio::test]
async fn the_blob_route_answers_a_bucket_refusal_as_unavailable() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    put(&rig, a.store, g, 1, b"x");
    let (_, body) = open(&rig, id, a, "").await;
    let get = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .snapshot
        .unwrap();
    let (_, body) = upload_link(&rig, id, a, 2, 1).await;
    let up: UploadLink = serde_json::from_slice(&body).unwrap();
    for bucket in [404, 410, 409, 500] {
        rig.storage
            .set_fault(knoggin_server::storage::Fault::Answer(bucket))
            .await
            .unwrap();
        for (method, url, headers, bytes) in [
            (Method::GET, &get.url, &get.headers, &b""[..]),
            (Method::PUT, &up.url, &up.headers, &b"y"[..]),
        ] {
            let (status, body) = send_link(&rig, id, a.slot(), method, url, headers, bytes).await;
            assert_eq!(
                (status, code(&body).0.as_str()),
                (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
                "{bucket}"
            );
            assert_eq!(rig.storage.seen().last().unwrap().status, bucket);
        }
    }
    // A 412 (the name exists) is passed on: the container takes the next sequence.
    rig.storage
        .set_fault(knoggin_server::storage::Fault::None)
        .await
        .unwrap();
    let (_, body) = upload_link(&rig, id, a, 1, 1).await;
    let taken: UploadLink = serde_json::from_slice(&body).unwrap();
    let (status, _) = send_link(
        &rig,
        id,
        a.slot(),
        Method::PUT,
        &taken.url,
        &taken.headers,
        b"z",
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn without_one_host_there_is_no_blob_route() {
    let rig = Rig::start(Options {
        one_host: false,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    let key = put(&rig, a.store, rig.generation(), 1, b"x");
    let (_, body) = open(&rig, id, a, "").await;
    let link = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .snapshot
        .unwrap();
    assert!(link.url.starts_with(&rig.storage.endpoint()));
    let (status, _, _) = rig
        .broker_call(
            id,
            a.slot(),
            Method::GET,
            &format!("{}{key}", paths::BLOB_PREFIX),
            Body::empty(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A leaked launch secret used from another address than the lease's is refused before
/// it takes one of that container's calls, so it cannot use up the container's quota.
#[tokio::test]
async fn calls_from_another_address_take_nothing_of_the_containers_limits() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    // The container lives at another address; the test, at 127.0.0.1, holds its secret.
    let mut lease = rig.lease_of(a.slot()).await;
    lease.address = Some("10.9.9.9:8443".into());
    rig.leases.put(a.slot(), &lease, Cond::Any).await.unwrap();
    for _ in 0..610 {
        assert_eq!(open(&rig, id, a, "").await.0, StatusCode::CONFLICT);
    }
    // The real container's call (its address now matches) is served, not 429.
    lease.address = Some("127.0.0.1:8443".into());
    rig.leases.put(a.slot(), &lease, Cond::Any).await.unwrap();
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
}

#[tokio::test]
async fn parked_runs_mark_gone_and_ends_the_lease() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    let (status, _, _) = rig
        .broker_call(id, a.slot(), Method::POST, paths::PARKED, Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(*rig.parked.lock().unwrap(), [id]);
    assert_eq!(rig.lease_of(a.slot()).await.state, LeaseState::Parked);
    // From then on nothing is signed for it.
    assert_eq!(upload_link(&rig, id, a, 1, 1).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_peer_with_bad_tokens_is_cut_off() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    let call = |as_id: Uuid| {
        // Each on a new connection, as a flood of handshakes would be.
        let client = knoggin_server::link::router_client::<Body>(rig.router_pin, None).unwrap();
        let mut req = http::Request::post(format!("{}{}", rig.router_url, paths::open(a.store)))
            .body(Body::empty())
            .unwrap();
        write_container_call(
            req.headers_mut(),
            &rig.secret.launch_secret(as_id),
            a.slot(),
            id,
        );
        async move { client.request(req).await.map(|r| r.status()) }
    };
    // A connection opened before the refusal.
    let (status, _) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    for _ in 0..5 {
        assert_eq!(call(Uuid::now_v7()).await.unwrap(), StatusCode::CONFLICT);
    }
    assert!(
        call(id).await.is_err(),
        "the address is refused for a minute, even with a valid token"
    );
    // The connection it already holds is served nothing more either.
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
}

/// `open` of `store` with `id`'s identity naming `slot`.
async fn open_as(rig: &Rig, id: Uuid, slot: Slot, store: StoreId) -> (StatusCode, Bytes) {
    let (status, _, bytes) = rig
        .broker_call(id, slot, Method::POST, &paths::open(store), "")
        .await;
    (status, bytes)
}

/// A snapshot object put in the bucket, then its `commit` with `id`'s identity.
async fn commit_as(
    rig: &Rig,
    id: Uuid,
    slot: Slot,
    store: StoreId,
    name: (u64, u64),
) -> (StatusCode, Bytes) {
    put(rig, store, name.0, name.1, b"saved");
    let body = r#"{"memoryCount":1,"namespaceCount":1,"sizeBytes":5}"#;
    let (status, _, bytes) = rig
        .broker_call(id, slot, Method::POST, &paths::commit(store, name.1), body)
        .await;
    (status, bytes)
}

fn opened(body: &Bytes) -> OpenAnswer {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn a_user_container_opens_normal_stores_only() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let normal = rig.app(a.user, "normal").await;
    let isolated = rig.app(a.user, "isolated").await;
    let shared = rig.app(a.user, "shared").await;
    rig.set_slot_flags(isolated, true, false).await;
    rig.set_slot_flags(shared, false, true).await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    for store in [a.store, normal] {
        assert_eq!(open_as(&rig, id, a.slot(), store).await.0, StatusCode::OK);
    }
    for store in [isolated, shared] {
        let (status, body) = open_as(&rig, id, a.slot(), store).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::NOT_FOUND, ("not_found".to_owned(), None)),
            "the same answer as an unknown store"
        );
    }
    // Another user's container gets nothing of a's.
    let b = rig.account().await;
    let id_b = warm_lease(&rig, b.slot(), rig.generation()).await;
    for store in [a.store, normal, isolated, shared] {
        assert_eq!(
            open_as(&rig, id_b, b.slot(), store).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn an_isolated_container_opens_only_its_app() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let normal = rig.app(a.user, "normal").await;
    let x = rig.app(a.user, "x").await;
    let y = rig.app(a.user, "y").await;
    rig.set_slot_flags(x, true, false).await;
    rig.set_slot_flags(y, true, false).await;
    let slot = Slot::Store(x);
    let id = warm_lease(&rig, slot, rig.generation()).await;
    assert_eq!(open_as(&rig, id, slot, x).await.0, StatusCode::OK);
    for (case, store) in [a.store, normal, y].into_iter().enumerate() {
        let (status, body) = open_as(&rig, id, slot, store).await;
        assert_eq!(
            (status, code(&body).0.as_str()),
            (StatusCode::NOT_FOUND, "not_found"),
            "store {case}"
        );
    }
}

#[tokio::test]
async fn a_shared_app_is_opened_only_by_its_own_container() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let s = rig.app(a.user, "shared").await;
    rig.set_slot_flags(s, false, true).await;
    let other = rig.app(b.user, "another shared").await;
    rig.set_slot_flags(other, false, true).await;
    let g = rig.generation();
    let id_a = warm_lease(&rig, a.slot(), g).await;
    let id_b = warm_lease(&rig, b.slot(), g).await;
    let id_s = warm_lease(&rig, Slot::Store(s), g).await;
    let id_other = warm_lease(&rig, Slot::Store(other), g).await;
    // Neither the owner's container nor a member's, nor another app's own.
    assert_eq!(
        open_as(&rig, id_a, a.slot(), s).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        open_as(&rig, id_b, b.slot(), s).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        open_as(&rig, id_other, Slot::Store(other), s).await.0,
        StatusCode::NOT_FOUND
    );
    // And its own container gets no member's personal store.
    for store in [a.store, b.store] {
        assert_eq!(
            open_as(&rig, id_s, Slot::Store(s), store).await.0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        open_as(&rig, id_s, Slot::Store(s), s).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_container_cannot_name_another_slot() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let x = rig.app(a.user, "x").await;
    rig.set_slot_flags(x, true, false).await;
    let g = rig.generation();
    let id_user = warm_lease(&rig, a.slot(), g).await;
    let id_x = warm_lease(&rig, Slot::Store(x), g).await;
    // Each container's own token, naming the other's slot: that lease names another.
    for (id, named, store) in [
        (id_x, a.slot(), a.store),
        (id_user, Slot::Store(x), x),
        (id_x, Slot::Store(a.store), a.store),
    ] {
        let (status, body) = open_as(&rig, id, named, store).await;
        assert_eq!(
            (status, code(&body).0.as_str()),
            (StatusCode::CONFLICT, "lease_lost"),
            "{named}"
        );
    }
}

#[tokio::test]
async fn only_the_holder_saves_a_store() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let first = warm_lease(&rig, a.slot(), g).await;
    put(&rig, a.store, g, 1, b"saved");
    let (status, body) = open_as(&rig, first, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    let download = opened(&body).snapshot.unwrap();
    let (_, body) = upload_link(&rig, first, a, 2, 3).await;
    let upload: UploadLink = serde_json::from_slice(&body).unwrap();
    let holder = rig.stores.get(a.store).await.unwrap().unwrap().value.holder;
    assert_eq!(
        holder,
        Some(knoggin_state::record::Holder {
            slot: a.slot(),
            generation: g
        })
    );
    // A new container of the same slot, before it opened the store, holds nothing.
    let next = warm_lease(&rig, a.slot(), g + 1).await;
    let seen = rig.storage.seen().len();
    assert_eq!(
        upload_link(&rig, next, a, 1, 3).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = commit_as(&rig, next, a.slot(), a.store, (g + 1, 1)).await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    for (method, link, bytes) in [
        (Method::GET, (&download.url, &download.headers), &b""[..]),
        (Method::PUT, (&upload.url, &upload.headers), &b"abc"[..]),
    ] {
        let (status, _) =
            send_link(&rig, next, a.slot(), method.clone(), link.0, link.1, bytes).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
    assert_eq!(rig.storage.seen().len(), seen, "nothing reached the bucket");
    let newest = rig.stores.get(a.store).await.unwrap().unwrap().value.newest;
    assert_eq!(newest, None, "the refused commit changed nothing");
    // Once it opened the store, it saves.
    assert_eq!(
        open_as(&rig, next, a.slot(), a.store).await.0,
        StatusCode::OK
    );
    assert_eq!(upload_link(&rig, next, a, 1, 3).await.0, StatusCode::OK);
    assert_eq!(
        commit_as(&rig, next, a.slot(), a.store, (g + 1, 1)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_store_that_changes_slot_waits_for_its_old_container() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let g = rig.generation();
    let old = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open_as(&rig, old, a.slot(), app).await.0, StatusCode::OK);
    assert_eq!(
        commit_as(&rig, old, a.slot(), app, (g, 1)).await.0,
        StatusCode::OK
    );
    // Isolation is turned on: the record first, then the holder is asked to park.
    rig.set_slot_flags(app, true, false).await;
    let own = Slot::Store(app);
    let new = warm_lease(&rig, own, g).await;
    let (status, headers, body) = rig
        .broker_call(new, own, Method::POST, &paths::open(app), "")
        .await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
    assert_eq!(headers.get("retry-after").unwrap(), "2");
    assert_eq!(*rig.asked.lock().unwrap(), [(a.slot(), ParkReason::Moved)]);
    assert_eq!(
        rig.lease_of(a.slot()).await.park_requested(),
        Some(ParkReason::Moved)
    );
    // The old container saves the writes it holds while it parks.
    assert_eq!(
        commit_as(&rig, old, a.slot(), app, (g, 2)).await.0,
        StatusCode::OK
    );
    let (status, _, _) = rig
        .broker_call(old, a.slot(), Method::POST, paths::PARKED, Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    // Now the new container opens it, at the snapshot just committed.
    let (status, body) = open_as(&rig, new, own, app).await;
    assert_eq!(status, StatusCode::OK);
    let link = opened(&body).snapshot.unwrap();
    assert_eq!((link.generation, link.sequence), (g, 2));
    // The user's next container no longer reaches the app: not to open it, not to save
    // it. That drops this one store and nothing else.
    let again = warm_lease(&rig, a.slot(), g + 1).await;
    assert_eq!(
        open_as(&rig, again, a.slot(), app).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = commit_as(&rig, again, a.slot(), app, (g + 1, 1)).await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    // The old container itself is gone from the lease.
    let (status, body) = commit_as(&rig, old, a.slot(), app, (g, 3)).await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::CONFLICT, "lease_lost")
    );
    assert_eq!(
        open_as(&rig, again, a.slot(), a.store).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_same_in_reverse() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    rig.set_slot_flags(app, true, false).await;
    let own = Slot::Store(app);
    let g = rig.generation();
    // The user's container was claimed long before the app's.
    let user = warm_lease(&rig, a.slot(), g - 100).await;
    let isolated = warm_lease(&rig, own, g).await;
    assert_eq!(open_as(&rig, isolated, own, app).await.0, StatusCode::OK);
    assert_eq!(
        commit_as(&rig, isolated, own, app, (g, 1)).await.0,
        StatusCode::OK
    );
    // Isolation is turned off: the app moves back into the user's container.
    rig.set_slot_flags(app, false, false).await;
    let (status, _) = open_as(&rig, user, a.slot(), app).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(*rig.asked.lock().unwrap(), [(own, ParkReason::Moved)]);
    let (status, _, _) = rig
        .broker_call(isolated, own, Method::POST, paths::PARKED, Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    // The user's container is older than the app's last snapshot: it waits for a new
    // claim, not `store_locked`.
    rig.clock.advance(2_000);
    let (status, body) = open_as(&rig, user, a.slot(), app).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            ("unavailable".to_owned(), None)
        )
    );
    assert_eq!(
        rig.asked.lock().unwrap().last(),
        Some(&(a.slot(), ParkReason::Lifetime))
    );
    // The next claim of the user's slot brings a higher generation and opens it.
    let next = warm_lease(&rig, a.slot(), rig.generation()).await;
    let (status, body) = open_as(&rig, next, a.slot(), app).await;
    assert_eq!(status, StatusCode::OK);
    let link = opened(&body).snapshot.unwrap();
    assert_eq!((link.generation, link.sequence), (g, 1));
}

#[tokio::test]
async fn a_dead_holder_does_not_block() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let set_holder = |slot: Slot, generation: u64| {
        let rig = &rig;
        async move {
            rig.stores
                .update(a.user, a.store, |r| {
                    r.holder = Some(knoggin_state::record::Holder { slot, generation });
                    Ok::<(), StateError>(())
                })
                .await
                .unwrap();
        }
    };
    let id = warm_lease(&rig, a.slot(), g).await;
    // A holder whose lease is gone (never written).
    set_holder(Slot::Store(StoreId::from_uuid(Uuid::now_v7())), g).await;
    assert_eq!(open_as(&rig, id, a.slot(), a.store).await.0, StatusCode::OK);
    // A holder whose lease is parked.
    let gone = rig.app(a.user, "elsewhere").await;
    let parked = Slot::Store(gone);
    warm_lease(&rig, parked, g).await;
    let mut lease = rig.lease_of(parked).await;
    lease.set_state(LeaseState::Parked, rig.clock.now());
    rig.leases.put(parked, &lease, Cond::Any).await.unwrap();
    set_holder(parked, g).await;
    assert_eq!(open_as(&rig, id, a.slot(), a.store).await.0, StatusCode::OK);
    // A holder whose lease has moved on to a newer generation: its container is gone.
    let moved = Slot::Store(rig.app(a.user, "moved on").await);
    warm_lease(&rig, moved, g + 1).await;
    set_holder(moved, g).await;
    assert_eq!(open_as(&rig, id, a.slot(), a.store).await.0, StatusCode::OK);
    assert!(
        rig.asked.lock().unwrap().is_empty(),
        "no one was asked to park"
    );
    let holder = rig.stores.get(a.store).await.unwrap().unwrap().value.holder;
    assert_eq!(holder.map(|h| h.slot), Some(a.slot()));
}

/// After a router restart the store's holder names the user's own slot at the generation
/// of the container that parked during the stop. The slot's new claim opens it at once,
/// asks no one to park, and becomes the holder.
#[tokio::test]
async fn a_new_claim_of_the_same_slot_takes_over_from_its_older_generation() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let before = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(
        open_as(&rig, before, a.slot(), a.store).await.0,
        StatusCode::OK
    );
    // The old container parks; the slot is claimed again, by a new container.
    let mut lease = rig.lease_of(a.slot()).await;
    lease.set_state(LeaseState::Parked, rig.clock.now());
    rig.leases.put(a.slot(), &lease, Cond::Any).await.unwrap();
    let after = warm_lease(&rig, a.slot(), g + 1).await;
    assert_eq!(
        open_as(&rig, after, a.slot(), a.store).await.0,
        StatusCode::OK
    );
    assert!(
        rig.asked.lock().unwrap().is_empty(),
        "no one was asked to park"
    );
    assert_eq!(rig.lease_of(a.slot()).await.park_requested(), None);
    let holder = rig.stores.get(a.store).await.unwrap().unwrap().value.holder;
    assert_eq!(
        holder,
        Some(knoggin_state::record::Holder {
            slot: a.slot(),
            generation: g + 1
        })
    );
}

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// A commit of `sequence` (under the lease's generation) carrying forget counter `epoch`,
/// and the `restored` snapshot when given.
async fn commit_epoch(
    rig: &Rig,
    id: Uuid,
    a: Account,
    name: (u64, u64),
    epoch: u64,
    restored: Option<(u64, u64)>,
) -> (StatusCode, Bytes) {
    let mut body = serde_json::json!({
        "memoryCount": 1, "namespaceCount": 1, "sizeBytes": 5, "forgetEpoch": epoch,
    });
    if let Some((g, s)) = restored {
        body["restored"] = SnapshotName::new(g, s).unwrap().to_string().into();
    }
    put(rig, a.store, name.0, name.1, b"saved");
    let (status, _, bytes) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::commit(a.store, name.1),
            body.to_string(),
        )
        .await;
    (status, bytes)
}

async fn record_of(rig: &Rig, a: Account) -> knoggin_state::record::StoreRecord {
    rig.stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value
}

fn at(g: u64, s: u64) -> Newest {
    Newest {
        generation: g,
        sequence: s,
    }
}

#[tokio::test]
async fn a_commit_with_a_higher_forget_counter_schedules_a_purge() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    let now = rig.clock.now();
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 1), 0, None).await.0,
        StatusCode::OK
    );
    assert!(record_of(&rig, a).await.pending_purges.is_empty());
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 2), 1, None).await.0,
        StatusCode::OK
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.forget_epoch, 1);
    let purge = record.pending_purges[0];
    assert_eq!((purge.first, purge.below), (at(g, 2), at(g, 2)));
    assert!(purge.due_ms > now + DAY_MS && purge.due_ms <= now + DAY_MS + HOUR_MS);
    // A lower or equal counter does not.
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 3), 1, None).await.0,
        StatusCode::OK
    );
    assert_eq!(record_of(&rig, a).await.pending_purges, [purge]);
    // A late commit of a lower name with a higher counter still holds a forget.
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 1), 2, None).await.0,
        StatusCode::OK
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.newest, Some(at(g, 3)), "newest only rises");
    assert_eq!(record.forget_epoch, 2);
    assert_eq!(record.pending_purges.len(), 1, "the same hour");
    assert_eq!(record.pending_purges[0].first, at(g, 1));
    // The open answer carries the record's counter.
    let (_, body) = open(&rig, id, a, "").await;
    assert_eq!(opened(&body).forget_epoch, 2);
}

#[tokio::test]
async fn a_forget_counter_far_past_the_records_is_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 3, None).await;
    let before = record_of(&rig, a).await;
    // Pushed to the top, the counter would stop every later purge of the store.
    for epoch in [u64::MAX, 3 + 1_000_000_001] {
        let (status, body) = commit_epoch(&rig, id, a, (g, 2), epoch, None).await;
        assert_eq!(
            (status, code(&body).0),
            (StatusCode::BAD_REQUEST, "invalid_argument".to_owned())
        );
        assert_eq!(record_of(&rig, a).await, before);
    }
    // A billion forgets since the last commit is the most a commit may carry.
    let (status, _) = commit_epoch(&rig, id, a, (g, 2), 3 + 1_000_000_000, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record_of(&rig, a).await.forget_epoch, 3 + 1_000_000_000);
}

#[tokio::test]
async fn a_restore_commit_from_below_a_forget_removes_its_purge_and_a_changed_one_is_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 0, None).await;
    commit_epoch(&rig, id, a, (g, 2), 1, None).await;
    assert_eq!(record_of(&rig, a).await.pending_purges.len(), 1);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(Restore {
                forget_epoch: 1,
                undo_forgets: true,
                ..restore_of(g, 1, now)
            });
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    // A commit naming another restore than the one that waits: refused, nothing changes.
    let before = record_of(&rig, a).await;
    let (status, body) = commit_epoch(&rig, id, a, (g, 3), 2, Some((g, 2))).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::CONFLICT,
            ("conflict".into(), Some("restore_changed".into()))
        )
    );
    assert_eq!(record_of(&rig, a).await, before);
    // The restore's own commit: the forget it undid has no purge any more, and the names
    // it jumped over are remembered.
    let (status, _) = commit_epoch(&rig, id, a, (g, 3), 2, Some((g, 1))).await;
    assert_eq!(status, StatusCode::OK);
    let record = record_of(&rig, a).await;
    assert!(record.pending_purges.is_empty());
    assert_eq!(record.restore, None);
    assert_eq!(record.forget_epoch, 2);
    assert_eq!(record.newest, Some(at(g, 3)));
    assert_eq!(
        record.left_behind,
        [knoggin_state::record::NameRange {
            from: at(g, 1),
            to: at(g, 3)
        }]
    );
    // Once it is done, a commit that still names it is refused.
    let (status, _) = commit_epoch(&rig, id, a, (g, 4), 2, Some((g, 1))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_waiting_restore_is_dropped_at_open_when_it_may_not_happen() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    for s in 1..=3 {
        put_sealed(&rig, a.store, g - 1, s, b"content".to_vec()).await;
    }
    let id = warm_lease(&rig, a.slot(), g).await;
    let now = rig.clock.now();
    let set = |restore: Restore, forget_epoch: u64, purge_below: Option<Newest>| {
        let rig = &rig;
        async move {
            rig.stores
                .update(a.user, a.store, move |r| {
                    r.restore = Some(restore);
                    r.forget_epoch = forget_epoch;
                    r.purge_below = purge_below;
                    r.newest = Some(at(g - 1, 3));
                    Ok::<(), StateError>(())
                })
                .await
                .unwrap();
        }
    };
    let opens_from = |seq: u64, restore: bool| {
        let rig = &rig;
        async move {
            let (status, body) = open(rig, id, a, "").await;
            assert_eq!(status, StatusCode::OK);
            let answer = opened(&body);
            assert_eq!(
                (answer.snapshot.unwrap().sequence, answer.restore),
                (seq, restore)
            );
        }
    };
    // Below a floor that is due: dropped, and the store opens from its newest.
    set(restore_of(g - 1, 1, now), 0, Some(at(g - 1, 2))).await;
    opens_from(3, false).await;
    assert_eq!(record_of(&rig, a).await.restore, None, "cleared at open");
    // The target is not listed.
    set(restore_of(g - 1, 9, now), 0, None).await;
    opens_from(3, false).await;
    // Asked for longer ago than `retention.days` (7).
    set(restore_of(g - 1, 1, now - 8 * DAY_MS), 0, None).await;
    opens_from(3, false).await;
    // A forget was committed after it was asked for: dropped, even when a person said
    // forgotten memories may come back.
    for undo_forgets in [false, true] {
        let asked = Restore {
            undo_forgets,
            ..restore_of(g - 1, 1, now)
        };
        set(asked, 1, None).await;
        opens_from(3, false).await;
        assert_eq!(record_of(&rig, a).await.restore, None, "{undo_forgets}");
    }
    // With no forget since, a confirmed restore is loaded.
    let confirmed = Restore {
        undo_forgets: true,
        forget_epoch: 1,
        ..restore_of(g - 1, 1, now)
    };
    set(confirmed, 1, None).await;
    opens_from(1, true).await;
    assert!(
        record_of(&rig, a).await.restore.is_some(),
        "kept until its commit"
    );
}

/// A restore cleared without its commit: the open that loaded it notes where its uploads
/// begin, even when that container already held the store; once the restore is dropped,
/// its upload is never loaded and never committed, not even for a later restore of the
/// same target. What the store's next open writes is its own again, under the same
/// generation too, and a later generation's upload is still loaded.
#[tokio::test]
async fn an_upload_for_a_restore_cleared_without_its_commit_is_never_loaded() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    for s in 1..=2 {
        put_sealed(&rig, a.store, g - 1, s, b"content".to_vec()).await;
    }
    rig.stores
        .update(a.user, a.store, move |r| {
            r.newest = Some(at(g - 1, 2));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore);
    assert_eq!(
        record_of(&rig, a).await.restore.unwrap().opened_after,
        Some(at(g, 0)),
        "written though the holder stayed the same"
    );
    // The restored copy is uploaded; then a forget lands before its commit, so the next
    // open drops the restore.
    put_sealed(&rig, a.store, g, 1, b"restored".to_vec()).await;
    rig.stores
        .update(a.user, a.store, |r| {
            r.forget_epoch = 1;
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&body);
    assert!(!answer.restore);
    let link = answer.snapshot.unwrap();
    assert_eq!(
        (link.generation, link.sequence),
        (g - 1, 2),
        "the newest commit, not the upload"
    );
    assert_eq!(answer.next_sequence, 2, "new names go above the upload");
    let record = record_of(&rig, a).await;
    assert_eq!(record.restore, None);
    assert_eq!(
        record.abandoned,
        [AbandonedRange {
            from: at(g, 0),
            to: Some(at(g, 2)),
            target: at(g - 1, 1),
            evicted: false,
            evicted_ms: None,
        }]
    );
    // The restore's own commit is refused, and changes nothing; so is the same commit
    // once a new restore of the same target waits.
    let (status, body) = commit_epoch(&rig, id, a, (g, 1), 1, Some((g - 1, 1))).await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("restore_changed"))
    );
    assert_eq!(record_of(&rig, a).await, record);
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(Restore {
                forget_epoch: 1,
                ..restore_of(g - 1, 1, now)
            });
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let before = record_of(&rig, a).await;
    let (status, body) = commit_epoch(&rig, id, a, (g, 1), 2, Some((g - 1, 1))).await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("restore_changed"))
    );
    assert_eq!(record_of(&rig, a).await, before);
    rig.stores
        .update(a.user, a.store, |r| {
            r.restore = None;
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    // The same container's own next upload, never committed: the next open loads it.
    put_sealed(&rig, a.store, g, 2, b"its own".to_vec()).await;
    let (_, body) = open(&rig, id, a, "").await;
    let link = opened(&body).snapshot.unwrap();
    assert_eq!((link.generation, link.sequence), (g, 2));
    // A container that died between its upload and its commit, under a later generation:
    // its upload is still what the next open loads.
    let later = warm_lease(&rig, a.slot(), g + 1).await;
    put_sealed(&rig, a.store, g + 1, 1, b"later".to_vec()).await;
    let (_, body) = open(&rig, later, a, "").await;
    let link = opened(&body).snapshot.unwrap();
    assert_eq!((link.generation, link.sequence), (g + 1, 1));
    // The range holds no forgotten memory: a commit that raises `newest` past it ends it.
    assert_eq!(
        commit_epoch(&rig, later, a, (g + 1, 2), 1, None).await.0,
        StatusCode::OK
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.newest, Some(at(g + 1, 2)));
    assert!(record.abandoned.is_empty());
}

/// A restore loaded inside the day whose first save is committed only after its target
/// fell below the floor: refused as `restore_changed` and dropped, its upload abandoned,
/// and the store opens again from its newest commit.
#[tokio::test]
async fn a_restore_commit_after_its_target_fell_below_the_floor_is_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 0, None).await;
    commit_epoch(&rig, id, a, (g, 2), 1, None).await;
    let due = record_of(&rig, a).await.pending_purges[0].due_ms;
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(Restore {
                forget_epoch: 1,
                undo_forgets: true,
                ..restore_of(g, 1, now)
            });
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore, "loaded inside the day");
    rig.clock.advance(due - now);
    let (status, body) = commit_epoch(&rig, id, a, (g, 3), 2, Some((g, 1))).await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("restore_changed"))
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.restore, None, "dropped");
    assert_eq!(record.newest, Some(at(g, 2)), "nothing committed");
    assert_eq!(record.forget_epoch, 1);
    assert_eq!(
        record.abandoned,
        [AbandonedRange {
            from: at(g, 2),
            to: None,
            target: at(g, 1),
            evicted: false,
            evicted_ms: None,
        }]
    );
    let (_, body) = open(&rig, id, a, "").await;
    let answer = opened(&body);
    assert!(!answer.restore);
    let link = answer.snapshot.unwrap();
    assert_eq!((link.generation, link.sequence), (g, 2));
    assert_eq!(answer.next_sequence, 4);
}

/// A loaded restore whose commit comes after a forget was committed: refused as
/// `restore_changed` and dropped, though a person confirmed it, so that forget is never
/// undone; what it uploaded is abandoned.
#[tokio::test]
async fn a_restore_commit_after_a_later_forget_is_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 0, None).await;
    commit_epoch(&rig, id, a, (g, 2), 1, None).await;
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.restore = Some(Restore {
                forget_epoch: 1,
                undo_forgets: true,
                ..restore_of(g, 1, now)
            });
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore, "loaded");
    // A forget committed since the request.
    rig.stores
        .update(a.user, a.store, |r| {
            r.forget_epoch = 2;
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = commit_epoch(&rig, id, a, (g, 3), 3, Some((g, 1))).await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("restore_changed"))
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.restore, None, "dropped");
    assert_eq!(record.newest, Some(at(g, 2)), "nothing committed");
    assert_eq!(record.forget_epoch, 2);
    assert_eq!(
        record
            .abandoned
            .iter()
            .map(|r| r.target)
            .collect::<Vec<_>>(),
        [at(g, 1)]
    );
}

/// A record an older build wrote, with a waiting restore and neither where its uploads
/// begin nor an abandoned range: it opens, and the open notes where they begin.
#[tokio::test]
async fn a_record_without_the_abandoned_restore_fields_still_opens() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    put_sealed(&rig, a.store, g - 1, 1, b"content".to_vec()).await;
    put_sealed(&rig, a.store, g - 1, 2, b"content".to_vec()).await;
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            r.newest = Some(at(g - 1, 2));
            r.restore = Some(restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (pk, sk) = (format!("user-stores#{}", a.user), a.store.to_string());
    let mut item = rig.db.get(&pk, &sk).await.unwrap().unwrap();
    let version = item.version;
    let doc = item.doc.as_object_mut().unwrap();
    assert!(doc.remove("abandoned").is_some());
    let restore = doc.get_mut("restore").unwrap().as_object_mut().unwrap();
    assert!(restore.remove("opened_after").is_some());
    rig.db
        .write(vec![knoggin_state::Write::put(
            item,
            Cond::Version(version),
        )])
        .await
        .unwrap();
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&body);
    assert!(answer.restore);
    assert_eq!(answer.snapshot.unwrap().sequence, 1);
    let record = record_of(&rig, a).await;
    assert_eq!(record.restore.unwrap().opened_after, Some(at(g, 0)));
    assert!(record.abandoned.is_empty());
}

/// A range a ninth abandoned one pushed out, whose names thinning removed: every open keeps
/// it until the upload-link lifetime (the rig's 5 minutes) and a minute have passed since
/// the eviction, so an upload whose link was signed before the eviction and that lands three
/// minutes after it is never loaded. The first open past that, whose listing shows none of
/// its names, drops it.
#[tokio::test]
async fn a_pushed_out_range_stays_while_an_upload_signed_before_it_may_land() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 0, None).await;
    let pushed_out = rig.clock.now();
    let range = AbandonedRange {
        from: at(g, 1),
        to: Some(at(g, 3)),
        target: at(g, 1),
        evicted: true,
        evicted_ms: Some(pushed_out),
    };
    rig.stores
        .update(a.user, a.store, move |r| {
            r.abandoned = vec![range];
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    // Three minutes on: past the minute, inside the link lifetime. Kept, though none of its
    // names is listed.
    rig.clock.advance(3 * 60_000);
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    assert_eq!(record_of(&rig, a).await.abandoned, [range]);
    // The late upload lands in it: never loaded.
    put_sealed(&rig, a.store, g, 2, b"late".to_vec()).await;
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let link = opened(&body).snapshot.unwrap();
    assert_eq!(
        (link.generation, link.sequence),
        (g, 1),
        "the newest commit"
    );
    assert_eq!(record_of(&rig, a).await.abandoned, [range]);
    // Thinning removes it at once. Kept up to the link lifetime and a minute after the
    // eviction, dropped by the first open after that.
    rig.storage.remove(&names::snapshot_key(
        a.store,
        SnapshotName::new(g, 2).unwrap(),
    ));
    rig.clock.advance(pushed_out + 6 * 60_000 - rig.clock.now());
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    assert_eq!(record_of(&rig, a).await.abandoned, [range]);
    rig.clock.advance(1);
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    assert!(record_of(&rig, a).await.abandoned.is_empty());
}
