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
use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
use knoggin_core::{StoreId, Timestamp, UserId};
use knoggin_crypto::container::{self, Header};
use knoggin_crypto::testing::seal_to_vec;
use knoggin_crypto::{DataKey, KeyProvider, KeyScope, WrappedKey};
use knoggin_server::broker::api::{NameParts, OpenAnswer, UploadLink, paths};
use knoggin_server::link::write_container_call;
use knoggin_server::storage::{ObjectStorage, names};
use knoggin_state::record::{
    AbandonedRange, Actor, Lease, LeaseState, MarkKind, Newest, ParkReason, Restore, RestoreState,
    Slot, StoreRecord, StoreRestore,
};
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

/// Writes `restore` as the store's waiting restore, with a new ID, as a request does.
fn waiting(r: &mut StoreRecord, restore: Restore) {
    r.restore = Some(restore);
    r.last_restore = Some(StoreRestore {
        id: Uuid::now_v7(),
        target: restore.target,
        before: None,
        by: Actor::Operator,
        at_ms: restore.requested_ms,
        state: RestoreState::Waiting,
        reason: None,
        forget_epoch_at_request: restore.forget_epoch,
        undo_forgets: restore.undo_forgets,
        undoes: None,
        scope_restore: None,
        recent_ms: Vec::new(),
        finished_ms: None,
    });
}

/// `restored` of a commit that completes the restore of `(g, s)`: the ID of the store's
/// last restore.
async fn restored_of(rig: &Rig, store: StoreId, (g, s): (u64, u64)) -> serde_json::Value {
    let record = rig.stores.get(store).await.unwrap().unwrap().value;
    let id = record.last_restore.map_or(Uuid::nil(), |l| l.id);
    serde_json::json!({ "id": id, "from": SnapshotName::new(g, s).unwrap().to_string() })
}

fn code(body: &Bytes) -> (String, Option<String>) {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    (
        v["error"]["code"].as_str().unwrap().to_owned(),
        v["error"]["reason"].as_str().map(str::to_owned),
    )
}

async fn open(rig: &Rig, id: Uuid, a: Account, body: &str) -> (StatusCode, Bytes) {
    let mut body: serde_json::Value =
        serde_json::from_str(if body.is_empty() { "{}" } else { body }).unwrap();
    body["chainOpen"] = true.into();
    let (status, _, bytes) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::open(a.store),
            body.to_string(),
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
    assert!(answer.chain.is_empty() && answer.restore.is_none());
    assert!(answer.keys.is_empty());
    let scope = KeyScope {
        store: a.store,
        generation: g,
    };
    let key = rig.keys.unwrap(scope, &wrapped_of(&answer)).await.unwrap();
    assert_eq!(*answer.data_key.0, *key.to_base64url());

    // The newest, the next sequence under the lease's generation, and the fall-back.
    put(&rig, a.store, g - 1, 5, b"old");
    assert_eq!(upload_link(&rig, id, a, 1, 3).await.0, StatusCode::OK);
    put(&rig, a.store, g, 1, b"one");
    assert_eq!(upload_link(&rig, id, a, 3, 5).await.0, StatusCode::OK);
    put(&rig, a.store, g, 3, b"three");
    let (_, body) = open(&rig, id, a, "").await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    let link = answer.chain.last().unwrap().clone();
    assert_eq!((link.generation, link.sequence, link.size_bytes), (g, 3, 5));
    assert_eq!(answer.next_sequence, 4);
    // A path of the blob route, with no host: each container sends it to its own router
    // address.
    assert!(link.url.starts_with(paths::BLOB_PREFIX), "{}", link.url);
    let after = format!(r#"{{"after":{{"generation":{g},"sequence":3}}}}"#);
    let (_, body) = open(&rig, id, a, &after).await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.chain.last().unwrap().clone().sequence, 1);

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
            waiting(r, restore_of(g, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert!(answer.restore.is_some());
    assert_eq!(answer.chain.last().unwrap().clone().sequence, 1);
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
    let header = Header::new(c.store, g, 1, 0, 1, unknown.clone());
    let sealed = seal_to_vec(header, DataKey::from_bytes([1; 32]), b"x".to_vec());
    put_bytes(&rig, c.store, g, 1, sealed);
    let (status, body) = open(&rig, id_c, c, "").await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::LOCKED, Some("master_key_missing"))
    );

    // A restore to such a snapshot fails as `key_unavailable` and locks nothing: the next
    // open hands out the store's newest.
    let e = rig.account().await;
    let id_e = warm_lease(&rig, e.slot(), g).await;
    let header = Header::new(e.store, g, 1, 0, 1, unknown);
    let sealed = seal_to_vec(header, DataKey::from_bytes([1; 32]), b"x".to_vec());
    put_bytes(&rig, e.store, g, 1, sealed);
    put_sealed(&rig, e.store, g, 2, b"newest".to_vec()).await;
    let now = rig.clock.now();
    rig.stores
        .update(e.user, e.store, move |r| {
            r.newest = Some(Newest {
                generation: g,
                sequence: 2,
            });
            waiting(r, restore_of(g, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = open(&rig, id_e, e, "").await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
    let record = rig.stores.get(e.store).await.unwrap().unwrap().value;
    assert_eq!(record.restore, None);
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref()),
        (RestoreState::Failed, Some("key_unavailable"))
    );
    let (status, body) = open(&rig, id_e, e, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&body);
    assert!(answer.restore.is_none());
    assert_eq!(answer.chain.last().unwrap().clone().sequence, 2);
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
        let read = answer.keys[0].read_key.as_ref().expect("a read key");
        assert_eq!(*read.0, *want.to_base64url());
        // It opens the snapshot the answer links, as the container downloads it.
        let link = answer.chain.last().unwrap().clone();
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
    assert!(answer.keys[0].read_key.is_some());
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
        assert!(!answer.chain.is_empty());
        answer.keys[0].read_key.is_none()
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
    // The bucket down, or refusing the header read: an outage, never an unreadable
    // snapshot.
    for answer in [500, 403, 404] {
        rig.storage
            .set_fault(knoggin_server::storage::Fault::Answer(answer))
            .await
            .unwrap();
        let (status, body) = open(&rig, id, a, "").await;
        assert_eq!(
            (status, code(&body).0.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn an_open_while_the_key_service_is_down_is_an_outage() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    let unavailable = || async {
        rig.keys_down.store(true, SeqCst);
        let (status, body) = open(&rig, id, a, "").await;
        rig.keys_down.store(false, SeqCst);
        assert_eq!(
            (status, code(&body).0.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        );
    };
    let before = record_of(&rig, a).await;
    // No snapshot yet: making the write key fails.
    unavailable().await;
    // A snapshot: reading its key from its header fails first.
    put_sealed(&rig, a.store, g - 1, 1, b"a's".to_vec()).await;
    unavailable().await;
    // Nothing was written meanwhile, and the store opens once the service is back.
    assert_eq!(record_of(&rig, a).await, before);
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(opened(&body).keys[0].read_key.is_some());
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
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            waiting(r, restore_of(g - 1, 1, now));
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
    let restore = restored_of(&rig, a.store, (g - 1, 1)).await;
    let body = format!(
        r#"{{"memoryCount":7,"namespaceCount":2,"lastWriteAt":"2026-11-23T10:15:30.123Z","lastWriteClient":"claude","sizeBytes":5,"restored":{restore}}}"#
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
        upload_bytes_per_hour: 2_000,
        download_bytes_per_hour: 1_000,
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
        .chain
        .last()
        .unwrap()
        .clone();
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

    // Downloads beyond their independent hourly budget (1,000 bytes; 14 used).
    assert_eq!(upload_link(&rig, id_a, a, 3, 1_000).await.0, StatusCode::OK);
    rig.storage.insert(
        &names::snapshot_key(a.store, SnapshotName::new(g, 3).unwrap()),
        vec![0u8; 1_000],
        Timestamp::from_millis(rig.clock.now()),
    );
    let (_, body) = open(&rig, id_a, a, "").await;
    let big = serde_json::from_slice::<OpenAnswer>(&body)
        .unwrap()
        .chain
        .last()
        .unwrap()
        .clone();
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
        .chain
        .last()
        .unwrap()
        .clone();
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
        .chain
        .last()
        .unwrap()
        .clone();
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
    // A 412 (the name exists) is passed on when the object appeared after signing.
    rig.storage
        .set_fault(knoggin_server::storage::Fault::None)
        .await
        .unwrap();
    put(&rig, a.store, g, 2, b"z");
    let (status, _) = send_link(&rig, id, a.slot(), Method::PUT, &up.url, &up.headers, b"z").await;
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
        .chain
        .last()
        .unwrap()
        .clone();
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
const CHAIN_OPEN: &str = r#"{"chainOpen":true}"#;

async fn open_as(rig: &Rig, id: Uuid, slot: Slot, store: StoreId) -> (StatusCode, Bytes) {
    let (status, _, bytes) = rig
        .broker_call(id, slot, Method::POST, &paths::open(store), CHAIN_OPEN)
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
    let download = opened(&body).chain.last().unwrap().clone();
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
    assert_eq!(upload_link(&rig, next, a, 2, 3).await.0, StatusCode::OK);
    assert_eq!(
        commit_as(&rig, next, a.slot(), a.store, (g + 1, 2)).await.0,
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
        .broker_call(new, own, Method::POST, &paths::open(app), CHAIN_OPEN)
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
    let link = opened(&body).chain.last().unwrap().clone();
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
    let link = opened(&body).chain.last().unwrap().clone();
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
    if let Some(target) = restored {
        body["restored"] = restored_of(rig, a.store, target).await;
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
    assert!(
        purge.due_ms.unwrap() > now + DAY_MS && purge.due_ms.unwrap() <= now + DAY_MS + HOUR_MS
    );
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
            waiting(
                r,
                Restore {
                    forget_epoch: 1,
                    undo_forgets: true,
                    ..restore_of(g, 1, now)
                },
            );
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
    // The same target under another restore's ID (one cancelled and asked again since the
    // open): refused too.
    put(&rig, a.store, g, 3, b"saved");
    let other = serde_json::json!({
        "memoryCount": 1, "namespaceCount": 1, "sizeBytes": 5, "forgetEpoch": 2,
        "restored": { "id": Uuid::now_v7(), "from": SnapshotName::new(g, 1).unwrap().to_string() },
    });
    let (status, _, body) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::commit(a.store, 3),
            other.to_string(),
        )
        .await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("restore_changed"))
    );
    assert_eq!(record_of(&rig, a).await, before);
    // The restore's own commit: the forget it undid has no purge any more, and the names
    // it jumped over are remembered.
    let (status, _) = commit_epoch(&rig, id, a, (g, 3), 2, Some((g, 1))).await;
    assert_eq!(status, StatusCode::OK);
    let record = record_of(&rig, a).await;
    // In the same update: the snapshot newest until then is the restore's undo point,
    // kept for `retention.days` (7) as before-restore, and the restore is done.
    let last = record.last_restore.clone().unwrap();
    assert_eq!(
        (last.state, last.before),
        (RestoreState::Done, Some(at(g, 2)))
    );
    let mark = record.marks.iter().find(|m| m.name == at(g, 2)).unwrap();
    assert_eq!(
        (mark.kind, mark.keep_until_ms),
        (MarkKind::BeforeRestore, Some(now + 7 * DAY_MS))
    );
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
async fn an_uncapped_undo_into_a_remembered_range_waits_for_the_full_object() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 1), 0, None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 2), 1, None).await.0,
        StatusCode::OK
    );
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            waiting(
                r,
                Restore {
                    undo_forgets: true,
                    forget_epoch: 1,
                    ..restore_of(g, 1, now)
                },
            );
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore.is_some());
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 3), 2, Some((g, 1))).await.0,
        StatusCode::OK
    );
    let restored = record_of(&rig, a).await;
    assert_eq!(restored.left_behind.len(), 1);
    assert!(restored.pending_purges.is_empty());

    rig.stores
        .update(a.user, a.store, |r| {
            waiting(
                r,
                Restore {
                    forget_epoch: 2,
                    ..restore_of(g, 2, now)
                },
            );
            r.last_restore.as_mut().unwrap().undoes = restored.last_restore.as_ref().map(|r| r.id);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore.is_some());
    let before = record_of(&rig, a).await;
    assert_eq!(
        before.last_restore.as_ref().unwrap().state,
        RestoreState::Running
    );
    let key = names::snapshot_key(a.store, SnapshotName::new(g, 4).unwrap());
    rig.storage.omit_from_next_listing(&key, &key);
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 4), 3, Some((g, 2))).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(record_of(&rig, a).await, before);
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 4), 3, Some((g, 2))).await.0,
        StatusCode::OK
    );
    let after = record_of(&rig, a).await;
    assert_eq!(after.last_restore.unwrap().state, RestoreState::Done);
    assert_eq!(after.newest, Some(at(g, 4)));
    assert_eq!(after.pending_purges[0].below, at(g, 4));
    assert!(after.pending_purges[0].due_ms.is_some());
}

