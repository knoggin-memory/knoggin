// SPDX-License-Identifier: AGPL-3.0-only
//! The router's public API end to end, with stub containers: the edge layer over the
//! forwarder, the browser checks on the router, the rate limits per address (with trusted
//! proxies) and per user, the three mode routes, the start-up guards, and the internal
//! listener's 404 for public routes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use http::{Method, StatusCode, header};
use http_body_util::BodyExt;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_crypto::testing::test_provider;
use knoggin_http::edge::listen::Peer;
use knoggin_http::edge::{Arrival, AuthMode, EdgeConfig, EdgeParts, EdgeState, Rate, Role, guard};
use knoggin_server::launcher::{BuildInfo, LogLevel};
use knoggin_server::lease::{Fleet, FleetConfig};
use knoggin_server::link::api::{ClaimLimits, ClaimSettings};
use knoggin_server::link::{InternalSecret, ServerIdentity};
use knoggin_server::router::forward::Timing;
use knoggin_server::router::place::RouterPlace;
use knoggin_server::router::status::{StatusInfo, mode_routes};
use knoggin_server::router::{guards, public_router};
use knoggin_server::settings::{ContainerSettings, RouterSettings};
use knoggin_server::storage::{MemoryStorage, names};
use knoggin_server::testing::{FakeLauncher, StubControl, stub_runner};
use knoggin_state::record::{Permission, Slot};
use knoggin_state::testing::{TestClock, test_field_keys};
use knoggin_state::{ApiKeys, LocalFileDb, NewApiKey, NewStore, NewUser, StateDb, Users};
use tower::ServiceExt;
use uuid::Uuid;

const HOST: &str = "127.0.0.1:8080";

struct App {
    router: Router,
    edge: EdgeState,
    fields: Arc<knoggin_state::FieldKeys>,
    fleet: Arc<Fleet>,
    launcher: Arc<FakeLauncher>,
    control: Arc<StubControl>,
    storage: Arc<MemoryStorage>,
    db: Arc<dyn StateDb>,
    user: UserId,
    store: StoreId,
    keys: ApiKeys,
    clock: TestClock,
}

async fn app(per_address: Rate, per_user: Rate) -> App {
    let clock = TestClock::new();
    clock.advance(1_800_000_000_000);
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let fields = Arc::new(test_field_keys());
    let users = Users::new(db.clone(), fields.clone());
    let user = knoggin_http::local::ensure_local_user(&users, clock.now())
        .await
        .unwrap();
    let store = users
        .get(user)
        .await
        .unwrap()
        .unwrap()
        .value
        .personal_store_id;
    let mut config = EdgeConfig::local(Some("http://127.0.0.1:1".into()), "0.1.0".into());
    config.role = Role::Server;
    config.auth_mode = AuthMode::None;
    config.public_url = Some(format!("http://{HOST}"));
    config.test_mode = true;
    config.idle_seconds = Some(600);
    config.per_address = Some(per_address);
    config.per_user = Some(per_user);
    let edge = EdgeState::new(
        config,
        EdgeParts {
            db: db.clone(),
            field_keys: fields.clone(),
            clock: clock.clock(),
            host: None,
            local: None,
        },
    )
    .await
    .unwrap();
    let control = Arc::new(StubControl::default());
    let launcher = FakeLauncher::new(stub_runner("0.1.0", true, control.clone()), clock.clock());
    let storage = Arc::new(MemoryStorage::start(clock.clock()).await.unwrap());
    let fleet = Fleet::new(
        FleetConfig {
            maintenance: knoggin_server::testing::hosted_maintenance(),
            router_id: Uuid::now_v7(),
            build: BuildInfo::new("0.1.0"),
            spec: String::new(),
            one_host: true,
            test_mode: true,
            containers: ContainerSettings {
                pool_target: 0,
                claim_wait_ms: 8_000,
                ..ContainerSettings::default()
            },
            claim: ClaimSettings {
                idle_seconds: 600,
                memory_limit_bytes: 1 << 30,
                public_url: format!("http://{HOST}"),
                source_url: "https://example.invalid".into(),
                limits: ClaimLimits {
                    body_bytes: 10 << 20,
                    request_timeout_ms: 30_000,
                    store_concurrency: 64,
                },
            },
            secret: InternalSecret::from_bytes([9u8; 32]),
            router_url: "https://127.0.0.1:1".into(),
            router_pin: ServerIdentity::for_container(Uuid::now_v7()).unwrap().pin(),
            log_level: LogLevel::Info,
            allow_downgrade: false,
            namespace: None,
            shared_apps_per_user: 5,
        },
        db.clone(),
        fields.clone(),
        launcher.clone(),
        Arc::new(storage.without_delete()),
        clock.clock(),
    )
    .unwrap();
    edge.set_snapshot_place(Arc::new(RouterPlace::new(fleet.clone())));
    let modes = mode_routes(
        edge.clone(),
        fleet.clone(),
        users,
        StatusInfo {
            image_digest: None,
            state_db: "local_file",
            key_provider: "key_file",
            launcher: "docker",
            bucket: "knoggin-test".into(),
            region: None,
        },
    );
    let router = public_router(
        edge.clone(),
        fleet.clone(),
        modes,
        Duration::from_secs(20),
        vec!["192.0.2.10/32".parse().unwrap()],
        Timing::default(),
    );
    App {
        router,
        edge,
        fields: fields.clone(),
        fleet,
        launcher,
        control,
        storage,
        keys: ApiKeys::new(db.clone(), fields),
        db,
        user,
        store,
        clock,
    }
}

