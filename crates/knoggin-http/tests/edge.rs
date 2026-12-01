// SPDX-License-Identifier: AGPL-3.0-only
//! The edge layer of the local daemon in one process: the credential check with each
//! credential kind, the control routes, the browser checks, rate limits and the mode
//! routes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use http::{Method, StatusCode};
use knoggin_core::StoreId;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_http::edge::{Arrival, EdgeParts, EdgeState, edge_layer};
use knoggin_http::error::Code;
use knoggin_http::local::{LocalSessions, erase_step, locked_router};
use knoggin_http::{LockReason, store_layer};
use serde_json::{Value, json};
use uuid::Uuid;

use support::edge::{EdgeEnv, PORT, WEB, fixed, tight, web};

const SAVE: &str = "/v1/memories";

fn save_body(summary: &str) -> Option<Value> {
    Some(json!({ "summary": summary }))
}

fn uuid(v: &Value) -> Uuid {
    v.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn the_socket_needs_no_credential_and_reaches_everything() {
    let env = EdgeEnv::new().await;
    let r = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["signedIn"], true);
    assert_eq!(r.json["mode"], "local");
    assert_eq!(r.json["auth"], "none");
    assert_eq!(r.json["credential"]["kind"], "local");
    assert_eq!(r.json["user"]["isAdmin"], true);
    assert_eq!(r.json["user"]["email"], Value::Null);
    assert_eq!(r.json["publicUrl"], format!("http://127.0.0.1:{PORT}"));
    assert_eq!(r.json["mcpUrl"], format!("http://127.0.0.1:{PORT}/mcp"));
    assert_eq!(r.json["personalStoreId"], env.personal.to_string());
    assert_eq!(r.json["webSignIn"], false);
    assert_eq!(r.json["idleSeconds"], Value::Null);
    assert_eq!(
        r.json["docsUrl"],
        "https://github.com/knoggin-memory/knoggin/blob/v0.1.0/docs"
    );
    let saved = env
        .local(Method::POST, SAVE, save_body("over the socket"))
        .await;
    assert_eq!(saved.status, StatusCode::CREATED, "{}", saved.json);
    let id = saved.json["id"].as_str().unwrap();
    let got = env
        .local(Method::GET, &format!("/v1/memories/{id}"), None)
        .await;
    assert_eq!(got.json["savedBy"], "local");
    for uri in ["/v1/stores", "/v1/admin/status", "/v1/users"] {
        let r = env.local(Method::GET, uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.json);
    }
    // A request ID on every answer, version 7.
    let rid: Uuid = r.headers["knoggin-request-id"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(rid.get_version_num(), 7);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
    assert_eq!(r.headers["x-frame-options"], "DENY");
    assert_eq!(r.headers["referrer-policy"], "no-referrer");
}

/// Making the local user or an app asks the key provider nothing: a store holds no key, and
/// each open of it makes its own.
#[tokio::test]
async fn store_creation_makes_no_key_call() {
    let env = EdgeEnv::new().await;
    let app = env.app("notes").await;
    assert_eq!(env.keys.calls.load(Ordering::SeqCst), 0);
    let store = app.to_string();
    let r = env
        .call(
            Arrival::Socket,
            Method::GET,
            "/v1/memories",
            None,
            &[("knoggin-store", &store)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        env.keys.calls.load(Ordering::SeqCst),
        1,
        "the first open makes the store's first data key"
    );
}

#[tokio::test]
async fn tcp_without_a_credential_is_unauthenticated() {
    let env = EdgeEnv::new().await;
    for (method, uri) in [
        (Method::POST, SAVE),
        (Method::GET, "/v1/memories"),
        (Method::GET, "/v1/stores"),
        (Method::GET, "/v1/admin/status"),
        (Method::DELETE, "/v1/account"),
        (Method::POST, "/v1/local/browser-code"),
    ] {
        for arrival in [fixed(), web()] {
            let r = env.call(arrival, method.clone(), uri, None, &[]).await;
            assert_eq!(r.error(), Code::Unauthenticated, "{method} {uri}");
        }
    }
    let r = env
        .call(fixed(), Method::GET, "/v1/session", None, &[])
        .await;
    assert_eq!(r.json["signedIn"], false);
    assert!(r.json.get("signedOutReason").is_none());
    assert_eq!(r.json["user"], Value::Null);
    assert_eq!(r.json["credential"], Value::Null);
    let health = env.call(fixed(), Method::GET, "/healthz", None, &[]).await;
    assert_eq!(health.json, json!({ "status": "ok", "version": "0.1.0" }));
    let ready = env.call(fixed(), Method::GET, "/readyz", None, &[]).await;
    assert_eq!(ready.json, json!({ "status": "ready" }));
    env.edge.set_ready(false);
    let ready = env.call(fixed(), Method::GET, "/readyz", None, &[]).await;
    assert_eq!(
        (ready.status, ready.json.clone()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "starting" })
        )
    );
    let doc = env
        .call(fixed(), Method::GET, "/v1/openapi.json", None, &[])
        .await;
    assert!(doc.json["openapi"].as_str().unwrap().starts_with("3.1"));
}

