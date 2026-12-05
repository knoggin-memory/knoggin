// SPDX-License-Identifier: AGPL-3.0-only
//! The fleet's isolation tests and the internal link's checks, in one process: two users behind one
//! router, each with a container that runs the real container role. The test holds the internal
//! secret, so it can call the broker with a container's own token, which the real stack does not
//! allow from outside. Checks that need each container on its own address run on Linux only, where
//! each fake container listens on its own `127.0.0.x`; elsewhere they are skipped with a printed
//! reason.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod fleet_support;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use fleet_support::{
    Deployment, RouterHandle, eventually, json, local_user, peer, save, summaries,
};
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use knoggin_core::{StoreId, UserId};
use knoggin_http::ctx::{CredentialKind, CredentialRef, Permissions, RequestContext};
use knoggin_server::broker::api::paths;
use knoggin_server::link::{
    CertPin, Peers, forwarding_client, router_client, write_container_call, write_router_call,
};
use knoggin_server::storage::{Fault, names};
use knoggin_state::record::{Container, LeaseState, ParkReason, Slot};
use serde_json::json;
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(20);

struct Two {
    d: Deployment,
    r: RouterHandle,
    alice: (String, UserId, StoreId, Container),
    bob: (String, UserId, StoreId, Container),
}

async fn two() -> Two {
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    let mut out = Vec::new();
    for sub in ["alice", "bob"] {
        let token = d.token(&r.url, sub);
        assert_eq!(
            save(&r, Some(&token), &format!("{sub}-secret")).await.0,
            201
        );
        let user = d.user_of(sub).await;
        let store = d
            .users()
            .await
            .get(user)
            .await
            .unwrap()
            .unwrap()
            .value
            .personal_store_id;
        let lease = d.lease(user).await;
        assert_eq!(lease.state, LeaseState::Warm);
        let c = d
            .containers()
            .get(lease.container_id.unwrap())
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(c.slot, Some(Slot::User(user)));
        out.push((token, user, store, c));
    }
    let bob = out.pop().unwrap();
    let alice = out.pop().unwrap();
    Two { d, r, alice, bob }
}

/// A broker call as container `c` claims to be, for `user`, from `local`.
async fn broker_call(
    t: &Two,
    c: &Container,
    user: UserId,
    local: Option<IpAddr>,
    method: Method,
    path: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut req = http::Request::builder()
        .method(method)
        .uri(format!("https://127.0.0.1:{}{path}", t.r.internal.port()))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    write_container_call(
        req.headers_mut(),
        &t.d.launch_secret(c.id),
        Slot::User(user),
        c.id,
    );
    let answer = t.d.broker_client(local).request(req).await.unwrap();
    let status = answer.status();
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The local address a container's own calls come from.
fn own_address(c: &Container) -> Option<IpAddr> {
    cfg!(target_os = "linux").then(|| IpAddr::V4(*peer(c).address.ip()))
}

#[tokio::test]
async fn a_users_request_reaches_only_their_own_container_and_stores() {
    let t = two().await;
    let (a, b) = (&t.alice, &t.bob);
    assert_ne!(a.3.id, b.3.id, "one container per user");
    assert_eq!(
        summaries(&t.r, Some(&a.0)).await.1,
        vec!["alice-secret".to_owned()]
    );
    assert_eq!(
        summaries(&t.r, Some(&b.0)).await.1,
        vec!["bob-secret".to_owned()]
    );
    // Naming the other user's store is refused, and wakes nothing.
    let launched = t.d.launcher.handles().len();
    let r =
        t.r.req(reqwest::Method::GET, "/v1/memories")
            .bearer_auth(&a.0)
            .header("knoggin-store", b.2.to_string())
            .send()
            .await
            .unwrap();
    assert_ne!(r.status(), 200);
    assert!(!r.text().await.unwrap().contains("bob-secret"));
    assert_eq!(t.d.launcher.handles().len(), launched);
    // The same requests went to the same containers.
    assert_eq!(t.d.lease(a.1).await.container_id, Some(a.3.id));
    assert_eq!(t.d.lease(b.1).await.container_id, Some(b.3.id));
}

#[tokio::test]
async fn a_container_refuses_a_forwarded_request_for_another_user() {
    let t = two().await;
    let (a, b) = (&t.alice, &t.bob);
    let peers = Arc::new(Peers::default());
    peers.set(a.3.id, peer(&a.3));
    let client = forwarding_client::<Body>(peers).unwrap();
    let ctx = RequestContext {
        request_id: Uuid::now_v7(),
        user_id: b.1,
        store_id: b.2,
        permissions: Permissions::READ_WRITE,
        credential: CredentialRef {
            kind: CredentialKind::Oauth,
            id: Some(b.1.uuid()),
        },
        default_namespace: None,
        client: None,
        create_namespace: false,
    };
    let mut req = http::Request::get(format!(
        "https://{}:{}/v1/memories",
        a.3.id,
        peer(&a.3).address.port()
    ))
    .body(Body::empty())
    .unwrap();
    ctx.write_internal_headers(req.headers_mut()).unwrap();
    write_router_call(req.headers_mut(), &t.d.launch_secret(a.3.id).router_token());
    let answer = client.request(req).await.unwrap();
    assert!(!answer.status().is_success(), "{}", answer.status());
    let text = answer.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&text).contains("alice-secret"));
    // Alice is still served.
    assert_eq!(
        summaries(&t.r, Some(&a.0)).await.1,
        vec!["alice-secret".to_owned()]
    );
}