#[tokio::test]
async fn replaying_a_full_commit_arms_the_wait_after_an_empty_legacy_reply() {
    use knoggin_state::record::ChainFigures;

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let base = branch_base(&rig, a).await;
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, answer) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let (change, bytes) = make_change(a, &opened(&answer), 1, base);
    assert_eq!(
        change_link(&rig, id, a, 1, base, bytes.len() as u64)
            .await
            .0,
        StatusCode::OK
    );
    rig.storage.insert(
        &names::file_key(a.store, change),
        bytes,
        Timestamp::from_millis(rig.clock.now()),
    );
    let (status, headers, _) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::commit(a.store, 1),
            serde_json::json!({"memoryCount": 1, "namespaceCount": 1, "sizeBytes": 1,
            "forgetEpoch": 1, "prev": NameParts::from(base)})
            .to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-knoggin-forget-rebase"], "pending");

    // The earlier broker advanced newest on a standalone commit but did not run
    // arming when the already-acknowledged epoch was unchanged.
    put(&rig, a.store, g, 2, b"clean");
    let full = at(g, 2);
    rig.stores
        .update(a.user, a.store, |r| {
            let figures = ChainFigures {
                base: full,
                tip: full,
                base_bytes: 5,
                change_bytes: 0,
                change_files: 0,
                generations: 1,
            };
            r.newest = Some(full);
            r.chain = Some(figures);
            r.snapshot_bytes = 5;
            r.snapshot_writer.as_mut().unwrap().head = Some(figures);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let before = record_of(&rig, a).await;
    assert_eq!(before.forget_epoch, 1);
    assert!(before.rebase.is_some());
    assert_eq!(before.pending_purges[0].due_ms, None);

    let body = serde_json::json!({"memoryCount": 1, "namespaceCount": 1,
        "sizeBytes": 5, "forgetEpoch": 1})
    .to_string();
    let (status, headers, _) = rig
        .broker_call(id, a.slot(), Method::POST, &paths::commit(a.store, 2), body)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-knoggin-forget-rebase"], "clear");
    let after = record_of(&rig, a).await;
    assert_eq!(after.newest, Some(full));
    assert_eq!(after.forget_epoch, 1);
    assert_eq!(after.rebase, None);
    assert_eq!(after.pending_purges[0].below, full);
    assert!(after.pending_purges[0].due_ms.is_some());
}

#[tokio::test]
async fn a_full_copy_proof_requires_both_the_committed_base_and_its_object() {
    use knoggin_state::record::{FullCopyRequest, FullCopyResult};

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    assert_eq!(
        commit_epoch(&rig, id, a, (g, 1), 0, None).await.0,
        StatusCode::OK
    );
    let request = Uuid::now_v7();
    rig.stores
        .update(a.user, a.store, |r| {
            r.full_copy_request = Some(FullCopyRequest {
                id: request,
                result: None,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let fields = knoggin_state::testing::test_field_keys();
    let admin = knoggin_server::admin::Admin::new(
        rig.db.clone(),
        std::sync::Arc::new(fields),
        rig.storage.clone(),
        rig.clock.clock(),
    )
    .with_maintenance(knoggin_server::testing::hosted_maintenance());
    let prove = |request, sequence| {
        let rig = &rig;
        async move {
            rig.broker_call(id, a.slot(), Method::POST, &paths::full_copy(a.store),
            serde_json::json!({"request": request, "name": {"generation": g, "sequence": sequence}}).to_string()).await.0
        }
    };
    put(&rig, a.store, g, 2, b"orphan");
    assert_eq!(prove(request, 2).await, StatusCode::CONFLICT);
    let key = names::snapshot_key(a.store, SnapshotName::new(g, 1).unwrap());
    rig.storage.omit_from_next_listing(&key, &key);
    assert_eq!(prove(request, 1).await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        admin.full_copy_result(a.store, request).await.unwrap(),
        None
    );

    // Drop the broker response after the endpoint has recorded the proof.
    rig.lose_full_copy_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut lost = http::Request::post(format!("{}{}", rig.router_url, paths::full_copy(a.store)))
        .body(Body::from(
            serde_json::json!({
                "request": request, "name": {"generation": g, "sequence": 1}
            })
            .to_string(),
        ))
        .unwrap();
    write_container_call(
        lost.headers_mut(),
        &rig.secret.launch_secret(id),
        a.slot(),
        id,
    );
    if let Ok(response) = rig.broker_client().request(lost).await {
        assert!(response.into_body().collect().await.is_err());
    }
    let expected = Some(FullCopyResult::Done {
        committed: Some(at(g, 1)),
        verified: true,
    });
    assert_eq!(
        admin.full_copy_result(a.store, request).await.unwrap(),
        expected
    );
    assert_eq!(prove(request, 1).await, StatusCode::OK);
    assert_eq!(record_of(&rig, a).await.newest, Some(at(g, 1)));
    assert_eq!(
        admin.full_copy_result(a.store, request).await.unwrap(),
        expected
    );
    let next = admin.request_full_copies(Some(a.store)).await.unwrap()[0].1;
    assert_ne!(next, request);
    assert_eq!(
        admin.full_copy_result(a.store, request).await.unwrap(),
        expected
    );
    assert_eq!(prove(request, 1).await, StatusCode::OK);
    assert_eq!(prove(request, 2).await, StatusCode::BAD_REQUEST);
    assert_eq!(admin.full_copy_result(a.store, next).await.unwrap(), None);
}

/// Every commit ends by dropping the marks that protect nothing, and keeps the others.
#[tokio::test]
async fn a_commit_drops_the_marks_that_protect_nothing() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    commit_epoch(&rig, id, a, (g, 1), 0, None).await;
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            for (s, until) in [(1, now - 1), (2, now + DAY_MS)] {
                let m = r.mark_of(at(g, s), now - DAY_MS).unwrap();
                m.kind = MarkKind::Manual;
                m.keep_until_ms = Some(until);
            }
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (status, _) = commit_epoch(&rig, id, a, (g, 3), 0, None).await;
    assert_eq!(status, StatusCode::OK);
    let marks: Vec<Newest> = record_of(&rig, a)
        .await
        .marks
        .iter()
        .map(|m| m.name)
        .collect();
    assert_eq!(marks, [at(g, 2)]);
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
                    waiting(r, restore);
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
                (
                    answer.chain.last().unwrap().clone().sequence,
                    answer.restore.is_some()
                ),
                (seq, restore)
            );
        }
    };
    let ended = || async {
        let last = record_of(&rig, a).await.last_restore.unwrap();
        (last.state, last.reason)
    };
    let expired = (RestoreState::Expired, None);
    let failed = |why: &str| (RestoreState::Failed, Some(why.to_owned()));
    // Below a floor that is due: dropped, and the store opens from its newest.
    set(restore_of(g - 1, 1, now), 0, Some(at(g - 1, 2))).await;
    opens_from(3, false).await;
    assert_eq!(record_of(&rig, a).await.restore, None, "cleared at open");
    assert_eq!(ended().await, expired);
    // The target is not listed.
    set(restore_of(g - 1, 9, now), 0, None).await;
    opens_from(3, false).await;
    assert_eq!(ended().await, failed("snapshot_missing"));
    // Asked for longer ago than `retention.days` (7).
    set(restore_of(g - 1, 1, now - 8 * DAY_MS), 0, None).await;
    opens_from(3, false).await;
    assert_eq!(ended().await, expired);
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
        assert_eq!(ended().await, failed("forgot_meanwhile"));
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
    assert_eq!(ended().await, (RestoreState::Running, None));
    // A restore with no ID a commit could name (a record from before restores had one)
    // is dropped as expired.
    rig.stores
        .update(a.user, a.store, |r| {
            r.last_restore = None;
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    opens_from(3, false).await;
    assert_eq!(record_of(&rig, a).await.restore, None);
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
            waiting(r, restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore.is_some());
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
    assert!(answer.restore.is_none());
    let link = answer.chain.last().unwrap().clone();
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
            waiting(
                r,
                Restore {
                    forget_epoch: 1,
                    ..restore_of(g - 1, 1, now)
                },
            );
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
    assert_eq!(upload_link(&rig, id, a, 2, 1_000).await.0, StatusCode::OK);
    put_sealed(&rig, a.store, g, 2, b"its own".to_vec()).await;
    let (_, body) = open(&rig, id, a, "").await;
    let link = opened(&body).chain.last().unwrap().clone();
    assert_eq!((link.generation, link.sequence), (g, 2));
    // A container that died between its upload and its commit, under a later generation:
    // its upload is still what the next open loads.
    let later = warm_lease(&rig, a.slot(), g + 1).await;
    assert_eq!(open(&rig, later, a, "").await.0, StatusCode::OK);
    assert_eq!(
        upload_link(&rig, later, a, 1, 1_000).await.0,
        StatusCode::OK
    );
    put_sealed(&rig, a.store, g + 1, 1, b"later".to_vec()).await;
    let successor = warm_lease(&rig, a.slot(), g + 2).await;
    let (_, body) = open(&rig, successor, a, "").await;
    let link = opened(&body).chain.last().unwrap().clone();
    assert_eq!((link.generation, link.sequence), (g + 1, 1));
    // The range holds no forgotten memory: a commit that raises `newest` past it ends it.
    assert_eq!(
        commit_epoch(&rig, successor, a, (g + 2, 1), 1, None)
            .await
            .0,
        StatusCode::OK
    );
    let record = record_of(&rig, a).await;
    assert_eq!(record.newest, Some(at(g + 2, 1)));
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
    let due = record_of(&rig, a).await.pending_purges[0].due_ms.unwrap();
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, move |r| {
            waiting(
                r,
                Restore {
                    forget_epoch: 1,
                    undo_forgets: true,
                    ..restore_of(g, 1, now)
                },
            );
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore.is_some(), "loaded inside the day");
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
    assert!(answer.restore.is_none());
    let link = answer.chain.last().unwrap().clone();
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
            waiting(
                r,
                Restore {
                    forget_epoch: 1,
                    undo_forgets: true,
                    ..restore_of(g, 1, now)
                },
            );
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let (_, body) = open(&rig, id, a, "").await;
    assert!(opened(&body).restore.is_some(), "loaded");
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
            waiting(r, restore_of(g - 1, 1, now));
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
    assert!(answer.restore.is_some());
    assert_eq!(answer.chain.last().unwrap().clone().sequence, 1);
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
    let link = opened(&body).chain.last().unwrap().clone();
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

// ---- The storage allowance ----

const MIB: u64 = 1 << 20;

/// A rig whose users may store `user` bytes and whose shared apps `shared`.
async fn capped(user: u64, shared: u64) -> Rig {
    Rig::start(Options {
        stored_bytes_per_user: Some(user),
        stored_bytes_per_shared_app: Some(shared),
        ..Options::default()
    })
    .await
}

/// A container of `slot` at the rig's generation that has opened `store` (its holder).
async fn holding(rig: &Rig, slot: Slot, store: StoreId) -> Uuid {
    let id = warm_lease(rig, slot, rig.generation()).await;
    let (status, body) = open_as(rig, id, slot, store).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    id
}

/// `room` for `bytes`: the status and, on success, (granted, used, limit).
async fn room(rig: &Rig, id: Uuid, slot: Slot, store: StoreId, bytes: u64) -> (u64, u64, u64) {
    let (status, _, body) = rig
        .broker_call(
            id,
            slot,
            Method::POST,
            &paths::room(store),
            format!(r#"{{"bytes":{bytes}}}"#),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let n = |k: &str| v[k].as_u64().unwrap();
    (n("grantedBytes"), n("usedBytes"), n("limitBytes"))
}

/// A link of `len` bytes for `sequence`.
async fn link_as(
    rig: &Rig,
    id: Uuid,
    slot: Slot,
    store: StoreId,
    sequence: u64,
    len: u64,
) -> (StatusCode, Bytes) {
    let body = format!(r#"{{"sequence":{sequence},"sizeBytes":{len}}}"#);
    let (status, _, bytes) = rig
        .broker_call(id, slot, Method::POST, &paths::snapshots(store), body)
        .await;
    (status, bytes)
}

/// An object of `len` bytes put at `(g, s)`, then its commit claiming `claimed` bytes and
/// keeping `keep`.
#[expect(
    clippy::too_many_arguments,
    reason = "each figure of a commit a test varies"
)]
async fn commit_sized(
    rig: &Rig,
    id: Uuid,
    slot: Slot,
    store: StoreId,
    name: (u64, u64),
    len: Option<u64>,
    claimed: u64,
    keep: u64,
) -> (StatusCode, Bytes) {
    if let Some(len) = len {
        put_bytes(rig, store, name.0, name.1, vec![0; len as usize]);
    }
    let body = format!(
        r#"{{"memoryCount":1,"namespaceCount":1,"sizeBytes":{claimed},"keepBytes":{keep}}}"#
    );
    let (status, _, bytes) = rig
        .broker_call(id, slot, Method::POST, &paths::commit(store, name.1), body)
        .await;
    (status, bytes)
}

/// Sets a store record's sizes through the state layer.
async fn sizes(rig: &Rig, store: StoreId, snapshot: u64, reserved: u64) {
    let record = rig.stores.get(store).await.unwrap().unwrap();
    rig.stores
        .update(record.value.user_id, store, |r| {
            (r.snapshot_bytes, r.reserved_bytes) = (snapshot, reserved);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
}

async fn record(rig: &Rig, store: StoreId) -> knoggin_state::record::StoreRecord {
    rig.stores.get(store).await.unwrap().unwrap().value
}

async fn owner_fence(rig: &Rig, user: UserId) -> Option<u64> {
    rig.db
        .get(&format!("user#{user}"), "storage-allowance")
        .await
        .unwrap()
        .map(|row| row.version)
}

async fn directory_version(rig: &Rig, user: UserId) -> u64 {
    rig.db
        .get("users", &user.to_string())
        .await
        .unwrap()
        .unwrap()
        .version
}

#[tokio::test]
async fn capped_growth_fences_only_its_owner_and_leaves_the_directory_unchanged() {
    let limit = 10 * MIB;
    let rig = capped(limit, limit).await;
    let a = rig.account().await;
    let b = rig.account().await;
    let directory = (
        directory_version(&rig, a.user).await,
        directory_version(&rig, b.user).await,
    );
    let g = rig.generation();
    put_bytes(&rig, a.store, g - 1, 1, vec![0; 1_234]);
    let id = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    let after_open = owner_fence(&rig, a.user).await.unwrap();
    assert_eq!(record(&rig, a.store).await.snapshot_bytes, 1_234);
    assert_eq!(owner_fence(&rig, b.user).await, None);

    assert_eq!(
        room(&rig, id, a.slot(), a.store, 500).await,
        (500, 1_734, limit)
    );
    let after_room = owner_fence(&rig, a.user).await.unwrap();
    assert_eq!(after_room, after_open + 1);
    let other = holding(&rig, b.slot(), b.store).await;
    assert_eq!(
        room(&rig, other, b.slot(), b.store, 500).await,
        (500, 500, limit)
    );
    assert_eq!(owner_fence(&rig, a.user).await, Some(after_room));
    assert!(owner_fence(&rig, b.user).await.is_some());

    assert_eq!(
        commit_sized(&rig, id, a.slot(), a.store, (g, 1), Some(2_048), 2_048, 0)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 2_048);
    let after_commit = owner_fence(&rig, a.user).await.unwrap();
    assert!(after_commit > after_room);
    assert_eq!(
        commit_sized(&rig, id, a.slot(), a.store, (g, 2), Some(1_024), 1_024, 0)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 1_024);
    assert_eq!(owner_fence(&rig, a.user).await, Some(after_commit));
    assert_eq!(
        (
            directory_version(&rig, a.user).await,
            directory_version(&rig, b.user).await
        ),
        directory
    );
}

#[tokio::test]
async fn room_grants_up_to_the_limit_and_no_further() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(
        room(&rig, id, a.slot(), a.store, 6 * MIB).await,
        (6 * MIB, 6 * MIB, 10 * MIB)
    );
    assert_eq!(
        room(&rig, id, a.slot(), a.store, 6 * MIB).await,
        (4 * MIB, 10 * MIB, 10 * MIB)
    );
    assert_eq!(room(&rig, id, a.slot(), a.store, 1).await.0, 0);
    assert_eq!(record(&rig, a.store).await.reserved_bytes, 10 * MIB);
    // At most 64 MiB a call.
    let (status, _, _) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::room(a.store),
            format!(r#"{{"bytes":{}}}"#, 64 * MIB + 1),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn two_stores_reserving_at_once_never_pass_the_limit() {
    for seed in 1..=8_u64 {
        let limit = 10 * MIB;
        let rig = capped(limit, limit).await;
        let a = rig.account().await;
        // Two containers of one user: their own and an isolated app's.
        let app = rig.app(a.user, "isolated").await;
        rig.set_slot_flags(app, true, false).await;
        let mine = holding(&rig, a.slot(), a.store).await;
        let theirs = holding(&rig, Slot::Store(app), app).await;
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            1 + x % (3 * MIB)
        };
        // Four at once per container: as many as the broker takes from one.
        let asks: Vec<(Uuid, Slot, StoreId, u64)> = (0..8)
            .map(|i| {
                if i % 2 == 0 {
                    (mine, a.slot(), a.store, next())
                } else {
                    (theirs, Slot::Store(app), app, next())
                }
            })
            .collect();
        let granted: u64 = futures_util::future::join_all(
            asks.iter()
                .map(|(id, slot, store, bytes)| room(&rig, *id, *slot, *store, *bytes)),
        )
        .await
        .iter()
        .map(|r| r.0)
        .sum();
        let reserved =
            record(&rig, a.store).await.reserved_bytes + record(&rig, app).await.reserved_bytes;
        assert!(granted <= limit, "seed {seed}: {granted} granted");
        assert_eq!(
            reserved, granted,
            "seed {seed}: what was granted is reserved"
        );
    }
}

#[tokio::test]
async fn open_sets_the_real_size_and_clears_a_stale_reservation() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let g = rig.generation();
    put_bytes(&rig, a.store, g - 1, 1, vec![0; 1234]);
    sizes(&rig, a.store, 99, 5 * MIB).await;
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(opened(&body).quota_limit_bytes, Some(10 * MIB));
    let r = record(&rig, a.store).await;
    assert_eq!((r.snapshot_bytes, r.reserved_bytes), (1234, 0));
    // Without a cap the answer names none.
    let free = Rig::start(Options::default()).await;
    let b = free.account().await;
    let id = warm_lease(&free, b.slot(), free.generation()).await;
    let (_, body) = open_as(&free, id, b.slot(), b.store).await;
    assert_eq!(opened(&body).quota_limit_bytes, None);
}

#[tokio::test]
async fn commit_records_the_object_size_not_the_claimed_size() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let id = holding(&rig, a.slot(), a.store).await;
    let g = rig.generation();
    let (status, _) = commit_sized(&rig, id, a.slot(), a.store, (g, 1), Some(5_000), 1, 0).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record(&rig, a.store).await.snapshot_bytes, 5_000);
    // Under a cap, a commit whose object is not in the bucket is refused.
    let (status, _) = commit_sized(&rig, id, a.slot(), a.store, (g, 2), None, 1, 0).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(record(&rig, a.store).await.newest.unwrap().sequence, 1);
}

#[tokio::test]
async fn commit_keeps_no_more_than_was_reserved() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let id = holding(&rig, a.slot(), a.store).await;
    let g = rig.generation();
    room(&rig, id, a.slot(), a.store, 1_000).await;
    // A false keep far above the reservation keeps only what was reserved beyond the object.
    commit_sized(&rig, id, a.slot(), a.store, (g, 1), Some(600), 600, 1 << 40).await;
    let r = record(&rig, a.store).await;
    assert_eq!((r.snapshot_bytes, r.reserved_bytes), (600, 400));
    // An honest keep below that is kept as sent.
    room(&rig, id, a.slot(), a.store, 1_000).await;
    commit_sized(&rig, id, a.slot(), a.store, (g, 2), Some(700), 700, 50).await;
    let r = record(&rig, a.store).await;
    assert_eq!((r.snapshot_bytes, r.reserved_bytes), (700, 50));
}

#[tokio::test]
async fn a_link_past_the_hard_line_is_refused() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let id = holding(&rig, a.slot(), a.store).await;
    let (status, body) = link_as(&rig, id, a.slot(), a.store, 1, 65 * MIB + 1).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    assert_eq!(record(&rig, a.store).await.reserved_bytes, 0, "put back");
    let (status, _) = link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
    // Another store of the account now has 5 MiB to the line.
    let app = rig.app(a.user, "app").await;
    let app_id = holding(&rig, a.slot(), app).await;
    let (status, _) = link_as(&rig, app_id, a.slot(), app, 1, 6 * MIB).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    let (status, _) = link_as(&rig, app_id, a.slot(), app, 1, 5 * MIB).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_link_no_larger_than_the_counted_size_is_granted() {
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let id = holding(&rig, a.slot(), a.store).await;
    // The account is far past its hard line through another store; this one counts 3 MiB.
    let app = rig.app(a.user, "big").await;
    sizes(&rig, app, 500 * MIB, 0).await;
    sizes(&rig, a.store, 2 * MIB, MIB).await;
    let (status, _) = link_as(&rig, id, a.slot(), a.store, 1, 3 * MIB).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = link_as(&rig, id, a.slot(), a.store, 2, 3 * MIB + 1).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 3 * MIB);
}

#[tokio::test]
async fn a_restore_is_never_refused_for_the_quota() {
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let g = rig.generation();
    // The restore's target is far larger than the cap: the open counts it.
    put_bytes(&rig, a.store, g - 1, 1, vec![0; 3 * MIB as usize]);
    put_bytes(&rig, a.store, g - 1, 2, vec![0; 10]);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(Newest {
                generation: g - 1,
                sequence: 2,
            });
            waiting(r, restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opened(&body).restore.is_some());
    assert_eq!(record(&rig, a.store).await.snapshot_bytes, 3 * MIB);
    // The link for its first save is granted past the hard line too; its commit counts
    // only up to the larger of the counted size and the target, plus one room chunk.
    let app = rig.app(a.user, "big").await;
    sizes(&rig, app, 500 * MIB, 0).await;
    let (status, _) = link_as(&rig, id, a.slot(), a.store, 1, 70 * MIB).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_isolated_app_counts_toward_its_owner() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "isolated").await;
    rig.set_slot_flags(app, true, false).await;
    sizes(&rig, a.store, 9 * MIB, MIB - 100).await;
    let id = holding(&rig, Slot::Store(app), app).await;
    assert_eq!(
        room(&rig, id, Slot::Store(app), app, 1_000).await,
        (100, 10 * MIB, 10 * MIB)
    );
}

