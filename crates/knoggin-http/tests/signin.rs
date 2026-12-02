// SPDX-License-Identifier: AGPL-3.0-only
//! Sign-in: access tokens, their reach, web sign-in and cookie sessions, users and admins,
//! a local install with sign-in on, and the browser checks, all in one process against the
//! edge layer with the test issuer. A server is the edge in the router's role on its public
//! listener; the router itself (`knoggin-server`) is not in these tests.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::{HeaderValue, Method, Request, StatusCode, header};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use knoggin_core::Sensitive;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_http::edge::{
    Arrival, AuthMode, EdgeConfig, EdgeParts, EdgeState, OauthConfig, Rate, Role, edge_layer,
};
use knoggin_http::error::Code;
use knoggin_http::local::{LocalState, mode_routes};
use knoggin_http::store_layer;
use knoggin_http::testing::issuer::{TEST_SECRET, TestIssuer};
use knoggin_state::record::{AppAction, AppEvent, Member, MemberRole};
use serde_json::{Value, json};
use support::Resp;
use support::edge::{EdgeEnv, PORT, send};

const PUBLIC: &str = "https://memory.example.test";
const CLIENT: &str = "web-client";
const HOUR: i64 = 3_600_000;

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A token made by hand: any header, any claims, a junk signature.
fn forged(header: Value, claims: &Value) -> String {
    let part = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.c2ln", part(&header), part(claims))
}

/// As the router's start-up rule requires, never an allow-list and open sign-up together:
/// a list a test sets closes sign-up.
fn settle(o: &mut OauthConfig) {
    if o.allow_list_set() {
        o.open_sign_up = false;
    }
}

/// The edge with sign-in on, in one role, beside a test issuer.
struct S {
    e: EdgeEnv,
    issuer: TestIssuer,
    config: EdgeConfig,
    arrival: Arrival,
    app: Router,
}

impl S {
    async fn new(role: Role, f: impl FnOnce(&mut OauthConfig)) -> Self {
        Self::at(role, PUBLIC, f).await
    }

    async fn at(role: Role, public: &str, f: impl FnOnce(&mut OauthConfig)) -> Self {
        Self::with(role, public, f, |_| {}).await
    }

    /// With the `auth.*` settings changed by `f` and the edge's by `g`.
    async fn with(
        role: Role,
        public: &str,
        f: impl FnOnce(&mut OauthConfig),
        g: impl FnOnce(&mut EdgeConfig),
    ) -> Self {
        Self::build(role, public, f, g, false).await
    }

    /// A server whose snapshot files are made on the test's clock too, with `root` as a
    /// server admin.
    async fn clocked() -> Self {
        let admin = |o: &mut OauthConfig| o.admin_subjects = vec!["root".into()];
        Self::build(Role::Server, PUBLIC, admin, |_| {}, true).await
    }

    async fn build(
        role: Role,
        public: &str,
        f: impl FnOnce(&mut OauthConfig),
        g: impl FnOnce(&mut EdgeConfig),
        clocked: bool,
    ) -> Self {
        let issuer = TestIssuer::start(true).await.unwrap();
        assert!(TestIssuer::start(false).await.is_err(), "test mode only");
        let mut oauth = OauthConfig {
            issuer: issuer.url().to_owned(),
            audiences: vec!["urn:extra".into()],
            provider_name: "Test IdP".into(),
            web_client_id: CLIENT.into(),
            web_client_secret: Sensitive::new(TEST_SECRET.into()),
            admin_emails: vec![],
            admin_subjects: vec![],
            allowed_emails: match role {
                Role::Local => vec!["alice@test.example".into()],
                Role::Server => vec![],
            },
            allowed_email_domains: vec![],
            // A server here lets everyone the issuer admits in, unless a test sets a list.
            open_sign_up: role == Role::Server,
            email_claim: None,
            session_max_days: 7,
            session_idle_hours: 24,
        };
        f(&mut oauth);
        settle(&mut oauth);
        let mut config = None;
        let set = |c: &mut EdgeConfig| {
            c.role = role;
            c.auth_mode = AuthMode::Oauth;
            c.test_mode = true;
            c.public_url = Some(public.into());
            c.oauth = Some(oauth);
            g(c);
            config = Some(c.clone());
        };
        let e = if clocked {
            EdgeEnv::clocked(set).await
        } else {
            EdgeEnv::with(set).await
        };
        e.edge.discover().await.unwrap();
        let app = e.app.clone();
        Self {
            e,
            issuer,
            config: config.unwrap(),
            arrival: match role {
                Role::Local => Arrival::Fixed { port: PORT },
                Role::Server => Arrival::Public,
            },
            app,
        }
    }

    /// The same process restarted with other `auth.*` settings over the same records.
    async fn reconfigure(&mut self, f: impl FnOnce(&mut OauthConfig)) {
        let mut config = self.config.clone();
        f(config.oauth.as_mut().unwrap());
        settle(config.oauth.as_mut().unwrap());
        self.serve(config, self.e.db.clone()).await;
    }

    /// The same process restarted with `config` over `db`.
    async fn serve(&mut self, config: EdgeConfig, db: std::sync::Arc<dyn knoggin_state::StateDb>) {
        let e = &self.e;
        let edge = EdgeState::new(
            config.clone(),
            EdgeParts {
                db,
                field_keys: e.fields.clone(),
                clock: e.clock.clock(),
                host: Some(e.host.clone()),
                local: Some(e.local.clone()),
            },
        )
        .await
        .unwrap();
        edge.discover().await.unwrap();
        edge.set_snapshot_place(std::sync::Arc::new(knoggin_http::local::LocalPlace {
            host: e.host.clone(),
            backend: e.backend.clone(),
        }));
        let modes = mode_routes(LocalState {
            edge: edge.clone(),
            host: e.host.clone(),
            sessions: e.local.clone(),
            data_dir: e.dir.path().join("data"),
            key_provider: "key_file",
            version: "0.1.0".into(),
            clock: e.clock.clock(),
        });
        self.app = edge_layer(edge, store_layer(e.host.clone()), modes);
        self.config = config;
    }

    fn request(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            b = b.header("host", self.public().split_once("://").unwrap().1);
        }
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut r = b
            .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
            .unwrap();
        r.extensions_mut().insert(self.arrival.clone());
        r
    }

    async fn call(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Resp {
        send(&self.app, self.request(method, uri, body, headers)).await
    }

    async fn token(&self, token: &str, method: Method, uri: &str, body: Option<Value>) -> Resp {
        let auth = format!("Bearer {token}");
        self.call(method, uri, body, &[("authorization", &auth)])
            .await
    }

    /// `tools/list` on an MCP address, without an MCP session, on the current revision,
    /// with `token` as the bearer if given.
    async fn tools_list(&self, path: &str, token: Option<&str>) -> Resp {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "agent", "version": "1.0" },
                "io.modelcontextprotocol/clientCapabilities": {},
            } } });
        let auth = token.map(|t| format!("Bearer {t}"));
        let mut headers = vec![
            ("mcp-method", "tools/list"),
            ("mcp-protocol-version", "2026-07-28"),
        ];
        if let Some(a) = &auth {
            headers.push(("authorization", a));
        }
        self.call(Method::POST, path, Some(body), &headers).await
    }

    /// A browser request with the session cookie and the UI header.
    async fn cookie(&self, value: &str, method: Method, uri: &str, body: Option<Value>) -> Resp {
        let cookie = format!("{}={value}", self.cookie_name());
        self.call(
            method,
            uri,
            body,
            &[("cookie", &cookie), ("x-knoggin-ui", "1")],
        )
        .await
    }

    fn cookie_name(&self) -> &'static str {
        if self.public().starts_with("https") {
            "__Host-session"
        } else {
            "knoggin_session"
        }
    }

    fn public(&self) -> &str {
        self.config.public_url.as_deref().unwrap()
    }

    /// An access token for `sub` with the broadest audience, the public address: it works
    /// on the REST API and both MCP addresses.
    fn access(&self, sub: &str) -> String {
        self.issuer.mint(&self.issuer.claims(sub, self.public()))
    }

    /// Starts a sign-in as `hint` and lets the provider approve it: the login cookie and
    /// the callback's path and query.
    async fn begin(&self, hint: &str, return_to: &str) -> (String, String, Resp) {
        let r = self
            .call(
                Method::GET,
                &format!("/auth/login?return_to={return_to}&login_hint={hint}"),
                None,
                &[],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.json);
        let login = cookie_from(
            &r,
            if self.public().starts_with("https") {
                "__Host-login"
            } else {
                "knoggin_login"
            },
        )
        .unwrap();
        let to = location(&r);
        assert!(to.starts_with(&format!("{}/authorize?", self.issuer.url())));
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let back = client.get(&to).send().await.unwrap();
        assert_eq!(back.status(), StatusCode::SEE_OTHER);
        let callback = back.headers()[header::LOCATION].to_str().unwrap();
        let path = callback
            .strip_prefix(self.public())
            .expect("back to the callback")
            .to_owned();
        (login, path, r)
    }

    async fn finish(&self, login: &str, path: &str) -> Resp {
        let name = if self.public().starts_with("https") {
            "__Host-login"
        } else {
            "knoggin_login"
        };
        self.call(
            Method::GET,
            path,
            None,
            &[("cookie", &format!("{name}={login}"))],
        )
        .await
    }

    /// A whole web sign-in: the session cookie's value, or the error code.
    async fn sign_in(&self, hint: &str) -> Result<String, String> {
        let (login, path, _) = self.begin(hint, "/map").await;
        let r = self.finish(&login, &path).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.json);
        let to = location(&r);
        if let Some(code) = to.strip_prefix("/signin?error=") {
            return Err(code.to_owned());
        }
        assert_eq!(to, "/map");
        Ok(cookie_from(&r, self.cookie_name()).unwrap())
    }

    async fn user_count(&self) -> usize {
        self.e.users.list(200, None).await.unwrap().len()
    }
}

fn location(r: &Resp) -> String {
    r.headers[header::LOCATION].to_str().unwrap().to_owned()
}

fn set_cookies(r: &Resp) -> Vec<String> {
    r.headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect()
}

fn cookie_from(r: &Resp, name: &str) -> Option<String> {
    set_cookies(r).into_iter().find_map(|c| {
        let (pair, _) = c.split_once(';')?;
        let (k, v) = pair.split_once('=')?;
        (k == name && !v.is_empty()).then(|| v.to_owned())
    })
}

fn reason(r: &Resp) -> Option<&str> {
    r.json["error"]["reason"].as_str()
}

/// Every control route but the session route, with the admin routes.
fn other_control_routes(s: &S) -> Vec<(Method, String)> {
    let p = s.e.personal;
    let id = uuid::Uuid::now_v7();
    vec![
        (Method::GET, "/v1/stores".into()),
        (Method::POST, "/v1/stores".into()),
        (Method::GET, format!("/v1/stores/{p}")),
        (Method::PATCH, format!("/v1/stores/{p}")),
        (Method::DELETE, format!("/v1/stores/{p}")),
        (Method::POST, format!("/v1/stores/{p}/undelete")),
        (Method::GET, format!("/v1/stores/{p}/status")),
        (Method::GET, format!("/v1/stores/{p}/keys")),
        (Method::POST, format!("/v1/stores/{p}/keys")),
        (Method::POST, format!("/v1/stores/{p}/keys/{id}/rotate")),
        (Method::DELETE, format!("/v1/stores/{p}/keys/{id}")),
        (Method::DELETE, "/v1/account".into()),
        (Method::POST, "/v1/account/undelete".into()),
        (Method::GET, "/v1/users".into()),
        (Method::GET, format!("/v1/users/{id}/stores")),
        (Method::DELETE, format!("/v1/users/{id}")),
        (Method::POST, format!("/v1/users/{id}/undelete")),
        (Method::GET, "/v1/admin/status".into()),
        (Method::GET, format!("/v1/stores/{p}/snapshots")),
        (Method::POST, format!("/v1/stores/{p}/restore")),
    ]
}

#[tokio::test]
async fn access_tokens_and_every_rule_of_the_check() {
    let s = S::new(Role::Server, |_| {}).await;
    let aud = PUBLIC.to_owned();
    let claims = |f: &dyn Fn(&mut Value)| {
        let mut c = s.issuer.claims("tess", &aud);
        f(&mut c);
        c
    };
    let ok = |r: &Resp| assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let refused = |r: &Resp, what: &str| {
        assert_eq!(r.error(), Code::Unauthenticated, "{what}: {}", r.json);
        let challenge = r.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
        assert!(challenge.contains("error=\"invalid_token\""), "{what}");
    };
    // Valid with an RSA key and with a P-256 key, on a store route and the session route.
    let rsa = s.issuer.mint(&claims(&|_| {}));
    ok(&s.token(&rsa, Method::GET, "/v1/namespaces", None).await);
    let es = s.issuer.mint_with(Algorithm::ES256, None, &claims(&|_| {}));
    ok(&s.token(&es, Method::GET, "/v1/namespaces", None).await);
    let r = s.token(&es, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["credential"]["kind"], "oauth", "{}", r.json);
    assert_eq!(r.json["signedIn"], true);
    // The REST API's audience alone or in a list. Which audience opens which address is
    // `a_token_reaches_only_its_own_address_or_a_narrower_one`.
    for a in [json!(PUBLIC), json!(["https://other.example", PUBLIC])] {
        let t = s.issuer.mint(&claims(&|c| c["aud"] = a.clone()));
        ok(&s.token(&t, Method::GET, "/v1/namespaces", None).await);
    }
    let t = now_s();
    let rsa_kid = s.issuer.kids()[0].clone();
    for (what, token) in [
        (
            "expired",
            s.issuer.mint(&claims(&|c| c["exp"] = json!(t - 120))),
        ),
        (
            "not yet valid",
            s.issuer.mint(&claims(&|c| c["nbf"] = json!(t + 300))),
        ),
        (
            "wrong issuer",
            s.issuer
                .mint(&claims(&|c| c["iss"] = json!("https://evil.example"))),
        ),
        (
            "issuer in a list",
            s.issuer
                .mint(&claims(&|c| c["iss"] = json!([s.issuer.url()]))),
        ),
        (
            "wrong audience",
            s.issuer
                .mint(&claims(&|c| c["aud"] = json!("https://evil.example/mcp"))),
        ),
        (
            "missing audience",
            s.issuer.mint(&claims(&|c| {
                c.as_object_mut().unwrap().remove("aud");
            })),
        ),
        (
            "missing subject",
            s.issuer.mint(&claims(&|c| {
                c.as_object_mut().unwrap().remove("sub");
            })),
        ),
        (
            "missing expiry",
            s.issuer.mint(&claims(&|c| {
                c.as_object_mut().unwrap().remove("exp");
            })),
        ),
        (
            "the web client's ID",
            s.issuer
                .mint(&claims(&|c| c["aud"] = json!([aud.clone(), CLIENT]))),
        ),
        (
            "an ID token (nonce)",
            s.issuer.mint(&claims(&|c| c["nonce"] = json!("n"))),
        ),
        (
            "an ID token (at_hash)",
            s.issuer.mint(&claims(&|c| c["at_hash"] = json!("h"))),
        ),
        (
            "an ID token (c_hash)",
            s.issuer.mint(&claims(&|c| c["c_hash"] = json!("h"))),
        ),
        (
            "the ai_agent profile",
            s.issuer
                .mint(&claims(&|c| c["sub_profile"] = json!("ai_agent"))),
        ),
        (
            "alg none",
            forged(json!({ "alg": "none", "typ": "JWT" }), &claims(&|_| {})),
        ),
        (
            "no key ID",
            forged(json!({ "alg": "RS256", "typ": "JWT" }), &claims(&|_| {})),
        ),
        (
            "a key of the wrong type",
            forged(json!({ "alg": "ES256", "kid": rsa_kid }), &claims(&|_| {})),
        ),
        (
            "a bad signature",
            forged(json!({ "alg": "RS256", "kid": rsa_kid }), &claims(&|_| {})),
        ),
        ("an HMAC algorithm", {
            let mut h = Header::new(Algorithm::HS256);
            h.kid = Some(rsa_kid.clone());
            jsonwebtoken::encode(
                &h,
                &claims(&|_| {}),
                &EncodingKey::from_secret(b"x").unwrap(),
            )
            .unwrap()
        }),
        ("not a JWT", "abc.def".to_owned()),
    ] {
        refused(
            &s.token(&token, Method::GET, "/v1/namespaces", None).await,
            what,
        );
    }
    // A token in the query string is never read.
    let r = s
        .call(
            Method::GET,
            &format!("/v1/namespaces?access_token={rsa}"),
            None,
            &[],
        )
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    let challenge = r.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert_eq!(
        challenge,
        format!("Bearer resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource\"")
    );
}

async fn status(s: &S, token: &str) -> StatusCode {
    s.token(token, Method::GET, "/v1/namespaces", None)
        .await
        .status
}

#[tokio::test]
async fn signing_keys_rotate_refresh_and_go_stale() {
    let mut s = S::new(Role::Server, |_| {}).await;
    let claims = s.issuer.claims("kim", PUBLIC);
    let old = s.issuer.mint(&claims);
    assert_eq!(status(&s, &old).await, StatusCode::OK);
    // A new key ID after a rotation fetches the set again, at most once per 30 seconds.
    s.issuer.rotate_keys();
    let new = s.issuer.mint(&claims);
    assert_eq!(status(&s, &new).await, StatusCode::UNAUTHORIZED);
    s.e.clock.advance(31_000);
    assert_eq!(status(&s, &new).await, StatusCode::OK);
    // The whole set was replaced: the old key is gone.
    assert_eq!(status(&s, &old).await, StatusCode::UNAUTHORIZED);
    // A key removed at the issuer works until the hourly refresh, then stops.
    let kid = s.issuer.kids()[0].clone();
    s.issuer.remove_key(&kid);
    assert_eq!(status(&s, &new).await, StatusCode::OK);
    s.e.clock.advance(HOUR + 1000);
    assert_eq!(status(&s, &new).await, StatusCode::UNAUTHORIZED);
    // With the issuer gone, the keys held are used for 24 hours, then nothing is accepted.
    let es = s.issuer.mint_with(Algorithm::ES256, None, &claims);
    s.e.clock.advance(HOUR);
    assert_eq!(status(&s, &es).await, StatusCode::OK);
    // The old issuer's address stops answering.
    drop(std::mem::replace(
        &mut s.issuer,
        TestIssuer::start(true).await.unwrap(),
    ));
    s.e.clock.advance(2 * HOUR);
    let r = s.token(&es, Method::GET, "/v1/namespaces", None).await;
    assert_eq!(r.status, StatusCode::OK, "kept after a failed refresh");
    s.e.clock.advance(23 * HOUR);
    let r = s.token(&es, Method::GET, "/v1/namespaces", None).await;
    assert_eq!(r.error(), Code::Unavailable);
    assert!(r.headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn a_token_reaches_memories_and_the_session_route_only() {
    for role in [Role::Server, Role::Local] {
        let s = S::new(role, |_| {}).await;
        let t = s.access("alice");
        let r = s
            .token(
                &t,
                Method::POST,
                "/v1/memories",
                Some(json!({ "summary": "hi" })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{role:?}: {}", r.json);
        assert_eq!(
            s.token(&t, Method::GET, "/v1/session", None).await.status,
            StatusCode::OK
        );
        for (m, p) in other_control_routes(&s) {
            let body = matches!(m, Method::POST | Method::PATCH).then(|| json!({}));
            let r = s.token(&t, m.clone(), &p, body).await;
            assert_eq!(r.error(), Code::PermissionDenied, "{role:?} {m} {p}");
        }
        // The store is never named with a token: not the personal store, not an app of
        // the same user, not another user's store, to read or to write.
        let auth = format!("Bearer {t}");
        let cookie = s.sign_in("alice").await.unwrap();
        let personal = s
            .cookie(&cookie, Method::GET, "/v1/session", None)
            .await
            .json["personalStoreId"]
            .as_str()
            .unwrap()
            .to_owned();
        let app = s
            .cookie(
                &cookie,
                Method::POST,
                "/v1/stores",
                Some(json!({ "name": "notes" })),
            )
            .await;
        assert_eq!(app.status, StatusCode::CREATED, "{role:?}: {}", app.json);
        let app = app.json["id"].as_str().unwrap().to_owned();
        let (_, theirs) = s.e.other_user("bob").await;
        for store in [personal.clone(), app, theirs.to_string()] {
            let named = [("authorization", auth.as_str()), ("knoggin-store", &store)];
            let r = s.call(Method::GET, "/v1/namespaces", None, &named).await;
            assert_eq!(r.error(), Code::InvalidArgument, "{role:?} read {store}");
            let r = s
                .call(
                    Method::POST,
                    "/v1/memories",
                    Some(json!({ "summary": "elsewhere" })),
                    &named,
                )
                .await;
            assert_eq!(r.error(), Code::InvalidArgument, "{role:?} write {store}");
        }
        let r = s
            .token(
                &t,
                Method::GET,
                &format!("/v1/export?store={personal}"),
                None,
            )
            .await;
        assert_eq!(r.error(), Code::PermissionDenied, "{role:?}");
    }
}

#[tokio::test]
async fn the_challenge_and_the_protected_resource_metadata() {
    let s = S::new(Role::Server, |_| {}).await;
    for (path, resource) in [
        ("/v1/stores", ""),
        ("/mcp", "/mcp"),
        ("/mcp/plugin", "/mcp/plugin"),
    ] {
        let r = s.call(Method::POST, path, Some(json!({})), &[]).await;
        assert_eq!(r.error(), Code::Unauthenticated, "{path}");
        assert_eq!(
            r.headers[header::WWW_AUTHENTICATE],
            format!(
                "Bearer resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource{resource}\""
            )
        );
    }
    for (path, resource) in [
        ("/.well-known/oauth-protected-resource", ""),
        ("/.well-known/oauth-protected-resource/mcp", "/mcp"),
        (
            "/.well-known/oauth-protected-resource/mcp/plugin",
            "/mcp/plugin",
        ),
    ] {
        let r = s.call(Method::GET, path, None, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.headers[header::CACHE_CONTROL], "max-age=3600");
        assert_eq!(
            r.json,
            json!({ "resource": format!("{PUBLIC}{resource}"),
                "authorization_servers": [s.issuer.url()],
                "bearer_methods_supported": ["header"], "resource_name": "Knoggin" })
        );
    }
    // With sign-in off there is no challenge, no metadata and no sign-in route; a cookie
    // is ignored and a bearer value that is no key is refused.
    let off = EdgeEnv::new().await;
    for p in [
        "/.well-known/oauth-protected-resource",
        "/auth/login",
        "/auth/callback?code=x&state=y",
    ] {
        let r = off
            .call(support::edge::fixed(), Method::GET, p, None, &[])
            .await;
        assert_eq!(r.error(), Code::NotFound, "{p}");
    }
    let r = off
        .call(
            support::edge::fixed(),
            Method::GET,
            "/v1/stores",
            None,
            &[("cookie", "__Host-session=abc")],
        )
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    assert!(!r.headers.contains_key(header::WWW_AUTHENTICATE));
    let r = off
        .bearer(
            support::edge::fixed(),
            &s.access("alice"),
            Method::GET,
            "/v1/namespaces",
            None,
        )
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
}

#[tokio::test]
async fn web_sign_in_sessions_and_their_cookies() {
    let s = S::new(Role::Server, |_| {}).await;
    let (login, path, started) = s.begin("alice", "/explore?x=1").await;
    let set = set_cookies(&started);
    assert_eq!(set.len(), 1);
    assert!(set[0].starts_with("__Host-login=v1."));
    assert!(
        set[0].ends_with("; Secure; HttpOnly; SameSite=Lax; Path=/"),
        "{}",
        set[0]
    );
    // The provider got the PKCE challenge, the state, the nonce and the scope.
    let to = reqwest::Url::parse(&location(&started)).unwrap();
    let q: std::collections::HashMap<_, _> = to.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], CLIENT);
    assert_eq!(q["redirect_uri"], format!("{PUBLIC}/auth/callback"));
    assert_eq!(q["scope"], "openid email profile");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["login_hint"], "alice");
    assert!(q.contains_key("state") && q.contains_key("nonce") && q.contains_key("code_challenge"));
    let done = s.finish(&login, &path).await;
    assert_eq!(location(&done), "/explore?x=1");
    let set = set_cookies(&done);
    let session = set
        .iter()
        .find(|c| c.starts_with("__Host-session="))
        .unwrap();
    assert!(
        session.ends_with("; Secure; HttpOnly; SameSite=Lax; Path=/"),
        "{session}"
    );
    let cleared = set
        .iter()
        .find(|c| c.starts_with("__Host-login=;"))
        .unwrap();
    assert!(cleared.ends_with("Max-Age=0"), "{cleared}");
    let value = cookie_from(&done, "__Host-session").unwrap();
    // The session reaches the control routes; the session route names the person.
    let r = s.cookie(&value, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], true);
    assert_eq!(r.json["credential"]["kind"], "session");
    assert_eq!(r.json["user"]["email"], "alice@test.example");
    assert_eq!(r.json["user"]["name"], "alice");
    assert_eq!(r.json["user"]["isAdmin"], false);
    assert_eq!(r.json["provider"]["name"], "Test IdP");
    assert_eq!(r.json["webSignIn"], true);
    assert_eq!(
        s.cookie(&value, Method::GET, "/v1/stores", None)
            .await
            .status,
        StatusCode::OK
    );
    // A replayed callback fails at the code exchange.
    let again = s.finish(&login, &path).await;
    assert_eq!(location(&again), "/signin?error=provider_error");
    // Writes need the UI header; a foreign Origin and a form body are refused.
    let cookie = format!("__Host-session={value}");
    let r = s
        .call(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "x" })),
            &[("cookie", &cookie)],
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    let r = s
        .call(
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "x" })),
            &[
                ("cookie", &cookie),
                ("x-knoggin-ui", "1"),
                ("origin", "https://evil.example"),
            ],
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    let mut form = s.request(
        Method::POST,
        "/v1/stores",
        None,
        &[("cookie", &cookie), ("x-knoggin-ui", "1")],
    );
    *form.body_mut() = Body::from("name=x");
    form.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    assert_eq!(send(&s.app, form).await.error(), Code::InvalidArgument);
    let r = s
        .cookie(
            &value,
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    // A cookie is ignored when an Authorization header is sent.
    let r = s
        .call(
            Method::GET,
            "/v1/stores",
            None,
            &[("cookie", &cookie), ("authorization", "Bearer nope")],
        )
        .await;
    assert_eq!(r.error(), Code::Unauthenticated);
    // Logout ends it and clears the cookie.
    let r = s.cookie(&value, Method::POST, "/auth/logout", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        set_cookies(&r),
        ["__Host-session=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"]
    );
    let r = s.cookie(&value, Method::GET, "/v1/stores", None).await;
    assert_eq!(r.error(), Code::Unauthenticated);
    let r = s.cookie(&value, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], false);
    assert_eq!(r.json["signedOutReason"], "expired");
}

