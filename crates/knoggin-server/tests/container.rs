// SPDX-License-Identifier: AGPL-3.0-only
//! The container role in process against the broker: hello, claim, the park sequence, the
//! memory budget, the 64 MiB of bodies in flight, `lease_lost`, and, as far as they run in
//! one process, that a container serves only its claimed user and stops once replaced.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::{sync::Arc, time::Duration};

use axum::Router;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use knoggin_core::snapshot::SnapshotName;
use knoggin_http::RequestContext;
use knoggin_http::ctx::{CredentialKind, CredentialRef, Permissions, Serving};
use knoggin_server::container::{EndReason, ServeTimings, StartChecks};
use knoggin_server::launcher::{BuildInfo, LogLevel};
use knoggin_server::lease::{Fleet, FleetConfig};
use knoggin_server::link::api::{ContainerPhase, paths};
use knoggin_server::link::{CertPin, Nonce, Peer, ServerIdentity};
use knoggin_server::router::forward::{Timing, forwarder};
use knoggin_server::settings::ContainerSettings;
use knoggin_server::storage::{Fault, names};
use knoggin_server::testing::{FakeLauncher, stub_runner};
use knoggin_state::record::{ParkReason, Slot};
use knoggin_state::testing::test_field_keys;
use support::{Account, Options, Rig, eventually, quick, settings, snapshots};
use tower::ServiceExt;

const GIB: u64 = 1 << 30;
const SECONDS: Duration = Duration::from_secs(10);

fn memories_of(body: &Bytes) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["summary"].as_str().unwrap().to_owned())
        .collect()
}

fn ndjson(req: &mut http::Request<Body>) {
    req.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/x-ndjson"),
    );
}

fn fixture_fleet(rig: &Rig) -> Arc<Fleet> {
    let launcher = FakeLauncher::new(
        stub_runner("0.1.0", true, Arc::default()),
        rig.clock.clock(),
    );
    Fleet::new(
        FleetConfig {
            maintenance: knoggin_server::testing::hosted_maintenance(),
            router_id: uuid::Uuid::now_v7(),
            build: BuildInfo::new("0.1.0"),
            spec: String::new(),
            one_host: true,
            test_mode: true,
            containers: ContainerSettings {
                claim_wait_ms: 1_000,
                ..ContainerSettings::default()
            },
            claim: settings(600, GIB),
            secret: (*rig.secret).clone(),
            router_url: rig.router_url.clone(),
            router_pin: rig.router_pin,
            log_level: LogLevel::Info,
            allow_downgrade: false,
            namespace: None,
            shared_apps_per_user: 5,
        },
        rig.db.clone(),
        Arc::new(test_field_keys()),
        launcher,
        Arc::new(rig.storage.without_delete()),
        rig.clock.clock(),
    )
    .unwrap()
}

fn gateway(rig: &Rig) -> Router {
    forwarder(
        fixture_fleet(rig),
        Duration::from_secs(30),
        Timing::default(),
    )
}

async fn through_gateway(
    gateway: Router,
    account: Account,
    slot: Slot,
    method: Method,
    body: Body,
) -> Response {
    let mut req = http::Request::builder()
        .method(method)
        .uri("/v1/memories")
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    req.extensions_mut().insert(RequestContext {
        request_id: uuid::Uuid::now_v7(),
        user_id: account.user,
        store_id: account.store,
        permissions: Permissions::READ_WRITE,
        credential: CredentialRef {
            kind: CredentialKind::None,
            id: None,
        },
        default_namespace: None,
        client: None,
        create_namespace: false,
    });
    req.extensions_mut().insert(Serving {
        slot,
        owner: account.user,
    });
    gateway.oneshot(req).await.unwrap()
}

#[tokio::test]
async fn hello_claim_and_the_router_token() {
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let c = rig.container(quick()).await;

    // A nonce is answered once; a recorded proof does not fit a new nonce.
    let nonce = Nonce::random().unwrap();
    let (first, cert) = c.hello(&nonce).await;
    let first = first.unwrap();
    assert!(first.test_mode);
    assert_eq!(first.protocols, [2]);
    assert!(first.warnings.is_empty(), "no start checks, no warnings");
    assert!(c.hello(&nonce).await.0.is_none(), "a replayed nonce");
    let other = Nonce::random().unwrap();
    assert!(!c.launch.check_proof(&other, &cert, &first.proof));
    // A proof made with another container's secret does not match.
    let stranger = rig.secret.launch_secret(uuid::Uuid::now_v7());
    assert!(!stranger.check_proof(&nonce, &cert, &first.proof));

    // Every route but hello needs the router token.
    let wrong = c.launch.container_token();
    let (status, _, _) = c
        .call(Method::GET, paths::STATUS, Body::empty(), Some(&wrong))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let mut no_protocol = http::Request::get(format!(
        "https://{}:{}{}",
        c.id,
        c.addr.port(),
        paths::STATUS
    ))
    .body(Body::empty())
    .unwrap();
    knoggin_server::link::write_router_call(no_protocol.headers_mut(), &c.launch.router_token());
    no_protocol.headers_mut().remove("knoggin-protocol");
    assert_eq!(
        c.send(no_protocol).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let mut stolen = c.request(a.user, a.store, Method::GET, "/v1/memories", Body::empty());
    knoggin_server::link::write_router_call(stolen.headers_mut(), &wrong);
    assert_eq!(c.send(stolen).await.0, StatusCode::UNAUTHORIZED);

    // A pool container serves no one.
    let (status, _, _) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(c.status().await.state, ContainerPhase::Ready);

    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    // A second claim, for another user or the same one, is refused.
    assert_eq!(
        c.claim(b.slot(), g, settings(600, GIB)).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::CONFLICT
    );
    let status = c.status().await;
    assert_eq!(status.state, ContainerPhase::Claimed);
    assert_eq!(status.slot, Some(a.slot()));
    assert_eq!(status.generation, Some(g));

    // A request for another user is refused; the claimed user is served.
    let (status, _, _) = c
        .forward(b.user, b.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(c.save(a, "hello").await, StatusCode::CREATED);
    let (status, _, body) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["hello"]);

    // An internal route is never served to a forwarded request.
    let req = c.request(
        a.user,
        a.store,
        Method::POST,
        paths::PARK,
        r#"{"reason":"drain"}"#,
    );
    assert_eq!(c.send(req).await.0, StatusCode::NOT_FOUND);
    let req = c.request(
        a.user,
        a.store,
        Method::GET,
        "/internal/v1/status",
        Body::empty(),
    );
    assert_eq!(c.send(req).await.0, StatusCode::NOT_FOUND);
    assert_eq!(c.status().await.state, ContainerPhase::Claimed);

    // A required internal header missing or twice is `internal`.
    let mut missing = c.request(a.user, a.store, Method::GET, "/v1/memories", Body::empty());
    missing.headers_mut().remove("knoggin-store-id");
    assert_eq!(c.send(missing).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    let mut twice = c.request(a.user, a.store, Method::GET, "/v1/memories", Body::empty());
    twice
        .headers_mut()
        .append("knoggin-user-id", b.user.to_string().parse().unwrap());
    assert_eq!(c.send(twice).await.0, StatusCode::INTERNAL_SERVER_ERROR);

    // A router that pins another certificate never gets a connection.
    let std::net::SocketAddr::V4(v4) = c.addr else {
        unreachable!()
    };
    let impostor = ServerIdentity::for_container(c.id).unwrap();
    c.peers.set(
        c.id,
        Peer {
            address: v4,
            pin: impostor.pin(),
        },
    );
    let fresh = knoggin_server::link::forwarding_client::<Body>(c.peers.clone()).unwrap();
    let req = c.request(a.user, a.store, Method::GET, "/v1/memories", Body::empty());
    assert!(fresh.request(req).await.is_err());
    let _: CertPin = impostor.pin();
}

#[tokio::test]
async fn hello_waits_for_the_start_checks_and_reports_what_they_found() {
    let rig = Rig::start(Options::default()).await;
    // A local listener stands in for the cluster API and stays reachable; the metadata
    // address is a closed port.
    let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metadata = closed.local_addr().unwrap();
    drop(closed);
    let checks = StartChecks {
        must_not_reach: vec![
            ("cluster_api_reachable", api.local_addr().unwrap()),
            ("metadata_reachable", metadata),
        ],
        swap_enabled: true,
    };
    let started = std::time::Instant::now();
    let c = rig.unchecked_container(quick(), checks, None).await;
    let (status, _, _) = c.hello_reply(&Nonce::random().unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "not yet");
    let answer = loop {
        let (status, answer, _) = c.hello_reply(&Nonce::random().unwrap()).await;
        if status == StatusCode::OK {
            break answer.unwrap();
        }
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the checks never end"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // Ten rounds a second apart while the address stays reachable.
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(9), "{took:?}");
    assert_eq!(answer.warnings, ["cluster_api_reachable", "swap_enabled"]);
}

#[tokio::test]
async fn a_store_is_saved_on_park_and_opened_by_the_next_container() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "notes").await;
    let mut c1 = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c1, g).await;
    assert_eq!(
        c1.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    assert_eq!(c1.save(a, "first").await, StatusCode::CREATED);
    let in_app = support::Account {
        user: a.user,
        store: app,
    };
    assert_eq!(c1.save(in_app, "in the app").await, StatusCode::CREATED);
    assert_eq!(c1.park(ParkReason::Restore).await, StatusCode::ACCEPTED);
    let end = c1.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::Parked, 0));
    assert_eq!(*rig.parked.lock().unwrap(), [c1.id]);
    let name = SnapshotName::new(g, 1).unwrap();
    assert_eq!(
        snapshots(&rig, a.store),
        [names::snapshot_key(a.store, name)]
    );
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        record.newest.map(|n| (n.generation, n.sequence)),
        Some((g, 1))
    );
    assert_eq!(record.memory_count, 1);
    assert!(record.last_write_ms.is_some());
    // The bucket saw the signed headers and nothing of the link's identity.
    for seen in rig.storage.seen() {
        assert!(seen.status < 300, "{seen:?}");
        for name in &seen.header_names {
            assert!(
                !name.starts_with("knoggin-") && name != "authorization",
                "{name} reached the bucket"
            );
        }
    }

    // The next container, with a higher generation, loads what the first saved.
    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    assert_eq!(
        c2.claim(a.slot(), g2, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, body) = c2
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["first"]);
    let (_, _, body) = c2
        .forward(a.user, app, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(memories_of(&body), ["in the app"]);
}