#[tokio::test]
async fn a_shared_app_is_counted_alone_against_its_own_limit() {
    let rig = capped(10 * MIB, 4 * MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "team").await;
    rig.set_slot_flags(app, false, true).await;
    // The owner is full; the shared app has its own allowance.
    sizes(&rig, a.store, 10 * MIB, 0).await;
    let id = holding(&rig, Slot::Store(app), app).await;
    assert_eq!(
        room(&rig, id, Slot::Store(app), app, 5 * MIB).await,
        (4 * MIB, 4 * MIB, 4 * MIB)
    );
    // And the owner's usage leaves it out.
    let mine = holding(&rig, a.slot(), a.store).await;
    sizes(&rig, a.store, 9 * MIB, 0).await;
    assert_eq!(
        room(&rig, mine, a.slot(), a.store, 2 * MIB).await,
        (MIB, 10 * MIB, 10 * MIB)
    );
}

#[tokio::test]
async fn a_deleted_store_counts_until_it_is_erased() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "deleted").await;
    sizes(&rig, app, 10 * MIB - 100, 0).await;
    rig.stores
        .mark_deleted(a.user, app, rig.clock.now())
        .await
        .unwrap();
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(room(&rig, id, a.slot(), a.store, 1_000).await.0, 100);
}

#[tokio::test]
async fn the_upload_budget_is_counted_per_account() {
    let rig = Rig::start(Options {
        upload_bytes_per_hour: 100,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let isolated = rig.app(a.user, "isolated").await;
    rig.set_slot_flags(isolated, true, false).await;
    let shared = rig.app(a.user, "shared").await;
    rig.set_slot_flags(shared, false, true).await;
    let mine = holding(&rig, a.slot(), a.store).await;
    let iso = holding(&rig, Slot::Store(isolated), isolated).await;
    let team = holding(&rig, Slot::Store(shared), shared).await;
    assert_eq!(
        link_as(&rig, mine, a.slot(), a.store, 1, 60).await.0,
        StatusCode::OK
    );
    // An isolated app is on its owner's budget...
    let (status, body) = link_as(&rig, iso, Slot::Store(isolated), isolated, 1, 60).await;
    assert_eq!(
        (status, code(&body).1.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("upload_budget"))
    );
    // ...a shared app on its own.
    assert_eq!(
        link_as(&rig, team, Slot::Store(shared), shared, 1, 60)
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_quota_off_reads_no_store_list() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let directory = directory_version(&rig, a.user).await;
    let id = holding(&rig, a.slot(), a.store).await;
    // Another store of the user whose record cannot be read: a list of the user's stores
    // would fail.
    let app = rig.app(a.user, "unreadable").await;
    let item = rig
        .db
        .get(&format!("user-stores#{}", a.user), &app.to_string())
        .await
        .unwrap();
    assert!(item.is_some(), "the store item's key");
    let mut broken = item.unwrap();
    broken.doc = serde_json::json!({ "not": "a store" });
    rig.db
        .write(vec![knoggin_state::Write::put(broken, Cond::Any)])
        .await
        .unwrap();
    assert!(rig.stores.list(a.user).await.is_err());
    let g = rig.generation();
    assert_eq!(
        room(&rig, id, a.slot(), a.store, 5 * MIB).await,
        (5 * MIB, 0, 0)
    );
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 70 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) =
        commit_sized(&rig, id, a.slot(), a.store, (g, 1), Some(321), 1, 1 << 30).await;
    assert_eq!(status, StatusCode::OK);
    let r = record(&rig, a.store).await;
    assert_eq!(
        (r.snapshot_bytes, r.reserved_bytes),
        (321, 0),
        "the size is still written, nothing kept"
    );
    assert_eq!(owner_fence(&rig, a.user).await, None);
    assert_eq!(directory_version(&rig, a.user).await, directory);
}

#[tokio::test]
async fn room_with_a_thousand_stores() {
    let rig = capped(10 * MIB, 10 * MIB).await;
    let a = rig.account().await;
    for i in 0..1_000 {
        let app = rig.app(a.user, &format!("app {i}")).await;
        if i % 100 == 0 {
            sizes(&rig, app, 1_000, 0).await;
        }
    }
    let id = holding(&rig, a.slot(), a.store).await;
    let started = std::time::Instant::now();
    let answer = room(&rig, id, a.slot(), a.store, MIB).await;
    println!("room over 1,001 stores took {:?}", started.elapsed());
    assert_eq!(answer, (MIB, MIB + 10_000, 10 * MIB));
}

/// A link granted while a store counted more, committed after a smaller commit lowered
/// what it counts: its object is checked against the hard line like a larger link, so it
/// cannot add to what other stores took in the meantime.
#[tokio::test]
async fn a_commit_larger_than_the_counted_size_is_checked_against_the_hard_line() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(open_as(&rig, id, a.slot(), app).await.0, StatusCode::OK);
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    // No larger than what the store counts now: granted without a check.
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 3, 60 * MIB).await.0,
        StatusCode::OK
    );
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 2, 10).await.0,
        StatusCode::OK
    );
    let (status, _) = commit_sized(&rig, id, a.slot(), a.store, (g, 2), Some(10), 10, 0).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 10);
    // Another store takes the room the commit gave back.
    assert_eq!(
        link_as(&rig, id, a.slot(), app, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, body) = commit_sized(
        &rig,
        id,
        a.slot(),
        a.store,
        (g, 3),
        Some(60 * MIB),
        60 * MIB,
        0,
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    let r = record(&rig, a.store).await;
    assert_eq!((r.newest.unwrap().sequence, r.counted_bytes()), (2, 10));
}

/// The same, with the commit's body held while the store's counted size falls: the
/// commit is checked against the record it writes, not the one it read when it came in.
#[tokio::test]
async fn a_commit_held_while_the_counted_size_falls_is_still_checked() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 3, 60 * MIB).await.0,
        StatusCode::OK
    );
    // The commit reads the record (60 MiB counted), then waits on the bucket listing.
    rig.storage
        .set_fault(knoggin_server::storage::Fault::Stall)
        .await
        .unwrap();
    let meanwhile = async {
        while rig.storage.stalled() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // A smaller commit lowers the store to 10 bytes, and another store takes the room.
        sizes(&rig, a.store, 10, 0).await;
        sizes(&rig, app, 60 * MIB, 0).await;
        rig.storage
            .set_fault(knoggin_server::storage::Fault::None)
            .await
            .unwrap();
    };
    let ((status, body), ()) = tokio::join!(
        commit_sized(
            &rig,
            id,
            a.slot(),
            a.store,
            (g, 3),
            Some(60 * MIB),
            60 * MIB,
            0
        ),
        meanwhile
    );
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    let r = record(&rig, a.store).await;
    assert_eq!((r.newest.is_none(), r.counted_bytes()), (true, 10));
}