#[tokio::test]
async fn api_key_lifecycle() {
    let env = EdgeEnv::new().await;
    let (secret, key) = env
        .key(env.personal, json!(["memory:read", "memory:write"]), 90)
        .await;
    let random = secret.strip_prefix("knoggin_live_").unwrap();
    assert_eq!(random.len(), 43);
    assert_eq!(key["prefix"], &random[..8]);
    assert_eq!(key["lastUsedOn"], Value::Null);
    assert_eq!(key["createdBy"]["id"], env.user.to_string());
    let id = uuid(&key["id"]);
    // Listed without its secret.
    let list = env
        .local(
            Method::GET,
            &format!("/v1/stores/{}/keys", env.personal),
            None,
        )
        .await;
    assert_eq!(list.json["items"][0]["id"], key["id"]);
    assert!(!String::from_utf8_lossy(&list.bytes).contains(random));
    // Valid on the fixed listener: saves, with its own `savedBy`, and marks the day used.
    let r = env
        .bearer(fixed(), &secret, Method::POST, SAVE, save_body("by key"))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let got = env
        .bearer(
            fixed(),
            &secret,
            Method::GET,
            &format!("/v1/memories/{}", r.json["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(got.json["savedBy"], format!("api_key:{id}"));
    assert!(got.headers.get("knoggin-key-expires").is_none());
    let list = env
        .local(
            Method::GET,
            &format!("/v1/stores/{}/keys", env.personal),
            None,
        )
        .await;
    assert!(list.json["items"][0]["lastUsedOn"].is_string());
    // The session route with a key.
    let s = env
        .bearer(fixed(), &secret, Method::GET, "/v1/session", None)
        .await;
    assert_eq!(s.json["credential"]["kind"], "api_key");
    assert_eq!(s.json["credential"]["storeId"], env.personal.to_string());
    assert_eq!(s.json["user"], json!({ "id": env.user.to_string() }));
    // Wrong shape and unknown keys.
    for bad in [
        "knoggin_live_short".to_owned(),
        format!("knoggin_live_{}", "A".repeat(43)),
        format!("knoggin_live_{}!", &random[..42]),
        "Basic".to_owned(),
    ] {
        let r = env
            .bearer(fixed(), &bad, Method::GET, "/v1/memories", None)
            .await;
        assert_eq!(r.error(), Code::Unauthenticated, "{bad}");
    }
    let r = env
        .call(
            fixed(),
            Method::GET,
            "/v1/memories",
            None,
            &[("authorization", "Basic abc")],
        )
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    // Rotation: the old key fails, the new one works and lives 90 days.
    let rotated = env
        .local(
            Method::POST,
            &format!("/v1/stores/{}/keys/{id}/rotate", env.personal),
            None,
        )
        .await;
    assert_eq!(rotated.status, StatusCode::CREATED, "{}", rotated.json);
    let new_secret = rotated.json["secret"].as_str().unwrap().to_owned();
    assert_eq!(rotated.json["key"]["name"], "laptop");
    assert_eq!(rotated.json["key"]["createdBy"]["id"], env.user.to_string());
    let created =
        knoggin_core::Timestamp::parse_rfc3339(rotated.json["key"]["createdAt"].as_str().unwrap())
            .unwrap();
    let expires =
        knoggin_core::Timestamp::parse_rfc3339(rotated.json["key"]["expiresAt"].as_str().unwrap())
            .unwrap();
    assert_eq!(expires.millis() - created.millis(), 90 * MILLIS_PER_DAY);
    let old = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(old.error(), Code::Unauthenticated);
    let again = env
        .local(
            Method::POST,
            &format!("/v1/stores/{}/keys/{id}/rotate", env.personal),
            None,
        )
        .await;
    assert_eq!(again.error(), Code::Conflict, "already revoked");
    let new = env
        .bearer(fixed(), &new_secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(new.status, StatusCode::OK);
    // Revoked: refused on its next request.
    let new_id = rotated.json["key"]["id"].as_str().unwrap();
    let revoke = env
        .local(
            Method::DELETE,
            &format!("/v1/stores/{}/keys/{new_id}", env.personal),
            None,
        )
        .await;
    assert_eq!(revoke.status, StatusCode::NO_CONTENT);
    let r = env
        .bearer(fixed(), &new_secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    let s = env
        .bearer(fixed(), &new_secret, Method::GET, "/v1/session", None)
        .await;
    assert_eq!(
        (
            s.json["signedIn"].clone(),
            s.json["signedOutReason"].clone()
        ),
        (json!(false), json!("expired"))
    );
}

#[tokio::test]
async fn key_expiry_and_the_warning_header() {
    let env = EdgeEnv::new().await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 30).await;
    env.clock.advance(15 * MILLIS_PER_DAY);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert!(r.headers.get("knoggin-key-expires").is_none());
    env.clock.advance(2 * MILLIS_PER_DAY);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    let header = r.headers["knoggin-key-expires"].to_str().unwrap();
    knoggin_core::Timestamp::parse_rfc3339(header).unwrap();
    // Every answer to a request with that key carries it: the session route, a control
    // route that refuses the key, a store route that refuses the request, and MCP.
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    let personal = env.personal.to_string();
    for (method, uri, body, extra) in [
        (Method::GET, "/v1/session", None, None),
        (Method::GET, "/v1/stores", None, None),
        (
            Method::GET,
            "/v1/memories",
            None,
            Some(("knoggin-store", personal.as_str())),
        ),
        (Method::POST, "/mcp", Some(ping), None),
    ] {
        let auth = format!("Bearer {secret}");
        let mut headers = vec![("authorization", auth.as_str())];
        headers.extend(extra);
        let r = env.call(fixed(), method, uri, body, &headers).await;
        assert_eq!(
            r.headers
                .get("knoggin-key-expires")
                .map(|v| v.to_str().unwrap()),
            Some(header),
            "{uri} {}",
            r.json
        );
    }
    env.clock.advance(14 * MILLIS_PER_DAY);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated, "expired");
    // Bounds of the request: any whole number of days from 1 to the maximum, 365 here.
    for days in [1, 7, 365] {
        let r = env
            .local(
                Method::POST,
                &format!("/v1/stores/{}/keys", env.personal),
                Some(json!({ "name": "x", "expiresInDays": days })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{days}: {}", r.json);
    }
    for body in [
        json!({ "name": "x", "expiresInDays": 0 }),
        json!({ "name": "x", "expiresInDays": 366 }),
        json!({ "name": "", }),
        json!({ "name": "x".repeat(65) }),
        json!({ "name": "x", "permissions": ["memory:write"] }),
        json!({ "name": "x", "unknown": 1 }),
    ] {
        let r = env
            .local(
                Method::POST,
                &format!("/v1/stores/{}/keys", env.personal),
                Some(body.clone()),
            )
            .await;
        assert_eq!(r.error(), Code::InvalidArgument, "{body}");
    }
}

#[tokio::test]
async fn a_lower_maximum_bounds_new_keys_and_their_default() {
    let env = EdgeEnv::with(|c| c.key_max_days = 30).await;
    let keys = format!("/v1/stores/{}/keys", env.personal);
    let r = env
        .local(
            Method::POST,
            &keys,
            Some(json!({ "name": "x", "expiresInDays": 31 })),
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument);
    assert!(
        r.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("between 1 and 30"),
        "{}",
        r.json
    );
    // Without `expiresInDays` a key gets 90 days, or the maximum when that is lower.
    let r = env
        .local(Method::POST, &keys, Some(json!({ "name": "x" })))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let expires =
        knoggin_core::Timestamp::parse_rfc3339(r.json["key"]["expiresAt"].as_str().unwrap())
            .unwrap();
    assert_eq!(expires.millis(), env.clock.now() + 30 * MILLIS_PER_DAY);
    let s = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(s.json["keyMaxDays"], 30);
    // Lowering the maximum later does not shorten a key that exists.
    let env = EdgeEnv::new().await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 365).await;
    let s = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(s.json["keyMaxDays"], 365);
    assert_eq!(
        env.bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_rotated_key_keeps_its_old_lifetime_unless_another_is_asked() {
    let env = EdgeEnv::new().await;
    let (_, key) = env.key(env.personal, json!(["memory:read"]), 7).await;
    let rotate = |id: &Value| {
        format!(
            "/v1/stores/{}/keys/{}/rotate",
            env.personal,
            id.as_str().unwrap()
        )
    };
    let lifetime = |k: &Value| {
        let at = |f: &str| {
            knoggin_core::Timestamp::parse_rfc3339(k[f].as_str().unwrap())
                .unwrap()
                .millis()
        };
        at("expiresAt") - at("createdAt")
    };
    env.clock.advance(MILLIS_PER_DAY);
    let r = env.local(Method::POST, &rotate(&key["id"]), None).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(lifetime(&r.json["key"]), 7 * MILLIS_PER_DAY);
    let r = env
        .local(
            Method::POST,
            &rotate(&r.json["key"]["id"]),
            Some(json!({ "expiresInDays": 3 })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(lifetime(&r.json["key"]), 3 * MILLIS_PER_DAY);
    let r = env
        .local(
            Method::POST,
            &rotate(&r.json["key"]["id"]),
            Some(json!({ "expiresInDays": 366 })),
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument);
}

#[tokio::test]
async fn a_short_key_is_warned_about_in_its_second_half() {
    let env = EdgeEnv::new().await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 2).await;
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(
        r.headers.get("knoggin-key-expires").is_none(),
        "a new 2-day key"
    );
    env.clock.advance(MILLIS_PER_DAY - 1000);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert!(
        r.headers.get("knoggin-key-expires").is_none(),
        "more than a day left"
    );
    env.clock.advance(2000);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert!(
        r.headers.get("knoggin-key-expires").is_some(),
        "less than a day left"
    );
}

#[tokio::test]
async fn a_read_only_key_cannot_write_or_gain_write_through_headers() {
    let env = EdgeEnv::new().await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let r = env
        .bearer(fixed(), &secret, Method::POST, SAVE, save_body("nope"))
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    let auth = format!("Bearer {secret}");
    for name in [
        "knoggin-permissions",
        "Knoggin-Permissions",
        "KNOGGIN-USER-ID",
        "knoggin-store-id",
        "Knoggin-Credential-Kind",
        "knoggin-request-id",
    ] {
        for arrival in [fixed(), knoggin_http::edge::Arrival::Socket] {
            let r = env
                .call(
                    arrival,
                    Method::POST,
                    SAVE,
                    save_body("nope"),
                    &[("authorization", &auth), (name, "memory:read,memory:write")],
                )
                .await;
            assert_eq!(r.error(), Code::InvalidArgument, "{name}");
        }
    }
    // Sent twice.
    let mut request = http::Request::builder()
        .method(Method::GET)
        .uri("/v1/memories")
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("authorization", &auth)
        .header("knoggin-permissions", "memory:read")
        .header("knoggin-permissions", "memory:read,memory:write")
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(fixed());
    assert_eq!(env.send(request).await.error(), Code::InvalidArgument);
}

#[tokio::test]
async fn a_key_reaches_its_own_store_only_on_every_listener() {
    let env = EdgeEnv::new().await;
    let app = env.app("Work").await;
    let (secret, _) = env
        .key(app, json!(["memory:read", "memory:write"]), 90)
        .await;
    let auth = format!("Bearer {secret}");
    // Over the socket a key still names its own store.
    let r = env
        .call(
            knoggin_http::edge::Arrival::Socket,
            Method::POST,
            SAVE,
            save_body("in work"),
            &[("authorization", &auth)],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let mine = env.local(Method::GET, "/v1/memories", None).await;
    assert_eq!(
        mine.json["items"].as_array().unwrap().len(),
        0,
        "the personal store is untouched"
    );
    let theirs = env
        .call(
            knoggin_http::edge::Arrival::Socket,
            Method::GET,
            "/v1/memories",
            None,
            &[("knoggin-store", &app.to_string())],
        )
        .await;
    assert_eq!(theirs.json["items"].as_array().unwrap().len(), 1);
    // A key with Knoggin-Store is refused, even naming its own store.
    for store in [app, env.personal] {
        let r = env
            .call(
                fixed(),
                Method::GET,
                "/v1/memories",
                None,
                &[
                    ("authorization", &auth),
                    ("knoggin-store", &store.to_string()),
                ],
            )
            .await;
        assert_eq!(r.error(), Code::InvalidArgument);
    }
    // Control routes with a key: permission_denied, the session route aside.
    for (method, uri) in control_routes(&env, app) {
        let r = env
            .call(
                fixed(),
                method.clone(),
                &uri,
                Some(json!({})),
                &[("authorization", &auth)],
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{method} {uri}");
    }
}

fn control_routes(env: &EdgeEnv, app: StoreId) -> Vec<(Method, String)> {
    let key = Uuid::now_v7();
    let user = env.user;
    vec![
        (Method::GET, "/v1/stores".into()),
        (Method::POST, "/v1/stores".into()),
        (Method::GET, format!("/v1/stores/{app}")),
        (Method::PATCH, format!("/v1/stores/{app}")),
        (Method::DELETE, format!("/v1/stores/{app}")),
        (Method::POST, format!("/v1/stores/{app}/undelete")),
        (Method::GET, format!("/v1/stores/{app}/status")),
        (Method::GET, format!("/v1/stores/{app}/keys")),
        (Method::POST, format!("/v1/stores/{app}/keys")),
        (Method::POST, format!("/v1/stores/{app}/keys/{key}/rotate")),
        (Method::DELETE, format!("/v1/stores/{app}/keys/{key}")),
        (Method::DELETE, "/v1/account".into()),
        (Method::POST, "/v1/account/undelete".into()),
        (Method::GET, "/v1/users".into()),
        (Method::GET, format!("/v1/users/{user}/stores")),
        (Method::DELETE, format!("/v1/users/{user}")),
        (Method::POST, format!("/v1/users/{user}/undelete")),
        (Method::GET, "/v1/admin/status".into()),
        (Method::GET, format!("/v1/stores/{app}/snapshots")),
        (Method::POST, format!("/v1/stores/{app}/restore")),
        (Method::POST, "/v1/local/browser-code".into()),
        (Method::POST, "/auth/logout".into()),
    ]
}

#[tokio::test]
async fn a_deleted_store_stops_its_keys_until_the_undo() {
    let env = EdgeEnv::new().await;
    let app = env.app("Work").await;
    let (secret, _) = env
        .key(app, json!(["memory:read", "memory:write"]), 90)
        .await;
    let (revoked, revoked_key) = env.key(app, json!(["memory:read"]), 90).await;
    let ok = env
        .bearer(fixed(), &secret, Method::POST, SAVE, save_body("before"))
        .await;
    assert_eq!(ok.status, StatusCode::CREATED);
    let deleted = env
        .local(Method::DELETE, &format!("/v1/stores/{app}"), None)
        .await;
    assert_eq!(deleted.json["status"], "deleted", "{}", deleted.json);
    assert!(deleted.json["deleteAfter"].is_string());
    assert!(!env.host.is_open(app), "dropped from memory at once");
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.error(), Code::StoreDeleting);
    let r = env
        .local(
            Method::POST,
            &format!("/v1/stores/{app}/keys"),
            Some(json!({ "name": "late" })),
        )
        .await;
    assert_eq!(
        r.error(),
        Code::StoreDeleting,
        "creation on a deleted store"
    );
    // The key list and a revocation still work on a deleted store.
    let list = env
        .local(Method::GET, &format!("/v1/stores/{app}/keys"), None)
        .await;
    assert_eq!(list.status, StatusCode::OK);
    // A key revoked while its store is deleted stays refused after the undo.
    let gone = env
        .local(
            Method::DELETE,
            &format!(
                "/v1/stores/{app}/keys/{}",
                revoked_key["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.json);
    let undone = env
        .local(Method::POST, &format!("/v1/stores/{app}/undelete"), None)
        .await;
    assert_eq!(undone.json["status"], "active", "{}", undone.json);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "works again after the undo");
    let r = env
        .bearer(fixed(), &revoked, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(
        r.error(),
        Code::Unauthenticated,
        "revoked during the deletion"
    );
    let again = env
        .local(Method::POST, &format!("/v1/stores/{app}/undelete"), None)
        .await;
    assert_eq!(again.error(), Code::Conflict);
    // After the undo period an undo is refused.
    env.local(Method::DELETE, &format!("/v1/stores/{app}"), None)
        .await;
    env.clock.advance(7 * MILLIS_PER_DAY + 1);
    let late = env
        .local(Method::POST, &format!("/v1/stores/{app}/undelete"), None)
        .await;
    assert_eq!(late.error(), Code::Conflict);
}

#[tokio::test]
async fn stores_create_list_rename_and_refuse() {
    let env = EdgeEnv::new().await;
    env.app("zeta").await;
    env.app("Alpha").await;
    let list = env.local(Method::GET, "/v1/stores", None).await;
    let names: Vec<&str> = list.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Personal", "Alpha", "zeta"]);
    assert_eq!(list.json["items"][0]["kind"], "personal");
    let dup = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "  ALPHA " })),
        )
        .await;
    assert_eq!(dup.error(), Code::AlreadyExists);
    assert_eq!(
        dup.json["error"]["message"],
        "An app with this name already exists."
    );
    let dup = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "personal" })),
        )
        .await;
    assert_eq!(dup.error(), Code::AlreadyExists);
    for bad in [
        json!({ "name": "  " }),
        json!({ "name": "a\u{7}b" }),
        json!({ "name": "x".repeat(65) }),
        json!({ "name": "x", "kind": "app" }),
    ] {
        let r = env
            .local(Method::POST, "/v1/stores", Some(bad.clone()))
            .await;
        assert_eq!(r.error(), Code::InvalidArgument, "{bad}");
    }
    let made = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": " Notes " })),
        )
        .await;
    assert_eq!(made.json["name"], "Notes");
    assert_eq!(made.json["kind"], "app");
    let id = made.json["id"].as_str().unwrap();
    let renamed = env
        .local(
            Method::PATCH,
            &format!("/v1/stores/{id}"),
            Some(json!({ "name": "Journal" })),
        )
        .await;
    assert_eq!(renamed.json["name"], "Journal", "{}", renamed.json);
    let taken = env
        .local(
            Method::PATCH,
            &format!("/v1/stores/{id}"),
            Some(json!({ "name": "zeta" })),
        )
        .await;
    assert_eq!(taken.error(), Code::AlreadyExists);
    let personal = env
        .local(
            Method::DELETE,
            &format!("/v1/stores/{}", env.personal),
            None,
        )
        .await;
    assert_eq!(personal.error(), Code::InvalidArgument);
    // Another user's store is not_found, never permission_denied.
    let (_, theirs) = env.other_user("bob").await;
    for (method, uri) in [
        (Method::GET, format!("/v1/stores/{theirs}")),
        (Method::DELETE, format!("/v1/stores/{theirs}")),
        (Method::GET, format!("/v1/stores/{theirs}/keys")),
        (Method::GET, format!("/v1/stores/{theirs}/status")),
        (Method::GET, format!("/v1/stores/{}", Uuid::now_v7())),
    ] {
        let r = env.local(method.clone(), &uri, None).await;
        assert_eq!(r.error(), Code::NotFound, "{method} {uri}");
    }
    let r = env
        .call(
            knoggin_http::edge::Arrival::Socket,
            Method::GET,
            "/v1/memories",
            None,
            &[("knoggin-store", &theirs.to_string())],
        )
        .await;
    assert_eq!(r.error(), Code::NotFound, "Knoggin-Store of another user");
    let filtered = env
        .local(Method::GET, "/v1/stores?includeDeleted=false&x=1", None)
        .await;
    assert_eq!(
        filtered.error(),
        Code::InvalidArgument,
        "an unknown query parameter"
    );
}

#[tokio::test]
async fn account_deletion_undo_and_the_erase_step() {
    let env = EdgeEnv::new().await;
    let app = env.app("Work").await;
    let r = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "yes" })),
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument);
    let r = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(r.json["deleteAfter"].is_string());
    // Only the routes of an account being deleted work now.
    let blocked = env.local(Method::POST, SAVE, save_body("late")).await;
    assert_eq!(blocked.error(), Code::StoreDeleting);
    let blocked = env.local(Method::GET, "/v1/stores", None).await;
    assert_eq!(blocked.error(), Code::StoreDeleting);
    let code = env
        .local(Method::POST, "/v1/local/browser-code", None)
        .await;
    assert_eq!(code.status, StatusCode::OK, "knoggin open still works");
    let s = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(s.json["signedIn"], true);
    assert!(s.json["user"]["deletedAt"].is_string());
    let again = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(
        again.json["deletedAt"], r.json["deletedAt"],
        "a repeat keeps the first time"
    );
    // Undo brings back the stores deleted with the account.
    let undone = env.local(Method::POST, "/v1/account/undelete", None).await;
    assert_eq!(
        undone.json["user"]["deletedAt"],
        Value::Null,
        "{}",
        undone.json
    );
    let stores = env.local(Method::GET, "/v1/stores", None).await;
    assert!(
        stores.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "active")
    );
    let not_deleted = env.local(Method::POST, "/v1/account/undelete", None).await;
    assert_eq!(not_deleted.error(), Code::Conflict);
    // Delete again and let the erase step run after the undo period.
    let saved = env.local(Method::POST, SAVE, save_body("gone soon")).await;
    assert_eq!(saved.status, StatusCode::CREATED);
    env.local(
        Method::DELETE,
        "/v1/account",
        Some(json!({ "confirm": "delete my data" })),
    )
    .await;
    env.clock.advance(7 * MILLIS_PER_DAY + 9 * 60 * 1000);
    let report = erase_step(env.db.clone(), &env.host, &env.backend, env.clock.now(), 7)
        .await
        .unwrap();
    assert_eq!(
        report.stores_erased, 0,
        "not before 10 minutes past the period"
    );
    env.clock.advance(2 * 60 * 1000);
    let report = erase_step(env.db.clone(), &env.host, &env.backend, env.clock.now(), 7)
        .await
        .unwrap();
    assert_eq!(
        (report.stores_erased, report.users_erased),
        (2, 0),
        "the local user stays"
    );
    assert!(!env.backend.store_dir(app).exists());
    // The next request makes a new, empty personal store and clears the mark.
    let s = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(s.json["user"]["deletedAt"], Value::Null, "{}", s.json);
    assert_ne!(s.json["personalStoreId"], env.personal.to_string());
    let list = env.local(Method::GET, "/v1/memories", None).await;
    assert_eq!(list.json["items"].as_array().unwrap().len(), 0);
    let stores = env.local(Method::GET, "/v1/stores", None).await;
    assert_eq!(stores.json["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn undoing_an_account_deletion_leaves_an_app_deleted_earlier_deleted() {
    let env = EdgeEnv::new().await;
    let old = env.app("Old").await;
    let kept = env.app("Kept").await;
    let rw = json!(["memory:read", "memory:write"]);
    let (old_key, _) = env.key(old, rw.clone(), 90).await;
    let (kept_key, _) = env.key(kept, rw, 90).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{old}"), None)
        .await;
    assert_eq!(r.json["status"], "deleted", "{}", r.json);
    env.clock.advance(1_000);
    let r = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = env.local(Method::POST, "/v1/account/undelete", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let status = |v: &Value, id: StoreId| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id.to_string())
            .map(|s| s["status"].clone())
    };
    let stores = env
        .local(Method::GET, "/v1/stores?includeDeleted=true", None)
        .await;
    assert_eq!(
        status(&stores.json, old),
        Some(json!("deleted")),
        "{}",
        stores.json
    );
    assert_eq!(status(&stores.json, kept), Some(json!("active")));
    assert_eq!(status(&stores.json, env.personal), Some(json!("active")));
    let r = env
        .bearer(fixed(), &old_key, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.error(), Code::StoreDeleting, "the earlier app's key");
    let r = env
        .bearer(fixed(), &kept_key, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = env.local(Method::GET, "/v1/memories", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
}

/// Each app's store is kept apart: an `Idempotency-Key` belongs to one store. The same key
/// and body sent to app X and then to app Y run in both, and only a repeat to X is a
/// replay.
#[tokio::test]
async fn an_idempotency_key_is_kept_per_store() {
    let env = EdgeEnv::new().await;
    let rw = json!(["memory:read", "memory:write"]);
    let (x, _) = env.key(env.app("X").await, rw.clone(), 90).await;
    let (y, _) = env.key(env.app("Y").await, rw, 90).await;
    let save = |secret: String| {
        let env = &env;
        async move {
            let auth = format!("Bearer {secret}");
            env.call(
                fixed(),
                Method::POST,
                SAVE,
                save_body("same body"),
                &[("authorization", &auth), ("idempotency-key", "k-shared")],
            )
            .await
        }
    };
    let first = save(x.clone()).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.json);
    assert!(!first.headers.contains_key("idempotent-replayed"));
    let again = save(x.clone()).await;
    assert_eq!(again.headers["idempotent-replayed"], "true");
    assert_eq!(again.json["id"], first.json["id"]);
    let other = save(y.clone()).await;
    assert_eq!(other.status, StatusCode::CREATED, "{}", other.json);
    assert!(
        !other.headers.contains_key("idempotent-replayed"),
        "Y answered from X's record"
    );
    assert_ne!(other.json["id"], first.json["id"]);
    for secret in [&x, &y] {
        let list = env
            .bearer(fixed(), secret, Method::GET, "/v1/memories", None)
            .await;
        assert_eq!(
            list.json["items"].as_array().unwrap().len(),
            1,
            "{}",
            list.json
        );
    }
}

#[tokio::test]
async fn admin_removal_of_another_user() {
    let env = EdgeEnv::new().await;
    let me = env
        .local(Method::DELETE, &format!("/v1/users/{}", env.user), None)
        .await;
    assert_eq!(me.error(), Code::InvalidArgument, "not yourself");
    let (bob, bob_store) = env.other_user("bob").await;
    let users = env.local(Method::GET, "/v1/users?limit=1", None).await;
    assert_eq!(users.json["items"].as_array().unwrap().len(), 1);
    let cursor = users.json["nextCursor"].as_str().unwrap().to_owned();
    let page2 = env
        .local(
            Method::GET,
            &format!("/v1/users?limit=1&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(
        page2.json["items"].as_array().unwrap().len(),
        1,
        "{}",
        page2.json
    );
    assert_eq!(page2.json["items"][0]["container"]["state"], "parked");
    // A key of Bob's store, made directly.
    let (secret, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    knoggin_state::ApiKeys::new(env.db.clone(), env.fields.clone())
        .create(
            bob,
            bob,
            bob_store,
            knoggin_state::NewApiKey {
                id: Uuid::now_v7(),
                hash,
                prefix,
                key_expires_ms: env.clock.now() + 90 * MILLIS_PER_DAY,
            },
            knoggin_core::Sensitive::new("k".into()),
            vec![knoggin_state::record::Permission::Read],
            env.clock.now(),
        )
        .await
        .unwrap();
    assert_eq!(
        env.bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
            .await
            .status,
        StatusCode::OK
    );
    let stores = env
        .local(Method::GET, &format!("/v1/users/{bob}/stores"), None)
        .await;
    assert_eq!(stores.json["items"][0]["id"], bob_store.to_string());
    let removed = env
        .local(Method::DELETE, &format!("/v1/users/{bob}"), None)
        .await;
    assert_eq!(removed.json["deletedBy"], "admin", "{}", removed.json);
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(
        (r.error(), r.json["error"]["reason"].clone()),
        (Code::PermissionDenied, json!("account_removed"))
    );
    let s = env
        .bearer(fixed(), &secret, Method::GET, "/v1/session", None)
        .await;
    assert_eq!(s.json["signedOutReason"], "account_removed");
    let back = env
        .local(Method::POST, &format!("/v1/users/{bob}/undelete"), None)
        .await;
    assert_eq!(back.json["deletedAt"], Value::Null, "{}", back.json);
    // The undo of an admin's removal brings the data back, never the keys.
    assert_eq!(
        env.bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
            .await
            .error(),
        Code::Unauthenticated
    );
    let stores = env
        .local(Method::GET, &format!("/v1/users/{bob}/stores"), None)
        .await;
    assert_eq!(
        stores.json["items"][0]["status"], "active",
        "{}",
        stores.json
    );
}

#[tokio::test]
async fn browser_checks_on_both_tcp_listeners() {
    let env = EdgeEnv::new().await;
    let (secret, _) = env
        .key(env.personal, json!(["memory:read", "memory:write"]), 90)
        .await;
    let auth = format!("Bearer {secret}");
    let ok = |r: &support::Resp| assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for host in [
        "127.0.0.1:7690",
        "localhost:7690",
        "[::1]:7690",
        "LOCALHOST.:7690",
    ] {
        ok(&env
            .call(
                fixed(),
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("host", host)],
            )
            .await);
    }
    for host in [
        "127.0.0.1",
        "127.0.0.1:7691",
        "evil.example:7690",
        "127.0.0.1.evil:7690",
    ] {
        let r = env
            .call(
                fixed(),
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("host", host)],
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{host}");
    }
    // The web listener takes this run's origin only.
    for host in ["127.0.0.1:7690", "localhost:50123", "kabc.localhost:50123"] {
        let r = env
            .call(
                web(),
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("host", host)],
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{host}");
    }
    ok(&env
        .call(
            web(),
            Method::GET,
            "/v1/memories",
            None,
            &[("authorization", &auth)],
        )
        .await);
    // Health answers whatever the Host says.
    for uri in ["/healthz", "/readyz"] {
        ok(&env
            .call(
                fixed(),
                Method::GET,
                uri,
                None,
                &[("host", "anything.example")],
            )
            .await);
    }
    // Origin.
    ok(&env
        .call(
            fixed(),
            Method::GET,
            "/v1/memories",
            None,
            &[
                ("authorization", &auth),
                ("origin", "http://127.0.0.1:7690"),
            ],
        )
        .await);
    ok(&env
        .call(
            web(),
            Method::GET,
            "/v1/memories",
            None,
            &[
                ("authorization", &auth),
                ("origin", "http://127.0.0.1:50123"),
            ],
        )
        .await);
    for (arrival, origin) in [
        (fixed(), "http://evil.example"),
        (fixed(), "null"),
        (fixed(), "http://127.0.0.1:50123"),
        (web(), "http://127.0.0.1:7690"),
        (web(), "https://127.0.0.1:50123"),
    ] {
        let r = env
            .call(
                arrival,
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("origin", origin)],
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{origin}");
    }
    // Fetch site.
    ok(&env
        .call(
            fixed(),
            Method::GET,
            "/v1/memories",
            None,
            &[("authorization", &auth), ("sec-fetch-site", "same-origin")],
        )
        .await);
    let r = env
        .call(
            fixed(),
            Method::GET,
            "/v1/memories",
            None,
            &[("authorization", &auth), ("sec-fetch-site", "cross-site")],
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    // Preflight.
    let r = env
        .call(fixed(), Method::OPTIONS, "/v1/memories", None, &[])
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    assert!(r.headers.get("access-control-allow-origin").is_none());
    // A form-encoded body.
    let mut request = http::Request::builder()
        .method(Method::POST)
        .uri(SAVE)
        .header("host", "127.0.0.1:7690")
        .header("authorization", &auth)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from("summary=x"))
        .unwrap();
    request.extensions_mut().insert(fixed());
    assert_eq!(env.send(request).await.error(), Code::InvalidArgument);
    // The socket has no browser checks.
    ok(&env
        .call(
            knoggin_http::edge::Arrival::Socket,
            Method::GET,
            "/v1/memories",
            None,
            &[("host", "evil.example"), ("origin", "null")],
        )
        .await);
}

#[tokio::test]
async fn local_web_sessions() {
    let env = EdgeEnv::new().await;
    let code = env
        .local(Method::POST, "/v1/local/browser-code", None)
        .await;
    assert_eq!(code.status, StatusCode::OK, "{}", code.json);
    let url = code.json["url"].as_str().unwrap();
    let code_text = url
        .strip_prefix(&format!("http://{WEB}/?t="))
        .unwrap()
        .to_owned();
    assert_eq!(code_text.len(), 43);
    assert!(code.json["expiresAt"].is_string());
    // The code is given on the socket only.
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let r = env
        .bearer(
            fixed(),
            &secret,
            Method::POST,
            "/v1/local/browser-code",
            None,
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    // The session is made on the web listener only, without a credential, once per code.
    let on_fixed = env
        .call(
            fixed(),
            Method::POST,
            "/v1/local/session",
            Some(json!({ "code": code_text })),
            &[],
        )
        .await;
    assert_eq!(on_fixed.error(), Code::NotFound);
    let made = env
        .call(
            web(),
            Method::POST,
            "/v1/local/session",
            Some(json!({ "code": code_text })),
            &[],
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.json);
    assert!(made.headers.get("set-cookie").is_none(), "no cookie");
    let token = made.json["sessionToken"].as_str().unwrap().to_owned();
    assert!(token.starts_with("knoggin_session_"));
    let twice = env
        .call(
            web(),
            Method::POST,
            "/v1/local/session",
            Some(json!({ "code": code_text })),
            &[],
        )
        .await;
    assert_eq!(twice.error(), Code::Unauthenticated);
    // The token is a bearer value on the web listener, reaching everything.
    let s = env
        .bearer(web(), &token, Method::GET, "/v1/session", None)
        .await;
    assert_eq!(s.json["credential"]["kind"], "session");
    assert_eq!(s.json["user"]["email"], Value::Null);
    assert_eq!(
        env.bearer(web(), &token, Method::GET, "/v1/stores", None)
            .await
            .status,
        StatusCode::OK
    );
    let saved = env
        .bearer(
            web(),
            &token,
            Method::POST,
            SAVE,
            save_body("from the page"),
        )
        .await;
    assert_eq!(saved.status, StatusCode::CREATED);
    // Refused on the fixed listener and on the socket, for logout too.
    for arrival in [fixed(), knoggin_http::edge::Arrival::Socket] {
        let r = env
            .bearer(arrival.clone(), &token, Method::GET, "/v1/stores", None)
            .await;
        assert_eq!(r.error(), Code::Unauthenticated);
    }
    let r = env
        .bearer(fixed(), &token, Method::POST, "/auth/logout", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    // Another daemon run knows nothing of it.
    let restarted = EdgeState::new(
        knoggin_http::edge::EdgeConfig::local(
            Some(format!("http://127.0.0.1:{PORT}")),
            "0.1.0".into(),
        ),
        EdgeParts {
            db: env.db.clone(),
            field_keys: env.fields.clone(),
            clock: env.clock.clock(),
            host: Some(env.host.clone()),
            local: Some(Arc::new(LocalSessions::new(format!("http://{WEB}")))),
        },
    )
    .await
    .unwrap();
    let app = edge_layer(
        restarted,
        store_layer(env.host.clone()),
        axum::Router::new(),
    );
    let mut request = http::Request::builder()
        .uri("/v1/stores")
        .header("host", WEB)
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(web());
    assert_eq!(
        support::edge::send(&app, request).await.error(),
        Code::Unauthenticated
    );
    // Logout on the web listener ends it.
    let out = env
        .bearer(web(), &token, Method::POST, "/auth/logout", None)
        .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    let r = env
        .bearer(web(), &token, Method::GET, "/v1/stores", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
}

/// A one-time code from the socket, as `knoggin open` gets it.
async fn browser_code(env: &EdgeEnv) -> String {
    let r = env
        .local(Method::POST, "/v1/local/browser-code", None)
        .await;
    let url = r.json["url"].as_str().unwrap();
    url.strip_prefix(&format!("http://{WEB}/?t="))
        .unwrap()
        .to_owned()
}

/// Spends `code` on the web listener.
async fn redeem(env: &EdgeEnv, code: &str) -> support::Resp {
    env.call(
        web(),
        Method::POST,
        "/v1/local/session",
        Some(json!({ "code": code })),
        &[],
    )
    .await
}

#[tokio::test]
async fn local_web_sessions_count_time_on_the_wall_clock() {
    // The edge's clock, not a monotonic one that stops while the machine sleeps.
    let env = EdgeEnv::new().await;
    let code = browser_code(&env).await;
    env.clock.advance(60 * 1000);
    assert_eq!(
        redeem(&env, &code).await.error(),
        Code::Unauthenticated,
        "a code lives 60 seconds"
    );
    let code = browser_code(&env).await;
    env.clock.advance(59 * 1000);
    let made = redeem(&env, &code).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.json);
    let token = made.json["sessionToken"].as_str().unwrap().to_owned();
    env.clock.advance(MILLIS_PER_DAY - 1000);
    let r = env
        .bearer(web(), &token, Method::GET, "/v1/stores", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "a request keeps it alive");
    env.clock.advance(MILLIS_PER_DAY);
    let r = env
        .bearer(web(), &token, Method::GET, "/v1/stores", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated, "24 idle hours end it");
}

#[tokio::test]
async fn rate_limits() {
    let env = EdgeEnv::with(tight).await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    for _ in 0..2 {
        assert_eq!(
            env.bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
                .await
                .status,
            StatusCode::OK
        );
    }
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.error(), Code::RateLimited);
    assert!(r.headers.contains_key("retry-after"));
    // The socket takes from no bucket.
    for _ in 0..5 {
        assert_eq!(
            env.local(Method::GET, "/v1/memories", None).await.status,
            StatusCode::OK
        );
    }
    // Requests that do not pass the check share the fixed listener's bucket: here 3.
    let bad = format!("knoggin_live_{}", "A".repeat(43));
    assert_eq!(
        env.call(fixed(), Method::GET, "/healthz", None, &[])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        env.bearer(fixed(), &bad, Method::GET, "/v1/memories", None)
            .await
            .error(),
        Code::Unauthenticated
    );
    assert_eq!(
        env.call(fixed(), Method::GET, "/v1/memories", None, &[])
            .await
            .error(),
        Code::Unauthenticated
    );
    assert_eq!(
        env.call(fixed(), Method::GET, "/healthz", None, &[])
            .await
            .error(),
        Code::RateLimited
    );
    assert_eq!(
        env.bearer(fixed(), &bad, Method::GET, "/v1/memories", None)
            .await
            .error(),
        Code::RateLimited
    );
    // The web listener has no such bucket.
    assert_eq!(
        env.call(web(), Method::GET, "/healthz", None, &[])
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn each_bucket_runs_before_the_checks_after_it() {
    let env = EdgeEnv::with(tight).await;
    // The address bucket before the browser checks: a request the browser checks refuse
    // still takes from the fixed bucket (3 here), and an empty bucket answers before them.
    let cross_origin = [("origin", "http://evil.example")];
    for _ in 0..3 {
        let r = env
            .call(fixed(), Method::GET, "/healthz", None, &cross_origin)
            .await;
        assert_eq!(r.error(), Code::PermissionDenied);
    }
    let r = env
        .call(fixed(), Method::GET, "/healthz", None, &cross_origin)
        .await;
    assert_eq!(r.error(), Code::RateLimited);
    // The credential's bucket before the control-route check: an API key on a control
    // route spends its bucket (2 here).
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    for _ in 0..2 {
        let r = env
            .bearer(fixed(), &secret, Method::GET, "/v1/stores", None)
            .await;
        assert_eq!(r.error(), Code::PermissionDenied);
    }
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/stores", None)
        .await;
    assert_eq!(r.error(), Code::RateLimited);
}

#[tokio::test]
async fn a_cookie_does_not_get_around_the_fixed_listeners_bucket() {
    // Mode `none` ignores a cookie, so a request with only a cookie is charged to the
    // bucket of requests without a credential.
    let env = EdgeEnv::with(tight).await;
    let cookie = [("cookie", "knoggin_session=whatever")];
    for _ in 0..3 {
        let r = env
            .call(fixed(), Method::GET, "/healthz", None, &cookie)
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    for uri in ["/healthz", "/v1/memories", "/v1/stores"] {
        let r = env.call(fixed(), Method::GET, uri, None, &cookie).await;
        assert_eq!(r.error(), Code::RateLimited, "{uri}");
    }
}

#[tokio::test]
async fn export_with_the_store_parameter_and_the_caps() {
    let env = EdgeEnv::new().await;
    let app = env.app("Work notes").await;
    let r = env
        .local(Method::GET, &format!("/v1/export?store={app}"), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.bytes)
    );
    let date = knoggin_core::Timestamp::from_millis(env.clock.now())
        .utc_date()
        .unwrap();
    assert_eq!(
        r.headers["content-disposition"],
        format!("attachment; filename=\"knoggin-Work_notes-{date}.jsonl\"")
    );
    let (secret, _) = env.key(app, json!(["memory:read"]), 90).await;
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/export", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "a key exports its own store");
    let r = env
        .bearer(
            fixed(),
            &secret,
            Method::GET,
            &format!("/v1/export?store={app}"),
            None,
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    let (_, theirs) = env.other_user("bob").await;
    let r = env
        .local(Method::GET, &format!("/v1/export?store={theirs}"), None)
        .await;
    assert_eq!(r.error(), Code::NotFound);
    let r = env
        .call(
            knoggin_http::edge::Arrival::Socket,
            Method::GET,
            &format!("/v1/export?store={app}"),
            None,
            &[("knoggin-store", &app.to_string())],
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument);
    // Two exports held open; the third is rate_limited.
    let open = |store: StoreId| {
        let mut request = http::Request::builder()
            .uri(format!("/v1/export?store={store}"))
            .body(axum::body::Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(knoggin_http::edge::Arrival::Socket);
        tower::ServiceExt::oneshot(env.app.clone(), request)
    };
    let a = open(app).await.unwrap();
    let b = open(env.personal).await.unwrap();
    assert_eq!((a.status(), b.status()), (StatusCode::OK, StatusCode::OK));
    let r = env.local(Method::GET, "/v1/export", None).await;
    assert_eq!(r.error(), Code::RateLimited);
    drop((a, b));
    let r = env.local(Method::GET, "/v1/export", None).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn mode_routes_of_the_daemon() {
    let env = EdgeEnv::new().await;
    let s = env
        .local(
            Method::GET,
            &format!("/v1/stores/{}/status", env.personal),
            None,
        )
        .await;
    assert_eq!(s.json["state"], "parked", "{}", s.json);
    assert_eq!(s.json["model"]["state"], "ready");
    env.local(Method::POST, SAVE, save_body("open it")).await;
    let s = env
        .local(
            Method::GET,
            &format!("/v1/stores/{}/status", env.personal),
            None,
        )
        .await;
    assert_eq!(s.json["state"], "ready");
    assert_eq!(s.json["full"], false);
    assert!(s.json["embedding"]["total"].is_number());
    let a = env.local(Method::GET, "/v1/admin/status", None).await;
    assert_eq!(a.json["mode"], "local");
    assert_eq!(
        a.json["backends"],
        json!({ "stateDb": "local_file", "objectStorage": "local_dir", "keyProvider": "key_file", "launcher": "none" })
    );
    assert_eq!(a.json["users"], json!({ "total": 1, "deleting": 0 }));
    for field in [
        "storage",
        "containers",
        "pool",
        "rollout",
        "retireBefore",
        "imageDigest",
    ] {
        assert_eq!(a.json[field], Value::Null, "{field}");
    }
    assert!(a.json["dataDir"].is_string());
    // The old admin snapshot list is gone: the store's own list replaces it.
    let snaps = env
        .local(
            Method::GET,
            &format!("/v1/admin/stores/{}/snapshots", env.personal),
            None,
        )
        .await;
    assert_eq!(snaps.error(), Code::NotFound);
    // The Store shape reads the open store's count.
    let store = env
        .local(Method::GET, &format!("/v1/stores/{}", env.personal), None)
        .await;
    assert_eq!(store.json["memoryCount"], 1, "{}", store.json);
    let unknown = env.local(Method::GET, "/v1/nothing-here", None).await;
    assert_eq!(unknown.error(), Code::NotFound);
    let wrong = env.local(Method::PUT, "/v1/stores", None).await;
    assert_eq!(
        (wrong.status, wrong.json["error"]["code"].clone()),
        (StatusCode::METHOD_NOT_ALLOWED, json!("invalid_argument"))
    );
}

#[tokio::test]
async fn the_locked_router_answers_store_locked() {
    let app = locked_router(
        LockReason::MasterKeyMissing,
        "0.1.0".into(),
        "https://docs.example/docs".into(),
    );
    let call = |uri: &str| {
        let mut request = http::Request::builder()
            .uri(uri)
            .header("host", "127.0.0.1:7690")
            .body(axum::body::Body::empty())
            .unwrap();
        request.extensions_mut().insert(fixed());
        support::edge::send(&app, request)
    };
    let s = call("/v1/session").await;
    assert_eq!(s.error(), Code::StoreLocked);
    assert_eq!(s.json["error"]["reason"], "master_key_missing");
    assert_eq!(s.json["error"]["docsUrl"], "https://docs.example/docs");
    let m = call("/v1/memories").await;
    assert_eq!(m.error(), Code::StoreLocked);
    assert!(m.json["error"].get("docsUrl").is_none());
    assert_eq!(call("/healthz").await.json["status"], "ok");
    assert_eq!(call("/readyz").await.json, json!({ "status": "ready" }));
}

#[tokio::test]
async fn a_request_without_its_listeners_tag_is_internal() {
    let env = EdgeEnv::new().await;
    let request = http::Request::builder()
        .uri("/healthz")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(env.send(request).await.error(), Code::Internal);
}

#[tokio::test]
async fn the_mcp_endpoint_sits_behind_the_credential_check() {
    let env = EdgeEnv::new().await;
    let body = Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
    for uri in ["/mcp", "/mcp/plugin"] {
        let r = env
            .call(fixed(), Method::POST, uri, body.clone(), &[])
            .await;
        assert_eq!(r.error(), Code::Unauthenticated, "{uri}");
    }
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let r = env
        .bearer(fixed(), &secret, Method::POST, "/mcp", body.clone())
        .await;
    assert_ne!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        String::from_utf8_lossy(&r.bytes)
    );
    // The edge's way out keeps an MCP answer's JSON-RPC body, as the store layer's does.
    let auth = format!("Bearer {secret}");
    let r = env
        .call(
            fixed(),
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })),
            &[
                ("authorization", &auth),
                ("mcp-session-id", "no-such-session"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json["error"]["code"], -32600, "{}", r.json);
    assert_eq!(r.json["id"], 2);
    let r = env
        .call(
            fixed(),
            Method::POST,
            "/mcp",
            body,
            &[
                ("authorization", &format!("Bearer {secret}")),
                ("origin", "http://evil.example"),
            ],
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
}

/// A warm lease of `slot`, as a claim leaves it.
async fn warm_lease(env: &EdgeEnv, slot: knoggin_state::record::Slot) {
    let mut lease = knoggin_state::record::Lease::default();
    lease.generation = 1;
    lease.container_id = Some(Uuid::now_v7());
    lease.set_state(knoggin_state::record::LeaseState::Warm, env.clock.now());
    knoggin_state::Leases::new(env.db.clone())
        .put(slot, &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
}

async fn park_request(
    env: &EdgeEnv,
    slot: knoggin_state::record::Slot,
) -> Option<knoggin_state::record::ParkReason> {
    knoggin_state::Leases::new(env.db.clone())
        .get(slot)
        .await
        .unwrap()
        .and_then(|l| l.value.park_requested())
}

async fn isolate(env: &EdgeEnv, store: StoreId) {
    env.stores
        .update(env.user, store, |s| {
            s.isolated = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn deleting_an_isolated_app_parks_its_container() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = EdgeEnv::new().await;
    let x = env.app("Isolated").await;
    let normal = env.app("Normal").await;
    isolate(&env, x).await;
    for slot in [Slot::User(env.user), Slot::Store(x)] {
        warm_lease(&env, slot).await;
    }
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{x}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        park_request(&env, Slot::Store(x)).await,
        Some(ParkReason::Deleted)
    );
    assert_eq!(
        park_request(&env, Slot::User(env.user)).await,
        None,
        "the user's own container keeps serving"
    );
    // A normal app lives in the user's container, which is not parked for it.
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{normal}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(park_request(&env, Slot::User(env.user)).await, None);
}

#[tokio::test]
async fn deleting_the_account_parks_its_own_containers_only() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = EdgeEnv::new().await;
    let x = env.app("Isolated").await;
    let gone = env.app("Deleted earlier").await;
    isolate(&env, x).await;
    isolate(&env, gone).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{gone}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    env.clock.advance(1_000);
    // Someone else's app that this user may use, served by its own container.
    let elsewhere = Slot::Store(StoreId::from_uuid(Uuid::now_v7()));
    for slot in [
        Slot::User(env.user),
        Slot::Store(x),
        Slot::Store(gone),
        elsewhere,
    ] {
        warm_lease(&env, slot).await;
    }
    let r = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for slot in [Slot::User(env.user), Slot::Store(x)] {
        assert_eq!(
            park_request(&env, slot).await,
            Some(ParkReason::Deleted),
            "{slot}"
        );
    }
    // Not marked deleted in this call: these stay warm.
    for slot in [Slot::Store(gone), elsewhere] {
        assert_eq!(park_request(&env, slot).await, None, "{slot}");
    }
}

async fn set_holder(
    env: &EdgeEnv,
    store: StoreId,
    slot: knoggin_state::record::Slot,
    generation: u64,
) {
    env.stores
        .update(env.user, store, |s| {
            s.holder = Some(knoggin_state::record::Holder { slot, generation });
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

/// A store in the middle of a slot change: deleting it parks the container that still
/// holds it as well, while that container's lease is still the one that opened it.
#[tokio::test]
async fn deleting_an_app_in_the_middle_of_a_move_parks_its_holder() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = EdgeEnv::new().await;
    let (x, y) = (env.app("Moving").await, env.app("Moved long ago").await);
    for store in [x, y] {
        isolate(&env, store).await;
    }
    for slot in [Slot::User(env.user), Slot::Store(x), Slot::Store(y)] {
        warm_lease(&env, slot).await;
    }
    // Y was held by an older lease of the user's slot: that container is gone.
    set_holder(&env, y, Slot::User(env.user), 0).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{y}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(park_request(&env, Slot::User(env.user)).await, None);
    // X is still held by the user's current container.
    set_holder(&env, x, Slot::User(env.user), 1).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{x}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for slot in [Slot::Store(x), Slot::User(env.user)] {
        assert_eq!(
            park_request(&env, slot).await,
            Some(ParkReason::Deleted),
            "{slot}"
        );
    }
}

/// An account deletion that failed after marking the stores is tried again: the retry
/// parks the containers of every store marked with that deletion, not only the ones it
/// marks itself.
#[tokio::test]
async fn a_retried_account_deletion_parks_what_the_first_try_marked() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = EdgeEnv::new().await;
    let x = env.app("Isolated").await;
    isolate(&env, x).await;
    for slot in [Slot::User(env.user), Slot::Store(x)] {
        warm_lease(&env, slot).await;
    }
    // What a first try leaves when it fails before its park requests: the marks only.
    let at = env.clock.now();
    env.users
        .update(env.user, |u| {
            u.deleted_at_ms = Some(at);
            u.deleted_by = Some(knoggin_state::record::DeletedBy::Owner);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    for store in [env.personal, x] {
        env.stores
            .update(env.user, store, |s| {
                s.deleted_at_ms = Some(at);
                Ok::<_, knoggin_state::StateError>(())
            })
            .await
            .unwrap();
    }
    env.clock.advance(1_000);
    let r = env
        .local(
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for slot in [Slot::User(env.user), Slot::Store(x)] {
        assert_eq!(
            park_request(&env, slot).await,
            Some(ParkReason::Deleted),
            "{slot}"
        );
    }
}

/// The two items of a key made by `EdgeEnv::key`: its `key#` copy and its listing copy.
async fn key_items(
    env: &EdgeEnv,
    store: StoreId,
    id: Uuid,
) -> (knoggin_state::Item, knoggin_state::Item) {
    let listing = env
        .db
        .get(&format!("store-keys#{store}"), &id.to_string())
        .await
        .unwrap()
        .unwrap();
    let hash = listing.doc["hash"].as_str().unwrap().to_owned();
    let by_hash = env
        .db
        .get(&format!("key#{hash}"), "-")
        .await
        .unwrap()
        .unwrap();
    (by_hash, listing)
}

/// Writes `item` back as it is, past every typed helper: what whoever writes the database
/// directly can do.
async fn raw_put(env: &EdgeEnv, item: knoggin_state::Item) {
    env.db
        .write(vec![knoggin_state::Write::put(
            item,
            knoggin_state::Cond::Any,
        )])
        .await
        .unwrap();
}

#[tokio::test]
async fn a_key_whose_listing_copy_is_gone_stops_working() {
    let env = EdgeEnv::new().await;
    let (secret, key) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let (_, listing) = key_items(&env, env.personal, uuid(&key["id"])).await;
    env.db
        .write(vec![knoggin_state::Write::delete(
            listing.pk,
            listing.sk,
            knoggin_state::Cond::Any,
        )])
        .await
        .unwrap();
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
}

#[tokio::test]
async fn a_key_whose_copies_disagree_stops_working() {
    #[derive(Clone, Default)]
    struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let writer = sink.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let refusals = || {
        String::from_utf8(sink.0.lock().unwrap().clone())
            .unwrap()
            .matches("key_copies_disagree")
            .count()
    };
    let env = EdgeEnv::new().await;
    let app = env.app("notes").await;
    // Each change is made to the `key#` copy alone, as a forged or older copy would be.
    type Change = fn(&mut Value, StoreId);
    let changes: [(&str, Change); 6] = [
        ("store", |d, app| d["store_id"] = json!(app.to_string())),
        ("owner", |d, _| {
            d["user_id"] = json!(Uuid::now_v7().to_string())
        }),
        ("maker", |d, _| {
            d["created_by"] = json!(Uuid::now_v7().to_string())
        }),
        ("permissions", |d, _| {
            d["permissions"] = json!(["memory:read", "memory:write"]);
        }),
        ("expiry", |d, _| {
            d["key_expires_ms"] = json!(d["key_expires_ms"].as_i64().unwrap() + MILLIS_PER_DAY);
        }),
        ("revocation", |d, _| d["revoked_ms"] = Value::Null),
    ];
    for (what, change) in changes {
        let (secret, key) = env.key(env.personal, json!(["memory:read"]), 90).await;
        let id = uuid(&key["id"]);
        if what == "revocation" {
            // Revoked through the route, then the `key#` copy put back as it was before.
            let (before, _) = key_items(&env, env.personal, id).await;
            let r = env
                .local(
                    Method::DELETE,
                    &format!("/v1/stores/{}/keys/{id}", env.personal),
                    None,
                )
                .await;
            assert!(r.status.is_success(), "{}", r.json);
            raw_put(&env, before).await;
        } else {
            let (mut by_hash, _) = key_items(&env, env.personal, id).await;
            change(&mut by_hash.doc, app);
            raw_put(&env, by_hash).await;
        }
        let logged = refusals();
        let r = env
            .bearer(fixed(), &secret, Method::GET, "/v1/namespaces", None)
            .await;
        assert_eq!(r.error(), Code::Unauthenticated, "{what}");
        assert_eq!(
            refusals(),
            logged + 1,
            "{what}: logged as key_copies_disagree"
        );
    }
    // The listing copy changed instead, or its hash pointed at another key.
    let (secret, key) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let (_, mut listing) = key_items(&env, env.personal, uuid(&key["id"])).await;
    listing.doc["hash"] = json!("00".repeat(32));
    raw_put(&env, listing).await;
    let logged = refusals();
    let r = env
        .bearer(fixed(), &secret, Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    assert_eq!(refusals(), logged + 1);
}

#[tokio::test]
async fn the_twin_check_runs_once_a_day() {
    let env = EdgeEnv::new().await;
    let (secret, key) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let id = uuid(&key["id"]);
    let call = || env.bearer(fixed(), &secret, Method::GET, "/v1/namespaces", None);
    // The first use of the day compares the copies and records the day on both.
    assert_eq!(call().await.status, StatusCode::OK);
    let (by_hash, listing) = key_items(&env, env.personal, id).await;
    assert!(by_hash.doc["last_used_day"].is_string());
    assert_eq!(by_hash.doc["last_used_day"], listing.doc["last_used_day"]);
    // Later the same day the listing copy is not read: its loss shows only tomorrow.
    env.db
        .write(vec![knoggin_state::Write::delete(
            listing.pk,
            listing.sk,
            knoggin_state::Cond::Any,
        )])
        .await
        .unwrap();
    assert_eq!(call().await.status, StatusCode::OK);
    env.clock.advance(MILLIS_PER_DAY);
    assert_eq!(call().await.error(), Code::Unauthenticated);
}

#[tokio::test]
async fn the_session_tells_a_key_its_expiry_and_its_app() {
    let env = EdgeEnv::new().await;
    // A key of the personal store: `app` is null.
    let (secret, key) = env.key(env.personal, json!(["memory:read"]), 30).await;
    let s = env
        .bearer(fixed(), &secret, Method::GET, "/v1/session", None)
        .await;
    let c = &s.json["credential"];
    assert_eq!(c["kind"], "api_key");
    assert_eq!(c["expiresAt"], key["expiresAt"]);
    assert!(c["expiresAt"].is_string());
    assert_eq!(c["app"], Value::Null);
    assert!(
        c.as_object().unwrap().contains_key("app"),
        "present, and null"
    );
    assert_eq!(c["makerLeft"], false);
    // A key of an app: its name, not shared.
    let app = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "Research" })),
        )
        .await;
    assert_eq!(app.status, StatusCode::CREATED, "{}", app.json);
    let store = knoggin_core::StoreId::from_uuid(uuid(&app.json["id"]));
    let (secret, key) = env
        .key(store, json!(["memory:read", "memory:write"]), 90)
        .await;
    let s = env
        .bearer(fixed(), &secret, Method::GET, "/v1/session", None)
        .await;
    let c = &s.json["credential"];
    assert_eq!(c["expiresAt"], key["expiresAt"]);
    assert_eq!(c["app"], json!({ "name": "Research", "shared": false }));
    assert_eq!(c["makerLeft"], false);
    // Other credentials leave the three fields out.
    let s = env.local(Method::GET, "/v1/session", None).await;
    let c = s.json["credential"].as_object().unwrap();
    for field in ["expiresAt", "app", "makerLeft"] {
        assert!(!c.contains_key(field), "{field}");
    }
}

#[tokio::test]
async fn the_create_namespace_header_reaches_a_save_through_the_credential_check() {
    let env = EdgeEnv::new().await;
    let (secret, _) = env
        .key(env.personal, json!(["memory:read", "memory:write"]), 30)
        .await;
    let auth = format!("Bearer {secret}");
    let save = |create: Option<&'static str>, namespace: &'static str| {
        let mut headers = vec![("authorization", auth.as_str())];
        if let Some(v) = create {
            headers.push(("knoggin-create-namespace", v));
        }
        let body = json!({ "summary": "s", "namespace": namespace });
        let env = &env;
        async move {
            env.call(fixed(), Method::POST, SAVE, Some(body), &headers)
                .await
        }
    };
    // Without the header, or with `false`: no such namespace.
    for create in [None, Some("false")] {
        let r = save(create, "u-1").await;
        assert_eq!(r.error(), Code::NotFound, "{create:?}: {}", r.json);
        assert_eq!(r.json["error"]["field"], "namespace");
    }
    // A value other than true or false is refused on this route.
    let r = save(Some("yes"), "u-1").await;
    assert_eq!(r.error(), Code::InvalidArgument);
    assert_eq!(r.json["error"]["field"], "Knoggin-Create-Namespace");
    // With it: created and saved.
    let r = save(Some("true"), "u-1").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["namespace"], "u-1");
    let list = env
        .bearer(fixed(), &secret, Method::GET, "/v1/namespaces", None)
        .await;
    let names: Vec<&str> = list.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["default", "u-1"]);
}

#[tokio::test]
async fn session_has_null_addresses_without_a_listener() {
    let env = EdgeEnv::with(|c| c.own_url = None).await;
    let r = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["publicUrl"], Value::Null);
    assert_eq!(r.json["mcpUrl"], Value::Null);
    // `server.public_url` is the address whether the fixed listener is on or not.
    let env = EdgeEnv::with(|c| {
        c.own_url = None;
        c.public_url = Some("https://memory.example.com".into());
    })
    .await;
    let r = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["publicUrl"], "https://memory.example.com");
    assert_eq!(r.json["mcpUrl"], "https://memory.example.com/mcp");
}

#[tokio::test]
async fn key_socket_arrival_refuses_session_tokens_and_needs_a_credential() {
    let env = EdgeEnv::new().await;
    let key_socket = || Arrival::KeySocket;
    // No credential: every route but the open ones is unauthenticated, as on the fixed
    // listener, and the session route answers signed out.
    for (method, uri) in [
        (Method::POST, SAVE),
        (Method::GET, "/v1/memories"),
        (Method::GET, "/v1/stores"),
        (Method::GET, "/v1/admin/status"),
        (Method::DELETE, "/v1/account"),
        (Method::POST, "/v1/local/browser-code"),
    ] {
        let r = env.call(key_socket(), method.clone(), uri, None, &[]).await;
        assert_eq!(r.error(), Code::Unauthenticated, "{method} {uri}");
    }
    let r = env
        .call(key_socket(), Method::GET, "/v1/session", None, &[])
        .await;
    assert_eq!(r.json["signedIn"], false);
    assert_eq!(
        env.call(key_socket(), Method::GET, "/healthz", None, &[])
            .await
            .status,
        StatusCode::OK
    );
    // A local web session token works on the web listener only.
    let token = redeem(&env, &browser_code(&env).await).await.json["sessionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = env
        .bearer(web(), &token, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for uri in ["/v1/memories", "/v1/stores", "/v1/session"] {
        let r = env
            .bearer(key_socket(), &token, Method::GET, uri, None)
            .await;
        if uri == "/v1/session" {
            assert_eq!(r.json["signedIn"], false, "{}", r.json);
        } else {
            assert_eq!(r.error(), Code::Unauthenticated, "{uri}");
        }
    }
    // An API key reaches its own store and no control route.
    let app = env.app("Agent").await;
    let (secret, _) = env
        .key(app, json!(["memory:read", "memory:write"]), 90)
        .await;
    let saved = env
        .bearer(
            key_socket(),
            &secret,
            Method::POST,
            SAVE,
            save_body("from an agent"),
        )
        .await;
    assert_eq!(saved.status, StatusCode::CREATED, "{}", saved.json);
    let theirs = env
        .call(
            Arrival::Socket,
            Method::GET,
            "/v1/memories",
            None,
            &[("knoggin-store", &app.to_string())],
        )
        .await;
    assert_eq!(theirs.json["items"].as_array().unwrap().len(), 1);
    let mine = env.local(Method::GET, "/v1/memories", None).await;
    assert_eq!(mine.json["items"].as_array().unwrap().len(), 0);
    for (method, uri) in control_routes(&env, app) {
        let auth = format!("Bearer {secret}");
        let r = env
            .call(
                key_socket(),
                method.clone(),
                &uri,
                Some(json!({})),
                &[("authorization", &auth)],
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{method} {uri}");
    }
    let r = env
        .bearer(key_socket(), &secret, Method::GET, "/v1/session", None)
        .await;
    assert_eq!(r.json["credential"]["kind"], "api_key", "{}", r.json);
}

#[tokio::test]
async fn the_key_socket_serves_localhost_or_the_public_host() {
    let env = EdgeEnv::with(|c| c.public_url = Some("https://memory.example.com".into())).await;
    let (secret, _) = env.key(env.personal, json!(["memory:read"]), 90).await;
    let auth = format!("Bearer {secret}");
    let on = |host: &'static str| {
        let auth = auth.clone();
        let env = &env;
        async move {
            env.call(
                Arrival::KeySocket,
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("host", host)],
            )
            .await
        }
    };
    for host in [
        "localhost",
        "localhost:80",
        "memory.example.com",
        "memory.example.com:443",
    ] {
        assert_eq!(on(host).await.status, StatusCode::OK, "{host}");
    }
    for host in [
        "127.0.0.1",
        "localhost:7690",
        "[::1]",
        "evil.example",
        "memory.example.com:80",
    ] {
        assert_eq!(on(host).await.error(), Code::PermissionDenied, "{host}");
    }
    // A browser behind the tunnel: the public origin only.
    for (origin, served) in [
        ("https://memory.example.com", true),
        ("http://localhost", true),
        ("https://evil.example", false),
        ("http://127.0.0.1:7690", false),
    ] {
        let r = env
            .call(
                Arrival::KeySocket,
                Method::GET,
                "/v1/memories",
                None,
                &[("authorization", &auth), ("origin", origin)],
            )
            .await;
        assert_eq!(r.status == StatusCode::OK, served, "{origin}: {}", r.json);
    }
    // Requests without a credential share the fixed listener's bucket.
    let env = EdgeEnv::with(tight).await;
    for _ in 0..2 {
        let r = env
            .call(fixed(), Method::GET, "/v1/stores", None, &[])
            .await;
        assert_eq!(r.error(), Code::Unauthenticated);
    }
    let r = env
        .call(Arrival::KeySocket, Method::GET, "/v1/stores", None, &[])
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    let r = env
        .call(Arrival::KeySocket, Method::GET, "/v1/stores", None, &[])
        .await;
    assert_eq!(r.error(), Code::RateLimited);
}

/// The edge as a server's router runs it.
async fn server_env() -> EdgeEnv {
    EdgeEnv::with(|c| c.role = knoggin_http::edge::Role::Server).await
}

async fn record(env: &EdgeEnv, store: StoreId) -> knoggin_state::record::StoreRecord {
    env.stores.get(store).await.unwrap().unwrap().value
}

async fn patch(env: &EdgeEnv, store: StoreId, body: Value) -> support::Resp {
    env.local(Method::PATCH, &format!("/v1/stores/{store}"), Some(body))
        .await
}

const NEEDS_A_SERVER: &str = "Isolated apps need a Knoggin server. On this machine, run the agent \
                              under another OS account (see Apps and keys).";

#[tokio::test]
async fn a_local_install_refuses_isolated() {
    let env = EdgeEnv::new().await;
    let r = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "Agent", "isolated": true })),
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument, "{}", r.json);
    assert_eq!(r.json["error"]["message"], NEEDS_A_SERVER);
    assert_eq!(r.json["error"]["field"], "isolated");
    let list = env.local(Method::GET, "/v1/stores", None).await;
    assert_eq!(list.json["items"].as_array().unwrap().len(), 1, "no app");
    // `false` is what every local app is.
    let r = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "Agent", "isolated": false })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["isolated"], false);
    let app = StoreId::from_uuid(uuid(&r.json["id"]));
    let r = patch(&env, app, json!({ "isolated": true })).await;
    assert_eq!(r.error(), Code::InvalidArgument);
    assert_eq!(r.json["error"]["message"], NEEDS_A_SERVER);
    // Nothing of a refused change is written, not even a name sent with it.
    let r = patch(&env, app, json!({ "name": "Renamed", "isolated": true })).await;
    assert_eq!(r.error(), Code::InvalidArgument);
    let after = record(&env, app).await;
    assert!(!after.isolated);
    assert_eq!(after.name.expose(), "Agent");
    let r = patch(&env, app, json!({ "isolated": false })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["isolated"], false);
}

