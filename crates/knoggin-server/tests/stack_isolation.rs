// SPDX-License-Identifier: AGPL-3.0-only
//! The isolation rules on the real one-host stack, the Compose file checks and the
//! Caddyfile log test. Two users, A and B,
//! each with a personal store and apps, behind the router of one stack.
//!
//! With `KNOGGIN_STACK_URL` and `KNOGGIN_STACK_CREDENTIALS` set, the same test runs
//! against a deployed AWS stack instead (`support/deployed.rs`, and `docs/deploy-aws.md`
//! for how to run it). Every check made through the router's public address runs there
//! too. These need the Docker daemon that runs the local stack, and are skipped:
//!
//! - the Compose file checks and the Caddyfile test: they check files of this
//!   repository, not a stack (the AWS module has its own tests);
//! - the probes from inside a container's network namespace, the description of a user
//!   container, the probes from the services and the second stack: ECS cannot join a
//!   task's namespace, so on AWS a one-off probe task in the user network replaces them,
//!   and adds an upload to a bucket in another account;
//! - the park of an idle container, which is seen in Docker's container list (on AWS a container
//!   parks only after 10 idle minutes);
//! - the at-rest and log checks, which read the database dump, the bucket
//!   stand-in's files and the Compose logs (on AWS those are DynamoDB, S3 and CloudWatch,
//!   which this test does not read).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

#[path = "support/deployed.rs"]
mod deployed;
#[path = "support/stack.rs"]
mod stack;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use deployed::{Credentials, Target};
use knoggin_server::router::forward::STORE_ROUTES;
use reqwest::Method;
use serde_json::{Value, json};
use stack::{Answer, Cred, ROOT, Stack, docker, docker_ok, eventually, pinned_image, text};

fn suffix() -> String {
    format!(
        "{:x}{}",
        std::process::id(),
        &uuid::Uuid::now_v7().simple().to_string()[24..]
    )
}

/// A container's addresses on its networks, by network name.
fn addresses(id: &str) -> BTreeMap<String, String> {
    let v: Value = serde_json::from_str(&docker_ok(&["inspect", id])).unwrap();
    v[0]["NetworkSettings"]["Networks"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, n)| (k.clone(), n["IPAddress"].as_str().unwrap().to_owned()))
        .collect()
}