/// The address bucket on the daemon's fixed listener: a request to a sign-in route is charged
/// to the bucket of requests without a credential whatever cookies it carries, before its code
/// exchange, so one login cookie and its `state` cannot drive a flood of token requests.
/// A callback that signs in gives its token back.
#[tokio::test]
async fn failed_callbacks_are_charged_to_the_fixed_bucket_before_the_exchange() {
    let s = S::with(
        Role::Local,
        PUBLIC,
        |_| {},
        |c| {
            c.unauthenticated = Rate {
                per_second: 0.001,
                burst: 5.0,
            }
        },
    )
    .await;
    // A whole sign-in costs one token, for `/auth/login`.
    s.sign_in("alice").await.unwrap();
    assert_eq!(s.issuer.token_requests(), 1);
    // One more login (4 tokens left, 3 after it), then callbacks with made-up codes.
    let (login, path, _) = s.begin("alice", "/").await;
    let state = path
        .split(['?', '&'])
        .find_map(|p| p.strip_prefix("state="))
        .unwrap()
        .to_owned();
    let only_login = format!("__Host-login={login}");
    let with_session = format!("__Host-login={login}; __Host-session=stale");
    for (i, cookie) in [&only_login, &with_session, &only_login]
        .into_iter()
        .enumerate()
    {
        let r = s
            .call(
                Method::GET,
                &format!("/auth/callback?code=made-up-{i}&state={state}"),
                None,
                &[("cookie", cookie)],
            )
            .await;
        assert_eq!(location(&r), "/signin?error=provider_error", "{i}");
    }
    assert_eq!(s.issuer.token_requests(), 4);
    // The bucket is empty: the next failed callback is refused before any exchange.
    for cookie in [&only_login, &with_session] {
        let r = s
            .call(
                Method::GET,
                &format!("/auth/callback?code=made-up-9&state={state}"),
                None,
                &[("cookie", cookie)],
            )
            .await;
        assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
        assert!(r.headers.contains_key(header::RETRY_AFTER));
    }
    assert_eq!(
        s.issuer.token_requests(),
        4,
        "no request reached the token endpoint"
    );
    // So are a login and a request with a cookie that is not the session cookie.
    let r = s.call(Method::GET, "/auth/login", None, &[]).await;
    assert_eq!(r.error(), Code::RateLimited);
    let r = s
        .call(Method::GET, "/v1/session", None, &[("cookie", "other=1")])
        .await;
    assert_eq!(r.error(), Code::RateLimited);
}