/// Someone who took every key container A could get (its open's key, and any more it asks
/// the broker for) cannot read what the next container writes.
#[tokio::test]
async fn a_key_taken_from_one_container_opens_nothing_the_next_one_writes() {
    use knoggin_crypto::{DataKey, KeyScope, container};
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c1 = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c1, g).await;
    c1.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c1.save(a, "first").await, StatusCode::CREATED);
    // Code running in A asks the broker for the store as A.
    let (status, _, body) = rig
        .broker_call(
            c1.id,
            a.slot(),
            Method::POST,
            &knoggin_server::broker::api::paths::open(a.store),
            r#"{"chainOpen":true}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let answer: knoggin_server::broker::api::OpenAnswer = serde_json::from_slice(&body).unwrap();
    let mut taken = vec![DataKey::from_base64url(&answer.data_key.0).unwrap()];
    c1.park(ParkReason::Drain).await;
    assert_eq!(c1.end(SECONDS).await.reason, EndReason::Parked);
    // ...and the key A sealed its own snapshot with.
    let header_key = |object: String| {
        let rig = &rig;
        async move {
            let bytes = rig.storage.get(&object).unwrap();
            let (header, n) = container::read_header(&bytes).unwrap();
            let scope = KeyScope {
                store: a.store,
                generation: header.generation,
            };
            let key = rig.keys.unwrap(scope, &header.wrapped_key()).await.unwrap();
            (header, key, bytes[n..].to_vec())
        }
    };
    let first = names::snapshot_key(a.store, SnapshotName::new(g, 1).unwrap());
    taken.push(header_key(first).await.1);

    // B, the next container, writes.
    rig.clock.advance(5_000);
    let mut c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    c2.claim(a.slot(), g2, settings(600, GIB)).await;
    assert_eq!(c2.save(a, "second").await, StatusCode::CREATED);
    c2.park(ParkReason::Drain).await;
    assert_eq!(c2.end(SECONDS).await.reason, EndReason::Parked);
    let second = names::snapshot_key(a.store, SnapshotName::new(g2, 1).unwrap());
    let (header, own, body) = header_key(second).await;
    // B's snapshot opens with B's own key, and with no key taken from A.
    assert!(container::open(&header, &own, &body[..], u64::MAX).is_ok());
    for key in &taken {
        assert!(container::open(&header, key, &body[..], u64::MAX).is_err());
    }
}

#[tokio::test]
async fn links_point_straight_at_the_bucket_without_one_host() {
    let rig = Rig::start(Options {
        one_host: false,
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "direct").await, StatusCode::CREATED);
    c.stop();
    let end = c.end(SECONDS).await;
    assert_eq!(end.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, a.store).len(), 1);
    assert!(
        !rig.broker_calls
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.starts_with(knoggin_server::broker::api::paths::BLOB_PREFIX))
    );
}

#[tokio::test]
async fn refused_standalone_uploads_report_to_the_broker_only_with_maintenance_enabled() {
    for mixed in [true, false] {
        let rig = Rig::start(Options {
            mixed,
            one_host: false,
            ..Options::default()
        })
        .await;
        let a = rig.account().await;
        let c = rig.container(quick()).await;
        let g = rig.generation();
        rig.lease(a.slot(), &c, g).await;
        c.claim(a.slot(), g, settings(600, GIB)).await;
        let (status, _, saved) = c
            .forward(
                a.user,
                a.store,
                Method::POST,
                "/v1/memories",
                r#"{"summary":"to forget"}"#,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        let memory = saved["id"].as_str().unwrap();
        rig.storage.set_fault(Fault::Answer(503)).await.unwrap();
        let (status, headers, body) = c
            .forward(
                a.user,
                a.store,
                Method::DELETE,
                &format!("/v1/memories/{memory}"),
                Body::empty(),
            )
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers["retry-after"], "1");
        assert_eq!(reason(&body), ("unavailable".into(), "not_saved".into()));
        assert!(snapshots(&rig, a.store).is_empty());
        let record = rig.stores.get(a.store).await.unwrap().unwrap().value;
        assert!(record.newest.is_none());
        assert_eq!(record.forget_epoch, 0);
        assert!(record.rebase.is_none());
        assert!(
            knoggin_state::Meta::new(rig.db.clone())
                .system_jobs()
                .await
                .unwrap()
                .is_none()
        );
        let path = knoggin_server::broker::api::paths::full_copy_write_failed(a.store);
        assert_eq!(rig.broker_calls.lock().unwrap().contains(&path), !mixed);
    }
}

#[tokio::test]
async fn an_unreadable_newest_upload_falls_back_and_a_missing_newest_locks() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c1 = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c1, g).await;
    c1.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c1.save(a, "kept").await, StatusCode::CREATED);
    c1.park(ParkReason::Drain).await;
    assert_eq!(c1.end(SECONDS).await.reason, EndReason::Parked);
    // An upload above the recorded newest that never committed, and is junk.
    let junk = names::snapshot_key(a.store, SnapshotName::new(g, 2).unwrap());
    rig.storage.insert(
        &junk,
        vec![b'x'; 4096],
        knoggin_core::Timestamp::from_millis(rig.clock.now()),
    );
    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    c2.claim(a.slot(), g2, settings(600, GIB)).await;
    let (status, _, body) = c2
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["kept"]);

    // With the recorded newest itself gone, the store is locked and nothing older or
    // empty is served.
    let b = rig.account().await;
    let mut c3 = rig.container(quick()).await;
    rig.lease(b.slot(), &c3, g2).await;
    c3.claim(b.slot(), g2, settings(600, GIB)).await;
    assert_eq!(c3.save(b, "lost").await, StatusCode::CREATED);
    c3.stop();
    assert_eq!(c3.end(SECONDS).await.reason, EndReason::Parked);
    for key in snapshots(&rig, b.store) {
        rig.storage.remove(&key);
    }
    rig.storage.insert(
        &names::snapshot_key(b.store, SnapshotName::new(g2, 9).unwrap()),
        vec![b'x'; 4096],
        knoggin_core::Timestamp::from_millis(rig.clock.now()),
    );
    rig.clock.advance(5_000);
    let c4 = rig.container(quick()).await;
    let g4 = rig.generation();
    rig.lease(b.slot(), &c4, g4).await;
    c4.claim(b.slot(), g4, settings(600, GIB)).await;
    let (status, _, body) = c4
        .forward(b.user, b.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::LOCKED);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["reason"], "snapshot_unreadable");
}

#[tokio::test]
async fn a_taken_name_moves_to_the_next_sequence() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "one").await, StatusCode::CREATED);
    // Someone took (g, 1) after the open.
    let taken = names::snapshot_key(a.store, SnapshotName::new(g, 1).unwrap());
    rig.storage.insert(
        &taken,
        Bytes::from_static(b"other"),
        knoggin_core::Timestamp::from_millis(rig.clock.now()),
    );
    c.stop();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(
        rig.storage.get(&taken).unwrap(),
        Bytes::from_static(b"other")
    );
    let next = names::snapshot_key(a.store, SnapshotName::new(g, 2).unwrap());
    assert!(rig.storage.get(&next).is_some());
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(record.newest.map(|n| n.sequence), Some(2));
    assert!(
        rig.storage
            .seen()
            .iter()
            .all(|s| s.method != "PUT" || s.key != taken)
    );
}

#[tokio::test]
async fn over_the_upload_budget_writes_wait_and_upload_again_later() {
    reads_during_a_failed_upgrade_park(false).await;
}

#[tokio::test]
async fn a_failed_upgrade_park_leaves_warm_app_reads_available_through_the_gateway() {
    reads_during_a_failed_upgrade_park(true).await;
}

async fn reads_during_a_failed_upgrade_park(shared: bool) {
    let rig = Rig::start(Options {
        upload_bytes_per_hour: 1 << 20,
        ..Options::default()
    })
    .await;
    let mut a = rig.account().await;
    let slot = if shared {
        a.store = rig.app(a.user, "Team at its upload budget").await;
        rig.set_slot_flags(a.store, false, true).await;
        Slot::Store(a.store)
    } else {
        a.slot()
    };
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(slot, &c, g).await;
    c.claim(slot, g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "before").await, StatusCode::CREATED);
    // The user's containers used the hour's budget.
    let body = serde_json::json!({"sequence": 99, "sizeBytes": 1 << 20}).to_string();
    let (status, _, _) = rig
        .broker_call(
            c.id,
            slot,
            Method::POST,
            &knoggin_server::broker::api::paths::snapshots(a.store),
            body,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    if shared {
        knoggin_state::removal::request_park(
            &rig.leases,
            slot,
            ParkReason::Upgrade,
            rig.clock.now(),
        )
        .await
        .unwrap();
    }
    assert_eq!(c.park(ParkReason::Upgrade).await, StatusCode::ACCEPTED);
    // The park fails: the container serves again, takes no writes, and reads go on.
    let refused = eventually(SECONDS, || async {
        let (status, headers, _) = c
            .forward(
                a.user,
                a.store,
                Method::POST,
                "/v1/memories",
                r#"{"summary":"blocked"}"#,
            )
            .await;
        status == StatusCode::TOO_MANY_REQUESTS
            && headers.get("retry-after").is_some_and(|v| v == "60")
    })
    .await;
    assert!(refused);
    let (status, _, body) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["before"]);
    assert!(!c.ended());
    if shared {
        assert_eq!(c.status().await.state, ContainerPhase::Claimed);
        assert_eq!(
            rig.lease_of(slot).await.park_requested(),
            Some(ParkReason::Upgrade)
        );
        let r = through_gateway(gateway(&rig), a, slot, Method::GET, Body::empty()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(memories_of(&body), ["before"]);
    }
    // An hour later the standing park request goes through.
    rig.clock.advance(3_600_000);
    let end = c.end(SECONDS).await;
    assert_eq!(end.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, a.store).len(), 1);
}

#[tokio::test]
async fn a_lost_lease_stops_everything_before_any_further_broker_call() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "unsaved").await, StatusCode::CREATED);
    // The lease moves on to another container.
    let mut lease = rig.lease_of(a.slot()).await;
    lease.container_id = Some(uuid::Uuid::now_v7());
    rig.leases
        .put(a.slot(), &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
    let before = rig.broker_calls.lock().unwrap().len();
    c.park(ParkReason::Drain).await;
    let end = c.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::LeaseLost, 1));
    let calls = rig.broker_calls.lock().unwrap().clone();
    // One call was refused with lease_lost, and nothing followed it.
    assert_eq!(calls.len(), before + 1, "{calls:?}");
    assert!(calls[before].ends_with("/snapshots"));
    assert!(rig.parked.lock().unwrap().is_empty());
    assert!(snapshots(&rig, a.store).is_empty());
    assert!(!rig.storage.seen().iter().any(|s| s.method == "PUT"));
}