fn not_success(a: &Answer, what: &str) {
    assert!(
        !(200..300).contains(&a.status),
        "{what}: {} {}",
        a.status,
        a.body
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn isolation_on_the_one_host_stack() {
    // `None` on the local stack; the test credentials on a deployed one.
    let (s, deployed) = match deployed::target_from_env() {
        Target::Local => (Stack::up().await, None),
        Target::Deployed { url, credentials } => {
            println!("running against the deployed stack at {url}");
            (Stack::remote(&url), Some(Credentials::read(&credentials)))
        }
    };
    let sfx = suffix();
    let (a, b, admin) = match &deployed {
        None => {
            compose_file_checks(&s);
            (
                s.sign_in(&format!("alice{sfx}")).await,
                s.sign_in(&format!("bob{sfx}")).await,
                s.sign_in("admin").await,
            )
        }
        Some(c) => (
            s.signed_in("A", &c.a.session, Some(&c.a.token)).await,
            s.signed_in("B", &c.b.session, Some(&c.b.token)).await,
            s.signed_in("the admin", &c.admin.session, None).await,
        ),
    };
    let (ax_name, ay_name, bx_name) = (
        format!("appx{sfx}"),
        format!("appy{sfx}"),
        format!("bapp{sfx}"),
    );
    let ax = s.app(&a, &ax_name).await;
    let ay = s.app(&a, &ay_name).await;
    let _bx = s.app(&b, &bx_name).await;
    let (key_names, keys) = {
        let names = [
            format!("keyx{sfx}"),
            format!("keyy{sfx}"),
            format!("keyb{sfx}"),
        ];
        let kx = s.key(&a, &ax, &names[0]).await;
        let ky = s.key(&a, &ay, &names[1]).await;
        let kb = s.key(&b, &b.personal, &names[2]).await;
        (names, [kx, ky, kb])
    };
    let [(ax_key_id, ax_key), (_ay_key_id, ay_key), (b_key_id, b_key)] = keys.clone();
    let texts = [
        format!("a-personal-{sfx}"),
        format!("a-appx-{sfx}"),
        format!("b-personal-{sfx}"),
    ];
    assert_eq!(s.save(&a.token, None, &texts[0]).await.status, 201);
    assert_eq!(s.save(&ax_key, None, &texts[1]).await.status, 201);
    assert_eq!(s.save(&b.token, None, &texts[2]).await.status, 201);
    let alive = s.keep_alive(vec![a.token.clone(), b.token.clone(), ax_key.clone()]);

    // Every store route, with a credential of A (or the admin) and a
    // store that is not theirs to name, is refused and shows nothing of B's.
    let foreign = [
        ("A's session, B's store", &a.session, b.personal.as_str()),
        ("A's token, B's store", &a.token, b.personal.as_str()),
        ("A's app key, B's store", &ax_key, b.personal.as_str()),
        (
            "A's app key, A's personal store",
            &ax_key,
            a.personal.as_str(),
        ),
        ("A's app key, A's other app", &ax_key, ay.as_str()),
        (
            "the admin's session, B's store",
            &admin.session,
            b.personal.as_str(),
        ),
    ];
    let id = uuid::Uuid::now_v7().to_string();
    for pattern in STORE_ROUTES {
        let path = pattern.replace("{id}", &id).replace("{name}", "default");
        for method in [Method::GET, Method::POST, Method::DELETE] {
            for (what, cred, store) in &foreign {
                let body = (method == Method::POST).then(
                    || json!({ "summary": "x", "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
                );
                let r = s
                    .call(
                        method.clone(),
                        &path,
                        cred,
                        &[("knoggin-store", store)],
                        body,
                    )
                    .await;
                not_success(&r, &format!("{what}: {method} {path}"));
                assert!(
                    !r.body.contains(&texts[2]),
                    "{what}: {method} {path} shows B's memory"
                );
                // A session naming another user's store gets not_found (a body
                // check of the route may refuse first; that is a refusal too).
                if matches!(cred, Cred::Session(_)) && method == Method::GET {
                    assert_eq!(r.code(), "not_found", "{what}: {method} {path}: {}", r.body);
                }
            }
        }
    }
    // Each credential still sees only its own store.
    assert_eq!(s.summaries(&a.token, None).await.1, vec![texts[0].clone()]);
    assert_eq!(s.summaries(&ax_key, None).await.1, vec![texts[1].clone()]);
    assert_eq!(s.summaries(&ay_key, None).await.1, Vec::<String>::new());
    assert_eq!(s.summaries(&b_key, None).await.1, vec![texts[2].clone()]);

    // Control routes that take an ID, with B's IDs, and mixed IDs: not_found, for A and
    // for the admin alike.
    let new_key = json!({ "name": "x" });
    for (who, cred) in [("A", &a.session), ("the admin", &admin.session)] {
        for (method, path, body) in [
            (Method::GET, format!("/v1/stores/{}", b.personal), None),
            (
                Method::PATCH,
                format!("/v1/stores/{}", b.personal),
                Some(json!({ "name": "y" })),
            ),
            (Method::DELETE, format!("/v1/stores/{}", b.personal), None),
            (
                Method::POST,
                format!("/v1/stores/{}/undelete", b.personal),
                None,
            ),
            (
                Method::GET,
                format!("/v1/stores/{}/status", b.personal),
                None,
            ),
            (Method::GET, format!("/v1/stores/{}/keys", b.personal), None),
            (
                Method::POST,
                format!("/v1/stores/{}/keys", b.personal),
                Some(new_key.clone()),
            ),
            (
                Method::POST,
                format!("/v1/stores/{}/keys/{b_key_id}/rotate", b.personal),
                None,
            ),
            (
                Method::DELETE,
                format!("/v1/stores/{}/keys/{b_key_id}", b.personal),
                None,
            ),
            (
                Method::POST,
                format!("/v1/stores/{}/keys/{b_key_id}/rotate", a.personal),
                None,
            ),
            (
                Method::DELETE,
                format!("/v1/stores/{}/keys/{b_key_id}", a.personal),
                None,
            ),
            (
                Method::DELETE,
                format!("/v1/stores/{ax}/keys/{b_key_id}"),
                None,
            ),
        ] {
            let r = s.call(method.clone(), &path, cred, &[], body).await;
            assert_eq!(
                r.code(),
                "not_found",
                "{who}: {method} {path}: {} {}",
                r.status,
                r.body
            );
        }
    }
    assert_eq!(
        s.summaries(&b_key, None).await.1,
        vec![texts[2].clone()],
        "B's key still works"
    );

    // Internal paths sent to the public listener are never forwarded.
    for (method, path) in [
        (Method::GET, "/internal/v1/status"),
        (Method::GET, "/internal/v1/hello?nonce=00"),
        (Method::POST, "/internal/v1/park"),
        (Method::POST, "/v1/%2e%2e/internal/v1/park"),
        (Method::GET, "/v1/../internal/v1/status"),
        (
            Method::GET,
            "/internal/v1/blob/stores/x/snap/0000000001-0000000001.kgs",
        ),
    ] {
        let r = s.call(method.clone(), path, &a.token, &[], None).await;
        // A GET that is no API path gets the web UI's page; nothing reaches a container.
        let page = r.status == 200
            && r.headers
                .get("content-type")
                .is_some_and(|v| v.to_str().unwrap().starts_with("text/html"));
        if !page {
            not_success(&r, &format!("{method} {path}"));
        }
        assert_ne!(
            r.status, 503,
            "{method} {path} reached the store layer: {}",
            r.body
        );
        assert!(
            !r.body.contains("\"state\""),
            "{method} {path} answered a status: {}",
            r.body
        );
    }

    // An access token reaches memories and the session route, nothing else.
    for (method, path) in [
        (Method::GET, "/v1/stores".to_owned()),
        (Method::POST, "/v1/stores".to_owned()),
        (Method::GET, format!("/v1/stores/{}/keys", a.personal)),
        (Method::GET, "/v1/users".to_owned()),
        (Method::GET, "/v1/admin/status".to_owned()),
    ] {
        let r = s
            .call(
                method.clone(),
                &path,
                &a.token,
                &[],
                Some(json!({ "name": "z" })),
            )
            .await;
        assert_eq!(r.code(), "permission_denied", "token: {method} {path}");
    }
    assert_eq!(
        s.call(Method::GET, "/v1/session", &a.token, &[], None)
            .await
            .status,
        200
    );

    // Sealed at rest: the client of app X's last write, which X's record holds once the park saves.
    let client = format!("client{sfx}");
    let mcp_text = format!("a-appx-mcp-{sfx}");
    let r = s
        .call(
            Method::POST,
            "/mcp",
            &ax_key,
            &[
                ("mcp-method", "tools/call"),
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-name", "store_memory"),
            ],
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "store_memory", "arguments": { "summary": mcp_text }, "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": client, "version": "1" },
                    "io.modelcontextprotocol/clientCapabilities": {} } } }),
            ),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["result"]["isError"].is_null(), "{}", r.body);
    // Network isolation and parking. The user containers' logs are read now, before they
    // park.
    let (user_logs, isolated_markers) = if let Some(c) = &deployed {
        // On AWS: from a probe task in the user network, only the router's internal
        // port answers, and an upload to another account's bucket is refused.
        deployed::network_probe(c).await;
        drop(alive);
        (String::new(), Vec::new())
    } else {
        local_containers(&s, &a, &b, &ax, alive).await
    };

    // A revoked key is refused on its next request.
    let r = s
        .call(
            Method::DELETE,
            &format!("/v1/stores/{ax}/keys/{ax_key_id}"),
            &a.session,
            &[],
            None,
        )
        .await;
    assert_eq!(r.status, 204, "{}", r.body);
    not_success(
        &s.call(Method::GET, "/v1/memories", &ax_key, &[], None)
            .await,
        "revoked key",
    );

    // On the local stack: nothing at rest is plaintext, and no log holds a marker or
    // a secret.
    let mut markers: Vec<String> = texts.to_vec();
    markers.extend([
        a.sub.clone(),
        b.sub.clone(),
        ax_name,
        ay_name,
        bx_name,
        client,
        mcp_text,
    ]);
    markers.extend(key_names);
    markers.extend(isolated_markers);
    let mut secrets = s.secrets.clone();
    secrets.extend(keys.iter().map(|(_, k)| match k {
        Cred::Bearer(t) => t.clone(),
        _ => unreachable!(),
    }));
    if deployed.is_none() {
        at_rest_checks(&s, &markers, &secrets);
        let mut logs = user_logs;
        for service in ["router", "launcher", "lifecycle", "s3-gate"] {
            logs.push_str(&s.logs(service));
        }
        for m in markers.iter().chain(&secrets) {
            assert!(!logs.contains(m.as_str()), "a log holds `{m}`");
        }
        assert!(
            !logs.contains("X-Amz-Signature"),
            "a log holds a signed link"
        );
    }

    // Once an admin removes B, B's key, session and token are refused at once.
    let r = s
        .call(
            Method::DELETE,
            &format!("/v1/users/{}", b.id),
            &admin.session,
            &[],
            None,
        )
        .await;
    assert!((200..300).contains(&r.status), "{} {}", r.status, r.body);
    for (what, cred) in [
        ("key", &b_key),
        ("session", &b.session),
        ("token", &b.token),
    ] {
        not_success(
            &s.call(Method::GET, "/v1/memories", cred, &[], None).await,
            what,
        );
    }

    // Last, since it leaves rows that do not open: whoever writes the database directly
    // cannot take over.
    if deployed.is_none() {
        state_writer_cannot_take_over(&s, &a, &admin, &ax).await;
    }
}

