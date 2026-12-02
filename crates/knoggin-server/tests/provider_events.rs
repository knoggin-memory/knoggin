// SPDX-License-Identifier: AGPL-3.0-only
//! The identity provider's event sync against a stub of WorkOS's `GET /events`, fed with
//! the payloads WorkOS documents, over the local state file with a set clock.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_server::provider_events::ProviderEvents;
use knoggin_server::settings::{ProviderEventsSettings, SecretText};
use knoggin_server::testing::FlakyDb;
use knoggin_state::record::DeletedBy;
use knoggin_state::testing::{TestClock, test_field_keys};
use knoggin_state::{
    Cond, FieldKeys, LocalFileDb, Meta, NewStore, NewUser, ProviderCursor, Sessions, StateDb,
    Stores, Users,
};
use serde_json::{Value, json};
use uuid::Uuid;

const ISSUER: &str = "https://example-name-12.authkit.app";
const API_KEY: &str = "sk_test_marker_api_key";

/// One `user.deleted` event as WorkOS documents it, for the user `subject`.
fn deleted(id: &str, subject: &str) -> Value {
    json!({
        "event": "user.deleted",
        "id": id,
        "data": {
            "object": "user",
            "id": subject,
            "email": "todd@example.com",
            "first_name": "Todd",
            "last_name": "Rundgren",
            "name": "Todd Rundgren",
            "email_verified": true,
            "profile_picture_url": "https://workoscdn.com/images/v1/123abc",
            "last_sign_in_at": null,
            "locale": "en",
            "external_id": null,
            "created_at": "2023-11-16T21:26:25.427Z",
            "updated_at": "2023-11-17T04:00:03.937Z"
        },
        "created_at": "2023-11-18T04:18:13.126Z",
        "context": {}
    })
}

/// An event list as WorkOS answers it.
fn list(events: &[Value]) -> Value {
    let after = events
        .last()
        .map(|e| e["id"].clone())
        .unwrap_or(Value::Null);
    json!({ "object": "list", "data": events, "list_metadata": { "after": after } })
}

type Answer = Box<dyn FnMut(&HashMap<String, String>) -> (u16, Value) + Send>;
/// One request: its query and its `Authorization` header.
type Seen = (HashMap<String, String>, String);

/// The stub: what it was asked, and what it answers next.
#[derive(Clone)]
struct Stub {
    seen: Arc<Mutex<Vec<Seen>>>,
    answer: Arc<Mutex<Answer>>,
}

impl Stub {
    fn answer(&self, f: impl FnMut(&HashMap<String, String>) -> (u16, Value) + Send + 'static) {
        *self.answer.lock().unwrap() = Box::new(f);
    }

    fn seen(&self) -> Vec<HashMap<String, String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(q, _)| q.clone())
            .collect()
    }
}

async fn events(
    State(stub): State<Stub>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    stub.seen.lock().unwrap().push((q.clone(), auth));
    let (status, body) = (stub.answer.lock().unwrap())(&q);
    (StatusCode::from_u16(status).unwrap(), axum::Json(body))
}

struct World {
    clock: TestClock,
    db: Arc<FlakyDb>,
    fields: Arc<FieldKeys>,
    users: Users,
    stores: Stores,
    sessions: Sessions,
    meta: Meta,
    stub: Stub,
    url: String,
}

async fn world() -> World {
    let clock = TestClock::new();
    let db = FlakyDb::new(Arc::new(LocalFileDb::in_memory(clock.clock())));
    let shared: Arc<dyn StateDb> = db.clone();
    let fields = Arc::new(test_field_keys());
    let stub = Stub {
        seen: Arc::default(),
        answer: Arc::new(Mutex::new(Box::new(|_| (200, list(&[]))))),
    };
    let app = axum::Router::new()
        .route("/events", axum::routing::get(events))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World {
        users: Users::new(shared.clone(), fields.clone()),
        stores: Stores::new(shared.clone(), fields.clone()),
        sessions: Sessions::new(shared.clone(), fields.clone()),
        meta: Meta::new(shared),
        clock,
        db,
        fields,
        stub,
        url,
    }
}