#[tokio::test]
async fn change_receipts_reserve_refusal_capacity_across_writers() {
    use knoggin_server::broker::api::{COMMIT_REJECTED, REBASE_REQUIRED};
    use knoggin_server::broker::hard_line;
    use knoggin_state::cleanup::CHANGE_REFUSAL_BUDGET;
    use serde_json::json;

    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let sibling = rig.app(a.user, "sibling").await;
    let g = rig.generation();
    let writer = warm_lease(&rig, a.slot(), g).await;
    assert_eq!(open(&rig, writer, a, "").await.0, StatusCode::OK);
    let payload = vec![0; 2 * knoggin_core::snapshot::PER_FILE_BYTES as usize];
    put_sealed(&rig, a.store, g, 1, payload.clone()).await;
    assert_eq!(
        commit_sized(&rig, writer, a.slot(), a.store, (g, 1), None, MIB, 0)
            .await
            .0,
        StatusCode::OK
    );
    let base_bytes = record_of(&rig, a).await.snapshot_bytes;
    let names = (1..=CHANGE_REFUSAL_BUDGET as u64 - 2).collect::<Vec<_>>();
    for batch in names.chunks(16) {
        rig.stores
            .update(a.user, a.store, |r| {
                for seq in batch {
                    r.remember_rejected_change(at(g - 1, *seq));
                }
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }
    let link = |worker, sequence, parent: Newest| {
        let rig = &rig;
        async move {
            let (status, _, bytes) = rig
                .broker_call(
                    worker,
                    a.slot(),
                    Method::POST,
                    &paths::snapshots(a.store),
                    json!({"sequence": sequence, "sizeBytes": 8, "prev": parent}).to_string(),
                )
                .await;
            (status, bytes)
        }
    };
    let check_rebase = |answer: (StatusCode, Bytes)| {
        assert_eq!(answer.0, StatusCode::CONFLICT, "{:?}", answer.1);
        assert_eq!(code(&answer.1).1.as_deref(), Some(REBASE_REQUIRED));
    };
    let parent = at(g, 1);
    let first = link(writer, 2, parent).await;
    assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
    let offers = tokio::join!(link(writer, 3, parent), link(writer, 4, parent));
    let last = if offers.0.0 == StatusCode::OK {
        check_rebase(offers.1);
        3
    } else {
        assert_eq!(offers.1.0, StatusCode::OK, "{:?}", offers.1.1);
        check_rebase(offers.0);
        4
    };
    // No delivery is necessary to occupy the slot. Link renewal and a full-copy
    // receipt must both leave the two previously granted change receipts intact.
    rig.clock.advance(6 * 60_000);
    assert_eq!(link(writer, 2, parent).await.0, StatusCode::OK);
    check_rebase(link(writer, 5, parent).await);
    assert_eq!(
        link_as(&rig, writer, a.slot(), a.store, 6, 2048).await.0,
        StatusCode::OK
    );
    sizes(&rig, a.store, base_bytes, 0).await;
    sizes(&rig, sibling, hard_line(MIB) - base_bytes, 0).await;
    for sequence in [2, last] {
        let point = at(g, sequence);
        let file = SnapshotFile {
            name: point.name().unwrap(),
            prev: parent.name(),
        };
        rig.storage.insert(
            &names::file_key(a.store, file),
            Bytes::from_static(b"uploaded"),
            Timestamp::from_millis(rig.clock.now()),
        );
        let body = json!({"sizeBytes": 8, "memoryCount": 0, "namespaceCount": 0, "prev": parent})
            .to_string();
        // Replay the exact request to exercise a terminal result whose reply was lost.
        for _ in 0..2 {
            let path = paths::commit(a.store, sequence);
            let commit = rig.broker_call(writer, a.slot(), Method::POST, &path, body.clone());
            let ((status, headers, answer), denied) = tokio::join!(commit, link(writer, 7, parent));
            check_rebase(denied);
            assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{answer:?}");
            assert_eq!(headers[COMMIT_REJECTED], "quota");
        }
        assert!(record_of(&rig, a).await.snapshot_path_rejected([file.name]));
    }
    assert_eq!(record_of(&rig, a).await.newest, Some(parent));
    sizes(&rig, sibling, 0, 0).await;

    let mut newest = parent;
    for _ in 0..3 {
        rig.clock.advance(1000);
        let generation = rig.generation();
        let successor = warm_lease(&rig, a.slot(), generation).await;
        let (status, answer) = open(&rig, successor, a, "").await;
        assert_eq!(status, StatusCode::OK, "{answer:?}");
        assert!(
            !opened(&answer).rebase,
            "the new writer has a usable parent"
        );
        check_rebase(link(successor, 1, newest).await);
        assert_eq!(
            link_as(&rig, successor, a.slot(), a.store, 2, MIB).await.0,
            StatusCode::OK
        );
        put_sealed(&rig, a.store, generation, 2, payload.clone()).await;
        assert_eq!(
            commit_sized(
                &rig,
                successor,
                a.slot(),
                a.store,
                (generation, 2),
                None,
                MIB,
                0
            )
            .await
            .0,
            StatusCode::OK
        );
        newest = at(generation, 2);
        let r = record_of(&rig, a).await;
        assert_eq!(r.newest, Some(newest));
        for sequence in [2, last] {
            assert!(r.snapshot_path_rejected([at(g, sequence).name().unwrap()]));
        }
    }
    let rows = rig
        .db
        .query(
            &format!("snapshots#{}", a.store),
            "cleanup-refused#",
            CHANGE_REFUSAL_BUDGET + 1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), CHANGE_REFUSAL_BUDGET);
}

#[tokio::test]
async fn an_open_preserves_a_legacy_refusal_after_the_version_returns() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let writer = warm_lease(&rig, a.slot(), g).await;
    let refused = at(g, 3);
    let legacy = AbandonedRange {
        from: at(g, 2),
        to: Some(at(g, 4)),
        target: refused,
        evicted: true,
        evicted_ms: Some(rig.clock.now()),
    };
    rig.stores
        .update(a.user, a.store, |r| {
            r.abandoned.push(legacy);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = open(&rig, writer, a, "").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(opened(&body).next_sequence > refused.sequence);
    let r = record_of(&rig, a).await;
    assert!(!r.abandoned(refused));
    assert!(r.snapshot_path_rejected([refused.name().unwrap()]));
    rig.clock.advance(29 * knoggin_core::time::MILLIS_PER_DAY);
    let file = SnapshotFile {
        name: refused.name().unwrap(),
        prev: at(g, 1).name(),
    };
    rig.storage.insert(
        &names::file_key(a.store, file),
        Bytes::from_static(b"recovered old object"),
        Timestamp::from_millis(rig.clock.now()),
    );
    let successor = warm_lease(&rig, a.slot(), rig.generation()).await;
    let (status, body) = open(&rig, successor, a, "").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(opened(&body).chain.is_empty());
    assert!(record_of(&rig, a).await.snapshot_path_rejected([file.name]));
}

/// An upload granted while the store counted more and never committed: opening the store
/// again would make it the store's data after other stores took the room. Handing it out is
/// checked against the hard line like a larger link.
#[tokio::test]
async fn an_open_checks_an_upload_above_the_newest_against_the_hard_line() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(open_as(&rig, id, a.slot(), app).await.0, StatusCode::OK);
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 3, 60 * MIB).await.0,
        StatusCode::OK
    );
    put_bytes(&rig, a.store, g, 3, vec![0; 60 * MIB as usize]);
    // A smaller, lower commit lowers what the store counts; another store takes the room.
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 2, 10).await.0,
        StatusCode::OK
    );
    let (status, _) = commit_sized(&rig, id, a.slot(), a.store, (g, 2), Some(10), 10, 0).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        link_as(&rig, id, a.slot(), app, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) =
        commit_sized(&rig, id, a.slot(), app, (g, 1), Some(60 * MIB), 60 * MIB, 0).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 10);
    // Once the other store is forgotten down, the upload is handed out and counted.
    sizes(&rig, app, 0, 0).await;
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        opened(&body).chain.last().unwrap().clone().size_bytes,
        60 * MIB
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
}