#[tokio::test]
async fn a_container_holding_bobs_token_cannot_reach_alices_stores() {
    let t = two().await;
    let (a, b) = (&t.alice, &t.bob);
    let from = own_address(&b.3);
    let calls = [
        (Method::POST, paths::open(a.2), json!({"chainOpen": true})),
        (
            Method::POST,
            paths::snapshots(a.2),
            json!({ "sequence": 1, "sizeBytes": 10 }),
        ),
        (
            Method::POST,
            paths::commit(a.2, 1),
            json!({ "memoryCount": 1, "namespaceCount": 1, "sizeBytes": 10 }),
        ),
    ];
    for (m, path, body) in calls {
        let (status, v) = broker_call(&t, &b.3, b.1, from, m, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {v}");
    }
    // Bob's own store answers on the same identity, so the refusal is the owner check.
    let (status, _) = broker_call(
        &t,
        &b.3,
        b.1,
        from,
        Method::POST,
        &paths::open(b.2),
        json!({"chainOpen": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The blob route refuses one of Alice's objects.
    let key = format!("stores/{}/snap/0000000001-0000000001.kgs", a.2);
    let (status, _) = broker_call(
        &t,
        &b.3,
        b.1,
        from,
        Method::GET,
        &format!("{}{key}", paths::BLOB_PREFIX),
        json!(null),
    )
    .await;
    assert!(!status.is_success(), "{status}");
}

#[tokio::test]
async fn a_container_cannot_use_another_containers_identity() {
    let t = two().await;
    let (a, b) = (&t.alice, &t.bob);
    // Alice's user ID with Bob's token.
    let (status, v) = broker_call(
        &t,
        &b.3,
        a.1,
        own_address(&b.3),
        Method::POST,
        &paths::open(a.2),
        json!({"chainOpen": true}),
    )
    .await;
    assert_eq!(
        (status, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("lease_lost"))
    );
    // Bob's whole valid identity from another address.
    if cfg!(target_os = "linux") {
        let other: IpAddr = "127.0.0.250".parse().unwrap();
        let (status, v) = broker_call(
            &t,
            &b.3,
            b.1,
            Some(other),
            Method::POST,
            &paths::open(b.2),
            json!({"chainOpen": true}),
        )
        .await;
        assert_eq!(
            (status, v["error"]["code"].as_str()),
            (StatusCode::CONFLICT, Some("lease_lost"))
        );
    } else {
        println!("skipped: the address check needs a container on its own 127.0.0.x (Linux)");
    }
}

/// A broker call of container `c` for `user`, sent by `client` to the router's internal
/// listener at its IP address, as a pod sends it.
async fn internal_call(
    client: &knoggin_server::link::RouterClient<Body>,
    r: &RouterHandle,
    d: &Deployment,
    c: &Container,
    user: UserId,
    path: &str,
    body: serde_json::Value,
) -> Result<(StatusCode, serde_json::Value), String> {
    let mut req = http::Request::post(format!("https://127.0.0.1:{}{path}", r.internal.port()))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    write_container_call(
        req.headers_mut(),
        &d.launch_secret(c.id),
        Slot::User(user),
        c.id,
    );
    let answer = client.request(req).await.map_err(|e| e.to_string())?;
    let status = answer.status();
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
}

#[tokio::test]
async fn the_relay_without_one_host_links_through_the_router_and_filters_no_address_range() {
    let d = Deployment::new(false).await;
    // A range that holds none of this test's addresses: one host would admit no container.
    let net: knoggin_server::settings::Cidr = "10.201.0.0/16".parse().unwrap();
    let r = d
        .router_with("0.1.0", |t| {
            *t.one_host = false;
            *t.relay = true;
            t.settings.containers.user_net_cidr = net;
            t.settings.containers.pool_target = 1;
        })
        .await
        .unwrap();
    let (user, store) = local_user(&d).await;
    // The container reached the broker by the router's IP address, with the pin.
    assert_eq!(save(&r, None, "relayed").await.0, 201);
    let lease = d.lease(user).await;
    let c = d
        .containers()
        .get(lease.container_id.unwrap())
        .await
        .unwrap()
        .unwrap()
        .value;
    let from = cfg!(target_os = "linux").then(|| IpAddr::V4(*peer(&c).address.ip()));
    let upload = json!({ "sequence": 1, "sizeBytes": 10 });
    let (status, link) = internal_call(
        &d.broker_client(from),
        &r,
        &d,
        &c,
        user,
        &paths::snapshots(store),
        upload.clone(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{link}");
    // A path of the blob route: the container sends the bytes to the router, not the bucket.
    let url = link["url"].as_str().unwrap();
    assert!(url.starts_with(paths::BLOB_PREFIX), "{url}");
    // Another certificate pin reaches nothing at that address.
    let other = router_client::<Body>(CertPin::of(b"another certificate"), from).unwrap();
    let e = internal_call(
        &other,
        &r,
        &d,
        &c,
        user,
        &paths::snapshots(store),
        upload.clone(),
    )
    .await;
    assert!(e.is_err(), "{e:?}");
    // The same range on one host closes the connection of an address outside it.
    let one_host = d
        .router_with("0.1.0", |t| t.settings.containers.user_net_cidr = net)
        .await
        .unwrap();
    let e = internal_call(
        &d.broker_client(from),
        &one_host,
        &d,
        &c,
        user,
        &paths::snapshots(store),
        upload,
    )
    .await;
    assert!(e.is_err(), "{e:?}");
}

#[tokio::test]
async fn a_replaced_container_gets_lease_lost() {
    let t = two().await;
    let b = &t.bob;
    let fleet =
        t.d.fleet("9.0.0", true, &format!("https://{}", t.r.internal))
            .await;
    assert!(fleet.park(b.3.id, peer(&b.3), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async {
            t.d.lease(b.1).await.state == LeaseState::Parked
        })
        .await
    );
    // Bob's next request claims a new container; the old identity is refused.
    assert_eq!(
        summaries(&t.r, Some(&b.0)).await.1,
        vec!["bob-secret".to_owned()]
    );
    assert_ne!(t.d.lease(b.1).await.container_id, Some(b.3.id));
    let (status, v) = broker_call(
        &t,
        &b.3,
        b.1,
        own_address(&b.3),
        Method::POST,
        &paths::open(b.2),
        json!({"chainOpen": true}),
    )
    .await;
    assert_eq!(
        (status, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("lease_lost"))
    );
}

#[tokio::test]
async fn a_container_that_floods_the_internal_listener_is_cut_off_while_others_are_served() {
    if !cfg!(target_os = "linux") {
        println!("skipped: the flood needs a peer address of its own (Linux)");
        return;
    }
    let t = two().await;
    let (a, b) = (&t.alice, &t.bob);
    let flood: IpAddr = "127.0.0.251".parse().unwrap();
    for _ in 0..5 {
        let mut req = http::Request::post(format!(
            "https://127.0.0.1:{}{}",
            t.r.internal.port(),
            paths::open(b.2)
        ))
        .body(Body::from("{}"))
        .unwrap();
        // A token of another container: a failed check.
        write_container_call(
            req.headers_mut(),
            &t.d.launch_secret(a.3.id),
            Slot::User(b.1),
            b.3.id,
        );
        let _ = t.d.broker_client(Some(flood)).request(req).await;
    }
    let mut req = http::Request::post(format!(
        "https://127.0.0.1:{}{}",
        t.r.internal.port(),
        paths::open(b.2)
    ))
    .body(Body::from("{}"))
    .unwrap();
    write_container_call(
        req.headers_mut(),
        &t.d.launch_secret(b.3.id),
        Slot::User(b.1),
        b.3.id,
    );
    assert!(
        t.d.broker_client(Some(flood)).request(req).await.is_err(),
        "the address is refused"
    );
    // Alice's container still saves through the broker.
    let fleet =
        t.d.fleet("9.0.0", true, &format!("https://{}", t.r.internal))
            .await;
    assert!(fleet.park(a.3.id, peer(&a.3), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async {
            t.d.lease(a.1).await.state == LeaseState::Parked
        })
        .await
    );
    assert_eq!(
        summaries(&t.r, Some(&a.0)).await.1,
        vec!["alice-secret".to_owned()]
    );
}

#[tokio::test]
async fn a_container_launched_at_an_ended_containers_address_is_served_at_once() {
    let t = two().await;
    let a = &t.alice;
    let address = peer(&a.3).address;
    // Alice's container ends; her lease still names its address.
    t.d.launcher
        .kill(&t.d.launcher.handle_of(a.3.id).unwrap(), false);
    assert_eq!(t.d.lease(a.1).await.state, LeaseState::Warm);
    if cfg!(target_os = "linux") {
        // Bad tokens from that address would refuse it for a minute.
        for _ in 0..5 {
            let _ = broker_call(
                &t,
                &a.3,
                a.1,
                Some(IpAddr::V4(*address.ip())),
                Method::POST,
                &paths::open(a.2),
                json!({"chainOpen": true}),
            )
            .await;
        }
    }
    // A new user's container is launched at that very address.
    *t.d.launcher.fixed_address.lock().unwrap() = Some(address);
    let erin = t.d.token(&t.r.url, "erin");
    assert_eq!(save(&t.r, Some(&erin), "erin-note").await.0, 201);
    *t.d.launcher.fixed_address.lock().unwrap() = None;
    let e = t.d.user_of("erin").await;
    let c =
        t.d.containers()
            .get(t.d.lease(e).await.container_id.unwrap())
            .await
            .unwrap()
            .unwrap()
            .value;
    assert_eq!(peer(&c).address, address);
    // The older lease was ended in the same step, and the old token from that address is
    // refused.
    assert_eq!(t.d.lease(a.1).await.state, LeaseState::Parked);
    let (status, v) = broker_call(
        &t,
        &a.3,
        a.1,
        own_address(&c),
        Method::POST,
        &paths::open(a.2),
        json!({"chainOpen": true}),
    )
    .await;
    assert_eq!(
        (status, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("lease_lost"))
    );
    // Erin's container saves through the broker at once.
    let fleet =
        t.d.fleet("9.0.0", true, &format!("https://{}", t.r.internal))
            .await;
    assert!(fleet.park(c.id, peer(&c), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async {
            t.d.lease(e).await.state == LeaseState::Parked
        })
        .await
    );
    assert_eq!(
        summaries(&t.r, Some(&erin)).await.1,
        vec!["erin-note".to_owned()]
    );
}

/// A request through the router with an API key of an app, or none (the personal store
/// of the one user of a deployment with sign-in off).
fn as_store(
    r: &RouterHandle,
    key: Option<&str>,
    method: reqwest::Method,
    path: &str,
) -> reqwest::RequestBuilder {
    let b = r.req(method, path);
    match key {
        Some(k) => b.bearer_auth(k),
        None => b,
    }
}

/// One MCP tool call of the current revision as client `client`; returns the tool's JSON.
async fn mcp(
    r: &RouterHandle,
    key: Option<&str>,
    client: &str,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": tool, "arguments": args, "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": client, "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {} } } });
    let (status, v) = json(
        as_store(r, key, reqwest::Method::POST, "/mcp")
            .header("mcp-method", "tools/call")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-name", tool)
            .json(&body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(v["result"]["isError"].is_null(), "{tool}: {v}");
    serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Stores kept apart within one container, which holds every store of its user: an
/// `Idempotency-Key` is kept per store, app X's read models show nothing of the personal
/// store or of app Y, and X's event stream carries none of their events.
#[tokio::test]
async fn one_container_keeps_a_users_stores_apart() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let mut keys = Vec::new();
    for name in ["X", "Y"] {
        let (status, app) = json(
            r.req(reqwest::Method::POST, "/v1/stores")
                .json(&json!({ "name": name }))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 201, "{app}");
        let (status, key) = json(
            r.req(
                reqwest::Method::POST,
                &format!("/v1/stores/{}/keys", app["id"].as_str().unwrap()),
            )
            .json(&json!({ "name": name, "permissions": ["memory:read", "memory:write"] }))
            .send()
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, 201, "{key}");
        keys.push(key["secret"].as_str().unwrap().to_owned());
    }
    let (x, y) = (keys[0].as_str(), keys[1].as_str());

    // The same key and body to X twice (a replay), then to Y (a run of its own).
    let keyed = |key: &str| {
        as_store(&r, Some(key), reqwest::Method::POST, "/v1/memories")
            .header("idempotency-key", "k-shared")
            .json(&json!({ "summary": "same body" }))
            .send()
    };
    let first = keyed(x).await.unwrap();
    assert_eq!(first.status(), 201);
    assert!(first.headers().get("idempotent-replayed").is_none());
    let first = json(first).await.1;
    let again = keyed(x).await.unwrap();
    assert_eq!(again.headers()["idempotent-replayed"], "true");
    assert_eq!(json(again).await.1["id"], first["id"]);
    let other = keyed(y).await.unwrap();
    assert_eq!(other.status(), 201);
    assert!(
        other.headers().get("idempotent-replayed").is_none(),
        "Y answered from X's record"
    );
    assert_ne!(json(other).await.1["id"], first["id"]);

    // Distinct data and client names in each store, all in the one container.
    for (key, mark) in [(Some(x), "mkrx"), (None, "mkrpersonal"), (Some(y), "mkry")] {
        let client = format!("{mark}agent");
        mcp(
            &r,
            key,
            &client,
            "store_memory",
            json!({ "summary": format!("{mark}note"), "tags": [format!("{mark}tag")] }),
        )
        .await;
        mcp(
            &r,
            key,
            &client,
            "recall_memories",
            json!({ "query": format!("{mark}note") }),
        )
        .await;
    }
    let launched: Vec<_> = d
        .records()
        .await
        .into_iter()
        .filter(|c| c.slot.is_some())
        .collect();
    assert_eq!(launched.len(), 1, "one container holds the three stores");
    for path in [
        "/v1/ui/system",
        "/v1/ui/activity",
        "/v1/ui/facets",
        "/v1/ui/health",
    ] {
        let answer = as_store(&r, Some(x), reqwest::Method::GET, path)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200, "{path}");
        let text = answer.text().await.unwrap();
        assert!(
            text.contains("mkrxnote") || text.contains("mkrxagent") || path == "/v1/ui/system",
            "{path}: {text}"
        );
        for other in ["mkrpersonal", "mkry"] {
            assert!(
                !text.contains(other),
                "{path} with X's key shows {other}: {text}"
            );
        }
    }
    let (_, s) = json(
        as_store(&r, Some(x), reqwest::Method::GET, "/v1/ui/system")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let clients: Vec<&str> = s["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(clients, ["mkrxagent"], "{s}");
    let (_, h) = json(
        as_store(&r, Some(x), reqwest::Method::GET, "/v1/ui/health")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        h["overview"]["totalMemories"], 2,
        "the replayed save and the MCP one: {h}"
    );

    // X's event stream: a save, a recall and a forget in the personal store and in Y put
    // nothing on it; X's own next save comes first.
    let mut stream = as_store(&r, Some(x), reqwest::Method::GET, "/v1/ui/events")
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let mut foreign = Vec::new();
    for key in [None, Some(y)] {
        let (status, saved) = json(
            as_store(&r, key, reqwest::Method::POST, "/v1/memories")
                .json(&json!({ "summary": "mkrforeign" }))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 201, "{saved}");
        let id = saved["id"].as_str().unwrap().to_owned();
        let (status, _) = json(
            as_store(&r, key, reqwest::Method::POST, "/v1/recall")
                .json(&json!({ "query": "mkrforeign" }))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        let (status, _) = json(
            as_store(
                &r,
                key,
                reqwest::Method::DELETE,
                &format!("/v1/memories/{id}"),
            )
            .send()
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        foreign.push(id);
    }
    let (status, mine) = json(
        as_store(&r, Some(x), reqwest::Method::POST, "/v1/memories")
            .json(&json!({ "summary": "mine" }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201);
    let mut seen = String::new();
    let mine = format!("\"id\":\"{}\"", mine["id"].as_str().unwrap());
    // Everything up to X's own event, then whatever follows within half a second.
    while !seen.contains(&mine) {
        let chunk = tokio::time::timeout(LIMIT, stream.chunk())
            .await
            .unwrap()
            .unwrap()
            .expect("the stream ended");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    while let Ok(Ok(Some(chunk))) =
        tokio::time::timeout(Duration::from_millis(500), stream.chunk()).await
    {
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    let first_event = seen.split("\n\n").find(|b| b.contains("event: ")).unwrap();
    assert!(
        first_event.contains("event: store") && first_event.contains(&mine),
        "{seen}"
    );
    for id in &foreign {
        assert!(!seen.contains(id.as_str()), "{seen}");
    }
    assert!(
        !seen.contains("event: recall") && !seen.contains("event: forget"),
        "{seen}"
    );
}

/// An app that becomes isolated moves to a container of its own while it is written to:
/// the record changes first, the user's container is asked to park and saves what it
/// holds, and the app's own container opens it after that. Every write answered as saved,
/// before and during the move, is there afterwards.
#[tokio::test]
async fn turning_isolation_on_loses_no_write() {
    moving_loses_no_write(|s| s.isolated = true).await;
}

/// The same move for an app whose owner shares it.
#[tokio::test]
async fn turning_sharing_on_moves_the_store_without_losing_writes() {
    moving_loses_no_write(|s| s.shared = true).await;
}

/// Writes to an app before and while `change` moves it to a container of its own.
async fn moving_loses_no_write(change: fn(&mut knoggin_state::record::StoreRecord)) {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    let (status, app) = json(
        r.req(reqwest::Method::POST, "/v1/stores")
            .json(&json!({ "name": "moving" }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{app}");
    let app_id = StoreId::from_uuid(app["id"].as_str().unwrap().parse().unwrap());
    let (status, key) = json(
        r.req(reqwest::Method::POST, &format!("/v1/stores/{app_id}/keys"))
            .json(&json!({ "name": "k", "permissions": ["memory:read", "memory:write"] }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{key}");
    let key = key["secret"].as_str().unwrap().to_owned();
    let mut written = Vec::new();
    for i in 0..3 {
        let text = format!("before{i}");
        assert_eq!(save(&r, Some(&key), &text).await.0, 201);
        written.push(text);
    }
    assert_eq!(save(&r, None, "personalnote").await.0, 201);
    let first = d.lease(user).await;
    assert_eq!(first.state, LeaseState::Warm);

    // The change, through the state layer.
    d.stores()
        .await
        .update(user, app_id, |s| {
            change(s);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    // The first write after the change waits for the user's container to park: the
    // client is told to try again in 2 seconds.
    let waiting = r
        .req(reqwest::Method::POST, "/v1/memories")
        .bearer_auth(&key)
        .json(&json!({ "summary": "refused" }))
        .send()
        .await
        .unwrap();
    assert_eq!(waiting.status(), 503);
    assert_eq!(waiting.headers()["retry-after"], "2");
    assert_eq!(json(waiting).await.1["error"]["code"], "unavailable");
    // Writes go on through the move; one that is refused for the wait is sent again.
    for i in 0..3 {
        let text = format!("during{i}");
        let saved = eventually(LIMIT, || async {
            let (status, _) = save(&r, Some(&key), &text).await;
            assert!(status == 201 || status == 503, "{status}");
            status == 201
        })
        .await;
        assert!(saved, "{text} was not saved");
        written.push(text);
    }
    let (status, mut found) = summaries(&r, Some(&key)).await;
    assert_eq!(status, 200);
    found.sort();
    written.sort();
    assert_eq!(found, written, "every write is in the app");
    // The app is served by its own container now, charged to its owner; the user's
    // own container saved and parked, and their personal store is intact.
    let own = d.lease_of(Slot::Store(app_id)).await;
    assert_eq!(own.state, LeaseState::Warm);
    let record = d
        .records()
        .await
        .into_iter()
        .find(|c| Some(c.id) == own.container_id)
        .unwrap();
    assert_eq!(
        (record.slot, record.charged_to),
        (Some(Slot::Store(app_id)), Some(user))
    );
    assert_ne!(own.container_id, first.container_id);
    assert_eq!(
        summaries(&r, None).await,
        (200, vec!["personalnote".to_owned()])
    );
}

/// Makes an app through the router and a read-write key on it: the app's view and the key.
async fn app_with_key(r: &RouterHandle, body: serde_json::Value) -> (serde_json::Value, String) {
    let (status, app) = json(
        r.req(reqwest::Method::POST, "/v1/stores")
            .json(&body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{app}");
    let id = app["id"].as_str().unwrap();
    let (status, key) = json(
        r.req(reqwest::Method::POST, &format!("/v1/stores/{id}/keys"))
            .json(&json!({ "name": "k", "permissions": ["memory:read", "memory:write"] }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{key}");
    (app, key["secret"].as_str().unwrap().to_owned())
}

/// An app made isolated through the API is served by a container of its own, charged to
/// its owner. One turned isolated later through the API moves to a container of its own
/// too, with every write it was given.
#[tokio::test]
async fn apps_isolated_through_the_api_get_containers_of_their_own() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    let (x, x_key) = app_with_key(&r, json!({ "name": "own", "isolated": true })).await;
    assert_eq!(x["isolated"], true);
    let x_id = StoreId::from_uuid(x["id"].as_str().unwrap().parse().unwrap());
    assert_eq!(save(&r, Some(&x_key), "in x").await.0, 201);
    assert_eq!(save(&r, None, "personalnote").await.0, 201);
    let own = d.lease_of(Slot::Store(x_id)).await;
    let mine = d.lease(user).await;
    assert_eq!(
        (own.state, mine.state),
        (LeaseState::Warm, LeaseState::Warm)
    );
    assert_ne!(own.container_id, mine.container_id);
    let record = d
        .records()
        .await
        .into_iter()
        .find(|c| Some(c.id) == own.container_id)
        .unwrap();
    assert_eq!(
        (record.slot, record.charged_to),
        (Some(Slot::Store(x_id)), Some(user))
    );

    let (later, later_key) = app_with_key(&r, json!({ "name": "later" })).await;
    assert_eq!(later["isolated"], false);
    let later_id = StoreId::from_uuid(later["id"].as_str().unwrap().parse().unwrap());
    assert_eq!(save(&r, Some(&later_key), "before").await.0, 201);
    let (status, changed) = json(
        r.req(reqwest::Method::PATCH, &format!("/v1/stores/{later_id}"))
            .json(&json!({ "isolated": true }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (status, &changed["isolated"]),
        (200, &json!(true)),
        "{changed}"
    );
    let saved = eventually(LIMIT, || async {
        let (status, _) = save(&r, Some(&later_key), "during").await;
        assert!(status == 201 || status == 503, "{status}");
        status == 201
    })
    .await;
    assert!(saved, "the write after the change was not saved");
    let (status, mut found) = summaries(&r, Some(&later_key)).await;
    assert_eq!(status, 200);
    found.sort();
    assert_eq!(found, ["before", "during"]);
    let moved = d.lease_of(Slot::Store(later_id)).await;
    assert_eq!(moved.state, LeaseState::Warm);
    assert_ne!(moved.container_id, own.container_id);
    assert_ne!(moved.container_id, mine.container_id);
    assert_eq!(
        summaries(&r, Some(&x_key)).await,
        (200, vec!["in x".to_owned()])
    );
}

/// Restoring one app of the user's own container through the store call: `close` saves
/// and closes that store alone, `open` loads its restore in the same container, and the
/// user's personal store stays open in that container throughout, with what was written
/// to it: nothing parks, and no other container is claimed.
#[tokio::test]
async fn restoring_one_app_never_pauses_the_users_personal_store() {
    use knoggin_server::link::api::{StoreCallState, StoreVerb};
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, personal) = local_user(&d).await;
    let (x, x_key) = app_with_key(&r, json!({ "name": "x" })).await;
    let x_id = StoreId::from_uuid(x["id"].as_str().unwrap().parse().unwrap());
    let slot = Slot::User(user);
    let router_url = format!("https://127.0.0.1:{}", r.internal.port());
    let fleet = d.fleet("0.1.0", true, &router_url).await;
    assert_eq!(save(&r, Some(&x_key), "x before").await.0, 201);
    assert_eq!(save(&r, None, "personal note").await.0, 201);
    let held = d.lease(user).await;
    assert_eq!(held.state, LeaseState::Warm);
    // `close` saves the app and closes it; the snapshot it committed is its newest.
    let closed = fleet
        .store_call(slot, user, x_id, StoreVerb::Close)
        .await
        .unwrap();
    assert_eq!(closed.state, StoreCallState::Closed);
    let target = closed.committed.unwrap();
    let stores = d.stores().await;
    let newest = |id: StoreId| {
        let stores = stores.clone();
        async move { stores.get(id).await.unwrap().unwrap().value.newest }
    };
    let target = knoggin_state::record::Newest {
        generation: target.generation,
        sequence: target.sequence,
    };
    assert_eq!(newest(x_id).await, Some(target));
    // A later write reopens the app; then a restore of the earlier snapshot is asked, as
    // the restore route writes it, and the app is closed and opened through the store call.
    assert_eq!(save(&r, Some(&x_key), "x after").await.0, 201);
    let now = (d.clock)();
    stores
        .update(user, x_id, |rec| {
            rec.ask_restore(target, false, false, now).unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(save(&r, None, "personal while x closes").await.0, 201);
    let closed = fleet
        .store_call(slot, user, x_id, StoreVerb::Close)
        .await
        .unwrap();
    assert_eq!(closed.state, StoreCallState::Closed);
    // Only the app closed: the personal store is still open in the container.
    let container = d
        .records()
        .await
        .into_iter()
        .find(|c| Some(c.id) == held.container_id)
        .unwrap();
    let status = fleet
        .status(container.id, peer(&container), None, LIMIT)
        .await
        .unwrap();
    let open: Vec<StoreId> = status.stores.iter().map(|s| s.store_id).collect();
    assert_eq!(open, [personal]);
    let opened = fleet
        .store_call(slot, user, x_id, StoreVerb::Open)
        .await
        .unwrap();
    assert_eq!(opened.state, StoreCallState::Open);
    let done = eventually(LIMIT, || async {
        let rec = stores.get(x_id).await.unwrap().unwrap().value;
        rec.restore.is_none() && rec.newest > Some(target)
    })
    .await;
    assert!(done, "the restore was committed");
    assert_eq!(
        summaries(&r, Some(&x_key)).await,
        (200, vec!["x before".to_owned()])
    );
    // The same container, the same generation, no park asked for or done.
    let after = d.lease(user).await;
    assert_eq!(
        (after.state, after.container_id, after.generation),
        (LeaseState::Warm, held.container_id, held.generation)
    );
    assert_eq!(after.park_requested(), None);
    let mut notes = summaries(&r, None).await.1;
    notes.sort();
    assert_eq!(notes, ["personal note", "personal while x closes"]);
    let claimed: Vec<_> = d
        .records()
        .await
        .into_iter()
        .filter(|c| c.slot.is_some())
        .collect();
    assert_eq!(claimed.len(), 1, "one container all along");
}

/// The store call names one store, and a container takes it only for its own slot: an
/// isolated app's container refuses a call for the owner's personal store, and the
/// broker refuses to open the isolated app in the owner's own container. Neither
/// container opens the other's store.
#[tokio::test]
async fn a_store_call_for_a_store_of_another_slot_opens_nothing() {
    use knoggin_server::lease::StoreCallFailed;
    use knoggin_server::link::api::StoreVerb;
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, personal) = local_user(&d).await;
    let (x, x_key) = app_with_key(&r, json!({ "name": "own", "isolated": true })).await;
    let x_id = StoreId::from_uuid(x["id"].as_str().unwrap().parse().unwrap());
    assert_eq!(save(&r, Some(&x_key), "in x").await.0, 201);
    assert_eq!(save(&r, None, "personal note").await.0, 201);
    let router_url = format!("https://127.0.0.1:{}", r.internal.port());
    let fleet = d.fleet("0.1.0", true, &router_url).await;
    for (slot, store) in [(Slot::Store(x_id), personal), (Slot::User(user), x_id)] {
        for verb in [StoreVerb::Open, StoreVerb::Compact] {
            let called = fleet.store_call(slot, user, store, verb).await;
            assert!(
                matches!(called, Err(StoreCallFailed::Refused(_))),
                "{slot} {verb:?}: {called:?}"
            );
        }
    }
    for (slot, own) in [(Slot::Store(x_id), x_id), (Slot::User(user), personal)] {
        let lease = d.lease_of(slot).await;
        assert_eq!(lease.state, LeaseState::Warm);
        let container = d
            .records()
            .await
            .into_iter()
            .find(|c| Some(c.id) == lease.container_id)
            .unwrap();
        let status = fleet
            .status(container.id, peer(&container), None, LIMIT)
            .await
            .unwrap();
        let open: Vec<StoreId> = status.stores.iter().map(|s| s.store_id).collect();
        assert_eq!(open, [own], "{slot}");
    }
}

#[tokio::test]
async fn a_shared_apps_full_copy_job_never_runs_in_a_users_container() {
    use knoggin_core::snapshot::HOUR_MS;
    use knoggin_server::link::api::StoreVerb;
    use knoggin_server::reconcile::Reconciler;
    use knoggin_state::{StateError, testing::TestClock};

    let time = TestClock::new();
    time.advance(knoggin_state::system_clock()() - time.now());
    let d = Deployment::with_clock(false, "0.1.0", time.clock()).await;
    let r = d.router("0.1.0").await;
    let (owner, personal) = local_user(&d).await;
    let (app, key) = app_with_key(&r, json!({"name": "shared"})).await;
    let shared = StoreId::from_uuid(app["id"].as_str().unwrap().parse().unwrap());
    let stores = d.stores().await;
    stores
        .update(owner, shared, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(save(&r, None, "personal only").await.0, 201);
    let personal_container = d.lease(owner).await.container_id.unwrap();
    let memories: Vec<_> = (0..18)
        .map(|i| {
            json!({
                "summary": format!("shared memory {i}"), "fullText": "x".repeat(50_000),
            })
        })
        .collect();
    let (status, body) = json(
        r.req(reqwest::Method::POST, "/v1/memories/batch")
            .bearer_auth(&key)
            .json(&json!({"memories": memories}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stored"], 18);
    let (status, marker) = save(&r, Some(&key), "a forgotten app marker").await;
    assert_eq!(status, 201);
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    let slot = Slot::Store(shared);
    fleet_support::settle_embeddings(&d, &fleet, slot, shared).await;
    fleet
        .store_call(slot, owner, shared, StoreVerb::Save)
        .await
        .unwrap();
    let id = marker["id"].as_str().unwrap();
    assert_eq!(
        r.req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let before = stores.get(shared).await.unwrap().unwrap().value;
    let change = before.newest.unwrap();
    assert!(before.rebase.is_some());
    assert_eq!(before.pending_purges[0].due_ms, None);
    assert_eq!(before.chain.unwrap().change_files, 1);
    let crashed = d.lease_of(slot).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(crashed).unwrap(), false);

    let mut reconcile = Reconciler::default();
    fleet.pass(&mut reconcile).await.unwrap();
    assert_eq!(
        stores.get(shared).await.unwrap().unwrap().value.newest,
        Some(change)
    );
    time.advance(HOUR_MS + 1);
    fleet.pass(&mut reconcile).await.unwrap();
    let record = stores.get(shared).await.unwrap().unwrap().value;
    assert_eq!(record.rebase, None, "{record:?}");
    assert_eq!(record.chain.unwrap().change_files, 0);
    assert!(record.newest > Some(change));
    assert!(record.pending_purges[0].due_ms.unwrap() > time.now() + 24 * HOUR_MS);
    let shared_lease = d.lease_of(slot).await;
    assert_ne!(shared_lease.container_id, Some(crashed));
    assert_ne!(shared_lease.container_id, Some(personal_container));
    assert_eq!(record.holder.unwrap().slot, slot);
    assert_eq!(d.lease(owner).await.container_id, Some(personal_container));
    let personal_record = d
        .containers()
        .get(personal_container)
        .await
        .unwrap()
        .unwrap()
        .value;
    let status = fleet
        .status(personal_container, peer(&personal_record), None, LIMIT)
        .await
        .unwrap();
    assert_eq!(
        status.stores.iter().map(|s| s.store_id).collect::<Vec<_>>(),
        [personal]
    );
}

#[tokio::test]
async fn an_hourly_job_opens_a_cold_app_in_its_warm_owner_slot() {
    use knoggin_core::snapshot::HOUR_MS;
    use knoggin_server::link::api::StoreVerb;
    use knoggin_server::reconcile::Reconciler;
    use knoggin_state::testing::TestClock;

    let time = TestClock::new();
    time.advance(knoggin_state::system_clock()() - time.now());
    let d = Deployment::with_clock(false, "0.1.0", time.clock()).await;
    let r = d.router("0.1.0").await;
    let (owner, personal) = local_user(&d).await;
    let (app, key) = app_with_key(&r, json!({"name": "shared"})).await;
    let shared = StoreId::from_uuid(app["id"].as_str().unwrap().parse().unwrap());
    let stores = d.stores().await;
    let memories: Vec<_> = (0..18)
        .map(|i| {
            json!({
                "summary": format!("app memory {i}"), "fullText": "x".repeat(50_000),
            })
        })
        .collect();
    let (status, body) = json(
        r.req(reqwest::Method::POST, "/v1/memories/batch")
            .bearer_auth(&key)
            .json(&json!({"memories": memories}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stored"], 18);
    let (status, marker) = save(&r, Some(&key), "a forgotten app marker").await;
    assert_eq!(status, 201);
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    let slot = Slot::User(owner);
    fleet_support::settle_embeddings(&d, &fleet, slot, shared).await;
    fleet
        .store_call(slot, owner, shared, StoreVerb::Save)
        .await
        .unwrap();
    let id = marker["id"].as_str().unwrap();
    assert_eq!(
        r.req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let before = stores.get(shared).await.unwrap().unwrap().value;
    let change = before.newest.unwrap();
    assert!(before.rebase.is_some());
    assert_eq!(before.pending_purges[0].due_ms, None);
    assert_eq!(before.chain.unwrap().change_files, 1);
    let crashed = d.lease_of(slot).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(crashed).unwrap(), false);

    let mut reconcile = Reconciler::default();
    fleet.pass(&mut reconcile).await.unwrap();
    assert_eq!(
        stores.get(shared).await.unwrap().unwrap().value.newest,
        Some(change)
    );
    assert_eq!(save(&r, None, "warm sibling").await.0, 201);
    let reclaimed = d.lease(owner).await.container_id.unwrap();
    assert_ne!(reclaimed, crashed);
    let container = d.containers().get(reclaimed).await.unwrap().unwrap().value;
    let opened = || async {
        let status = fleet
            .status(reclaimed, peer(&container), None, LIMIT)
            .await
            .unwrap();
        status.stores.iter().map(|s| s.store_id).collect::<Vec<_>>()
    };
    assert_eq!(opened().await, [personal]);
    time.advance(HOUR_MS + 1);
    let (moving, _) = app_with_key(&r, json!({"name": "moving"})).await;
    let moving = StoreId::from_uuid(moving["id"].as_str().unwrap().parse().unwrap());
    let users = d.users().await;
    let successor = UserId::from_uuid(Uuid::now_v7());
    let (successor, _) = users
        .create(
            knoggin_state::NewUser {
                id: successor,
                issuer: "test".into(),
                subject: knoggin_core::Sensitive::new("successor".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            knoggin_state::NewStore {
                id: StoreId::from_uuid(Uuid::now_v7()),
                name: knoggin_core::Sensitive::new("personal".into()),
            },
            time.now(),
        )
        .await
        .unwrap();
    let (_, moving) = stores
        .update(owner, moving, |r| {
            r.shared = true;
            r.note_forget(
                knoggin_state::record::Newest {
                    generation: 1,
                    sequence: 2,
                },
                1,
                time.now() - 16 * 60_000,
                false,
            );
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let keys = knoggin_state::Meta::new(d.db.clone())
        .field_keys(&*d.keys)
        .await
        .unwrap();
    let members = knoggin_state::Members::new(d.db.clone(), Arc::new(keys));
    use knoggin_state::record::{AppAction, AppEvent, Member, MemberRole};
    let event = |action| AppEvent {
        id: Uuid::now_v7(),
        at_ms: time.now(),
        actor: Some(owner),
        actor_key: None,
        as_server_admin: false,
        action,
        subject: Some(successor.value.id),
        detail: None,
    };
    members
        .add(
            &Member {
                store_id: moving.value.id,
                user_id: successor.value.id,
                role: MemberRole::Admin,
                joined_ms: time.now(),
                role_since_ms: time.now(),
                added_by: Some(owner),
            },
            &event(AppAction::MemberAdded),
        )
        .await
        .unwrap();
    let member = members
        .get(moving.value.id, successor.value.id)
        .await
        .unwrap()
        .unwrap();
    let moving = stores.get(moving.value.id).await.unwrap().unwrap();
    let owner_row = users.get(owner).await.unwrap().unwrap();
    let (listed, resume) = d.flaky.pause_after_query(format!("user-stores#{owner}"));
    let transfer = async {
        tokio::time::timeout(LIMIT, listed).await.unwrap().unwrap();
        stores
            .transfer(
                &moving,
                &owner_row,
                &member,
                &successor,
                5,
                moving.value.name.clone(),
                None,
                false,
                &event(AppAction::OwnerChanged),
            )
            .await
            .unwrap();
        resume.send(()).unwrap();
    };
    let (pass, ()) = tokio::join!(fleet.pass(&mut reconcile), transfer);
    pass.unwrap();
    let moved = stores.get(moving.value.id).await.unwrap().unwrap().value;
    assert_eq!(moved.user_id, successor.value.id);
    let cleanup = stores.snapshot_cleanup(&moved).await.unwrap();
    assert_eq!(cleanup.notice(&moved).unwrap().alerted_ms, Some(time.now()));

    let record = stores.get(shared).await.unwrap().unwrap().value;
    assert_eq!(record.rebase, None, "{record:?}");
    assert_eq!(record.chain.unwrap().change_files, 0);
    assert!(record.newest > Some(change));
    assert!(record.pending_purges[0].due_ms.unwrap() > time.now() + 24 * HOUR_MS);
    assert_eq!(d.lease(owner).await.container_id, Some(reclaimed));
    assert_eq!(
        record.holder.unwrap().generation,
        d.lease(owner).await.generation
    );
    let new_open = opened().await;
    assert_eq!(new_open.len(), 2);
    assert!(new_open.contains(&personal) && new_open.contains(&shared));
}

/// The snapshot routes on a server: Snapshot now saves the open store through the store
/// call and marks the newest snapshot, a restore through the route closes the store and
/// opens it again (the open claims as a system job and loads the snapshot), the store
/// status carries the restore, and its undo brings the later writes back.
#[tokio::test]
async fn a_restore_through_the_route_closes_and_opens_the_store_and_is_undone() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (_, personal) = local_user(&d).await;
    assert_eq!(save(&r, None, "before").await.0, 201);
    let (status, snap) = json(
        r.req(reqwest::Method::POST, "/v1/snapshots")
            .json(&json!({ "name": "Before the change" }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{snap}");
    assert_eq!(snap["kind"], "manual");
    assert_eq!(snap["name"], "Before the change");
    let target = snap["id"].as_str().unwrap().to_owned();
    assert_eq!(save(&r, None, "after").await.0, 201);
    let store_status = || async {
        json(
            r.req(
                reqwest::Method::GET,
                &format!("/v1/stores/{personal}/status"),
            )
            .send()
            .await
            .unwrap(),
        )
        .await
    };
    let (_, status) = store_status().await;
    assert_eq!(
        status.get("restore"),
        Some(&serde_json::Value::Null),
        "{status}"
    );
    let (status, asked) = json(
        r.req(
            reqwest::Method::POST,
            &format!("/v1/stores/{personal}/restore"),
        )
        .json(&json!({ "snapshot": target }))
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(status, 202, "{asked}");
    let last = || async {
        json(
            r.req(reqwest::Method::GET, "/v1/restore")
                .send()
                .await
                .unwrap(),
        )
        .await
        .1
    };
    let done = || async { last().await["state"] == "done" };
    assert!(eventually(LIMIT, done).await, "{}", last().await);
    assert_eq!(summaries(&r, None).await, (200, vec!["before".to_owned()]));
    let (_, status) = store_status().await;
    assert_eq!(status["restore"]["id"], asked["id"], "{status}");
    assert_eq!(status["restore"]["state"], "done");
    // The status needs no bucket: with the bucket failing it still answers, and still
    // carries the restore.
    d.storage.set_fault(Fault::Fail).await.unwrap();
    let (code, status) = store_status().await;
    d.storage.set_fault(Fault::None).await.unwrap();
    assert_eq!(code, 200, "{status}");
    assert_eq!(status["restore"]["id"], asked["id"], "{status}");
    let (status, undo) = json(
        r.req(reqwest::Method::POST, "/v1/restore/undo")
            .json(&json!({ "restore": asked["id"] }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 202, "{undo}");
    let undone = || async {
        let l = last().await;
        l["id"] == undo["id"] && l["state"] == "done"
    };
    assert!(eventually(LIMIT, undone).await, "{}", last().await);
    let mut notes = summaries(&r, None).await.1;
    notes.sort();
    assert_eq!(notes, ["after", "before"]);
    // Each restore left its undo point as a before-restore snapshot.
    let (_, list) = json(
        r.req(reqwest::Method::GET, "/v1/snapshots")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let kinds: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["kind"].as_str())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "before_restore").count(),
        2,
        "{list}"
    );
}

/// The restore routes `auth` may not send `undoForgets` on: every one, with and without
/// the store's ID. Each is refused, and nothing is asked.
async fn undo_forgets_refused(d: &Deployment, r: &RouterHandle, auth: &str, store: StoreId) {
    let (status, snaps) = json(
        r.req(reqwest::Method::GET, "/v1/snapshots")
            .bearer_auth(auth)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{snaps}");
    let target = snaps["items"][0]["id"].clone();
    assert!(target.is_string(), "{snaps}");
    let restore = || json!({ "snapshot": target, "undoForgets": true });
    let undo = || json!({ "restore": Uuid::now_v7(), "undoForgets": true });
    for (path, body) in [
        ("/v1/restore".to_owned(), restore()),
        ("/v1/restore/undo".to_owned(), undo()),
        (format!("/v1/stores/{store}/restore"), restore()),
        (format!("/v1/stores/{store}/restore/undo"), undo()),
    ] {
        let (status, answer) = json(
            r.req(reqwest::Method::POST, &path)
                .bearer_auth(auth)
                .json(&body)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            (status, answer["error"]["code"].as_str()),
            (403, Some("permission_denied")),
            "{path}: {answer}"
        );
    }
    let record = d.stores().await.get(store).await.unwrap().unwrap().value;
    assert_eq!((record.restore, record.last_restore), (None, None));
}

/// No API key, whatever its permissions, and no access token brings forgotten memories
/// back through a restore on a server.
#[tokio::test]
async fn a_key_can_never_send_undo_forgets() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (_, personal) = local_user(&d).await;
    assert_eq!(save(&r, None, "one").await.0, 201);
    let (status, snap) = json(
        r.req(reqwest::Method::POST, "/v1/snapshots")
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{snap}");
    for permissions in [
        json!(["memory:read"]),
        json!(["memory:read", "memory:write"]),
        json!(["memory:read", "memory:write", "snapshots:manage"]),
    ] {
        let (status, key) = json(
            r.req(
                reqwest::Method::POST,
                &format!("/v1/stores/{personal}/keys"),
            )
            .json(&json!({ "name": "k", "permissions": permissions }))
            .send()
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, 201, "{key}");
        undo_forgets_refused(&d, &r, key["secret"].as_str().unwrap(), personal).await;
    }
    // An access token, on a server with sign-in.
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    let token = d.token(&r.url, "alice");
    assert_eq!(save(&r, Some(&token), "hi").await.0, 201);
    let (status, snap) = json(
        r.req(reqwest::Method::POST, "/v1/snapshots")
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{snap}");
    let user = d.user_of("alice").await;
    let personal = d
        .users()
        .await
        .get(user)
        .await
        .unwrap()
        .unwrap()
        .value
        .personal_store_id;
    undo_forgets_refused(&d, &r, &token, personal).await;
}

/// A keep on a server counts the size the bucket lists for its snapshot toward the
/// account's storage allowance, and a keep past the allowance is refused and undone.
#[tokio::test]
async fn a_keep_on_a_server_counts_its_snapshots_bucket_size() {
    use knoggin_server::storage::ObjectStorage as _;
    let d = Deployment::new(false).await;
    let r = d
        .router_with("0.1.0", |t| t.edge.stored_bytes_per_user = Some(1 << 30))
        .await
        .unwrap();
    let (user, personal) = local_user(&d).await;
    assert_eq!(save(&r, None, "kept").await.0, 201);
    let (status, kept) = json(
        r.req(reqwest::Method::POST, "/v1/snapshots")
            .json(&json!({ "keep": true }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 201, "{kept}");
    assert!(kept["keptBy"].is_object(), "{kept}");
    let name: knoggin_core::snapshot::SnapshotName = kept["id"].as_str().unwrap().parse().unwrap();
    let key = names::snapshot_key(personal, name);
    let listed = d.storage.list(&key).await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let stores = d.stores().await;
    let record = stores.get(personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, listed[0].size);
    assert!(record.kept_bytes > 0);
    // An older snapshot in the bucket, then the account is at its allowance: keeping it
    // is refused, and undone.
    let second = knoggin_core::snapshot::SnapshotName::new(1, 1).unwrap();
    d.storage.insert(
        &names::snapshot_key(personal, second),
        vec![0u8; 1000],
        knoggin_core::Timestamp::from_millis((d.clock)()),
    );
    // Another store of the account fills the rest of the allowance.
    let other = StoreId::from_uuid(Uuid::now_v7());
    stores
        .create_app(
            user,
            knoggin_state::NewStore {
                id: other,
                name: knoggin_core::Sensitive::new("filler".into()),
            },
            (d.clock)(),
        )
        .await
        .unwrap();
    stores
        .update(user, other, |rec| {
            rec.snapshot_bytes = 1 << 30;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let (status, refused) = json(
        r.req(reqwest::Method::PATCH, &format!("/v1/snapshots/{second}"))
            .json(&json!({ "kept": true }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(refused["error"]["reason"], "quota", "{status}: {refused}");
    let record = stores.get(personal).await.unwrap().unwrap().value;
    assert_eq!(
        record.kept_bytes, listed[0].size,
        "only the first keep counts"
    );
    assert!(
        record
            .marks
            .iter()
            .filter(|m| m.name.name() == Some(second))
            .all(|m| m.keepers.is_empty()),
        "{:?}",
        record.marks
    );
}