impl World {
    /// A sync, as a router would build it.
    fn sync(&self) -> ProviderEvents {
        ProviderEvents::new(
            &ProviderEventsSettings {
                api_key: SecretText::new(API_KEY),
                api_url: self.url.clone(),
            },
            ISSUER.into(),
            true,
            self.db.clone(),
            self.fields.clone(),
            5,
            self.clock.clock(),
        )
        .unwrap()
    }

    /// A person of the provider, with a browser session.
    async fn person(&self, subject: &str) -> UserId {
        let id = UserId::from_uuid(Uuid::now_v7());
        self.users
            .create(
                NewUser {
                    id,
                    issuer: ISSUER.into(),
                    subject: Sensitive::new(subject.into()),
                    email: Some(Sensitive::new(format!("{subject}@test.example"))),
                    email_verified: true,
                    name: None,
                },
                NewStore {
                    id: StoreId::from_uuid(Uuid::now_v7()),
                    name: Sensitive::new("Personal".into()),
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        let mut hash = [0u8; 32];
        hash[..16].copy_from_slice(Uuid::now_v7().as_bytes());
        self.sessions
            .create(&hash, id, self.clock.now(), MILLIS_PER_DAY, None, None)
            .await
            .unwrap();
        id
    }

    async fn removed(&self, id: UserId) -> bool {
        let u = self.users.get(id).await.unwrap().unwrap().value;
        u.deleted_at_ms.is_some() && u.deleted_by == Some(DeletedBy::Admin)
    }

    async fn version(&self, id: UserId) -> u64 {
        self.users.get(id).await.unwrap().unwrap().version
    }

    async fn cursor(&self) -> Option<String> {
        self.meta
            .provider_cursor()
            .await
            .unwrap()
            .map(|c| c.value.after)
    }
}

/// Log lines, read back by the tests.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sets a global subscriber that takes every line and writes none. With only this thread's
/// subscriber, another test's thread that reaches a log line first records that nobody
/// listens to it, for every thread, and this thread's subscriber never sees it.
fn listen_on_every_thread() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
    });
}

#[tokio::test]
async fn a_person_deleted_at_the_provider_is_removed() {
    listen_on_every_thread();
    let sink = Sink::default();
    let writer = sink.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let w = world().await;
    let subject = "user_01E4ZCR3C5A4QZ2Z2JQXGKZJ9E";
    let todd = w.person(subject).await;
    let other = w.person("user_01OTHERPERSON").await;
    w.stub.answer(move |q| match q.get("after") {
        None => (
            200,
            list(&[deleted("event_01H2GNQD5B6FYN8XKB0VTJ1W2Q", subject)]),
        ),
        Some(_) => (200, list(&[])),
    });
    w.sync().pass().await;
    assert!(w.removed(todd).await);
    assert!(!w.removed(other).await);
    for store in w.stores.list(todd).await.unwrap() {
        assert!(store.value.deleted_at_ms.is_some());
    }
    // Their browser session ended.
    assert!(
        w.db.query(&format!("user-sessions#{todd}"), "", 10, None)
            .await
            .unwrap()
            .is_empty()
    );
    // The request: the one event type, a page of 100, the last 30 days, the API key.
    let seen = w.stub.seen.lock().unwrap().clone();
    let (q, auth) = &seen[0];
    assert_eq!(q["events"], "user.deleted");
    assert_eq!(q["limit"], "100");
    assert!(!q.contains_key("after"));
    let start = Timestamp::parse_rfc3339(&q["range_start"]).unwrap();
    assert_eq!(start.millis(), w.clock.now() - 30 * MILLIS_PER_DAY);
    assert!(q["range_start"].ends_with('Z'));
    assert_eq!(auth, &format!("Bearer {API_KEY}"));
    // Logged by the user's ID, never with the subject, the email or the API key.
    let logs = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    let line = logs
        .lines()
        .find(|l| l.contains("deprovisioned"))
        .unwrap_or_else(|| panic!("{logs}"));
    assert!(line.contains(&todd.to_string()), "{line}");
    for (case, secret) in [subject, "todd@example.com", API_KEY]
        .into_iter()
        .enumerate()
    {
        assert!(
            !logs.contains(secret),
            "value {case} (subject, email, key) reached the logs"
        );
    }
}