/// An open that hands out an upload smaller than the newest committed snapshot keeps
/// counting that snapshot, since a later open may still hand it out.
#[tokio::test]
async fn an_open_keeps_counting_the_newest_committed_snapshot() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(open_as(&rig, id, a.slot(), app).await.0, StatusCode::OK);
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) = commit_sized(
        &rig,
        id,
        a.slot(),
        a.store,
        (g, 1),
        Some(60 * MIB),
        60 * MIB,
        0,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A small upload above it, never committed, and the store opened again.
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 2, 10).await.0,
        StatusCode::OK
    );
    put_bytes(&rig, a.store, g, 2, vec![0; 10]);
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(opened(&body).chain.last().unwrap().clone().size_bytes, 10);
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
    // So no other store takes that room, and an open from below the upload hands out what
    // the store counts.
    let (status, _) = link_as(&rig, id, a.slot(), app, 1, 60 * MIB).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    let after = format!(r#"{{"after":{{"generation":{g},"sequence":2}}}}"#);
    let (status, body) = open(&rig, id, a, &after).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        opened(&body).chain.last().unwrap().clone().size_bytes,
        60 * MIB
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
}

/// A store that loaded a small upload above a large committed snapshot, deleted and the
/// delete undone: clearing its reserved room leaves the committed snapshot counted, so no
/// other store takes that room.
#[tokio::test]
async fn a_delete_undone_leaves_the_newest_committed_snapshot_counted() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(open_as(&rig, id, a.slot(), app).await.0, StatusCode::OK);
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) = commit_sized(
        &rig,
        id,
        a.slot(),
        a.store,
        (g, 1),
        Some(60 * MIB),
        60 * MIB,
        0,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 2, 10).await.0,
        StatusCode::OK
    );
    put_bytes(&rig, a.store, g, 2, vec![0; 10]);
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(opened(&body).chain.last().unwrap().clone().size_bytes, 10);
    rig.stores
        .mark_deleted(a.user, a.store, rig.clock.now())
        .await
        .unwrap();
    rig.stores
        .update(a.user, a.store, |r| {
            r.deleted_at_ms = None;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
    let (status, _) = link_as(&rig, id, a.slot(), app, 1, 60 * MIB).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    let after = format!(r#"{{"after":{{"generation":{g},"sequence":2}}}}"#);
    let (status, body) = open(&rig, id, a, &after).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        opened(&body).chain.last().unwrap().clone().size_bytes,
        60 * MIB
    );
}

/// However a store came to count less than its newest committed snapshot, an open that
/// hands that snapshot out is checked against the hard line, and a refused open leaves the
/// store counting what it did, so the next open is checked again.
#[tokio::test]
async fn an_open_that_raises_the_counted_size_is_checked_against_the_hard_line() {
    // The hard line of 1 MiB is 65 MiB.
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "app").await;
    let id = holding(&rig, a.slot(), a.store).await;
    assert_eq!(open_as(&rig, id, a.slot(), app).await.0, StatusCode::OK);
    let g = rig.generation();
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) = commit_sized(
        &rig,
        id,
        a.slot(),
        a.store,
        (g, 1),
        Some(60 * MIB),
        60 * MIB,
        0,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    put_bytes(&rig, a.store, g, 2, vec![0; 10]);
    // The store counts only the small upload above its newest.
    sizes(&rig, a.store, 10, 0).await;
    assert_eq!(
        link_as(&rig, id, a.slot(), app, 1, 60 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _) =
        commit_sized(&rig, id, a.slot(), app, (g, 1), Some(60 * MIB), 60 * MIB, 0).await;
    assert_eq!(status, StatusCode::OK);
    let after = format!(r#"{{"after":{{"generation":{g},"sequence":2}}}}"#);
    for _ in 0..2 {
        let (status, body) = open(&rig, id, a, &after).await;
        assert_eq!(
            (status, code(&body)),
            (
                StatusCode::INSUFFICIENT_STORAGE,
                ("resource_exhausted".into(), Some("quota".into()))
            )
        );
        assert_eq!(record(&rig, a.store).await.counted_bytes(), 10);
    }
    // Once the other store is forgotten down, the committed snapshot is handed out.
    sizes(&rig, app, 0, 0).await;
    let (status, body) = open(&rig, id, a, &after).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        opened(&body).chain.last().unwrap().clone().size_bytes,
        60 * MIB
    );
    assert_eq!(record(&rig, a.store).await.counted_bytes(), 60 * MIB);
}

/// While a restore waits, only the restore's own commit is spared the hard line.
#[tokio::test]
async fn a_restore_waiting_spares_only_its_own_commit() {
    let rig = capped(MIB, MIB).await;
    let a = rig.account().await;
    let g = rig.generation();
    put_bytes(&rig, a.store, g - 1, 1, vec![0; 10]);
    put_bytes(&rig, a.store, g - 1, 2, vec![0; 10]);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(Newest {
                generation: g - 1,
                sequence: 2,
            });
            waiting(r, restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, body) = open_as(&rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opened(&body).restore.is_some());
    // The account is far past its hard line through another store.
    let app = rig.app(a.user, "big").await;
    sizes(&rig, app, 500 * MIB, 0).await;
    // Links are granted while the restore waits; a commit that is not the restore's is
    // checked all the same.
    assert_eq!(
        link_as(&rig, id, a.slot(), a.store, 1, 70 * MIB).await.0,
        StatusCode::OK
    );
    let (status, _, body) = restore_commit(&rig, id, a, (g, 1), 70 * MIB, None).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    let target = (g - 1, 1);
    let (status, _, body) = restore_commit(&rig, id, a, (g, 2), 2 * MIB, Some(target)).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let r = record(&rig, a.store).await;
    assert_eq!((r.restore.is_none(), r.snapshot_bytes), (true, 2 * MIB));
}

/// A commit of `name` whose object is `size` bytes, completing the restore of `restored`
/// when given.
async fn restore_commit(
    rig: &Rig,
    id: Uuid,
    a: Account,
    name: (u64, u64),
    size: u64,
    restored: Option<(u64, u64)>,
) -> (StatusCode, http::HeaderMap, Bytes) {
    let mut body = serde_json::json!({
        "memoryCount": 1,
        "namespaceCount": 1,
        "sizeBytes": size,
        "keepBytes": 0,
    });
    if let Some(target) = restored {
        body["restored"] = restored_of(rig, a.store, target).await;
    }
    put_bytes(rig, a.store, name.0, name.1, vec![0; size as usize]);
    rig.broker_call(
        id,
        a.slot(),
        Method::POST,
        &paths::commit(a.store, name.1),
        body.to_string(),
    )
    .await
}

/// A store whose restore of (g - 1, 1), `target` bytes, waits and is opened, while the
/// account is far past its hard line (1 MiB cap, 65 MiB line) through another store.
async fn restore_opened_past_the_line(rig: &Rig, target: u64) -> (Account, Uuid) {
    let a = rig.account().await;
    let g = rig.generation();
    put_bytes(rig, a.store, g - 1, 1, vec![0; target as usize]);
    put_bytes(rig, a.store, g - 1, 2, vec![0; 10]);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(Newest {
                generation: g - 1,
                sequence: 2,
            });
            waiting(r, restore_of(g - 1, 1, now));
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    let id = warm_lease(rig, a.slot(), g).await;
    let (status, body) = open_as(rig, id, a.slot(), a.store).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opened(&body).restore.is_some());
    let app = rig.app(a.user, "big").await;
    sizes(rig, app, 500 * MIB, 0).await;
    (a, id)
}