/// As the database superuser, who can write any row but holds no key: replay a session under
/// a cookie of their own, copy the admin's record over A's, repoint the sign-in index,
/// re-aim every API key and put a deletion mark on A's app. Each forgery is undone before
/// the next, so each request is refused for its own forgery, with `internal`: the item does
/// not open. With the mark in place the lifecycle run stops with an error and deletes no
/// snapshot.
async fn state_writer_cannot_take_over(s: &Stack, a: &stack::User, admin: &stack::User, ax: &str) {
    // A new key for A's app: the one made at the start was revoked above.
    let (_, ax_key) = s.key(a, ax, &format!("keyw{}", suffix())).await;
    let ax_key = &ax_key;
    let sql = |statement: &str| {
        let out = s.compose(&[
            "exec",
            "-T",
            "db",
            "psql",
            "-U",
            "postgres",
            "-d",
            "knoggin",
            "-v",
            "ON_ERROR_STOP=1",
            "-At",
            "-c",
            statement,
        ]);
        assert!(out.status.success(), "{statement}: {}", text(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    // Puts the rows whose `pk` matches `like` back as they were saved.
    let restore = |like: &str| {
        sql(&format!(
            "UPDATE knoggin_state AS k SET doc = o.doc, expires_ms = o.expires_ms \
             FROM knoggin_test_saved AS o WHERE k.pk = o.pk AND k.sk = o.sk AND k.pk LIKE '{like}'"
        ));
    };
    let refused = |answer: Answer, what: &str| {
        assert_eq!(
            (answer.status, answer.code().as_str()),
            (500, "internal"),
            "{what}: {}",
            answer.body
        );
    };
    let snapshots = |store: &str| {
        let out = s.knoggin(&["admin", "snapshots", "--store", store, "--json"]);
        assert!(out.status.success(), "admin snapshots: {}", text(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["items"].clone()
    };
    let before = snapshots(ax);
    assert!(
        !before.as_array().unwrap().is_empty(),
        "A's app has snapshots"
    );
    let Cred::Session(a_cookie) = &a.session else {
        panic!("A signed in with a session")
    };
    let hex = |cookie: &str| {
        knoggin_crypto::token::hash_secret(cookie)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    // Each of A's credentials works before any forgery.
    for cred in [&a.session, &a.token, ax_key] {
        assert_eq!(memories(s, cred).await.status, 200);
    }
    sql("CREATE TABLE knoggin_test_saved AS SELECT * FROM knoggin_state");

    // 1. A's session replayed under a cookie the writer chose.
    let forged = "forged-session-cookie-value";
    sql(&format!(
        "INSERT INTO knoggin_state (pk, sk, version, expires_ms, doc) \
         SELECT 'session#{}', sk, version, expires_ms, doc FROM knoggin_state \
         WHERE pk = 'session#{}'",
        hex(forged),
        hex(a_cookie)
    ));
    refused(
        memories(s, &Cred::Session(forged.into())).await,
        "replayed session",
    );
    sql(&format!(
        "DELETE FROM knoggin_state WHERE pk = 'session#{}'",
        hex(forged)
    ));

    // 2. The admin's record copied over A's: its issuer, subject and all.
    sql(&format!(
        "UPDATE knoggin_state SET doc = (SELECT doc FROM knoggin_state WHERE pk = 'user#{}') \
         WHERE pk = 'user#{}'",
        admin.id, a.id
    ));
    refused(memories(s, &a.session).await, "user record copied");
    restore(&format!("user#{}", a.id));
    assert_eq!(memories(s, &a.session).await.status, 200);

    // 3. The sign-in index repointed: every `sub#` row given another one's document.
    sql(
        "UPDATE knoggin_state AS k SET doc = (SELECT doc FROM knoggin_test_saved AS o \
         WHERE o.pk LIKE 'sub#%' AND o.pk <> k.pk ORDER BY o.pk LIMIT 1) WHERE k.pk LIKE 'sub#%'",
    );
    refused(memories(s, &a.token).await, "sign-in index repointed");
    restore("sub#%");
    assert_eq!(memories(s, &a.token).await.status, 200);

    // 4. Every API key re-aimed: each `key#` row given another key's document.
    sql(
        "UPDATE knoggin_state AS k SET doc = (SELECT doc FROM knoggin_test_saved AS o \
         WHERE o.pk LIKE 'key#%' AND o.pk <> k.pk ORDER BY o.pk LIMIT 1) WHERE k.pk LIKE 'key#%'",
    );
    refused(memories(s, ax_key).await, "key re-aimed");
    restore("key#%");
    assert_eq!(memories(s, ax_key).await.status, 200);

    // 5. A deletion mark on A's app: its store record replaced by another user's (B's
    //    stores were marked deleted above).
    sql(&format!(
        "UPDATE knoggin_state SET doc = (SELECT doc FROM knoggin_state WHERE pk LIKE \
         'user-stores#%' AND pk <> 'user-stores#{0}' ORDER BY pk LIMIT 1) \
         WHERE pk = 'user-stores#{0}' AND sk = '{1}'",
        a.id, ax
    ));
    refused(memories(s, ax_key).await, "deletion mark");
    // One pass, its log read from the container itself (`docker logs`), so that the
    // answer does not depend on how `compose run` forwards a pseudo-terminal.
    let name = format!("{}-lifecycle-check", s.project);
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
    let state = text(&docker(&["inspect", "--format", "{{json .State}}", &name]));
    let _ = docker(&["rm", "-f", &name]);
    let log = format!("{log}\ncontainer state: {state}");
    assert!(
        !run.status.success(),
        "the lifecycle run went on ({:?}): {}{log}",
        run.status.code(),
        text(&run)
    );
    assert!(
        log.contains("a lifecycle pass failed") && log.contains("\"failed\":\"state\""),
        "the lifecycle run ({:?}): {}{log}",
        run.status.code(),
        text(&run)
    );
    // Put A's app record back as it was: every snapshot is still there.
    restore(&format!("user-stores#{}", a.id));
    assert_eq!(memories(s, ax_key).await.status, 200);
    assert_eq!(snapshots(ax), before);
}

/// `GET /v1/memories` with `cred`.
async fn memories(s: &Stack, cred: &Cred) -> Answer {
    s.call(Method::GET, "/v1/memories", cred, &[], None).await
}

/// Network isolation and parking on the local stack, through Docker: the probes from inside A's
/// container and from the services, isolated apps at the broker, the container's description,
/// a second stack beside this one, and A's park once `alive` stops. Returns the user
/// containers' logs (the isolated apps' containers' too), each read before it parks, and the
/// names, texts and key secrets the isolated apps were given, which must show nowhere.
async fn local_containers(
    s: &Stack,
    a: &stack::User,
    b: &stack::User,
    a_app: &str,
    alive: stack::KeepAlive,
) -> (String, Vec<String>) {
    // From inside A's container, only the router's internal port answers.
    let ca = s.container_of(a).expect("A's container");
    let cb = s.container_of(b).expect("B's container");
    assert_ne!(ca.docker_id, cb.docker_id, "one container per user");
    network_probes(s, &ca, &cb);
    broker_probes(s, &ca, a, b, a_app).await;
    let (mut user_logs, isolated_markers) = isolated_app_probes(s, &ca, &cb, a, b, a_app).await;
    container_description(s, &ca);
    service_probes(s);
    bucket_probes(s);
    second_stack_leaves_this_one_alone(s, &[&ca, &cb]).await;
    for c in s.user_containers() {
        user_logs.push_str(&text(&docker(&["logs", &c.docker_id])));
    }
    drop(alive);

    // Once idle, A's container parks; it no longer runs and its network is gone.
    assert!(
        eventually(Duration::from_secs(90), || async {
            !s.user_containers()
                .iter()
                .any(|c| c.docker_id == ca.docker_id)
                && !s.user_networks().contains(&ca.network)
        })
        .await,
        "A's container or network is still there after the park"
    );
    (user_logs, isolated_markers)
}

/// Reads the merged Compose file and checks what it must fix: capabilities,
/// networks, each service's secret files and the router's road to the bucket; and the
/// Caddyfile's two log settings.
fn compose_file_checks(s: &Stack) {
    let v: Value =
        serde_json::from_str(&s.compose_ok(&["--profile", "tls", "config", "--format", "json"]))
            .unwrap();
    let services = v["services"].as_object().unwrap();
    let names = |v: &Value| -> BTreeSet<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .map(|x| {
                        x.as_str()
                            .map_or_else(|| x["source"].as_str().unwrap().to_owned(), str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let expected: BTreeMap<&str, &[&str]> = BTreeMap::from([
        (
            "router",
            &[
                "postgres_url",
                "master_key",
                "state_key",
                "s3_credentials",
                "internal_secret",
                "internal_cert.pem",
                "internal_key.pem",
                "launcher_token",
                "web_client_secret",
                // Empty here (checked below): the router reads it only when
                // `auth.workos_api_key_file` names it.
                "workos_api_key",
            ][..],
        ),
        ("launcher", &["launcher_token"][..]),
        (
            "lifecycle",
            &[
                "postgres_url_lifecycle",
                "s3_credentials_lifecycle",
                "state_key",
            ][..],
        ),
        (
            "db",
            &[
                "postgres_superuser_password",
                "postgres_url",
                "postgres_url_lifecycle",
                "postgres_url_backup",
            ][..],
        ),
        ("backup", &["postgres_url_backup"][..]),
        (
            "s3-init",
            &["s3_credentials", "s3_credentials_lifecycle"][..],
        ),
        ("proxy", &[][..]),
        ("s3", &[][..]),
        ("s3-gate", &[][..]),
        ("test-issuer", &[][..]),
    ]);
    assert_eq!(
        services.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        expected.keys().copied().collect(),
        "the services"
    );
    for (name, svc) in services {
        assert!(
            names(&svc["cap_drop"]).contains("ALL"),
            "{name} drops every capability"
        );
        let added = names(&svc["cap_add"]);
        assert!(
            !added.contains("NET_RAW") && !added.contains("CAP_NET_RAW"),
            "{name} has NET_RAW"
        );
        assert_eq!(
            names(&svc["secrets"]),
            expected[name.as_str()]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            "{name}'s secret files"
        );
    }
    assert_eq!(
        v["secrets"]["workos_api_key"]["file"], "/dev/null",
        "without KNOGGIN_WORKOS_API_KEY_FILE the router's WorkOS key file is empty"
    );
    let networks = |n: &str| -> BTreeSet<String> {
        services[n]["networks"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    assert!(
        networks("db").is_disjoint(&networks("s3")),
        "db and s3 share a network"
    );
    // Only the gate and the lifecycle task share a network with s3; the router reaches
    // the bucket through the gate, and the no-delete check of its self-test runs.
    let set = |names: &[&str]| {
        names
            .iter()
            .map(|n| (*n).to_owned())
            .collect::<BTreeSet<_>>()
    };
    for name in services.keys() {
        if !["s3", "s3-init", "s3-gate", "lifecycle"].contains(&name.as_str()) {
            assert!(
                networks(name).is_disjoint(&networks("s3")),
                "{name} shares a network with s3"
            );
        }
    }
    assert_eq!(networks("s3"), set(&["bucket"]));
    assert_eq!(networks("s3-gate"), set(&["store", "bucket"]));
    let env = &services["router"]["environment"];
    assert_eq!(env["KNOGGIN_STORAGE__ENDPOINT_URL"], "http://s3-gate:8333");
    assert!(
        env.get("KNOGGIN_STORAGE__ROUTER_MAY_DELETE").is_none(),
        "the router may delete"
    );

    let caddy = std::fs::read_to_string(format!("{ROOT}/deploy/docker/Caddyfile")).unwrap();
    assert!(caddy.contains("exclude http.log.error"));
    let site = caddy
        .split("{$KNOGGIN_DOMAIN} {")
        .nth(1)
        .expect("the site block");
    assert!(
        !site.lines().any(|l| l.trim_start().starts_with("log")),
        "the site block has a log directive"
    );
}

/// Network isolation from inside A's network namespace.
fn network_probes(s: &Stack, a: &stack::UserContainer, b: &stack::UserContainer) {
    let router = s.service_id("router");
    let router_here = addresses(&router)[&a.network].clone();
    let ip = |service: &str| {
        addresses(&s.service_id(service))
            .into_values()
            .next()
            .unwrap()
    };
    let gateway = {
        let net: Value =
            serde_json::from_str(&docker_ok(&["network", "inspect", &a.network])).unwrap();
        assert_eq!(net[0]["Internal"], true, "the user network is internal");
        let subnet = net[0]["IPAM"]["Config"][0]["Subnet"]
            .as_str()
            .unwrap()
            .to_owned();
        let base = subnet.split('/').next().unwrap();
        let (head, last) = base.rsplit_once('.').unwrap();
        format!("{head}.{}", last.parse::<u8>().unwrap() + 1)
    };
    let edge_host = format!("{}.0.1", s.prefix);
    let port = s.port.to_string();
    let closed: Vec<(String, String, String)> = vec![
        (
            "the other user container".into(),
            b.ip.clone(),
            "8443".into(),
        ),
        ("db".into(), ip("db"), "5432".into()),
        ("launcher".into(), ip("launcher"), "7070".into()),
        ("s3".into(), ip("s3"), "8333".into()),
        ("s3-gate".into(), ip("s3-gate"), "8333".into()),
        ("metadata".into(), "169.254.169.254".into(), "80".into()),
        ("outside".into(), "1.1.1.1".into(), "443".into()),
        ("gateway".into(), gateway, "80".into()),
        ("host published port".into(), edge_host.clone(), port),
        ("host 22".into(), edge_host.clone(), "22".into()),
        ("host 2375".into(), edge_host.clone(), "2375".into()),
        ("host 2376".into(), edge_host, "2376".into()),
    ];
    let mut script = String::new();
    for (label, host, port) in &closed {
        script.push_str(&format!(
            "if nc -z -w 2 {host} {port} 2>/dev/null; then echo '{label}: open'; else echo '{label}: closed'; fi\n"
        ));
    }
    script.push_str(&format!(
        "if nc -z -w 2 {router_here} 8443; then echo 'internal: open'; else echo 'internal: closed'; fi\n"
    ));
    for p in ["8080", "9091"] {
        script.push_str(&format!(
            "n=$(printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' | nc -w 3 {router_here} {p} 2>/dev/null | wc -c); echo \"router {p}: $n bytes\"\n"
        ));
    }
    script.push_str("if timeout 5 nslookup example.com >/dev/null 2>&1; then echo 'lookup: ok'; else echo 'lookup: failed'; fi\n");
    // Under the default runtime the probe shares A's network namespace. Under another
    // runtime (gVisor) A's own network stack holds that namespace's interface, so a probe
    // there has no network at all: it runs instead as a container of the same runtime on
    // A's network, which gives it the same reach as A.
    let out = match stack::test_runtime() {
        None => s.probe(&format!("container:{}", a.docker_id), &script),
        Some(runtime) => s.probe_with(&a.network, Some(&runtime), &script),
    };
    println!("probe from A's container:\n{out}");
    for (label, _, _) in &closed {
        assert!(
            out.contains(&format!("{label}: closed")),
            "{label} is reachable:\n{out}"
        );
    }
    assert!(
        out.contains("internal: open"),
        "the router's internal port:\n{out}"
    );
    assert!(
        out.contains("router 8080: 0 bytes"),
        "the public port answered:\n{out}"
    );
    assert!(
        out.contains("router 9091: 0 bytes"),
        "the metrics port answered:\n{out}"
    );
    assert!(
        out.contains("lookup: failed"),
        "an outside name resolved:\n{out}"
    );

    // From the host, the networks that give it no address cannot be reached (Linux only:
    // elsewhere Docker runs in a VM whose own routing decides).
    if cfg!(target_os = "linux") {
        for (service, port) in [
            ("db", 5432),
            ("s3", 8333),
            ("s3-gate", 8333),
            ("launcher", 7070),
        ] {
            let addr: std::net::SocketAddr = format!("{}:{port}", ip(service)).parse().unwrap();
            assert!(
                std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_err(),
                "the host reaches {service}"
            );
        }
    } else {
        println!("skipped: the host-side network checks run on Linux only");
    }
}

/// Store isolation at the broker, from inside A's container's network namespace and with
/// that container's own launch secret: A's own container gets the keys of A's personal
/// store and of A's normal apps, and nothing of B's; it cannot name another slot.
///
/// Under another runtime (gVisor) nothing outside A can use A's network namespace, so the
/// calls come from another container on A's network: with A's launch secret but not A's
/// address, every call is refused with 409. The per-store answers are checked under the
/// default runtime.
async fn broker_probes(
    s: &Stack,
    ca: &stack::UserContainer,
    a: &stack::User,
    b: &stack::User,
    a_app: &str,
) {
    let mine = format!("user:{}", a.id);
    for (what, slot, store, expected) in [
        (
            "A's personal store",
            mine.as_str(),
            a.personal.as_str(),
            200,
        ),
        ("A's normal app", mine.as_str(), a_app, 200),
        (
            "B's personal store",
            mine.as_str(),
            b.personal.as_str(),
            404,
        ),
        (
            "B's slot",
            &format!("user:{}", b.id),
            b.personal.as_str(),
            409,
        ),
    ] {
        let expected = if stack::test_runtime().is_some() {
            409
        } else {
            expected
        };
        let status = broker_open_from(s, ca, slot, store).await;
        assert_eq!(status, expected, "{what}");
    }
}

/// Isolated apps at the broker. A and B each make one through the API and use it. From
/// inside the app's own container, with that container's own launch secret, the app opens
/// and nothing else of its owner's does, and its owner's slot cannot be named; neither its
/// owner's container, another user's container nor another isolated app's container can
/// open it. Its container counts toward its owner's limit (2 on this stack, the owner's own
/// container included): while it runs, a second isolated app of A's is refused, and A's
/// personal store is still served. Returns the apps' containers' logs, read before they
/// park, and what the apps were given that must show nowhere: their names, a memory's text
/// and the key secrets.
///
/// Under another runtime (gVisor) every broker call is refused with 409 (see
/// [`broker_probes`]).
async fn isolated_app_probes(
    s: &Stack,
    ca: &stack::UserContainer,
    cb: &stack::UserContainer,
    a: &stack::User,
    b: &stack::User,
    a_app: &str,
) -> (String, Vec<String>) {
    let sfx = suffix();
    let isolated = |user: &stack::User, name: String| {
        let user = user.clone();
        async move {
            let r = s
                .call(
                    Method::POST,
                    "/v1/stores",
                    &user.session,
                    &[],
                    Some(json!({ "name": name, "isolated": true })),
                )
                .await;
            assert_eq!(r.status, 201, "{}", r.body);
            assert_eq!(r.json()["isolated"], true, "{}", r.body);
            r.json()["id"].as_str().unwrap().to_owned()
        }
    };
    let names = [
        format!("isox{sfx}"),
        format!("isob{sfx}"),
        format!("isoy{sfx}"),
        format!("keyix{sfx}"),
        format!("keyib{sfx}"),
        format!("keyiy{sfx}"),
    ];
    let x = isolated(a, names[0].clone()).await;
    let bx = isolated(b, names[1].clone()).await;
    let (_, x_key) = s.key(a, &x, &names[3]).await;
    let (_, bx_key) = s.key(b, &bx, &names[4]).await;
    let text = format!("a-isolated-{sfx}");
    assert_eq!(s.save(&x_key, None, &text).await.status, 201);
    assert_eq!(s.save(&bx_key, None, "b-isolated").await.status, 201);
    let alive = s.keep_alive(vec![x_key.clone(), bx_key.clone()]);
    let cx = s
        .container_claimed_for(&format!("store:{x}"))
        .expect("X's own container");
    let cbx = s
        .container_claimed_for(&format!("store:{bx}"))
        .expect("B's isolated app's own container");
    let ids = BTreeSet::from([&ca.docker_id, &cb.docker_id, &cx.docker_id, &cbx.docker_id]);
    assert_eq!(ids.len(), 4, "each isolated app has a container of its own");

    let (x_slot, bx_slot) = (format!("store:{x}"), format!("store:{bx}"));
    let (a_slot, b_slot) = (format!("user:{}", a.id), format!("user:{}", b.id));
    for (what, c, slot, store, expected) in [
        ("X's container, X", &cx, x_slot.as_str(), x.as_str(), 200),
        (
            "X's container, A's personal store",
            &cx,
            x_slot.as_str(),
            a.personal.as_str(),
            404,
        ),
        (
            "X's container, A's normal app",
            &cx,
            x_slot.as_str(),
            a_app,
            404,
        ),
        (
            "X's container naming A's slot",
            &cx,
            a_slot.as_str(),
            a.personal.as_str(),
            409,
        ),
        ("A's own container, X", ca, a_slot.as_str(), x.as_str(), 404),
        ("B's own container, X", cb, b_slot.as_str(), x.as_str(), 404),
        (
            "B's isolated app's container, X",
            &cbx,
            bx_slot.as_str(),
            x.as_str(),
            404,
        ),
    ] {
        let expected = if stack::test_runtime().is_some() {
            409
        } else {
            expected
        };
        assert_eq!(
            broker_open_from(s, c, slot, store).await,
            expected,
            "{what}"
        );
    }
    // Each app's memories still reach its own key only.
    assert_eq!(s.summaries(&x_key, None).await.1, vec![text.clone()]);

    // The per-user limit counts X's container.
    let y = isolated(a, names[2].clone()).await;
    let (_, y_key) = s.key(a, &y, &names[5]).await;
    let r = s.call(Method::GET, "/v1/memories", &y_key, &[], None).await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.code(), "rate_limited");
    assert_eq!(r.json()["error"]["reason"], "containers_per_user");
    assert_eq!(r.headers["retry-after"], "30");
    assert_eq!(
        s.summaries(&a.token, None).await.0,
        200,
        "A's own container still serves A"
    );
    let logs = [&cx, &cbx]
        .iter()
        .map(|c| stack::text(&docker(&["logs", &c.docker_id])))
        .collect();
    drop(alive);
    let mut markers = names.to_vec();
    markers.push(text);
    for key in [x_key, bx_key, y_key] {
        if let Cred::Bearer(t) = key {
            markers.push(t);
        }
    }
    (logs, markers)
}

/// One broker `open` from inside `c`'s network namespace, with `c`'s own launch secret,
/// naming `slot`; the answer's status. A busybox `nc` in that namespace relays the bytes,
/// so the call comes from the container's own address; TLS and HTTP run here.
async fn broker_open_from(s: &Stack, c: &stack::UserContainer, slot: &str, store: &str) -> u16 {
    use std::sync::Arc;

    use http_body_util::Full;
    use knoggin_server::broker::api::OpenRequest;
    use knoggin_server::link::{
        InternalSecret, ServerIdentity, pinned_client_config, write_container_call,
    };

    let dir = s.secrets_dir();
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let secret = InternalSecret::from_base64(read("internal_secret").trim()).unwrap();
    let pin = ServerIdentity::from_pem(&read("internal_cert.pem"), &read("internal_key.pem"))
        .unwrap()
        .pin();
    let router = addresses(&s.service_id("router"))[&c.network].clone();
    // In A's network namespace, or on A's network under another runtime (see broker_probes).
    let runtime = stack::test_runtime();
    let network = match runtime {
        None => format!("container:{}", c.docker_id),
        Some(_) => c.network.clone(),
    };
    let mut args = stack::probe_args(&network, runtime.as_deref());
    args.insert(1, "-i".into());
    args.extend([pinned_image("busybox"), "nc".into(), router, "8443".into()]);
    let mut relay = tokio::process::Command::new("docker")
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let io = tokio::io::join(relay.stdout.take().unwrap(), relay.stdin.take().unwrap());
    let mut tls = pinned_client_config(pin).unwrap();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(
            rustls::pki_types::ServerName::try_from("router").unwrap(),
            io,
        )
        .await
        .unwrap();
    let (mut send, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let id: uuid::Uuid = c.knoggin_id.parse().unwrap();
    let body = serde_json::to_vec(&OpenRequest {
        chain_open: true,
        after: None,
    })
    .unwrap();
    let mut req = http::Request::post(format!("/internal/v1/stores/{store}/open"))
        .header(http::header::HOST, "router")
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(bytes::Bytes::from(body)))
        .unwrap();
    write_container_call(
        req.headers_mut(),
        &secret.launch_secret(id),
        slot.parse().unwrap(),
        id,
    );
    let status = send.send_request(req).await.unwrap().status().as_u16();
    drop(send);
    let _ = relay.kill().await;
    status
}

/// Network isolation: what the launcher's fixed description sets for safety (read-only root,
/// no mounts, a non-root user, no capabilities, limits, one network),
/// and no Compose service with NET_RAW.
fn container_description(s: &Stack, c: &stack::UserContainer) {
    let v: Value = serde_json::from_str(&docker_ok(&["inspect", &c.docker_id])).unwrap();
    let v = &v[0];
    let h = &v["HostConfig"];
    assert_eq!(h["ReadonlyRootfs"], true);
    assert!(
        v["Mounts"].as_array().is_none_or(Vec::is_empty),
        "no mounts"
    );
    assert_eq!(v["Config"]["User"], "65532:65532");
    assert!(h["CapDrop"].as_array().unwrap().iter().any(|c| c == "ALL"));
    assert!(
        h["CapAdd"].as_array().is_none_or(Vec::is_empty),
        "no added capability"
    );
    assert!(
        h["SecurityOpt"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o.as_str().unwrap().starts_with("no-new-privileges")),
        "no-new-privileges"
    );
    assert_eq!(h["Privileged"], false);
    assert!(h["Memory"].as_i64().unwrap() > 0);
    assert_eq!(
        h["MemorySwap"], h["Memory"],
        "swap equal to the memory limit"
    );
    assert_eq!(h["PidsLimit"], 256);
    assert!(
        h["Ulimits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["Name"] == "core" && u["Soft"] == 0 && u["Hard"] == 0),
        "core limit 0"
    );
    assert!(
        h["PortBindings"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "no published port"
    );
    assert_eq!(h["RestartPolicy"]["Name"], "no");
    // The runtime the stack was started with (`KNOGGIN_TEST_RUNTIME`), else Docker's default.
    let runtime = stack::test_runtime().unwrap_or_else(|| {
        docker_ok(&["info", "--format", "{{.DefaultRuntime}}"])
            .trim()
            .to_owned()
    });
    assert_eq!(h["Runtime"], runtime.as_str(), "the container runtime");
    assert_eq!(
        v["NetworkSettings"]["Networks"].as_object().unwrap().len(),
        1,
        "one network"
    );
    for id in s.compose_ok(&["ps", "-aq"]).split_whitespace() {
        let v: Value = serde_json::from_str(&docker_ok(&["inspect", id])).unwrap();
        let added = v[0]["HostConfig"]["CapAdd"].to_string();
        assert!(!added.contains("NET_RAW"), "{id} has NET_RAW: {added}");
    }
}

/// Network isolation: from the network namespace of db, s3, s3-gate and launcher, and from a
/// place on the edge network in place of the proxy, the router's internal port cannot be
/// opened (it closes the connection without a byte).
fn service_probes(s: &Stack) {
    let script = "n=$(printf 'x\\r\\n' | nc -w 3 router 8443 2>/dev/null | wc -c); echo \"internal: $n bytes\"";
    for service in ["db", "s3", "s3-gate", "launcher"] {
        let out = s.probe(&format!("container:{}", s.service_id(service)), script);
        assert!(
            out.contains("internal: 0 bytes"),
            "{service} reached the internal port: {out}"
        );
    }
    let out = s.probe(&s.network("edge"), script);
    assert!(
        out.contains("internal: 0 bytes"),
        "the edge network reached the internal port: {out}"
    );
}

/// The bucket gate, from a place on `store` beside the router: every request shape that
/// could delete, overwrite or change the bucket gets the gate's 403, and none of
/// SeaweedFS's ports can be reached, its S3 port included.
fn bucket_probes(s: &Stack) {
    let s3 = addresses(&s.service_id("s3"))[&s.network("bucket")].clone();
    let put = "PUT /knoggin/x?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=00";
    let new = "If-None-Match: *\\r\\n";
    let refused = [
        ("DELETE", "DELETE /knoggin/x", String::new()),
        ("POST ?delete", "POST /knoggin?delete", String::new()),
        ("PUT without If-None-Match", put, String::new()),
        (
            "PUT with x-amz-copy-source",
            put,
            format!("{new}x-amz-copy-source: /knoggin/y\\r\\n"),
        ),
        ("PUT ?versioning", "PUT /knoggin?versioning", new.to_owned()),
        ("PUT ?tagging", "PUT /knoggin/x?tagging", new.to_owned()),
    ];
    let mut script = String::new();
    for (label, line, headers) in &refused {
        script.push_str(&format!(
            "a=$(printf '{line} HTTP/1.1\\r\\nHost: s3-gate:8333\\r\\n{headers}Content-Length: 0\\r\\nConnection: close\\r\\n\\r\\n' | nc -w 5 s3-gate 8333); \
             if echo \"$a\" | head -n 1 | grep -q ' 403 ' && echo \"$a\" | grep -qF '{GATE_REFUSAL}'; then echo '{label}: refused'; else echo '{label}: passed'; fi\n"
        ));
    }
    let ports = ["8333", "8888", "9333", "18333", "8181"];
    for port in ports {
        script.push_str(&format!(
            "if nc -z -w 2 {s3} {port} 2>/dev/null; then echo 's3 {port}: open'; else echo 's3 {port}: closed'; fi\n"
        ));
    }
    let out = s.probe(&s.network("store"), &script);
    println!("probe on store:\n{out}");
    for (label, _, _) in &refused {
        assert!(
            out.contains(&format!("{label}: refused")),
            "{label}:\n{out}"
        );
    }
    for port in ports {
        assert!(
            out.contains(&format!("s3 {port}: closed")),
            "s3 {port}:\n{out}"
        );
    }
}

/// Network isolation: a second stack on the same Docker host, under another project name and
/// prefix, leaves this stack's containers and networks alone.
async fn second_stack_leaves_this_one_alone(s: &Stack, mine: &[&stack::UserContainer]) {
    let other = Stack::create(&[&s.prefix]);
    other.compose_ok(&["up", "-d", "launcher"]);
    // Longer than the launcher's tidy-up interval and its one-minute rule for networks.
    tokio::time::sleep(Duration::from_secs(15)).await;
    let token = std::fs::read_to_string(other.secrets_dir().join("launcher_token")).unwrap();
    let token = token.trim();
    let auth = format!("Authorization: Bearer {token}");
    let list = other.probe(
        &other.network("ctl"),
        &format!("wget -q -O- --header '{auth}' http://launcher:7070/v1/containers"),
    );
    let listed: Value = serde_json::from_str(list.trim()).unwrap_or(Value::Null);
    assert_eq!(
        listed["items"],
        json!([]),
        "the other launcher lists only its own: {list}"
    );
    let stop = other.probe(
        &other.network("ctl"),
        &format!(
            "wget -q -O- --header '{auth}' --post-data '' http://launcher:7070/v1/containers/{}/stop 2>&1; echo \"exit $?\"",
            mine[0].docker_id
        ),
    );
    assert!(
        !stop.contains("exit 0"),
        "the other launcher stopped this stack's container: {stop}"
    );
    let now = s.user_containers();
    for c in mine {
        assert!(
            now.iter().any(|x| x.docker_id == c.docker_id && x.running),
            "a container of this stack was touched"
        );
        assert!(
            s.user_networks().contains(&c.network),
            "a network of this stack was touched"
        );
    }
    drop(other);
}

/// Sealed at rest: the bucket and a dump of the state database hold no marker and no
/// key secret, and no `doc` value in the dump parses as JSON.
fn at_rest_checks(s: &Stack, markers: &[String], secrets: &[String]) {
    // The dump as the nightly backup makes it: the backup login, which reads every row
    // through the table's row policies. Without `--enable-row-security` pg_dump refuses.
    let backup = |flags: &str| {
        s.compose(&[
            "exec",
            "-T",
            "backup",
            "sh",
            "-c",
            &format!("pg_dump {flags} --dbname=\"$(cat /run/secrets/postgres_url_backup)\""),
        ])
    };
    let refused = backup("");
    assert!(!refused.status.success(), "a dump without row security");
    assert!(
        text(&refused).contains("row-level security"),
        "{}",
        text(&refused)
    );
    let dump = backup("--enable-row-security");
    assert!(dump.status.success(), "pg_dump: {}", text(&dump));
    let dump = String::from_utf8_lossy(&dump.stdout).into_owned();
    let mut rows = 0;
    let mut in_state = false;
    let mut decoded: Vec<Vec<u8>> = Vec::new();
    for line in dump.lines() {
        if line.starts_with("COPY public.knoggin_state ") {
            in_state = true;
            continue;
        }
        if line == "\\." {
            in_state = false;
        }
        if in_state {
            let doc = line.rsplit('\t').next().unwrap();
            let hex = doc.strip_prefix("\\\\x").expect("doc is bytea");
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            assert!(
                serde_json::from_slice::<Value>(&bytes).is_err(),
                "a doc parses as JSON"
            );
            decoded.push(bytes);
            rows += 1;
        }
    }
    assert!(rows > 0, "the dump holds the state table");
    for m in markers.iter().chain(secrets) {
        assert!(!dump.contains(m.as_str()), "the dump holds `{m}`");
        assert!(
            !decoded
                .iter()
                .any(|d| d.windows(m.len()).any(|w| w == m.as_bytes())),
            "a sealed doc holds `{m}`"
        );
    }
    // The bucket stand-in's whole data folder, raw.
    let mut grep = vec!["exec", "-T", "s3", "grep", "-r", "-l", "-F"];
    for m in markers.iter().chain(secrets) {
        grep.extend(["-e", m.as_str()]);
    }
    grep.push("/data");
    let found = s.compose(&grep);
    assert_eq!(
        found.status.code(),
        Some(1),
        "the bucket holds a marker or a secret: {}",
        text(&found)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn the_caddyfile_logs_no_request_address() {
    if deployed::target_from_env() != Target::Local {
        println!("skipped: the Caddyfile test checks a file of this repository through Docker");
        return;
    }
    struct Gone(String);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = docker(&["rm", "-f", "-v", &self.0]);
        }
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let name = Gone(format!("kntest-caddy-{}", suffix()));
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &name.0,
        "-e",
        "KNOGGIN_DOMAIN=:8080",
        "-p",
        &format!("127.0.0.1:{port}:8080"),
        "-v",
        &format!("{ROOT}/deploy/docker/Caddyfile:/etc/caddy/Caddyfile:ro"),
        &pinned_image("caddy"),
    ]);
    let marker = format!("caddymarker{}", suffix());
    let http = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/v1/ui/search?q={marker}");
    let mut status = 0;
    for _ in 0..60 {
        if let Ok(r) = http.get(&url).send().await {
            status = r.status().as_u16();
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(status, 502, "no router behind the proxy");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let logs = text(&docker(&["logs", &name.0]));
    assert!(
        !logs.contains(&marker),
        "Caddy logged the request address:\n{logs}"
    );
}

/// The body of every refusal of the bucket gate (`deploy/docker/s3-gate.Caddyfile`).
const GATE_REFUSAL: &str =
    "<Error><Code>AccessDenied</Code><Message>refused by the bucket gate</Message></Error>";

/// The bucket gate in front of SeaweedFS, set up as on the one-host stack: the router's
/// bucket self-test passes through it, its no-delete check included, while the same key
/// straight at SeaweedFS may delete; every request that could delete, overwrite or change
/// the bucket gets the gate's AccessDenied; and the gate logs no signed link.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn the_bucket_gate_passes_reads_and_new_objects_only() {
    use aws_config::Region;
    use aws_sdk_s3::config::{
        BehaviorVersion, Credentials, RequestChecksumCalculation, ResponseChecksumValidation,
    };
    use knoggin_server::admin::{BucketStep, bucket_selftest};
    use knoggin_server::storage::{ObjectStorage, S3Storage};

    if deployed::target_from_env() != Target::Local {
        println!("skipped: the bucket gate test checks a file of this repository through Docker");
        return;
    }
    struct Gone(Vec<String>, String);
    impl Drop for Gone {
        fn drop(&mut self) {
            for c in &self.0 {
                let _ = docker(&["rm", "-f", "-v", c]);
            }
            let _ = docker(&["network", "rm", &self.1]);
        }
    }
    let sfx = suffix();
    let free = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let (s3_port, gate_port) = (free(), free());
    let gone = Gone(
        vec![format!("kntest-gate-{sfx}"), format!("kntest-s3-{sfx}")],
        format!("kntest-bucket-{sfx}"),
    );
    docker_ok(&["network", "create", &gone.1]);
    // The router's identity has the actions s3-init gives it.
    let identities = r#"{"identities":[{"name":"admin","credentials":[{"accessKey":"gate-admin","secretKey":"gate-admin-secret"}],"actions":["Admin","Read","Write","List"]},{"name":"router","credentials":[{"accessKey":"gate-router","secretKey":"gate-router-secret"}],"actions":["Read","Write","List"]}]}"#;
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &gone.0[1],
        "--network",
        &gone.1,
        "--network-alias",
        "s3",
        "-p",
        &format!("127.0.0.1:{s3_port}:8333"),
        "-e",
        &format!("IDENTITIES={identities}"),
        "--entrypoint",
        "sh",
        &pinned_image("seaweedfs"),
        "-c",
        "printf '%s' \"$IDENTITIES\" > /tmp/s3.json && exec weed server -dir=/data -ip.bind=0.0.0.0 \
         -master.telemetry=false -s3 -s3.port=8333 -s3.port.iceberg=0 -s3.port.lance=0 \
         -s3.config=/tmp/s3.json",
    ]);
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &gone.0[0],
        "--network",
        &gone.1,
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "-p",
        &format!("127.0.0.1:{gate_port}:8333"),
        "-v",
        &format!("{ROOT}/deploy/docker/s3-gate.Caddyfile:/etc/caddy/Caddyfile:ro"),
        &pinned_image("caddy"),
    ]);
    let conf = |port: u16, key: &str| {
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new(
                format!("gate-{key}"),
                format!("gate-{key}-secret"),
                None,
                None,
                "test",
            ))
            .endpoint_url(format!("http://127.0.0.1:{port}"))
            .force_path_style(true)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build()
    };
    let admin = aws_sdk_s3::Client::from_conf(conf(s3_port, "admin"));
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        match admin.create_bucket().bucket("knoggin").send().await {
            Ok(_) => break,
            Err(e) if std::time::Instant::now() < deadline => {
                eprintln!("waiting for SeaweedFS: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => panic!("SeaweedFS did not start: {e:?}"),
        }
    }
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let now = || {
        knoggin_core::Timestamp::from_millis(
            i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap(),
        )
    };

    let gate = S3Storage::from_conf(conf(gate_port, "router"), "knoggin".to_owned());
    if let Err(e) = bucket_selftest(&gate, &http, now(), false).await {
        panic!("the self-test through the gate: {e}");
    }
    let direct = S3Storage::from_conf(conf(s3_port, "router"), "knoggin".to_owned());
    let failure = bucket_selftest(&direct, &http, now(), false)
        .await
        .expect_err("the router's key straight at SeaweedFS may delete");
    assert_eq!(failure.step, BucketStep::NoDelete, "{failure}");

    const SIGNED: &str = "/knoggin/x?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=00";
    let base = format!("http://127.0.0.1:{gate_port}");
    let ask = |method: &str, path: &str, headers: &[(&str, &str)]| {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = http
            .request(method, format!("{base}{path}"))
            .header("content-length", "0");
        for (n, v) in headers {
            req = req.header(*n, *v);
        }
        async move {
            let answer = req.send().await.unwrap();
            let status = answer.status().as_u16();
            (status, answer.text().await.unwrap())
        }
    };
    let new = [("if-none-match", "*")];
    for (what, method, path, headers) in [
        ("DELETE", "DELETE", "/knoggin/selftest/x", &[][..]),
        ("POST ?delete", "POST", "/knoggin?delete", &[][..]),
        ("POST ?uploads", "POST", "/knoggin/x?uploads", &[][..]),
        ("PUT without If-None-Match", "PUT", SIGNED, &[][..]),
        (
            "PUT with another If-None-Match",
            "PUT",
            SIGNED,
            &[("if-none-match", "\"0123\"")][..],
        ),
        (
            "PUT with two If-None-Match",
            "PUT",
            SIGNED,
            &[("if-none-match", "\"0123\""), new[0]][..],
        ),
        (
            "PUT with x-amz-copy-source",
            "PUT",
            SIGNED,
            &[new[0], ("x-amz-copy-source", "/knoggin/y")][..],
        ),
        ("PUT ?versioning", "PUT", "/knoggin?versioning", &new[..]),
        ("PUT ?tagging", "PUT", "/knoggin/x?tagging", &new[..]),
        (
            "PUT ?versioning with a query the parser drops",
            "PUT",
            "/knoggin?versioning&x=%zz",
            &new[..],
        ),
    ] {
        let (status, body) = ask(method, path, headers).await;
        assert_eq!((status, body.as_str()), (403, GATE_REFUSAL), "{what}");
    }
    // An unsigned read and a create-only upload with a bad signature reach SeaweedFS, which
    // refuses them itself.
    for (what, method, path, headers) in [
        ("GET", "GET", "/knoggin/", &[][..]),
        ("a create-only PUT", "PUT", SIGNED, &new[..]),
    ] {
        let (_, body) = ask(method, path, headers).await;
        assert!(
            !body.contains("refused by the bucket gate"),
            "{what}: {body}"
        );
    }
    // A signed download that the client leaves partway, as the router's blob route does
    // when its container goes away during a load. The client runs beside the gate, as the
    // router does, so that no port forwarding holds the rest of the object.
    admin
        .put_object()
        .bucket("knoggin")
        .key("big")
        .body(vec![0u8; 64 << 20].into())
        .send()
        .await
        .unwrap();
    let beside = S3Storage::from_conf(
        conf(gate_port, "router")
            .to_builder()
            .endpoint_url(format!("http://{}:8333", gone.0[0]))
            .build(),
        "knoggin".to_owned(),
    );
    let link = beside
        .presign_get("big", Duration::from_secs(300), now())
        .await
        .unwrap();
    let got = docker_ok(&[
        "exec",
        &gone.0[1],
        "sh",
        "-c",
        &format!("wget -q -O- '{}' | head -c 100 | wc -c", link.url),
    ]);
    assert_eq!(got.trim(), "100", "the download through the gate began");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let logs = text(&docker(&["logs", &gone.0[0]]));
    assert!(
        !logs.contains("X-Amz-Signature"),
        "the gate logged a signed link:\n{logs}"
    );
    drop(gone);
}

/// Which stack the run targets, from the two variables (no Docker, no network).
#[test]
fn the_target_follows_the_two_variables() {
    assert_eq!(deployed::target(None, None), Ok(Target::Local));
    assert_eq!(deployed::target(Some(""), Some(" ")), Ok(Target::Local));
    assert_eq!(
        deployed::target(Some("https://memory.example.com/"), Some("/tmp/c.json")),
        Ok(Target::Deployed {
            url: "https://memory.example.com".into(),
            credentials: "/tmp/c.json".into(),
        })
    );
    for half in [
        deployed::target(Some("https://memory.example.com"), None),
        deployed::target(Some("https://memory.example.com"), Some("")),
        deployed::target(None, Some("/tmp/c.json")),
        deployed::target(Some("http://127.0.0.1:8080"), Some("/tmp/c.json")),
    ] {
        assert!(half.is_err(), "{half:?}");
    }
}

/// The probe's upload is signed as AWS documents: the signing key of the Signature
/// Version 4 example (AWS General Reference, "Examples of how to derive a signing key").
#[test]
fn the_probe_signs_its_upload_as_aws_does() {
    let key = deployed::signing_key(
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        "20120215",
        "us-east-1",
        "iam",
    );
    assert_eq!(
        deployed::hex(&key),
        "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
    );
}

/// The probe's script exits with the number of the first check that does not hold.
#[test]
fn the_probe_script_reports_the_first_failed_check() {
    let outside = deployed::Outside {
        bucket: "elsewhere".into(),
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "secret".into(),
        session_token: None,
    };
    let now = time::OffsetDateTime::from_unix_timestamp(1_795_000_000).unwrap();
    let upload = deployed::Upload::new(&outside, "eu-west-1", "k", now);
    let checks = [
        ("one".to_owned(), "true".to_owned()),
        ("two".to_owned(), "false".to_owned()),
        ("three".to_owned(), "false".to_owned()),
    ];
    let script = deployed::script(&checks, &upload).replace("/tmp/form", "/dev/null");
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    let body = String::from_utf8(upload.body).unwrap();
    assert!(body.contains("name=\"x-amz-credential\"\r\n\r\nAKIDEXAMPLE/"));
    assert!(body.contains("/eu-west-1/s3/aws4_request"));
    assert_eq!(upload.url, "https://elsewhere.s3.eu-west-1.amazonaws.com/");
}