#[tokio::test]
async fn the_personal_store_cannot_be_isolated() {
    for env in [server_env().await, EdgeEnv::new().await] {
        for isolated in [true, false] {
            let r = patch(&env, env.personal, json!({ "isolated": isolated })).await;
            assert_eq!(r.error(), Code::InvalidArgument, "{isolated}: {}", r.json);
            assert_eq!(r.json["error"]["field"], "isolated");
        }
        let personal = record(&env, env.personal).await;
        assert!(!personal.isolated);
        assert_eq!(personal.slot(), knoggin_state::record::Slot::User(env.user));
    }
}

#[tokio::test]
async fn store_views_show_isolated() {
    use knoggin_state::record::Slot;
    let env = server_env().await;
    let r = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "Untrusted", "isolated": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["isolated"], true);
    let x = StoreId::from_uuid(uuid(&r.json["id"]));
    assert_eq!(record(&env, x).await.slot(), Slot::Store(x));
    let normal = env.app("Normal").await;
    let list = env.local(Method::GET, "/v1/stores", None).await;
    let shown: Vec<(&str, &Value)> = list.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), &s["isolated"]))
        .collect();
    assert_eq!(
        shown,
        [
            ("Personal", &json!(false)),
            ("Normal", &json!(false)),
            ("Untrusted", &json!(true))
        ]
    );
    let one = env
        .local(Method::GET, &format!("/v1/stores/{x}"), None)
        .await;
    assert_eq!(one.json["isolated"], true);
    // Off again, and a rename with the setting in one request.
    let r = patch(&env, x, json!({ "isolated": false })).await;
    assert_eq!(r.json["isolated"], false, "{}", r.json);
    assert_eq!(record(&env, x).await.slot(), Slot::User(env.user));
    let r = patch(
        &env,
        normal,
        json!({ "name": "Now isolated", "isolated": true }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["name"], &r.json["isolated"]),
        (&json!("Now isolated"), &json!(true))
    );
    assert!(record(&env, normal).await.isolated);
    // A rename alone keeps the setting.
    let r = patch(&env, normal, json!({ "name": "Renamed" })).await;
    assert_eq!(r.json["isolated"], true);
    for bad in [json!({ "isolated": "yes" }), json!({ "colour": "red" })] {
        let r = patch(&env, normal, bad.clone()).await;
        assert_eq!(r.error(), Code::InvalidArgument, "{bad}");
    }
    // Sharing needs sign-in, which this server has off.
    let r = patch(&env, normal, json!({ "shared": true })).await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "sharing_unavailable");
}