/// A restore's own commit is spared the hard line only up to its target's size (or what
/// the store counts, if more) plus one chunk of room: hostile code cannot make it any
/// size once the user asks for a restore.
#[tokio::test]
async fn a_restore_commit_is_spared_only_up_to_its_target_and_one_chunk() {
    let rig = capped(MIB, MIB).await;
    let (a, id) = restore_opened_past_the_line(&rig, 3 * MIB).await;
    let g = rig.generation();
    let target = Some((g - 1, 1));
    let bound = 3 * MIB + knoggin_http::host::ROOM_CHUNK;
    let (status, _, body) = restore_commit(&rig, id, a, (g, 1), bound + 1, target).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::INSUFFICIENT_STORAGE,
            ("resource_exhausted".into(), Some("quota".into()))
        )
    );
    let r = record(&rig, a.store).await;
    assert_eq!(
        (
            r.restore.is_some(),
            r.newest.unwrap().sequence,
            r.counted_bytes()
        ),
        (true, 2, 3 * MIB),
        "nothing was written"
    );
    let (status, _, body) = restore_commit(&rig, id, a, (g, 2), bound, target).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let r = record(&rig, a.store).await;
    assert_eq!((r.restore.is_none(), r.snapshot_bytes), (true, bound));
}

/// An honest restore of a target far past the hard line, saved with a little more than
/// it loaded, is still accepted.
#[tokio::test]
async fn an_honest_restore_of_a_large_target_is_accepted() {
    let rig = capped(MIB, MIB).await;
    let (a, id) = restore_opened_past_the_line(&rig, 80 * MIB).await;
    let g = rig.generation();
    let (status, _, body) = restore_commit(&rig, id, a, (g, 1), 81 * MIB, Some((g - 1, 1))).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let r = record(&rig, a.store).await;
    assert_eq!((r.restore.is_none(), r.snapshot_bytes), (true, 81 * MIB));
}

/// Container code that lies: it calls `room`, `snapshots`, `commit` and `open` directly
/// across 50 stores, with false sizes and `keepBytes`, uploads it never commits, and opens
/// from below its newest, while the owner deletes stores and undoes it. The stores' newest
/// committed objects, and what each holds live (what its last open handed out, or its
/// newest commit since), never pass the hard line together, and no granted object does.
#[tokio::test]
async fn hostile_container_code_never_passes_the_hard_line() {
    for seed in 1..=8 {
        hostile_run(seed).await;
    }
}

async fn hostile_run(seed: u64) {
    let limit = 4 * MIB;
    let hard = knoggin_server::broker::hard_line(limit);
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(limit),
        memory_limit_bytes: 4 << 30,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let mut stores = vec![a.store];
    for i in 0..49 {
        stores.push(rig.app(a.user, &format!("app {i}")).await);
    }
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    for store in &stores {
        assert_eq!(open_as(&rig, id, a.slot(), *store).await.0, StatusCode::OK);
    }
    let mut x: u64 = seed;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let mut sequence = vec![0_u64; stores.len()];
    // Links granted and not committed yet, per store: (sequence, size).
    let mut links: Vec<Vec<(u64, u64)>> = vec![Vec::new(); stores.len()];
    // What each store holds live.
    let mut live = vec![0_u64; stores.len()];
    for round in 0..800 {
        if round % 100 == 99 {
            // Past the broker's calls per minute of one container.
            rig.clock.advance(61_000);
        }
        // Mostly a few stores, so that one store's calls follow each other.
        let i = match next(4) {
            0 => next(stores.len() as u64),
            _ => next(3),
        } as usize;
        let store = stores[i];
        match next(6) {
            0 => {
                let ask = next(64 * MIB);
                let (status, _, _) = rig
                    .broker_call(
                        id,
                        a.slot(),
                        Method::POST,
                        &paths::room(store),
                        format!(r#"{{"bytes":{ask}}}"#),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "seed {seed} round {round}");
            }
            1 => {
                sequence[i] += 1;
                let len = match next(2) {
                    0 => next(limit),
                    _ => next(hard + MIB),
                };
                let (status, _) = link_as(&rig, id, a.slot(), store, sequence[i], len).await;
                if status == StatusCode::OK {
                    assert!(len <= hard, "seed {seed} round {round}: a link of {len}");
                    links[i].push((sequence[i], len));
                }
            }
            // The store opened again, from its newest or from below any object it has.
            2 => {
                let prefix = names::snapshot_prefix(store);
                let listed = rig.storage.list(&prefix).await.unwrap();
                let body = match next(listed.len() as u64 + 1) as usize {
                    0 => CHAIN_OPEN.to_owned(),
                    k => {
                        let n = names::name_in(&prefix, &listed[k - 1].key).unwrap().name;
                        format!(
                            r#"{{"chainOpen":true,"after":{{"generation":{},"sequence":{}}}}}"#,
                            n.generation(),
                            n.sequence()
                        )
                    }
                };
                let (status, _, answer) = rig
                    .broker_call(id, a.slot(), Method::POST, &paths::open(store), body)
                    .await;
                if status == StatusCode::OK {
                    live[i] = opened(&answer).chain.last().map_or(0, |s| s.size_bytes);
                }
            }
            // The owner deletes the store and undoes it.
            5 => {
                rig.stores
                    .mark_deleted(a.user, store, rig.clock.now())
                    .await
                    .unwrap();
                rig.stores
                    .update(a.user, store, |r| {
                        r.deleted_at_ms = None;
                        Ok::<_, StateError>(())
                    })
                    .await
                    .unwrap();
            }
            // Any link still held is uploaded, and mostly committed, in any order, with a
            // false claim and a false keep.
            _ if !links[i].is_empty() => {
                let pick = next(links[i].len() as u64) as usize;
                let (s, len) = links[i].swap_remove(pick);
                if next(3) == 0 {
                    put_bytes(&rig, store, g, s, vec![0; len as usize]);
                } else {
                    let keep = next(u64::MAX / 2);
                    let claimed = next(len + 1);
                    let before = record(&rig, store).await.newest;
                    commit_sized(&rig, id, a.slot(), store, (g, s), Some(len), claimed, keep).await;
                    if record(&rig, store).await.newest != before {
                        live[i] = len;
                    }
                }
            }
            _ => {}
        }
        // Thinning's part, so that the test's bucket stays small: nothing below the newest.
        if let Some(n) = record(&rig, store).await.newest {
            let newest = SnapshotName::new(n.generation, n.sequence).unwrap();
            let prefix = names::snapshot_prefix(store);
            for o in rig.storage.list(&prefix).await.unwrap() {
                if names::name_in(&prefix, &o.key).is_some_and(|n| n.name < newest) {
                    rig.storage.remove(&o.key);
                }
            }
        }
        // Per store, the larger of its newest committed object and what it holds live.
        let mut held = 0;
        for (k, s) in stores.iter().enumerate() {
            let newest = match record(&rig, *s).await.newest {
                Some(n) => {
                    let name = SnapshotName::new(n.generation, n.sequence).unwrap();
                    let key = names::snapshot_key(*s, name);
                    rig.storage.get(&key).map_or(0, |b| b.len() as u64)
                }
                None => 0,
            };
            held += newest.max(live[k]);
        }
        assert!(
            held <= hard,
            "seed {seed} round {round}: the stores hold {held}"
        );
    }
}

async fn change_link(
    rig: &Rig,
    id: Uuid,
    a: Account,
    sequence: u64,
    prev: SnapshotName,
    len: u64,
) -> (StatusCode, Bytes) {
    let (status, _, body) = rig.broker_call(id, a.slot(), Method::POST, &paths::snapshots(a.store),
        serde_json::json!({"sequence": sequence, "prev": NameParts::from(prev), "sizeBytes": len}).to_string()).await;
    (status, body)
}

async fn commit_change(rig: &Rig, id: Uuid, a: Account, file: SnapshotFile) -> (StatusCode, Bytes) {
    let (status, _, body) = rig
        .broker_call(
            id,
            a.slot(),
            Method::POST,
            &paths::commit(a.store, file.name.sequence()),
            serde_json::json!({"memoryCount": 1, "namespaceCount": 1,
            "sizeBytes": 1, "prev": file.prev.map(NameParts::from)})
            .to_string(),
        )
        .await;
    (status, body)
}

fn make_change(
    a: Account,
    answer: &OpenAnswer,
    sequence: u64,
    prev: SnapshotName,
) -> (SnapshotFile, Vec<u8>) {
    let g = answer.generation;
    let file = SnapshotFile {
        name: SnapshotName::new(g, sequence).unwrap(),
        prev: Some(prev),
    };
    let key = DataKey::from_base64url(&answer.data_key.0).unwrap();
    let header = Header::new(a.store, g, sequence, 0, 1, wrapped_of(answer));
    (file, seal_to_vec(header, key, b"changes".to_vec()))
}

async fn branch_base(rig: &Rig, a: Account) -> SnapshotName {
    let g = rig.generation();
    let base = SnapshotName::new(g - 1, 1).unwrap();
    put_sealed(rig, a.store, g - 1, 1, vec![7; 3 << 20]).await;
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(base.into());
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    base
}

#[tokio::test]
async fn a_new_container_fails_closed_against_the_standalone_open_wire() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(support::quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, support::settings(600, 1 << 30)).await,
        StatusCode::OK
    );
    rig.standalone_open
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let path = paths::open(a.store);
    let (status, _, body) = rig
        .broker_call(c.id, a.slot(), Method::POST, &path, "{}")
        .await;
    assert_eq!(status, StatusCode::OK);
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply.get("snapshot"), Some(&serde_json::Value::Null));
    assert!(serde_json::from_slice::<OpenAnswer>(&body).is_err());
    let (status, _, body) = rig
        .broker_call(c.id, a.slot(), Method::POST, &path, CHAIN_OPEN)
        .await;
    assert_eq!(
        (status, code(&body).0.as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let before = rig.stores.get(a.store).await.unwrap().unwrap();
    assert_eq!(
        c.save(a, "must not open empty").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let after = rig.stores.get(a.store).await.unwrap().unwrap();
    assert_eq!((after.version, after.value), (before.version, before.value));
    assert!(support::snapshots(&rig, a.store).is_empty());

    let base = branch_base(&rig, a).await;
    let point = SnapshotName::new(g - 1, 2).unwrap();
    let key = names::file_key(
        a.store,
        SnapshotFile {
            name: point,
            prev: Some(base),
        },
    );
    rig.storage
        .insert(&key, vec![1], Timestamp::from_millis(rig.clock.now()));
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(point.into());
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let before = rig.stores.get(a.store).await.unwrap().unwrap();
    let (status, _, body) = rig
        .broker_call(c.id, a.slot(), Method::POST, &path, "{}")
        .await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::LOCKED,
            ("store_locked".into(), Some("snapshot_unreadable".into()))
        )
    );
    let after = rig.stores.get(a.store).await.unwrap().unwrap();
    assert_eq!((after.version, after.value), (before.version, before.value));
}