/// `parked` answered `lease_lost`: the lease is lost, the container ends as such and
/// does not try again.
#[tokio::test]
async fn a_lease_lost_answer_to_parked_ends_the_container_as_lease_lost() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    // Nothing to save; the lease moves on before the container reports.
    let mut lease = rig.lease_of(a.slot()).await;
    lease.container_id = Some(uuid::Uuid::now_v7());
    rig.leases
        .put(a.slot(), &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
    c.park(ParkReason::Drain).await;
    let end = c.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::LeaseLost, 1));
    let calls = rig.broker_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [knoggin_server::broker::api::paths::PARKED],
        "one try, not three"
    );
    assert!(rig.parked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_deleted_store_is_dropped_and_the_container_still_parks() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "gone soon").await;
    let in_app = support::Account {
        user: a.user,
        store: app,
    };
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "personal").await, StatusCode::CREATED);
    assert_eq!(c.save(in_app, "app").await, StatusCode::CREATED);
    let now = rig.clock.now();
    rig.stores
        .update(a.user, app, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    c.park(ParkReason::Drain).await;
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, a.store).len(), 1);
    assert!(snapshots(&rig, app).is_empty());

    // A container asked for a deleted store answers store_deleting.
    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    c2.claim(a.slot(), g2, settings(600, GIB)).await;
    let (status, _, body) = c2
        .forward(a.user, app, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::GONE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "store_deleting");
    let (status, _, _) = c2
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// A deleted store that its owner's container still holds is erased by the lifecycle
/// task; the container's next save is refused by the broker, it drops the store, and
/// nothing of the store is left.
#[tokio::test]
async fn erasing_a_store_that_a_container_still_holds_leaves_nothing() {
    const DAY: i64 = 24 * 3600 * 1000;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let app = rig.app(a.user, "erased").await;
    let in_app = support::Account {
        user: a.user,
        store: app,
    };
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(
        c.save(in_app, "unsaved in the app").await,
        StatusCode::CREATED
    );
    // An older snapshot of the app in the bucket.
    rig.storage.insert(
        &names::snapshot_key(app, SnapshotName::new(g - 1, 1).unwrap()),
        vec![1u8; 4],
        knoggin_core::Timestamp::from_millis(rig.clock.now()),
    );
    let now = rig.clock.now();
    rig.stores
        .update(a.user, app, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    // Past the undo period and its ten minutes: the lifecycle task erases the app.
    rig.clock.advance(7 * DAY + 11 * 60_000);
    let lifecycle = knoggin_server::lifecycle::Lifecycle {
        db: rig.db.clone(),
        postgres: None,
        storage: rig.storage.clone(),
        retention: knoggin_server::settings::RetentionSettings {
            days: 3,
            soft_delete_days: 7,
        },
    };
    let report = lifecycle
        .run_once(knoggin_core::Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert_eq!(report.stores_erased, 1);
    assert!(
        c.status()
            .await
            .stores
            .iter()
            .any(|s| s.store_id == app && s.unsaved),
        "the container still holds the app"
    );
    c.park(ParkReason::Drain).await;
    let end = c.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::Parked, 0));
    let prefix = names::store_prefix(app);
    assert!(rig.storage.keys().iter().all(|k| !k.starts_with(&prefix)));
    assert!(
        !rig.storage
            .seen()
            .iter()
            .any(|s| s.method == "PUT" && s.key.starts_with(&prefix)),
        "nothing of the app was uploaded"
    );
    assert!(rig.stores.get(app).await.unwrap().is_none());
}

#[tokio::test]
async fn a_park_refuses_new_requests_ends_streams_and_cuts_what_outlives_the_wait() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig
        .container(ServeTimings {
            drain: Duration::from_millis(800),
            park_retry: Duration::from_millis(300),
            ..ServeTimings::default()
        })
        .await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "open").await, StatusCode::CREATED);

    // An open event stream, and an import whose body stalls.
    let events = c.request(a.user, a.store, Method::GET, "/v1/ui/events", Body::empty());
    let stream = c.client.request(events).await.unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let stream_end = tokio::spawn(async move { stream.into_body().collect().await.is_ok() });
    let stalled = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
    let mut import = c.request(
        a.user,
        a.store,
        Method::POST,
        "/v1/import",
        Body::from_stream(stalled),
    );
    ndjson(&mut import);
    let client = c.client.clone();
    let import = tokio::spawn(async move {
        match client.request(import).await {
            Ok(r) => Some(r.status()),
            Err(_) => None,
        }
    });
    // The import is in flight.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.status().await.idle_seconds, 0);

    assert_eq!(c.park(ParkReason::Upgrade).await, StatusCode::ACCEPTED);
    assert!(
        eventually(SECONDS, || async {
            c.status().await.state == ContainerPhase::Parking
        })
        .await
    );
    let (status, headers, _) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        headers.get("knoggin-internal-status").unwrap(),
        paths::PARKING
    );
    // The event stream ended at once; the import is cut off after the wait.
    tokio::time::timeout(SECONDS, stream_end)
        .await
        .unwrap()
        .unwrap();
    let cut = tokio::time::timeout(SECONDS, import)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(cut, None | Some(StatusCode::SERVICE_UNAVAILABLE)),
        "{cut:?}"
    );
    let end = c.end(SECONDS).await;
    assert_eq!(end.reason, EndReason::Parked);
    assert_eq!(*rig.parked.lock().unwrap(), [c.id]);
}

#[tokio::test]
async fn an_admitted_import_can_finish_while_its_app_parks_for_a_move() {
    use futures_util::StreamExt;
    use knoggin_state::record::Slot;

    let rig = Rig::start(Options::default()).await;
    let owner = rig.account().await;
    let app = rig.app(owner.user, "Importing team").await;
    rig.set_slot_flags(app, false, true).await;
    let slot = Slot::Store(app);
    let generation = rig.generation();
    let mut c = rig.container(quick()).await;
    rig.lease(slot, &c, generation).await;
    assert_eq!(
        c.claim(slot, generation, settings(600, GIB)).await,
        StatusCode::OK
    );

    let (send_last, last) = tokio::sync::oneshot::channel::<Bytes>();
    let first =
        Bytes::from_static(b"{\"type\":\"header\",\"format\":\"knoggin-export\",\"version\":1}\n");
    let body = futures_util::stream::iter([Ok::<_, std::io::Error>(first)]).chain(
        futures_util::stream::once(async { Ok(last.await.unwrap()) }),
    );
    let mut req = c.request(
        owner.user,
        app,
        Method::POST,
        "/v1/import",
        Body::from_stream(body),
    );
    ndjson(&mut req);
    let client = c.client.clone();
    let importing = tokio::spawn(async move { client.request(req).await.unwrap() });
    // Opening this store proves the import reached the handler; its last frame is withheld.
    tokio::time::timeout(SECONDS, async {
        while c.status().await.stores.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(c.park(ParkReason::Moved).await, StatusCode::ACCEPTED);
    tokio::time::timeout(SECONDS, async {
        while c.status().await.state != ContainerPhase::Parking {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(quick().drain * 2).await;
    tokio::task::yield_now().await;
    assert!(!importing.is_finished());
    tokio::time::resume();
    let memory = serde_json::json!({"type":"memory", "id":uuid::Uuid::now_v7(),
        "namespace":"default", "createdAt":"2025-01-01T00:00:00Z", "phase":"full",
        "summary":"arrived during hand-over"});
    send_last.send(Bytes::from(format!("{memory}\n"))).unwrap();
    let r = importing.await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["imported"], 1, "{answer}");
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    let record = rig.stores.get(app).await.unwrap().unwrap().value;
    assert_eq!(record.memory_count, 1);
    assert!(record.newest.is_some());
}

#[tokio::test]
async fn an_admitted_buffered_mutation_outlasts_the_park_drain_and_survives_the_move() {
    use knoggin_state::Members;
    use knoggin_state::record::{AppAction, AppEvent, Member, MemberRole};
    use knoggin_state::removal::{self, Removal};

    let after_index = Arc::default();
    let rig = Rig::start_with_index_hook(Options::default(), Arc::clone(&after_index)).await;
    let (from, to) = (rig.account().await, rig.account().await);
    let app = rig.app(from.user, "Team with a request in flight").await;
    rig.set_slot_flags(app, false, true).await;
    let slot = Slot::Store(app);
    let mut old = rig.container(quick()).await;
    let generation = rig.generation();
    rig.lease(slot, &old, generation).await;
    assert_eq!(
        old.claim(slot, generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let now = rig.clock.now();
    let members = Members::new(rig.db.clone(), Arc::new(test_field_keys()));
    members
        .add(
            &Member {
                store_id: app,
                user_id: to.user,
                role: MemberRole::Admin,
                joined_ms: now,
                role_since_ms: now,
                added_by: Some(from.user),
            },
            &AppEvent {
                id: uuid::Uuid::now_v7(),
                at_ms: now,
                actor: Some(from.user),
                actor_key: None,
                as_server_admin: false,
                action: AppAction::MemberAdded,
                subject: Some(to.user),
                detail: None,
            },
        )
        .await
        .unwrap();
    let owner = rig.users.get(from.user).await.unwrap().unwrap();
    let (opening, opened) = tokio::sync::oneshot::channel();
    let (release, hold) = tokio::sync::oneshot::channel();
    *after_index.lock().unwrap() = Some((
        app,
        Box::pin(async move {
            opening.send(()).unwrap();
            hold.await.unwrap();
        }),
    ));
    let gateway = gateway(&rig);
    let saving = tokio::spawn(through_gateway(
        gateway.clone(),
        Account {
            user: from.user,
            store: app,
        },
        slot,
        Method::POST,
        Body::from(r#"{"summary":"one admitted mutation"}"#),
    ));
    // The broker's open is reached only after the container has parsed the ordinary JSON body.
    tokio::time::timeout(SECONDS, opened)
        .await
        .unwrap()
        .unwrap();
    let state = Removal::new(rig.db.clone(), Arc::new(test_field_keys()), 5);
    removal::leave_shared_apps(&state, &owner, knoggin_state::record::DeletedBy::Admin, now)
        .await
        .unwrap();
    assert_eq!(
        rig.stores.get(app).await.unwrap().unwrap().value.user_id,
        to.user
    );
    assert_eq!(
        rig.lease_of(slot).await.park_requested(),
        Some(ParkReason::Moved)
    );
    assert_eq!(old.park(ParkReason::Moved).await, StatusCode::ACCEPTED);
    assert!(
        eventually(SECONDS, || async {
            old.status().await.state == ContainerPhase::Parking
        })
        .await
    );

    let next_owner = Account {
        user: to.user,
        store: app,
    };
    let waiting = through_gateway(
        gateway.clone(),
        next_owner,
        slot,
        Method::GET,
        Body::empty(),
    );
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(1_100)).await;
    tokio::time::resume();
    let r = tokio::time::timeout(SECONDS, waiting).await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[http::header::RETRY_AFTER], "2");
    assert_eq!(old.status().await.state, ContainerPhase::Parking);
    assert!(!saving.is_finished());

    release.send(()).unwrap();
    let saved = tokio::time::timeout(SECONDS, saving)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.status(), StatusCode::CREATED);
    saved.into_body().collect().await.unwrap();
    assert_eq!(old.end(SECONDS).await.reason, EndReason::Parked);
    let record = rig.stores.get(app).await.unwrap().unwrap().value;
    assert_eq!(record.memory_count, 1);
    assert!(record.newest.is_some());

    let new = rig.container(quick()).await;
    rig.lease(slot, &new, generation + 1).await;
    assert_eq!(
        new.claim(slot, generation + 1, settings(600, GIB)).await,
        StatusCode::OK
    );
    let r = through_gateway(gateway, next_owner, slot, Method::GET, Body::empty()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(memories_of(&body), ["one admitted mutation"]);
}

/// Writes that race a park: every write the container acknowledged is in the snapshot the
/// park saved, and none is acknowledged after it.
#[tokio::test]
async fn a_write_during_a_park_is_saved_or_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "before").await, StatusCode::CREATED);
    let c = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let writers: Vec<_> = (0..8)
        .map(|w| {
            let c = c.clone();
            tokio::spawn(async move {
                let mut acknowledged = Vec::new();
                for i in 0.. {
                    let summary = format!("w{w}-{i}");
                    let guard = c.lock().await;
                    if guard.ended() {
                        break;
                    }
                    let req = guard.request(
                        a.user,
                        a.store,
                        Method::POST,
                        "/v1/memories",
                        serde_json::json!({ "summary": summary }).to_string(),
                    );
                    let client = guard.client.clone();
                    drop(guard);
                    match client.request(req).await {
                        Ok(r) if r.status() == StatusCode::CREATED => acknowledged.push(summary),
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                acknowledged
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.lock().await.park(ParkReason::Drain).await;
    let end = c.lock().await.end(SECONDS).await;
    assert_eq!(end.reason, EndReason::Parked);
    let mut acknowledged = vec!["before".to_owned()];
    for w in writers {
        acknowledged.extend(w.await.unwrap());
    }
    assert!(
        acknowledged.len() > 1,
        "writes went through before the park"
    );
    // The saved snapshot holds exactly the acknowledged writes.
    let record = rig
        .stores
        .get_of(a.user, a.store)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(record.memory_count, acknowledged.len() as u64);
}

#[tokio::test]
async fn an_idle_container_parks_but_not_while_the_bucket_is_down() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(1, GIB)).await;
    // The store opens; then the bucket fails.
    assert_eq!(
        c.save(a, "kept through an outage").await,
        StatusCode::CREATED
    );
    rig.storage.set_fault(Fault::Fail).await.unwrap();
    // Idle parks are tried and fail: the container keeps serving, and the write stays.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!c.ended());
    let status = c.status().await;
    assert_eq!(status.state, ContainerPhase::Claimed);
    assert!(status.snapshot_failures > 0);
    assert!(status.stores.iter().any(|s| s.unsaved));
    // A router's park request stands; once the bucket answers again it goes through.
    c.park(ParkReason::Restore).await;
    rig.storage.set_fault(Fault::None).await.unwrap();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, a.store).len(), 1);

    // An idle container with nothing unsaved parks by itself.
    let b = rig.account().await;
    let mut idle = rig.container(quick()).await;
    rig.lease(b.slot(), &idle, g).await;
    idle.claim(b.slot(), g, settings(1, GIB)).await;
    assert_eq!(idle.end(SECONDS).await.reason, EndReason::Parked);
}

/// Only the broker's own answers mean deleted or lease lost. A bucket's 404, 410 or 409
/// through the blob route is an outage: the store stays in memory, the lease stays, and
/// the store is saved once the bucket answers again.
#[tokio::test]
async fn a_bucket_status_through_the_blob_route_is_only_an_outage() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "acknowledged").await, StatusCode::CREATED);
    for code in [404, 410, 409] {
        rig.storage.set_fault(Fault::Answer(code)).await.unwrap();
        let failures = c.status().await.snapshot_failures;
        // The request stands: the park is tried again every 300 ms.
        c.park(ParkReason::Restore).await;
        let failed = || async { c.ended() || c.status().await.snapshot_failures > failures };
        assert!(eventually(SECONDS, failed).await, "{code}");
        assert!(!c.ended(), "{code}: the container ended");
        let status = c.status().await;
        assert!(
            status
                .stores
                .iter()
                .any(|s| s.store_id == a.store && s.unsaved),
            "{code}: the store was dropped"
        );
    }
    assert!(rig.parked.lock().unwrap().is_empty());
    assert!(snapshots(&rig, a.store).is_empty());
    rig.storage.set_fault(Fault::None).await.unwrap();
    let end = c.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::Parked, 0));
    assert_eq!(snapshots(&rig, a.store).len(), 1);

    // A download answered 404 by the bucket is `unavailable`, not a deleted store.
    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    c2.claim(a.slot(), g2, settings(600, GIB)).await;
    rig.storage.set_fault(Fault::Answer(404)).await.unwrap();
    let (status, _, body) = c2
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body:?}");
    rig.storage.set_fault(Fault::None).await.unwrap();
    let loaded = || async {
        let (status, _, body) = c2
            .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
            .await;
        status == StatusCode::OK && memories_of(&body) == ["acknowledged"]
    };
    assert!(eventually(SECONDS, loaded).await);
    assert_eq!(rig.lease_of(a.slot()).await.container_id, Some(c2.id));
}