fn wide() -> Rate {
    Rate {
        per_second: 1000.0,
        burst: 1000.0,
    }
}

fn req(method: Method, path: &str) -> http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
}

async fn call(app: &App, peer: &str, request: Request) -> Response {
    let mut request = request;
    request.extensions_mut().insert(Arrival::Public);
    request
        .extensions_mut()
        .insert(Peer(peer.parse::<SocketAddr>().unwrap()));
    app.router.clone().oneshot(request).await.unwrap()
}

async fn json(r: Response) -> serde_json::Value {
    let b = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null)
}

const CLIENT: &str = "198.51.100.7:4000";

#[tokio::test]
async fn a_store_request_reaches_the_users_container_through_the_edge() {
    let a = app(wide(), wide()).await;
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, "/v1/tags").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers().contains_key("knoggin-request-id"));
    assert_eq!(r.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
    let v = json(r).await;
    assert_eq!(v["path"], "/v1/tags");
}

#[tokio::test]
async fn the_routers_browser_checks_refuse_internal_headers_and_foreign_origins() {
    let a = app(wide(), wide()).await;
    for name in [
        "knoggin-permissions",
        "Knoggin-User-Id",
        "KNOGGIN-STORE-ID",
        "knoggin-credential-kind",
    ] {
        let r = call(
            &a,
            CLIENT,
            req(Method::GET, "/v1/tags")
                .header(name, "x")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(json(r).await["error"]["code"], "invalid_argument", "{name}");
    }
    let twice = req(Method::GET, "/v1/tags")
        .header("knoggin-user-id", "a")
        .header("knoggin-user-id", "b")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json(call(&a, CLIENT, twice).await).await["error"]["code"],
        "invalid_argument"
    );
    let foreign = req(Method::GET, "/v1/tags")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json(call(&a, CLIENT, foreign).await).await["error"]["code"],
        "permission_denied"
    );
    let site = req(Method::GET, "/v1/tags")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json(call(&a, CLIENT, site).await).await["error"]["code"],
        "permission_denied"
    );
    let host = Request::get("/v1/tags")
        .header(header::HOST, "evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json(call(&a, CLIENT, host).await).await["error"]["code"],
        "permission_denied"
    );
    let health = Request::get("/healthz")
        .header(header::HOST, "10.0.0.9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&a, CLIENT, health).await.status(), StatusCode::OK);
    let options = req(Method::OPTIONS, "/v1/tags")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        call(&a, CLIENT, options).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        a.launcher.handles().len(),
        0,
        "no refused request woke a container"
    );
}