#[tokio::test]
async fn a_commit_and_thinning_preserve_the_delete_of_a_needed_ancestor() {
    use knoggin_server::admin::{Admin, AdminError, RestoreFlags};
    use knoggin_server::lifecycle::Lifecycle;
    use knoggin_server::settings::RetentionSettings;
    use knoggin_state::record::{Keeper, KeeperId};

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let base = branch_base(&rig, a).await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    let answer = opened(&open(&rig, id, a, "").await.1);
    let mut parent = base;
    let mut keys = vec![names::snapshot_key(a.store, base)];
    let mut points = Vec::new();
    for seq in 1..=3 {
        rig.clock.advance(if seq == 3 {
            26 * 60 * 60 * 1000
        } else {
            60_000
        });
        let at = Timestamp::from_millis(rig.clock.now());
        let (file, bytes) = make_change(a, &answer, seq, parent);
        let (status, _) = change_link(&rig, id, a, seq, parent, bytes.len() as u64).await;
        assert_eq!(status, StatusCode::OK);
        let key = names::file_key(a.store, file);
        rig.storage.insert(&key, bytes, at);
        assert_eq!(commit_change(&rig, id, a, file).await.0, StatusCode::OK);
        points.push((file.name, at));
        keys.push(key);
        parent = file.name;
        if seq == 2 {
            let now = rig.clock.now();
            rig.stores
                .update(a.user, a.store, |r| {
                    r.keep(
                        base.into(),
                        Keeper {
                            by: KeeperId::Local,
                            operator: true,
                            at_ms: now,
                            until_ms: None,
                            request_id: None,
                        },
                        0,
                        now,
                    )
                    .unwrap();
                    r.mark_of(points[0].0.into(), now).unwrap().delete_due_ms =
                        Some(now + 24 * 60 * 60 * 1000);
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
        }
    }
    let (deleted, removed_at) = points[0];
    assert!(
        record_of(&rig, a)
            .await
            .snapshot_removed(deleted.into(), rig.clock.now())
    );
    let lifecycle = Lifecycle {
        db: rig.db.clone(),
        postgres: None,
        storage: rig.storage.clone(),
        retention: RetentionSettings {
            days: 7,
            soft_delete_days: 7,
        },
    };
    assert_eq!(
        lifecycle
            .run_once(Timestamp::from_millis(rig.clock.now()))
            .await
            .unwrap()
            .snapshots_deleted,
        0
    );
    assert!(keys.iter().all(|key| rig.storage.get(key).is_some()));
    let admin = Admin::new(
        rig.db.clone(),
        std::sync::Arc::new(knoggin_state::testing::test_field_keys()),
        rig.storage.clone(),
        rig.clock.clock(),
    );
    assert_eq!(admin.pick_at(a.store, removed_at, 7).await.unwrap(), base);
    let refused = admin
        .restore(
            a.store,
            deleted,
            RestoreFlags {
                undo_forgets: true,
                below_floor: true,
            },
            std::time::Duration::ZERO,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, AdminError::Refused(message) if message == "That snapshot was removed.")
    );
    let next = warm_lease(&rig, a.slot(), rig.generation()).await;
    let (status, reply) = open(&rig, next, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&reply);
    assert_eq!(answer.chain.len(), 4);

    // The newest now has no dependency on the deleted point. Only a keep holds the
    // old chain, so an open can succeed even when that chain's middle file is omitted.
    let (kept, kept_at) = points[2];
    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.release(base.into(), KeeperId::Local, now);
            r.keep(
                kept.into(),
                Keeper {
                    by: KeeperId::Local,
                    operator: false,
                    at_ms: now,
                    until_ms: None,
                    request_id: None,
                },
                1,
                now,
            )
            .unwrap();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let newest = SnapshotName::new(answer.generation, answer.next_sequence).unwrap();
    rig.clock.advance(1_000);
    put_sealed(
        &rig,
        a.store,
        newest.generation(),
        newest.sequence(),
        vec![3; 128],
    )
    .await;
    assert_eq!(
        commit_sized(
            &rig,
            next,
            a.slot(),
            a.store,
            (newest.generation(), newest.sequence()),
            None,
            128,
            0
        )
        .await
        .0,
        StatusCode::OK
    );
    rig.storage
        .omit_from_next_listing(&names::snapshot_prefix(a.store), &keys[1]);
    rig.clock.advance(1_000);
    let holder = warm_lease(&rig, a.slot(), rig.generation()).await;
    let (status, reply) = open(&rig, holder, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let chain = opened(&reply).chain;
    assert_eq!(chain.len(), 1);
    assert_eq!(
        (chain[0].generation, chain[0].sequence),
        (newest.generation(), newest.sequence())
    );
    let read = record_of(&rig, a).await;
    assert_eq!(read.newest, Some(newest.into()));
    assert!(read.snapshot_removed(deleted.into(), rig.clock.now()));
    assert!(keys.iter().all(|key| rig.storage.get(key).is_some()));
    assert_eq!(admin.pick_at(a.store, removed_at, 7).await.unwrap(), base);
    assert_eq!(admin.pick_at(a.store, kept_at, 7).await.unwrap(), kept);
    let refused = admin
        .restore(
            a.store,
            deleted,
            RestoreFlags::default(),
            std::time::Duration::ZERO,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, AdminError::Refused(message) if message == "That snapshot was removed.")
    );

    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            r.release(kept.into(), KeeperId::Local, now);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    rig.clock.advance(8 * 24 * 60 * 60 * 1000);
    assert_eq!(
        lifecycle
            .run_once(Timestamp::from_millis(rig.clock.now()))
            .await
            .unwrap()
            .snapshots_deleted,
        keys.len()
    );
    assert!(keys.iter().all(|key| rig.storage.get(key).is_none()));
    let holder = warm_lease(&rig, a.slot(), rig.generation()).await;
    assert_eq!(open(&rig, holder, a, "").await.0, StatusCode::OK);
    assert!(
        !record_of(&rig, a)
            .await
            .snapshot_removed(deleted.into(), rig.clock.now())
    );
}

#[tokio::test]
async fn the_broker_commits_and_opens_generation_thirty_three_then_requires_a_full_copy() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    put_sealed(&rig, a.store, g - 32, 1, vec![7; 12 << 20]).await;
    let mut prev = SnapshotName::new(g - 32, 1).unwrap();
    for generation in g - 31..g {
        let name = SnapshotName::new(generation, 1).unwrap();
        let (key, wrapped) = rig
            .keys
            .generate(KeyScope {
                store: a.store,
                generation,
            })
            .await
            .unwrap();
        let bytes = seal_to_vec(
            Header::new(a.store, generation, 1, 0, 1, wrapped),
            key,
            vec![7],
        );
        rig.storage.insert(
            &names::file_key(
                a.store,
                SnapshotFile {
                    name,
                    prev: Some(prev),
                },
            ),
            bytes,
            Timestamp::from_millis(rig.clock.now()),
        );
        prev = name;
    }
    rig.stores
        .update(a.user, a.store, |r| {
            r.newest = Some(prev.into());
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let id = warm_lease(&rig, a.slot(), g).await;
    let (status, body) = open(&rig, id, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&body);
    assert_eq!((answer.chain.len(), answer.keys.len()), (32, 32));
    let (file, bytes) = make_change(a, &answer, 1, prev);
    let (status, body) = change_link(&rig, id, a, 1, prev, bytes.len() as u64).await;
    assert_eq!(status, StatusCode::OK);
    let link: UploadLink = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        send_link(
            &rig,
            id,
            a.slot(),
            Method::PUT,
            &link.url,
            &link.headers,
            &bytes
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(commit_change(&rig, id, a, file).await.0, StatusCode::OK);
    assert_eq!(record_of(&rig, a).await.chain.unwrap().generations, 33);

    let next = warm_lease(&rig, a.slot(), g + 1).await;
    let (status, body) = open(&rig, next, a, "").await;
    assert_eq!(status, StatusCode::OK);
    let answer = opened(&body);
    assert_eq!((answer.chain.len(), answer.keys.len()), (33, 33));
    assert_eq!(answer.chain.last().unwrap().generation, g);
    assert!(answer.keys.iter().all(|key| key.read_key.is_some()));
    let (status, body) = change_link(&rig, next, a, 1, file.name, 1).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::CONFLICT,
            ("conflict".into(), Some("rebase_required".into()))
        )
    );
    assert_eq!(upload_link(&rig, next, a, 1, 1).await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_broker_checks_file_count_cost_and_floor_independently() {
    use knoggin_core::snapshot::PER_FILE_BYTES;

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let prev = branch_base(&rig, a).await;
    let id = warm_lease(&rig, a.slot(), rig.generation()).await;
    assert_eq!(open(&rig, id, a, "").await.0, StatusCode::OK);
    let above = SnapshotName::new(prev.generation(), prev.sequence() + 1).unwrap();
    for (i, (bound, files, base_bytes, floor, len, success)) in [
        ("last file", 511, 200 << 20, prev, 1, true),
        ("too many files", 512, 200 << 20, prev, 1, false),
        (
            "cost at the limit",
            1,
            2 * PER_FILE_BYTES + 2,
            prev,
            1,
            true,
        ),
        (
            "cost one byte over",
            1,
            2 * PER_FILE_BYTES + 2,
            prev,
            2,
            false,
        ),
        ("parent at the floor", 1, 200 << 20, prev, 1, true),
        ("parent below the floor", 1, 200 << 20, above, 1, false),
    ]
    .into_iter()
    .enumerate()
    {
        rig.stores
            .update(a.user, a.store, |r| {
                let head = r.snapshot_writer.as_mut().unwrap().head.as_mut().unwrap();
                head.change_files = files;
                head.change_bytes = 1;
                head.base_bytes = base_bytes;
                r.purge_below = Some(floor.into());
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        let (status, body) = change_link(&rig, id, a, i as u64 + 1, prev, len).await;
        if success {
            assert_eq!(status, StatusCode::OK, "{bound}");
        } else {
            assert_eq!(
                (status, code(&body)),
                (
                    StatusCode::CONFLICT,
                    ("conflict".into(), Some("rebase_required".into()))
                ),
                "{bound}"
            );
        }
    }
}

#[tokio::test]
async fn a_change_uploaded_before_a_crash_is_recovered_without_rolling_back_committed_data() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let base = branch_base(&rig, a).await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    let open_answer = opened(&open(&rig, id, a, "").await.1);
    let (file, bytes) = make_change(a, &open_answer, 1, base);
    let key = names::file_key(a.store, file);
    let (status, body) = change_link(&rig, id, a, 1, base, bytes.len() as u64).await;
    assert_eq!(status, StatusCode::OK);
    let link: UploadLink = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        send_link(
            &rig,
            id,
            a.slot(),
            Method::PUT,
            &link.url,
            &link.headers,
            &bytes
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(record_of(&rig, a).await.newest, Some(base.into()));
    assert_eq!(rig.storage.keys().last(), Some(&key));

    let seen = rig.storage.seen().len();
    let next = warm_lease(&rig, a.slot(), g + 1).await;
    let answer = opened(&open(&rig, next, a, "").await.1);
    assert_eq!(
        answer
            .chain
            .iter()
            .map(|l| (l.generation, l.prev))
            .collect::<Vec<_>>(),
        [(g - 1, None), (g, Some(base.into()))]
    );
    assert_eq!(
        answer.keys.iter().map(|k| k.generation).collect::<Vec<_>>(),
        [g - 1, g]
    );
    assert!(answer.keys.iter().all(|k| k.read_key.is_some()));
    assert_eq!(
        rig.storage.seen()[seen..]
            .iter()
            .filter(|r| r.range.is_some())
            .count(),
        2
    );

    let after = serde_json::json!({"after": NameParts::from(file.name)}).to_string();
    let fallback = opened(&open(&rig, next, a, &after).await.1);
    assert_eq!(fallback.chain.len(), 1);
    assert_eq!(fallback.chain[0].generation, g - 1);
    let after = serde_json::json!({"after": NameParts::from(base)}).to_string();
    assert_eq!(open(&rig, next, a, &after).await.0, StatusCode::LOCKED);
}

#[tokio::test]
async fn a_signed_change_landing_after_the_next_holder_opens_is_stale() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let base = branch_base(&rig, a).await;
    let g = rig.generation();
    let old = warm_lease(&rig, a.slot(), g).await;
    let answer = opened(&open(&rig, old, a, "").await.1);
    let (stale, stale_bytes) = make_change(a, &answer, 1, base);
    let (status, body) = change_link(&rig, old, a, 1, base, stale_bytes.len() as u64).await;
    assert_eq!(status, StatusCode::OK);
    let upload: UploadLink = serde_json::from_slice(&body).unwrap();

    let new = warm_lease(&rig, a.slot(), g + 1).await;
    let current = opened(&open(&rig, new, a, "").await.1);
    assert_eq!(current.chain.len(), 1);
    assert_eq!(
        send_link(
            &rig,
            old,
            a.slot(),
            Method::PUT,
            &upload.url,
            &upload.headers,
            &stale_bytes
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    // A direct bucket upload may finish after ownership changed. Model that arrival
    // separately from the one-host relay, which already rejected the former holder.
    rig.storage.insert(
        &names::file_key(a.store, stale),
        stale_bytes,
        Timestamp::from_millis(rig.clock.now()),
    );
    let current = opened(&open(&rig, new, a, "").await.1);
    assert_eq!(current.chain.len(), 1);
    assert_eq!(current.chain[0].generation, g - 1);
    let (file, bytes) = make_change(a, &current, 1, base);
    let prefix = names::snapshot_prefix(a.store);
    let lists = rig.storage.lists().len();
    let (status, body) = change_link(&rig, new, a, 1, base, bytes.len() as u64).await;
    assert_eq!(status, StatusCode::OK);
    let upload: UploadLink = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        send_link(
            &rig,
            new,
            a.slot(),
            Method::PUT,
            &upload.url,
            &upload.headers,
            &bytes
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(commit_change(&rig, new, a, file).await.0, StatusCode::OK);
    assert_eq!(
        &rig.storage.lists()[lists..],
        [
            format!("{prefix}{}.", file.name),
            names::file_key(a.store, file)
        ]
    );
    assert_eq!(record_of(&rig, a).await.newest, Some(file.name.into()));
    let record = record_of(&rig, a).await;
    let chain = record.chain.unwrap();
    assert_eq!(
        (chain.base, chain.tip, chain.change_files, chain.generations),
        (base.into(), file.name.into(), 1, 2)
    );
    assert_eq!(
        (chain.change_bytes, record.snapshot_bytes),
        (bytes.len() as u64, chain.base_bytes + bytes.len() as u64)
    );
    let (taken, body) = upload_link(&rig, new, a, 1, 1).await;
    assert_eq!(
        (taken, code(&body).1.as_deref()),
        (StatusCode::CONFLICT, Some("name_taken"))
    );
    let absent = SnapshotName::new(g, 4).unwrap();
    assert_eq!(
        change_link(&rig, new, a, 2, absent, 1).await.0,
        StatusCode::BAD_REQUEST
    );

    // A third holder can open the acknowledged path. Hiding its base locks the store.
    let third = warm_lease(&rig, a.slot(), g + 2).await;
    assert_eq!(opened(&open(&rig, third, a, "").await.1).chain.len(), 2);
    rig.storage.remove(&names::snapshot_key(a.store, base));
    assert_eq!(open(&rig, third, a, "").await.0, StatusCode::LOCKED);
}

#[tokio::test]
async fn refreshing_expired_links_keeps_the_path_and_requires_its_holder() {
    use knoggin_server::broker::api::ChainLink;

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let base = branch_base(&rig, a).await;
    let g = rig.generation();
    let id = warm_lease(&rig, a.slot(), g).await;
    let answer = opened(&open(&rig, id, a, "").await.1);
    let link = &answer.chain[0];
    let read_count = rig
        .storage
        .seen()
        .iter()
        .filter(|r| r.range.is_some())
        .count();
    rig.clock.advance(301_000);
    assert!(
        !send_link(
            &rig,
            id,
            a.slot(),
            Method::GET,
            &link.url,
            &link.headers,
            b""
        )
        .await
        .0
        .is_success()
    );
    let request =
        serde_json::json!({"nextSequence": answer.next_sequence, "tip": NameParts::from(base)})
            .to_string();
    let path = paths::refresh(a.store);
    let (status, _, body) = rig
        .broker_call(id, a.slot(), Method::POST, &path, request.clone())
        .await;
    assert_eq!(status, StatusCode::OK);
    let links: Vec<ChainLink> = serde_json::from_slice(&body).unwrap();
    let refreshed = &links[0];
    assert_eq!(
        (link.generation, link.sequence, link.prev, link.size_bytes),
        (
            refreshed.generation,
            refreshed.sequence,
            refreshed.prev,
            refreshed.size_bytes
        )
    );
    assert!(refreshed.expires_ms > link.expires_ms);
    assert_eq!(
        rig.storage
            .seen()
            .iter()
            .filter(|r| r.range.is_some())
            .count(),
        read_count
    );
    assert_eq!(
        send_link(
            &rig,
            id,
            a.slot(),
            Method::GET,
            &refreshed.url,
            &refreshed.headers,
            b""
        )
        .await
        .0,
        StatusCode::OK
    );
    warm_lease(&rig, a.slot(), g + 1).await;
    assert_eq!(
        rig.broker_call(id, a.slot(), Method::POST, &path, request)
            .await
            .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn an_old_base_rebases_after_the_rollout_cutoff() {
    use knoggin_state::record::{BuildSpec, Rollout};

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let g = rig.generation();
    let base = branch_base(&rig, a).await;
    let id = warm_lease(&rig, a.slot(), g).await;
    assert!(!opened(&open(&rig, id, a, "").await.1).rebase);
    let build = BuildSpec {
        build: "0.1.0".to_owned(),
        spec: String::new(),
    };
    let rollout = Rollout {
        claim: build.clone(),
        desired: build,
        retire_before_ms: Some(rig.clock.now()),
        launches_stopped: false,
    };
    knoggin_state::Meta::new(rig.db.clone())
        .put_rollout(&rollout, Cond::Absent)
        .await
        .unwrap();
    let answer = opened(&open(&rig, id, a, "").await.1);
    assert!(answer.rebase);
    assert_eq!(answer.chain[0].generation, base.generation());
}

#[tokio::test]
async fn a_new_master_key_reads_the_old_base_and_requests_a_new_full_copy() {
    let rig = Rig::start(Options {
        rotated_keys: true,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let g = rig.generation();
    let base = SnapshotName::new(g - 1, 1).unwrap();
    let (key, wrapped) = knoggin_crypto::testing::test_provider()
        .generate(KeyScope {
            store: a.store,
            generation: g - 1,
        })
        .await
        .unwrap();
    let key_id = wrapped.kek_id.clone();
    let header = Header::new(a.store, g - 1, 1, rig.clock.now() as u64, 1, wrapped);
    put_bytes(
        &rig,
        a.store,
        g - 1,
        1,
        seal_to_vec(header, key.clone(), b"old".to_vec()),
    );
    let id = warm_lease(&rig, a.slot(), g).await;
    let answer = opened(&open(&rig, id, a, "").await.1);
    assert_eq!(answer.chain[0].generation, base.generation());
    assert_eq!(
        *answer.keys[0].read_key.as_ref().unwrap().0,
        *key.to_base64url()
    );
    assert_ne!(answer.kek_id, key_id);
    assert!(answer.rebase);
}