#[tokio::test]
async fn a_stop_signal_parks_a_claimed_container_and_ends_a_pool_one_at_once() {
    let rig = Rig::start(Options::default()).await;
    let mut pool = rig.container(quick()).await;
    pool.stop();
    let end = pool.end(SECONDS).await;
    assert_eq!((end.reason, end.exit_code), (EndReason::Stopped, 0));
    assert!(rig.broker_calls.lock().unwrap().is_empty());

    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    // The bucket is down when the stop comes: the saves are tried until they work.
    assert_eq!(c.save(a, "saved late").await, StatusCode::CREATED);
    rig.storage.set_fault(Fault::Fail).await.unwrap();
    c.stop();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!c.ended());
    rig.storage.set_fault(Fault::None).await.unwrap();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, a.store).len(), 1);
}

#[tokio::test]
async fn the_memory_budget_refuses_writes_and_locks_a_store_that_cannot_fit() {
    const MODEL: u64 = 928 * 1024 * 1024;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    // A budget of 40,000 bytes.
    c.claim(a.slot(), g, settings(600, MODEL + 100_000)).await;
    let mut refused = false;
    for i in 0..400 {
        let summary = format!("memory number {i} with some words to take room in the store");
        match c.save(a, &summary).await {
            StatusCode::CREATED => {}
            StatusCode::INSUFFICIENT_STORAGE => {
                refused = true;
                break;
            }
            other => panic!("{other}"),
        }
    }
    assert!(refused, "the budget never refused a write");
    let status = c.status().await;
    assert!(
        status
            .stores
            .iter()
            .any(|s| s.store_id == a.store && s.full)
    );
    // Reads keep working.
    let (status, _, _) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    c.stop();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);

    // A container whose whole budget is smaller than the snapshot does not load it.
    rig.clock.advance(5_000);
    let small = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &small, g2).await;
    small
        .claim(a.slot(), g2, settings(600, MODEL + 5_000))
        .await;
    let (status, _, body) = small
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::LOCKED);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["reason"], "out_of_memory");
    let status = small.status().await;
    assert_eq!(status.locks.len(), 1);
}

/// One store call to `c` for `store`: the status and the answer's body.
async fn store_call(
    c: &support::Container,
    store: knoggin_core::StoreId,
    verb: knoggin_server::link::api::StoreVerb,
) -> (StatusCode, Bytes) {
    let body = serde_json::to_vec(&knoggin_server::link::api::StoreCall {
        store_id: store,
        verb,
    })
    .unwrap();
    let (status, _, body) = c.call(Method::POST, paths::STORE, body, None).await;
    (status, body)
}

#[tokio::test]
async fn ordinary_park_retries_until_a_queryless_mixed_restore_finishes() {
    use knoggin_server::link::api::StoreVerb;
    use knoggin_state::record::RestoreState;

    let rig = Rig::start(Options {
        mixed: true,
        ..Options::default()
    })
    .await;
    let sibling = rig.account().await;
    let target = Account {
        user: sibling.user,
        store: rig.app(sibling.user, "Restore target").await,
    };
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(sibling.slot(), &c, g).await;
    c.claim(sibling.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(target, "restore me").await, StatusCode::CREATED);
    assert_eq!(
        store_call(&c, target.store, StoreVerb::Close).await.0,
        StatusCode::OK
    );
    assert_eq!(c.save(sibling, "warm sibling").await, StatusCode::CREATED);
    rig.stores
        .update(target.user, target.store, |r| {
            r.ask_restore(r.newest.unwrap(), false, false, rig.clock.now())
                .unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();

    rig.storage.set_fault(Fault::Stall).await.unwrap();
    {
        let opening = store_call(&c, target.store, StoreVerb::Open);
        tokio::pin!(opening);
        tokio::select! {
            result = &mut opening => panic!("the held open answered: {result:?}"),
            held = eventually(SECONDS, || async {
                rig.storage.stalled() > 0 && c.status().await.opening.contains(&target.store)
            }) => assert!(held),
        }
        // Let the request disappear while its background load is still in flight.
    }
    assert_eq!(c.status().await.idle_seconds, 0);
    assert_eq!(
        c.save(sibling, "served during the restore").await,
        StatusCode::CREATED
    );
    assert_eq!(c.park(ParkReason::Drain).await, StatusCode::ACCEPTED);
    assert!(
        eventually(SECONDS, || async {
            c.status().await.state == ContainerPhase::Parking
        })
        .await
    );
    assert!(
        eventually(SECONDS, || async {
            c.status().await.state == ContainerPhase::Claimed
        })
        .await
    );
    assert!(!c.ended());
    rig.storage.set_fault(Fault::None).await.unwrap();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);

    let record = rig.stores.get(target.store).await.unwrap().unwrap().value;
    assert_eq!(record.last_restore.unwrap().state, RestoreState::Done);
    let record = rig.stores.get(sibling.store).await.unwrap().unwrap().value;
    assert_eq!(record.memory_count, 2);
    assert!(
        knoggin_state::Meta::new(rig.db.clone())
            .system_jobs()
            .await
            .unwrap()
            .is_none()
    );
}

/// A store locked because its newest snapshot does not fit the memory budget is restored to
/// an older one that does: the restore's open loads it instead of answering the lock again.
#[tokio::test]
async fn a_restore_opens_a_store_locked_as_too_large() {
    use knoggin_server::link::api::{StoreCallAnswer, StoreCallState, StoreVerb};
    const MODEL: u64 = 928 * 1024 * 1024;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "small").await, StatusCode::CREATED);
    let (status, body) = store_call(&c, a.store, StoreVerb::Save).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let saved: StoreCallAnswer = serde_json::from_slice(&body).unwrap();
    let target = saved.committed.unwrap();
    for i in 0..60 {
        let summary = format!("memory number {i} {}", "with some words ".repeat(30));
        assert_eq!(c.save(a, &summary).await, StatusCode::CREATED);
    }
    c.stop();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);

    // A budget of 20,000 bytes: the newest snapshot does not fit, and that is remembered.
    rig.clock.advance(5_000);
    let small = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &small, g2).await;
    small
        .claim(a.slot(), g2, settings(600, MODEL + 50_000))
        .await;
    let (status, _, body) = small
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(reason(&body).1, "out_of_memory");

    let now = rig.clock.now();
    rig.stores
        .update(a.user, a.store, |r| {
            let target = knoggin_state::record::Newest {
                generation: target.generation,
                sequence: target.sequence,
            };
            r.ask_restore(target, false, false, now).unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let (status, body) = store_call(&small, a.store, StoreVerb::Open).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let opened: StoreCallAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!(opened.state, StoreCallState::Open, "{opened:?}");
    let (status, _, body) = small
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(memories_of(&body), ["small"]);
}

#[tokio::test]
async fn a_cgroup_limit_below_the_claim_sets_the_memory_budget() {
    const MODEL: u64 = 928 * 1024 * 1024;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    // The claiming router's setting is a GiB more than this container's cgroup allows,
    // as in a size rollout: the cgroup's 40,000 bytes of budget hold.
    let c = rig.limited_container(quick(), Some(MODEL + 100_000)).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, MODEL + GIB)).await;
    let mut refused = false;
    for i in 0..400 {
        let summary = format!("memory number {i} with some words to take room in the store");
        match c.save(a, &summary).await {
            StatusCode::CREATED => {}
            StatusCode::INSUFFICIENT_STORAGE => {
                refused = true;
                break;
            }
            other => panic!("{other}"),
        }
    }
    assert!(refused, "the cgroup limit never refused a write");
}