#[tokio::test]
async fn sessions_end_when_idle_and_after_their_lifetime() {
    let s = S::new(Role::Server, |_| {}).await;
    let idle = s.sign_in("alice").await.unwrap();
    s.e.clock.advance(24 * HOUR + 1000);
    let r = s.cookie(&idle, Method::GET, "/v1/stores", None).await;
    assert_eq!(r.error(), Code::Unauthenticated);
    // A session in use still ends 7 days after it was made.
    let busy = s.sign_in("alice").await.unwrap();
    for _ in 0..7 {
        s.e.clock.advance(23 * HOUR);
        let r = s.cookie(&busy, Method::GET, "/v1/stores", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    s.e.clock.advance(23 * HOUR);
    let r = s.cookie(&busy, Method::GET, "/v1/stores", None).await;
    assert_eq!(r.error(), Code::Unauthenticated);
}

#[tokio::test]
async fn each_callback_error_code() {
    let s = S::new(Role::Server, |o| {
        o.allowed_emails = vec![
            "alice@test.example".into(),
            "bob-unverified@test.example".into(),
        ];
    })
    .await;
    let code_of = |r: &Resp| {
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.json);
        let to = location(r);
        // The login cookie is cleared on a failure too.
        assert!(
            set_cookies(r)
                .iter()
                .any(|c| c.starts_with("__Host-login=;"))
        );
        to.strip_prefix("/signin?error=").unwrap().to_owned()
    };
    // state_mismatch: no login cookie, one that does not open, another attempt's state,
    // and an attempt older than 10 minutes.
    let (login, path, _) = s.begin("alice", "/").await;
    assert_eq!(
        code_of(&s.call(Method::GET, &path, None, &[]).await),
        "state_mismatch"
    );
    assert_eq!(
        code_of(&s.finish("v1.AAAA.BBBB", &path).await),
        "state_mismatch"
    );
    let (other, _, _) = s.begin("alice", "/").await;
    assert_eq!(code_of(&s.finish(&other, &path).await), "state_mismatch");
    s.e.clock.advance(601_000);
    assert_eq!(code_of(&s.finish(&login, &path).await), "state_mismatch");
    // provider_error: the provider's error, an `iss` that differs, a bad code.
    let (login, path, _) = s.begin("alice", "/").await;
    let state = path
        .split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let r = s
        .finish(
            &login,
            &format!("/auth/callback?error=access_denied&state={state}"),
        )
        .await;
    assert_eq!(code_of(&r), "provider_error");
    let evil = path.replace("iss=", "iss=https%3A%2F%2Fevil.example&x=");
    assert_eq!(code_of(&s.finish(&login, &evil).await), "provider_error");
    let r = s
        .finish(&login, &format!("/auth/callback?code=nope&state={state}"))
        .await;
    assert_eq!(code_of(&r), "provider_error");
    // email_unverified and not_allowed, with an allow-list.
    assert_eq!(
        s.sign_in("bob-unverified").await.unwrap_err(),
        "email_unverified"
    );
    assert_eq!(s.sign_in("mallory").await.unwrap_err(), "not_allowed");
    // A bad return_to becomes `/`.
    for bad in ["//evil.example", "/%5Cevil.example", "https://evil.example"] {
        let (login, path, _) = s.begin("alice", bad).await;
        assert_eq!(location(&s.finish(&login, &path).await), "/", "{bad}");
    }
}

#[tokio::test]
async fn users_are_made_by_web_sign_in_and_by_tokens_with_a_verified_email() {
    // With open sign-up, so any verified email may get a user.
    let s = S::new(Role::Server, |o| o.email_claim = Some("work_email".into())).await;
    let before = s.user_count().await;
    s.sign_in("alice").await.unwrap();
    assert_eq!(s.user_count().await, before + 1);
    // A web sign-in with an unverified email makes a user whose email counts for nothing.
    s.sign_in("pat-unverified").await.unwrap();
    assert_eq!(s.user_count().await, before + 2);
    // An agent's token with a verified email makes a user; without one it makes none.
    let r = s
        .token(&s.access("dave"), Method::GET, "/v1/session", None)
        .await;
    assert_eq!(r.json["signedIn"], true, "{}", r.json);
    assert_eq!(s.user_count().await, before + 3);
    let r = s
        .token(
            &s.access("erin-unverified"),
            Method::GET,
            "/v1/namespaces",
            None,
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    assert!(
        r.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains(PUBLIC)
    );
    assert_eq!(s.user_count().await, before + 3);
    // A token without `email` but with the claim `auth.email_claim` names.
    let mut c = s.issuer.claims("gil", PUBLIC);
    c["email_verified"] = json!(false);
    c["work_email"] = json!("gil@work.example");
    let r = s
        .token(&s.issuer.mint(&c), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(s.user_count().await, before + 4);
    // Two first requests at once make one user.
    let t = s.access("twin");
    let (a, b) = tokio::join!(
        s.token(&t, Method::GET, "/v1/session", None),
        s.token(&t, Method::GET, "/v1/session", None)
    );
    assert_eq!(a.json["user"]["id"], b.json["user"]["id"]);
    assert_eq!(s.user_count().await, before + 5);

    // With an allow-list: only a verified, listed email makes a user.
    let s = S::new(Role::Server, |o| {
        o.allowed_email_domains = vec!["test.example".into()]
    })
    .await;
    let before = s.user_count().await;
    for sub in ["erin-unverified"] {
        let r = s
            .token(&s.access(sub), Method::GET, "/v1/namespaces", None)
            .await;
        assert_eq!(r.error(), Code::PermissionDenied);
    }
    let mut c = s.issuer.claims("zed", PUBLIC);
    c["email"] = json!("zed@elsewhere.example");
    let r = s
        .token(&s.issuer.mint(&c), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    assert_eq!(s.user_count().await, before);
    s.token(&s.access("dave"), Method::GET, "/v1/namespaces", None)
        .await;
    s.sign_in("alice").await.unwrap();
    assert_eq!(s.user_count().await, before + 2);
}

#[tokio::test]
async fn admins_come_from_the_config_on_every_request() {
    let mut s = S::new(Role::Server, |o| {
        o.admin_emails = vec!["Boss@Test.Example".into()];
        o.admin_subjects = vec!["root".into()];
    })
    .await;
    let boss = s.sign_in("boss").await.unwrap();
    let root = s.sign_in("root").await.unwrap();
    let member = s.sign_in("member").await.unwrap();
    for (who, cookie, admin) in [
        ("boss", &boss, true),
        ("root", &root, true),
        ("member", &member, false),
    ] {
        let r = s.cookie(cookie, Method::GET, "/v1/session", None).await;
        assert_eq!(r.json["user"]["isAdmin"], admin, "{who}");
        let r = s.cookie(cookie, Method::GET, "/v1/users", None).await;
        assert_eq!(r.status == StatusCode::OK, admin, "{who}: {}", r.json);
    }
    // An unverified email never makes an admin.
    s.reconfigure(|o| o.admin_emails = vec!["pat-unverified@test.example".into()])
        .await;
    let pat = s.sign_in("pat-unverified").await.unwrap();
    assert_eq!(
        s.cookie(&pat, Method::GET, "/v1/users", None).await.error(),
        Code::PermissionDenied
    );
    // Taken out of the config, an admin loses the admin routes at the next request.
    assert_eq!(
        s.cookie(&boss, Method::GET, "/v1/users", None)
            .await
            .error(),
        Code::PermissionDenied
    );
    let r = s.cookie(&root, Method::GET, "/v1/users", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let listed = r.json["items"].as_array().unwrap();
    assert!(listed.iter().any(|u| u["isAdmin"] == true));
}

#[tokio::test]
async fn a_removed_user_is_refused_everywhere_and_comes_back_new_after_the_erase() {
    let s = S::new(Role::Server, |o| o.admin_subjects = vec!["root".into()]).await;
    let root = s.sign_in("root").await.unwrap();
    let bob = s.sign_in("bob").await.unwrap();
    let me = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    let bob_id = me.json["user"]["id"].as_str().unwrap().to_owned();
    let bob_store = me.json["personalStoreId"].as_str().unwrap().to_owned();
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{bob_store}/keys"),
            Some(json!({ "name": "laptop" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let key = r.json["secret"].as_str().unwrap().to_owned();
    let token = s.access("bob");
    assert_eq!(
        s.token(&token, Method::GET, "/v1/namespaces", None)
            .await
            .status,
        StatusCode::OK
    );
    let r = s
        .cookie(&root, Method::DELETE, &format!("/v1/users/{bob_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    // Every route but the session route, with the key and with the token.
    for credential in [&key, &token] {
        for (m, p) in [
            (Method::GET, "/v1/namespaces".to_owned()),
            (Method::POST, "/v1/account/undelete".to_owned()),
            (Method::GET, "/v1/stores".to_owned()),
        ] {
            let r = s.token(credential, m, &p, None).await;
            assert_eq!(r.error(), Code::PermissionDenied, "{p}");
            assert_eq!(reason(&r), Some("account_removed"), "{p}");
        }
        let r = s.token(credential, Method::GET, "/v1/session", None).await;
        assert_eq!(r.json["signedIn"], false);
        assert_eq!(r.json["signedOutReason"], "account_removed");
    }
    // The browser sessions ended with the removal.
    let r = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedOutReason"], "expired");
    assert_eq!(s.sign_in("bob").await.unwrap_err(), "account_removed");
    // After the erase the same person signs in again as a new user, with nothing old.
    s.e.clock.advance(8 * MILLIS_PER_DAY);
    let report = knoggin_state::erase(s.e.db.clone(), s.e.clock.now(), 7, |_| async {
        Ok::<(), ()>(())
    })
    .await
    .unwrap();
    assert_eq!(report.users_erased, 1);
    let again = s.sign_in("bob").await.unwrap();
    let me = s.cookie(&again, Method::GET, "/v1/session", None).await;
    assert_ne!(me.json["user"]["id"], json!(bob_id));
    let stores = s.cookie(&again, Method::GET, "/v1/stores", None).await;
    let items = stores.json["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_ne!(items[0]["id"], json!(bob_store));
    assert_eq!(
        s.token(&key, Method::GET, "/v1/namespaces", None)
            .await
            .error(),
        Code::Unauthenticated
    );
    assert_eq!(
        s.cookie(&bob, Method::GET, "/v1/stores", None)
            .await
            .error(),
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn a_user_taken_off_the_allow_list_is_refused_on_the_next_request() {
    let mut s = S::new(Role::Server, |o| {
        o.allowed_emails = vec!["alice@test.example".into(), "bob@test.example".into()];
    })
    .await;
    let bob = s.sign_in("bob").await.unwrap();
    let me = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    let store = me.json["personalStoreId"].as_str().unwrap().to_owned();
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{store}/keys"),
            Some(json!({ "name": "k" })),
        )
        .await;
    let key = r.json["secret"].as_str().unwrap().to_owned();
    s.reconfigure(|o| o.allowed_emails = vec!["alice@test.example".into()])
        .await;
    for credential in [key.as_str(), s.access("bob").as_str()] {
        let r = s
            .token(credential, Method::GET, "/v1/namespaces", None)
            .await;
        assert_eq!(reason(&r), Some("not_allowed"), "{}", r.json);
    }
    let r = s.cookie(&bob, Method::GET, "/v1/stores", None).await;
    assert_eq!(reason(&r), Some("not_allowed"));
    let r = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], false);
    assert_eq!(r.json["signedOutReason"], "not_allowed");
}

#[tokio::test]
async fn a_local_install_with_sign_in_on() {
    let mut s = S::new(Role::Local, |_| {}).await;
    // The first identity on the list signs in; a second one that is not on it is refused,
    // by web sign-in and by token.
    let alice = s.sign_in("alice").await.unwrap();
    assert_eq!(s.sign_in("mallory").await.unwrap_err(), "not_allowed");
    let r = s
        .token(&s.access("mallory"), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(reason(&r), Some("not_allowed"));
    // A token without a verified email is refused, even for a listed address.
    let mut c = s.issuer.claims("alice", PUBLIC);
    c["email_verified"] = json!(false);
    let r = s
        .token(&s.issuer.mint(&c), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(reason(&r), Some("not_allowed"));
    // Both act as the one local user, on its personal store.
    let r = s
        .token(&s.access("alice"), Method::GET, "/v1/session", None)
        .await;
    assert_eq!(r.json["user"]["id"], json!(s.e.user.to_string()));
    assert_eq!(r.json["user"]["email"], Value::Null);
    let r = s.cookie(&alice, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["user"]["id"], json!(s.e.user.to_string()));
    assert_eq!(r.json["user"]["email"], "alice@test.example");
    assert_eq!(r.json["user"]["name"], "alice");
    assert_eq!(r.json["webSignIn"], true);
    // The session route on the loopback address of the fixed listener offers no sign-in.
    let r = s
        .call(
            Method::GET,
            "/v1/session",
            None,
            &[("host", "127.0.0.1:7690")],
        )
        .await;
    assert_eq!(r.json["webSignIn"], false);
    assert_eq!(r.json["auth"], "oauth");
    // Nor does sign-in itself: no login cookie is set for the loopback address.
    for path in ["/auth/login", "/auth/callback?code=c&state=s"] {
        for host in ["127.0.0.1:7690", "localhost:7690", "[::1]:7690"] {
            let r = s.call(Method::GET, path, None, &[("host", host)]).await;
            assert_eq!(r.error(), Code::NotFound, "{path} at {host}");
            assert!(set_cookies(&r).is_empty(), "{path} at {host}");
        }
    }
    // A `knoggin open` session reports no email, and sign-in is not served on its listener.
    let code = s.e.local.new_code(s.e.clock.now()).unwrap();
    let local = s.e.local.redeem(&code, s.e.clock.now()).unwrap().unwrap();
    let web = support::edge::web();
    let r =
        s.e.bearer(web.clone(), &local, Method::GET, "/v1/session", None)
            .await;
    assert_eq!(r.json["user"]["email"], Value::Null);
    assert_eq!(r.json["webSignIn"], false);
    let r = s.e.call(web, Method::GET, "/auth/login", None, &[]).await;
    assert_eq!(r.error(), Code::NotFound);
    // A cookie session cannot make, rotate or revoke a key, delete a store or the data.
    let p = s.e.personal;
    let (_, key) = s.e.key(p, json!(["memory:read"]), 30).await;
    let key_id = key["id"].as_str().unwrap();
    let app = s
        .cookie(
            &alice,
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "notes" })),
        )
        .await;
    assert_eq!(app.status, StatusCode::CREATED);
    let app = app.json["id"].as_str().unwrap().to_owned();
    for (m, path, body) in [
        (
            Method::POST,
            format!("/v1/stores/{p}/keys"),
            Some(json!({ "name": "k" })),
        ),
        (
            Method::POST,
            format!("/v1/stores/{p}/keys/{key_id}/rotate"),
            Some(json!({})),
        ),
        (
            Method::DELETE,
            format!("/v1/stores/{p}/keys/{key_id}"),
            None,
        ),
        (Method::DELETE, format!("/v1/stores/{app}"), None),
        (
            Method::DELETE,
            "/v1/account".into(),
            Some(json!({ "confirm": "delete my data" })),
        ),
    ] {
        let r = s.cookie(&alice, m.clone(), &path, body).await;
        assert_eq!(r.error(), Code::PermissionDenied, "{m} {path}");
    }
    // Taken off the list, the identity is refused at its next request, by cookie and token.
    s.reconfigure(|o| o.allowed_emails = vec!["someone@test.example".into()])
        .await;
    let r = s.cookie(&alice, Method::GET, "/v1/stores", None).await;
    assert_eq!(reason(&r), Some("not_allowed"));
    let r = s.cookie(&alice, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedOutReason"], "not_allowed");
    let r = s
        .token(&s.access("alice"), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(reason(&r), Some("not_allowed"));
    // The socket is not subject to the list.
    assert_eq!(
        s.e.local(Method::GET, "/v1/stores", None).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_mode_cookies_on_a_loopback_address() {
    let s = S::at(Role::Local, "http://127.0.0.1:7690", |_| {}).await;
    let (_, _, started) = s.begin("alice", "/").await;
    let set = set_cookies(&started);
    assert!(set[0].starts_with("knoggin_login="));
    assert!(
        set[0].ends_with("; HttpOnly; SameSite=Lax; Path=/"),
        "{}",
        set[0]
    );
    assert!(!set[0].contains("Secure"));
    let value = s.sign_in("alice").await.unwrap();
    let r = s
        .call(
            Method::GET,
            "/v1/session",
            None,
            &[
                ("host", "127.0.0.1:7690"),
                ("cookie", &format!("knoggin_session={value}")),
            ],
        )
        .await;
    assert_eq!(r.json["signedIn"], true, "{}", r.json);
    assert_eq!(r.json["webSignIn"], true);
    // Another loopback name for the same listener is not the public address.
    let r = s
        .call(
            Method::GET,
            "/auth/login",
            None,
            &[("host", "localhost:7690")],
        )
        .await;
    assert_eq!(r.error(), Code::NotFound);
}

#[tokio::test]
async fn browser_checks_on_the_router() {
    let s = S::new(Role::Server, |_| {}).await;
    let t = s.access("alice");
    let auth = format!("Bearer {t}");
    let app = &s.app;
    let get = |headers: Vec<(&'static str, String)>, path: &'static str| {
        let mut h: Vec<(&str, &str)> = vec![("authorization", auth.as_str())];
        h.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
        let r = s.request(Method::GET, path, None, &h);
        async move { send(app, r).await }
    };
    assert_eq!(get(vec![], "/v1/namespaces").await.status, StatusCode::OK);
    // Host.
    for host in ["evil.example", "memory.example.test:8443", "127.0.0.1:7690"] {
        let r = get(vec![("host", host.into())], "/v1/namespaces").await;
        assert_eq!(r.error(), Code::PermissionDenied, "{host}");
    }
    for host in ["MEMORY.example.test.", "memory.example.test:443"] {
        let r = get(vec![("host", host.into())], "/v1/namespaces").await;
        assert_eq!(r.status, StatusCode::OK, "{host}");
    }
    for path in ["/healthz", "/readyz"] {
        let r = get(vec![("host", "anything.example".into())], path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
    }
    // Internal headers, in any case and twice.
    for name in [
        "knoggin-permissions",
        "Knoggin-User-Id",
        "KNOGGIN-STORE-ID",
        "knoggin-credential-kind",
    ] {
        let r = get(vec![(name, "x".into())], "/v1/namespaces").await;
        assert_eq!(r.error(), Code::InvalidArgument, "{name}");
    }
    let mut twice = s.request(
        Method::GET,
        "/v1/namespaces",
        None,
        &[("authorization", &auth)],
    );
    twice
        .headers_mut()
        .append("knoggin-user-id", HeaderValue::from_static("a"));
    twice
        .headers_mut()
        .append("Knoggin-User-Id", HeaderValue::from_static("b"));
    assert_eq!(send(&s.app, twice).await.error(), Code::InvalidArgument);
    // Fetch site and Origin.
    let r = get(
        vec![("sec-fetch-site", "cross-site".into())],
        "/v1/namespaces",
    )
    .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    let r = get(
        vec![("sec-fetch-site", "same-origin".into())],
        "/v1/namespaces",
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    for origin in ["https://evil.example", "null", "http://memory.example.test"] {
        let r = get(vec![("origin", origin.into())], "/v1/namespaces").await;
        assert_eq!(r.error(), Code::PermissionDenied, "{origin}");
    }
    let r = get(vec![("origin", PUBLIC.into())], "/v1/namespaces").await;
    assert_eq!(r.status, StatusCode::OK);
    // Preflight.
    let r = send(
        &s.app,
        s.request(Method::OPTIONS, "/v1/namespaces", None, &[]),
    )
    .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    assert!(!r.headers.contains_key("access-control-allow-origin"));
}

#[tokio::test]
async fn with_open_sign_up_a_stranger_gets_a_user_on_the_web_and_through_a_token() {
    let s = S::new(Role::Server, |o| o.open_sign_up = true).await;
    let before = s.user_count().await;
    // On the web, without any list.
    let cookie = s.sign_in("stranger").await.unwrap();
    let r = s.cookie(&cookie, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], true, "{}", r.json);
    // Through an agent's token, with an address in a domain nobody listed.
    let mut c = s.issuer.claims("zed", PUBLIC);
    c["email"] = json!("zed@elsewhere.example");
    let r = s
        .token(&s.issuer.mint(&c), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(s.user_count().await, before + 2);
}

#[tokio::test]
async fn without_a_list_or_open_sign_up_nobody_gets_in() {
    // The router refuses to start like this; the edge refuses everyone all the same.
    let s = S::new(Role::Server, |o| o.open_sign_up = false).await;
    let before = s.user_count().await;
    assert_eq!(s.sign_in("alice").await.unwrap_err(), "not_allowed");
    let r = s
        .token(&s.access("dave"), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.error(), Code::PermissionDenied);
    assert_eq!(s.user_count().await, before);
}

#[tokio::test]
async fn a_token_reaches_only_its_own_address_or_a_narrower_one() {
    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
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
    let s = S::new(Role::Server, |o| o.audiences = vec!["urn:extra".into()]).await;
    let plugin = format!("{PUBLIC}/mcp/plugin");
    let mcp = format!("{PUBLIC}/mcp");
    // The addresses, with the metadata document a refusal there points to.
    let addresses: [(&str, &str); 5] = [
        ("mcp/plugin tools/list", "/mcp/plugin"),
        ("mcp tools/list", "/mcp"),
        ("GET /v1/namespaces", ""),
        ("GET /v1/export", ""),
        ("GET /v1/session", ""),
    ];
    // Per audience: which of the five addresses accept it.
    let cases: [(&str, Value, [bool; 5]); 5] = [
        ("plugin", json!(plugin), [true, false, false, false, false]),
        ("mcp", json!(mcp), [true, true, false, false, false]),
        ("root", json!(PUBLIC), [true; 5]),
        (
            "extra",
            json!("urn:extra"),
            [true, true, false, false, false],
        ),
        ("plugin and root", json!([plugin, PUBLIC]), [true; 5]),
    ];
    let aud_lines = || {
        String::from_utf8(sink.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|l| l.contains("token_refused") && l.contains("reason=\"aud\""))
            .count()
    };
    for (who, aud, open) in cases {
        let mut claims = s.issuer.claims("matt", PUBLIC);
        claims["aud"] = aud;
        let token = s.issuer.mint(&claims);
        for ((what, doc), accepted) in addresses.iter().zip(open) {
            let logged = aud_lines();
            let r = match *what {
                "mcp/plugin tools/list" => s.tools_list("/mcp/plugin", Some(&token)).await,
                "mcp tools/list" => s.tools_list("/mcp", Some(&token)).await,
                _ => {
                    let path = what.trim_start_matches("GET ");
                    s.token(&token, Method::GET, path, None).await
                }
            };
            if accepted {
                assert_eq!(r.status, StatusCode::OK, "{who} at {what}: {}", r.json);
                if *what == "GET /v1/session" {
                    assert_eq!(r.json["signedIn"], true, "{who}");
                }
                assert_eq!(aud_lines(), logged, "{who} at {what}: nothing refused");
            } else {
                // Every refusal is logged with the reason `aud`.
                assert_eq!(aud_lines(), logged + 1, "{who} at {what}: logged as aud");
                // The session route answers a refused credential as signed out, saying the
                // token is for another address; the others answer 401 with the challenge of
                // their own address.
                if *what == "GET /v1/session" {
                    assert_eq!(r.status, StatusCode::OK, "{who}");
                    assert_eq!(r.json["signedIn"], false, "{who}");
                    assert_eq!(r.json["signedOutReason"], "wrong_address", "{who}");
                    continue;
                }
                assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{who} at {what}");
                assert_eq!(
                    r.headers[header::WWW_AUTHENTICATE],
                    format!(
                        "Bearer error=\"invalid_token\", resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource{doc}\""
                    ),
                    "{who} at {what}"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_mcp_client_follows_the_challenge_to_a_token_for_the_plugin_address() {
    let s = S::new(Role::Server, |_| {}).await;
    // Without a token, the plugin address points to its own metadata.
    let r = s.tools_list("/mcp/plugin", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let challenge = r.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
    let url = challenge
        .split("resource_metadata=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    let path = url.strip_prefix(PUBLIC).unwrap();
    // The metadata names the resource and the authorization server.
    let meta = s.call(Method::GET, path, None, &[]).await;
    assert_eq!(meta.status, StatusCode::OK);
    let resource = meta.json["resource"].as_str().unwrap().to_owned();
    assert_eq!(resource, format!("{PUBLIC}/mcp/plugin"));
    assert_eq!(meta.json["authorization_servers"], json!([s.issuer.url()]));
    // The authorization server makes a token for that resource (its audience).
    let token = s.issuer.mint(&s.issuer.claims("paula", &resource));
    let r = s.tools_list("/mcp/plugin", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(r.json["result"]["tools"].is_array(), "{}", r.json);
    // The same token at the broader `/mcp` is refused, with `/mcp`'s challenge.
    let r = s.tools_list("/mcp", Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        r.headers[header::WWW_AUTHENTICATE],
        format!(
            "Bearer error=\"invalid_token\", resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource/mcp\""
        )
    );
}

#[tokio::test]
async fn keys_made_while_sign_in_was_off_stop_when_it_is_on() {
    // The server now runs with sign-in on and an allow-list; its local identity holds a key
    // from the time sign-in was off.
    let s = S::new(Role::Server, |o| {
        o.allowed_email_domains = vec!["test.example".into()];
    })
    .await;
    let local =
        s.e.users
            .find("local", "local")
            .await
            .unwrap()
            .unwrap()
            .value;
    let (secret, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    knoggin_state::ApiKeys::new(s.e.db.clone(), s.e.fields.clone())
        .create(
            local.id,
            local.id,
            local.personal_store_id,
            knoggin_state::NewApiKey {
                id: uuid::Uuid::now_v7(),
                hash,
                prefix,
                key_expires_ms: s.e.clock.now() + 30 * MILLIS_PER_DAY,
            },
            Sensitive::new("from before".into()),
            vec![
                knoggin_state::record::Permission::Read,
                knoggin_state::record::Permission::Write,
            ],
            s.e.clock.now(),
        )
        .await
        .unwrap();
    let key = secret;
    let r = s.token(&key, Method::GET, "/v1/namespaces", None).await;
    assert_eq!(r.error(), Code::Unauthenticated, "{}", r.json);
    let r = s.tools_list("/mcp", Some(&key)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.json);
    let r = s.token(&key, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], false, "{}", r.json);
}

#[tokio::test]
async fn a_local_issuer_record_is_not_an_admin_on_a_server() {
    let s = S::new(Role::Server, |_| {}).await;
    let cookie = s.sign_in("mallory").await.unwrap();
    let me = s.cookie(&cookie, Method::GET, "/v1/session", None).await;
    assert_eq!(me.json["user"]["isAdmin"], false);
    let id = me.json["user"]["id"].as_str().unwrap().to_owned();
    // The user record rewritten past every typed helper to the local install's issuer.
    let mut item =
        s.e.db
            .get(&format!("user#{id}"), "-")
            .await
            .unwrap()
            .unwrap();
    item.doc["issuer"] = json!("local");
    s.e.db
        .write(vec![knoggin_state::Write::put(
            item,
            knoggin_state::Cond::Any,
        )])
        .await
        .unwrap();
    // On a server with sign-in on, a user of the local install's issuer is refused
    // outright, so the record makes nobody an admin.
    let me = s.cookie(&cookie, Method::GET, "/v1/session", None).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.json);
    assert_eq!(me.json["signedIn"], false, "{}", me.json);
    assert_eq!(
        s.cookie(&cookie, Method::GET, "/v1/users", None)
            .await
            .error(),
        Code::Unauthenticated
    );
}

/// A server where `root` is an admin and `bob` signed in: bob's cookie, ID and personal
/// store.
async fn with_bob() -> (S, String, String, String, String) {
    let s = S::new(Role::Server, |o| o.admin_subjects = vec!["root".into()]).await;
    let root = s.sign_in("root").await.unwrap();
    let bob = s.sign_in("bob").await.unwrap();
    let me = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    let id = me.json["user"]["id"].as_str().unwrap().to_owned();
    let personal = me.json["personalStoreId"].as_str().unwrap().to_owned();
    (s, root, bob, id, personal)
}

impl S {
    /// A read-write key for `store`, made with `cookie`.
    async fn new_key(&self, cookie: &str, store: &str) -> String {
        let r = self
            .cookie(
                cookie,
                Method::POST,
                &format!("/v1/stores/{store}/keys"),
                Some(json!({ "name": "agent" })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        r.json["secret"].as_str().unwrap().to_owned()
    }

    /// A new app of the person with `cookie`.
    async fn new_app(&self, cookie: &str, name: &str) -> String {
        let r = self
            .cookie(
                cookie,
                Method::POST,
                "/v1/stores",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        r.json["id"].as_str().unwrap().to_owned()
    }

    /// `GET /v1/memories` and `tools/list` on `/mcp` with `key`.
    async fn key_reach(&self, key: &str) -> (Resp, Resp) {
        (
            self.token(key, Method::GET, "/v1/memories", None).await,
            self.tools_list("/mcp", Some(key)).await,
        )
    }
}

fn store_id(text: &str) -> knoggin_core::StoreId {
    knoggin_core::StoreId::from_uuid(text.parse().unwrap())
}

fn user_id(text: &str) -> knoggin_core::UserId {
    knoggin_core::UserId::from_uuid(text.parse().unwrap())
}

#[tokio::test]
async fn removing_a_person_ends_their_own_keys_for_good() {
    let (s, root, bob, bob_id, personal) = with_bob().await;
    let app = s.new_app(&bob, "Work").await;
    let personal_key = s.new_key(&bob, &personal).await;
    let app_key = s.new_key(&bob, &app).await;
    let saved = s
        .token(
            &personal_key,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "marker-kept-memory" })),
        )
        .await;
    assert_eq!(saved.status, StatusCode::CREATED, "{}", saved.json);
    assert!(s.e.host.save_all().await.is_empty());
    let r = s
        .cookie(&root, Method::DELETE, &format!("/v1/users/{bob_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for key in [&personal_key, &app_key] {
        let (rest, mcp) = s.key_reach(key).await;
        assert_eq!(rest.error(), Code::PermissionDenied, "{}", rest.json);
        assert_eq!(reason(&rest), Some("account_removed"));
        assert_eq!(mcp.status, StatusCode::FORBIDDEN, "{}", mcp.json);
        assert_eq!(reason(&mcp), Some("account_removed"), "{}", mcp.json);
    }
    // The admin's undo brings the data back, never the keys.
    let r = s
        .cookie(
            &root,
            Method::POST,
            &format!("/v1/users/{bob_id}/undelete"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for key in [&personal_key, &app_key] {
        let (rest, mcp) = s.key_reach(key).await;
        assert_eq!(rest.error(), Code::Unauthenticated, "{}", rest.json);
        assert_eq!(mcp.status, StatusCode::UNAUTHORIZED, "{}", mcp.json);
    }
    let bob = s.sign_in("bob").await.unwrap();
    let fresh = s.new_key(&bob, &personal).await;
    let r = s.token(&fresh, Method::GET, "/v1/memories", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(
        r.json.to_string().contains("marker-kept-memory"),
        "{}",
        r.json
    );
    let (rest, mcp) = s.key_reach(&fresh).await;
    assert_eq!(rest.status, StatusCode::OK, "{}", rest.json);
    assert_eq!(mcp.status, StatusCode::OK, "{}", mcp.json);
    let keys = s
        .cookie(&bob, Method::GET, &format!("/v1/stores/{app}/keys"), None)
        .await;
    assert!(
        keys.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|k| k["revokedAt"].is_string()),
        "{}",
        keys.json
    );
}

#[tokio::test]
async fn undoing_your_own_deletion_brings_your_keys_back() {
    let (s, _, bob, _, personal) = with_bob().await;
    let key = s.new_key(&bob, &personal).await;
    let r = s
        .cookie(
            &bob,
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let (rest, _) = s.key_reach(&key).await;
    assert_eq!(rest.error(), Code::StoreDeleting, "the key stops at once");
    let r = s
        .cookie(&bob, Method::POST, "/v1/account/undelete", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let (rest, mcp) = s.key_reach(&key).await;
    assert_eq!(rest.status, StatusCode::OK, "{}", rest.json);
    assert_eq!(mcp.status, StatusCode::OK, "{}", mcp.json);
}

#[tokio::test]
async fn a_key_follows_its_store() {
    let (s, root, bob, bob_id, _) = with_bob().await;
    let alice = s.sign_in("alice").await.unwrap();
    let me = s.cookie(&alice, Method::GET, "/v1/session", None).await;
    let alice_id = me.json["user"]["id"].as_str().unwrap().to_owned();
    let app = s.new_app(&bob, "Team").await;
    let key = s.new_key(&bob, &app).await;
    // Both copies of the key now name alice, as if the store had sat under her when the
    // key was made; the store sits under bob.
    let copies: Vec<(String, String)> = {
        let listed =
            s.e.db
                .query(&format!("store-keys#{app}"), "", 10, None)
                .await
                .unwrap();
        let hash = listed[0].doc["hash"].as_str().unwrap().to_owned();
        vec![
            (format!("key#{hash}"), "-".into()),
            (listed[0].pk.clone(), listed[0].sk.clone()),
        ]
    };
    for (pk, sk) in &copies {
        let mut item = s.e.db.get(pk, sk).await.unwrap().unwrap();
        item.doc["user_id"] = json!(alice_id);
        s.e.db
            .write(vec![knoggin_state::Write::put(
                item,
                knoggin_state::Cond::Any,
            )])
            .await
            .unwrap();
    }
    let r = s
        .token(
            &key,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "for the team" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let session = s.token(&key, Method::GET, "/v1/session", None).await;
    assert_eq!(
        session.json["user"]["id"],
        json!(bob_id),
        "{}",
        session.json
    );
    // Removing the person the key names changes nothing; removing the store's owner stops it.
    let r = s
        .cookie(
            &root,
            Method::DELETE,
            &format!("/v1/users/{alice_id}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let (rest, _) = s.key_reach(&key).await;
    assert_eq!(rest.status, StatusCode::OK, "{}", rest.json);
    let r = s
        .cookie(&root, Method::DELETE, &format!("/v1/users/{bob_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let (rest, _) = s.key_reach(&key).await;
    assert_eq!(reason(&rest), Some("account_removed"), "{}", rest.json);
}

/// A state database whose first listing of one partition fails, as an outage would.
#[derive(Debug)]
struct FailsOnce {
    inner: std::sync::Arc<dyn knoggin_state::StateDb>,
    pk: String,
    armed: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl knoggin_state::StateDb for FailsOnce {
    async fn get(
        &self,
        pk: &str,
        sk: &str,
    ) -> Result<Option<knoggin_state::Item>, knoggin_state::StateError> {
        self.inner.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<knoggin_state::Item>, knoggin_state::StateError> {
        if pk == self.pk && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(knoggin_state::StateError::Unavailable(
                "a test's fault".into(),
            ));
        }
        self.inner.query(pk, sk_prefix, limit, after).await
    }

    async fn write(
        &self,
        writes: Vec<knoggin_state::Write>,
    ) -> Result<(), knoggin_state::StateError> {
        self.inner.write(writes).await
    }
}

/// Log lines, for the tests that read what was logged.
#[derive(Clone, Default)]
struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Sink {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn a_failed_hand_over_still_cuts_the_person_off_and_never_erases_a_shared_app() {
    let sink = Sink::default();
    let writer = sink.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let (s, _, bob, bob_id, personal) = with_bob().await;
    let team = s.new_app(&bob, "Team").await;
    let key = s.new_key(&bob, &personal).await;
    // Apps cannot be shared through a route yet; the flag is set as sharing will set it.
    s.e.stores
        .update(user_id(&bob_id), store_id(&team), |r| {
            r.shared = true;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    // The removal runs over a database that fails the hand-over's first read.
    let failing: std::sync::Arc<dyn knoggin_state::StateDb> = std::sync::Arc::new(FailsOnce {
        inner: s.e.db.clone(),
        pk: format!("user-stores#{bob_id}"),
        armed: std::sync::atomic::AtomicBool::new(true),
    });
    let edge = EdgeState::new(
        s.config.clone(),
        EdgeParts {
            db: failing,
            field_keys: s.e.fields.clone(),
            clock: s.e.clock.clock(),
            host: None,
            local: None,
        },
    )
    .await
    .unwrap();
    let e = edge
        .mark_user_deleted(
            user_id(&bob_id),
            knoggin_state::record::DeletedBy::Admin,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    // The person is cut off all the same.
    let r = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    assert_eq!(r.json["signedIn"], false, "{}", r.json);
    let (rest, mcp) = s.key_reach(&key).await;
    assert_eq!(reason(&rest), Some("account_removed"), "{}", rest.json);
    assert_eq!(reason(&mcp), Some("account_removed"), "{}", mcp.json);
    // No store was marked, the shared app least of all.
    for store in [&team, &personal] {
        let record = s.e.stores.get(store_id(store)).await.unwrap().unwrap();
        assert_eq!(record.value.deleted_at_ms, None, "{store}");
    }
    // After the undo period the erase step erases nothing of the person.
    s.e.clock.advance(8 * MILLIS_PER_DAY);
    let mut asked = Vec::new();
    let report = knoggin_state::erase(s.e.db.clone(), s.e.clock.now(), 7, |id| {
        asked.push(id);
        async { Ok::<(), ()>(()) }
    })
    .await
    .unwrap();
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(
        (
            report.stores_erased,
            report.users_erased,
            report.stores_failed
        ),
        (0, 0, 1)
    );
    assert!(s.e.users.get(user_id(&bob_id)).await.unwrap().is_some());
    assert!(s.e.stores.get(store_id(&team)).await.unwrap().is_some());
    let logged = sink.text();
    let line = logged
        .lines()
        .find(|l| l.contains("shared_app_not_handed_on"))
        .unwrap_or_else(|| panic!("{logged}"));
    assert!(
        line.contains("ERROR") && line.contains(&bob_id) && line.contains(&team),
        "{line}"
    );
}

#[tokio::test]
async fn erase_skips_a_store_that_moved_a_moment_ago() {
    let (s, root, bob, bob_id, personal) = with_bob().await;
    let alice = s.sign_in("alice").await.unwrap();
    let me = s.cookie(&alice, Method::GET, "/v1/session", None).await;
    let alice_id = me.json["user"]["id"].as_str().unwrap().to_owned();
    let moved = s.new_app(&bob, "Moved").await;
    let r = s
        .cookie(&root, Method::DELETE, &format!("/v1/users/{bob_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    // The moment between the erase step's listing and its deletes: the app's ID index
    // already names its new owner.
    let mut index =
        s.e.db
            .get(&format!("store#{moved}"), "-")
            .await
            .unwrap()
            .unwrap();
    index.doc["user_id"] = json!(alice_id);
    s.e.db
        .write(vec![knoggin_state::Write::put(
            index,
            knoggin_state::Cond::Any,
        )])
        .await
        .unwrap();
    s.e.clock.advance(8 * MILLIS_PER_DAY);
    let mut asked = Vec::new();
    let report = knoggin_state::erase(s.e.db.clone(), s.e.clock.now(), 7, |id| {
        asked.push(id);
        async { Ok::<(), ()>(()) }
    })
    .await
    .unwrap();
    assert_eq!(
        asked,
        vec![store_id(&personal)],
        "only the store still under bob"
    );
    assert_eq!((report.stores_erased, report.users_erased), (1, 0));
    assert!(
        s.e.db
            .get(&format!("user-stores#{bob_id}"), &moved)
            .await
            .unwrap()
            .is_some(),
        "the moved app's records are left alone"
    );
}

/// Every route of the role table on `store`, each with a body its handler accepts, so that
/// the request reaches the store check.
fn role_routes(store: &str) -> Vec<(Method, String, Option<Value>)> {
    use knoggin_http::edge::access::ROLES;

    ROLES
        .iter()
        .map(|(method, pattern, _, _)| {
            let path = pattern
                .replace("{id}", store)
                .replace("{keyId}", &uuid::Uuid::now_v7().to_string())
                .replace("{userId}", &uuid::Uuid::now_v7().to_string())
                .replace("{snapshotId}", "0000000001-0000000001");
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let body = match (&method, pattern.ends_with("/keys")) {
                (&Method::POST, true) => Some(json!({ "name": "agent" })),
                (&Method::POST, false) if pattern.ends_with("/undo") => {
                    Some(json!({ "restore": uuid::Uuid::now_v7() }))
                }
                (&Method::POST, false) if pattern.ends_with("/members") => {
                    Some(json!({ "email": "nobody@test.example", "role": "viewer" }))
                }
                (&Method::PATCH, false) if pattern.ends_with("/members/{userId}") => {
                    Some(json!({ "role": "viewer" }))
                }
                (&Method::POST, false) if pattern.ends_with("/owner") => {
                    Some(json!({ "userId": uuid::Uuid::now_v7() }))
                }
                (&Method::POST | &Method::PATCH, false) => Some(json!({})),
                _ => None,
            };
            (method, path, body)
        })
        .collect()
}

fn no_such_store(r: &Resp) -> bool {
    r.status == StatusCode::NOT_FOUND && r.json["error"]["message"] == "No such store"
}

/// The role table on a local install with sign-in on: the owner, by a `knoggin open`
/// session, gets through the store check on every route; a cookie session from the public
/// address is refused exactly the key, store deletion and snapshot changing routes, and
/// gets through on the others.
#[tokio::test]
async fn a_local_cookie_session_and_the_owner_against_the_role_table() {
    let s = S::new(Role::Local, |_| {}).await;
    let alice = s.sign_in("alice").await.unwrap();
    let app = s
        .cookie(
            &alice,
            Method::POST,
            "/v1/stores",
            Some(json!({ "name": "notes" })),
        )
        .await;
    assert_eq!(app.status, StatusCode::CREATED, "{}", app.json);
    let app = app.json["id"].as_str().unwrap().to_owned();
    let owner_only = [
        "DELETE /v1/stores/{id}",
        "POST /v1/stores/{id}/keys",
        "POST /v1/stores/{id}/keys/{keyId}/rotate",
        "DELETE /v1/stores/{id}/keys/{keyId}",
        "POST /v1/stores/{id}/snapshots",
        "PATCH /v1/stores/{id}/snapshots/{snapshotId}",
        "DELETE /v1/stores/{id}/snapshots/{snapshotId}",
        "POST /v1/stores/{id}/restore",
        "DELETE /v1/stores/{id}/restore",
        "POST /v1/stores/{id}/restore/undo",
    ];
    let routes = role_routes(&app);
    for ((method, path, body), (_, pattern, _, _)) in
        routes.iter().zip(knoggin_http::edge::access::ROLES)
    {
        let r = s.cookie(&alice, method.clone(), path, body.clone()).await;
        if owner_only.contains(&format!("{method} {pattern}").as_str()) {
            assert_eq!(r.error(), Code::PermissionDenied, "{method} {path}");
            assert!(
                r.json["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("knoggin open"),
                "{method} {path}: {}",
                r.json
            );
        } else {
            assert!(
                !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
                "{method} {path}: {}",
                r.json
            );
        }
    }
    // The owner last: some of these change the app.
    let code = s.e.local.new_code(s.e.clock.now()).unwrap();
    let local = s.e.local.redeem(&code, s.e.clock.now()).unwrap().unwrap();
    for (method, path, body) in &routes {
        let r =
            s.e.bearer(
                support::edge::web(),
                &local,
                method.clone(),
                path,
                body.clone(),
            )
            .await;
        assert!(
            !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
            "{method} {path}: {}",
            r.json
        );
    }
}

/// A person the email index does not hold yet, as after an upgrade, is put in it by their
/// next request with an access token, and by their next web sign-in.
#[tokio::test]
async fn the_email_index_fills_in_at_the_next_sign_in() {
    use knoggin_state::testing::unindex_email;

    let s = S::new(Role::Server, |_| {}).await;
    s.sign_in("bob").await.unwrap();
    let by_email = || async {
        s.e.users
            .find_by_email("bob@test.example")
            .await
            .unwrap()
            .into_iter()
            .map(|u| u.value.id)
            .collect::<Vec<_>>()
    };
    let found = by_email().await;
    assert_eq!(found.len(), 1);
    let bob = found[0];
    unindex_email(&*s.e.db, bob).await;
    assert!(by_email().await.is_empty());
    let r = s
        .token(&s.access("bob"), Method::GET, "/v1/namespaces", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(by_email().await, [bob]);
    unindex_email(&*s.e.db, bob).await;
    assert!(by_email().await.is_empty());
    s.sign_in("bob").await.unwrap();
    assert_eq!(by_email().await, [bob]);
}

/// The role table, walked with every kind of caller: the owner's session gets through the
/// store check on its routes. Another person's session gets `not_found`, and so does a
/// server admin's who does not own the store except where the role table lets them in.
/// Server-admin-only routes refuse all other people. The owner's API keys of each
/// permission and access token are refused.
#[tokio::test]
async fn only_the_owner_reaches_a_store_by_its_id() {
    let (s, root, bob, _, _) = with_bob().await;
    let alice = s.sign_in("alice").await.unwrap();
    let app = s.new_app(&bob, "Work").await;
    let write_key = s.new_key(&bob, &app).await;
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{app}/keys"),
            Some(json!({ "name": "reader", "permissions": ["memory:read"] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let read_key = r.json["secret"].as_str().unwrap().to_owned();
    let token = s.access("bob");
    let routes = role_routes(&app);
    let rows = knoggin_http::edge::access::ROLES;
    for ((method, path, body), (_, pattern, _, admin)) in routes.iter().zip(rows) {
        let r = s.cookie(&alice, method.clone(), path, body.clone()).await;
        if pattern.starts_with("/v1/admin/") {
            assert_eq!(r.error(), Code::PermissionDenied, "{method} {path}");
        } else {
            assert!(
                no_such_store(&r),
                "another person: {method} {path}: {}",
                r.json
            );
        }
        let r = s.cookie(&root, method.clone(), path, body.clone()).await;
        if *admin {
            assert!(
                !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
                "a server admin: {method} {path}: {}",
                r.json
            );
        } else {
            assert!(
                no_such_store(&r),
                "a server admin: {method} {path}: {}",
                r.json
            );
        }
        for credential in [&read_key, &write_key, &token] {
            let r = s
                .token(credential, method.clone(), path, body.clone())
                .await;
            assert_eq!(r.error(), Code::PermissionDenied, "{method} {path}");
        }
    }
    // The owner last: some of these change the app. The server admin's routes are not
    // the owner's.
    for ((method, path, body), (_, pattern, _, _)) in routes.iter().zip(rows) {
        let r = s.cookie(&bob, method.clone(), path, body.clone()).await;
        if pattern.starts_with("/v1/admin/") {
            assert_eq!(r.error(), Code::PermissionDenied, "{method} {path}");
            continue;
        }
        assert!(
            !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
            "{method} {path}: {}",
            r.json
        );
    }
}

/// API keys of each permission and an access token, against every route the server
/// serves, sent as `TRACE` so that no handler runs: the routes with no store ID (the store
/// layer's and the edge's own) pass the check (the method router then answers), every
/// other route refuses them.
#[tokio::test]
async fn keys_and_tokens_reach_only_the_routes_with_no_store_id() {
    use knoggin_http::edge::access::{SELECTED, SELECTED_HERE};
    use knoggin_http::testing::{path_of, route_patterns};

    // Wide enough for a request per route and credential.
    let s = S::with(
        Role::Server,
        PUBLIC,
        |_| {},
        |c| {
            c.per_credential = Rate {
                per_second: 1000.0,
                burst: 1000.0,
            };
        },
    )
    .await;
    let bob = s.sign_in("bob").await.unwrap();
    let me = s.cookie(&bob, Method::GET, "/v1/session", None).await;
    let personal = me.json["personalStoreId"].as_str().unwrap().to_owned();
    let write_key = s.new_key(&bob, &personal).await;
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{personal}/keys"),
            Some(json!({ "name": "reader", "permissions": ["memory:read"] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let read_key = r.json["secret"].as_str().unwrap().to_owned();
    let token = s.access("bob");
    let patterns = route_patterns(&s.app);
    for pattern in &patterns {
        let path = path_of(pattern);
        for credential in [&read_key, &write_key, &token] {
            let r = s.token(credential, Method::TRACE, &path, None).await;
            if SELECTED.contains(&pattern.as_str()) || SELECTED_HERE.contains(&pattern.as_str()) {
                assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{pattern}");
            } else {
                assert_eq!(r.error(), Code::PermissionDenied, "{pattern}: {}", r.json);
            }
        }
    }
    for pattern in SELECTED.iter().chain(SELECTED_HERE) {
        assert!(patterns.iter().any(|p| p == pattern), "{pattern}");
    }
}

/// A server admin with no role in someone's store reaches its snapshot routes, and no
/// other route of it: they see default names and no notes, cannot set either, and keep a
/// snapshot as the server admin, which uses none of the store's kept places. The owner
/// sees the names and the admin's keep. Someone who is not an admin reaches nothing.
#[tokio::test]
async fn a_server_admin_outside_an_app_sees_default_names_and_no_notes() {
    let (s, root, bob, _, personal) = with_bob().await;
    let r = s
        .cookie(
            &bob,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "bob's" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let snaps = format!("/v1/stores/{personal}/snapshots");
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &snaps,
            Some(json!({ "name": "Before the cleanup", "note": "private" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap().to_owned();
    let one = format!("{snaps}/{id}");
    let seen = s.cookie(&root, Method::GET, &snaps, None).await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.json);
    let item = &seen.json["items"][0];
    assert_eq!(item["id"], id.as_str());
    assert_eq!(item["nameIsDefault"], true);
    assert!(item["name"].as_str().unwrap().starts_with("Manual, "));
    assert_eq!(item["note"], Value::Null);
    for body in [json!({ "name": "mine" }), json!({ "note": "mine" })] {
        let r = s.cookie(&root, Method::PATCH, &one, Some(body)).await;
        assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    }
    let r = s
        .cookie(&root, Method::PATCH, &one, Some(json!({ "kept": true })))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["keptBy"]["kind"], "server_admin");
    assert_eq!(r.json["nameIsDefault"], true);
    let own = s.cookie(&bob, Method::GET, &snaps, None).await;
    assert_eq!(own.json["items"][0]["name"], "Before the cleanup");
    assert_eq!(own.json["items"][0]["note"], "private");
    assert_eq!(own.json["items"][0]["keptBy"]["kind"], "server_admin");
    assert_eq!(
        own.json["limits"]["kept"], 0,
        "an operator keep counts against nobody"
    );
    assert_eq!(
        s.cookie(
            &root,
            Method::GET,
            &format!("/v1/stores/{personal}/restore"),
            None
        )
        .await
        .error(),
        Code::NotFound,
        "no restore yet"
    );
    // The store's other routes stay closed to the admin.
    for path in [
        format!("/v1/stores/{personal}"),
        format!("/v1/stores/{personal}/keys"),
        format!("/v1/stores/{personal}/status"),
    ] {
        let r = s.cookie(&root, Method::GET, &path, None).await;
        assert_eq!(r.error(), Code::NotFound, "{path}");
    }
    // Bob, no admin, reaches nothing of root's.
    let root_store =
        s.cookie(&root, Method::GET, "/v1/session", None).await.json["personalStoreId"]
            .as_str()
            .unwrap()
            .to_owned();
    let r = s
        .cookie(
            &bob,
            Method::GET,
            &format!("/v1/stores/{root_store}/snapshots"),
            None,
        )
        .await;
    assert_eq!(r.error(), Code::NotFound);
}

/// An access token on the snapshot routes with no store ID: it lists and takes snapshots
/// of the personal store, and does nothing else; it never brings forgotten memories back.
#[tokio::test]
async fn an_access_token_lists_and_takes_snapshots_only() {
    let (s, _, bob, _, _) = with_bob().await;
    let token = s.access("bob");
    let r = s
        .token(
            &token,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "hi" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let r = s
        .token(&token, Method::POST, "/v1/snapshots", Some(json!({})))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["createdBy"]["kind"], "key");
    let id = r.json["id"].as_str().unwrap().to_owned();
    let r = s.token(&token, Method::GET, "/v1/snapshots", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/v1/snapshots/{id}"),
            Some(json!({ "kept": true })),
        ),
        (Method::DELETE, format!("/v1/snapshots/{id}"), None),
        (
            Method::POST,
            "/v1/snapshots".to_owned(),
            Some(json!({ "keep": true })),
        ),
        (
            Method::POST,
            "/v1/restore".to_owned(),
            Some(json!({ "snapshot": id })),
        ),
        (
            Method::POST,
            "/v1/restore".to_owned(),
            Some(json!({ "snapshot": id, "undoForgets": true })),
        ),
        (
            Method::POST,
            "/v1/restore/undo".to_owned(),
            Some(json!({ "restore": uuid::Uuid::now_v7(), "undoForgets": true })),
        ),
        (Method::DELETE, "/v1/restore".to_owned(), None),
    ] {
        let r = s.token(&token, method.clone(), &path, body).await;
        assert_eq!(
            r.error(),
            Code::PermissionDenied,
            "{method} {path}: {}",
            r.json
        );
    }
    // The person may do it on the same store.
    let r = s
        .cookie(
            &bob,
            Method::PATCH,
            &format!("/v1/snapshots/{id}"),
            Some(json!({ "kept": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s.token(&token, Method::GET, "/v1/snapshots", None).await;
    let item = &r.json["items"][0];
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(item["id"], id.as_str());
    assert_eq!(item["kept"], true);
    assert_eq!(item["canReleaseKeep"], false);
    assert_eq!(item["releaseRemoves"], false);
    let refused = s
        .token(
            &token,
            Method::PATCH,
            &format!("/v1/snapshots/{id}"),
            Some(json!({ "kept": false })),
        )
        .await;
    assert_eq!(refused.error(), Code::PermissionDenied, "{}", refused.json);
}

// ---- shared apps ----

/// The user ID of the person with `cookie`.
async fn id_of(s: &S, cookie: &str) -> String {
    let me = s.cookie(cookie, Method::GET, "/v1/session", None).await;
    me.json["user"]["id"].as_str().unwrap().to_owned()
}

impl S {
    /// Turns sharing of `app` on or off with `cookie`.
    async fn set_shared(&self, cookie: &str, app: &str, on: bool) -> Resp {
        self.cookie(
            cookie,
            Method::PATCH,
            &format!("/v1/stores/{app}"),
            Some(json!({ "shared": on })),
        )
        .await
    }

    /// Adds `who@test.example` to `app` as `role`, with `cookie`.
    async fn add(&self, cookie: &str, app: &str, who: &str, role: &str) -> Resp {
        self.cookie(
            cookie,
            Method::POST,
            &format!("/v1/stores/{app}/members"),
            Some(json!({ "email": format!("{who}@test.example"), "role": role })),
        )
        .await
    }

    /// A browser request on the store `store` (the `Knoggin-Store` header).
    async fn in_store(
        &self,
        cookie: &str,
        store: &str,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> Resp {
        let c = format!("{}={cookie}", self.cookie_name());
        self.call(
            method,
            uri,
            body,
            &[
                ("cookie", &c),
                ("x-knoggin-ui", "1"),
                ("knoggin-store", store),
            ],
        )
        .await
    }

    /// `makerLeft` of every key of `app`, newest first, as `cookie` lists them.
    async fn maker_left(&self, cookie: &str, app: &str) -> Vec<bool> {
        let r = self
            .cookie(cookie, Method::GET, &format!("/v1/stores/{app}/keys"), None)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["makerLeft"].as_bool().unwrap())
            .collect()
    }

    /// Hands `app` to `to` with `cookie`, on the owner's route or, with `admin`, the server
    /// admin's.
    async fn hand_over(&self, cookie: &str, app: &str, to: &str, admin: bool) -> Resp {
        let base = if admin {
            "/v1/admin/stores"
        } else {
            "/v1/stores"
        };
        self.cookie(
            cookie,
            Method::POST,
            &format!("{base}/{app}/owner"),
            Some(json!({ "userId": to })),
        )
        .await
    }

    /// The role of the person with `cookie` in `app`, from their list of stores; `None`
    /// when it is not in the list.
    async fn role_in(&self, cookie: &str, app: &str) -> Option<String> {
        let r = self.cookie(cookie, Method::GET, "/v1/stores", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == app)
            .map(|s| s["role"].as_str().unwrap().to_owned())
    }

    /// The actions of `app`'s changes, read by `cookie`, oldest first.
    async fn changes(&self, cookie: &str, app: &str) -> Vec<String> {
        let r = self
            .cookie(
                cookie,
                Method::GET,
                &format!("/v1/stores/{app}/changes"),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["action"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// bob's shared app with alice as app admin, carol as editor and dave as viewer; root is a
/// server admin and eve is nobody in it.
struct Team {
    s: S,
    root: String,
    bob: String,
    bob_id: String,
    app: String,
    alice: String,
    alice_id: String,
    carol: String,
    dave: String,
    dave_id: String,
    eve: String,
}

async fn team() -> Team {
    team_on(S::new(Role::Server, |o| o.admin_subjects = vec!["root".into()]).await).await
}

/// [`team`] on the server `s`, whose `root` is a server admin.
async fn team_on(s: S) -> Team {
    let root = s.sign_in("root").await.unwrap();
    let bob = s.sign_in("bob").await.unwrap();
    let bob_id = id_of(&s, &bob).await;
    let app = s.new_app(&bob, "Team").await;
    let r = s.set_shared(&bob, &app, true).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["shared"], true);
    let mut cookies = Vec::new();
    for (who, role) in [("alice", "admin"), ("carol", "editor"), ("dave", "viewer")] {
        let cookie = s.sign_in(who).await.unwrap();
        let r = s.add(&bob, &app, who, role).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        cookies.push(cookie);
    }
    let eve = s.sign_in("eve").await.unwrap();
    let [alice, carol, dave] = <[String; 3]>::try_from(cookies).unwrap();
    let alice_id = id_of(&s, &alice).await;
    let dave_id = id_of(&s, &dave).await;
    Team {
        s,
        root,
        bob,
        bob_id,
        app,
        alice,
        alice_id,
        carol,
        dave,
        dave_id,
        eve,
    }
}

/// The role table, walked by every role in a shared app: each gets through the store check
/// where its role is high enough and is refused below it; someone who is not in the app
/// gets `not_found`, including a server admin on routes whose rows do not let them in.
/// The server-admin-only routes refuse people without server admin access.
#[tokio::test]
async fn every_role_against_the_role_table() {
    use knoggin_http::edge::access::{ROLES, StoreRole, role_of};

    let t = team().await;
    let s = &t.s;
    let routes = role_routes(&t.app);
    for ((method, path, body), (_, pattern, _, admin)) in routes.iter().zip(ROLES) {
        let r = s.cookie(&t.eve, method.clone(), path, body.clone()).await;
        if pattern.starts_with("/v1/admin/") {
            assert_eq!(r.error(), Code::PermissionDenied, "eve: {method} {path}");
        } else {
            assert!(no_such_store(&r), "eve: {method} {path}: {}", r.json);
        }
        let r = s.cookie(&t.root, method.clone(), path, body.clone()).await;
        if *admin {
            assert!(
                !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
                "a server admin: {method} {path}: {}",
                r.json
            );
        } else {
            assert!(
                no_such_store(&r),
                "a server admin: {method} {path}: {}",
                r.json
            );
        }
    }
    // Lowest first; the owner last, as some of these change the app.
    for (role, cookie) in [
        (StoreRole::Viewer, &t.dave),
        (StoreRole::Editor, &t.carol),
        (StoreRole::Admin, &t.alice),
        (StoreRole::Owner, &t.bob),
    ] {
        for ((method, path, body), (m, pattern, _, _)) in routes.iter().zip(ROLES) {
            let r = s.cookie(cookie, method.clone(), path, body.clone()).await;
            if pattern.starts_with("/v1/admin/") {
                // Only server admins reach these, whatever their role in the app.
                assert_eq!(
                    r.error(),
                    Code::PermissionDenied,
                    "{role:?}: {method} {path}"
                );
                continue;
            }
            // Taking someone else out needs an app admin; leaving needs any role.
            let least = if *m == "DELETE" && pattern.ends_with("/members/{userId}") {
                StoreRole::Admin
            } else {
                role_of(m, pattern).unwrap()
            };
            if role >= least {
                assert!(
                    !no_such_store(&r) && r.status != StatusCode::FORBIDDEN,
                    "{role:?}: {method} {path}: {}",
                    r.json
                );
            } else {
                assert_eq!(
                    r.error(),
                    Code::PermissionDenied,
                    "{role:?}: {method} {path}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_viewer_session_cannot_write() {
    let t = team().await;
    let s = &t.s;
    let memory = Some(json!({ "summary": "team decision" }));
    let r = s
        .in_store(
            &t.dave,
            &t.app,
            Method::POST,
            "/v1/memories",
            memory.clone(),
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    let r = s
        .in_store(&t.carol, &t.app, Method::POST, "/v1/memories", memory)
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let r = s
        .in_store(&t.dave, &t.app, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["items"].as_array().unwrap().len(), 1, "{}", r.json);
}

#[tokio::test]
async fn adding_by_email_puts_the_person_in_at_once() {
    let (s, _, bob, bob_id, _) = with_bob().await;
    let alice = s.sign_in("alice").await.unwrap();
    let alice_id = id_of(&s, &alice).await;
    let app = s.new_app(&bob, "Team").await;
    s.set_shared(&bob, &app, true).await;
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{app}/members"),
            Some(json!({ "email": " Alice@Test.Example ", "role": "editor" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["userId"], alice_id.as_str());
    assert_eq!(r.json["role"], "editor");
    assert_eq!(r.json["addedBy"], bob_id.as_str());
    assert_eq!(r.json["status"], "active");
    // Her next list has the app, with her role and who added her.
    let r = s.cookie(&alice, Method::GET, "/v1/stores", None).await;
    let row = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == app.as_str())
        .unwrap_or_else(|| panic!("{}", r.json))
        .clone();
    assert_eq!(row["role"], "editor");
    assert_eq!(row["shared"], true);
    assert_eq!(row["owner"]["id"], bob_id.as_str());
    assert_eq!(row["addedBy"], bob_id.as_str());
    assert!(row["addedAt"].is_string());
    let r = s
        .cookie(&alice, Method::GET, &format!("/v1/stores/{app}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["people"], 2);
    assert!(r.json["owner"].get("name").is_some(), "{}", r.json);
    // The owner first, then the people in order of joining.
    let r = s
        .cookie(
            &alice,
            Method::GET,
            &format!("/v1/stores/{app}/members"),
            None,
        )
        .await;
    let people: Vec<(&str, &str)> = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["userId"].as_str().unwrap(), m["role"].as_str().unwrap()))
        .collect();
    assert_eq!(
        people,
        [(bob_id.as_str(), "owner"), (alice_id.as_str(), "editor")]
    );
    assert_eq!(r.json["items"][1]["email"], "alice@test.example");
    // The owner's own list says the owner.
    let r = s.cookie(&bob, Method::GET, "/v1/stores", None).await;
    let row = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == app.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        (row["role"].clone(), row["addedBy"].clone()),
        (json!("owner"), Value::Null)
    );
    // Adding her again, or the owner, is refused.
    for who in ["alice", "bob"] {
        assert_eq!(
            s.add(&bob, &app, who, "viewer").await.error(),
            Code::AlreadyExists,
            "{who}"
        );
    }
}

#[tokio::test]
async fn adding_an_unknown_email_is_not_found() {
    use knoggin_state::{NewStore, NewUser};

    let (s, root, bob, _, _) = with_bob().await;
    let app = s.new_app(&bob, "Team").await;
    s.set_shared(&bob, &app, true).await;
    let r = s.add(&bob, &app, "nobody", "viewer").await;
    assert_eq!(r.error(), Code::NotFound);
    assert_eq!(reason(&r), Some("no_such_user"), "{}", r.json);
    // Someone who is scheduled for deletion is not found either.
    let carol = s.sign_in("carol").await.unwrap();
    let carol_id = id_of(&s, &carol).await;
    let r = s
        .cookie(
            &root,
            Method::DELETE,
            &format!("/v1/users/{carol_id}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        reason(&s.add(&bob, &app, "carol", "viewer").await),
        Some("no_such_user")
    );
    // Two accounts with one address: the add names neither.
    s.sign_in("dan").await.unwrap();
    let now = s.e.clock.now();
    s.e.users
        .create(
            NewUser {
                id: knoggin_core::UserId::from_uuid(uuid::Uuid::now_v7()),
                issuer: "https://other.example".into(),
                subject: Sensitive::new("dan-elsewhere".into()),
                email: Some(Sensitive::new("dan@test.example".into())),
                email_verified: true,
                name: None,
            },
            NewStore {
                id: knoggin_core::StoreId::from_uuid(uuid::Uuid::now_v7()),
                name: Sensitive::new("Personal".into()),
            },
            now,
        )
        .await
        .unwrap();
    let r = s.add(&bob, &app, "dan", "viewer").await;
    assert_eq!(r.error(), Code::Conflict);
    assert_eq!(reason(&r), Some("ambiguous_email"), "{}", r.json);
}

#[tokio::test]
async fn adding_needs_a_shared_app() {
    let (s, _, bob, _, _) = with_bob().await;
    s.sign_in("alice").await.unwrap();
    let app = s.new_app(&bob, "Team").await;
    let r = s.add(&bob, &app, "alice", "editor").await;
    assert_eq!(r.error(), Code::Conflict);
    assert_eq!(reason(&r), Some("not_shared"), "{}", r.json);
    s.set_shared(&bob, &app, true).await;
    for (email, role) in [
        ("alice@test.example", "owner"),
        ("ålice@test.example", "editor"),
    ] {
        let r = s
            .cookie(
                &bob,
                Method::POST,
                &format!("/v1/stores/{app}/members"),
                Some(json!({ "email": email, "role": role })),
            )
            .await;
        assert_eq!(r.error(), Code::InvalidArgument, "{email} {role}");
    }
}

#[tokio::test]
async fn the_31st_add_in_an_hour_is_refused() {
    let (s, _, bob, _, _) = with_bob().await;
    let app = s.new_app(&bob, "Team").await;
    s.set_shared(&bob, &app, true).await;
    for i in 0..30 {
        let r = s.add(&bob, &app, &format!("nobody{i}"), "viewer").await;
        assert_eq!(reason(&r), Some("no_such_user"), "{i}: {}", r.json);
    }
    let r = s.add(&bob, &app, "nobody", "viewer").await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    // At most 30 in any hour: none comes back before the first attempt is an hour old.
    s.e.clock.advance(2 * 60_000);
    let r = s.add(&bob, &app, "nobody", "viewer").await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    s.e.clock.advance(HOUR - 2 * 60_000);
    let r = s.add(&bob, &app, "nobody", "viewer").await;
    assert_eq!(reason(&r), Some("no_such_user"), "{}", r.json);
}

/// A shared app marked deleted is still its owner's until it is erased: it counts toward
/// the limit, so its undo never takes the owner past it.
#[tokio::test]
async fn a_deleted_shared_app_counts_toward_the_limit() {
    let s = S::with(Role::Server, PUBLIC, |_| {}, |c| c.shared_apps_per_user = 1).await;
    let bob = s.sign_in("bob").await.unwrap();
    let (one, two) = (s.new_app(&bob, "One").await, s.new_app(&bob, "Two").await);
    assert_eq!(s.set_shared(&bob, &one, true).await.status, StatusCode::OK);
    let r = s
        .cookie(&bob, Method::DELETE, &format!("/v1/stores/{one}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s.set_shared(&bob, &two, true).await;
    assert_eq!(reason(&r), Some("shared_app_limit"), "{}", r.json);
    let r = s
        .cookie(
            &bob,
            Method::POST,
            &format!("/v1/stores/{one}/undelete"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["shared"], true);
}

#[tokio::test]
async fn a_personal_store_cannot_be_shared_or_handed_over() {
    let (s, root, bob, _, personal) = with_bob().await;
    let r = s.set_shared(&bob, &personal, true).await;
    assert_eq!(r.error(), Code::InvalidArgument, "{}", r.json);
    let r = s.add(&bob, &personal, "alice", "viewer").await;
    assert_eq!(reason(&r), Some("not_shared"), "{}", r.json);
    // Nor does it have people or changes to list, or a member to change or take out.
    let alice_id = id_of(&s, &s.sign_in("alice").await.unwrap()).await;
    let member = format!("/v1/stores/{personal}/members/{alice_id}");
    for (method, path, body) in [
        (Method::GET, format!("/v1/stores/{personal}/members"), None),
        (Method::GET, format!("/v1/stores/{personal}/changes"), None),
        (
            Method::PATCH,
            member.clone(),
            Some(json!({ "role": "editor" })),
        ),
        (Method::DELETE, member, None),
        (
            Method::POST,
            format!("/v1/stores/{personal}/owner"),
            Some(json!({ "userId": alice_id })),
        ),
    ] {
        let r = s.cookie(&bob, method.clone(), &path, body).await;
        assert_eq!(r.error(), Code::Conflict, "{method} {path}: {}", r.json);
        assert_eq!(
            reason(&r),
            Some("not_shared"),
            "{method} {path}: {}",
            r.json
        );
    }
    // Nor can a server admin give it an owner.
    let r = s
        .cookie(
            &root,
            Method::POST,
            &format!("/v1/admin/stores/{personal}/owner"),
            Some(json!({ "userId": alice_id })),
        )
        .await;
    assert_eq!(reason(&r), Some("not_shared"), "{}", r.json);
}

#[tokio::test]
async fn owning_more_shared_apps_than_the_limit_is_refused_and_sharing_off_needs_nobody_else() {
    let s = S::with(Role::Server, PUBLIC, |_| {}, |c| c.shared_apps_per_user = 1).await;
    let bob = s.sign_in("bob").await.unwrap();
    s.sign_in("alice").await.unwrap();
    let (one, two) = (s.new_app(&bob, "One").await, s.new_app(&bob, "Two").await);
    assert_eq!(s.set_shared(&bob, &one, true).await.status, StatusCode::OK);
    let r = s.set_shared(&bob, &two, true).await;
    assert_eq!(r.error(), Code::ResourceExhausted);
    assert_eq!(reason(&r), Some("shared_app_limit"), "{}", r.json);
    // Sharing and isolation are not changed together, and a shared app keeps its container.
    let r = s
        .cookie(
            &bob,
            Method::PATCH,
            &format!("/v1/stores/{one}"),
            Some(json!({ "isolated": true })),
        )
        .await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(
        s.add(&bob, &one, "alice", "viewer").await.status,
        StatusCode::CREATED
    );
    let r = s.set_shared(&bob, &one, false).await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(r.json["error"]["message"], "Remove everyone first.");
    let alice_id = s
        .cookie(
            &bob,
            Method::GET,
            &format!("/v1/stores/{one}/members"),
            None,
        )
        .await
        .json["items"][1]["userId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = s
        .cookie(
            &bob,
            Method::DELETE,
            &format!("/v1/stores/{one}/members/{alice_id}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = s.set_shared(&bob, &one, false).await;
    assert_eq!(
        (r.status, r.json["shared"].clone()),
        (StatusCode::OK, json!(false))
    );
    assert_eq!(s.set_shared(&bob, &two, true).await.status, StatusCode::OK);
}

/// Lets a second operation finish just before the first write under `pk`.
struct WritesFirst {
    inner: std::sync::Arc<dyn knoggin_state::StateDb>,
    pk: String,
    before: std::sync::Mutex<Option<futures_util::future::BoxFuture<'static, ()>>>,
}

impl std::fmt::Debug for WritesFirst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WritesFirst")
            .field("pk", &self.pk)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl knoggin_state::StateDb for WritesFirst {
    async fn get(
        &self,
        pk: &str,
        sk: &str,
    ) -> Result<Option<knoggin_state::Item>, knoggin_state::StateError> {
        self.inner.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<knoggin_state::Item>, knoggin_state::StateError> {
        self.inner.query(pk, sk_prefix, limit, after).await
    }

    async fn write(
        &self,
        writes: Vec<knoggin_state::Write>,
    ) -> Result<(), knoggin_state::StateError> {
        let ours = writes
            .iter()
            .any(|w| matches!(w, knoggin_state::Write::Put { item, .. } if item.pk == self.pk));
        let before = if ours {
            self.before.lock().unwrap().take()
        } else {
            None
        };
        if let Some(before) = before {
            before.await;
        }
        self.inner.write(writes).await
    }
}

#[tokio::test]
async fn a_sharing_toggle_retries_after_only_the_account_changes() {
    let mut s = S::with(Role::Server, PUBLIC, |_| {}, |c| c.shared_apps_per_user = 1).await;
    let bob = s.sign_in("bob").await.unwrap();
    let bob_id = user_id(&id_of(&s, &bob).await);
    let app = s.new_app(&bob, "Before").await;
    let users = knoggin_state::Users::new(s.e.db.clone(), s.e.fields.clone());
    let db = std::sync::Arc::new(WritesFirst {
        inner: s.e.db.clone(),
        pk: format!("user-stores#{bob_id}"),
        before: std::sync::Mutex::new(Some(Box::pin(async move {
            users
                .update(bob_id, |u| {
                    u.name = Some(Sensitive::new("Updated name".into()));
                    Ok::<_, knoggin_state::StateError>(())
                })
                .await
                .unwrap();
        }))),
    });
    s.serve(s.config.clone(), db.clone()).await;
    let r = s
        .cookie(
            &bob,
            Method::PATCH,
            &format!("/v1/stores/{app}"),
            Some(json!({"name": "After", "shared": true})),
        )
        .await;
    assert!(
        db.before.lock().unwrap().is_none(),
        "the account update landed"
    );
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["name"], "After");
    assert_eq!(r.json["shared"], true);
    let account = knoggin_state::Users::new(s.e.db.clone(), s.e.fields.clone())
        .get(bob_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.value.name.unwrap().expose(), "Updated name");
    let record = s.e.stores.get(store_id(&app)).await.unwrap().unwrap().value;
    assert_eq!(record.name.expose(), "After");
    assert!(record.shared);
}

#[tokio::test]
async fn a_sharing_toggle_recounts_after_another_app_takes_the_last_place() {
    let mut s = S::with(Role::Server, PUBLIC, |_| {}, |c| c.shared_apps_per_user = 1).await;
    let bob = s.sign_in("bob").await.unwrap();
    let bob_id = id_of(&s, &bob).await;
    let (first, second) = (
        s.new_app(&bob, "First").await,
        s.new_app(&bob, "Second").await,
    );
    let edge = s.app.clone();
    let cookie = format!("{}={bob}", s.cookie_name());
    let other = s.request(
        Method::PATCH,
        &format!("/v1/stores/{second}"),
        Some(json!({"shared": true})),
        &[("cookie", &cookie), ("x-knoggin-ui", "1")],
    );
    let db = std::sync::Arc::new(WritesFirst {
        inner: s.e.db.clone(),
        pk: format!("user-stores#{bob_id}"),
        before: std::sync::Mutex::new(Some(Box::pin(async move {
            let r = send(&edge, other).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            assert_eq!(r.json["shared"], true);
        }))),
    });
    s.serve(s.config.clone(), db.clone()).await;
    let r = s.set_shared(&bob, &first, true).await;
    assert!(
        db.before.lock().unwrap().is_none(),
        "the other toggle landed"
    );
    assert_eq!(r.error(), Code::ResourceExhausted);
    assert_eq!(reason(&r), Some("shared_app_limit"), "{}", r.json);
    assert_eq!(r.json["error"]["message"], "You already own 1 shared app.");
    let owned = s.e.stores.list(user_id(&bob_id)).await.unwrap();
    let shared: Vec<_> = owned
        .iter()
        .filter(|r| r.value.shared)
        .map(|r| r.value.id)
        .collect();
    assert_eq!(shared, [store_id(&second)]);
}

/// Someone added while sharing is being turned off is seen: the turn-off is refused, as it
/// is when they were in before, and the app stays shared with them in it.
#[tokio::test]
async fn an_add_landing_while_sharing_is_turned_off_refuses_it() {
    let (mut s, _, bob, bob_id, _) = with_bob().await;
    let alice = s.sign_in("alice").await.unwrap();
    let alice_id = id_of(&s, &alice).await;
    let app = s.new_app(&bob, "Team").await;
    assert_eq!(s.set_shared(&bob, &app, true).await.status, StatusCode::OK);
    let now = s.e.clock.now();
    let (owner, person) = (user_id(&bob_id), user_id(&alice_id));
    let member = Member {
        store_id: store_id(&app),
        user_id: person,
        role: MemberRole::Viewer,
        joined_ms: now,
        role_since_ms: now,
        added_by: Some(owner),
    };
    let event = AppEvent {
        id: uuid::Uuid::now_v7(),
        at_ms: now,
        actor: Some(owner),
        actor_key: None,
        as_server_admin: false,
        action: AppAction::MemberAdded,
        subject: Some(person),
        detail: None,
    };
    // The add lands right before the write of sharing off, the entry of that change being
    // the only item it puts under the app's changes.
    let members = knoggin_state::Members::new(s.e.db.clone(), s.e.fields.clone());
    let db = std::sync::Arc::new(WritesFirst {
        inner: s.e.db.clone(),
        pk: format!("store-events#{app}"),
        before: std::sync::Mutex::new(Some(Box::pin(async move {
            members.add(&member, &event).await.unwrap();
        }))),
    });
    s.serve(s.config.clone(), db.clone()).await;
    let r = s.set_shared(&bob, &app, false).await;
    assert!(db.before.lock().unwrap().is_none(), "the add landed");
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(r.json["error"]["message"], "Remove everyone first.");
    let record = s.e.stores.get(store_id(&app)).await.unwrap().unwrap();
    assert!(record.value.shared);
    let r = s
        .cookie(
            &bob,
            Method::GET,
            &format!("/v1/stores/{app}/members"),
            None,
        )
        .await;
    assert_eq!(
        r.json["items"][1]["userId"],
        alice_id.as_str(),
        "{}",
        r.json
    );
    assert_eq!(
        s.changes(&bob, &app).await,
        ["sharing_on", "member_added"],
        "no sharing_off was written"
    );
}

#[tokio::test]
async fn sharing_is_refused_with_sign_in_off_and_on_a_local_install() {
    let local = S::new(Role::Local, |_| {}).await;
    let alice = local.sign_in("alice").await.unwrap();
    let app = local.new_app(&alice, "Team").await;
    let refused =
        |r: &Resp| r.error() == Code::Conflict && reason(r) == Some("sharing_unavailable");
    assert!(refused(&local.set_shared(&alice, &app, true).await));
    let r = local
        .cookie(
            &alice,
            Method::GET,
            &format!("/v1/stores/{app}/members"),
            None,
        )
        .await;
    assert!(refused(&r), "{}", r.json);
    // A server with sign-in off has one user too.
    let off = EdgeEnv::with(|c| c.role = Role::Server).await;
    let app = off.app("Team").await;
    let r = off
        .local(
            Method::PATCH,
            &format!("/v1/stores/{app}"),
            Some(json!({ "shared": true })),
        )
        .await;
    assert!(refused(&r), "{}", r.json);
    let r = off
        .local(Method::GET, &format!("/v1/stores/{app}/changes"), None)
        .await;
    assert!(refused(&r), "{}", r.json);
}

#[tokio::test]
async fn removing_someone_revokes_their_keys_by_default() {
    let t = team().await;
    let s = &t.s;
    let key = s.new_key(&t.alice, &t.app).await;
    assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK);
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{}/members/{}", t.app, t.alice_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.key_reach(&key).await.0.error(), Code::Unauthenticated);
    // She is out at once.
    let r = s
        .cookie(
            &t.alice,
            Method::GET,
            &format!("/v1/stores/{}", t.app),
            None,
        )
        .await;
    assert!(no_such_store(&r), "{}", r.json);
    let r = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("/v1/stores/{}/changes", t.app),
            None,
        )
        .await;
    let last = r.json["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["action"], "member_removed");
    assert_eq!(last["subject"], t.alice_id.as_str());
    assert_eq!(last["detail"]["revokedKeys"], 1);
}

#[tokio::test]
async fn unticking_keeps_their_keys_and_flags_them() {
    let t = team().await;
    let s = &t.s;
    let key = s.new_key(&t.alice, &t.app).await;
    let own = s.new_key(&t.bob, &t.app).await;
    assert_eq!(s.maker_left(&t.bob, &t.app).await, [false, false]);
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!(
                "/v1/stores/{}/members/{}?revokeKeys=false",
                t.app, t.alice_id
            ),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK);
    // Hers is flagged, newest first; the owner's is not.
    assert_eq!(s.maker_left(&t.bob, &t.app).await, [false, true]);
    // She is in the app no more, and the list still names her.
    let r = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("/v1/stores/{}/keys", t.app),
            None,
        )
        .await;
    assert_eq!(
        r.json["items"][1]["createdBy"],
        json!({ "id": t.alice_id, "name": "alice" }),
        "{}",
        r.json
    );
    for (key, left) in [(&key, true), (&own, false)] {
        let r = s.token(key, Method::GET, "/v1/session", None).await;
        assert_eq!(r.json["credential"]["makerLeft"], left, "{}", r.json);
    }
}

#[tokio::test]
async fn a_demoted_app_admins_keys_are_flagged() {
    let t = team().await;
    let s = &t.s;
    let key = s.new_key(&t.alice, &t.app).await;
    let alice = format!("/v1/stores/{}/members/{}", t.app, t.alice_id);
    for (role, left) in [("editor", true), ("viewer", true), ("admin", false)] {
        let r = s
            .cookie(&t.bob, Method::PATCH, &alice, Some(json!({ "role": role })))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        assert_eq!(s.maker_left(&t.carol, &t.app).await, [left], "{role}");
        let r = s.token(&key, Method::GET, "/v1/session", None).await;
        assert_eq!(
            r.json["credential"]["makerLeft"], left,
            "{role}: {}",
            r.json
        );
        // Flagged, not stopped.
        assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK, "{role}");
    }
    // A key of an app that is not shared is never flagged.
    let app = s.new_app(&t.bob, "Alone").await;
    s.new_key(&t.bob, &app).await;
    assert_eq!(s.maker_left(&t.bob, &app).await, [false]);
}

/// A removed person's next request is `not_found`, and the event stream they had open ends
/// at its next check, within a minute.
#[tokio::test]
async fn a_removed_member_gets_not_found_and_their_stream_ends() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let t = team().await;
    let s = &t.s;
    let r = s
        .in_store(&t.dave, &t.app, Method::GET, "/v1/memories", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let cookie = format!("{}={}", s.cookie_name(), t.dave);
    let events = s.request(
        Method::GET,
        "/v1/ui/events",
        None,
        &[
            ("cookie", &cookie),
            ("x-knoggin-ui", "1"),
            ("knoggin-store", &t.app),
        ],
    );
    let stream = s.app.clone().oneshot(events).await.unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let mut stream = stream.into_body();
    let r = s
        .cookie(
            &t.alice,
            Method::DELETE,
            &format!("/v1/stores/{}/members/{}", t.app, t.dave_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = s
        .in_store(&t.dave, &t.app, Method::GET, "/v1/memories", None)
        .await;
    assert!(no_such_store(&r), "{}", r.json);
    let r = s.cookie(&t.dave, Method::GET, "/v1/stores", None).await;
    assert!(
        !r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == t.app.as_str()),
        "{}",
        r.json
    );
    // A minute on, the stream's check fails and the stream ends with an error (a stream
    // that ends cleanly was ended by its store closing, later).
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    let mut end = None;
    for _ in 0..100 {
        match stream.frame().await {
            Some(Ok(_)) => {}
            other => {
                end = Some(other.is_some_and(|f| f.is_err()));
                break;
            }
        }
    }
    assert_eq!(end, Some(true), "the stream ends at its check");
}

/// A member record left on an app that is no longer shared (written past the routes, which
/// never leave one) gives nothing: not the app, its list entry or its people.
#[tokio::test]
async fn a_member_record_on_an_unshared_store_grants_nothing() {
    let t = team().await;
    let s = &t.s;
    let bob = knoggin_core::UserId::from_uuid(t.bob_id.parse().unwrap());
    s.e.stores
        .update(bob, store_id(&t.app), |r| {
            r.shared = false;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    for cookie in [&t.alice, &t.dave] {
        let r = s
            .cookie(cookie, Method::GET, &format!("/v1/stores/{}", t.app), None)
            .await;
        assert!(no_such_store(&r), "{}", r.json);
        let r = s
            .in_store(cookie, &t.app, Method::GET, "/v1/memories", None)
            .await;
        assert!(no_such_store(&r), "{}", r.json);
        let r = s.cookie(cookie, Method::GET, "/v1/stores", None).await;
        assert!(
            !r.json["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["id"] == t.app.as_str()),
            "{}",
            r.json
        );
    }
    let r = s
        .cookie(
            &t.alice,
            Method::GET,
            &format!("/v1/stores/{}/members", t.app),
            None,
        )
        .await;
    assert!(no_such_store(&r), "{}", r.json);
}

/// Turning sharing on moves the app to a container of its own: the container that last
/// opened it is asked to park at once.
#[tokio::test]
async fn turning_sharing_on_asks_the_holder_to_park() {
    use std::sync::{Arc, Mutex};

    use knoggin_state::record::{Holder, Lease, LeaseState, ParkReason, Slot};

    let (s, _, bob, bob_id, _) = with_bob().await;
    let bob_id = knoggin_core::UserId::from_uuid(bob_id.parse().unwrap());
    let app = s.new_app(&bob, "Team").await;
    let asked: Arc<Mutex<Vec<(Slot, ParkReason)>>> = Arc::default();
    let seen = asked.clone();
    s.e.edge
        .set_ask_park(Arc::new(move |slot, reason, _recorded| {
            seen.lock().unwrap().push((slot, reason));
            Box::pin(async {})
        }));
    let mut lease = Lease::default();
    lease.generation = 1;
    lease.container_id = Some(uuid::Uuid::now_v7());
    lease.set_state(LeaseState::Warm, s.e.clock.now());
    knoggin_state::Leases::new(s.e.db.clone())
        .put(Slot::User(bob_id), &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
    s.e.stores
        .update(bob_id, store_id(&app), |r| {
            r.holder = Some(Holder {
                slot: Slot::User(bob_id),
                generation: 1,
            });
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let r = s.set_shared(&bob, &app, true).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        *asked.lock().unwrap(),
        [(Slot::User(bob_id), ParkReason::Moved)]
    );
}

/// A key rotated by an app admin is made by them: `createdBy` names whoever rotated it.
#[tokio::test]
async fn rotating_a_key_records_who_rotated_it() {
    let t = team().await;
    let s = &t.s;
    let keys = format!("/v1/stores/{}/keys", t.app);
    let r = s
        .cookie(
            &t.bob,
            Method::POST,
            &keys,
            Some(json!({ "name": "agent" })),
        )
        .await;
    assert_eq!(
        r.json["key"]["createdBy"],
        json!({ "id": t.bob_id, "name": "bob" }),
        "{}",
        r.json
    );
    let old = r.json["key"]["id"].as_str().unwrap().to_owned();
    let r = s
        .cookie(
            &t.alice,
            Method::POST,
            &format!("{keys}/{old}/rotate"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(
        r.json["key"]["createdBy"],
        json!({ "id": t.alice_id, "name": "alice" }),
        "{}",
        r.json
    );
    let new = r.json["key"]["id"].clone();
    let r = s.cookie(&t.carol, Method::GET, &keys, None).await;
    let listed = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == new)
        .cloned()
        .unwrap();
    assert_eq!(
        listed["createdBy"],
        json!({ "id": t.alice_id, "name": "alice" })
    );
}

#[tokio::test]
async fn the_owner_cannot_leave() {
    let t = team().await;
    let r =
        t.s.cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{}/members/{}", t.app, t.bob_id),
            None,
        )
        .await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(
        r.json["error"]["message"],
        format!(
            "Hand the app to someone else first: POST /v1/stores/{}/owner.",
            t.app
        )
    );
}

#[tokio::test]
async fn an_app_admin_cannot_remove_the_owner() {
    let t = team().await;
    let s = &t.s;
    let owner = format!("/v1/stores/{}/members/{}", t.app, t.bob_id);
    let r = s.cookie(&t.alice, Method::DELETE, &owner, None).await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &owner,
            Some(json!({ "role": "viewer" })),
        )
        .await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    // An editor takes nobody out; a viewer may leave.
    let dave = format!("/v1/stores/{}/members/{}", t.app, t.dave_id);
    let r = s.cookie(&t.carol, Method::DELETE, &dave, None).await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    let r = s.cookie(&t.dave, Method::DELETE, &dave, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = s
        .cookie(&t.dave, Method::GET, &format!("/v1/stores/{}", t.app), None)
        .await;
    assert!(no_such_store(&r), "{}", r.json);
}

/// Every change of a shared app is in its list of changes, oldest first; an app that is
/// not shared keeps no list.
#[tokio::test]
async fn every_change_writes_its_record() {
    let t = team().await;
    let s = &t.s;
    let app = format!("/v1/stores/{}", t.app);
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &format!("{app}/members/{}", t.dave_id),
            Some(json!({ "role": "editor" })),
        )
        .await;
    assert_eq!(r.json["role"], "editor", "{}", r.json);
    let r = s
        .cookie(
            &t.alice,
            Method::POST,
            &format!("{app}/keys"),
            Some(json!({ "name": "laptop-agent" })),
        )
        .await;
    let key = r.json["key"]["id"].as_str().unwrap().to_owned();
    let r = s
        .cookie(
            &t.alice,
            Method::POST,
            &format!("{app}/keys/{key}/rotate"),
            None,
        )
        .await;
    let key = r.json["key"]["id"].as_str().unwrap().to_owned();
    let r = s
        .cookie(&t.alice, Method::DELETE, &format!("{app}/keys/{key}"), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &app,
            Some(json!({ "name": "Team 2" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s
        .cookie(
            &t.dave,
            Method::DELETE,
            &format!("{app}/members/{}", t.dave_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("{app}/members/{}", t.alice_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        s.cookie(&t.bob, Method::DELETE, &app, None).await.status,
        StatusCode::OK
    );
    let r = s
        .cookie(&t.bob, Method::POST, &format!("{app}/undelete"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let carol_id = id_of(s, &t.carol).await;
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("{app}/members/{carol_id}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        s.set_shared(&t.bob, &t.app, false).await.status,
        StatusCode::OK
    );
    assert_eq!(
        s.changes(&t.bob, &t.app).await,
        [
            "sharing_on",
            "member_added",
            "member_added",
            "member_added",
            "member_role_changed",
            "key_created",
            "key_rotated",
            "key_revoked",
            "app_renamed",
            "member_left",
            "member_removed",
            "app_deleted",
            "app_undeleted",
            "member_removed",
            "sharing_off",
        ]
    );
    let r = s
        .cookie(&t.bob, Method::GET, &format!("{app}/changes?limit=2"), None)
        .await;
    let items = r.json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["actor"], t.bob_id.as_str());
    assert_eq!(items[1]["detail"]["role"], "admin");
    let cursor = r.json["nextCursor"].as_str().unwrap();
    let r = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("{app}/changes?limit=2&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(r.json["items"][0]["detail"]["role"], "editor", "{}", r.json);
    // Now that it is not shared, a change is recorded nowhere.
    s.new_key(&t.bob, &t.app).await;
    assert_eq!(s.changes(&t.bob, &t.app).await.len(), 15);
}

/// In a shared app a keep is the app's: the owner stops a keep that someone who has since
/// been taken out made, also once the app is no longer shared.
#[tokio::test]
async fn a_keep_by_someone_taken_out_can_be_stopped_by_the_owner() {
    let t = team().await;
    let s = &t.s;
    let r = s
        .in_store(
            &t.carol,
            &t.app,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "kept for the team" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    s.e.host.save(store_id(&t.app)).await.unwrap();
    s.e.backend.flush_store(store_id(&t.app)).await.unwrap();
    let snapshots = format!("/v1/stores/{}/snapshots", t.app);
    let r = s.cookie(&t.alice, Method::GET, &snapshots, None).await;
    let id = r.json["items"][0]["id"].as_str().unwrap().to_owned();
    let one = format!("{snapshots}/{id}");
    let r = s
        .cookie(&t.alice, Method::PATCH, &one, Some(json!({ "kept": true })))
        .await;
    assert_eq!(r.json["kept"], true, "{}", r.json);
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{}/members/{}", t.app, t.alice_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let carol_id = id_of(s, &t.carol).await;
    for id in [&carol_id, &t.dave_id] {
        let r = s
            .cookie(
                &t.bob,
                Method::DELETE,
                &format!("/v1/stores/{}/members/{id}", t.app),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    }
    let r = s.set_shared(&t.bob, &t.app, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s
        .cookie(&t.bob, Method::PATCH, &one, Some(json!({ "kept": false })))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["kept"], false, "{}", r.json);
    let record =
        s.e.stores
            .get(store_id(&t.app))
            .await
            .unwrap()
            .unwrap()
            .value;
    assert_eq!(record.kept_bytes, 0);
}

/// Snapshot and restore actions in a shared app are in its changes, each with the person
/// who did it and the snapshot; a restore that brings forgotten memories back says so.
#[tokio::test]
async fn snapshot_and_restore_actions_write_their_records() {
    use knoggin_core::snapshot::SnapshotName;
    use knoggin_state::record::{Actor, Newest, RestoreAsk};

    let t = team_on(S::clocked().await).await;
    let s = &t.s;
    let id = store_id(&t.app);
    let save = || async {
        s.e.host.save(id).await.unwrap();
        s.e.backend.flush_store(id).await.unwrap();
    };
    let r = s
        .in_store(
            &t.carol,
            &t.app,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "the marker" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let gone = r.json["id"].as_str().unwrap().to_owned();
    save().await;
    let snapshots = format!("/v1/stores/{}/snapshots", t.app);
    let r = s.cookie(&t.alice, Method::GET, &snapshots, None).await;
    let first = r.json["items"][0]["id"].as_str().unwrap().to_owned();
    let r = s
        .in_store(
            &t.carol,
            &t.app,
            Method::DELETE,
            &format!("/v1/memories/{gone}"),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{}", r.json);
    save().await;
    let one = format!("{snapshots}/{first}");
    for body in [json!({ "kept": true }), json!({ "kept": false })] {
        let r = s.cookie(&t.alice, Method::PATCH, &one, Some(body)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    // Stopping a keep nobody holds changes nothing and records nothing.
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &one,
            Some(json!({ "kept": false })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s.cookie(&t.alice, Method::DELETE, &one, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &one,
            Some(json!({ "deleted": false })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let restore = format!("/v1/stores/{}/restore", t.app);
    let finished = || async {
        for _ in 0..1000 {
            let r = s.cookie(&t.alice, Method::GET, &restore, None).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            if !matches!(r.json["state"].as_str(), Some("waiting" | "running")) {
                return r.json;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the restore did not finish");
    };
    let r = s
        .cookie(
            &t.alice,
            Method::POST,
            &restore,
            Some(json!({ "snapshot": first, "undoForgets": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished().await;
    assert_eq!(done["state"], "done", "{done}");
    let r = s
        .cookie(
            &t.bob,
            Method::POST,
            &format!("{restore}/undo"),
            Some(json!({ "restore": done["id"] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished().await["state"], "done");
    // A restore whose open has not happened yet, cancelled by an app admin.
    s.e.clock.advance(HOUR);
    let bob = knoggin_core::UserId::from_uuid(t.bob_id.parse().unwrap());
    let now = s.e.clock.now();
    s.e.stores
        .update(bob, id, |r| {
            let ask = RestoreAsk {
                id: uuid::Uuid::now_v7(),
                target: Newest::from(first.parse::<SnapshotName>().unwrap()),
                by: Actor::User(bob),
                person: true,
                undo_forgets: true,
                below_floor: false,
                undoes: None,
                scope_restore: None,
            };
            r.begin_restore(&ask, now).unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let r = s.cookie(&t.alice, Method::DELETE, &restore, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(
        s.changes(&t.bob, &t.app).await[4..],
        [
            "snapshot_kept",
            "snapshot_released",
            "snapshot_deleted",
            "snapshot_undeleted",
            "restore_started",
            "forget_undone",
            "restore_undone",
            "restore_cancelled",
        ]
    );
    let r = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("/v1/stores/{}/changes", t.app),
            None,
        )
        .await;
    let kept = &r.json["items"][4];
    assert_eq!(kept["actor"], t.alice_id.as_str(), "{kept}");
    assert_eq!(kept["detail"]["snapshot"], first.as_str(), "{kept}");
    assert_eq!(r.json["items"][10]["actor"], t.bob_id.as_str());
}

/// A key's snapshot actions in a shared app are in its changes as the key's, with no
/// person; a server admin who is not in the app is in them as a server admin.
#[tokio::test]
async fn a_keys_and_a_server_admins_snapshot_actions_say_who_did_them() {
    let t = team_on(S::clocked().await).await;
    let s = &t.s;
    let id = store_id(&t.app);
    let r = s
        .in_store(
            &t.carol,
            &t.app,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "the marker" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    s.e.host.save(id).await.unwrap();
    s.e.backend.flush_store(id).await.unwrap();
    let r = s
        .cookie(
            &t.bob,
            Method::POST,
            &format!("/v1/stores/{}/keys", t.app),
            Some(json!({
                "name": "manager",
                "permissions": ["memory:read", "memory:write", "snapshots:manage"],
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let (key, key_id) = (
        r.json["secret"].as_str().unwrap().to_owned(),
        r.json["key"]["id"].as_str().unwrap().to_owned(),
    );
    let r = s.token(&key, Method::GET, "/v1/snapshots", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let first = r.json["items"][0]["id"].as_str().unwrap().to_owned();
    let r = s
        .token(
            &key,
            Method::PATCH,
            &format!("/v1/snapshots/{first}"),
            Some(json!({ "kept": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s
        .cookie(
            &t.root,
            Method::PATCH,
            &format!("/v1/stores/{}/snapshots/{first}", t.app),
            Some(json!({ "kept": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("/v1/stores/{}/changes", t.app),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let kept: Vec<&Value> = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["action"] == "snapshot_kept")
        .collect();
    assert_eq!(kept.len(), 2, "{}", r.json);
    let (by_key, by_admin) = (kept[0], kept[1]);
    assert_eq!(by_key["actor"], Value::Null, "{by_key}");
    assert_eq!(by_key["actorKey"], key_id.as_str(), "{by_key}");
    assert_eq!(by_key["asServerAdmin"], false, "{by_key}");
    assert_eq!(by_key["detail"]["snapshot"], first.as_str(), "{by_key}");
    let root_id = id_of(s, &t.root).await;
    assert_eq!(by_admin["actor"], root_id.as_str(), "{by_admin}");
    assert_eq!(by_admin["actorKey"], Value::Null, "{by_admin}");
    assert_eq!(by_admin["asServerAdmin"], true, "{by_admin}");
}

// ---- hand-over and takeover ----

impl S {
    /// A server admin's `root` removes the person `id`, as on the Users page.
    async fn remove(&self, root: &str, id: &str) {
        let r = self
            .cookie(root, Method::DELETE, &format!("/v1/users/{id}"), None)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }

    /// The last entry of `app`'s changes, read by `cookie`.
    async fn last_change(&self, cookie: &str, app: &str, admin: bool) -> Value {
        let base = if admin {
            "/v1/admin/stores"
        } else {
            "/v1/stores"
        };
        let r = self
            .cookie(cookie, Method::GET, &format!("{base}/{app}/changes"), None)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        r.json["items"].as_array().unwrap().last().unwrap().clone()
    }

    /// The store `app` as `cookie` sees it.
    async fn store(&self, cookie: &str, app: &str) -> Resp {
        self.cookie(cookie, Method::GET, &format!("/v1/stores/{app}"), None)
            .await
    }
}

/// Marks the person `id` deleted as a removal does, but hands nothing on and marks no
/// store: a removal that stopped half-way.
async fn half_removed(s: &S, id: &str) {
    let now = s.e.clock.now();
    s.e.users
        .update(user_id(id), |u| {
            u.deleted_at_ms = Some(now);
            u.deleted_by = Some(knoggin_state::record::DeletedBy::Admin);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn handing_over_needs_an_app_admin_and_checks_their_limit() {
    let admin = |o: &mut OauthConfig| o.admin_subjects = vec!["root".into()];
    let t =
        team_on(S::with(Role::Server, PUBLIC, admin, |c| c.shared_apps_per_user = 1).await).await;
    let s = &t.s;
    let carol_id = id_of(s, &t.carol).await;
    let eve_id = id_of(s, &t.eve).await;
    // Only an app admin can take it.
    for to in [&carol_id, &t.dave_id] {
        let r = s.hand_over(&t.bob, &t.app, to, false).await;
        assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    }
    let r = s.hand_over(&t.bob, &t.app, &eve_id, false).await;
    assert_eq!(r.error(), Code::NotFound, "{}", r.json);
    let r = s.hand_over(&t.bob, &t.app, &t.bob_id, false).await;
    assert_eq!(r.error(), Code::InvalidArgument, "{}", r.json);
    // Only the owner hands it over.
    let r = s.hand_over(&t.alice, &t.app, &t.alice_id, false).await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    // Not to someone who owns as many shared apps as they may.
    let hers = s.new_app(&t.alice, "Hers").await;
    assert_eq!(
        s.set_shared(&t.alice, &hers, true).await.status,
        StatusCode::OK
    );
    let r = s.hand_over(&t.bob, &t.app, &t.alice_id, false).await;
    assert_eq!(reason(&r), Some("shared_app_limit"), "{}", r.json);
    assert!(
        r.json["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with(" already owns 1 shared app."),
        "{}",
        r.json
    );
    assert_eq!(
        s.set_shared(&t.alice, &hers, false).await.status,
        StatusCode::OK
    );
    // Not over an app of hers of that name: the owner renames first.
    let clash = s.new_app(&t.alice, "team").await;
    let r = s.hand_over(&t.bob, &t.app, &t.alice_id, false).await;
    assert_eq!(r.error(), Code::AlreadyExists, "{}", r.json);
    assert_eq!(s.role_in(&t.bob, &t.app).await.as_deref(), Some("owner"));
    let r = s
        .cookie(
            &t.alice,
            Method::PATCH,
            &format!("/v1/stores/{clash}"),
            Some(json!({ "name": "Other" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    // At once: she owns it, he stays as an app admin, nobody else changes.
    let r = s.hand_over(&t.bob, &t.app, &t.alice_id, false).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.role_in(&t.alice, &t.app).await.as_deref(), Some("owner"));
    assert_eq!(s.role_in(&t.bob, &t.app).await.as_deref(), Some("admin"));
    assert_eq!(s.role_in(&t.carol, &t.app).await.as_deref(), Some("editor"));
    let r = s
        .cookie(
            &t.dave,
            Method::GET,
            &format!("/v1/stores/{}/members", t.app),
            None,
        )
        .await;
    let people: Vec<(String, String)> = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["userId"].as_str().unwrap().to_owned(),
                m["role"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(people.len(), 4, "{people:?}");
    assert_eq!(people[0], (t.alice_id.clone(), "owner".into()));
    assert!(
        people.contains(&(t.bob_id.clone(), "admin".into())),
        "{people:?}"
    );
    let last = s.last_change(&t.alice, &t.app, false).await;
    assert_eq!(last["action"], "owner_changed");
    assert_eq!(last["actor"], t.bob_id.as_str());
    assert_eq!(last["subject"], t.alice_id.as_str());
    assert_eq!(last["asServerAdmin"], false);
    // The app's keys and storage stay the app's.
    let r = s.store(&t.alice, &t.app).await;
    assert_eq!(r.json["shared"], true, "{}", r.json);
    assert_eq!(r.json["name"], "Team", "{}", r.json);
    // The old owner can leave now.
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{}/members/{}", t.app, t.bob_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.role_in(&t.bob, &t.app).await, None);
}

#[tokio::test]
async fn deleting_the_owner_hands_the_app_to_the_longest_standing_app_admin_then_editor() {
    let t = team().await;
    let s = &t.s;
    // frank became an app admin after alice did; carol is an editor, dave a viewer.
    let frank = s.sign_in("frank").await.unwrap();
    s.e.clock.advance(60_000);
    let r = s.add(&t.bob, &t.app, "frank", "admin").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let frank_id = id_of(s, &frank).await;
    let carol_id = id_of(s, &t.carol).await;
    // alice has an app of that name already.
    s.new_app(&t.alice, "Team").await;
    let key = s.new_key(&t.bob, &t.app).await;
    s.remove(&t.root, &t.bob_id).await;
    assert_eq!(s.role_in(&t.alice, &t.app).await.as_deref(), Some("owner"));
    let r = s.store(&t.alice, &t.app).await;
    assert_eq!(r.json["name"], "Team (2)", "{}", r.json);
    assert_eq!(r.json["deletedAt"], Value::Null, "{}", r.json);
    let last = s.last_change(&t.alice, &t.app, false).await;
    assert_eq!(last["action"], "owner_changed");
    assert_eq!(last["actor"], Value::Null);
    assert_eq!(last["subject"], t.alice_id.as_str());
    // bob is in it no more, and his own store is scheduled for deletion.
    let r = s
        .cookie(
            &t.root,
            Method::GET,
            &format!("/v1/admin/stores/{}/members", t.app),
            None,
        )
        .await;
    assert!(
        !r.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["userId"] == t.bob_id.as_str()),
        "{}",
        r.json
    );
    assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK);
    // Then the longest-standing app admin each time, then the editor.
    s.remove(&t.root, &t.alice_id).await;
    assert_eq!(s.role_in(&frank, &t.app).await.as_deref(), Some("owner"));
    s.remove(&t.root, &frank_id).await;
    assert_eq!(s.role_in(&t.carol, &t.app).await.as_deref(), Some("owner"));
    // Never the viewer: with only her left the app is deleted with its owner.
    s.remove(&t.root, &carol_id).await;
    assert_eq!(s.role_in(&t.dave, &t.app).await.as_deref(), Some("viewer"));
    let r = s.store(&t.dave, &t.app).await;
    assert_ne!(r.json["deletedAt"], Value::Null, "{}", r.json);
    // Its keys stop with its owner, as any removed person's.
    let (rest, _) = s.key_reach(&key).await;
    assert_eq!(reason(&rest), Some("account_removed"), "{}", rest.json);
}

#[tokio::test]
async fn sharing_screens_read_their_counts_attribution_and_recovery_plan() {
    let t = team().await;
    let s = &t.s;
    let alone = s.new_app(&t.bob, "Only a viewer").await;
    assert_eq!(
        s.set_shared(&t.bob, &alone, true).await.status,
        StatusCode::OK
    );
    assert_eq!(
        s.add(&t.bob, &alone, "dave", "viewer").await.status,
        StatusCode::CREATED
    );
    let manual = s.new_app(&t.bob, "Deleted by its owner").await;
    assert_eq!(
        s.set_shared(&t.bob, &manual, true).await.status,
        StatusCode::OK
    );
    assert_eq!(
        s.add(&t.bob, &manual, "dave", "viewer").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        s.cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{manual}"),
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    s.e.clock.advance(60_000);
    let list = s.cookie(&t.dave, Method::GET, "/v1/stores", None).await;
    let team = list.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == t.app)
        .unwrap();
    assert_eq!(team["addedByName"], "bob");
    let snaps = format!("/v1/stores/{}/snapshots", t.app);
    for who in [&t.dave, &t.root] {
        let snapshots = s.cookie(who, Method::GET, &snaps, None).await;
        assert_eq!(snapshots.status, StatusCode::OK, "{}", snapshots.json);
        assert_eq!(snapshots.json["people"], 4);
    }
    let key = s.new_key(&t.bob, &t.app).await;
    let looks = s.token(&key, Method::GET, "/v1/snapshots", None).await;
    assert_eq!(looks.status, StatusCode::OK, "{}", looks.json);
    assert!(looks.json.get("people").is_none());

    let admin_route = format!("/v1/users/{}/removal-preview", t.bob_id);
    let preview = s
        .cookie(&t.bob, Method::GET, "/v1/account/removal-preview", None)
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.json);
    let preview_admin = s.cookie(&t.root, Method::GET, &admin_route, None).await;
    assert_eq!(
        preview_admin.status,
        StatusCode::OK,
        "{}",
        preview_admin.json
    );
    assert_eq!(preview.json, preview_admin.json);
    let apps = preview.json["items"].as_array().unwrap();
    assert_eq!(apps.len(), 3);
    let app = |id: &str| apps.iter().find(|v| v["id"] == id).unwrap();
    assert_eq!(
        app(&t.app)["successor"],
        json!({"id": t.alice_id, "name": "alice"})
    );
    assert_eq!(app(&alone)["successor"], Value::Null);
    assert_eq!(app(&manual)["successor"], Value::Null);
    let refused = s.cookie(&t.dave, Method::GET, &admin_route, None).await;
    assert_eq!(refused.error(), Code::PermissionDenied);
    assert_eq!(s.role_in(&t.bob, &t.app).await.as_deref(), Some("owner"));

    s.remove(&t.root, &t.bob_id).await;
    let stores = s
        .cookie(
            &t.root,
            Method::GET,
            &format!("/v1/users/{}/stores", t.bob_id),
            None,
        )
        .await;
    let apps = stores.json["items"].as_array().unwrap();
    let app = |id: &str| apps.iter().find(|v| v["id"] == id).unwrap();
    assert_eq!(app(&alone)["recoverableByAdmin"], true);
    assert_eq!(app(&manual)["recoverableByAdmin"], false);
    let visible = s.cookie(&t.dave, Method::GET, "/v1/stores", None).await;
    let apps = visible.json["items"].as_array().unwrap();
    for (id, with_owner) in [(&alone, true), (&manual, false)] {
        let row = apps.iter().find(|v| v["id"] == *id).unwrap();
        let overview = s.store(&t.dave, id).await;
        assert_eq!(overview.status, StatusCode::OK, "{}", overview.json);
        for view in [row, &overview.json] {
            assert_ne!(view["deletedAt"], Value::Null, "{view}");
            assert_eq!(view["owner"]["name"], "bob", "{view}");
            assert_eq!(
                view["deletedWithOwner"].as_bool(),
                with_owner.then_some(true),
                "{view}"
            );
        }
    }
    assert_eq!(s.role_in(&t.alice, &t.app).await.as_deref(), Some("owner"));
}

#[tokio::test]
async fn a_founder_keeps_their_join_date_without_direct_add_attribution() {
    let t = team().await;
    let s = &t.s;
    let created = s.store(&t.bob, &t.app).await.json["createdAt"].clone();
    let added = s.store(&t.dave, &t.app).await.json["addedAt"].clone();
    assert!(added.is_string());
    s.e.clock.advance(60_000);
    assert_eq!(
        s.hand_over(&t.bob, &t.app, &t.alice_id, false).await.status,
        StatusCode::NO_CONTENT
    );
    for (who, role, adder, at) in [
        (&t.bob, "admin", Value::Null, Value::Null),
        (&t.dave, "viewer", json!(t.bob_id), added.clone()),
    ] {
        let list = s.cookie(who, Method::GET, "/v1/stores", None).await;
        let row = list.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == t.app)
            .unwrap();
        let overview = s.store(who, &t.app).await;
        assert_eq!(overview.status, StatusCode::OK, "{}", overview.json);
        for view in [row, &overview.json] {
            assert_eq!(view["role"], role, "{view}");
            assert_eq!(view["addedBy"], adder, "{view}");
            assert_eq!(view["addedAt"], at, "{view}");
        }
    }
    let roster = s
        .cookie(
            &t.alice,
            Method::GET,
            &format!("/v1/stores/{}/members", t.app),
            None,
        )
        .await;
    let people = roster.json["items"].as_array().unwrap();
    let member = |id: &str| people.iter().find(|p| p["userId"] == id).unwrap();
    assert_eq!(member(&t.bob_id)["joinedAt"], created);
    assert_eq!(member(&t.bob_id)["addedBy"], Value::Null);
    assert_eq!(member(&t.dave_id)["joinedAt"], added);
    assert_eq!(member(&t.dave_id)["addedBy"], t.bob_id);
}

#[tokio::test]
async fn a_shared_apps_key_survives_its_maker_and_its_owner() {
    let t = team().await;
    let s = &t.s;
    let hers = s.new_key(&t.alice, &t.app).await;
    let his = s.new_key(&t.bob, &t.app).await;
    s.remove(&t.root, &t.alice_id).await;
    s.remove(&t.root, &t.bob_id).await;
    // carol, the editor, owns it now; both keys still work, and both are flagged.
    assert_eq!(s.role_in(&t.carol, &t.app).await.as_deref(), Some("owner"));
    for key in [&hers, &his] {
        let (rest, mcp) = s.key_reach(key).await;
        assert_eq!(rest.status, StatusCode::OK, "{}", rest.json);
        assert_eq!(mcp.status, StatusCode::OK, "{}", mcp.json);
        let r = s.token(key, Method::GET, "/v1/session", None).await;
        assert_eq!(r.json["credential"]["makerLeft"], true, "{}", r.json);
    }
    let r = s
        .token(
            &his,
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": "still here" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(s.maker_left(&t.carol, &t.app).await, [true, true]);
}

#[tokio::test]
async fn a_half_finished_hand_over_is_finished_by_the_next_key_request_and_by_a_members_request() {
    let t = team().await;
    let s = &t.s;
    let key = s.new_key(&t.alice, &t.app).await;
    let me = s.cookie(&t.bob, Method::GET, "/v1/session", None).await;
    let bob_personal = me.json["personalStoreId"].as_str().unwrap().to_owned();
    half_removed(s, &t.bob_id).await;
    // The key's next request hands the app on, and then acts for it.
    assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK);
    let record = s.e.stores.get(store_id(&t.app)).await.unwrap().unwrap();
    assert_eq!(record.value.user_id, user_id(&t.alice_id));
    assert_eq!(record.value.deleted_at_ms, None);
    // What stays with bob is marked, as the removal would have.
    let personal =
        s.e.stores
            .get(store_id(&bob_personal))
            .await
            .unwrap()
            .unwrap();
    assert!(personal.value.deleted_at_ms.is_some());
    // A second time there is nothing to do.
    assert_eq!(s.key_reach(&key).await.0.status, StatusCode::OK);

    // A person's request to the app does the same: the app admin who takes it over sees
    // herself as its owner at once.
    let eve_id = id_of(s, &t.eve).await;
    let app = s.new_app(&t.eve, "Eve's").await;
    assert_eq!(
        s.set_shared(&t.eve, &app, true).await.status,
        StatusCode::OK
    );
    let r = s.add(&t.eve, &app, "carol", "admin").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    half_removed(s, &eve_id).await;
    let r = s.store(&t.carol, &app).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["role"], "owner", "{}", r.json);
    let last = s.last_change(&t.carol, &app, false).await;
    assert_eq!(last["action"], "owner_changed");
}

#[tokio::test]
async fn undoing_a_removal_does_not_restore_memberships() {
    let t = team().await;
    let s = &t.s;
    let carol_id = id_of(s, &t.carol).await;
    s.remove(&t.root, &carol_id).await;
    let last = s.last_change(&t.bob, &t.app, false).await;
    assert_eq!(last["action"], "member_removed");
    assert_eq!(last["actor"], Value::Null);
    assert_eq!(last["subject"], carol_id.as_str());
    let r = s
        .cookie(
            &t.root,
            Method::POST,
            &format!("/v1/users/{carol_id}/undelete"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    // She is back, but not in the app. The removal ended her sessions.
    let carol = s.sign_in("carol").await.unwrap();
    assert_eq!(s.role_in(&carol, &t.app).await, None);
    assert!(no_such_store(&s.store(&carol, &t.app).await));
    // Someone who deletes their own account leaves; their undo does not put them back.
    let r = s
        .cookie(
            &t.dave,
            Method::DELETE,
            "/v1/account",
            Some(json!({ "confirm": "delete my data" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let last = s.last_change(&t.bob, &t.app, false).await;
    assert_eq!(last["action"], "member_left");
    assert_eq!(last["actor"], t.dave_id.as_str());
    let r = s
        .cookie(&t.dave, Method::POST, "/v1/account/undelete", None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(s.role_in(&t.dave, &t.app).await, None);
    // A former owner does not get the app back.
    s.remove(&t.root, &t.bob_id).await;
    let r = s
        .cookie(
            &t.root,
            Method::POST,
            &format!("/v1/users/{}/undelete", t.bob_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let bob = s.sign_in("bob").await.unwrap();
    assert_eq!(s.role_in(&bob, &t.app).await, None);
    assert_eq!(s.role_in(&t.alice, &t.app).await.as_deref(), Some("owner"));
}

#[tokio::test]
async fn undo_finishes_membership_cleanup_and_leaves_shared_app_keys_with_the_app() {
    let t = team().await;
    let s = &t.s;
    let other = s.new_app(&t.eve, "Other team").await;
    assert_eq!(
        s.set_shared(&t.eve, &other, true).await.status,
        StatusCode::OK
    );
    assert_eq!(
        s.add(&t.eve, &other, "bob", "admin").await.status,
        StatusCode::CREATED
    );
    let other_key = s.new_key(&t.bob, &other).await;
    let team_key = s.new_key(&t.alice, &t.app).await;
    let created = s
        .cookie(
            &t.bob,
            Method::POST,
            &format!("/v1/stores/{}/keys", t.app),
            Some(json!({"name":"Retired"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    let revoked = created.json["secret"].as_str().unwrap();
    let id = created.json["key"]["id"].as_str().unwrap();
    let r = s
        .cookie(
            &t.bob,
            Method::DELETE,
            &format!("/v1/stores/{}/keys/{id}", t.app),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.key_reach(revoked).await.0.error(), Code::Unauthenticated);
    let personal = s.cookie(&t.bob, Method::GET, "/v1/session", None).await;
    let personal_key = s
        .new_key(&t.bob, personal.json["personalStoreId"].as_str().unwrap())
        .await;
    half_removed(s, &t.bob_id).await;
    assert_eq!(s.maker_left(&t.eve, &other).await, [true]);
    let r = s
        .cookie(
            &t.root,
            Method::POST,
            &format!("/v1/users/{}/undelete", t.bob_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let bob = s.sign_in("bob").await.unwrap();
    assert!(no_such_store(&s.store(&bob, &other).await));
    assert_eq!(s.role_in(&bob, &t.app).await.as_deref(), Some("owner"));
    assert_eq!(s.key_reach(&team_key).await.0.status, StatusCode::OK);
    assert_eq!(s.key_reach(&other_key).await.0.status, StatusCode::OK);
    assert_eq!(s.key_reach(revoked).await.0.error(), Code::Unauthenticated);
    assert_eq!(
        s.key_reach(&personal_key).await.0.error(),
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn a_failed_repair_leaves_verified_members_access_to_the_live_app() {
    use knoggin_state::{Cond, Item, Write};

    let t = team().await;
    let s = &t.s;
    half_removed(s, &t.bob_id).await;
    let partition = format!("user-apps#{}", t.bob_id);
    s.e.db
        .write(vec![Write::put(
            Item::new(&partition, "damaged", json!({})),
            Cond::Absent,
        )])
        .await
        .unwrap();
    let read = s.store(&t.carol, &t.app).await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.json);
    assert_eq!(read.json["role"], "editor");
    assert_eq!(read.json["deletedAt"], Value::Null);
    assert!(no_such_store(&s.store(&t.eve, &t.app).await));
    let refused = s
        .in_store(
            &t.dave,
            &t.app,
            Method::POST,
            "/v1/memories",
            Some(json!({"summary":"read-only"})),
        )
        .await;
    assert_eq!(refused.error(), Code::PermissionDenied, "{}", refused.json);
    s.e.db
        .write(vec![Write::delete(&partition, "damaged", Cond::Any)])
        .await
        .unwrap();
    let repaired = s.store(&t.alice, &t.app).await;
    assert_eq!(repaired.status, StatusCode::OK, "{}", repaired.json);
    assert_eq!(repaired.json["role"], "owner");
}

#[tokio::test]
async fn a_server_admin_takes_people_out_and_names_an_owner() {
    let t = team().await;
    let s = &t.s;
    let admin = format!("/v1/admin/stores/{}", t.app);
    // The people and the changes; never the memories.
    let r = s
        .cookie(&t.root, Method::GET, &format!("{admin}/members"), None)
        .await;
    assert_eq!(r.json["items"].as_array().unwrap().len(), 4, "{}", r.json);
    assert_eq!(
        s.last_change(&t.root, &t.app, true).await["action"],
        "member_added"
    );
    let r = s
        .in_store(&t.root, &t.app, Method::GET, "/v1/memories", None)
        .await;
    assert!(no_such_store(&r), "{}", r.json);
    assert!(no_such_store(
        &s.cookie(
            &t.root,
            Method::GET,
            &format!("/v1/stores/{}/members", t.app),
            None
        )
        .await
    ));
    // Only server admins reach these routes, an app's owner included.
    let r = s
        .cookie(&t.bob, Method::GET, &format!("{admin}/members"), None)
        .await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    // Taking someone out, recorded as a server admin's.
    let r = s
        .cookie(
            &t.root,
            Method::DELETE,
            &format!("{admin}/members/{}", t.dave_id),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let last = s.last_change(&t.bob, &t.app, false).await;
    assert_eq!(last["action"], "member_removed");
    assert_eq!(last["asServerAdmin"], true);
    // Naming any person in it as the owner; a live owner stays as an app admin.
    let carol_id = id_of(s, &t.carol).await;
    let r = s.hand_over(&t.root, &t.app, &carol_id, true).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(s.role_in(&t.carol, &t.app).await.as_deref(), Some("owner"));
    assert_eq!(s.role_in(&t.bob, &t.app).await.as_deref(), Some("admin"));
    let last = s.last_change(&t.carol, &t.app, false).await;
    assert_eq!(last["action"], "owner_changed");
    assert_eq!(last["asServerAdmin"], true);
    // An app deleted with its owner, who left only a viewer, gets her as its owner and
    // is back.
    let solo = s.new_app(&t.alice, "Solo").await;
    assert_eq!(
        s.set_shared(&t.alice, &solo, true).await.status,
        StatusCode::OK
    );
    let r = s.add(&t.alice, &solo, "eve", "viewer").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let eve_id = id_of(s, &t.eve).await;
    s.remove(&t.root, &t.alice_id).await;
    assert_ne!(s.store(&t.eve, &solo).await.json["deletedAt"], Value::Null);
    let r = s.hand_over(&t.root, &solo, &eve_id, true).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = s.store(&t.eve, &solo).await;
    assert_eq!(r.json["role"], "owner", "{}", r.json);
    assert_eq!(r.json["deletedAt"], Value::Null, "{}", r.json);
}

/// A server admin brings back only an app that was deleted with its owner, and only
/// during its undo period: an app its owner deleted stays deleted, as only they undo it.
#[tokio::test]
async fn a_server_admin_brings_back_only_an_app_deleted_with_its_owner_in_time() {
    let t = team().await;
    let s = &t.s;
    let eve_id = id_of(s, &t.eve).await;
    // alice deletes her app, and a day later she is removed.
    let hers = s.new_app(&t.alice, "Hers").await;
    assert_eq!(
        s.set_shared(&t.alice, &hers, true).await.status,
        StatusCode::OK
    );
    let r = s.add(&t.alice, &hers, "eve", "viewer").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let r = s
        .cookie(
            &t.alice,
            Method::DELETE,
            &format!("/v1/stores/{hers}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    s.e.clock.advance(MILLIS_PER_DAY);
    s.remove(&t.root, &t.alice_id).await;
    let r = s.hand_over(&t.root, &hers, &eve_id, true).await;
    assert_eq!(r.error(), Code::StoreDeleting, "{}", r.json);
    assert_ne!(s.store(&t.eve, &hers).await.json["deletedAt"], Value::Null);
    // carol's app is deleted with her; past its undo period nobody brings it back.
    let carol_id = id_of(s, &t.carol).await;
    let solo = s.new_app(&t.carol, "Solo").await;
    assert_eq!(
        s.set_shared(&t.carol, &solo, true).await.status,
        StatusCode::OK
    );
    let r = s.add(&t.carol, &solo, "eve", "viewer").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    s.remove(&t.root, &carol_id).await;
    assert_ne!(s.store(&t.eve, &solo).await.json["deletedAt"], Value::Null);
    s.e.clock.advance(7 * MILLIS_PER_DAY);
    let root = s.sign_in("root").await.unwrap();
    let r = s.hand_over(&root, &solo, &eve_id, true).await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    let record = s.e.stores.get(store_id(&solo)).await.unwrap().unwrap();
    assert_eq!(record.value.user_id, user_id(&carol_id));
    assert!(record.value.deleted_at_ms.is_some());
}

/// A hand-over asks the app's container to park once, so that it is charged to the new
/// owner from its next start: the owner's and a server admin's at once, and a takeover's
/// through the app's lease, for the reconcile loop to deliver.
#[tokio::test]
async fn a_hand_over_parks_the_apps_container_once() {
    use std::sync::{Arc, Mutex};

    use knoggin_state::record::{Lease, LeaseState, ParkReason, Slot};

    let t = team().await;
    let s = &t.s;
    let app = store_id(&t.app);
    let asked: Arc<Mutex<Vec<(Slot, ParkReason)>>> = Arc::default();
    let seen = asked.clone();
    s.e.edge
        .set_ask_park(Arc::new(move |slot, reason, _recorded| {
            seen.lock().unwrap().push((slot, reason));
            Box::pin(async {})
        }));
    let r = s.hand_over(&t.bob, &t.app, &t.alice_id, false).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(
        *asked.lock().unwrap(),
        [(Slot::Store(app), ParkReason::Moved)]
    );
    let carol_id = id_of(s, &t.carol).await;
    let r = s.hand_over(&t.root, &t.app, &carol_id, true).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    assert_eq!(
        *asked.lock().unwrap(),
        [(Slot::Store(app), ParkReason::Moved); 2]
    );
    // The app's container runs; its owner is removed and the app taken over.
    let mut lease = Lease::default();
    lease.generation = 1;
    lease.container_id = Some(uuid::Uuid::now_v7());
    lease.set_state(LeaseState::Warm, s.e.clock.now());
    let leases = knoggin_state::Leases::new(s.e.db.clone());
    leases
        .put(Slot::Store(app), &lease, knoggin_state::Cond::Any)
        .await
        .unwrap();
    s.remove(&t.root, &carol_id).await;
    let record = s.e.stores.get(app).await.unwrap().unwrap();
    assert_ne!(record.value.user_id, user_id(&carol_id));
    assert_eq!(record.value.deleted_at_ms, None);
    let lease = leases.get(Slot::Store(app)).await.unwrap().unwrap().value;
    assert_eq!(lease.park_requested(), Some(ParkReason::Moved));
    assert_eq!(asked.lock().unwrap().len(), 2);
}

/// A shared app's keys take their caps from the app (here the event streams), and a
/// person's own requests from that person, whichever store they reach.
#[tokio::test]
async fn a_shared_apps_keys_take_their_caps_from_the_app() {
    use tower::ServiceExt;

    let s = S::new(Role::Server, |_| {}).await;
    let bob = s.sign_in("bob").await.unwrap();
    let app = s.new_app(&bob, "Team").await;
    assert_eq!(s.set_shared(&bob, &app, true).await.status, StatusCode::OK);
    let key = s.new_key(&bob, &app).await;
    let cookie = format!("{}={bob}", s.cookie_name());
    let auth = format!("Bearer {key}");
    let by_bob = [("cookie", cookie.as_str()), ("x-knoggin-ui", "1")];
    let in_app = [
        ("cookie", cookie.as_str()),
        ("x-knoggin-ui", "1"),
        ("knoggin-store", app.as_str()),
    ];
    let by_key = [("authorization", auth.as_str())];
    // Both stores are open, so that their streams stay open.
    let r = s.cookie(&bob, Method::GET, "/v1/memories", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = s.token(&key, Method::GET, "/v1/memories", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let stream = |headers: &[(&str, &str)]| {
        s.app
            .clone()
            .oneshot(s.request(Method::GET, "/v1/ui/events", None, headers))
    };
    let mut open = Vec::new();
    for _ in 0..10 {
        let r = stream(&by_bob).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        open.push(r);
    }
    let r = send(
        &s.app,
        s.request(Method::GET, "/v1/ui/events", None, &by_bob),
    )
    .await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    // bob has used all of his; the app's key has all of the app's.
    for i in 0..10 {
        let r = stream(&by_key).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "stream {i}");
        open.push(r);
    }
    let r = send(
        &s.app,
        s.request(Method::GET, "/v1/ui/events", None, &by_key),
    )
    .await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    // bob's own stream on the app counts toward him, not the app.
    let r = send(
        &s.app,
        s.request(Method::GET, "/v1/ui/events", None, &in_app),
    )
    .await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    open.truncate(10);
    let r = stream(&by_key).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "a closed stream frees the app's slot"
    );
}

/// A shared app's keys count toward the app's own rate bucket, not its owner's, and leave
/// the owner's last active day alone.
#[tokio::test]
async fn a_shared_apps_keys_count_toward_the_app() {
    let s = S::with(
        Role::Server,
        PUBLIC,
        |_| {},
        |c| {
            c.per_user = Some(Rate {
                per_second: 0.0001,
                burst: 20.0,
            });
        },
    )
    .await;
    let bob = s.sign_in("bob").await.unwrap();
    let bob_id = id_of(&s, &bob).await;
    let app = s.new_app(&bob, "Team").await;
    assert_eq!(s.set_shared(&bob, &app, true).await.status, StatusCode::OK);
    let key = s.new_key(&bob, &app).await;
    let before = last_active(&s, &bob_id).await;
    assert!(before.is_some());
    s.e.clock.advance(MILLIS_PER_DAY);
    // The whole bucket is the app's, whatever its owner used.
    for i in 0..20 {
        let r = s.token(&key, Method::GET, "/v1/memories", None).await;
        assert_eq!(r.status, StatusCode::OK, "request {i}: {}", r.json);
    }
    let r = s.token(&key, Method::GET, "/v1/memories", None).await;
    assert_eq!(r.error(), Code::RateLimited, "{}", r.json);
    assert_eq!(
        last_active(&s, &bob_id).await,
        before,
        "the key is not the owner's activity"
    );
    let r = s.cookie(&bob, Method::GET, "/v1/stores", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_ne!(last_active(&s, &bob_id).await, before);
}

async fn last_active(s: &S, id: &str) -> Option<String> {
    s.e.users
        .get(user_id(id))
        .await
        .unwrap()
        .unwrap()
        .value
        .last_active_day
}

async fn finished_set(s: &S, who: &str, base: &str, request: Value) -> String {
    let started = s.cookie(who, Method::POST, base, Some(request)).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.json);
    let path = format!("{base}/{}", started.json["id"].as_str().unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let set = s.cookie(who, Method::GET, &path, None).await;
            assert_eq!(set.status, StatusCode::OK, "{}", set.json);
            if set.json["state"] == "done" {
                return path;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn snapshot_app(s: &S, who: &str, app: &str, content: &str) -> String {
    let result = s
        .in_store(
            who,
            app,
            Method::POST,
            "/v1/memories",
            Some(json!({
                "summary": content
            })),
        )
        .await;
    assert_eq!(result.status, StatusCode::CREATED, "{}", result.json);
    let id = store_id(app);
    for _ in 0..500 {
        if s.e
            .host
            .store_status(id)
            .embedding
            .is_some_and(|e| e.pending == 0)
        {
            s.e.host.save(id).await.unwrap();
            s.e.backend.flush_store(id).await.unwrap();
            let r = s.e.stores.get(id).await.unwrap().unwrap().value;
            return r.newest.unwrap().name().unwrap().to_string();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the app's snapshot was not saved")
}

#[tokio::test]
async fn authorized_independent_releases_preserve_set_and_other_operator_holds() {
    use knoggin_state::record::{KeeperId, Newest};

    let s = S::build(
        Role::Server,
        PUBLIC,
        |o| o.admin_subjects = vec!["root".into(), "second-root".into()],
        |_| {},
        true,
    )
    .await;
    let t = team_on(s).await;
    let s = &t.s;
    let point = snapshot_app(s, &t.bob, &t.app, "the app's first point").await;
    let set = finished_set(
        s,
        &t.root,
        "/v1/admin/snapshots",
        json!({"keep": true, "name": "Server archive"}),
    )
    .await;
    let set_id = set.rsplit('/').next().unwrap();
    let set_keeper = KeeperId::Set(set_id.parse().unwrap());
    let operator = s.sign_in("second-root").await.unwrap();
    let operator_id = knoggin_core::UserId::from_uuid(id_of(s, &operator).await.parse().unwrap());
    let operator_keeper = KeeperId::User(operator_id);
    let named = format!("/v1/stores/{}/snapshots", t.app);
    let one = format!("{named}/{point}");
    let selected = "/v1/snapshots";
    let one_selected = format!("{selected}/{point}");
    let mark = |kept| Some(json!({"kept": kept}));
    let record = || async {
        s.e.stores
            .get(store_id(&t.app))
            .await
            .unwrap()
            .unwrap()
            .value
    };
    let mut credentials = Vec::new();
    for (name, permissions) in [
        ("writer", json!(["memory:read", "memory:write"])),
        (
            "manager",
            json!(["memory:read", "memory:write", "snapshots:manage"]),
        ),
    ] {
        let key = s
            .cookie(
                &t.bob,
                Method::POST,
                &format!("/v1/stores/{}/keys", t.app),
                Some(json!({"name": name, "permissions": permissions})),
            )
            .await;
        assert_eq!(key.status, StatusCode::CREATED, "{}", key.json);
        credentials.push(key.json);
    }
    let writer = credentials[0]["secret"].as_str().unwrap();
    let manager = credentials[1]["secret"].as_str().unwrap();
    let manager_id = &credentials[1]["key"]["id"];
    let outside = s.cookie(&operator, Method::PATCH, &one, mark(true)).await;
    assert_eq!(outside.status, StatusCode::OK, "{}", outside.json);
    assert_eq!(outside.json["canReleaseKeep"], true);

    // The same handlers serve the named person routes and the key's selected route.
    let request = |actor, method, path: &str, body| {
        let path = path.to_owned();
        async move {
            if let Some(cookie) = actor {
                s.cookie(cookie, method, &path, body).await
            } else {
                s.token(manager, method, &path, body).await
            }
        }
    };
    let before = record().await;
    assert_eq!(before.kept_bytes, 0, "operator holds are uncharged");
    let target = Newest::from(
        point
            .parse::<knoggin_core::snapshot::SnapshotName>()
            .unwrap(),
    );
    let surviving_holds = &before
        .marks
        .iter()
        .find(|m| m.name == target)
        .unwrap()
        .keepers;
    assert_eq!(surviving_holds.len(), 2);
    assert!(
        surviving_holds
            .iter()
            .any(|k| k.by == set_keeper && k.operator && k.until_ms.is_none())
    );
    assert!(
        surviving_holds
            .iter()
            .any(|k| k.by == operator_keeper && k.operator && k.until_ms.is_none())
    );

    for (actor, list, path) in [
        (Some(t.root.as_str()), named.as_str(), one.as_str()),
        (None, selected, one_selected.as_str()),
        (Some(t.alice.as_str()), named.as_str(), one.as_str()),
    ] {
        let own = s.cookie(&t.bob, Method::PATCH, &one, mark(true)).await;
        assert_eq!(own.status, StatusCode::OK, "{}", own.json);
        let bytes = own.json["restoreBytes"].as_u64().unwrap();
        assert!(bytes > 0);
        let held = record().await;
        assert_eq!(held.kept_bytes, bytes);

        let listed = request(actor, Method::GET, list, None).await;
        assert_eq!(listed.status, StatusCode::OK, "{}", listed.json);
        let item = &listed.json["items"][0];
        assert_eq!(item["id"], point.as_str());
        assert_eq!(item["kept"], true);
        assert_eq!(item["canReleaseKeep"], true);
        assert_eq!(item["releaseRemoves"], false);
        assert!(item.get("releasedKeep").is_none());

        let viewer = s.cookie(&t.dave, Method::GET, &named, None).await;
        let read_key = s.token(writer, Method::GET, selected, None).await;
        for viewed in [viewer, read_key] {
            assert_eq!(viewed.status, StatusCode::OK, "{}", viewed.json);
            let item = &viewed.json["items"][0];
            assert_eq!(item["id"], point.as_str());
            assert_eq!(item["kept"], true);
            assert_eq!(item["canReleaseKeep"], false);
            assert_eq!(item["releaseRemoves"], false);
        }
        for refused in [
            s.cookie(&t.dave, Method::PATCH, &one, mark(false)).await,
            s.token(writer, Method::PATCH, &one_selected, mark(false))
                .await,
        ] {
            assert_eq!(refused.error(), Code::PermissionDenied, "{}", refused.json);
        }
        assert_eq!(record().await, held);

        // Also release any hold made by the caller, using the same request.
        let own = request(actor, Method::PATCH, path, mark(true)).await;
        assert_eq!(own.status, StatusCode::OK, "{}", own.json);
        let released = request(actor, Method::PATCH, path, mark(false)).await;
        assert_eq!(released.status, StatusCode::OK, "{}", released.json);
        assert_eq!(released.json["kept"], true);
        assert_eq!(released.json["keptBy"]["kind"], "set");
        assert_eq!(released.json["setIds"], json!([set_id]));
        assert_eq!(released.json["canReleaseKeep"], false);
        assert_eq!(released.json["releasedKeep"], true);
        assert_eq!(released.json["releaseRemoves"], false);
        let after = record().await;
        assert_eq!(after.kept_bytes, 0);
        assert_eq!(
            &after
                .marks
                .iter()
                .find(|m| m.name == target)
                .unwrap()
                .keepers,
            surviving_holds
        );
        let repeated = request(actor, Method::PATCH, path, mark(false)).await;
        assert_eq!(repeated.status, StatusCode::OK, "{}", repeated.json);
        assert_eq!(repeated.json["releasedKeep"], false);
    }

    let changes = s
        .cookie(
            &t.bob,
            Method::GET,
            &format!("/v1/stores/{}/changes", t.app),
            None,
        )
        .await;
    assert_eq!(changes.status, StatusCode::OK, "{}", changes.json);
    let releases: Vec<_> = changes.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["action"] == "snapshot_released")
        .map(|event| {
            json!([
                event["actor"],
                event["actorKey"],
                event["asServerAdmin"],
                event["detail"]["snapshot"]
            ])
        })
        .collect();
    assert_eq!(
        releases,
        [
            json!([id_of(s, &t.root).await, null, true, point]),
            json!([null, manager_id, false, point]),
            json!([t.alice_id, null, false, point]),
        ]
    );
}

#[tokio::test]
async fn whole_server_restore_shows_operator_attribution_on_both_owners_apps() {
    use knoggin_core::UserId;
    use knoggin_state::record::Actor;
    use knoggin_state::snapshots::{SnapshotScope, SnapshotScopes};
    use std::time::Duration;

    let s = S::clocked().await;
    let root = s.sign_in("root").await.unwrap();
    let bob = s.sign_in("bob").await.unwrap();
    let alice = s.sign_in("alice").await.unwrap();
    let root_id = id_of(&s, &root).await;
    let own = s.new_app(&root, "Admin's shared app").await;
    let other = s.new_app(&bob, "Bob's shared app").await;
    let apps = [(&root, &own), (&bob, &other)];
    for (owner, app) in apps {
        assert_eq!(s.set_shared(owner, app, true).await.status, StatusCode::OK);
        snapshot_app(&s, owner, app, "before the restore point").await;
    }
    let set = finished_set(&s, &root, "/v1/admin/snapshots", json!({})).await;
    let set = set.rsplit('/').next().unwrap();
    s.e.clock.advance(61_000);
    for (owner, app) in apps {
        snapshot_app(&s, owner, app, "after the restore point").await;
    }
    let jobs = "/v1/admin/restores";
    let finish = |id: Value| {
        let (s, root) = (&s, &root);
        async move {
            let path = format!("{jobs}/{}", id.as_str().unwrap());
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let reply = s.cookie(root, Method::GET, &path, None).await;
                    assert_eq!(reply.status, StatusCode::OK, "{}", reply.json);
                    if reply.json["state"] == "done" {
                        break reply.json;
                    }
                    assert_eq!(reply.json["state"], "running", "{}", reply.json);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let preview = s
        .cookie(
            &root,
            Method::POST,
            jobs,
            Some(json!({"set": set, "dryRun": true})),
        )
        .await;
    assert_eq!(preview.status, StatusCode::ACCEPTED, "{}", preview.json);
    assert_eq!(
        finish(preview.json["id"].clone()).await["totals"]["ready"],
        2
    );
    let body = json!({"set": set, "preview": preview.json["id"]});
    let executed = s
        .cookie(&root, Method::POST, jobs, Some(body.clone()))
        .await;
    assert_eq!(executed.status, StatusCode::ACCEPTED, "{}", executed.json);
    let done = finish(executed.json["id"].clone()).await;
    assert_eq!(done["totals"]["restored"], 2, "{done}");
    assert_eq!(
        done["requestedBy"],
        json!({"kind": "server_admin", "name": null})
    );
    let scopes = SnapshotScopes::new(s.e.db.clone(), s.e.fields.clone());
    let job = scopes
        .restore(
            SnapshotScope::Server,
            serde_json::from_value(done["id"].clone()).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        job.value.by,
        Actor::User(UserId::from_uuid(root_id.parse().unwrap()))
    );
    let repeated = s.cookie(&root, Method::POST, jobs, Some(body)).await;
    assert_eq!(repeated.json["id"], done["id"]);

    for (owner, app) in apps {
        let restore = format!("/v1/stores/{app}/restore");
        let seen = s.cookie(owner, Method::GET, &restore, None).await;
        assert_eq!(seen.status, StatusCode::OK, "{}", seen.json);
        assert_eq!(
            seen.json["requestedBy"],
            json!({"kind": "server_admin", "name": null})
        );
        assert_eq!(
            s.cookie(&alice, Method::GET, &restore, None).await.error(),
            Code::NotFound
        );
        let changes = format!("/v1/stores/{app}/changes");
        let seen = s.cookie(owner, Method::GET, &changes, None).await;
        assert_eq!(seen.status, StatusCode::OK, "{}", seen.json);
        let event = seen.json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["action"] == "restore_started")
            .unwrap();
        assert_eq!(event["actor"], root_id.as_str());
        assert_eq!(event["asServerAdmin"], true);
        assert_eq!(event["detail"]["scopeRestore"], done["id"]);
        assert_eq!(
            s.cookie(&alice, Method::GET, &changes, None).await.error(),
            Code::NotFound
        );
    }
}

#[tokio::test]
async fn sharing_settles_private_keeps_atomically_and_preserves_other_holds_through_transfer() {
    use knoggin_state::record::KeeperId;

    let s = S::clocked().await;
    let bob = s.sign_in("bob").await.unwrap();
    let alice = s.sign_in("alice").await.unwrap();
    let root = s.sign_in("root").await.unwrap();
    let app = s.new_app(&bob, "Private notes").await;
    let id = store_id(&app);
    let point = snapshot_app(&s, &bob, &app, "before sharing").await;
    let private = finished_set(
        &s,
        &bob,
        "/v1/account/snapshots",
        json!({
            "keep": true, "name": "Bob's archive"
        }),
    )
    .await;
    let server = finished_set(
        &s,
        &root,
        "/v1/admin/snapshots",
        json!({
            "keep": true, "name": "Server archive"
        }),
    )
    .await;
    let private_id = uuid::Uuid::parse_str(private.rsplit('/').next().unwrap()).unwrap();
    let server_id = uuid::Uuid::parse_str(server.rsplit('/').next().unwrap()).unwrap();
    s.e.clock.advance(61_000);
    let newer = snapshot_app(&s, &bob, &app, "later, also kept").await;
    let independent = s
        .cookie(
            &bob,
            Method::PATCH,
            &format!("/v1/stores/{app}/snapshots/{newer}"),
            Some(json!({"kept": true})),
        )
        .await;
    assert_eq!(independent.status, StatusCode::OK, "{}", independent.json);
    let expected_bytes = independent.json["restoreBytes"].as_u64().unwrap();
    let record = || async { s.e.stores.get(id).await.unwrap().unwrap().value };
    let before = record().await;
    assert!(
        before
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| k.by == KeeperId::Set(private_id))
    );
    s.e.place
        .fail_listing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let retry = s.set_shared(&bob, &app, true).await;
    assert_eq!(
        retry.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        retry.json
    );
    assert_eq!(record().await, before);

    let shared = s.set_shared(&bob, &app, true).await;
    assert_eq!(shared.status, StatusCode::OK, "{}", shared.json);
    let shared = record().await;
    assert!(shared.shared);
    assert_eq!(shared.kept_bytes, expected_bytes);
    let keeps: Vec<_> = shared.marks.iter().flat_map(|m| &m.keepers).collect();
    assert!(!keeps.iter().any(|k| k.by == KeeperId::Set(private_id)));
    assert!(
        keeps
            .iter()
            .any(|k| k.by == KeeperId::Set(server_id) && k.operator && k.until_ms.is_none())
    );
    assert!(
        keeps
            .iter()
            .any(|k| matches!(k.by, KeeperId::User(_)) && !k.operator)
    );

    let added = s.add(&bob, &app, "alice", "admin").await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.json);
    let alice_id = id_of(&s, &alice).await;
    let handed = s.hand_over(&bob, &app, &alice_id, false).await;
    assert_eq!(handed.status, StatusCode::NO_CONTENT, "{}", handed.json);
    let released = s
        .cookie(&bob, Method::PATCH, &private, Some(json!({"kept": false})))
        .await;
    assert_eq!(released.status, StatusCode::OK, "{}", released.json);
    assert_eq!(released.json["kept"], false);
    assert_eq!(record().await.marks, shared.marks);

    let restore = format!("/v1/stores/{app}/restore");
    let run = s
        .cookie(
            &alice,
            Method::POST,
            &restore,
            Some(json!({"snapshot": point})),
        )
        .await;
    assert_eq!(run.status, StatusCode::ACCEPTED, "{}", run.json);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let result = s.cookie(&alice, Method::GET, &restore, None).await;
            if result.json["state"] == "done" {
                break;
            }
            assert!(
                matches!(result.json["state"].as_str(), Some("running" | "waiting")),
                "{}",
                result.json
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let after = record().await;
    assert_eq!(after.kept_bytes, expected_bytes);
    assert!(
        after
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| k.by == KeeperId::Set(server_id))
    );
}

#[tokio::test]
async fn an_operator_sets_visible_keep_and_release_events_once_and_removes_a_deleted_apps_hold() {
    use knoggin_state::record::KeeperId;

    let s = S::clocked().await;
    let bob = s.sign_in("bob").await.unwrap();
    let root = s.sign_in("root").await.unwrap();
    let app = s.new_app(&bob, "Shared notes").await;
    assert_eq!(s.set_shared(&bob, &app, true).await.status, StatusCode::OK);
    let point = snapshot_app(&s, &bob, &app, "held by an operator").await;
    let set = finished_set(
        &s,
        &root,
        "/v1/admin/snapshots",
        json!({"name": "Operator archive"}),
    )
    .await;
    let id = uuid::Uuid::parse_str(set.rsplit('/').next().unwrap()).unwrap();
    let one = format!("/v1/stores/{app}/snapshots/{point}");
    for kept in [true, true, false, false, true] {
        let r = s
            .cookie(&root, Method::PATCH, &set, Some(json!({"kept": kept})))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        assert_eq!(r.json["kept"], kept);
        assert_eq!(r.json["createdBy"]["kind"], "server_admin");
    }
    let changes = s
        .cookie(
            &bob,
            Method::GET,
            &format!("/v1/stores/{app}/changes"),
            None,
        )
        .await;
    let relevant: Vec<_> = changes.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(
                e["action"].as_str(),
                Some("snapshot_kept" | "snapshot_released")
            )
        })
        .collect();
    assert_eq!(relevant.len(), 3, "{}", changes.json);
    assert!(
        relevant.iter().all(|e| e["asServerAdmin"] == true),
        "{}",
        changes.json
    );
    let snapshot_list = format!("/v1/stores/{app}/snapshots");
    let external = s.cookie(&bob, Method::GET, &snapshot_list, None).await;
    assert_eq!(external.json["items"][0]["keptBy"]["kind"], "set");
    assert_ne!(
        external.json["items"][0]["keptBy"]["name"],
        "Operator archive"
    );
    let admin = s.cookie(&root, Method::GET, &snapshot_list, None).await;
    assert_eq!(admin.json["items"][0]["keptBy"]["name"], "Operator archive");
    let keep = s
        .cookie(&bob, Method::PATCH, &one, Some(json!({"kept": true})))
        .await;
    assert_eq!(keep.status, StatusCode::OK, "{}", keep.json);
    let base = format!("/v1/stores/{app}");
    let deletion = s.cookie(&bob, Method::DELETE, &base, None).await;
    assert_eq!(deletion.status, StatusCode::OK, "{}", deletion.json);
    let record = || async { s.e.stores.get(store_id(&app)).await.unwrap().unwrap().value };
    let deleted = record().await;
    assert!(deleted.deleted_at_ms.is_some());
    let removed = s.cookie(&root, Method::DELETE, &set, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.json);
    let settled = record().await;
    assert_eq!(settled.deleted_at_ms, deleted.deleted_at_ms);
    assert_eq!(settled.kept_bytes, deleted.kept_bytes);
    assert!(
        !settled
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| k.by == KeeperId::Set(id))
    );
    assert!(
        settled
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| matches!(k.by, KeeperId::User(_)))
    );
    let restored = s
        .cookie(&bob, Method::POST, &format!("{base}/undelete"), None)
        .await;
    assert!(restored.status.is_success(), "{}", restored.json);
    assert!(record().await.deleted_at_ms.is_none());
    let missing = s.cookie(&root, Method::GET, &set, None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.json);
}