#[tokio::test]
async fn a_shared_app_keeps_its_container_whatever_isolated_says() {
    use knoggin_state::record::Slot;
    let env = server_env().await;
    let app = env.app("Team").await;
    env.stores
        .update(env.user, app, |s| {
            s.shared = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    for isolated in [true, false] {
        let r = patch(&env, app, json!({ "isolated": isolated })).await;
        assert_eq!(r.error(), Code::Conflict, "{isolated}: {}", r.json);
        assert_eq!(
            r.json["error"]["message"],
            "A shared app always has its own container."
        );
    }
    // The stored value is kept, whichever it is.
    let after = record(&env, app).await;
    assert_eq!((after.isolated, after.slot()), (false, Slot::Store(app)));
    isolate(&env, app).await;
    let r = patch(&env, app, json!({ "isolated": false })).await;
    assert_eq!(r.error(), Code::Conflict);
    assert!(record(&env, app).await.isolated);
    let r = patch(&env, app, json!({ "name": "Team notes" })).await;
    assert_eq!(r.status, StatusCode::OK, "a rename alone goes through");
}

#[tokio::test]
async fn only_the_owner_changes_isolated() {
    let env = server_env().await;
    let (bob, _) = env.other_user("bob").await;
    let theirs = StoreId::from_uuid(Uuid::now_v7());
    env.stores
        .create_app(
            bob,
            knoggin_state::NewStore {
                id: theirs,
                name: knoggin_core::Sensitive::new("Bob's agent".into()),
            },
            env.clock.now(),
        )
        .await
        .unwrap();
    for isolated in [true, false] {
        let r = patch(&env, theirs, json!({ "isolated": isolated })).await;
        assert_eq!(r.error(), Code::NotFound, "{isolated}: {}", r.json);
    }
    let after = record(&env, theirs).await;
    assert!(!after.isolated);
    assert_eq!(after.slot(), knoggin_state::record::Slot::User(bob));
}

/// An app made isolated, and a rename that changes the setting, are each one write: no
/// failure part way leaves an app with its name but without the setting asked for.
#[tokio::test]
async fn a_name_and_the_isolated_setting_are_written_together() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = server_env().await;
    let asked = record_asks(&env);
    let stores = &env.stores;
    let version = move |store| async move { stores.get(store).await.unwrap().unwrap().version };
    let plain = env.app("Plain").await;
    let r = env
        .local(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "Untrusted", "isolated": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let x = StoreId::from_uuid(uuid(&r.json["id"]));
    assert_eq!(version(x).await, version(plain).await, "made in one write");
    assert!(record(&env, x).await.isolated);

    warm_lease(&env, Slot::User(env.user)).await;
    set_holder(&env, plain, Slot::User(env.user), 1).await;
    let before = version(plain).await;
    let r = patch(&env, plain, json!({ "name": "Renamed", "isolated": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let after = record(&env, plain).await;
    assert_eq!(
        (after.name.expose().as_str(), after.isolated),
        ("Renamed", true)
    );
    assert_eq!(version(plain).await, before + 1, "renamed in one write");
    assert_eq!(
        *asked.lock().unwrap(),
        [(Slot::User(env.user), ParkReason::Moved)]
    );

    // A change refused inside the write renames nothing.
    let r = env
        .stores
        .rename_with(
            env.user,
            plain,
            knoggin_core::Sensitive::new("Refused".into()),
            |_| Err::<(), _>(knoggin_state::StateError::Invalid("refused")),
            |_, _| Ok(Vec::new()),
        )
        .await;
    assert!(r.is_err());
    assert_eq!(record(&env, plain).await.name.expose(), "Renamed");
    // A name that another app has, with the setting: neither changes.
    let r = patch(
        &env,
        plain,
        json!({ "name": "untrusted", "isolated": false }),
    )
    .await;
    assert_eq!(r.error(), Code::AlreadyExists, "{}", r.json);
    let after = record(&env, plain).await;
    assert_eq!(
        (after.name.expose().as_str(), after.isolated),
        ("Renamed", true)
    );
}

/// What the router's fleet is asked to park, by slot and reason.
type Asked = Arc<
    std::sync::Mutex<
        Vec<(
            knoggin_state::record::Slot,
            knoggin_state::record::ParkReason,
        )>,
    >,
>;

fn record_asks(env: &EdgeEnv) -> Asked {
    let asked: Asked = Arc::default();
    let seen = asked.clone();
    env.edge
        .set_ask_park(Arc::new(move |slot, reason, _recorded| {
            seen.lock().unwrap().push((slot, reason));
            Box::pin(async {})
        }));
    asked
}

/// Turning the setting on or off asks the container that last opened the app to park at
/// once, while that container's lease still has the holder's generation; the app's next
/// open, from its new slot, then need not wait for it.
#[tokio::test]
async fn changing_isolated_asks_the_holder_to_park() {
    use knoggin_state::record::{ParkReason, Slot};
    let env = server_env().await;
    let asked = record_asks(&env);
    let (on, off, stale, parked) = (
        env.app("Turned on").await,
        env.app("Turned off").await,
        env.app("Held long ago").await,
        env.app("Held by a parked container").await,
    );
    for store in [off, stale, parked] {
        isolate(&env, store).await;
    }
    for slot in [Slot::User(env.user), Slot::Store(off), Slot::Store(stale)] {
        warm_lease(&env, slot).await;
    }
    let mut lease = knoggin_state::record::Lease::default();
    lease.generation = 1;
    lease.set_state(knoggin_state::record::LeaseState::Parked, env.clock.now());
    knoggin_state::Leases::new(env.db.clone())
        .put(Slot::Store(parked), &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
    set_holder(&env, on, Slot::User(env.user), 1).await;
    set_holder(&env, off, Slot::Store(off), 1).await;
    // An older lease of the app's own slot opened it; that container is gone.
    set_holder(&env, stale, Slot::Store(stale), 0).await;
    set_holder(&env, parked, Slot::Store(parked), 1).await;
    for (store, isolated) in [(on, true), (off, false), (stale, false), (parked, false)] {
        let r = patch(&env, store, json!({ "isolated": isolated })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    assert_eq!(
        *asked.lock().unwrap(),
        [
            (Slot::User(env.user), ParkReason::Moved),
            (Slot::Store(off), ParkReason::Moved)
        ]
    );
}

/// Setting the value a store already has moves nothing and parks nothing, and neither does
/// a change back before any container opened the store in its new place.
#[tokio::test]
async fn an_unchanged_setting_parks_nothing() {
    use knoggin_state::record::Slot;
    let env = server_env().await;
    let asked = record_asks(&env);
    let app = env.app("Steady").await;
    warm_lease(&env, Slot::User(env.user)).await;
    set_holder(&env, app, Slot::User(env.user), 1).await;
    let r = patch(&env, app, json!({ "isolated": false })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(asked.lock().unwrap().is_empty());
    // On, then off again while the user's container still holds it: only the first
    // change moves it.
    for isolated in [true, false] {
        let r = patch(&env, app, json!({ "isolated": isolated })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    assert_eq!(asked.lock().unwrap().len(), 1);
}

/// The daemon's real routes, walked: every method of every route that names a store by
/// its ID has a row in the role table, every row is a route the daemon serves, the store
/// layer's routes are exactly the routes with no store ID it serves, and the edge serves
/// the other routes with no store ID.
#[tokio::test]
async fn every_store_route_states_a_role() {
    use knoggin_http::edge::access::{ROLES, SELECTED, SELECTED_HERE, names_a_store, role_of};
    use knoggin_http::testing::{allowed_methods, path_of, route_patterns};

    let env = EdgeEnv::new().await;
    let patterns = route_patterns(&env.app);
    let mut served = Vec::new();
    for pattern in patterns.iter().filter(|p| names_a_store(p)) {
        // The socket passes the check; the method router then names what it serves.
        let r = env.local(Method::TRACE, &path_of(pattern), None).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{pattern}");
        for method in allowed_methods(&r.headers) {
            served.push((method, pattern.clone()));
        }
    }
    for (method, pattern) in &served {
        assert!(
            role_of(method, pattern).is_some(),
            "{method} {pattern} has no row in the role table"
        );
    }
    assert!(
        served
            .iter()
            .any(|(m, p)| m == "GET" && p == "/v1/stores/{id}/snapshots"),
        "the store snapshot list is served"
    );
    assert!(
        !served
            .iter()
            .any(|(m, p)| m == "GET" && p == "/v1/admin/stores/{id}/snapshots"),
        "the old admin-only snapshot list was replaced"
    );
    for (method, pattern, _, _) in ROLES {
        assert!(
            served.iter().any(|(m, p)| m == method && p == pattern),
            "{method} {pattern} is in the role table but not served"
        );
    }
    let mut selected: Vec<String> = SELECTED.iter().map(|p| (*p).to_owned()).collect();
    selected.sort();
    assert_eq!(route_patterns(&store_layer(env.host.clone())), selected);
    for pattern in selected
        .iter()
        .map(String::as_str)
        .chain(SELECTED_HERE.iter().copied())
    {
        assert!(patterns.iter().any(|p| p == pattern), "{pattern}");
    }
    assert!(
        patterns.len() > selected.len() + SELECTED_HERE.len() + served.len(),
        "the walk found the control routes too: {patterns:?}"
    );
}

/// The owner on the socket gets through the store check on every route of the role table.
#[tokio::test]
async fn the_owner_on_the_socket_reaches_every_store_route() {
    use knoggin_http::edge::access::ROLES;

    let env = EdgeEnv::new().await;
    let app = env.app("Work").await;
    for (method, pattern, _, _) in ROLES {
        let path = pattern
            .replace("{id}", &app.to_string())
            .replace("{keyId}", &Uuid::now_v7().to_string());
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        // A body the handler accepts, so that the request reaches the store check.
        let body = match (&method, pattern.ends_with("/keys")) {
            (&Method::POST, true) => Some(json!({ "name": "agent" })),
            (&Method::POST | &Method::PATCH, false) => Some(json!({})),
            _ => None,
        };
        let r = env.local(method.clone(), &path, body).await;
        assert!(
            !(r.status == StatusCode::NOT_FOUND && r.json["error"]["message"] == "No such store")
                && r.status != StatusCode::FORBIDDEN,
            "{method} {path}: {}",
            r.json
        );
    }
}

/// Sets a store record's size fields through the state layer.
async fn sized(env: &EdgeEnv, store: StoreId, sizes: (u64, u64, u64), shared: bool) {
    env.stores
        .update(env.user, store, |r| {
            (r.snapshot_bytes, r.reserved_bytes, r.kept_bytes) = sizes;
            r.shared = shared;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_session_reports_the_callers_own_usage() {
    let off = EdgeEnv::new().await;
    let r = off.local(Method::GET, "/v1/session", None).await;
    assert_eq!(
        r.json["quota"],
        Value::Null,
        "no cap on a daemon by default"
    );

    let env = EdgeEnv::with(|c| c.stored_bytes_per_user = Some(10 << 20)).await;
    sized(&env, env.personal, (1_000, 500, 0), false).await;
    let app = env.app("notes").await;
    sized(&env, app, (2_000, 0, 7), false).await;
    // A shared app counts only toward its own allowance.
    let shared = env.app("team").await;
    sized(&env, shared, (4_000, 0, 0), true).await;
    let r = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(
        r.json["quota"],
        json!({ "limitBytes": 10 << 20, "usedBytes": 3_507 }),
        "reserved room and kept snapshots count"
    );
}

#[tokio::test]
async fn a_shared_apps_row_reports_its_own_usage() {
    let env = EdgeEnv::with(|c| {
        c.stored_bytes_per_user = Some(10 << 20);
        c.stored_bytes_per_shared_app = Some(5 << 20);
    })
    .await;
    let app = env.app("notes").await;
    sized(&env, app, (2_000, 0, 0), false).await;
    let shared = env.app("team").await;
    sized(&env, shared, (4_000, 100, 10), true).await;
    let r = env.local(Method::GET, "/v1/stores", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let row = |id: StoreId| {
        r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id.to_string())
            .unwrap()
            .clone()
    };
    assert_eq!(row(app)["snapshotBytes"], 2_000);
    assert!(row(app).get("quota").is_none(), "{}", row(app));
    assert_eq!(row(shared)["snapshotBytes"], 4_000);
    assert_eq!(
        row(shared)["quota"],
        json!({ "limitBytes": 5 << 20, "usedBytes": 4_110 })
    );
    assert_eq!(row(env.personal)["snapshotBytes"], 0);
}

#[tokio::test]
async fn deleting_a_store_clears_its_reservation() {
    let env = EdgeEnv::with(|c| c.stored_bytes_per_user = Some(10 << 20)).await;
    let app = env.app("notes").await;
    sized(&env, app, (100, 700, 0), false).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/stores/{app}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let record = env
        .stores
        .get_of(env.user, app)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!((record.snapshot_bytes, record.reserved_bytes), (100, 0));
    let session = env.local(Method::GET, "/v1/session", None).await;
    assert_eq!(
        session.json["quota"]["usedBytes"], 100,
        "counted until erased"
    );
}