#[tokio::test]
async fn request_bodies_in_flight_are_capped_at_64_mib() {
    const MIB: u64 = 1024 * 1024;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    let stalled =
        || Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
    let batch = |len: u64| {
        let mut req = c.request(
            a.user,
            a.store,
            Method::POST,
            "/v1/memories/batch",
            stalled(),
        );
        req.headers_mut().insert("content-length", len.into());
        req
    };
    // One body alone beyond the cap.
    let (status, headers, _) = c.send(batch(64 * MIB + 1)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    // 60 MiB held by six slow batches, then 5 MiB more is refused, and a small one passes.
    let holders: Vec<_> = (0..6)
        .map(|_| {
            let client = c.client.clone();
            let req = batch(10 * MIB);
            tokio::spawn(async move { client.request(req).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        holders.iter().all(|h| !h.is_finished()),
        "the batches hold their bodies"
    );
    let (status, headers, _) = c.send(batch(5 * MIB)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert_eq!(c.save(a, "small").await, StatusCode::CREATED);
    for h in holders {
        h.abort();
    }
}

/// An import streams: no limit on the whole body. One of more than 64 MiB goes through.
#[tokio::test]
async fn an_import_larger_than_the_cap_is_streamed() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    let header = serde_json::json!({
        "type": "header", "format": "knoggin-export", "version": 1,
    });
    let mut body = format!("{header}\n").into_bytes();
    // 17 lines just under 4 MiB each, every one of them an error line: 68 MB in all.
    let junk = vec![b'x'; 4_000_000];
    for _ in 0..17 {
        body.extend_from_slice(&junk);
        body.push(b'\n');
    }
    let len = body.len() as u64;
    assert!(len > 64 * 1024 * 1024);
    let mut req = c.request(
        a.user,
        a.store,
        Method::POST,
        "/v1/import",
        Body::from(body),
    );
    ndjson(&mut req);
    req.headers_mut().insert("content-length", len.into());
    let (status, _, answer) = c.send(req).await;
    assert_eq!(status, StatusCode::OK, "{answer:?}");
    let v: serde_json::Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(v["errors"].as_array().unwrap().len(), 17, "{v}");
}

#[tokio::test]
async fn a_failed_commit_is_tried_again_without_a_new_upload() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(c.save(a, "committed late").await, StatusCode::CREATED);
    rig.fail_commits
        .store(1, std::sync::atomic::Ordering::SeqCst);
    c.stop();
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    let calls = rig.broker_calls.lock().unwrap().clone();
    let commits: Vec<_> = calls.iter().filter(|p| p.ends_with("/commit")).collect();
    let first = format!("/snapshots/{}/commit", 1);
    // (g, 1) committed twice (the failure, then the retry), then (g, 2) for the changes.
    assert_eq!(commits.len(), 3, "{calls:?}");
    assert!(commits[0].ends_with(&first) && commits[1].ends_with(&first));
    let puts = rig
        .storage
        .seen()
        .iter()
        .filter(|s| s.method == "PUT")
        .count();
    assert_eq!(puts, 2, "the failed commit's object is not uploaded again");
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
}

#[tokio::test]
async fn a_pending_snapshot_survives_the_owner_changing_during_its_commit() {
    use knoggin_server::link::api::StoreVerb;
    use knoggin_state::record::{AppAction, AppEvent, Member, MemberRole, Slot};
    use knoggin_state::{Members, testing::test_field_keys};
    use std::sync::{Arc, atomic::Ordering};

    let after_index = Arc::default();
    let rig = Rig::start_with_index_hook(Options::default(), Arc::clone(&after_index)).await;
    let (from, to) = (rig.account().await, rig.account().await);
    let app = rig.app(from.user, "Shared with a save waiting").await;
    rig.set_slot_flags(app, false, true).await;
    let slot = Slot::Store(app);
    let mut old = rig.container(quick()).await;
    let generation = rig.generation();
    rig.lease(slot, &old, generation).await;
    assert_eq!(
        old.claim(slot, generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let add = |summary: &str| {
        old.forward(
            from.user,
            app,
            Method::POST,
            "/v1/memories",
            serde_json::json!({"summary":summary}).to_string(),
        )
    };
    assert_eq!(add("committed").await.0, StatusCode::CREATED);
    assert_eq!(
        store_call(&old, app, StoreVerb::Save).await.0,
        StatusCode::OK
    );
    assert_eq!(add("pending").await.0, StatusCode::CREATED);
    rig.fail_commits.store(1, Ordering::SeqCst);
    assert_eq!(
        store_call(&old, app, StoreVerb::Save).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let committed = rig.stores.get(app).await.unwrap().unwrap();
    assert_eq!(committed.value.memory_count, 1);

    let now = rig.clock.now();
    let members = Members::new(rig.db.clone(), Arc::new(test_field_keys()));
    let added = Member {
        store_id: app,
        user_id: to.user,
        role: MemberRole::Admin,
        joined_ms: now,
        role_since_ms: now,
        added_by: Some(from.user),
    };
    let event = AppEvent {
        id: uuid::Uuid::now_v7(),
        at_ms: now,
        actor: Some(from.user),
        actor_key: None,
        as_server_admin: false,
        action: AppAction::MemberAdded,
        subject: Some(to.user),
        detail: None,
    };
    members.add(&added, &event).await.unwrap();
    let store = rig.stores.get(app).await.unwrap().unwrap();
    let owner = rig.users.get(from.user).await.unwrap().unwrap();
    let successor = rig.users.get(to.user).await.unwrap().unwrap();
    let member = members.get(app, to.user).await.unwrap().unwrap();
    let stores = rig.stores.clone();
    *after_index.lock().unwrap() = Some((
        app,
        Box::pin(async move {
            let moved = AppEvent {
                id: uuid::Uuid::now_v7(),
                action: AppAction::OwnerChanged,
                ..event
            };
            stores
                .transfer(
                    &store,
                    &owner,
                    &member,
                    &successor,
                    5,
                    store.value.name.clone(),
                    None,
                    false,
                    &moved,
                )
                .await
                .unwrap();
        }),
    ));
    rig.clock.advance(1_000);
    assert_eq!(
        store_call(&old, app, StoreVerb::Save).await.0,
        StatusCode::OK
    );
    assert!(after_index.lock().unwrap().is_none());
    let record = rig.stores.get(app).await.unwrap().unwrap().value;
    assert_eq!((record.user_id, record.memory_count), (to.user, 2));
    assert_eq!(record.newest.unwrap().sequence, 3);
    let pending = names::snapshot_key(app, SnapshotName::new(generation, 2).unwrap());
    let seen = rig.storage.seen();
    assert_eq!(
        seen.iter()
            .filter(|call| call.method == "PUT" && call.key == pending)
            .count(),
        1
    );
    assert_eq!(
        rig.broker_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/2/commit"))
            .count(),
        2
    );
    assert_eq!(old.park(ParkReason::Moved).await, StatusCode::ACCEPTED);
    assert_eq!(old.end(SECONDS).await.reason, EndReason::Parked);

    let new = rig.container(quick()).await;
    rig.lease(slot, &new, generation + 1).await;
    assert_eq!(
        new.claim(slot, generation + 1, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, body) = new
        .forward(to.user, app, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut seen = memories_of(&body);
    seen.sort();
    assert_eq!(seen, ["committed", "pending"]);
}

#[tokio::test]
async fn a_standalone_container_cannot_reopen_but_can_save_and_park_its_loaded_store() {
    use knoggin_server::broker::api::paths as broker_paths;
    use knoggin_state::StateError;

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    let save = serde_json::json!({"storeId": a.store, "verb": "save"}).to_string();
    assert_eq!(
        c.save(a, "loaded before rollout").await,
        StatusCode::CREATED
    );
    assert_eq!(
        c.call(Method::POST, paths::STORE, save.clone(), None)
            .await
            .0,
        StatusCode::OK
    );
    rig.stores
        .update(a.user, a.store, |r| {
            // A record last written by the standalone router had neither field.
            r.snapshot_writer = None;
            r.chain = None;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let before = rig.stores.get(a.store).await.unwrap().unwrap();
    let lists = rig.storage.lists();
    for body in [
        "{}".to_owned(),
        serde_json::json!({"after": {"generation": g, "sequence": 1}}).to_string(),
    ] {
        let (status, _, reply) = rig
            .broker_call(
                c.id,
                a.slot(),
                Method::POST,
                &broker_paths::open(a.store),
                body,
            )
            .await;
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(reply["error"]["reason"], "chain_open_required");
    }
    let after = rig.stores.get(a.store).await.unwrap().unwrap();
    assert_eq!((after.version, after.value), (before.version, before.value));
    assert_eq!(rig.storage.lists(), lists);
    assert!(rig.asked.lock().unwrap().is_empty());

    // A small store saves a standalone full copy over the unchanged upload/commit wire.
    assert_eq!(c.save(a, "saved during rollout").await, StatusCode::CREATED);
    assert_eq!(
        c.call(Method::POST, paths::STORE, save.clone(), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(snapshots(&rig, a.store).len(), 2);
    assert!(
        snapshots(&rig, a.store)
            .iter()
            .all(|key| key.ends_with(".kgs"))
    );
    c.park(ParkReason::Drain).await;
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);

    let next = rig.container(quick()).await;
    rig.clock.advance(5000);
    let generation = rig.generation();
    rig.lease(a.slot(), &next, generation).await;
    assert_eq!(
        next.claim(a.slot(), generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, body) = next
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut loaded = memories_of(&body);
    loaded.sort();
    assert_eq!(loaded, ["loaded before rollout", "saved during rollout"]);
    assert_eq!(
        next.save(a, "saved after rollout").await,
        StatusCode::CREATED
    );
    assert_eq!(
        next.call(Method::POST, paths::STORE, save, None).await.0,
        StatusCode::OK
    );
    let newest = rig
        .stores
        .get(a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .newest
        .unwrap();
    assert_eq!((newest.generation, newest.sequence), (generation, 1));
}

#[tokio::test]
async fn a_forget_change_fenced_at_commit_leaves_room_for_the_full_copy() {
    use knoggin_core::Timestamp;
    use knoggin_core::snapshot::SnapshotFile;
    use knoggin_http::edge::{
        Arrival, AuthMode, ClientAddr, EdgeConfig, EdgeParts, EdgeState, Role, edge_layer,
    };
    use knoggin_server::admin::{Admin, AdminError, RestoreFlags};
    use knoggin_server::broker::api::{COMMIT_REJECTED, OpenAnswer, paths as broker_paths};
    use knoggin_server::broker::hard_line;
    use knoggin_server::lifecycle::Lifecycle;
    use knoggin_server::router::place::RouterPlace;
    use knoggin_server::settings::RetentionSettings;
    use knoggin_state::StateError;
    use serde_json::json;

    let limit = 8 << 20;
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(limit),
        ..Options::default()
    })
    .await;
    let user = knoggin_http::local::ensure_local_user(&rig.users, rig.clock.now())
        .await
        .unwrap();
    let a = Account {
        user,
        store: rig
            .users
            .get(user)
            .await
            .unwrap()
            .unwrap()
            .value
            .personal_store_id,
    };
    let mut config = EdgeConfig::local(None, "0.1.0".into());
    config.role = Role::Server;
    config.auth_mode = AuthMode::None;
    config.public_url = Some("http://127.0.0.1:1".into());
    let edge = EdgeState::new(
        config,
        EdgeParts {
            db: rig.db.clone(),
            field_keys: Arc::new(test_field_keys()),
            clock: rig.clock.clock(),
            host: None,
            local: None,
        },
    )
    .await
    .unwrap();
    edge.set_snapshot_place(Arc::new(RouterPlace::new(fixture_fleet(&rig))));
    let router = edge_layer(edge, Router::new(), Router::new());
    let admin = Admin::new(
        rig.db.clone(),
        Arc::new(test_field_keys()),
        rig.storage.clone(),
        rig.clock.clock(),
    );
    let snapshots_at = format!("/v1/stores/{}/snapshots", a.store);
    let restore_at = format!("/v1/stores/{}/restore", a.store);
    let scope_restores = "/v1/account/restores";
    let scope_point = |result: &serde_json::Value| {
        result["stores"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["storeId"] == a.store.to_string())
            .unwrap()
            .clone()
    };
    let select = |method, path: &str, body: serde_json::Value| {
        let router = router.clone();
        let req = http::Request::builder()
            .method(method)
            .uri(path)
            .extension(Arrival::Public)
            .extension(ClientAddr("127.0.0.1".parse().unwrap()))
            .header(http::header::HOST, "127.0.0.1:1")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let response = router.oneshot(req).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        }
    };
    let sibling = rig.app(a.user, "other store").await;
    let c = rig.container(quick()).await;
    let generation = rig.generation();
    rig.lease(a.slot(), &c, generation).await;
    assert_eq!(
        c.claim(a.slot(), generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let call = |verb| serde_json::json!({"storeId": a.store, "verb": verb}).to_string();
    let mut forget = String::new();
    for i in 0..12 {
        let (status, body) = save_big(&c, a.user, a.store, i).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        forget = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    assert_eq!(
        c.call(Method::POST, paths::STORE, call("save"), None)
            .await
            .0,
        StatusCode::OK
    );
    let before = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(before.memory_count, 12);
    assert_eq!(before.newest.unwrap().sequence, 1);
    let base = before.newest.unwrap().name().unwrap();
    let rejected = SnapshotName::new(generation, 2).unwrap();
    let dependent = SnapshotName::new(generation, 4).unwrap();
    let rejected_key = names::file_key(
        a.store,
        SnapshotFile {
            name: rejected,
            prev: Some(base),
        },
    );
    let dependent_key = names::file_key(
        a.store,
        SnapshotFile {
            name: dependent,
            prev: Some(rejected),
        },
    );
    let (refused, answer_change) = rig.pause_next_commit_answer();
    let (change, commit_change) = rig.pause_next_commit();
    rig.clock.advance(1000);
    let hit_quota = async {
        tokio::time::timeout(SECONDS, change)
            .await
            .unwrap()
            .unwrap();
        let uploaded = snapshots(&rig, a.store);
        assert_eq!(uploaded.len(), 2);
        assert!(uploaded.iter().any(|key| key.ends_with(".kgc")));
        assert_eq!(
            rig.commits.lock().unwrap().last().unwrap()["prev"]["sequence"],
            1
        );
        let at = Timestamp::from_millis(rig.clock.now())
            .to_rfc3339()
            .unwrap();
        let (status, prior) = select(
            Method::POST,
            scope_restores,
            json!({"at": at, "dryRun": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prior}");
        assert_eq!(scope_point(&prior)["snapshot"]["id"], rejected.to_string());
        // Model a reservation released after the link was granted and consumed by a sibling.
        rig.stores
            .update(a.user, a.store, |r| {
                r.reserved_bytes = 0;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        rig.stores
            .update(a.user, sibling, |r| {
                r.snapshot_bytes = hard_line(limit) - before.snapshot_bytes;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();

        let (full, commit_full) = rig.pause_next_commit();
        commit_change.send(()).unwrap();
        tokio::time::timeout(SECONDS, refused)
            .await
            .unwrap()
            .unwrap();
        assert!(rig.storage.get(&rejected_key).is_some());
        // Exercise path eligibility as well as the refused tip. The payload is never
        // read: the object names are what the real catalog and broker walk.
        rig.storage.insert(
            &dependent_key,
            Bytes::from_static(b"dependent"),
            Timestamp::from_millis(rig.clock.now()),
        );
        let (status, list) = select(Method::GET, &snapshots_at, json!(null)).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["id"], base.to_string());
        assert_eq!(list["folded"], json!([]));
        let (status, picked) =
            select(Method::POST, &restore_at, json!({"at": at, "dryRun": true})).await;
        assert_eq!(status, StatusCode::OK, "{picked}");
        assert_eq!(picked["target"]["snapshot"], base.to_string());
        assert_eq!(
            admin
                .pick_at(a.store, Timestamp::from_millis(rig.clock.now()), 7)
                .await
                .unwrap(),
            base
        );
        let (status, preview) = select(
            Method::POST,
            scope_restores,
            json!({"at": at, "dryRun": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(scope_point(&preview)["snapshot"]["id"], base.to_string());
        let (status, started) = select(
            Method::POST,
            scope_restores,
            json!({"at": at, "preview": prior["id"]}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let execution = format!("{scope_restores}/{}", started["id"].as_str().unwrap());
        let done = tokio::time::timeout(SECONDS, async {
            loop {
                let (status, result) = select(Method::GET, &execution, json!(null)).await;
                assert_eq!(status, StatusCode::OK, "{result}");
                if result["state"] != "running" {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(scope_point(&done)["reason"], "changed_since_preview");
        assert!(
            rig.stores
                .get(a.store)
                .await
                .unwrap()
                .unwrap()
                .value
                .restore
                .is_none()
        );
        for name in [rejected, dependent] {
            let (status, picked) = select(
                Method::POST,
                &restore_at,
                json!({"snapshot": name.to_string(), "dryRun": true}),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{picked}");
            assert!(matches!(
                admin
                    .restore(
                        a.store,
                        name,
                        RestoreFlags {
                            undo_forgets: true,
                            below_floor: true
                        },
                        Duration::ZERO
                    )
                    .await,
                Err(AdminError::Refused(_))
            ));
        }
        answer_change.send(()).unwrap();
        tokio::time::timeout(SECONDS, full).await.unwrap().unwrap();
        let fenced = rig.stores.get(a.store).await.unwrap().unwrap().value;
        assert_eq!(fenced.newest, before.newest);
        assert_eq!(fenced.chain, before.chain);
        assert_eq!(fenced.forget_epoch, before.forget_epoch);
        assert_eq!(fenced.pending_purges, before.pending_purges);
        assert_eq!(fenced.memory_count, before.memory_count);
        assert_eq!(fenced.counted_bytes(), before.snapshot_bytes);
        assert!(fenced.snapshot_path_rejected([rejected]));
        assert!(!fenced.snapshot_path_rejected([base]));
        assert!(rig.commits.lock().unwrap().last().unwrap()["prev"].is_null());
        commit_full.send(()).unwrap();
    };
    let memory = format!("/v1/memories/{forget}");
    let (forgot, ()) = tokio::join!(
        c.forward(a.user, a.store, Method::DELETE, &memory, Body::empty()),
        hit_quota
    );
    assert_eq!(forgot.0, StatusCode::OK, "{:?}", forgot.2);
    let saved = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(saved.newest.unwrap().sequence, 3);
    assert_eq!(saved.chain.unwrap().change_files, 0);
    assert_eq!(saved.memory_count, 11);
    assert!(saved.snapshot_bytes <= before.snapshot_bytes);
    assert_eq!(saved.forget_epoch, before.forget_epoch + 1);
    assert_eq!(saved.rebase, None);
    let refused = rig.commits.lock().unwrap()[1].to_string();
    let (status, headers, _) = rig
        .broker_call(
            c.id,
            a.slot(),
            Method::POST,
            &broker_paths::commit(a.store, 2),
            refused,
        )
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(headers[COMMIT_REJECTED], "quota");
    assert_eq!(
        rig.broker_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|path| **path == broker_paths::open(a.store))
            .count(),
        1
    );

    rig.stores
        .update(a.user, a.store, |r| {
            r.ask_restore(dependent.into(), true, false, rig.clock.now())
                .unwrap();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    rig.clock.advance(5000);
    let successor = rig.container(quick()).await;
    rig.lease(a.slot(), &successor, rig.generation()).await;
    let (status, _, body) = rig
        .broker_call(
            successor.id,
            a.slot(),
            Method::POST,
            &broker_paths::open(a.store),
            json!({"chainOpen": true}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let answer: OpenAnswer = serde_json::from_slice(&body).unwrap();
    assert!(answer.restore.is_none());
    assert_eq!(answer.chain.len(), 1);
    let after = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(
        after.last_restore.as_ref().unwrap().reason.as_deref(),
        Some("snapshot_missing")
    );
    assert_eq!(
        after.snapshot_writer.as_ref().unwrap().head.unwrap().tip,
        saved.newest.unwrap()
    );
    assert_eq!(
        after.snapshot_writer.as_ref().unwrap().rejected_change,
        None
    );
    assert!(after.snapshot_path_rejected([rejected]));
    assert!(rig.storage.get(&rejected_key).is_some());
    let (status, picked) = select(
        Method::POST,
        &restore_at,
        json!({"snapshot": dependent.to_string(), "dryRun": true}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{picked}");

    let rejected_body = rig.storage.get(&rejected_key).unwrap();
    let dependent_body = rig.storage.get(&dependent_key).unwrap();
    let lifecycle = Lifecycle {
        db: rig.db.clone(),
        postgres: None,
        storage: rig.storage.clone(),
        retention: RetentionSettings::default(),
    };
    lifecycle
        .run_once(Timestamp::from_millis(rig.clock.now()))
        .await
        .unwrap();
    assert!(rig.storage.get(&rejected_key).is_none());
    assert!(rig.storage.get(&dependent_key).is_none());
    let saved_key = names::file_key(
        a.store,
        SnapshotFile {
            name: saved.newest.unwrap().name().unwrap(),
            prev: None,
        },
    );
    assert!(rig.storage.get(&saved_key).is_some());
    rig.clock.advance(6 * 60_000 + 1);
    let (status, _, body) = rig
        .broker_call(
            successor.id,
            a.slot(),
            Method::POST,
            &broker_paths::open(a.store),
            json!({"chainOpen": true}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let swept = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(swept.newest, saved.newest);
    assert!(swept.snapshot_path_rejected([rejected]));

    // Model a bucket recovery late in the supported 30-day versioning window.
    // A different, approved full copy is restored from its prior bytes too.
    rig.clock.advance(29 * knoggin_core::time::MILLIS_PER_DAY);
    let now = Timestamp::from_millis(rig.clock.now());
    let approved = saved.newest.unwrap().name().unwrap();
    let approved_body = rig.storage.get(&saved_key).unwrap();
    rig.storage.remove(&saved_key);
    assert!(rig.storage.get(&saved_key).is_none());
    rig.storage.insert(&saved_key, approved_body, now);
    rig.storage.insert(&rejected_key, rejected_body, now);
    rig.storage.insert(&dependent_key, dependent_body, now);
    let (status, list) = select(Method::GET, &snapshots_at, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let points = list["items"].as_array().unwrap();
    assert!(
        points
            .iter()
            .any(|point| point["id"] == approved.to_string())
    );
    let inventory = admin.snapshots(a.store, 30).await.unwrap();
    for name in [rejected, dependent] {
        assert!(!points.iter().any(|point| point["id"] == name.to_string()));
        let row = inventory["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|point| point["name"] == name.to_string())
            .unwrap();
        assert_eq!(row["removeBecause"], "commit_refused");
        let (status, picked) = select(
            Method::POST,
            &restore_at,
            json!({"snapshot": name.to_string(), "dryRun": true}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{picked}");
        assert!(matches!(
            admin.restore(a.store, name, RestoreFlags { undo_forgets: true, below_floor: true },
                Duration::ZERO).await,
            Err(AdminError::Refused(error)) if error.contains("has no snapshot")
        ));
    }
    assert_eq!(admin.pick_at(a.store, now, 30).await.unwrap(), approved);
    let (status, picked) = select(
        Method::POST,
        &restore_at,
        json!({"at": now.to_rfc3339(), "dryRun": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{picked}");
    assert_eq!(picked["target"]["snapshot"], approved.to_string());
    assert!(
        admin
            .restore(a.store, approved, RestoreFlags::default(), Duration::ZERO)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_store_at_its_refusal_budget_saves_an_ordinary_write_as_a_full_copy() {
    use knoggin_server::broker::api::paths as broker_paths;
    use knoggin_state::StateError;
    use knoggin_state::cleanup::CHANGE_REFUSAL_BUDGET;
    use knoggin_state::record::Newest;

    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let generation = rig.generation();
    rig.lease(a.slot(), &c, generation).await;
    assert_eq!(
        c.claim(a.slot(), generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let mut memory = String::new();
    for i in 0..12 {
        let (status, body) = save_big(&c, a.user, a.store, i).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        memory = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    assert_eq!(
        c.call(
            Method::POST,
            paths::STORE,
            serde_json::json!({"storeId": a.store, "verb": "save"}).to_string(),
            None
        )
        .await
        .0,
        StatusCode::OK
    );

    let before = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(before.newest.unwrap().sequence, 1);
    let points = (1..=CHANGE_REFUSAL_BUDGET as u64).collect::<Vec<_>>();
    for batch in points.chunks(16) {
        rig.stores
            .update(a.user, a.store, |r| {
                for seq in batch {
                    r.remember_rejected_change(Newest {
                        generation: generation - 1,
                        sequence: *seq,
                    });
                }
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }

    rig.clock.advance(1000);
    let (status, _, body) = c
        .forward(
            a.user,
            a.store,
            Method::DELETE,
            &format!("/v1/memories/{memory}"),
            Body::empty(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let after = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(after.memory_count, before.memory_count - 1);
    assert_eq!(after.forget_epoch, before.forget_epoch + 1);
    assert_eq!(after.rebase, None);
    assert_eq!(after.chain.unwrap().change_files, 0);
    assert!(after.newest > before.newest);
    assert!(
        rig.broker_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|path| **path == broker_paths::snapshots(a.store))
            .count()
            >= 3,
        "the broker receives both the change and fallback link requests"
    );
    assert!(
        snapshots(&rig, a.store)
            .iter()
            .all(|object| object.ends_with(".kgs"))
    );
}

#[tokio::test]
async fn a_reopened_store_saves_after_an_earlier_commit_was_refused() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    let call = |verb| serde_json::json!({"storeId": a.store, "verb": verb}).to_string();
    let (status, _, body) = c
        .forward(
            a.user,
            a.store,
            Method::POST,
            "/v1/memories",
            r#"{"summary":"acknowledged"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let memory: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let id = memory["id"].as_str().unwrap();
    assert_eq!(
        c.call(Method::POST, paths::STORE, call("save"), None)
            .await
            .0,
        StatusCode::OK
    );
    let first = rig
        .stores
        .get(a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .newest
        .unwrap();
    assert_eq!(first.sequence, 1);

    // This read changes only bookkeeping. The host may close when its final commit
    // is refused for quota, leaving the upload in the bucket and the commit pending.
    rig.clock.advance(1000);
    assert_eq!(
        c.forward(
            a.user,
            a.store,
            Method::GET,
            &format!("/v1/memories/{id}"),
            Body::empty()
        )
        .await
        .0,
        StatusCode::OK
    );
    rig.quota_commit
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _, closed) = c
        .call(Method::POST, paths::STORE, call("close"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{closed:?}");
    assert_eq!(snapshots(&rig, a.store).len(), 2);
    assert_eq!(
        rig.stores.get(a.store).await.unwrap().unwrap().value.newest,
        Some(first)
    );

    let (status, _, reopened) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&reopened), ["acknowledged"]);
    let reopened = rig.stores.get(a.store).await.unwrap().unwrap().value;
    let writer = reopened.snapshot_writer.unwrap();
    assert_eq!(writer.first.sequence, 3);
    assert!(
        rig.broker_calls
            .lock()
            .unwrap()
            .contains(&knoggin_server::broker::api::paths::opened(a.store))
    );
    // A same-generation open schedules a full copy. Let that finish before the client
    // write so the normal save has its own commit and neither can hide the other.
    assert!(
        eventually(SECONDS, || async {
            let r = rig.stores.get(a.store).await.unwrap().unwrap().value;
            r.newest
                .is_some_and(|n| n.generation == g && n.sequence == 3)
                && r.memory_count == 1
        })
        .await
    );
    assert_eq!(c.save(a, "after reopening").await, StatusCode::CREATED);
    assert_eq!(
        c.call(Method::POST, paths::STORE, call("save"), None)
            .await
            .0,
        StatusCode::OK
    );
    let saved = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!((saved.newest.unwrap().sequence, saved.memory_count), (4, 2));
    let commits_to_two = rig
        .broker_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.ends_with("/2/commit"))
        .count();
    assert_eq!(commits_to_two, 1, "the superseded commit was not retried");

    c.park(ParkReason::Drain).await;
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    let next = rig.container(quick()).await;
    rig.clock.advance(5000);
    let generation = rig.generation();
    rig.lease(a.slot(), &next, generation).await;
    assert_eq!(
        next.claim(a.slot(), generation, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, loaded) = next
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut memories = memories_of(&loaded);
    memories.sort();
    assert_eq!(memories, ["acknowledged", "after reopening"]);
}

/// A forget answers once its snapshot is committed, and each commit carries the store's
/// forget counter.
#[tokio::test]
async fn a_commit_carries_the_stores_forget_counter() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    let mut ids = Vec::new();
    for summary in ["one", "two"] {
        let body = serde_json::json!({ "summary": summary }).to_string();
        let (status, _, saved) = c
            .forward(a.user, a.store, Method::POST, "/v1/memories", body)
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        ids.push(saved["id"].as_str().unwrap().to_owned());
    }
    for (n, id) in ids.iter().enumerate() {
        let (status, _, _) = c
            .forward(
                a.user,
                a.store,
                Method::DELETE,
                &format!("/v1/memories/{id}"),
                Body::empty(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let commits = rig.commits.lock().unwrap().clone();
        assert_eq!(
            commits.last().map(|b| b["forgetEpoch"].clone()),
            Some(serde_json::json!(n + 1)),
            "{commits:?}"
        );
    }
}

/// An isolated app's own container serves requests for that app only, whoever sends them;
/// a user's own container serves that user only.
#[tokio::test]
async fn a_forwarded_request_for_another_slot_is_refused() {
    use knoggin_state::record::Slot;
    let rig = Rig::start(Options::default()).await;
    let (a, b) = (rig.account().await, rig.account().await);
    let x = rig.app(a.user, "isolated").await;
    rig.set_slot_flags(x, true, false).await;
    let g = rig.generation();
    let c = rig.container(quick()).await;
    rig.lease(Slot::Store(x), &c, g).await;
    assert_eq!(
        c.claim(Slot::Store(x), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    assert_eq!(c.status().await.slot, Some(Slot::Store(x)));
    // The owner's personal store and another person's store: refused.
    for (user, store) in [(a.user, a.store), (b.user, b.store)] {
        let (status, _, body) = c
            .forward(user, store, Method::GET, "/v1/memories", Body::empty())
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["code"], "internal");
    }
    // The app itself: served, for its owner and for anyone the router sends.
    let save = |user| {
        let body = serde_json::json!({ "summary": "in x" }).to_string();
        c.forward(user, x, Method::POST, "/v1/memories", body)
    };
    assert_eq!(save(a.user).await.0, StatusCode::CREATED);
    assert_eq!(save(b.user).await.0, StatusCode::CREATED);
    assert!(
        rig.broker_calls
            .lock()
            .unwrap()
            .iter()
            .all(|p| !p.contains(&a.store.to_string()) && !p.contains(&b.store.to_string())),
        "no other store was asked of the broker"
    );

    // A user's own container: a request in another user's name is refused, whatever
    // the store.
    let u = rig.container(quick()).await;
    rig.lease(a.slot(), &u, g).await;
    assert_eq!(
        u.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    let (status, _, _) = u
        .forward(b.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(u.save(a, "mine").await, StatusCode::CREATED);
}

/// A container that waited in the pool longer than `idleSeconds` is not idle the moment it
/// is claimed: its idle time starts at the claim, so the request it was claimed for finds
/// it serving.
#[tokio::test]
async fn a_container_claimed_after_a_long_wait_in_the_pool_serves_before_it_idles() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut c = rig.container(quick()).await;
    // Longer in the pool than the claim's idle time of 1 second.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(c.claim(a.slot(), g, settings(1, GIB)).await, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.status().await.state, ContainerPhase::Claimed);
    assert_eq!(c.save(a, "first request").await, StatusCode::CREATED);
    // With nothing more to do it parks by itself, idle seconds after its last request.
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
}

/// A request that reaches a container just after its app moved to another slot (the
/// app was turned isolated, or back) is told to try again, not that the app is being
/// deleted: the store is live, and the client's next try reaches its new container.
#[tokio::test]
async fn a_store_that_just_moved_away_is_unavailable_not_deleting() {
    use knoggin_state::record::Slot;
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let x = rig.app(a.user, "moving").await;
    let g = rig.generation();
    let c = rig.container(quick()).await;
    rig.lease(a.slot(), &c, g).await;
    assert_eq!(
        c.claim(a.slot(), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    rig.set_slot_flags(x, true, false).await;
    let (status, headers, body) = c
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "unavailable", "{v}");
    assert_eq!(headers[http::header::RETRY_AFTER], "2");
    // The container keeps serving the rest of its slot.
    assert_eq!(c.save(a, "mine").await, StatusCode::CREATED);

    // The other way: an app's own container, after the app was turned back.
    let s = rig.container(quick()).await;
    rig.lease(Slot::Store(x), &s, g).await;
    assert_eq!(
        s.claim(Slot::Store(x), g, settings(600, GIB)).await,
        StatusCode::OK
    );
    rig.set_slot_flags(x, false, false).await;
    let (status, _, body) = s
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "unavailable", "{v}");
    // A store marked deleted is still answered as being deleted.
    let now = rig.clock.now();
    rig.stores
        .update(a.user, x, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let (status, _, body) = c
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::GONE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "store_deleting");
}

/// An open whose download is refused because another container opened the store in
/// between (the app moved there) is told to try again, not that the app is being deleted:
/// the store is live, and the client's next try opens it.
#[tokio::test]
async fn a_download_refused_for_a_store_opened_elsewhere_is_unavailable_not_deleting() {
    use knoggin_state::record::{Holder, Slot};
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let x = rig.app(a.user, "moving").await;
    let mut c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    let body = serde_json::json!({ "summary": "kept" }).to_string();
    let (status, _, _) = c
        .forward(a.user, x, Method::POST, "/v1/memories", body)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    c.park(ParkReason::Moved).await;
    assert_eq!(c.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(snapshots(&rig, x).len(), 1);

    rig.clock.advance(5_000);
    let c2 = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &c2, g2).await;
    c2.claim(a.slot(), g2, settings(600, GIB)).await;
    *rig.holder_before_download.lock().unwrap() = Some((
        x,
        Holder {
            slot: Slot::Store(x),
            generation: g2,
        },
    ));
    let (status, headers, body) = c2
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "unavailable", "{v}");
    assert_eq!(headers[http::header::RETRY_AFTER], "2");
    // Nothing holds it now (that slot has no lease): the next try opens it.
    let (status, _, body) = c2
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["kept"]);
}

/// A write that reaches a container whose open store another container holds now (the app
/// moved, and its new container opened it) is told to try again when its room cannot be
/// reserved, not that the app is being deleted.
#[tokio::test]
async fn a_write_to_a_store_held_elsewhere_now_is_unavailable_not_deleting() {
    use knoggin_state::record::{Holder, Slot};
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(1 << 30),
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let x = rig.app(a.user, "moving").await;
    let g = rig.generation();
    let c = rig.container(quick()).await;
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    // A read opens the app in this container, which reserves no room.
    let (status, _, _) = c
        .forward(a.user, x, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    rig.stores
        .update(a.user, x, |r| {
            r.isolated = true;
            r.holder = Some(Holder {
                slot: Slot::Store(x),
                generation: g,
            });
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let write = || async {
        let body = serde_json::json!({ "summary": "late" }).to_string();
        c.forward(a.user, x, Method::POST, "/v1/memories", body)
            .await
    };
    let (status, headers, body) = write().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "unavailable", "{v}");
    assert_eq!(headers[http::header::RETRY_AFTER], "2");
    // A store marked deleted is still answered as being deleted.
    let now = rig.clock.now();
    rig.stores
        .update(a.user, x, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let (status, _, body) = write().await;
    assert_eq!(status, StatusCode::GONE);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], "store_deleting");
}

// ---- The storage allowance ----

/// Saves one memory of 60,000 bytes of text in `store`: the status and the body.
async fn save_big(
    c: &support::Container,
    user: knoggin_core::UserId,
    store: knoggin_core::StoreId,
    i: usize,
) -> (StatusCode, Bytes) {
    let body = serde_json::json!({
        "summary": format!("memory {i}"),
        "fullText": "x".repeat(60_000),
    })
    .to_string();
    let (status, _, body) = c
        .forward(user, store, Method::POST, "/v1/memories", body)
        .await;
    (status, body)
}

/// Saves until a write is refused; the IDs saved and the refusal.
async fn fill(
    c: &support::Container,
    user: knoggin_core::UserId,
    store: knoggin_core::StoreId,
) -> (Vec<String>, Bytes) {
    let mut ids = Vec::new();
    loop {
        assert!(ids.len() < 300, "never refused");
        let (status, body) = save_big(c, user, store, ids.len()).await;
        if status != StatusCode::CREATED {
            assert_eq!(
                status,
                StatusCode::INSUFFICIENT_STORAGE,
                "{}",
                String::from_utf8_lossy(&body)
            );
            return (ids, body);
        }
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        ids.push(v["id"].as_str().unwrap().to_owned());
    }
}

fn reason(body: &Bytes) -> (String, String) {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    (
        v["error"]["code"].as_str().unwrap().to_owned(),
        v["error"]["reason"].as_str().unwrap_or_default().to_owned(),
    )
}

/// One MCP tool call forwarded to the container; the tool result's JSON.
async fn mcp(
    c: &support::Container,
    a: support::Account,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": tool, "arguments": args, "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {} } } });
    let mut req = c.request(a.user, a.store, Method::POST, "/mcp", body.to_string());
    for (name, value) in [
        ("mcp-method", "tools/call"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-name", tool),
    ] {
        req.headers_mut().insert(name, value.parse().unwrap());
    }
    let (status, _, body) = c.send(req).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn a_container_whose_account_is_full_refuses_rest_and_mcp_writes_until_a_forget() {
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(1 << 20),
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    let (ids, refused) = fill(&c, a.user, a.store).await;
    assert!(ids.len() >= 2, "{} saved", ids.len());
    assert_eq!(
        reason(&refused),
        ("resource_exhausted".into(), "quota".into())
    );
    let v = mcp(
        &c,
        a,
        "store_memory",
        serde_json::json!({ "summary": "by mcp" }),
    )
    .await;
    assert_eq!(v["result"]["isError"], true, "{v}");
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    let error: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        (&error["error"]["code"], &error["error"]["reason"]),
        (&"resource_exhausted".into(), &"quota".into()),
        "{v}"
    );
    // A forget is taken and saved, and the room it makes takes the next write.
    let (status, _, body) = c
        .forward(
            a.user,
            a.store,
            Method::DELETE,
            &format!("/v1/memories/{}", ids[0]),
            Body::empty(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        save_big(&c, a.user, a.store, 1_000).await.0,
        StatusCode::CREATED
    );
}

/// A store call's save that the account has no room for answers `quota`, as a write does,
/// so a restore that needs it can say why; the store stays open with its changes.
#[tokio::test]
async fn a_store_calls_save_over_the_allowance_answers_quota() {
    use knoggin_server::link::api::StoreVerb;
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(1 << 20),
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let c = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &c, g).await;
    c.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(
        save_big(&c, a.user, a.store, 0).await.0,
        StatusCode::CREATED
    );
    // Since the write, what the store counts was given back and kept snapshots fill the
    // account past its hard line.
    rig.stores
        .update(a.user, a.store, |r| {
            (r.snapshot_bytes, r.reserved_bytes, r.kept_bytes) = (0, 0, 256 << 20);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    for verb in [StoreVerb::Save, StoreVerb::Close] {
        let (status, body) = store_call(&c, a.store, verb).await;
        assert_eq!(
            status,
            StatusCode::INSUFFICIENT_STORAGE,
            "{verb:?}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(reason(&body), ("resource_exhausted".into(), "quota".into()));
    }
    let (status, _, body) = c
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memories_of(&body), ["memory 0"]);
}

#[tokio::test]
async fn two_containers_of_one_user_share_one_allowance() {
    let limit: u64 = 2 << 20;
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(limit),
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let app = rig.app(a.user, "isolated").await;
    rig.set_slot_flags(app, true, false).await;
    let g = rig.generation();
    let mut mine = rig.container(quick()).await;
    rig.lease(a.slot(), &mine, g).await;
    mine.claim(a.slot(), g, settings(600, GIB)).await;
    let mut theirs = rig.container(quick()).await;
    let app_slot = knoggin_state::record::Slot::Store(app);
    rig.lease(app_slot, &theirs, g).await;
    theirs.claim(app_slot, g, settings(600, GIB)).await;
    // Both write at once until both are refused.
    let ((saved_mine, _), (saved_theirs, _)) =
        tokio::join!(fill(&mine, a.user, a.store), fill(&theirs, a.user, app));
    // Every accepted write is in a committed snapshot once both have parked.
    assert_eq!(mine.park(ParkReason::Upgrade).await, StatusCode::ACCEPTED);
    assert_eq!(theirs.park(ParkReason::Upgrade).await, StatusCode::ACCEPTED);
    assert_eq!(mine.end(SECONDS).await.reason, EndReason::Parked);
    assert_eq!(theirs.end(SECONDS).await.reason, EndReason::Parked);
    let mut committed = 0;
    let mut memories = 0;
    for store in [a.store, app] {
        let r = rig.stores.get(store).await.unwrap().unwrap().value;
        committed += r.snapshot_bytes;
        memories += r.memory_count;
    }
    assert_eq!(memories as usize, saved_mine.len() + saved_theirs.len());
    // One request of 60,000 bytes of text is the most a store can overdraw.
    assert!(committed <= limit + 70_000, "{committed} committed");
}

#[tokio::test]
async fn a_shared_app_fills_without_touching_its_owner() {
    let rig = Rig::start(Options {
        stored_bytes_per_user: Some(4 << 20),
        stored_bytes_per_shared_app: Some(1 << 20),
        ..Options::default()
    })
    .await;
    let a = rig.account().await;
    let app = rig.app(a.user, "team").await;
    rig.set_slot_flags(app, false, true).await;
    let app_slot = knoggin_state::record::Slot::Store(app);
    let g = rig.generation();
    let shared = rig.container(quick()).await;
    rig.lease(app_slot, &shared, g).await;
    shared.claim(app_slot, g, settings(600, GIB)).await;
    let (_, refused) = fill(&shared, a.user, app).await;
    assert_eq!(
        reason(&refused),
        ("resource_exhausted".into(), "quota".into())
    );
    let owner = knoggin_state::record::Account::Owner(a.user);
    assert_eq!(rig.stores.used(owner).await.unwrap(), 0);
    let mine = rig.container(quick()).await;
    rig.lease(a.slot(), &mine, g).await;
    mine.claim(a.slot(), g, settings(600, GIB)).await;
    assert_eq!(
        save_big(&mine, a.user, a.store, 0).await.0,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn a_successor_loads_the_full_copy_and_changes_under_different_generation_keys() {
    let rig = Rig::start(Options::default()).await;
    let a = rig.account().await;
    let mut first = rig.container(quick()).await;
    let g = rig.generation();
    rig.lease(a.slot(), &first, g).await;
    first.claim(a.slot(), g, settings(600, GIB)).await;
    for i in 0..12 {
        let body = serde_json::json!({
            "summary": format!("large memory {i:02}"),
            "fullText": "a".repeat(60_000),
        });
        let request = first.request(
            a.user,
            a.store,
            Method::POST,
            "/v1/memories",
            body.to_string(),
        );
        assert_eq!(first.send(request).await.0, StatusCode::CREATED);
    }
    first.park(ParkReason::Drain).await;
    assert_eq!(first.end(SECONDS).await.reason, EndReason::Parked);

    rig.clock.advance(5_000);
    let mut second = rig.container(quick()).await;
    let g2 = rig.generation();
    rig.lease(a.slot(), &second, g2).await;
    second.claim(a.slot(), g2, settings(600, GIB)).await;
    assert_eq!(
        second.save(a, "written as changes").await,
        StatusCode::CREATED
    );
    let body = serde_json::json!({"storeId": a.store, "verb": "save"});
    assert_eq!(
        second
            .call(Method::POST, paths::STORE, body.to_string(), None)
            .await
            .0,
        StatusCode::OK
    );
    let committed = rig
        .stores
        .get(a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .chain
        .unwrap();
    assert_eq!(committed.generations, 2);
    let snapshots = snapshots(&rig, a.store);
    assert!(
        snapshots.iter().any(|key| key.ends_with(".kgc")),
        "{snapshots:?}"
    );

    rig.clock.advance(5_000);
    let third = rig.container(quick()).await;
    let g3 = rig.generation();
    rig.lease(a.slot(), &third, g3).await;
    second.stop();
    second.end(SECONDS).await;
    third.claim(a.slot(), g3, settings(600, GIB)).await;
    let (status, _, body) = third
        .forward(a.user, a.store, Method::GET, "/v1/memories", Body::empty())
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let mut memories = memories_of(&body);
    memories.sort();
    let expected: Vec<_> = (0..12)
        .map(|i| format!("large memory {i:02}"))
        .chain(["written as changes".into()])
        .collect();
    assert_eq!(memories, expected);
    let record = rig.stores.get(a.store).await.unwrap().unwrap().value;
    assert_eq!(record.chain.unwrap(), committed);
}