#[tokio::test]
async fn the_cursor_is_stored_and_the_next_pass_sends_it() {
    let w = world().await;
    let a = w.person("user_a").await;
    w.stub.answer(move |q| {
        if q.contains_key("after") {
            (200, list(&[]))
        } else {
            (200, list(&[deleted("event_1", "user_a")]))
        }
    });
    let sync = w.sync();
    sync.pass().await;
    assert!(w.removed(a).await);
    assert_eq!(w.cursor().await.as_deref(), Some("event_1"));
    sync.pass().await;
    let seen = w.stub.seen();
    // The first pass read twice: the page, then the empty one after it.
    let last = seen.last().unwrap();
    assert_eq!(last["after"], "event_1");
    assert!(!last.contains_key("range_start"));
}

#[tokio::test]
async fn an_answer_that_is_not_2xx_keeps_the_cursor() {
    let w = world().await;
    let a = w.person("user_a").await;
    w.meta
        .put_provider_cursor(
            &ProviderCursor {
                after: "event_0".into(),
                updated_ms: 1,
                event_ms: None,
            },
            Cond::Absent,
        )
        .await
        .unwrap();
    let before = w.meta.provider_cursor().await.unwrap().unwrap().version;
    w.stub.answer(|_| (500, json!({ "message": "oops" })));
    w.sync().pass().await;
    let after = w.meta.provider_cursor().await.unwrap().unwrap();
    assert_eq!(
        (after.value.after.as_str(), after.version),
        ("event_0", before)
    );
    assert!(!w.removed(a).await);
    // An unreachable provider does the same.
    ProviderEvents::new(
        &ProviderEventsSettings {
            api_key: SecretText::new(API_KEY),
            api_url: "http://127.0.0.1:1".into(),
        },
        ISSUER.into(),
        true,
        w.db.clone(),
        w.fields.clone(),
        5,
        w.clock.clock(),
    )
    .unwrap()
    .pass()
    .await;
    assert_eq!(
        w.meta.provider_cursor().await.unwrap().unwrap().version,
        before
    );
}

#[tokio::test]
async fn a_removal_that_fails_stops_the_pass_and_the_next_pass_handles_the_same_event() {
    let w = world().await;
    let a = w.person("user_a").await;
    let b = w.person("user_b").await;
    let events = [deleted("event_1", "user_a"), deleted("event_2", "user_b")];
    w.stub.answer(move |q| {
        if q.contains_key("after") {
            (200, list(&[]))
        } else {
            (200, list(&events))
        }
    });
    // The user records cannot be written: the first removal fails.
    *w.db.fail.lock().unwrap() = Some("user#");
    let sync = w.sync();
    sync.pass().await;
    assert!(!w.removed(a).await && !w.removed(b).await);
    assert_eq!(w.cursor().await, None, "nothing was fully handled");
    *w.db.fail.lock().unwrap() = None;
    sync.pass().await;
    assert!(w.removed(a).await && w.removed(b).await);
    assert_eq!(w.cursor().await.as_deref(), Some("event_2"));
}