#[tokio::test]
async fn the_forwarding_header_counts_only_from_a_trusted_proxy() {
    let a = app(
        Rate {
            per_second: 0.001,
            burst: 1.0,
        },
        wide(),
    )
    .await;
    let health = |xff: &str| {
        Request::get("/v1/session")
            .header(header::HOST, HOST)
            .header("x-forwarded-for", xff)
            .body(Body::empty())
            .unwrap()
    };
    // From an untrusted peer the header is ignored: both share the peer's bucket.
    assert_eq!(
        call(&a, CLIENT, health("203.0.113.1")).await.status(),
        StatusCode::OK
    );
    let r = call(&a, CLIENT, health("203.0.113.2")).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    // From the trusted proxy each forwarded client has its own bucket.
    let proxy = "192.0.2.10:5000";
    assert_eq!(
        call(&a, proxy, health("203.0.113.1")).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        call(&a, proxy, health("203.0.113.2")).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        call(&a, proxy, health("203.0.113.2")).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn a_user_with_many_keys_stays_inside_the_per_user_limit() {
    let a = app(
        wide(),
        Rate {
            per_second: 0.001,
            burst: 3.0,
        },
    )
    .await;
    let mut secrets = Vec::new();
    for i in 0..4 {
        let (secret, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
        a.keys
            .create(
                a.user,
                a.user,
                a.store,
                NewApiKey {
                    id: Uuid::now_v7(),
                    hash,
                    prefix,
                    key_expires_ms: a.clock.now() + 86_400_000,
                },
                Sensitive::new(format!("k{i}")),
                vec![Permission::Read],
                a.clock.now(),
            )
            .await
            .unwrap();
        secrets.push(secret);
    }
    let mut codes = Vec::new();
    for s in &secrets {
        let r = call(
            &a,
            CLIENT,
            req(Method::GET, "/v1/tags")
                .header(header::AUTHORIZATION, format!("Bearer {s}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        codes.push(r.status());
    }
    assert_eq!(
        codes,
        vec![
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );
}

#[tokio::test]
async fn the_store_status_does_not_wake_a_container_and_the_admin_status_counts() {
    let a = app(wide(), wide()).await;
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, &format!("/v1/stores/{}/status", a.store))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(json(r).await["state"], "parked");
    assert_eq!(a.launcher.handles().len(), 0);
    // Warm: the container's status says the store is not open, so it is parked.
    a.fleet
        .acquire(Slot::User(a.user), a.user, Duration::from_secs(8))
        .await
        .unwrap();
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, &format!("/v1/stores/{}/status", a.store))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v = json(r).await;
    assert_eq!(v["state"], "parked");
    assert_eq!(v["model"]["state"], "ready");
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, "/v1/admin/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v = json(r).await;
    assert_eq!(v["mode"], "server");
    assert_eq!(v["containers"]["claimed"], 1);
    assert_eq!(v["rollout"], serde_json::Value::Null, "one host");
    assert_eq!(v["users"]["total"], 1);
    assert_eq!(v["pool"]["launchesStopped"], false);
    // `admin retire-before --stop-all` stopped launches.
    let build = knoggin_state::record::BuildSpec {
        build: "0.1.0".into(),
        spec: String::new(),
    };
    knoggin_state::Meta::new(a.db.clone())
        .put_rollout(
            &knoggin_state::record::Rollout {
                claim: build.clone(),
                desired: build,
                retire_before_ms: Some(a.clock.now()),
                launches_stopped: true,
            },
            knoggin_state::Cond::Any,
        )
        .await
        .unwrap();
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, "/v1/admin/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(json(r).await["pool"]["launchesStopped"], true);
}

/// The reconcile loop's leader, given the router's edge, opens the store of a restore that
/// still waits 5 minutes after it was asked for, as the route that took it would: that
/// router may have stopped. The open claims a container for the store.
#[tokio::test]
async fn the_reconcile_leader_opens_the_store_of_a_restore_that_still_waits() {
    use knoggin_state::record::{Actor, RestoreAsk};
    let a = app(wide(), wide()).await;
    let target: knoggin_core::snapshot::SnapshotName = "0000000001-0000000001".parse().unwrap();
    let now = a.clock.now();
    knoggin_state::Stores::new(a.db.clone(), a.fields.clone())
        .update(a.user, a.store, |r| {
            let ask = RestoreAsk {
                id: Uuid::now_v7(),
                target: target.into(),
                by: Actor::User(a.user),
                person: true,
                undo_forgets: false,
                below_floor: false,
                undoes: None,
                scope_restore: None,
            };
            r.begin_restore(&ask, now).unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    a.clock.advance(10 * 60_000);
    assert_eq!(a.launcher.handles().len(), 0);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(knoggin_server::reconcile::run(
        a.fleet.clone(),
        None,
        Some(a.edge.clone()),
        async {
            let _ = stopped.await;
        },
    ));
    let mut opened = false;
    for _ in 0..200 {
        if !a.launcher.handles().is_empty() {
            opened = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = stop.send(());
    task.await.unwrap();
    assert!(opened, "the leader opened the store for the restore");
}

#[tokio::test]
async fn the_snapshot_list_labels_with_thin() {
    let a = app(wide(), wide()).await;
    let now = a.clock.now();
    for (g, s, ago) in [(5u64, 1u64, 7_200_000i64), (5, 2, 60_000), (5, 3, 1_000)] {
        let name = knoggin_core::snapshot::SnapshotName::new(g, s).unwrap();
        a.storage.insert(
            &names::snapshot_key(a.store, name),
            vec![0u8; 10],
            Timestamp::from_millis(now - ago),
        );
    }
    let r = call(
        &a,
        CLIENT,
        req(Method::GET, &format!("/v1/stores/{}/snapshots", a.store))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v = json(r).await;
    let items = v["items"].as_array().unwrap();
    // Two points of the same ten minutes: the older goes at the next pass, and is not
    // listed.
    assert_eq!(items.len(), 2, "{v}");
    assert_eq!(items[0]["id"], "0000000005-0000000003");
    assert_eq!(items[0]["retainedBecause"], serde_json::json!(["newest"]));
    assert_eq!(items[0]["storage"]["sizeBytes"], 10);
    assert_eq!(items[1]["id"], "0000000005-0000000001");
    assert_eq!(items[1]["retainedBecause"], serde_json::json!(["hourly"]));
    // The bucket's own time is the snapshot's.
    assert_eq!(
        items[1]["takenAt"],
        Timestamp::from_millis(now - 7_200_000)
            .to_rfc3339()
            .unwrap()
    );
    let r = call(
        &a,
        CLIENT,
        req(
            Method::GET,
            &format!("/v1/stores/{}/snapshots", Uuid::now_v7()),
        )
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_public_route_sent_to_the_internal_listener_gets_404() {
    let a = app(wide(), wide()).await;
    let settings = settings(&["192.0.2.10/32"], "10.201.0.0/16");
    let broker =
        knoggin_server::router::broker(&a.fleet, Arc::new(test_provider()), &settings, true)
            .unwrap();
    for path in ["/v1/tags", "/v1/%2e%2e/internal/v1/park", "/healthz"] {
        let r = broker
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn an_internal_path_sent_to_the_public_listener_is_never_forwarded() {
    let a = app(wide(), wide()).await;
    for path in [
        "/internal/v1/park",
        "/v1/%2e%2e/internal/v1/park",
        "/v1/../internal/v1/status",
        "/internal/v1/stores/x/open",
    ] {
        let r = call(
            &a,
            CLIENT,
            req(Method::POST, path).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(a.launcher.handles().len(), 0);
}

fn settings(trusted: &[&str], one_host_net: &str) -> RouterSettings {
    let mut v: serde_json::Value = serde_json::json!({
        "trusted_proxies": trusted,
        "storage": { "bucket": "b" },
        "containers": { "user_net_cidr": one_host_net },
        "internal": {
            "secret": format!("{}=", "A".repeat(43)),
            "cert": "x",
            "key": "y"
        }
    });
    v["containers"]["user_net_cidr"] = serde_json::json!(one_host_net);
    serde_json::from_value(v).unwrap()
}

#[test]
fn the_router_refuses_to_start_on_one_host_without_proxies_or_with_an_overlap() {
    let mut edge = EdgeConfig::local(Some("http://127.0.0.1:1".into()), "0.1.0".into());
    edge.role = Role::Server;
    edge.public_url = Some("https://memory.example".into());
    assert!(guards(&edge, &settings(&[], "10.201.0.0/16"), true).is_err());
    assert!(guards(&edge, &settings(&["10.201.3.4/32"], "10.201.0.0/16"), true).is_err());
    assert!(guards(&edge, &settings(&["10.200.0.2/32"], "10.201.0.0/16"), true).is_ok());
    assert!(guards(&edge, &settings(&[], "10.201.0.0/16"), false).is_ok());
    // The sign-in guards run too: an http address outside test mode.
    edge.public_url = Some("http://memory.example".into());
    assert!(guards(&edge, &settings(&["10.200.0.2/32"], "10.201.0.0/16"), true).is_err());
}

#[tokio::test]
async fn in_mode_none_the_router_refuses_a_state_database_with_another_user() {
    let a = app(wide(), wide()).await;
    let fields = Arc::new(test_field_keys());
    let users = Users::new(a.db.clone(), fields);
    let mut edge = EdgeConfig::local(Some("http://127.0.0.1:1".into()), "0.1.0".into());
    edge.role = Role::Server;
    edge.auth_mode = AuthMode::None;
    assert!(guard::router_users(&edge, &users).await.is_ok());
    users
        .create(
            NewUser {
                id: UserId::from_uuid(Uuid::now_v7()),
                issuer: "https://idp.example".into(),
                subject: Sensitive::new("someone".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            NewStore {
                id: StoreId::from_uuid(Uuid::now_v7()),
                name: Sensitive::new("Personal".into()),
            },
            a.clock.now(),
        )
        .await
        .unwrap();
    assert!(guard::router_users(&edge, &users).await.is_err());
}

/// The router's real routes, walked: every method of every route that names a store by
/// its ID has a row in the role table, every row is served, every route with no store ID
/// is forwarded, and the edge serves its own routes with no store ID.
#[tokio::test]
async fn every_store_route_states_a_role() {
    use knoggin_http::edge::access::{ROLES, SELECTED, SELECTED_HERE, names_a_store, role_of};
    use knoggin_http::testing::{allowed_methods, path_of, route_patterns};

    let a = app(wide(), wide()).await;
    let patterns = route_patterns(&a.router);
    let mut served = Vec::new();
    for pattern in patterns.iter().filter(|p| names_a_store(p)) {
        // Sign-in is off: the request passes the check and the method router answers.
        let r = call(
            &a,
            CLIENT,
            req(Method::TRACE, &path_of(pattern))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED, "{pattern}");
        for method in allowed_methods(r.headers()) {
            assert!(
                role_of(&method, pattern).is_some(),
                "{method} {pattern} has no row in the role table"
            );
            served.push((method, pattern.clone()));
        }
    }
    for (method, pattern, _, _) in ROLES {
        assert!(
            served.iter().any(|(m, p)| m == method && p == pattern),
            "{method} {pattern} is in the role table but not served"
        );
    }
    for pattern in SELECTED.iter().chain(SELECTED_HERE) {
        assert!(patterns.iter().any(|p| p == pattern), "{pattern}");
    }
}

async fn scope_request(
    a: &App,
    method: Method,
    path: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let r = call(
        a,
        CLIENT,
        req(method, path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    (r.status(), self::json(r).await)
}

#[tokio::test]
async fn a_server_preview_is_async_and_a_closed_store_restore_waits() {
    use knoggin_core::snapshot::SnapshotName;
    use knoggin_state::record::{Newest, RestoreState};
    use knoggin_state::{StateError, Stores};
    use serde_json::{Value, json};

    async fn finish(a: &App, job: &Value) -> Value {
        let path = format!("/v1/admin/restores/{}", job["id"].as_str().unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, v) = scope_request(a, Method::GET, &path, Value::Null).await;
                assert_eq!(status, StatusCode::OK, "{v}");
                if v["state"] == "done" {
                    break v;
                }
                assert_eq!(v["state"], "running", "{v}");
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    let a = app(wide(), wide()).await;
    let stores = Stores::new(a.db.clone(), a.fields.clone());
    let now = a.clock.now();
    let point = SnapshotName::new(1, 1).unwrap();
    let newest = SnapshotName::new(1, 2).unwrap();
    for (name, time) in [(point, now - 3_600_000), (newest, now)] {
        a.storage.insert(
            &names::snapshot_key(a.store, name),
            vec![1u8; 10],
            Timestamp::from_millis(time),
        );
    }
    stores
        .update(a.user, a.store, |r| {
            r.newest = Some(Newest::from(newest));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let at = Timestamp::from_millis(now - 1_800_000);
    let (status, preview) = scope_request(
        &a,
        Method::POST,
        "/v1/admin/restores",
        json!({"at": at, "dryRun": true}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{preview}");
    assert_eq!(preview["state"], "running");
    let preview = finish(&a, &preview).await;
    assert_eq!(preview["totals"]["ready"], 1);
    assert_eq!(preview["stores"][0]["snapshot"]["id"], point.to_string());

    let body = json!({"at": at, "preview": preview["id"]});
    let (status, run) = scope_request(&a, Method::POST, "/v1/admin/restores", body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let done = finish(&a, &run).await;
    assert_eq!(done["totals"]["waiting"], 1, "{done}");
    assert_eq!(a.launcher.handles().len(), 0);
    let waiting = stores
        .get(a.store)
        .await
        .unwrap()
        .unwrap()
        .value
        .last_restore
        .unwrap();
    assert_eq!(waiting.state, RestoreState::Waiting);
    assert_eq!(waiting.target, Newest::from(point));
    a.clock.advance(10 * 60_000);
    knoggin_http::edge::snapshots::drive_waiting_restores(&a.edge).await;
    assert_eq!(a.launcher.handles().len(), 0, "scope waits for a claim");
    let (status, repeat) = scope_request(&a, Method::POST, "/v1/admin/restores", body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(repeat["id"], run["id"]);

    let (status, undo) = scope_request(
        &a,
        Method::POST,
        &format!("/v1/admin/restores/{}/undo", run["id"].as_str().unwrap()),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{undo}");
    let undo = finish(&a, &undo).await;
    assert_eq!(undo["stores"][0]["state"], "cancelled");
    assert_eq!(a.launcher.handles().len(), 0);
    let record = stores.get(a.store).await.unwrap().unwrap().value;
    assert!(record.restore.is_none());
    assert_eq!(record.last_restore.unwrap().state, RestoreState::Cancelled);
}

#[tokio::test]
async fn an_expired_set_leaves_a_kept_descendants_full_copy_charged() {
    use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
    use knoggin_core::time::MILLIS_PER_DAY;
    use knoggin_server::lifecycle::Lifecycle;
    use knoggin_server::settings::RetentionSettings;
    use knoggin_state::record::{KeeperId, Newest};
    use knoggin_state::{StateError, Stores};
    use serde_json::{Value, json};

    let a = app(wide(), wide()).await;
    let stores = Stores::new(a.db.clone(), a.fields.clone());
    let root = SnapshotName::new(1, 1).unwrap();
    let child = SnapshotName::new(1, 2).unwrap();
    let unrelated = SnapshotName::new(1, 3).unwrap();
    let latest = SnapshotName::new(2, 1).unwrap();
    let set_newest = |newest: SnapshotName| {
        let stores = &stores;
        let (user, store) = (a.user, a.store);
        async move {
            stores
                .update(user, store, |r| {
                    r.newest = Some(Newest::from(newest));
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
        }
    };
    let record = || async { stores.get(a.store).await.unwrap().unwrap().value };
    let root_key = names::snapshot_key(a.store, root);
    let child_key = names::file_key(
        a.store,
        SnapshotFile {
            name: child,
            prev: Some(root),
        },
    );
    a.storage.insert(
        &root_key,
        vec![1; 11],
        Timestamp::from_millis(a.clock.now()),
    );
    set_newest(root).await;
    let (status, set) = scope_request(&a, Method::POST, "/v1/account/snapshots", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{set}");
    let set_id = Uuid::parse_str(set["id"].as_str().unwrap()).unwrap();
    let set_route = format!("/v1/account/snapshots/{set_id}");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, set) = scope_request(&a, Method::GET, &set_route, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{set}");
            if set["state"] == "done" {
                assert_eq!(set["stores"], 1, "{set}");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(record().await.kept_bytes, 0, "timed set retention is free");

    a.clock.advance(60_000);
    a.storage.insert(
        &child_key,
        vec![1; 5],
        Timestamp::from_millis(a.clock.now()),
    );
    set_newest(child).await;
    let child_route = format!("/v1/stores/{}/snapshots/{child}", a.store);
    let (status, row) = scope_request(&a, Method::PATCH, &child_route, json!({"kept": true})).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(record().await.kept_bytes, 16);
    let (status, set) = scope_request(&a, Method::PATCH, &set_route, json!({"kept": true})).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["failed"], 0, "{set}");
    let both = record().await;
    assert_eq!(both.kept_bytes, 16, "each file is counted once");
    assert_eq!(
        both.marks
            .iter()
            .find(|m| m.name == root.into())
            .unwrap()
            .counted_bytes,
        11
    );

    let (status, set) = scope_request(&a, Method::PATCH, &set_route, json!({"kept": false})).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["failed"], 0, "{set}");
    let released = record().await;
    assert_eq!(
        released.kept_bytes, 16,
        "the descendant still reaches the full copy"
    );
    assert_eq!(
        released
            .marks
            .iter()
            .find(|m| m.name == child.into())
            .unwrap()
            .counted_bytes,
        16
    );
    assert_eq!(
        released
            .marks
            .iter()
            .find(|m| m.name == root.into())
            .unwrap()
            .counted_bytes,
        0
    );

    a.clock.advance(60_000);
    let unrelated_key = names::snapshot_key(a.store, unrelated);
    a.storage.insert(
        &unrelated_key,
        vec![1; 9],
        Timestamp::from_millis(a.clock.now()),
    );
    a.storage.insert(
        &names::snapshot_key(a.store, latest),
        vec![1; 13],
        Timestamp::from_millis(a.clock.now()),
    );
    set_newest(latest).await;
    a.clock.advance(8 * MILLIS_PER_DAY);
    let (status, _) = scope_request(&a, Method::GET, &set_route, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, row) = scope_request(&a, Method::PATCH, &child_route, json!({"kept": true})).await;
    assert_eq!(status, StatusCode::OK, "{row}");
    let expired = record().await;
    assert!(
        !expired
            .marks
            .iter()
            .any(|m| m.keepers.iter().any(|k| k.by == KeeperId::Set(set_id)))
    );
    assert_eq!(expired.kept_bytes, 16);

    let lifecycle = Lifecycle {
        db: a.db.clone(),
        postgres: None,
        storage: a.storage.clone(),
        retention: RetentionSettings::default(),
    };
    let report = lifecycle
        .run_once(Timestamp::from_millis(a.clock.now()))
        .await
        .unwrap();
    assert_eq!(report.stores_thinned, 1);
    assert_eq!(report.snapshots_deleted, 1);
    let keys = a.storage.keys();
    assert!(keys.contains(&root_key));
    assert!(keys.contains(&child_key));
    assert!(!keys.contains(&unrelated_key));
    assert_eq!(record().await.kept_bytes, 16);
}

#[tokio::test]
async fn scope_preview_checks_the_valid_warm_holder_and_refuses_unavailable_status() {
    use knoggin_core::snapshot::SnapshotName;
    use knoggin_http::edge::snapshots::SnapshotPlace;
    use knoggin_server::link::api::StoreReport;
    use knoggin_state::record::{Holder, LeaseState};
    use knoggin_state::{Leases, StateError, Stores};
    use serde_json::{Value, json};

    let a = app(wide(), wide()).await;
    let response = call(
        &a,
        CLIENT,
        req(Method::GET, "/v1/tags").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let slot = Slot::User(a.user);
    let leases = Leases::new(a.db.clone());
    let lease = leases.get(slot).await.unwrap().unwrap();
    assert_eq!(lease.value.state, LeaseState::Warm);
    let stores = Stores::new(a.db.clone(), a.fields.clone());
    let store = stores
        .create_app(
            a.user,
            NewStore {
                id: StoreId::from_uuid(Uuid::now_v7()),
                name: Sensitive::new("App moved to its own slot".into()),
            },
            a.clock.now(),
        )
        .await
        .unwrap()
        .value
        .id;
    let newest = SnapshotName::new(1, 1).unwrap();
    a.storage.insert(
        &names::snapshot_key(store, newest),
        vec![1],
        Timestamp::from_millis(a.clock.now()),
    );
    stores
        .update(a.user, store, |record| {
            record.isolated = true;
            record.newest = Some(newest.into());
            record.holder = Some(Holder {
                slot,
                generation: lease.value.generation,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let place = RouterPlace::new(a.fleet.clone());
    let preview = || async {
        let (status, accepted) = scope_request(
            &a,
            Method::POST,
            "/v1/admin/restores",
            json!({"at": Timestamp::from_millis(a.clock.now()), "dryRun": true}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let path = format!("/v1/admin/restores/{}", accepted["id"].as_str().unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, job) = scope_request(&a, Method::GET, &path, Value::Null).await;
                assert_eq!(status, StatusCode::OK, "{job}");
                if job["state"] == "done" {
                    break job["stores"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|r| r["storeId"] == json!(store))
                        .unwrap()
                        .clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    assert_eq!(preview().await["state"], "unchanged");
    *a.control.stores.lock().unwrap() = vec![StoreReport {
        store_id: store,
        memory_count: 1,
        estimated_bytes: 1,
        unsaved: true,
        last_sequence: 1,
        pending_embeddings: 0,
        total_embeddable: 1,
        full: false,
    }];
    assert!(place.unsaved(store).await.unwrap());
    assert_eq!(preview().await["state"], "ready");
    let mut broken = lease.value.clone();
    broken.address = None;
    leases.put(slot, &broken, lease.cond()).await.unwrap();
    assert!(place.unsaved(store).await.is_err());
    let unable = preview().await;
    assert_eq!(unable["state"], "failed", "{unable}");
    assert_eq!(unable["reason"], "unavailable");
}
