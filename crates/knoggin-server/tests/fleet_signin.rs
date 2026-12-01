// SPDX-License-Identifier: AGPL-3.0-only
//! The sign-in tests that name the router: an access token's reach on a server, the browser checks
//! on the router, and the router's start-up guards, against the test issuer, with routers started
//! through `router::run_router` and real containers behind them.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod fleet_support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleet_support::{Deployment, Logs, eventually, json, save};
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_http::edge::AuthMode;
use knoggin_server::provider_events::ProviderEvents;
use knoggin_server::reconcile::Reconciler;
use knoggin_server::settings::{ProviderEventsSettings, SecretText};
use knoggin_state::record::{DeletedBy, LeaseState, ParkReason, Permission, Slot};
use knoggin_state::{ApiKeys, Meta, NewApiKey, NewStore, NewUser};
use reqwest::Method;

#[tokio::test]
async fn an_access_token_reaches_memories_and_the_session_route_only() {
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    // An admin by email still gets no control or admin route with a token.
    let token = d.token(&r.url, "admin");
    assert_eq!(save(&r, Some(&token), "through a token").await.0, 201);
    let (status, v) = json(
        r.req(Method::GET, "/v1/session")
            .bearer_auth(&token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((status, v["signedIn"].as_bool()), (200, Some(true)));
    assert_eq!(v["credential"]["kind"], "oauth");
    for (m, path) in [
        (Method::GET, "/v1/stores"),
        (Method::POST, "/v1/stores"),
        (Method::GET, "/v1/admin/status"),
        (Method::GET, "/v1/users"),
        (Method::DELETE, "/v1/account"),
    ] {
        let mut b = r.req(m.clone(), path).bearer_auth(&token);
        if m == Method::POST {
            b = b.json(&serde_json::json!({ "name": "x" }));
        }
        let (status, v) = json(b.send().await.unwrap()).await;
        assert_eq!(
            (status, v["error"]["code"].as_str()),
            (403, Some("permission_denied")),
            "{m} {path}"
        );
    }
    // Without a token: the challenge, and no container is woken.
    let launched = d.launcher.handles().len();
    let answer = r.req(Method::GET, "/v1/memories").send().await.unwrap();
    assert_eq!(answer.status(), 401);
    assert!(answer.headers().contains_key("www-authenticate"));
    assert_eq!(d.launcher.handles().len(), launched);
}

#[tokio::test]
async fn the_browser_checks_hold_on_the_router() {
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    let token = d.token(&r.url, "carol");
    let get = || r.req(Method::GET, "/v1/memories").bearer_auth(&token);
    let code = |resp: reqwest::Response| async move { json(resp).await.1["error"]["code"].clone() };
    assert_eq!(
        code(
            get()
                .header("origin", "https://evil.example")
                .send()
                .await
                .unwrap()
        )
        .await,
        "permission_denied"
    );
    assert_eq!(
        code(
            get()
                .header("sec-fetch-site", "cross-site")
                .send()
                .await
                .unwrap()
        )
        .await,
        "permission_denied"
    );
    assert_eq!(
        code(get().header("host", "evil.example").send().await.unwrap()).await,
        "permission_denied"
    );
    for name in [
        "knoggin-permissions",
        "Knoggin-User-Id",
        "KNOGGIN-STORE-ID",
        "knoggin-credential-kind",
    ] {
        assert_eq!(
            code(get().header(name, "x").send().await.unwrap()).await,
            "invalid_argument",
            "{name}"
        );
    }
    let twice = get()
        .header("knoggin-user-id", "a")
        .header("knoggin-user-id", "b")
        .send()
        .await
        .unwrap();
    assert_eq!(code(twice).await, "invalid_argument");
    let options = r.req(Method::OPTIONS, "/v1/memories").send().await.unwrap();
    assert_eq!(options.status(), 403);
    let form = r
        .req(Method::POST, "/v1/memories")
        .bearer_auth(&token)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("summary=x")
        .send()
        .await
        .unwrap();
    assert_eq!(code(form).await, "invalid_argument");
    // Health checks answer whatever the Host says.
    let health = r
        .req(Method::GET, "/healthz")
        .header("host", "10.9.9.9")
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    // Every answer carries the browser headers.
    let ok = get().send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.headers()["x-content-type-options"], "nosniff");
    assert_eq!(ok.headers()["x-frame-options"], "DENY");
    assert_eq!(ok.headers()["cache-control"], "no-store");
}

#[tokio::test]
async fn the_routers_start_up_guards() {
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    assert_eq!(save(&r, Some(&d.token(&r.url, "dave")), "x").await.0, 201);
    let logs = Logs::capture();
    // Each refusal exits 1 and logs the guard that refused.
    let refused = |result: Result<_, i32>, why: &str| {
        assert_eq!(result.err(), Some(1), "{why}");
        let log = logs.take();
        assert!(log.contains("the router refuses to start"), "{log}");
        assert!(log.contains(why), "expected {why:?} in {log}");
    };
    // Sign-in off over a database that holds another user than the local one.
    let none = d
        .router_with("0.1.0", |t| {
            t.edge.auth_mode = AuthMode::None;
            t.edge.oauth = None;
        })
        .await;
    refused(
        none,
        "sign-in is off, but the state database holds 1 users besides the local one",
    );
    // An `http` public address outside test mode, in both modes.
    for oauth in [true, false] {
        let plain = d
            .router_with("0.1.0", |t| {
                t.edge.test_mode = false;
                if !oauth {
                    t.edge.auth_mode = AuthMode::None;
                    t.edge.oauth = None;
                }
            })
            .await;
        refused(plain, "server.public_url must be https");
    }
    // One host: no trusted proxy, or one inside the user network.
    let bare = d
        .router_with("0.1.0", |t| t.settings.trusted_proxies.clear())
        .await;
    refused(bare, "on one host server.trusted_proxies must name");
    let overlap = d
        .router_with("0.1.0", |t| {
            t.settings.trusted_proxies = vec!["127.0.0.9/32".parse().unwrap()];
        })
        .await;
    refused(
        overlap,
        "server.trusted_proxies must not overlap containers.user_net_cidr",
    );
    // Both admin emails and an email claim.
    let both = d
        .router_with("0.1.0", |t| {
            t.edge.oauth.as_mut().unwrap().email_claim = Some("email".into());
        })
        .await;
    refused(
        both,
        "auth.admin_emails and auth.email_claim cannot both be set",
    );
    // Sign-in on with no allow-list and open sign-up not chosen.
    let nobody = d
        .router_with("0.1.0", |t| {
            t.edge.oauth.as_mut().unwrap().allowed_email_domains.clear();
        })
        .await;
    refused(
        nobody,
        "sign-in is on but nobody may use it: set auth.allowed_emails or auth.allowed_email_domains, or set auth.open_sign_up = true",
    );
    // Open sign-up together with an allow-list.
    let both = d
        .router_with("0.1.0", |t| {
            t.edge.oauth.as_mut().unwrap().open_sign_up = true;
        })
        .await;
    refused(
        both,
        "auth.open_sign_up = true and an allow-list cannot both be set",
    );
    // The provider's event sync names people by their sign-in subject: sign-in must be on.
    let off = Deployment::new(false).await;
    let sync = off
        .router_with("0.1.0", |t| {
            t.settings.provider_events = Some(ProviderEventsSettings {
                api_key: SecretText::new("sk_test"),
                api_url: "http://127.0.0.1:1".into(),
            });
        })
        .await;
    refused(sync, "auth.workos_api_key needs auth.mode = \"oauth\"");
}

/// A stub of WorkOS's `GET /events` that names `subject` as deleted once, then nothing.
async fn workos_stub(subject: &'static str) -> String {
    let app = axum::Router::new().route(
        "/events",
        axum::routing::get(
            move |q: axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                let data = if q.contains_key("after") {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{
                        "event": "user.deleted",
                        "id": "event_01H2GNQD5B6FYN8XKB0VTJ1W2Q",
                        "data": { "object": "user", "id": subject, "email": "dora@test.example" },
                        "created_at": "2023-11-18T04:18:13.126Z",
                        "context": {}
                    }])
                };
                axum::Json(serde_json::json!({
                    "object": "list",
                    "data": data,
                    "list_metadata": { "after": null }
                }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_removal_through_the_providers_events_parks_the_persons_containers() {
    const LIMIT: Duration = Duration::from_secs(20);
    let d = Deployment::new(true).await;
    let r = d.router("0.1.0").await;
    // Dora's own container, and the container of her isolated app.
    let token = d.token(&r.url, "dora");
    assert_eq!(save(&r, Some(&token), "personal").await.0, 201);
    let user = d.user_of("dora").await;
    let fields = Arc::new(Meta::new(d.db.clone()).field_keys(&*d.keys).await.unwrap());
    let stores = d.stores().await;
    let app = StoreId::from_uuid(uuid::Uuid::now_v7());
    stores
        .create_app(
            user,
            NewStore {
                id: app,
                name: Sensitive::new("Isolated".into()),
            },
            (d.clock)(),
        )
        .await
        .unwrap();
    stores
        .update(user, app, |s| {
            s.isolated = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let (secret, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    ApiKeys::new(d.db.clone(), fields.clone())
        .create(
            user,
            user,
            app,
            NewApiKey {
                id: uuid::Uuid::now_v7(),
                hash,
                prefix,
                key_expires_ms: (d.clock)() + 86_400_000,
            },
            Sensitive::new("agent".into()),
            vec![Permission::Read, Permission::Write],
            (d.clock)(),
        )
        .await
        .unwrap();
    assert_eq!(save(&r, Some(&secret), "in the app").await.0, 201);
    for slot in [Slot::User(user), Slot::Store(app)] {
        assert_eq!(d.lease_of(slot).await.state, LeaseState::Warm, "{slot}");
    }
    // WorkOS says she was deleted; the sync removes her and asks both containers to park.
    let issuer = d.issuer.as_ref().unwrap().url().to_owned();
    ProviderEvents::new(
        &ProviderEventsSettings {
            api_key: SecretText::new("sk_test"),
            api_url: workos_stub("dora").await,
        },
        issuer,
        true,
        d.db.clone(),
        fields,
        5,
        d.clock.clone(),
    )
    .unwrap()
    .pass()
    .await;
    let removed = d.users().await.get(user).await.unwrap().unwrap().value;
    assert_eq!(removed.deleted_by, Some(DeletedBy::Admin));
    for slot in [Slot::User(user), Slot::Store(app)] {
        assert_eq!(
            d.lease_of(slot).await.park_requested(),
            Some(ParkReason::Deleted),
            "{slot}"
        );
    }
    // The leader's next pass delivers the park requests.
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    let mut pass = Reconciler::default();
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    for slot in [Slot::User(user), Slot::Store(app)] {
        assert!(
            eventually(LIMIT, || async {
                d.lease_of(slot).await.state == LeaseState::Parked
            })
            .await,
            "{slot} parked"
        );
    }
    for credential in [&token, &secret] {
        let (status, v) = save(&r, Some(credential), "after").await;
        assert_eq!(
            (status, v["error"]["reason"].as_str()),
            (403, Some("account_removed")),
            "{v}"
        );
    }
}

/// With a WorkOS API key, the router's own reconcile loop runs the sync: a person deleted
/// there is removed with nothing else asking.
#[tokio::test]
async fn a_router_with_a_workos_key_removes_the_people_deleted_there() {
    let d = Deployment::new(true).await;
    let erin = UserId::from_uuid(uuid::Uuid::now_v7());
    d.users()
        .await
        .create(
            NewUser {
                id: erin,
                issuer: d.issuer.as_ref().unwrap().url().to_owned(),
                subject: Sensitive::new("erin".into()),
                email: Some(Sensitive::new("erin@test.example".into())),
                email_verified: true,
                name: None,
            },
            NewStore {
                id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                name: Sensitive::new("Personal".into()),
            },
            (d.clock)(),
        )
        .await
        .unwrap();
    let api_url = workos_stub("erin").await;
    let _r = d
        .router_with("0.1.0", |t| {
            t.settings.provider_events = Some(ProviderEventsSettings {
                api_key: SecretText::new("sk_test"),
                api_url,
            });
        })
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(20), || async {
            d.users()
                .await
                .get(erin)
                .await
                .unwrap()
                .unwrap()
                .value
                .deleted_by
                == Some(DeletedBy::Admin)
        })
        .await,
        "the router's first pass removed her"
    );
}

#[tokio::test]
async fn a_router_with_open_sign_up_warns_at_every_start() {
    let d = Deployment::new(true).await;
    let logs = Logs::capture();
    let r = d
        .router_with("0.1.0", |t| {
            let o = t.edge.oauth.as_mut().unwrap();
            o.allowed_email_domains.clear();
            o.open_sign_up = true;
        })
        .await
        .unwrap();
    let log = logs.take();
    assert!(
        log.contains("WARN")
            && log.contains(
                "auth.open_sign_up is on: everyone your identity provider admits gets an account and a container"
            ),
        "{log}"
    );
    drop(r);
}

#[tokio::test]
async fn a_router_with_sign_in_off_warns_at_every_start() {
    let d = Deployment::new(false).await;
    let logs = Logs::capture();
    let _r = d.router("0.1.0").await;
    let log = logs.take();
    assert!(
        log.contains("WARN")
            && log.contains("anyone who can reach this server can read and write its memories"),
        "{log}"
    );
}

#[tokio::test]
async fn a_router_that_cannot_reach_its_provider_exits_1_after_the_limit_and_never_listens() {
    // The limit is 60 seconds; this test shortens it to 2.
    const LIMIT: Duration = Duration::from_secs(2);
    let d = Deployment::new(true).await;
    let logs = Logs::capture();
    let public = Arc::new(Mutex::new(None));
    let seen = public.clone();
    let started = Instant::now();
    let probe = async {
        // While discovery is tried, nothing listens yet: no connection is accepted (it is
        // refused, or on macOS left unanswered).
        let mut tries = 0;
        while started.elapsed() < LIMIT - Duration::from_millis(500) {
            let addr = *seen.lock().unwrap();
            if let Some(addr) = addr {
                let connect = tokio::net::TcpStream::connect(addr);
                let accepted = tokio::time::timeout(Duration::from_millis(200), connect).await;
                assert!(
                    !matches!(accepted, Ok(Ok(_))),
                    "the public listener accepted before the start-up steps were done"
                );
                tries += 1;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tries
    };
    let (result, tries) = tokio::join!(
        d.router_with("0.1.0", |t| {
            t.edge.oauth.as_mut().unwrap().issuer = "http://127.0.0.1:1".into();
            t.timing.discovery = LIMIT;
            *public.lock().unwrap() = Some(t.public);
        }),
        probe
    );
    assert_eq!(result.err(), Some(1));
    assert!(tries >= 3, "{tries}");
    let took = started.elapsed();
    assert!(
        took >= LIMIT && took < LIMIT + Duration::from_secs(3),
        "{took:?}"
    );
    let log = logs.take();
    assert!(
        log.contains("the identity provider could not be reached in 2 seconds"),
        "{log}"
    );
}

#[tokio::test]
async fn a_router_with_sign_in_off_starts_and_serves_the_one_user() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    assert_eq!(save(&r, None, "open").await.0, 201);
    let (status, v) = json(r.req(Method::GET, "/v1/session").send().await.unwrap()).await;
    assert_eq!((status, v["auth"].as_str()), (200, Some("none")));
}