#[tokio::test]
async fn a_removal_that_fails_after_the_mark_is_finished_by_the_next_pass() {
    let w = world().await;
    let a = w.person("user_a").await;
    w.stub.answer(|q| {
        if q.contains_key("after") {
            (200, list(&[]))
        } else {
            (200, list(&[deleted("event_1", "user_a")]))
        }
    });
    // The person is marked, then their stores cannot be marked.
    *w.db.fail.lock().unwrap() = Some("user-stores#");
    let sync = w.sync();
    sync.pass().await;
    assert!(w.removed(a).await);
    assert_eq!(w.cursor().await, None, "the removal is not finished");
    *w.db.fail.lock().unwrap() = None;
    sync.pass().await;
    let at = w.users.get(a).await.unwrap().unwrap().value.deleted_at_ms;
    let stores = w.stores.list(a).await.unwrap();
    assert!(!stores.is_empty());
    for store in stores {
        assert_eq!(store.value.deleted_at_ms, at, "marked with the person");
    }
    assert!(
        w.db.query(&format!("user-sessions#{a}"), "", 10, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(w.cursor().await.as_deref(), Some("event_1"));
}

#[tokio::test]
async fn a_pass_reads_page_after_page_and_saves_the_cursor_after_each() {
    let w = world().await;
    let a = w.person("user_a").await;
    let b = w.person("user_b").await;
    w.stub.answer(|q| match q.get("after").map(String::as_str) {
        None => (200, list(&[deleted("event_1", "user_a")])),
        Some("event_1") => (200, list(&[deleted("event_2", "user_b")])),
        Some(_) => (200, list(&[])),
    });
    w.sync().pass().await;
    assert!(w.removed(a).await && w.removed(b).await);
    let asked: Vec<_> = w
        .stub
        .seen()
        .iter()
        .map(|q| q.get("after").cloned())
        .collect();
    assert_eq!(
        asked,
        [None, Some("event_1".into()), Some("event_2".into())]
    );
    let cursor = w.meta.provider_cursor().await.unwrap().unwrap();
    assert_eq!(
        (cursor.value.after.as_str(), cursor.version),
        ("event_2", 2),
        "written once after each page with events"
    );
}

#[tokio::test]
async fn a_pass_reads_at_most_10_pages_and_the_next_pass_goes_on() {
    let w = world().await;
    // An endless list: every page names one event and the next page.
    w.stub.answer(|q| {
        let n: u32 = q
            .get("after")
            .map_or(0, |a| a.trim_start_matches("event_").parse().unwrap());
        (
            200,
            list(&[deleted(&format!("event_{}", n + 1), "user_nobody_here")]),
        )
    });
    let sync = w.sync();
    sync.pass().await;
    assert_eq!(w.stub.seen().len(), 10);
    let cursor = w.meta.provider_cursor().await.unwrap().unwrap();
    assert_eq!(
        (cursor.value.after.as_str(), cursor.version),
        ("event_10", 10)
    );
    sync.pass().await;
    let seen = w.stub.seen();
    assert_eq!(seen.len(), 20);
    assert_eq!(seen[10]["after"], "event_10");
    assert_eq!(w.cursor().await.as_deref(), Some("event_20"));
}

#[tokio::test]
async fn the_lag_keeps_growing_while_the_events_cannot_be_read() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let lag = || -> Option<f64> {
        let text = handle.render();
        let line = text
            .lines()
            .find(|l| l.starts_with("knoggin_provider_events_lag_seconds "))?;
        Some(line.rsplit(' ').next().unwrap().parse().unwrap())
    };
    let w = world().await;
    let mut event = deleted("event_1", "user_nobody_here");
    event["created_at"] = json!(
        Timestamp::from_millis(w.clock.now() - 5_000)
            .to_rfc3339()
            .unwrap()
    );
    w.stub.answer(move |q| {
        if q.contains_key("after") {
            (200, list(&[]))
        } else {
            (200, list(&[event.clone()]))
        }
    });
    let sync = w.sync();
    sync.pass().await;
    assert_eq!(lag(), Some(5.0));
    // The provider answers 500 for an hour: the lag grows with it.
    w.stub.answer(|_| (500, json!({ "message": "oops" })));
    w.clock.advance(3_600_000);
    sync.pass().await;
    assert_eq!(lag(), Some(3_605.0));
    // A router that has handled nothing yet counts from the cursor.
    w.clock.advance(1_000);
    w.sync().pass().await;
    assert_eq!(lag(), Some(3_606.0));
}

#[tokio::test]
async fn an_unknown_subject_and_a_repeated_event_change_nothing() {
    let w = world().await;
    let a = w.person("user_a").await;
    let other = w.person("user_other").await;
    w.stub
        .answer(|_| (200, json!({ "object": "list", "data": [deleted("event_1", "user_a")], "list_metadata": { "after": null } })));
    let sync = w.sync();
    sync.pass().await;
    assert!(w.removed(a).await);
    let at = w.users.get(a).await.unwrap().unwrap().value.deleted_at_ms;
    let (va, vo) = (w.version(a).await, w.version(other).await);
    w.clock.advance(60_000);
    w.stub.answer(|_| {
        (
            200,
            json!({ "object": "list", "data": [
                deleted("event_2", "user_nobody_here"),
                deleted("event_3", "user_a"),
            ], "list_metadata": { "after": null } }),
        )
    });
    sync.pass().await;
    assert_eq!((w.version(a).await, w.version(other).await), (va, vo));
    assert_eq!(
        w.users.get(a).await.unwrap().unwrap().value.deleted_at_ms,
        at
    );
    assert!(!w.removed(other).await);
    assert_eq!(w.cursor().await.as_deref(), Some("event_3"));
}

#[tokio::test]
async fn two_leaders_in_turn_handle_each_event_once() {
    let w = world().await;
    let a = w.person("user_a").await;
    let b = w.person("user_b").await;
    let all = [deleted("event_1", "user_a"), deleted("event_2", "user_b")];
    let shown = Arc::new(Mutex::new(1usize));
    let s = shown.clone();
    w.stub.answer(move |q| {
        let n = *s.lock().unwrap();
        let from = match q.get("after").map(String::as_str) {
            None => 0,
            Some("event_1") => 1,
            Some(_) => 2,
        };
        (200, list(&all[from.min(n)..n]))
    });
    let (first, second) = (w.sync(), w.sync());
    first.pass().await;
    assert!(w.removed(a).await && !w.removed(b).await);
    let va = w.version(a).await;
    *shown.lock().unwrap() = 2;
    second.pass().await;
    assert!(w.removed(b).await);
    assert_eq!(
        w.version(a).await,
        va,
        "the second leader starts after the first"
    );
    assert_eq!(w.stub.seen().last().unwrap()["after"], "event_2");
    assert_eq!(w.cursor().await.as_deref(), Some("event_2"));
}

#[tokio::test]
async fn an_expired_cursor_is_cleared_by_a_write_and_the_next_pass_reads_from_a_time() {
    let w = world().await;
    let a = w.person("user_a").await;
    w.meta
        .put_provider_cursor(
            &ProviderCursor {
                after: "event_old".into(),
                updated_ms: 1,
                event_ms: None,
            },
            Cond::Absent,
        )
        .await
        .unwrap();
    w.stub.answer(|q| match q.get("after").map(String::as_str) {
        Some("event_old") => (
            422,
            json!({ "code": "invalid_request_parameters", "message": "The cursor in `after` is not valid." }),
        ),
        Some(_) => (200, list(&[])),
        None => (200, list(&[deleted("event_9", "user_a")])),
    });
    let sync = w.sync();
    sync.pass().await;
    let cleared = w.meta.provider_cursor().await.unwrap().unwrap();
    assert_eq!(cleared.value.after, "", "written, never deleted");
    assert_eq!(cleared.version, 2);
    assert!(!w.removed(a).await);
    sync.pass().await;
    assert!(w.stub.seen().iter().any(|q| q.contains_key("range_start")));
    assert!(w.removed(a).await);
    assert_eq!(w.cursor().await.as_deref(), Some("event_9"));
}

#[test]
fn another_address_or_plain_http_only_in_test_mode() {
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(TestClock::new().clock()));
    let fields = Arc::new(test_field_keys());
    let make = |url: &str, test_mode: bool| {
        ProviderEvents::new(
            &ProviderEventsSettings {
                api_key: SecretText::new(API_KEY),
                api_url: url.into(),
            },
            ISSUER.into(),
            test_mode,
            db.clone(),
            fields.clone(),
            5,
            TestClock::new().clock(),
        )
    };
    assert!(make("https://api.workos.com", false).is_ok());
    assert!(make("https://api.workos.com/", false).is_ok());
    assert!(make("https://other.example", false).is_err());
    assert!(make("http://127.0.0.1:1", false).is_err());
    assert!(make("http://127.0.0.1:1", true).is_ok());
    assert!(make("ftp://127.0.0.1:1", true).is_err());
}
