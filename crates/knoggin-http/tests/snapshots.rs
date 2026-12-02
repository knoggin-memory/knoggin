// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot management on a local install, through the daemon's routes over a real store
//! host and its snapshot folder: Snapshot now and its limits, keep, delete, names, and a
//! restore with its undo. The clock of the edge and of the snapshot rules is the test's.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{Method, StatusCode};
use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_http::edge::Arrival;
use knoggin_http::error::{ApiError, Code};
use knoggin_http::host::StoreState;
use knoggin_state::record::{
    Account, Actor, AppAction, AppEvent, Keeper, KeeperId, Member, MemberRole, Newest, RestoreAsk,
    RestoreState, StoreRecord,
};
use knoggin_state::{Item, Members, StateDb, StateError, Write};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use support::Resp;
use support::edge::{EdgeEnv, fixed};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

/// Pauses an edge write so another request can run at a particular point.
#[derive(Debug)]
enum PauseAt {
    AfterEvent(AppAction),
    BeforeChargedKeep(StoreId),
    AfterOwnerUsage(UserId),
    BeforeEvent(AppAction),
    BeforeRestoreSettlement(Uuid),
    BeforeScopedChild(StoreId),
    ObserveScopedChild(StoreId, Arc<Mutex<ChildAttempt>>),
    AfterScopedChild(StoreId),
    LostScopedChildReply(StoreId),
    BeforeSetProgress(Uuid),
    LostSetProgressReply(Uuid),
    FailSetStoreList(UserId),
}

#[derive(Debug, Default)]
struct ChildAttempt {
    id: Option<Uuid>,
    committed: Option<bool>,
}

impl PauseAt {
    fn matches(&self, writes: &[Write]) -> bool {
        writes.iter().any(|w| {
            let Write::Put { item, .. } = w else {
                return false;
            };
            match self {
                Self::AfterEvent(action) | Self::BeforeEvent(action) => {
                    item.doc["action"] == action.as_str()
                }
                Self::BeforeChargedKeep(store) => {
                    item.sk == store.to_string()
                        && item.doc["kept_bytes"].as_u64().is_some_and(|b| b > 0)
                }
                Self::AfterOwnerUsage(_) | Self::FailSetStoreList(_) => false,
                Self::BeforeScopedChild(store)
                | Self::ObserveScopedChild(store, _)
                | Self::AfterScopedChild(store)
                | Self::LostScopedChildReply(store) => {
                    item.sk == store.to_string()
                        && item.doc["last_restore"]["scope_restore"].is_string()
                }
                Self::BeforeSetProgress(set) => {
                    item.sk == set.to_string()
                        && item.pk.starts_with("snapshot-sets#")
                        && item.doc["state"] == "editing"
                }
                Self::LostSetProgressReply(set) => {
                    item.sk == set.to_string()
                        && item.pk.starts_with("snapshot-sets#")
                        && item.doc["state"] == "editing"
                        && writes.iter().any(|w| {
                            matches!(w, Write::Put { item, .. } if item.pk.starts_with("set-failures#"))
                        })
                }
                Self::BeforeRestoreSettlement(previous) => {
                    item.doc["restore"].is_null()
                        && item.doc["last_restore"]["id"] == json!(previous)
                }
            }
        })
    }
}

#[derive(Debug)]
struct WritePause {
    at: PauseAt,
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

impl WritePause {
    fn arm(
        slot: &Mutex<Option<Self>>,
        at: PauseAt,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrive, reached) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        assert!(
            slot.lock()
                .unwrap()
                .replace(Self {
                    at,
                    reached: arrive,
                    resume: wait,
                })
                .is_none()
        );
        (reached, resume)
    }
}

#[derive(Debug)]
struct PausingDb {
    inner: Arc<dyn StateDb>,
    pause: Arc<Mutex<Option<WritePause>>>,
}

#[async_trait::async_trait]
impl StateDb for PausingDb {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.inner.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        let result = self.inner.query(pk, sk_prefix, limit, after).await;
        let pause = self.pause.lock().unwrap().take_if(|p| {
            matches!(p.at, PauseAt::AfterOwnerUsage(user) | PauseAt::FailSetStoreList(user)
                if pk == format!("user-stores#{user}"))
        });
        if let Some(WritePause {
            at,
            reached,
            resume,
        }) = pause
        {
            reached.send(()).unwrap();
            resume.await.unwrap();
            if matches!(at, PauseAt::FailSetStoreList(_)) {
                return Err(StateError::Unavailable("could not list the stores".into()));
            }
        }
        result
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        let pause = self
            .pause
            .lock()
            .unwrap()
            .take_if(|p| p.at.matches(&writes));
        let Some(WritePause {
            at,
            reached,
            resume,
        }) = pause
        else {
            return self.inner.write(writes).await;
        };
        if matches!(
            at,
            PauseAt::AfterEvent(_)
                | PauseAt::AfterScopedChild(_)
                | PauseAt::LostScopedChildReply(_)
                | PauseAt::LostSetProgressReply(_)
        ) {
            self.inner.write(writes).await?;
            reached.send(()).unwrap();
            resume.await.unwrap();
            if matches!(
                at,
                PauseAt::LostScopedChildReply(_) | PauseAt::LostSetProgressReply(_)
            ) {
                return Err(StateError::Unavailable(
                    "lost the reply after committing the write".into(),
                ));
            }
            Ok(())
        } else {
            if let PauseAt::ObserveScopedChild(store, attempt) = &at {
                attempt.lock().unwrap().id = writes.iter().find_map(|w| match w {
                    Write::Put { item, .. } if item.sk == store.to_string() => {
                        serde_json::from_value(item.doc["last_restore"]["id"].clone()).ok()
                    }
                    _ => None,
                });
            }
            reached.send(()).unwrap();
            resume.await.unwrap();
            let result = self.inner.write(writes).await;
            if let PauseAt::ObserveScopedChild(_, attempt) = &at {
                attempt.lock().unwrap().committed = Some(result.is_ok());
            }
            result
        }
    }

    async fn scan(
        &self,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<Item>, StateError> {
        self.inner.scan(after, limit).await
    }
}

#[derive(Debug, Default)]
struct SerialWrites {
    lock: tokio::sync::Mutex<()>,
    running_headers: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
struct SerialWriteDb {
    db: PausingDb,
    writes: Arc<SerialWrites>,
}

#[async_trait::async_trait]
impl StateDb for SerialWriteDb {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.db.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        self.db.query(pk, prefix, limit, after).await
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        if writes.iter().any(|w| {
            matches!(w, Write::Put { item, .. }
            if item.pk.starts_with("restores#") && item.doc["state"] == "running")
        }) {
            self.writes
                .running_headers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let _guard = self.writes.lock.lock().await;
        self.db.write(writes).await
    }

    async fn scan(
        &self,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<Item>, StateError> {
        self.db.scan(after, limit).await
    }
}

struct SharedApp {
    env: EdgeEnv,
    store: StoreId,
    successor: UserId,
    pause: Arc<Mutex<Option<WritePause>>>,
}

impl SharedApp {
    async fn new(limit: Option<u64>) -> Self {
        let pause = Arc::new(Mutex::new(None));
        let env = EdgeEnv::clocked_over(
            |c| c.stored_bytes_per_shared_app = limit,
            |inner| {
                Arc::new(PausingDb {
                    inner,
                    pause: pause.clone(),
                })
            },
        )
        .await;
        let store = env.app("Shared notes").await;
        env.stores
            .update(env.user, store, |r| {
                r.shared = true;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        let (successor, _) = env.other_user("successor").await;
        let app = Self {
            env,
            store,
            successor,
            pause,
        };
        app.members()
            .add(&app.admin(successor), &app.event(AppAction::MemberAdded))
            .await
            .unwrap();
        app
    }

    fn pause_at(&self, at: PauseAt) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        WritePause::arm(&self.pause, at)
    }

    fn members(&self) -> Members {
        Members::new(self.env.db.clone(), self.env.fields.clone())
    }

    fn admin(&self, user_id: UserId) -> Member {
        Member {
            store_id: self.store,
            user_id,
            role: MemberRole::Admin,
            joined_ms: self.env.clock.now(),
            role_since_ms: self.env.clock.now(),
            added_by: Some(self.env.user),
        }
    }

    fn event(&self, action: AppAction) -> AppEvent {
        AppEvent {
            id: Uuid::now_v7(),
            at_ms: self.env.clock.now(),
            actor: Some(self.env.user),
            actor_key: None,
            as_server_admin: false,
            action,
            subject: Some(self.successor),
            detail: None,
        }
    }

    async fn transfer(&self) {
        let env = &self.env;
        let read = env.stores.get(self.store).await.unwrap().unwrap();
        let old = env.users.get(env.user).await.unwrap().unwrap();
        let new = env.users.get(self.successor).await.unwrap().unwrap();
        let member = self
            .members()
            .get(self.store, self.successor)
            .await
            .unwrap()
            .unwrap();
        let moved = env
            .stores
            .transfer(
                &read,
                &old,
                &member,
                &new,
                5,
                Sensitive::new("Shared notes".into()),
                Some(&self.admin(env.user)),
                false,
                &self.event(AppAction::OwnerChanged),
            )
            .await
            .unwrap();
        assert_eq!(moved.value.user_id, self.successor);
        assert!(
            env.stores
                .get_of(env.user, self.store)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(moved.value.last_restore, read.value.last_restore);
        assert_eq!(moved.value.restore, read.value.restore);
        assert_eq!(moved.value.kept_bytes, read.value.kept_bytes);
        assert_eq!(moved.value.marks, read.value.marks);
    }

    async fn record(&self) -> StoreRecord {
        self.env
            .stores
            .get(self.store)
            .await
            .unwrap()
            .unwrap()
            .value
    }

    async fn save_memory(&self, summary: &str) -> SnapshotName {
        let r = self
            .env
            .call(
                Arrival::Socket,
                Method::POST,
                "/v1/memories",
                Some(json!({ "summary": summary })),
                &[("Knoggin-Store", &self.store.to_string())],
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        for _ in 0..500 {
            if self
                .env
                .host
                .store_status(self.store)
                .embedding
                .is_some_and(|e| e.pending == 0)
            {
                self.env.host.save(self.store).await.unwrap();
                self.env.backend.flush_store(self.store).await.unwrap();
                return self.record().await.newest.unwrap().name().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the embedding never landed");
    }

    async fn request(&self, method: Method, path: &str, body: Value) -> Resp {
        self.env
            .local(
                method,
                &format!("/v1/stores/{}/{path}", self.store),
                Some(body),
            )
            .await
    }

    async fn selected(&self, method: Method, path: &str, body: Value) -> Resp {
        self.env
            .call(
                Arrival::Socket,
                method,
                &format!("/v1/{path}"),
                Some(body),
                &[("Knoggin-Store", &self.store.to_string())],
            )
            .await
    }

    async fn wait_for_restore_end(&self, ends: usize) {
        for _ in 0..500 {
            if self
                .env
                .place
                .ended
                .load(std::sync::atomic::Ordering::SeqCst)
                >= ends
                && self.record().await.restore.is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the restore driver did not finish");
    }
}

async fn wait_for_write(reached: oneshot::Receiver<()>) {
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the request did not reach the paused write")
        .unwrap();
}

async fn env() -> EdgeEnv {
    EdgeEnv::clocked(|_| {}).await
}

fn snapshots(env: &EdgeEnv) -> String {
    format!("/v1/stores/{}/snapshots", env.personal)
}

fn restore_path(env: &EdgeEnv) -> String {
    format!("/v1/stores/{}/restore", env.personal)
}

/// Writes a memory into the personal store; returns its ID.
async fn remember(env: &EdgeEnv, summary: &str) -> String {
    let r = env
        .local(
            Method::POST,
            "/v1/memories",
            Some(json!({ "summary": summary })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    // Its embedding lands too, so that nothing changes behind a test's back.
    for _ in 0..500 {
        let status = env.host.store_status(env.personal);
        if status.embedding.is_some_and(|e| e.pending == 0) {
            return r.json["id"].as_str().unwrap().to_owned();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the embedding never landed");
}

/// Reads a memory, which records an access: the store has unsaved changes for minutes.
async fn touch(env: &EdgeEnv, id: &str) {
    let r = env
        .local(Method::GET, &format!("/v1/memories/{id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for _ in 0..500 {
        if env.host.has_unsaved(env.personal) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the access was never recorded");
}

/// The summaries in the personal store, sorted.
async fn summaries(env: &EdgeEnv) -> Vec<String> {
    let r = env.local(Method::GET, "/v1/memories?limit=100", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let mut out: Vec<String> = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["summary"].as_str().unwrap().to_owned())
        .collect();
    out.sort();
    out
}

async fn snapshot_now(env: &EdgeEnv, body: Value) -> Resp {
    env.local(Method::POST, &snapshots(env), Some(body)).await
}

/// Saves the store now; returns the newest snapshot's ID.
async fn saved(env: &EdgeEnv) -> String {
    env.host.save(env.personal).await.unwrap();
    env.backend.flush_store(env.personal).await.unwrap();
    let list = list(env).await;
    list["items"][0]["id"].as_str().unwrap().to_owned()
}

/// Saves the store now and marks the newest snapshot manual, so that thinning keeps it for
/// `retention.days`; returns its ID.
async fn point(env: &EdgeEnv) -> String {
    saved(env).await;
    let r = snapshot_now(env, json!({})).await;
    assert!(r.status.is_success(), "{}", r.json);
    r.json["id"].as_str().unwrap().to_owned()
}

async fn list(env: &EdgeEnv) -> Value {
    let r = env.local(Method::GET, &snapshots(env), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    r.json
}

/// The listed snapshot `id`, if any.
async fn item(env: &EdgeEnv, id: &str) -> Option<Value> {
    list(env).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .cloned()
}

async fn patch(env: &EdgeEnv, id: &str, body: Value) -> Resp {
    env.local(
        Method::PATCH,
        &format!("{}/{id}", snapshots(env)),
        Some(body),
    )
    .await
}

fn files(env: &EdgeEnv) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(env.backend.store_dir(env.personal))
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".kgs").map(str::to_owned)
        })
        .collect();
    out.sort();
    out
}

/// Thins the store's files at the test's clock.
async fn thin(env: &EdgeEnv) {
    env.backend.thin_all(env.clock.now()).await;
}

/// Waits until the store's last restore is no longer waiting or running.
async fn finished(env: &EdgeEnv) -> Value {
    for _ in 0..1000 {
        let r = env.local(Method::GET, &restore_path(env), None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        if !matches!(r.json["state"].as_str(), Some("waiting" | "running")) {
            return r.json;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the restore did not finish");
}

#[tokio::test]
async fn snapshot_now_saves_unsaved_changes_at_once() {
    let env = env().await;
    let id = remember(&env, "one").await;
    touch(&env, &id).await;
    let r = snapshot_now(
        &env,
        json!({ "name": "Before the cleanup", "note": "a note" }),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert!(!env.host.has_unsaved(env.personal), "saved at once");
    assert_eq!(r.json["created"], true);
    assert_eq!(r.json["kind"], "manual");
    assert_eq!(r.json["name"], "Before the cleanup");
    assert_eq!(r.json["nameIsDefault"], false);
    assert_eq!(r.json["note"], "a note");
    assert_eq!(r.json["stays"], "latest");
    let snap = r.json["id"].as_str().unwrap();
    assert_eq!(files(&env).last().map(String::as_str), Some(snap));
    let listed = item(&env, snap).await.unwrap();
    assert_eq!(listed["name"], "Before the cleanup");
    assert!(
        listed.get("created").is_none(),
        "only in the answer to the POST"
    );
    assert_eq!(list(&env).await["limits"]["manual"], 1);
}

async fn seed_full_copy_with_a_concurrent_save(env: &Arc<EdgeEnv>) {
    for i in 0..26 {
        let r = env
            .local(
                Method::POST,
                "/v1/memories",
                Some(
                    json!({"summary": format!("large entry {i}"), "fullText": "x".repeat(63 * 1024)}),
                ),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while env
            .host
            .report()
            .stores
            .iter()
            .any(|s| s.pending_embeddings != 0)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let e = env.clone();
    *env.place.after_compact.lock().unwrap() = Some(Box::pin(async move {
        remember(&e, "a concurrent save").await;
        e.host.save(e.personal).await.unwrap().unwrap();
        e.backend.flush_store(e.personal).await.unwrap();
    }));
}

#[tokio::test]
async fn a_full_copy_keeps_the_selected_point_after_another_save() {
    let env = Arc::new(env().await);
    seed_full_copy_with_a_concurrent_save(&env).await;
    let r = snapshot_now(&env, json!({"full": true, "keep": true})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let captured: SnapshotName = r.json["id"].as_str().unwrap().parse().unwrap();
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    let tip = record.newest.and_then(Newest::name).unwrap();
    assert!(tip > captured);
    let files = env.backend.files(env.personal).await.unwrap();
    assert!(files.iter().any(|f| f.name == captured && f.prev.is_none()));
    assert!(
        files
            .iter()
            .any(|f| f.name == tip && f.prev == Some(captured))
    );
    assert!(
        record
            .marks
            .iter()
            .any(|m| m.name == captured.into() && !m.keepers.is_empty())
    );
    assert!(!record.marks.iter().any(|m| m.name == tip.into()));
}

#[tokio::test]
async fn a_full_snapshot_set_keeps_the_copy_even_when_a_newer_change_was_saved() {
    let env = Arc::new(env().await);
    seed_full_copy_with_a_concurrent_save(&env).await;
    let started = scope_call(
        &env,
        Method::POST,
        "snapshots",
        Some(json!({"full": true, "keep": true})),
    )
    .await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.json);
    let set = finished_scope(&env, "snapshots", &started.json["id"]).await;
    assert_eq!(set["stores"], 1);
    assert_eq!(set["failed"], 0);
    assert_eq!(set["kept"], true);
    let keeper = KeeperId::Set(set["id"].as_str().unwrap().parse().unwrap());
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    let tip = record.newest.and_then(Newest::name).unwrap();
    let files = env.backend.files(env.personal).await.unwrap();
    let copy = files.iter().find(|f| f.name == tip).unwrap().prev.unwrap();
    assert!(files.iter().any(|f| f.name == copy && f.prev.is_none()));
    let held: Vec<_> = record
        .marks
        .iter()
        .filter(|m| {
            m.keepers
                .iter()
                .any(|k| k.by == keeper && k.until_ms.is_none())
        })
        .map(|m| m.name.name().unwrap())
        .collect();
    assert_eq!(held, [copy]);
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["stores"][0]["snapshot"]["id"], copy.to_string());
}

#[tokio::test]
async fn snapshot_now_with_no_change_returns_the_last_one() {
    let env = env().await;
    remember(&env, "one").await;
    let first = snapshot_now(&env, json!({})).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.json);
    let again = snapshot_now(&env, json!({ "name": "ignored" })).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.json);
    assert_eq!(again.json["created"], false);
    assert_eq!(again.json["id"], first.json["id"]);
    assert_eq!(again.json["nameIsDefault"], true);
    assert!(again.json["name"].as_str().unwrap().starts_with("Manual, "));
    assert_eq!(files(&env).len(), 1, "nothing new was written");
}

#[tokio::test]
async fn a_second_forced_save_within_a_minute_is_refused() {
    let env = env().await;
    let id = remember(&env, "one").await;
    touch(&env, &id).await;
    let r = snapshot_now(&env, json!({})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    touch(&env, &id).await;
    let r = snapshot_now(&env, json!({})).await;
    assert_eq!(r.error(), Code::RateLimited);
    let wait: u32 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    env.clock.advance(MINUTE + 1);
    let r = snapshot_now(&env, json!({})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
}

#[tokio::test]
async fn the_21st_manual_snapshot_is_refused() {
    let env = env().await;
    for i in 0..20 {
        remember(&env, &format!("memory {i}")).await;
        let r = snapshot_now(&env, json!({})).await;
        assert_eq!(r.status, StatusCode::CREATED, "{i}: {}", r.json);
        env.clock.advance(MINUTE + 1);
    }
    assert_eq!(list(&env).await["limits"]["manual"], 20);
    remember(&env, "one more").await;
    let r = snapshot_now(&env, json!({})).await;
    assert_eq!(r.error(), Code::ResourceExhausted);
    assert_eq!(r.json["error"]["reason"], "snapshot_limit");
    // All 20 are a person's: a key's is refused too, and replaces none of them.
    let (key, _) = env
        .key(env.personal, json!(["memory:read", "memory:write"]), 90)
        .await;
    let r = env
        .bearer(
            support::edge::fixed(),
            &key,
            Method::POST,
            "/v1/snapshots",
            Some(json!({})),
        )
        .await;
    assert_eq!(r.error(), Code::ResourceExhausted, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "snapshot_limit");
    let listed = list(&env).await;
    assert_eq!(listed["limits"]["manual"], 20);
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["kind"] == "manual")
            .all(|s| s["createdBy"]["kind"] != "key"),
        "{listed}"
    );
    // Kept manual snapshots do not count: keeping one makes room.
    let oldest = list(&env).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["kind"] == "manual")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        patch(&env, &oldest, json!({ "kept": true })).await.status,
        StatusCode::OK
    );
    let r = snapshot_now(&env, json!({})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
}

#[tokio::test]
async fn a_kept_file_survives_thinning_and_expiry() {
    let env = env().await;
    remember(&env, "kept").await;
    let kept = saved(&env).await;
    let r = patch(&env, &kept, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["kept"], &r.json["keptBy"]["kind"]),
        (&json!(true), &json!("local"))
    );
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert!(record.kept_bytes > 0, "a kept snapshot counts");
    for i in 0..3 {
        remember(&env, &format!("later {i}")).await;
        saved(&env).await;
    }
    env.clock.advance(30 * 24 * HOUR);
    remember(&env, "much later").await;
    let newest = saved(&env).await;
    thin(&env).await;
    assert_eq!(files(&env), [kept.clone(), newest]);
    assert_eq!(item(&env, &kept).await.unwrap()["stays"], "kept");
    assert_eq!(list(&env).await["limits"]["kept"], 1);
}

#[tokio::test]
async fn a_released_old_snapshot_goes_after_24_hours() {
    let env = env().await;
    remember(&env, "old").await;
    let old = saved(&env).await;
    patch(&env, &old, json!({ "kept": true })).await;
    remember(&env, "new").await;
    env.clock.advance(30 * 24 * HOUR);
    let newest = saved(&env).await;
    let r = patch(&env, &old, json!({ "kept": false })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["kept"], false);
    assert_eq!(r.json["stays"], "removing");
    assert_eq!(r.json["removeBecause"], "released");
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, 0);
    env.clock.advance(23 * HOUR);
    thin(&env).await;
    assert_eq!(files(&env), [old.clone(), newest.clone()], "kept a day");
    env.clock.advance(2 * HOUR);
    thin(&env).await;
    assert_eq!(files(&env), [newest]);
}

#[tokio::test]
async fn the_list_says_when_stopping_a_keep_removes_the_snapshot() {
    let env = env().await;
    remember(&env, "outranked").await;
    let outranked = saved(&env).await;
    remember(&env, "held").await;
    let held = point(&env).await;
    for id in [&outranked, &held] {
        let r = patch(&env, id, json!({ "kept": true })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    remember(&env, "newer").await;
    saved(&env).await;
    // A minute old, but a later point of its ten minutes outranks it: nothing else holds it.
    let o = item(&env, &outranked).await.unwrap();
    assert_eq!(
        (&o["kept"], &o["releaseRemoves"]),
        (&json!(true), &json!(true)),
        "{o}"
    );
    // A manual point stays for its own days.
    let h = item(&env, &held).await.unwrap();
    assert_eq!(
        (&h["kept"], &h["releaseRemoves"]),
        (&json!(true), &json!(false)),
        "{h}"
    );
    let r = patch(&env, &outranked, json!({ "kept": false })).await;
    assert_eq!(
        (
            &r.json["stays"],
            &r.json["removeBecause"],
            &r.json["releaseRemoves"]
        ),
        (&json!("removing"), &json!("released"), &json!(false)),
        "{}",
        r.json
    );
    let r = patch(&env, &held, json!({ "kept": false })).await;
    assert_eq!(r.json["stays"], "until", "{}", r.json);
}

#[tokio::test]
async fn a_snapshot_kept_again_after_its_release_survives_the_day() {
    let env = env().await;
    remember(&env, "old").await;
    let old = saved(&env).await;
    patch(&env, &old, json!({ "kept": true })).await;
    remember(&env, "new").await;
    env.clock.advance(30 * 24 * HOUR);
    let newest = saved(&env).await;
    let r = patch(&env, &old, json!({ "kept": false })).await;
    assert_eq!(r.json["stays"], "removing", "{}", r.json);
    let r = patch(&env, &old, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["kept"], &r.json["stays"], &r.json["removeBecause"]),
        (&json!(true), &json!("kept"), &Value::Null)
    );
    env.clock.advance(25 * HOUR);
    thin(&env).await;
    assert_eq!(
        files(&env),
        [old.clone(), newest],
        "kept again, so it stays"
    );
    assert_eq!(item(&env, &old).await.unwrap()["stays"], "kept");
}

#[tokio::test]
async fn keeping_a_deleted_snapshot_takes_the_delete_back() {
    let env = env().await;
    remember(&env, "older").await;
    let older = point(&env).await;
    remember(&env, "newer").await;
    env.clock.advance(HOUR);
    let newer = saved(&env).await;
    let r = env
        .local(
            Method::DELETE,
            &format!("{}/{older}", snapshots(&env)),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let r = patch(&env, &older, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["kept"], &r.json["stays"], &r.json["removeBecause"]),
        (&json!(true), &json!("kept"), &Value::Null)
    );
    env.clock.advance(25 * HOUR);
    thin(&env).await;
    assert_eq!(files(&env), [older, newer], "kept, so it stays");
}

#[tokio::test]
async fn a_deleted_snapshot_can_be_undeleted_for_24_hours() {
    let env = env().await;
    remember(&env, "older").await;
    let older = point(&env).await;
    remember(&env, "newer").await;
    env.clock.advance(HOUR);
    let newer = saved(&env).await;
    let url = |id: &str| format!("{}/{id}", snapshots(&env));
    let r = env.local(Method::DELETE, &url(&newer), None).await;
    assert_eq!(r.error(), Code::Conflict, "the newest stays");
    let r = env.local(Method::DELETE, &url(&older), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    let row = item(&env, &older).await.unwrap();
    assert_eq!(
        (&row["stays"], &row["removeBecause"]),
        (&json!("removing"), &json!("deleted"))
    );
    let r = patch(&env, &older, json!({ "deleted": false })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_ne!(r.json["stays"], "removing");
    env.clock.advance(25 * HOUR);
    thin(&env).await;
    assert!(files(&env).contains(&older), "undone");
    let r = env.local(Method::DELETE, &url(&older), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    env.clock.advance(23 * HOUR);
    thin(&env).await;
    assert!(files(&env).contains(&older), "a day to undo");
    env.clock.advance(2 * HOUR);
    thin(&env).await;
    assert_eq!(files(&env), [newer]);
    // An unknown snapshot is not found.
    let r = env
        .local(Method::DELETE, &url("0000000001-0000000001"), None)
        .await;
    assert_eq!(r.error(), Code::NotFound);
}

#[tokio::test]
async fn zero_kept_limit_refuses_new_keeps_and_holds_old_ones() {
    let env = EdgeEnv::clocked(|c| c.kept_snapshots_per_store = 0).await;
    remember(&env, "kept before").await;
    let old = saved(&env).await;
    // Kept while the limit was higher.
    let now = env.clock.now();
    env.stores
        .update(env.user, env.personal, |r| {
            let keeper = Keeper {
                by: KeeperId::Local,
                operator: false,
                at_ms: now,
                until_ms: None,
                request_id: None,
            };
            r.keep(old.parse::<SnapshotName>().unwrap().into(), keeper, 10, now)
                .unwrap();
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    remember(&env, "new").await;
    env.clock.advance(30 * 24 * HOUR);
    let newest = saved(&env).await;
    let r = patch(&env, &newest, json!({ "kept": true })).await;
    assert_eq!(r.error(), Code::ResourceExhausted);
    assert_eq!(r.json["error"]["reason"], "snapshot_limit");
    let r = snapshot_now(&env, json!({ "keep": true })).await;
    assert_eq!(r.json["error"]["reason"], "snapshot_limit", "{}", r.json);
    thin(&env).await;
    assert_eq!(files(&env), [old.clone(), newest]);
    assert_eq!(item(&env, &old).await.unwrap()["stays"], "kept");
}

/// A kept snapshot that a forget's floor removed no longer counts toward the store's
/// limit of kept snapshots, even before anything else writes the store's record.
#[tokio::test]
async fn a_kept_snapshot_below_a_forgets_floor_frees_its_place() {
    let env = EdgeEnv::clocked(|c| c.kept_snapshots_per_store = 1).await;
    let gone = remember(&env, "forgotten").await;
    let old = saved(&env).await;
    let r = patch(&env, &old, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = env
        .local(Method::DELETE, &format!("/v1/memories/{gone}"), None)
        .await;
    assert!(r.status.is_success(), "{}", r.json);
    let newest = saved(&env).await;
    // The forget's day is over: everything below it goes, kept snapshots included.
    env.clock.advance(26 * HOUR);
    let r = patch(&env, &newest, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    let old = Newest::from(old.parse::<SnapshotName>().unwrap());
    assert!(
        record.marks.iter().all(|m| m.name != old),
        "{:?}",
        record.marks
    );
}

#[tokio::test]
async fn a_keep_past_the_storage_allowance_is_undone() {
    let env = EdgeEnv::clocked(|c| c.stored_bytes_per_user = Some(1 << 20)).await;
    remember(&env, "one").await;
    let first = saved(&env).await;
    // The account is at its line already.
    env.stores
        .update(env.user, env.personal, |r| {
            r.snapshot_bytes = 1 << 20;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    let r = patch(&env, &first, json!({ "kept": true })).await;
    assert_eq!(r.error(), Code::ResourceExhausted);
    assert_eq!(r.json["error"]["reason"], "quota");
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, 0);
    assert!(record.marks.iter().all(|m| m.keepers.is_empty()));
}

#[tokio::test]
async fn a_same_actor_repeat_does_not_leave_a_refused_owner_charge() {
    for take in [false, true] {
        const LIMIT: u64 = 1 << 20;
        let pause = Arc::new(Mutex::new(None));
        let env = EdgeEnv::clocked_over(
            |c| c.stored_bytes_per_user = Some(LIMIT),
            |inner| {
                Arc::new(PausingDb {
                    inner,
                    pause: pause.clone(),
                })
            },
        )
        .await;
        remember(&env, "one").await;
        let snap = saved(&env).await;
        let bytes = item(&env, &snap).await.unwrap()["restoreBytes"]
            .as_u64()
            .unwrap();
        let filler = env.app("Filler").await;
        let account = Account::Owner(env.user);
        for n in 0..25 {
            env.app(&format!("Sibling {n}")).await;
        }
        let used = env.stores.used(account).await.unwrap();
        let stores = env.stores.clone().with_owner_allowance(true);
        let movable = if take {
            let sibling = env.app("Separate allowance").await;
            stores
                .update(env.user, sibling, |r| {
                    r.shared = true;
                    r.snapshot_bytes = bytes;
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
            Some(sibling)
        } else {
            None
        };
        stores
            .update(env.user, filler, |r| {
                r.snapshot_bytes = LIMIT - used - bytes;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();

        // The first keep priced the point and summed the sibling stores. A positive
        // change on a sibling must invalidate the prepared write.
        let before = stores.get(env.personal).await.unwrap().unwrap();
        let request = async |take| {
            if take {
                snapshot_now(&env, json!({ "keep": true, "name": "Declined" })).await
            } else {
                patch(&env, &snap, json!({ "kept": true, "name": "Declined" })).await
            }
        };
        let (reached, resume) = WritePause::arm(&pause, PauseAt::BeforeChargedKeep(env.personal));
        let (first, repeat) = tokio::join!(request(take), async {
            wait_for_write(reached).await;
            assert_eq!(
                stores.get(env.personal).await.unwrap().unwrap().value,
                before.value
            );
            if let Some(sibling) = movable {
                stores
                    .rename_with(
                        env.user,
                        sibling,
                        Sensitive::new("Back on Owner allowance".into()),
                        |r| {
                            r.shared = false;
                            Ok::<_, StateError>(())
                        },
                        |_, _| Ok(Vec::new()),
                    )
                    .await
                    .unwrap();
            } else {
                stores
                    .update(env.user, filler, |r| {
                        r.snapshot_bytes += bytes;
                        Ok::<_, StateError>(())
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(stores.used(account).await.unwrap(), LIMIT);
            let repeat = request(!take).await;
            assert_keep_quota(&repeat);
            resume.send(()).unwrap();
            repeat
        });
        assert_keep_quota(&first);
        assert_keep_quota(&repeat);
        let after = stores.get(env.personal).await.unwrap().unwrap();
        assert_eq!((after.version, after.value), (before.version, before.value));
        assert_eq!(stores.used(account).await.unwrap(), LIMIT);
        let name = snap.parse().unwrap();
        assert!(
            stores
                .snapshot_text(env.personal, name)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_refused_owner_keep_preserves_a_fresh_keep_after_release() {
    const LIMIT: u64 = 1 << 20;
    let pause = Arc::new(Mutex::new(None));
    let env = EdgeEnv::clocked_over(
        |c| c.stored_bytes_per_user = Some(LIMIT),
        |inner| {
            Arc::new(PausingDb {
                inner,
                pause: pause.clone(),
            })
        },
    )
    .await;
    remember(&env, "one").await;
    let snap = saved(&env).await;
    let bytes = item(&env, &snap).await.unwrap()["restoreBytes"]
        .as_u64()
        .unwrap();
    assert!(bytes > 0);
    let filler = env.app("Filler").await;
    let (key, _) = env
        .key(
            env.personal,
            json!(["snapshots:manage", "memory:write", "memory:read"]),
            90,
        )
        .await;
    let account = Account::Owner(env.user);
    let stores = env.stores.clone().with_owner_allowance(true);
    let used = stores.used(account).await.unwrap();
    stores
        .update(env.user, filler, |r| {
            r.snapshot_bytes = LIMIT - used;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();

    // The refused keep has read the full account, with no keeper or charge written.
    let (reached, resume) = WritePause::arm(&pause, PauseAt::AfterOwnerUsage(env.user));
    let (first, approved) = tokio::join!(patch(&env, &snap, json!({ "kept": true })), async {
        wait_for_write(reached).await;
        let before = stores.get(env.personal).await.unwrap().unwrap().value;
        assert_eq!(before.kept_bytes, 0);
        assert!(before.marks.iter().all(|m| m.keepers.is_empty()));
        assert_eq!(stores.used(account).await.unwrap(), LIMIT);
        stores
            .update(env.user, filler, |r| {
                r.snapshot_bytes -= bytes;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        let r = patch(&env, &snap, json!({ "kept": true })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        let initial = stores.get(env.personal).await.unwrap().unwrap().value;
        let initial_keeper = *initial
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .next()
            .unwrap();

        for held_by_key in [false, true] {
            if held_by_key {
                let r = env
                    .bearer(
                        fixed(),
                        &key,
                        Method::PATCH,
                        &format!("/v1/snapshots/{snap}"),
                        Some(json!({ "kept": true })),
                    )
                    .await;
                assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            }
            let r = patch(&env, &snap, json!({ "kept": false })).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            assert_eq!(r.json["kept"], held_by_key);
            assert_eq!(
                stores.used(account).await.unwrap(),
                if held_by_key { LIMIT } else { LIMIT - bytes }
            );
            let r = patch(&env, &snap, json!({ "kept": true })).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            assert_eq!(r.json["kept"], true);
            let renewed = stores.get(env.personal).await.unwrap().unwrap().value;
            let keepers: Vec<_> = renewed.marks.iter().flat_map(|m| &m.keepers).collect();
            assert_eq!(keepers.len(), if held_by_key { 2 } else { 1 });
            assert_eq!(renewed.kept_bytes, bytes);
            let renewed = keepers
                .into_iter()
                .find(|k| k.by == initial_keeper.by)
                .unwrap();
            assert!(initial_keeper.request_id.is_some() && renewed.request_id.is_some());
            assert_ne!(initial_keeper.request_id, renewed.request_id);
        }
        let approved = stores.get(env.personal).await.unwrap().unwrap();
        resume.send(()).unwrap();
        approved
    });
    assert_keep_quota(&first);
    let after = stores.get(env.personal).await.unwrap().unwrap();
    assert_eq!(
        (after.version, &after.value),
        (approved.version, &approved.value)
    );
    assert_eq!(after.value.kept_bytes, bytes);
    assert_eq!(stores.used(account).await.unwrap(), LIMIT);
}

fn assert_keep_quota(r: &Resp) {
    assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE, "{}", r.json);
    assert_eq!(r.error(), Code::ResourceExhausted, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "quota");
    assert_eq!(r.json["error"]["message"], "No room to keep this snapshot.");
}

async fn competing_shared_keeps_at_the_allowance(after_transfer: bool) {
    const LIMIT: u64 = 1 << 20;
    let app = SharedApp::new(Some(LIMIT)).await;
    let first = app.save_memory("first").await;
    let second = app.save_memory("second").await;
    let first_path = format!("snapshots/{first}");
    let r = app
        .request(Method::PATCH, &first_path, json!({ "kept": true }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    if after_transfer {
        app.transfer().await;
    }
    let before = app.record().await;
    assert!(before.kept_bytes > 0);
    let members = app.members();
    let events_before = members.events(app.store, 20, None).await.unwrap();
    let second_path = format!("snapshots/{second}");

    // The candidate fits at first. Fill the remaining allowance before it can commit.
    let (reached, resume) = app.pause_at(PauseAt::BeforeEvent(AppAction::SnapshotKept));
    let (first_request, repeat) = tokio::join!(
        async {
            if after_transfer {
                app.request(Method::POST, "snapshots", json!({ "keep": true }))
                    .await
            } else {
                app.request(Method::PATCH, &second_path, json!({ "kept": true }))
                    .await
            }
        },
        async {
            wait_for_write(reached).await;
            let (_, at_limit) = app
                .env
                .stores
                .update(before.user_id, app.store, |r| {
                    r.reserved_bytes += LIMIT - r.used_bytes();
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
            assert_eq!(at_limit.value.used_bytes(), LIMIT);
            assert_eq!(at_limit.value.marks, before.marks);
            let repeat = if after_transfer {
                app.selected(Method::PATCH, &second_path, json!({ "kept": true }))
                    .await
            } else {
                app.selected(Method::POST, "snapshots", json!({ "keep": true }))
                    .await
            };
            assert_eq!(app.record().await, at_limit.value);
            resume.send(()).unwrap();
            repeat
        }
    );
    assert_keep_quota(&first_request);
    assert_keep_quota(&repeat);
    let after = app.record().await;
    assert_eq!(after.user_id, before.user_id);
    assert_eq!(after.kept_bytes, before.kept_bytes);
    assert_eq!(after.used_bytes(), LIMIT);
    assert_eq!(after.marks, before.marks);
    let r = app.request(Method::GET, "snapshots", Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let second = r.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == second.to_string())
        .unwrap();
    assert_eq!(second["kept"], false);
    assert_eq!(
        members.events(app.store, 20, None).await.unwrap(),
        events_before
    );
}

#[tokio::test]
async fn competing_shared_keeps_are_refused_at_the_allowance() {
    competing_shared_keeps_at_the_allowance(false).await;
}

#[tokio::test]
async fn competing_shared_keeps_are_refused_at_the_allowance_after_hand_over() {
    competing_shared_keeps_at_the_allowance(true).await;
}

#[tokio::test]
async fn a_keep_prepared_before_hand_over_cannot_write_to_the_stale_owner() {
    const LIMIT: u64 = 1 << 20;
    for take in [false, true] {
        let app = SharedApp::new(Some(LIMIT)).await;
        let prior = app.save_memory("already kept").await;
        let r = app
            .request(
                Method::PATCH,
                &format!("snapshots/{prior}"),
                json!({ "kept": true }),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        let target = app.save_memory("candidate").await;
        let path = format!("snapshots/{target}");
        let keep = || async {
            if take {
                app.request(
                    Method::POST,
                    "snapshots",
                    json!({ "keep": true, "name": "Declined" }),
                )
                .await
            } else {
                app.request(
                    Method::PATCH,
                    &path,
                    json!({ "kept": true, "name": "Declined" }),
                )
                .await
            }
        };
        let (reached, resume) = app.pause_at(PauseAt::BeforeEvent(AppAction::SnapshotKept));
        let (stale, (before, events)) = tokio::join!(keep(), async {
            wait_for_write(reached).await;
            app.transfer().await;
            let (_, at_limit) = app
                .env
                .stores
                .update(app.successor, app.store, |r| {
                    r.reserved_bytes += LIMIT - r.used_bytes();
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
            let events = app.members().events(app.store, 20, None).await.unwrap();
            resume.send(()).unwrap();
            (at_limit, events)
        });
        assert_eq!(
            stale.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{}",
            stale.json
        );
        assert_keep_quota(&keep().await);
        let after = app.env.stores.get(app.store).await.unwrap().unwrap();
        assert_eq!((after.version, after.value), (before.version, before.value));
        assert_eq!(
            app.members().events(app.store, 20, None).await.unwrap(),
            events
        );
        assert!(
            app.env
                .stores
                .snapshot_text(app.store, target)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_repeat_can_keep_an_approved_shared_snapshot_over_the_allowance() {
    const LIMIT: u64 = 1 << 20;
    let app = SharedApp::new(Some(LIMIT)).await;
    let snap = app.save_memory("one").await;
    let path = format!("snapshots/{snap}");
    let r = app
        .request(Method::PATCH, &path, json!({ "kept": true }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    app.transfer().await;
    let (_, before) = app
        .env
        .stores
        .update(app.successor, app.store, |r| {
            r.reserved_bytes += LIMIT + 1 - r.used_bytes();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert!(before.value.kept_bytes > 0);
    let r = app
        .selected(Method::PATCH, &path, json!({ "kept": true }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["kept"], true);
    let r = app
        .request(Method::POST, "snapshots", json!({ "keep": true }))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["kept"], true);
    let after = app.record().await;
    assert_eq!(after.kept_bytes, before.value.kept_bytes);
    assert_eq!(after.used_bytes(), LIMIT + 1);
}

#[tokio::test]
async fn a_keep_of_a_snapshot_removed_during_hand_over_is_undone() {
    use std::sync::atomic::Ordering::SeqCst;

    for (take, first_fails) in [(false, false), (true, false), (false, true), (true, true)] {
        let app = SharedApp::new(None).await;
        let independent = app.save_memory("kept before").await;
        let r = app
            .request(
                Method::PATCH,
                &format!("snapshots/{independent}"),
                json!({ "kept": true }),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        let before = app.record().await;
        assert!(before.kept_bytes > 0);
        let target = app.save_memory("kept by this request").await;
        let path = format!("snapshots/{target}");
        let (reached, resume) = app.pause_at(PauseAt::AfterEvent(AppAction::SnapshotKept));
        let (r, newest) = tokio::join!(
            async {
                if take {
                    app.selected(
                        Method::POST,
                        "snapshots",
                        json!({ "keep": true, "name": "Missing" }),
                    )
                    .await
                } else {
                    app.request(Method::PATCH, &path, json!({ "kept": true }))
                        .await
                }
            },
            async {
                wait_for_write(reached).await;
                assert!(app.record().await.kept_bytes > before.kept_bytes);
                let newest = app.save_memory("unrelated newest").await;
                app.transfer().await;
                std::fs::remove_file(
                    app.env
                        .backend
                        .store_dir(app.store)
                        .join(target.file_name()),
                )
                .unwrap();
                let mut omissions = app.env.place.listing_omissions.lock().unwrap();
                omissions.push_back(vec![newest, independent]);
                if first_fails {
                    app.env.place.fail_listing.store(true, SeqCst);
                } else {
                    omissions.push_back(vec![newest, independent]);
                }
                drop(omissions);
                if take && !first_fails {
                    let place = Arc::clone(&app.env.place);
                    *app.env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
                        place.fail_listing.store(true, SeqCst);
                    }));
                }
                resume.send(()).unwrap();
                newest
            }
        );
        assert_eq!(r.error(), Code::Conflict, "{}", r.json);
        assert_eq!(r.json["error"]["reason"], "snapshot_gone");
        let after = app.record().await;
        assert_eq!(after.user_id, app.successor);
        assert_eq!(after.newest, Some(newest.into()));
        assert_eq!(after.kept_bytes, before.kept_bytes);
        assert_eq!(
            after
                .marks
                .iter()
                .filter(|m| !m.keepers.is_empty())
                .collect::<Vec<_>>(),
            before
                .marks
                .iter()
                .filter(|m| !m.keepers.is_empty())
                .collect::<Vec<_>>(),
        );
        assert!(
            app.env
                .stores
                .snapshot_text(app.store, target)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!app.env.place.fail_listing.load(SeqCst));
        assert!(app.env.place.listing_omissions.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_keep_survives_a_one_listing_omission_after_hand_over() {
    use std::sync::atomic::Ordering::SeqCst;

    for (take, first_fails) in [(false, false), (true, false), (false, true), (true, true)] {
        let app = SharedApp::new(None).await;
        let target = app.save_memory("still present").await;
        let path = format!("snapshots/{target}");
        let (reached, resume) = app.pause_at(PauseAt::AfterEvent(AppAction::SnapshotKept));
        let (r, admitted) = tokio::join!(
            async {
                if take {
                    app.request(Method::POST, "snapshots", json!({ "keep": true }))
                        .await
                } else {
                    app.selected(Method::PATCH, &path, json!({ "kept": true }))
                        .await
                }
            },
            async {
                wait_for_write(reached).await;
                let admitted = app.record().await;
                assert!(admitted.kept_bytes > 0);
                let newest = app.save_memory("unrelated newest").await;
                app.transfer().await;
                let mut omissions = app.env.place.listing_omissions.lock().unwrap();
                omissions.push_back(vec![target, newest]);
                if first_fails {
                    app.env.place.fail_listing.store(true, SeqCst);
                } else {
                    omissions.push_back(vec![newest]);
                }
                drop(omissions);
                resume.send(()).unwrap();
                admitted
            }
        );
        assert_eq!(
            r.status,
            if take {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            "{}",
            r.json
        );
        assert_eq!(r.json["id"], target.to_string());
        assert_eq!(r.json["kept"], true);
        let after = app.record().await;
        assert_eq!(after.kept_bytes, admitted.kept_bytes);
        assert_eq!(after.marks, admitted.marks);
        assert_eq!(after.user_id, app.successor);
        assert!(!app.env.place.fail_listing.load(SeqCst));
        assert!(app.env.place.listing_omissions.lock().unwrap().is_empty());
        let events = app.members().events(app.store, 20, None).await.unwrap();
        assert!(
            events
                .iter()
                .all(|e| e.action != AppAction::SnapshotReleased)
        );
    }
}

#[tokio::test]
async fn an_unconfirmed_keep_path_leaves_the_approved_keep_in_place() {
    use std::sync::atomic::Ordering::SeqCst;

    let app = SharedApp::new(None).await;
    let target = app.save_memory("still present").await;
    let path = format!("snapshots/{target}");
    let (reached, resume) = app.pause_at(PauseAt::AfterEvent(AppAction::SnapshotKept));
    let (r, admitted) = tokio::join!(
        app.request(Method::PATCH, &path, json!({ "kept": true })),
        async {
            wait_for_write(reached).await;
            let admitted = app.record().await;
            let place = &app.env.place;
            place.fail_listing.store(true, SeqCst);
            place
                .listing_omissions
                .lock()
                .unwrap()
                .push_back(vec![target]);
            let lookup = Arc::clone(place);
            *place.after_listing.lock().unwrap() = Some(Box::pin(async move {
                lookup.fail_listing.store(true, SeqCst);
            }));
            resume.send(()).unwrap();
            admitted
        }
    );
    assert_eq!(r.error(), Code::Unavailable, "{}", r.json);
    assert_eq!(r.headers["retry-after"], "2");
    assert!(!app.env.place.fail_listing.load(SeqCst));
    assert!(app.env.place.listing_omissions.lock().unwrap().is_empty());
    assert_eq!(app.record().await, admitted);
    let events = app.members().events(app.store, 20, None).await.unwrap();
    assert!(
        events
            .iter()
            .all(|e| e.action != AppAction::SnapshotReleased)
    );
}

#[tokio::test]
async fn a_repeated_keep_over_the_allowance_keeps_the_first_keep() {
    let env = EdgeEnv::clocked(|c| c.stored_bytes_per_user = Some(1 << 20)).await;
    remember(&env, "one").await;
    let first = saved(&env).await;
    let r = patch(&env, &first, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let kept_bytes = env
        .stores
        .get(env.personal)
        .await
        .unwrap()
        .unwrap()
        .value
        .kept_bytes;
    // The account passes its line since.
    env.stores
        .update(env.user, env.personal, |r| {
            r.snapshot_bytes = 1 << 20;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    // A keep of what is kept already counts nothing new: it answers, and undoes nothing.
    let r = patch(&env, &first, json!({ "kept": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = snapshot_now(&env, json!({ "keep": true })).await;
    assert!(r.status.is_success(), "{}", r.json);
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, kept_bytes);
    assert!(record.marks.iter().any(|m| !m.keepers.is_empty()));
    assert_eq!(item(&env, &first).await.unwrap()["kept"], true);
}

async fn record_chain_file(env: &EdgeEnv, file: SnapshotFile, size: usize, path_bytes: u64) {
    let dir = env.backend.store_dir(env.personal);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file.file_name()), vec![1; size]).unwrap();
    env.stores
        .update(env.user, env.personal, |r| {
            r.newest = Some(file.name.into());
            r.snapshot_bytes = path_bytes;
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

async fn short_chain_for_keep(env: &EdgeEnv) -> (SnapshotFile, SnapshotFile) {
    let base = SnapshotName::new(1, 1).unwrap();
    let middle = SnapshotFile {
        name: SnapshotName::new(1, 2).unwrap(),
        prev: Some(base),
    };
    let tip = SnapshotFile {
        name: SnapshotName::new(1, 3).unwrap(),
        prev: Some(middle.name),
    };
    record_chain_file(
        env,
        SnapshotFile {
            name: base,
            prev: None,
        },
        100,
        100,
    )
    .await;
    record_chain_file(env, middle, 101, 201).await;
    let r = patch(env, &middle.name.to_string(), json!({"kept": true})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        env.stores
            .get(env.personal)
            .await
            .unwrap()
            .unwrap()
            .value
            .kept_bytes,
        201
    );
    (middle, tip)
}

#[tokio::test]
async fn snapshot_now_and_release_refresh_a_listing_after_the_record_advances() {
    use std::sync::atomic::Ordering::SeqCst;

    let env = std::sync::Arc::new(EdgeEnv::clocked(|c| c.stored_bytes_per_user = Some(710)).await);
    let (middle, tip) = short_chain_for_keep(&env).await;
    let e = env.clone();
    *env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
        record_chain_file(&e, tip, 102, 303).await;
    }));
    let r = snapshot_now(&env, json!({"keep": true})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["id"], tip.name.to_string());
    assert_eq!(env.place.saves.load(SeqCst), 1);
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!((record.used_bytes(), record.kept_bytes), (606, 303));
    assert_eq!(
        record
            .marks
            .iter()
            .map(|m| m.counted_bytes)
            .collect::<Vec<_>>(),
        [201, 102]
    );

    let e = env.clone();
    *env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
        let next = SnapshotFile {
            name: SnapshotName::new(1, 4).unwrap(),
            prev: Some(tip.name),
        };
        record_chain_file(&e, next, 103, 406).await;
    }));
    let r = patch(&env, &middle.name.to_string(), json!({"kept": false})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!((record.used_bytes(), record.kept_bytes), (709, 303));
    assert_eq!(
        record
            .marks
            .iter()
            .find(|m| m.name == tip.name.into())
            .unwrap()
            .counted_bytes,
        303
    );
}

#[tokio::test]
async fn keeping_an_existing_point_refreshes_a_listing_after_the_record_advances() {
    let env = Arc::new(EdgeEnv::clocked(|c| c.stored_bytes_per_user = Some(710)).await);
    let (middle, tip) = short_chain_for_keep(&env).await;
    record_chain_file(&env, tip, 102, 303).await;
    let e = env.clone();
    *env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
        let next = SnapshotFile {
            name: SnapshotName::new(2, 1).unwrap(),
            prev: None,
        };
        record_chain_file(&e, next, 406, 406).await;
    }));
    let r = patch(&env, &tip.name.to_string(), json!({"kept": true})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["id"], tip.name.to_string());
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!((record.used_bytes(), record.kept_bytes), (709, 303));
    assert_eq!(
        record
            .marks
            .iter()
            .map(|m| (m.name, m.counted_bytes))
            .collect::<Vec<_>>(),
        [(middle.name.into(), 201), (tip.name.into(), 102)]
    );
    assert_eq!(env.place.saves.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_failed_allowance_listing_and_an_over_cap_retry_leave_the_earlier_keep_intact() {
    use std::sync::atomic::Ordering::SeqCst;

    let env = std::sync::Arc::new(EdgeEnv::clocked(|c| c.stored_bytes_per_user = Some(550)).await);
    let (middle, tip) = short_chain_for_keep(&env).await;
    let e = env.clone();
    *env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
        record_chain_file(&e, tip, 102, 303).await;
        e.place.fail_listing.store(true, SeqCst);
    }));
    let check = || async {
        let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
        assert_eq!((record.used_bytes(), record.kept_bytes), (504, 201));
        assert_eq!(record.marks.len(), 1);
        assert_eq!(record.marks[0].name, middle.name.into());
        assert_eq!(record.marks[0].keepers.len(), 1);
    };
    let r = snapshot_now(&env, json!({"keep": true})).await;
    assert_eq!(r.error(), Code::Unavailable, "{}", r.json);
    assert_eq!(env.place.saves.load(SeqCst), 1);
    check().await;

    // The coherent listing is enough to refuse the keep. A second listing would fail
    // here, including any attempt to look up a path after writing a rejected charge.
    let e = env.clone();
    *env.place.after_listing.lock().unwrap() = Some(Box::pin(async move {
        e.place.fail_listing.store(true, SeqCst);
    }));
    let r = snapshot_now(&env, json!({"keep": true})).await;
    assert_eq!(r.error(), Code::ResourceExhausted, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "quota");
    assert!(env.place.fail_listing.swap(false, SeqCst));
    check().await;
}

#[tokio::test]
async fn a_deleted_chain_point_cannot_be_picked_while_its_bytes_are_still_needed() {
    use knoggin_core::Timestamp;
    use std::time::UNIX_EPOCH;

    let env = env().await;
    let base = SnapshotFile {
        name: SnapshotName::new(1, 1).unwrap(),
        prev: None,
    };
    let middle = SnapshotFile {
        name: SnapshotName::new(1, 2).unwrap(),
        prev: Some(base.name),
    };
    let tip = SnapshotFile {
        name: SnapshotName::new(1, 3).unwrap(),
        prev: Some(middle.name),
    };
    let now = env.clock.now();
    let dir = env.backend.store_dir(env.personal);
    for (file, ago) in [(base, 3 * HOUR), (middle, 2 * HOUR), (tip, HOUR)] {
        record_chain_file(&env, file, 100, file.name.sequence() * 100).await;
        std::fs::File::options()
            .write(true)
            .open(dir.join(file.file_name()))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis((now - ago).try_into().unwrap()))
            .unwrap();
    }
    let id = middle.name.to_string();
    let base_keep = patch(&env, &base.name.to_string(), json!({"kept": true})).await;
    assert_eq!(base_keep.status, StatusCode::OK, "{}", base_keep.json);
    let at = Timestamp::from_millis(now - 2 * HOUR).to_rfc3339().unwrap();
    let drop_middle = || async {
        let r = patch(&env, &id, json!({"deleted": true})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    };
    drop_middle().await;
    let undo = patch(&env, &id, json!({"deleted": false})).await;
    assert_eq!(undo.status, StatusCode::OK, "{}", undo.json);
    drop_middle().await;
    env.clock.advance(24 * HOUR);
    for extra in [0, 2 * HOUR] {
        env.clock.advance(extra);
        env.stores
            .update(env.user, env.personal, |r| {
                r.drop_spent_marks(env.clock.now());
                Ok::<_, knoggin_state::StateError>(())
            })
            .await
            .unwrap();
        thin(&env).await;
        assert!(dir.join(middle.file_name()).exists());
        assert!(dir.join(tip.file_name()).exists());
        assert!(item(&env, &id).await.is_none());
        let hour = at.replace(':', "%3A");
        let folded = env
            .local(
                Method::GET,
                &format!("{}?hour={hour}", snapshots(&env)),
                None,
            )
            .await;
        assert_eq!(folded.status, StatusCode::OK, "{}", folded.json);
        assert!(
            !folded.json["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == id)
        );
        let direct = env
            .local(
                Method::POST,
                &restore_path(&env),
                Some(json!({"snapshot": id, "dryRun": true})),
            )
            .await;
        assert_eq!(direct.error(), Code::NotFound, "{}", direct.json);
        let timed = env
            .local(
                Method::POST,
                &restore_path(&env),
                Some(json!({"at": at, "dryRun": true})),
            )
            .await;
        assert_eq!(timed.status, StatusCode::OK, "{}", timed.json);
        assert_eq!(timed.json["target"]["snapshot"], base.name.to_string());
        for body in [json!({"kept": true}), json!({"deleted": false})] {
            let r = patch(&env, &id, body).await;
            assert_eq!(r.json["error"]["reason"], "snapshot_gone", "{}", r.json);
        }
    }
}

#[tokio::test]
async fn a_keep_that_races_thinning_is_undone() {
    let env = env().await;
    remember(&env, "one").await;
    let first = point(&env).await;
    remember(&env, "two").await;
    saved(&env).await;
    // Thinning removes the file between the route's listing and its record write.
    let path = env
        .backend
        .store_dir(env.personal)
        .join(format!("{first}.kgs"));
    *env.place.after_files.lock().unwrap() = Some(Box::new(move || {
        std::fs::remove_file(path).unwrap();
    }));
    let r = patch(&env, &first, json!({ "kept": true })).await;
    assert_eq!(r.error(), Code::Conflict);
    assert_eq!(r.json["error"]["reason"], "snapshot_gone");
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, 0);
    assert!(record.marks.iter().all(|m| m.keepers.is_empty()));
    assert_eq!(list(&env).await["limits"]["kept"], 0);
}

#[tokio::test]
async fn names_and_notes_are_set_cleared_and_dropped_with_their_snapshot() {
    let env = env().await;
    remember(&env, "one").await;
    let first = saved(&env).await;
    let r = patch(&env, &first, json!({ "name": "  Mine  ", "note": "why" })).await;
    assert_eq!(
        (&r.json["name"], &r.json["note"]),
        (&json!("Mine"), &json!("why"))
    );
    let r = patch(&env, &first, json!({ "name": null })).await;
    assert_eq!(r.json["nameIsDefault"], true);
    assert_eq!(r.json["note"], "why");
    let r = patch(&env, &first, json!({ "name": "" })).await;
    assert_eq!(r.error(), Code::InvalidArgument);
    let r = patch(&env, &first, json!({ "note": "x".repeat(501) })).await;
    assert_eq!(r.error(), Code::InvalidArgument);
    // The snapshot goes: its text goes with the next listing.
    remember(&env, "two").await;
    saved(&env).await;
    env.clock.advance(30 * 24 * HOUR);
    remember(&env, "three").await;
    saved(&env).await;
    thin(&env).await;
    assert!(!files(&env).contains(&first));
    // A name above every listed file may be a snapshot saved since the listing: it stays.
    let next: SnapshotName = "0000000009-0000000001".parse().unwrap();
    let text = knoggin_state::record::SnapshotText {
        name: Some(knoggin_core::Sensitive::new("Just made".into())),
        note: None,
    };
    env.stores
        .set_snapshot_text(env.personal, next, &text)
        .await
        .unwrap();
    list(&env).await;
    let texts = env.stores.snapshot_texts(env.personal).await.unwrap();
    assert_eq!(
        texts.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        [next],
        "only the gone snapshot's text went"
    );
}

#[tokio::test]
async fn a_local_restore_loads_the_snapshot_and_leaves_a_before_restore_one() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    let second = saved(&env).await;
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first, "dryRun": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["dryRun"], &r.json["id"]),
        (&json!(true), &Value::Null)
    );
    let status = format!("/v1/stores/{}/status", env.personal);
    let r = env.local(Method::GET, &status, None).await;
    assert_eq!(
        r.json.get("restore"),
        Some(&Value::Null),
        "no restore yet: {}",
        r.json
    );
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["requestedBy"]["kind"], "local");
    assert_eq!(r.json["finishedAt"], Value::Null);
    let done = finished(&env).await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["before"], second);
    assert!(done["finishedAt"].is_string(), "{done}");
    // The store status carries it, for a banner on every screen.
    let r = env.local(Method::GET, &status, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (&r.json["restore"]["id"], &r.json["restore"]["state"]),
        (&done["id"], &json!("done"))
    );
    assert_eq!(summaries(&env).await, ["first"]);
    let before = item(&env, &second).await.unwrap();
    assert_eq!(before["kind"], "before_restore");
    assert!(
        before["name"]
            .as_str()
            .unwrap()
            .starts_with("Before restore, ")
    );
    assert_eq!(before["stays"], "until");
    // A second restore within 5 minutes is refused.
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.error(), Code::RateLimited);
}

/// A restore whose save of the unsaved changes is refused for the storage allowance says
/// so and leaves the store as it was. Only the restore's own commit is outside the cap, so
/// room is freed first; then the restore is asked again at once (it never started, so the
/// rate does not hold it back).
#[tokio::test]
async fn a_restore_refused_for_storage_can_be_asked_again_once_there_is_room() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    let second = remember(&env, "second").await;
    saved(&env).await;
    // A read leaves the store with changes no snapshot holds yet.
    touch(&env, &second).await;
    *env.place.refuse_close.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    let ask = json!({ "snapshot": first });
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask.clone()))
        .await;
    assert_eq!(r.error(), Code::ResourceExhausted, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "quota");
    // It never started: the store has no restore to show.
    let last = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(last.error(), Code::NotFound, "{}", last.json);
    assert_eq!(summaries(&env).await, ["first", "second"]);
    // Room is freed: the next save is not refused.
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first"]);
}

/// A restore whose open fails while it waits is opened again until it loads; one whose
/// store still cannot be opened three hours after it was asked for ends as one whose close
/// failed does: it never started, and the restore before it can still be undone.
#[tokio::test]
async fn a_restores_open_is_tried_again_while_it_waits() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    saved(&env).await;
    *env.place.refuse_opens.lock().unwrap() = 1;
    let ask = json!({ "snapshot": first });
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask.clone()))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished(&env).await;
    assert_eq!(done["state"], "done");
    assert_eq!(*env.place.refuse_opens.lock().unwrap(), 0);
    assert_eq!(summaries(&env).await, ["first"]);

    env.clock.advance(HOUR);
    *env.place.refuse_opens.lock().unwrap() = u32::MAX;
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    env.clock.advance(3 * HOUR);
    let last = finished(&env).await;
    assert_eq!(
        (&last["id"], &last["state"]),
        (&done["id"], &json!("done")),
        "{last}"
    );
    *env.place.refuse_opens.lock().unwrap() = 0;
    let undo = format!("{}/undo", restore_path(&env));
    let r = env
        .local(Method::POST, &undo, Some(json!({ "restore": done["id"] })))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

/// A restore whose open is refused because the save before it was (the container's park
/// failed, and the close ran where it serves again) ends as one whose close failed does: it
/// never started, and the restore before it is the store's last one again and can still be
/// undone.
#[tokio::test]
async fn a_restore_whose_save_is_refused_at_its_open_ends_and_keeps_the_last_restore() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    saved(&env).await;
    let ask = json!({ "snapshot": first });
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask.clone()))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished(&env).await;
    assert_eq!(done["state"], "done", "{done}");
    env.clock.advance(HOUR);
    *env.place.refuse_open.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let last = finished(&env).await;
    assert_eq!(
        (&last["id"], &last["state"]),
        (&done["id"], &json!("done")),
        "{last}"
    );
    assert!(env.place.refuse_open.lock().unwrap().is_none());
    let undo = format!("{}/undo", restore_path(&env));
    let r = env
        .local(Method::POST, &undo, Some(json!({ "restore": done["id"] })))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

#[derive(Clone, Copy)]
enum RestoreMove {
    BeforeOpen,
    BeforeRefusedOpen,
    DuringSettlement,
    BeforeRefusedClose,
}

async fn restore_after_transfer(at: RestoreMove) {
    let app = SharedApp::new(None).await;
    let first = app.save_memory("first").await;
    let r = app.request(Method::POST, "snapshots", json!({})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    app.save_memory("second").await;
    let ask = json!({ "snapshot": first.to_string() });
    let r = app.request(Method::POST, "restore", ask.clone()).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    app.wait_for_restore_end(1).await;
    let previous = app.record().await.last_restore.unwrap();
    assert_eq!(previous.state, RestoreState::Done);
    assert_eq!(json!(previous.id), r.json["id"]);
    assert!(previous.before.is_some());
    let r = app.request(Method::GET, "restore", Value::Null).await;
    assert_eq!(
        r.json["before"],
        previous.before.unwrap().name().unwrap().to_string()
    );
    app.env.clock.advance(5 * MINUTE);

    let refusal = ApiError::quota(2 << 20, 1 << 20);
    match at {
        RestoreMove::BeforeOpen => {}
        RestoreMove::BeforeRefusedOpen | RestoreMove::DuringSettlement => {
            *app.env.place.refuse_open.lock().unwrap() = Some(refusal);
        }
        RestoreMove::BeforeRefusedClose => {
            *app.env.place.refuse_close.lock().unwrap() = Some(refusal);
        }
    }
    let pause = match at {
        RestoreMove::DuringSettlement => PauseAt::BeforeRestoreSettlement(previous.id),
        _ => PauseAt::AfterEvent(AppAction::RestoreStarted),
    };
    let (reached, resume) = app.pause_at(pause);
    let (r, active_id) = tokio::join!(app.request(Method::POST, "restore", ask), async {
        wait_for_write(reached).await;
        let before = app.record().await;
        let active = before.last_restore.unwrap();
        assert_eq!(active.state, RestoreState::Waiting);
        assert_ne!(active.id, previous.id);
        assert!(active.recent_ms.contains(&previous.at_ms));
        app.transfer().await;
        resume.send(()).unwrap();
        active.id
    });
    if matches!(at, RestoreMove::BeforeRefusedClose) {
        assert_eq!(r.error(), Code::ResourceExhausted, "{}", r.json);
        assert_eq!(r.json["error"]["reason"], "quota");
    } else {
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
        assert_eq!(r.json["id"], json!(active_id));
        app.wait_for_restore_end(2).await;
    }
    let after = app.record().await;
    assert_eq!(after.user_id, app.successor);
    assert!(after.restore.is_none());
    if matches!(at, RestoreMove::BeforeOpen) {
        let done = after.last_restore.unwrap();
        assert_eq!(done.state, RestoreState::Done);
        assert_eq!(done.id, active_id);
        return;
    }

    assert_eq!(after.last_restore.as_ref(), Some(&previous));
    let r = app
        .request(
            Method::POST,
            "restore/undo",
            json!({ "restore": previous.id }),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let ends = if matches!(at, RestoreMove::BeforeRefusedClose) {
        2
    } else {
        3
    };
    app.wait_for_restore_end(ends).await;
    let undo = app.record().await.last_restore.unwrap();
    assert_eq!(undo.state, RestoreState::Done);
    assert_eq!(undo.undoes, Some(previous.id));
}

#[tokio::test]
async fn a_restore_opens_after_a_hand_over_with_its_original_id() {
    restore_after_transfer(RestoreMove::BeforeOpen).await;
}

#[tokio::test]
async fn a_save_refused_before_restore_open_after_hand_over_preserves_undo() {
    restore_after_transfer(RestoreMove::BeforeRefusedOpen).await;
}

#[tokio::test]
async fn a_restore_settlement_racing_hand_over_retries_with_the_new_owner() {
    restore_after_transfer(RestoreMove::DuringSettlement).await;
}

#[tokio::test]
async fn a_refused_restore_close_after_hand_over_preserves_undo() {
    restore_after_transfer(RestoreMove::BeforeRefusedClose).await;
}

/// A restore of `target` written and its store closed, as by a route whose router then
/// stopped: nothing opens the store for it.
async fn left_waiting(env: &EdgeEnv, target: SnapshotName) -> Uuid {
    left_waiting_by(env, target, Actor::Local).await
}

/// The same, asked for by `by`.
async fn left_waiting_by(env: &EdgeEnv, target: SnapshotName, by: Actor) -> Uuid {
    use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
    let id = Uuid::now_v7();
    let now = env.clock.now();
    env.stores
        .update(env.user, env.personal, |r| {
            let ask = RestoreAsk {
                id,
                target: target.into(),
                by,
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
    env.place
        .call(env.personal, StoreVerb::Close)
        .await
        .unwrap();
    id
}

/// A restore left waiting by a router that stopped: once it has waited a few minutes, the
/// reconcile leader's look for restores that still wait opens its store, and it loads.
#[tokio::test]
async fn a_restore_left_waiting_by_a_router_that_stopped_is_opened_by_the_leader() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    let id = left_waiting(&env, first).await;
    // Its own router may still drive it: for a few minutes it is left alone.
    drive_waiting_restores(&env.edge).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    env.clock.advance(5 * MINUTE);
    drive_waiting_restores(&env.edge).await;
    let done = finished(&env).await;
    assert_eq!(
        (&done["id"], &done["state"]),
        (&json!(id), &json!("done")),
        "{done}"
    );
    assert_eq!(summaries(&env).await, ["first"]);
}

/// A restore left waiting by a router that stopped, whose store cannot be opened, ends 3
/// hours and 5 minutes after the leader began driving it, after its own router's loop
/// would have: that loop knew the restore before it, the leader's does not, so the store is
/// left with no last restore.
#[tokio::test]
async fn a_restore_left_waiting_that_never_opens_ends_after_its_own_routers_loop_would_have() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    left_waiting(&env, first).await;
    *env.place.refuse_opens.lock().unwrap() = u32::MAX;
    env.clock.advance(5 * MINUTE);
    drive_waiting_restores(&env.edge).await;
    env.clock.advance(3 * HOUR);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    env.clock.advance(5 * MINUTE);
    ended_with_no_last_restore(&env).await;
}

/// Waits until the store's waiting restore has ended and left it with no last restore.
async fn ended_with_no_last_restore(env: &EdgeEnv) {
    for _ in 0..3000 {
        let r = env.local(Method::GET, &restore_path(env), None).await;
        if r.status == StatusCode::NOT_FOUND {
            return;
        }
        assert_eq!(r.json["state"], "waiting", "{}", r.json);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the restore did not end");
}

/// A restore left waiting through a router outage longer than the 3 hours a route tries to
/// open its store: the leader still opens the store when it starts, and the restore loads.
#[tokio::test]
async fn a_restore_waiting_through_a_long_outage_is_loaded_not_dropped() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    let id = left_waiting(&env, first).await;
    env.clock.advance(4 * HOUR);
    drive_waiting_restores(&env.edge).await;
    let done = finished(&env).await;
    assert_eq!(
        (&done["id"], &done["state"]),
        (&json!(id), &json!("done")),
        "{done}"
    );
    assert_eq!(summaries(&env).await, ["first"]);
}

/// A restore an operator asked for (`knoggin admin restore`) is left to the store's next
/// open, as that command says: the leader does not drive it.
#[tokio::test]
async fn a_restore_an_operator_left_waiting_is_left_to_the_next_open() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    left_waiting_by(&env, first, Actor::Operator).await;
    env.clock.advance(10 * MINUTE);
    drive_waiting_restores(&env.edge).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    assert!(!env.host.is_open(env.personal), "nothing opened the store");
}

/// A restore left waiting by a router that stopped, whose save before the open is refused:
/// the leader, which knows no restore before it, ends it only 5 minutes after the refusal,
/// by when the route's own loop, had it still run, would have ended it.
#[tokio::test]
async fn the_leader_ends_a_restore_whose_save_is_refused_only_5_minutes_later() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    left_waiting(&env, first).await;
    *env.place.refuse_saves.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    env.clock.advance(5 * MINUTE);
    drive_waiting_restores(&env.edge).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    env.clock.advance(5 * MINUTE);
    ended_with_no_last_restore(&env).await;
}

/// A state database whose next `gets` reads and `writes` writes fail, as an outage would.
#[derive(Debug)]
struct Outage {
    inner: std::sync::Arc<dyn knoggin_state::StateDb>,
    gets: std::sync::atomic::AtomicU32,
    writes: std::sync::atomic::AtomicU32,
}

impl Outage {
    fn hit(n: &std::sync::atomic::AtomicU32) -> Result<(), knoggin_state::StateError> {
        use std::sync::atomic::Ordering::SeqCst;
        match n.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)) {
            Ok(_) => Err(knoggin_state::StateError::Unavailable(
                "a test's outage".into(),
            )),
            Err(_) => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl knoggin_state::StateDb for Outage {
    async fn get(
        &self,
        pk: &str,
        sk: &str,
    ) -> Result<Option<knoggin_state::Item>, knoggin_state::StateError> {
        Self::hit(&self.gets)?;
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
        Self::hit(&self.writes)?;
        self.inner.write(writes).await
    }

    async fn scan(
        &self,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<knoggin_state::Item>, knoggin_state::StateError> {
        self.inner.scan(after, limit).await
    }
}

/// A restore left waiting by a router that stopped is driven by another router, the
/// leader. Reads and writes of the record that fail on the way are tried again, and the
/// restore still ends when its time is up.
#[tokio::test]
async fn another_router_ends_a_waiting_restore_through_failed_reads_and_writes() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    use std::sync::atomic::Ordering::SeqCst;
    let env = env().await;
    remember(&env, "first").await;
    let first: SnapshotName = point(&env).await.parse().unwrap();
    remember(&env, "second").await;
    saved(&env).await;
    left_waiting(&env, first).await;
    let db = std::sync::Arc::new(Outage {
        inner: env.db.clone(),
        gets: 0.into(),
        writes: 0.into(),
    });
    let (leader, leaders) = env.another_edge(db.clone()).await;
    *leaders.refuse_opens.lock().unwrap() = u32::MAX;
    env.clock.advance(5 * MINUTE);
    drive_waiting_restores(&leader).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    db.gets.store(2, SeqCst);
    db.writes.store(2, SeqCst);
    env.clock.advance(3 * HOUR + 5 * MINUTE);
    ended_with_no_last_restore(&env).await;
    assert_eq!(
        (db.gets.load(SeqCst), db.writes.load(SeqCst)),
        (0, 0),
        "every failure was met"
    );
}

/// Two routers drive the same restore: the one that took it, and the leader once it has
/// waited 5 minutes. When the save before the open is refused, the route's loop ends it
/// and the restore before it stays the store's last and can be undone; the leader's,
/// which knows no restore before, does not end it first.
#[tokio::test]
async fn a_refused_restore_driven_by_two_routers_keeps_the_last_restore() {
    use knoggin_http::edge::snapshots::drive_waiting_restores;
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    saved(&env).await;
    let ask = json!({ "snapshot": first });
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask.clone()))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished(&env).await;
    assert_eq!(done["state"], "done", "{done}");
    env.clock.advance(HOUR);
    *env.place.refuse_opens.lock().unwrap() = u32::MAX;
    let r = env
        .local(Method::POST, &restore_path(&env), Some(ask))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    env.clock.advance(5 * MINUTE);
    // The leader's loop has its save refused first.
    let (leader, leaders) = env.another_edge(env.db.clone()).await;
    *leaders.refuse_saves.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    drive_waiting_restores(&leader).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    *env.place.refuse_saves.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    *env.place.refuse_opens.lock().unwrap() = 0;
    let last = finished(&env).await;
    assert_eq!(
        (&last["id"], &last["state"]),
        (&done["id"], &json!("done")),
        "{last}"
    );
    *env.place.refuse_saves.lock().unwrap() = None;
    let undo = format!("{}/undo", restore_path(&env));
    let r = env
        .local(Method::POST, &undo, Some(json!({ "restore": done["id"] })))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

/// An undo whose save before the close is refused for storage leaves the restore it undoes as
/// the store's last finished one, so the same undo is asked again.
#[tokio::test]
async fn an_undo_refused_for_storage_can_be_asked_again() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    saved(&env).await;
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished(&env).await;
    let undo = format!("{}/undo", restore_path(&env));
    let ask = json!({ "restore": done["id"] });
    *env.place.refuse_close.lock().unwrap() = Some(ApiError::quota(2 << 20, 1 << 20));
    let r = env.local(Method::POST, &undo, Some(ask.clone())).await;
    assert_eq!(r.json["error"]["reason"], "quota", "{}", r.json);
    let last = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(
        last.json, done,
        "the restore it undoes is the last one again"
    );
    let r = env.local(Method::POST, &undo, Some(ask)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["undoes"], done["id"]);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

/// A restore whose snapshot was removed just after the request does not hold back the next
/// one either.
#[tokio::test]
async fn a_restore_of_a_snapshot_just_removed_does_not_count_toward_the_rate() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    let second = point(&env).await;
    remember(&env, "third").await;
    saved(&env).await;
    let path = env
        .backend
        .store_dir(env.personal)
        .join(format!("{first}.kgs"));
    // Removed between the request's checks and its own listing.
    *env.place.after_files.lock().unwrap() = Some(Box::new(move || {
        std::fs::remove_file(path).unwrap();
    }));
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.error(), Code::Conflict, "{}", r.json);
    assert_eq!(r.json["error"]["reason"], "snapshot_gone");
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": second })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

/// Restores the store to its first point and undoes that; returns the restore's ID and
/// the undo route.
async fn restore_and_undo(env: &EdgeEnv) -> (Value, String) {
    remember(env, "first").await;
    let first = point(env).await;
    remember(env, "second").await;
    saved(env).await;
    let r = env
        .local(
            Method::POST,
            &restore_path(env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let id = finished(env).await["id"].clone();
    assert_eq!(summaries(env).await, ["first"]);
    let undo = format!("{}/undo", restore_path(env));
    let r = env
        .local(Method::POST, &undo, Some(json!({ "restore": id })))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["undoes"], id);
    let done = finished(env).await;
    assert_eq!(done["state"], "done", "{done}");
    (id, undo)
}

#[tokio::test]
async fn undo_brings_back_later_writes() {
    let env = env().await;
    restore_and_undo(&env).await;
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

#[tokio::test]
async fn undo_twice_is_refused() {
    let env = env().await;
    let (id, undo) = restore_and_undo(&env).await;
    // Sent again, the undo names a restore that is no longer the last.
    let r = env
        .local(Method::POST, &undo, Some(json!({ "restore": id })))
        .await;
    assert_eq!(r.error(), Code::Conflict);
    assert_eq!(summaries(&env).await, ["first", "second"]);
}

#[tokio::test]
async fn a_waiting_restore_is_cancelled_and_the_store_keeps_its_state() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    saved(&env).await;
    // A restore whose open has not happened yet, on a store that is open.
    let target = Newest::from(first.parse::<SnapshotName>().unwrap());
    let now = env.clock.now();
    env.stores
        .update(env.user, env.personal, |r| {
            let ask = RestoreAsk {
                id: Uuid::now_v7(),
                target,
                by: Actor::Local,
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
    assert_eq!(env.host.store_status(env.personal).state, StoreState::Ready);
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "waiting", "{}", r.json);
    let r = env.local(Method::DELETE, &restore_path(&env), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json);
    // A park the closes for the restore asked for is taken back: one that fails would
    // otherwise get the container stopped with its unsaved changes.
    assert_eq!(env.place.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.json["state"], "cancelled", "{}", r.json);
    assert!(r.json["finishedAt"].is_string(), "{}", r.json);
    // The store was closed, so a load already under way is dropped; it opens from its
    // newest, as it was.
    assert_ne!(env.host.store_status(env.personal).state, StoreState::Ready);
    assert_eq!(summaries(&env).await, ["first", "second"]);
    let r = env.local(Method::DELETE, &restore_path(&env), None).await;
    assert_eq!(r.error(), Code::Conflict, "nothing left to cancel");
}

#[tokio::test]
async fn a_restore_whose_key_is_gone_fails_and_the_store_opens_from_its_newest() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    remember(&env, "second").await;
    let second = saved(&env).await;
    // A restore moves the store to generation 2: its newest no longer needs generation 1.
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(finished(&env).await["state"], "done");
    env.clock.advance(6 * MINUTE);
    *env.keys.gone.lock().unwrap() = Some(1);
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": second })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let done = finished(&env).await;
    assert_eq!(
        (&done["state"], &done["reason"]),
        (&json!("failed"), &json!("key_unavailable")),
        "{done}"
    );
    assert_eq!(summaries(&env).await, ["first"], "never left locked");
}

#[tokio::test]
async fn a_cancel_with_nothing_to_cancel_and_a_missing_target_are_refused() {
    let env = env().await;
    remember(&env, "first").await;
    saved(&env).await;
    let r = env.local(Method::DELETE, &restore_path(&env), None).await;
    assert_eq!(r.error(), Code::Conflict, "nothing to cancel");
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": "0000000009-0000000009" })),
        )
        .await;
    assert_eq!(r.error(), Code::NotFound);
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "at": "2001-01-01T00:00:00Z" })),
        )
        .await;
    assert_eq!(r.error(), Code::NotFound);
    assert!(
        r.json["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("The oldest snapshot is from "),
        "{}",
        r.json
    );
    let r = env.local(Method::GET, &restore_path(&env), None).await;
    assert_eq!(r.error(), Code::NotFound);
}

#[tokio::test]
async fn a_restore_by_time_picks_the_newest_snapshot_at_or_before_it() {
    let env = env().await;
    remember(&env, "first").await;
    let first = point(&env).await;
    env.clock.advance(2 * HOUR);
    remember(&env, "second").await;
    saved(&env).await;
    let taken = item(&env, &first).await.unwrap()["takenAt"].clone();
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "at": taken, "dryRun": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["target"]["snapshot"], first);
}

#[tokio::test]
async fn a_waiting_change_does_not_hide_a_complete_restore_point() {
    use std::time::UNIX_EPOCH;

    let env = env().await;
    remember(&env, "complete").await;
    let complete: SnapshotName = saved(&env).await.parse().unwrap();
    let dir = env.backend.store_dir(env.personal);
    let waiting = SnapshotFile {
        name: SnapshotName::new(complete.generation() + 1, 2).unwrap(),
        prev: Some(SnapshotName::new(complete.generation() + 1, 1).unwrap()),
    };
    let waiting_path = dir.join(waiting.file_name());
    std::fs::write(&waiting_path, b"waiting for its predecessor").unwrap();
    let age = 48 * HOUR;
    for (path, at) in [
        (dir.join(complete.file_name()), env.clock.now() - age),
        (waiting_path.clone(), env.clock.now() - age + 1000),
    ] {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(at.try_into().unwrap()))
            .unwrap();
    }

    thin(&env).await;
    assert!(waiting_path.exists(), "a window winner waits past 24 hours");
    let waiting_id = waiting.name.to_string();
    let entry = item(&env, &waiting_id).await.unwrap();
    assert_eq!(entry["retainedBecause"], json!(["waiting"]));
    let at = entry["takenAt"].clone();
    let uri = restore_path(&env);
    for dry_run in [true, false] {
        let r = env
            .local(
                Method::POST,
                &uri,
                Some(json!({ "snapshot": waiting_id, "dryRun": dry_run })),
            )
            .await;
        assert_eq!(r.error(), Code::NotFound);
        assert_eq!(r.json["error"]["message"], "No such snapshot");
    }
    let r = env
        .local(
            Method::POST,
            &uri,
            Some(json!({ "at": at, "dryRun": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["target"]["snapshot"], complete.to_string());

    let r = env
        .local(Method::POST, &uri, Some(json!({ "at": at })))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["target"]["snapshot"], complete.to_string());
    assert_eq!(finished(&env).await["state"], "done");
    env.clock.advance(7 * 24 * HOUR);
    thin(&env).await;
    assert!(!waiting_path.exists(), "the retention window has ended");
}

#[tokio::test]
async fn only_the_three_newest_before_restore_snapshots_are_held() {
    let env = env().await;
    remember(&env, "first").await;
    let first = saved(&env).await;
    patch(&env, &first, json!({ "kept": true })).await;
    for i in 0..4 {
        remember(&env, &format!("write {i}")).await;
        saved(&env).await;
        let r = env
            .local(
                Method::POST,
                &restore_path(&env),
                Some(json!({ "snapshot": first })),
            )
            .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{i}: {}", r.json);
        assert_eq!(finished(&env).await["state"], "done");
        env.clock.advance(11 * MINUTE);
    }
    let before: Vec<Value> = list(&env).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "before_restore")
        .cloned()
        .collect();
    assert_eq!(before.len(), 3, "{before:?}");
}

#[tokio::test]
async fn a_restore_over_a_forget_needs_the_tick_and_brings_the_memory_back() {
    let env = env().await;
    let gone = remember(&env, "the marker").await;
    let first = saved(&env).await;
    let r = env
        .local(Method::DELETE, &format!("/v1/memories/{gone}"), None)
        .await;
    assert!(r.status.is_success(), "{}", r.json);
    saved(&env).await;
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first })),
        )
        .await;
    assert_eq!(r.error(), Code::Conflict);
    assert_eq!(r.json["error"]["reason"], "would_undo_forget");
    assert_eq!(item(&env, &first).await.unwrap()["holdsForgotten"], true);
    let pending = &list(&env).await["pendingForget"];
    assert_eq!(pending["estimated"], false, "{pending}");
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({ "snapshot": first, "undoForgets": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["bringsBackForgotten"], true);
    assert_eq!(finished(&env).await["state"], "done");
    assert_eq!(summaries(&env).await, ["the marker"]);
}

#[tokio::test]
async fn the_list_labels_each_point_and_refuses_a_bad_hour() {
    let env = env().await;
    remember(&env, "one").await;
    saved(&env).await;
    let r = env
        .local(
            Method::GET,
            &format!("{}?hour=nonsense", snapshots(&env)),
            None,
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument);
    let listed = list(&env).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed["folded"], json!([]));
    assert_eq!(listed["items"][0]["storage"]["kind"], "full");
    assert_eq!(listed["items"][0]["retainedBecause"], json!(["newest"]));
    let id = Newest::from(
        listed["items"][0]["id"]
            .as_str()
            .unwrap()
            .parse::<SnapshotName>()
            .unwrap(),
    );
    assert_eq!(id.generation, 1);
}

/// Snapshot now with an API key on the route with no store ID: keys and access tokens hold
/// at most 5 of the manual snapshots, and a sixth replaces the oldest of theirs, which goes
/// back to thinning. A person's manual snapshot is never replaced.
#[tokio::test]
async fn a_keys_sixth_manual_snapshot_replaces_its_oldest() {
    use support::edge::fixed;
    let env = env().await;
    let (key, _) = env
        .key(env.personal, json!(["memory:read", "memory:write"]), 90)
        .await;
    remember(&env, "by a person").await;
    let person = snapshot_now(&env, json!({})).await;
    assert_eq!(person.status, StatusCode::CREATED, "{}", person.json);
    let person = person.json["id"].as_str().unwrap().to_owned();
    env.clock.advance(MINUTE + 1);
    let mut made = Vec::new();
    for i in 0..6 {
        remember(&env, &format!("memory {i}")).await;
        let r = env
            .bearer(
                fixed(),
                &key,
                Method::POST,
                "/v1/snapshots",
                Some(json!({})),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{i}: {}", r.json);
        assert_eq!(r.json["createdBy"]["kind"], "key");
        made.push(r.json["id"].as_str().unwrap().to_owned());
        env.clock.advance(MINUTE + 1);
    }
    let listed = list(&env).await;
    let mut manual: Vec<String> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "manual")
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect();
    manual.sort();
    let mut want: Vec<String> = made[1..].to_vec();
    want.push(person);
    want.sort();
    assert_eq!(manual, want);
    assert_eq!(listed["limits"]["manual"], 6);
    // The replaced one is an ordinary snapshot again.
    assert!(
        item(&env, &made[0])
            .await
            .is_none_or(|s| s["kind"] == "automatic")
    );
}

/// An app's key on every snapshot route with no store ID, walked from the real routes,
/// naming the owner's personal store by the header or by the parameter: refused, and the
/// personal store is not touched.
#[tokio::test]
async fn an_app_key_naming_another_store_is_refused_on_every_snapshot_route() {
    use knoggin_http::edge::access::SELECTED_HERE;
    use knoggin_http::testing::{allowed_methods, route_patterns};
    use support::edge::fixed;

    let env = env().await;
    let app = env.app("Work").await;
    let (key, _) = env
        .key(
            app,
            json!(["memory:read", "memory:write", "snapshots:manage"]),
            90,
        )
        .await;
    remember(&env, "personal").await;
    let newest = saved(&env).await;
    let personal = env.personal.to_string();
    let auth = format!("Bearer {key}");
    let patterns = route_patterns(&env.app);
    let mut walked = 0;
    for pattern in SELECTED_HERE {
        assert!(patterns.iter().any(|p| p == pattern), "{pattern}");
        let path = pattern.replace("{snapshotId}", &newest);
        let r = env.bearer(fixed(), &key, Method::TRACE, &path, None).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{pattern}");
        for method in allowed_methods(&r.headers) {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let body = match method {
                Method::POST if pattern.ends_with("/undo") => {
                    Some(json!({ "restore": Uuid::now_v7() }))
                }
                Method::POST if *pattern == "/v1/restore" => Some(json!({ "snapshot": newest })),
                Method::POST => Some(json!({})),
                Method::PATCH => Some(json!({ "kept": true })),
                _ => None,
            };
            let by_header = env
                .call(
                    fixed(),
                    method.clone(),
                    &path,
                    body.clone(),
                    &[("authorization", &auth), ("knoggin-store", &personal)],
                )
                .await;
            assert_eq!(
                by_header.error(),
                Code::InvalidArgument,
                "{method} {path}: {}",
                by_header.json
            );
            let by_param = env
                .call(
                    fixed(),
                    method.clone(),
                    &format!("{path}?store={personal}"),
                    body,
                    &[("authorization", &auth)],
                )
                .await;
            assert!(
                by_param.status.is_client_error() && by_param.status != StatusCode::NOT_FOUND,
                "{method} {path}: {}",
                by_param.json
            );
            walked += 1;
        }
    }
    assert_eq!(walked, 8, "every method of every route");
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert!(record.marks.is_empty(), "{:?}", record.marks);
    assert_eq!((record.restore, record.last_restore), (None, None));
}

/// What each key permission may do on the routes with no store ID: any key lists, a key
/// that writes takes a snapshot, and only `snapshots:manage` keeps, deletes and restores. A
/// key never brings forgotten memories back, whatever its permissions.
#[tokio::test]
async fn each_key_permission_reaches_its_own_snapshot_actions() {
    use support::edge::fixed;
    let env = env().await;
    let p = env.personal;
    let (read, _) = env.key(p, json!(["memory:read"]), 90).await;
    let (write, _) = env.key(p, json!(["memory:read", "memory:write"]), 90).await;
    let (manage, _) = env
        .key(
            p,
            json!(["snapshots:manage", "memory:write", "memory:read"]),
            90,
        )
        .await;
    // Managing snapshots needs writing.
    let r = env
        .local(
            Method::POST,
            &format!("/v1/stores/{p}/keys"),
            Some(json!({ "name": "odd", "permissions": ["memory:read", "snapshots:manage"] })),
        )
        .await;
    assert_eq!(r.error(), Code::InvalidArgument, "{}", r.json);
    let call = |key: &str, method: Method, path: &str, body: Option<Value>| {
        let key = key.to_owned();
        let path = path.to_owned();
        let env = &env;
        async move { env.bearer(fixed(), &key, method, &path, body).await }
    };
    let first = remember(&env, "first").await;
    let before = saved(&env).await;
    for key in [&read, &write, &manage] {
        let r = call(key, Method::GET, "/v1/snapshots", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    let r = call(&read, Method::POST, "/v1/snapshots", Some(json!({}))).await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    let r = call(&write, Method::POST, "/v1/snapshots", Some(json!({}))).await;
    assert!(r.status.is_success(), "{}", r.json);
    for key in [&read, &write] {
        for (method, path, body) in [
            (
                Method::PATCH,
                format!("/v1/snapshots/{before}"),
                Some(json!({ "kept": true })),
            ),
            (Method::DELETE, format!("/v1/snapshots/{before}"), None),
            (
                Method::POST,
                "/v1/snapshots".to_owned(),
                Some(json!({ "keep": true })),
            ),
            (
                Method::POST,
                "/v1/restore".to_owned(),
                Some(json!({ "snapshot": before })),
            ),
            (Method::DELETE, "/v1/restore".to_owned(), None),
        ] {
            let r = call(key, method.clone(), &path, body).await;
            assert_eq!(r.error(), Code::PermissionDenied, "{method} {path}");
        }
    }
    let r = call(
        &manage,
        Method::PATCH,
        &format!("/v1/snapshots/{before}"),
        Some(json!({ "kept": true })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["keptBy"]["kind"], "key");
    // A forget, then a restore to before it: a person may, with the tick; a key never.
    env.clock.advance(MINUTE + 1);
    remember(&env, "second").await;
    let r = env
        .local(Method::DELETE, &format!("/v1/memories/{first}"), None)
        .await;
    assert!(r.status.is_success(), "{}", r.json);
    saved(&env).await;
    for key in [&read, &write, &manage] {
        for (path, body) in [
            (
                "/v1/restore",
                json!({ "snapshot": before, "undoForgets": true }),
            ),
            (
                "/v1/restore/undo",
                json!({ "restore": Uuid::now_v7(), "undoForgets": true }),
            ),
        ] {
            let r = call(key, Method::POST, path, Some(body)).await;
            assert_eq!(r.error(), Code::PermissionDenied, "{path}: {}", r.json);
        }
    }
    // Without the tick the manage key is refused as a person would be.
    let r = call(
        &manage,
        Method::POST,
        "/v1/restore",
        Some(json!({ "snapshot": before })),
    )
    .await;
    assert_eq!(r.error(), Code::PermissionDenied, "{}", r.json);
    let record = env.stores.get(p).await.unwrap().unwrap().value;
    assert_eq!((record.restore, record.last_restore), (None, None));
    // A restore to a snapshot after the forget is the manage key's to ask.
    let after = point(&env).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "third").await;
    saved(&env).await;
    let r = call(
        &manage,
        Method::POST,
        "/v1/restore",
        Some(json!({ "snapshot": after })),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert_eq!(r.json["requestedBy"]["kind"], "key");
    let r = call(&read, Method::GET, "/v1/restore", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
}

async fn scope_call(env: &EdgeEnv, method: Method, path: &str, body: Option<Value>) -> Resp {
    env.local(method, &format!("/v1/account/{path}"), body)
        .await
}

async fn finished_scope(env: &EdgeEnv, collection: &str, id: &Value) -> Value {
    let path = format!("{collection}/{}", id.as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let result = scope_call(env, Method::GET, &path, None).await;
            assert_eq!(result.status, StatusCode::OK, "{}", result.json);
            if result.json["state"] != "running" {
                assert_eq!(result.json["state"], "done", "{}", result.json);
                return result.json;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn take_set(env: &EdgeEnv, keep: bool) -> Value {
    let r = scope_call(env, Method::POST, "snapshots", Some(json!({"keep": keep}))).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    finished_scope(env, "snapshots", &r.json["id"]).await
}

async fn set_preview(env: &EdgeEnv, set: &Value) -> Value {
    let r = scope_call(
        env,
        Method::POST,
        "restores",
        Some(json!({"set": set, "dryRun": true})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["state"], "done");
    r.json
}

#[tokio::test]
async fn two_sets_on_an_idle_store_survive_deleting_one() {
    let env = EdgeEnv::clocked(|c| c.kept_snapshots_per_store = 1).await;
    remember(&env, "one").await;
    let point = saved(&env).await;
    let timed = take_set(&env, false).await;
    assert_eq!(timed["stores"], 1, "{timed}");
    assert_eq!(list(&env).await["limits"]["kept"], 0);
    let record = || async { env.stores.get(env.personal).await.unwrap().unwrap().value };
    assert_eq!(record().await.kept_bytes, 0);
    assert_eq!(item(&env, &point).await.unwrap()["kept"], false);
    env.clock.advance(MINUTE + 1);
    let first = take_set(&env, true).await;
    let charged = record().await.kept_bytes;
    assert!(charged > 0);
    env.clock.advance(MINUTE + 1);
    let second = take_set(&env, true).await;
    assert_eq!(first["stores"], 1);
    assert_eq!(second["failed"], 0);
    assert_eq!(second["stores"], 1);
    assert_eq!(record().await.kept_bytes, charged);
    assert_eq!(list(&env).await["limits"]["kept"], 1);
    assert_eq!(
        item(&env, &point).await.unwrap()["setIds"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let remove = scope_call(
        &env,
        Method::DELETE,
        &format!("snapshots/{}", first["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(remove.status, StatusCode::NO_CONTENT, "{}", remove.json);
    let row = item(&env, &point).await.unwrap();
    assert_eq!(row["setIds"], json!([timed["id"], second["id"]]));
    assert_eq!(row["kept"], true);
    assert_eq!(record().await.kept_bytes, charged);

    assert_eq!(
        patch(&env, &point, json!({"kept": true})).await.status,
        StatusCode::OK
    );
    let remove = scope_call(
        &env,
        Method::DELETE,
        &format!("snapshots/{}", second["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(remove.status, StatusCode::NO_CONTENT);
    assert_eq!(
        record().await.kept_bytes,
        charged,
        "the independent keep remains charged"
    );
    assert_eq!(item(&env, &point).await.unwrap()["kept"], true);
    let remove = scope_call(
        &env,
        Method::DELETE,
        &format!("snapshots/{}", timed["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(remove.status, StatusCode::NO_CONTENT);
    assert_eq!(record().await.kept_bytes, charged);
}

#[tokio::test]
async fn a_run_without_a_preview_is_refused() {
    let env = env().await;
    let r = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({"at": "2026-01-01T12:00:00Z"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.json);
    assert_eq!(r.json["error"]["field"], "preview");
}

#[tokio::test]
async fn a_changed_pick_is_skipped() {
    let env = env().await;
    remember(&env, "before").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["totals"]["unchanged"], 1);
    env.clock.advance(MINUTE + 1);
    remember(&env, "after").await;
    saved(&env).await;
    let r = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({"set": set["id"], "preview": preview["id"]})),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let done = finished_scope(&env, "restores", &r.json["id"]).await;
    assert_eq!(
        done["totals"]["skippedByReason"]["changed_since_preview"],
        1
    );
    assert_eq!(summaries(&env).await, ["after", "before"]);
}

#[tokio::test]
async fn a_scope_restore_skips_stores_that_would_undo_a_forget() {
    let env = env().await;
    let memory = remember(&env, "forgotten").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    let r = env
        .local(Method::DELETE, &format!("/v1/memories/{memory}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["deleted"], true);
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(
        preview["totals"]["skippedByReason"]["would_undo_forget"], 1,
        "{preview}"
    );
    assert_eq!(preview["stores"][0]["bringsBackForgotten"], true);
}

#[tokio::test]
async fn rights_are_checked_per_store_at_run_time() {
    let env = env().await;
    let app = env.app("Team notes").await;
    let write = env
        .call(
            Arrival::Socket,
            Method::POST,
            "/v1/memories",
            Some(json!({"summary":"before"})),
            &[("Knoggin-Store", &app.to_string())],
        )
        .await;
    assert_eq!(write.status, StatusCode::CREATED);
    env.host.save(app).await.unwrap();
    env.backend.flush_store(app).await.unwrap();
    let set = take_set(&env, true).await;
    assert_eq!(set["stores"], 1, "{set}");
    env.clock.advance(MINUTE + 1);
    let write = env
        .call(
            Arrival::Socket,
            Method::POST,
            "/v1/memories",
            Some(json!({"summary":"after"})),
            &[("Knoggin-Store", &app.to_string())],
        )
        .await;
    assert_eq!(write.status, StatusCode::CREATED);
    env.host.save(app).await.unwrap();
    env.backend.flush_store(app).await.unwrap();
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["totals"]["ready"], 1, "{preview}");
    env.stores
        .update(env.user, app, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let r = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({"set": set["id"], "preview": preview["id"]})),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let done = finished_scope(&env, "restores", &r.json["id"]).await;
    assert_eq!(
        done["totals"]["skippedByReason"]["changed_since_preview"], 1,
        "{done}"
    );
    assert!(
        env.stores
            .get(app)
            .await
            .unwrap()
            .unwrap()
            .value
            .last_restore
            .is_none()
    );
    let list = scope_call(&env, Method::GET, "snapshots", None).await;
    assert!(
        list.json["stores"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["storeId"] == json!(app) && row["shared"] == true)
    );
}

#[tokio::test]
async fn scope_undo_leaves_a_store_restored_again_even_to_the_same_point() {
    let env = env().await;
    remember(&env, "early").await;
    let point = saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "later").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["totals"]["ready"], 1, "{preview}");
    let body = json!({"set": set["id"], "preview": preview["id"]});
    let r = scope_call(&env, Method::POST, "restores", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let done = finished_scope(&env, "restores", &r.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    let again = scope_call(&env, Method::POST, "restores", Some(body)).await;
    assert_eq!(again.json["id"], done["id"]);
    env.clock.advance(10 * MINUTE);
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({"snapshot": point})),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let last = finished(&env).await;
    let r = scope_call(
        &env,
        Method::POST,
        &format!("restores/{}/undo", done["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let undo = finished_scope(&env, "restores", &r.json["id"]).await;
    assert_eq!(
        undo["totals"]["skippedByReason"]["restored_again"], 1,
        "{undo}"
    );
    assert_eq!(finished(&env).await["id"], last["id"]);
}

#[tokio::test]
async fn an_interrupted_scope_restore_reuses_its_committed_store_results() {
    use knoggin_state::snapshots::{JobState, SnapshotScope, SnapshotScopes};

    let env = env().await;
    remember(&env, "older").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "newer").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    let body = json!({"set": set["id"], "preview": preview["id"]});
    let first = scope_call(&env, Method::POST, "restores", Some(body.clone())).await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    let done = finished_scope(&env, "restores", &first.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");

    let scopes = SnapshotScopes::new(env.db.clone(), env.fields.clone());
    let scope = SnapshotScope::User(env.user);
    let id = done["id"].as_str().unwrap().parse().unwrap();
    let stored = scopes.restore(scope, id).await.unwrap().unwrap();
    let mut interrupted = stored.value.clone();
    interrupted.state = JobState::Running;
    interrupted.finished_ms = None;
    interrupted.totals = Default::default();
    scopes
        .save_restore(&interrupted, Some(&stored))
        .await
        .unwrap();
    env.clock.advance(MINUTE + 1);
    let status = scope_call(&env, Method::GET, &format!("restores/{id}"), None).await;
    assert_eq!(status.json["state"], "interrupted");
    let child_before = finished(&env).await["id"].clone();

    let resumed = scope_call(&env, Method::POST, "restores", Some(body)).await;
    assert_eq!(resumed.status, StatusCode::ACCEPTED, "{}", resumed.json);
    assert_eq!(resumed.json["id"], done["id"]);
    let completed = finished_scope(&env, "restores", &resumed.json["id"]).await;
    assert_eq!(completed["totals"]["restored"], 1);
    assert_eq!(finished(&env).await["id"], child_before);
}

async fn paused_scope_env() -> (EdgeEnv, Arc<Mutex<Option<WritePause>>>) {
    paused_scope_env_over(None).await
}

async fn paused_scope_env_over(
    writes: Option<Arc<SerialWrites>>,
) -> (EdgeEnv, Arc<Mutex<Option<WritePause>>>) {
    let pause = Arc::new(Mutex::new(None));
    let env = EdgeEnv::clocked_over(
        |_| {},
        |inner| {
            let db = PausingDb {
                inner,
                pause: pause.clone(),
            };
            match writes {
                Some(writes) => Arc::new(SerialWriteDb { db, writes }),
                None => Arc::new(db),
            }
        },
    )
    .await;
    (env, pause)
}

#[derive(Clone, Copy)]
enum PendingRace {
    Heartbeat,
    Takeover,
    LockedHeartbeat,
}

async fn pending_scope_child(undo: bool, race: PendingRace) {
    use knoggin_state::snapshots::{SnapshotScope, SnapshotScopes};
    use std::sync::atomic::Ordering;

    let serial =
        matches!(race, PendingRace::LockedHeartbeat).then(|| Arc::new(SerialWrites::default()));
    let (env, pause) = paused_scope_env_over(serial.clone()).await;
    remember(&env, "in the set").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "after the set").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    let body = json!({"set": set["id"], "preview": preview["id"]});
    let (path, request, original_child) = if undo {
        let run = scope_call(&env, Method::POST, "restores", Some(body)).await;
        assert_eq!(run.status, StatusCode::ACCEPTED);
        let done = finished_scope(&env, "restores", &run.json["id"]).await;
        assert_eq!(done["totals"]["restored"], 1, "{done}");
        (
            format!("restores/{}/undo", done["id"].as_str().unwrap()),
            None,
            serde_json::from_value(finished(&env).await["id"].clone()).unwrap(),
        )
    } else {
        ("restores".into(), Some(body), None)
    };

    let first = Arc::new(Mutex::new(ChildAttempt::default()));
    let (reached, resume) = WritePause::arm(
        &pause,
        PauseAt::ObserveScopedChild(env.personal, first.clone()),
    );
    let reply = scope_call(&env, Method::POST, &path, request.clone()).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.json);
    wait_for_write(reached).await;
    let id = serde_json::from_value(reply.json["id"].clone()).unwrap();
    let scopes = SnapshotScopes::new(env.db.clone(), env.fields.clone());
    let scope = SnapshotScope::User(env.user);
    let before = scopes.restore(scope, id).await.unwrap().unwrap();
    let first_child = first.lock().unwrap().id.unwrap();

    let child_id = if matches!(race, PendingRace::Takeover) {
        let winner = Arc::new(Mutex::new(ChildAttempt::default()));
        let (won, proceed) = WritePause::arm(
            &pause,
            PauseAt::ObserveScopedChild(env.personal, winner.clone()),
        );
        env.clock.advance(MINUTE + 1);
        let retry = scope_call(&env, Method::POST, &path, request.clone()).await;
        assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.json);
        assert_eq!(retry.json["id"], reply.json["id"]);
        wait_for_write(won).await;
        let current = scopes.restore(scope, id).await.unwrap().unwrap();
        assert_ne!(current.value.worker, before.value.worker);

        resume.send(()).unwrap();
        for _ in 0..50 {
            if first.lock().unwrap().committed.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(first.lock().unwrap().committed, Some(false));
        assert!(scopes.pick(id, env.personal).await.unwrap().is_none());
        let winner_id = winner.lock().unwrap().id.unwrap();
        assert_ne!(winner_id, first_child);
        proceed.send(()).unwrap();
        winner_id
    } else {
        tokio::time::pause();
        let requested = || {
            serial
                .as_ref()
                .unwrap()
                .running_headers
                .load(Ordering::SeqCst)
        };
        let writes_before = serial.as_ref().map(|_| requested());
        env.clock.advance(11_000);
        tokio::time::advance(Duration::from_secs(11)).await;
        let mut beat = scopes.restore(scope, id).await.unwrap().unwrap();
        for _ in 0..50 {
            if writes_before.map_or(beat.version > before.version, |n| requested() > n) {
                break;
            }
            tokio::task::yield_now().await;
            beat = scopes.restore(scope, id).await.unwrap().unwrap();
        }
        tokio::time::resume();
        if let Some(n) = writes_before {
            assert!(requested() > n, "the heartbeat is queued behind the child");
            assert_eq!(beat.version, before.version);
        } else {
            assert!(beat.version > before.version);
            assert!(beat.value.heartbeat_ms > before.value.heartbeat_ms);
        }
        assert_eq!(beat.value.worker, before.value.worker);
        resume.send(()).unwrap();
        first_child
    };

    let done = finished_scope(&env, "restores", &reply.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    let pick = scopes.pick(id, env.personal).await.unwrap().unwrap();
    assert_eq!(pick.restore, Some(child_id));
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    let child = record.last_restore.unwrap();
    assert_eq!(child.id, child_id);
    assert_eq!(child.undoes, original_child);
    assert_eq!(child.scope_restore, Some(id));
    assert_eq!(child.state, RestoreState::Done);
    let retry = scope_call(&env, Method::POST, &path, request).await;
    assert_eq!(retry.json["id"], reply.json["id"]);
    assert_eq!(finished(&env).await["id"], json!(child_id));
}

#[tokio::test]
async fn a_heartbeat_does_not_fence_the_workers_own_execute_or_undo() {
    pending_scope_child(false, PendingRace::Heartbeat).await;
    pending_scope_child(true, PendingRace::Heartbeat).await;
}

#[tokio::test]
async fn a_takeover_fences_the_old_pending_execute_or_undo() {
    pending_scope_child(false, PendingRace::Takeover).await;
    pending_scope_child(true, PendingRace::Takeover).await;
}

#[tokio::test]
async fn a_heartbeat_keeps_polling_a_child_that_holds_the_state_write_lock() {
    pending_scope_child(false, PendingRace::LockedHeartbeat).await;
    pending_scope_child(true, PendingRace::LockedHeartbeat).await;
}

#[tokio::test]
async fn a_set_keeper_removed_at_the_store_write_cannot_authorize_a_restore() {
    let (env, pause) = paused_scope_env().await;
    remember(&env, "kept in a set").await;
    let old = saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "newer").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["totals"]["ready"], 1, "{preview}");
    let (reached, resume) = WritePause::arm(&pause, PauseAt::BeforeScopedChild(env.personal));
    let run = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "preview": preview["id"]
        })),
    )
    .await;
    assert_eq!(run.status, StatusCode::ACCEPTED, "{}", run.json);
    wait_for_write(reached).await;
    let path = format!("snapshots/{}", set["id"].as_str().unwrap());
    let removed = scope_call(&env, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.json);
    assert!(
        env.backend
            .files(env.personal)
            .await
            .unwrap()
            .iter()
            .any(|row| row.name.to_string() == old)
    );
    resume.send(()).unwrap();
    let done = finished_scope(&env, "restores", &run.json["id"]).await;
    assert_eq!(
        done["totals"]["skippedByReason"]["changed_since_preview"], 1,
        "{done}"
    );
    assert!(
        env.stores
            .get(env.personal)
            .await
            .unwrap()
            .unwrap()
            .value
            .last_restore
            .is_none()
    );
}

#[tokio::test]
async fn confirmed_forget_restore_resumes_the_same_eager_child_after_preview_expiry() {
    let (env, pause) = paused_scope_env().await;
    let memory = remember(&env, "forgotten").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    let r = env
        .local(Method::DELETE, &format!("/v1/memories/{memory}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    saved(&env).await;
    env.host.close(env.personal).await.unwrap();
    let preview = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "dryRun": true, "undoForgets": true
        })),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.json);
    assert_eq!(preview.json["totals"]["ready"], 1);
    assert_eq!(preview.json["stores"][0]["bringsBackForgotten"], true);
    let other_preview = set_preview(&env, &set["id"]).await;
    let stale_set = Uuid::now_v7();
    let at = env.clock.now();
    env.stores
        .update(env.user, env.personal, |r| {
            r.keep(
                r.newest.unwrap(),
                Keeper {
                    by: KeeperId::Set(stale_set),
                    operator: false,
                    at_ms: at,
                    until_ms: Some(at + 1),
                    request_id: None,
                },
                0,
                at,
            )
            .unwrap();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let charge = env
        .stores
        .get(env.personal)
        .await
        .unwrap()
        .unwrap()
        .value
        .kept_bytes;
    env.clock.advance(1);
    let (reached, resume) = WritePause::arm(&pause, PauseAt::AfterScopedChild(env.personal));
    let body = json!({"set": set["id"], "preview": preview.json["id"], "undoForgets": true});
    let first = scope_call(&env, Method::POST, "restores", Some(body.clone())).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.json);
    wait_for_write(reached).await;
    let record = || async { env.stores.get(env.personal).await.unwrap().unwrap().value };
    let admitted = record().await;
    assert_eq!(admitted.kept_bytes, charge);
    assert!(
        !admitted
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| k.by == KeeperId::Set(stale_set))
    );
    let child = record().await.last_restore.unwrap();
    assert_eq!(child.state, RestoreState::Waiting);
    assert!(child.undo_forgets);
    env.clock.advance(HOUR + 1);
    let refused = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "preview": other_preview["id"]
        })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.json);
    let altered = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "preview": preview.json["id"]
        })),
    )
    .await;
    assert_eq!(altered.error(), Code::InvalidArgument, "{}", altered.json);
    let retry = scope_call(&env, Method::POST, "restores", Some(body)).await;
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.json);
    assert_eq!(retry.json["id"], first.json["id"]);
    let done = finished_scope(&env, "restores", &retry.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    let finished_child = record().await.last_restore.unwrap();
    assert_eq!(
        (finished_child.id, finished_child.state),
        (child.id, RestoreState::Done)
    );
    resume.send(()).unwrap();
}

#[tokio::test]
async fn interrupted_scope_undo_reuses_its_child_and_leaves_a_later_restore_alone() {
    let (env, pause) = paused_scope_env().await;
    remember(&env, "earlier").await;
    let older = saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "later").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    let run = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "preview": preview["id"]
        })),
    )
    .await;
    let done = finished_scope(&env, "restores", &run.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1);
    let path = format!("restores/{}/undo", done["id"].as_str().unwrap());
    let (reached, resume) = WritePause::arm(&pause, PauseAt::AfterScopedChild(env.personal));
    let first = scope_call(&env, Method::POST, &path, None).await;
    wait_for_write(reached).await;
    let record = || async { env.stores.get(env.personal).await.unwrap().unwrap().value };
    let child = record().await.last_restore.unwrap();
    assert_eq!(child.state, RestoreState::Waiting);
    assert!(child.undoes.is_some());
    env.clock.advance(HOUR + 1);
    let retry = scope_call(&env, Method::POST, &path, None).await;
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.json);
    assert_eq!(retry.json["id"], first.json["id"]);
    let done = finished_scope(&env, "restores", &retry.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    let finished_child = record().await.last_restore.unwrap();
    assert_eq!(
        (finished_child.id, finished_child.state),
        (child.id, RestoreState::Done)
    );
    resume.send(()).unwrap();
    env.clock.advance(10 * MINUTE);
    let r = env
        .local(
            Method::POST,
            &restore_path(&env),
            Some(json!({"snapshot": older})),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    let unrelated = finished(&env).await;
    let again = scope_call(&env, Method::POST, &path, None).await;
    assert_eq!(again.json["id"], first.json["id"]);
    assert_eq!(finished(&env).await["id"], unrelated["id"]);
}

#[tokio::test]
async fn a_metadata_edit_preserves_an_interrupted_set_promotion_for_release() {
    use knoggin_state::snapshots::{SetState, SnapshotScope, SnapshotScopes};
    let (env, pause) = paused_scope_env().await;
    remember(&env, "set point").await;
    saved(&env).await;
    let set = take_set(&env, false).await;
    let id: Uuid = set["id"].as_str().unwrap().parse().unwrap();
    let path = format!("/v1/account/snapshots/{id}");
    let (reached, resume) = WritePause::arm(&pause, PauseAt::BeforeSetProgress(id));
    // Release the initial Editing header, then stop the next write after keeper promotion.
    let (promote, ()) = tokio::join!(
        env.local(Method::PATCH, &path, Some(json!({"kept": true}))),
        async {
            wait_for_write(reached).await;
            let (reached, finish) = WritePause::arm(&pause, PauseAt::BeforeSetProgress(id));
            resume.send(()).unwrap();
            wait_for_write(reached).await;
            let scopes = SnapshotScopes::new(env.db.clone(), env.fields.clone());
            let scope = SnapshotScope::User(env.user);
            let pending = scopes.set(scope, id).await.unwrap().unwrap();
            assert_eq!(pending.value.state, SetState::Editing);
            assert_eq!(pending.value.pending_keep, Some(true));
            let r = env.stores.get(env.personal).await.unwrap().unwrap().value;
            assert!(
                r.marks
                    .iter()
                    .flat_map(|m| &m.keepers)
                    .any(|k| k.by == KeeperId::Set(id) && k.until_ms.is_none())
            );

            env.clock.advance(5 * MINUTE + 1);
            let edited = env
                .local(
                    Method::PATCH,
                    &path,
                    Some(json!({"name": "Renamed in recovery"})),
                )
                .await;
            assert_eq!(edited.status, StatusCode::OK, "{}", edited.json);
            assert_eq!(edited.json["state"], "interrupted");
            assert_eq!(edited.json["pendingKeep"], true);
            assert_eq!(edited.json["name"], "Renamed in recovery");
            finish.send(()).unwrap();
        },
    );
    assert_ne!(promote.status, StatusCode::OK);
    env.clock.advance(8 * 24 * HOUR);
    let kept_set = env.local(Method::GET, &path, None).await;
    assert_eq!(kept_set.status, StatusCode::OK, "{}", kept_set.json);
    let released = env
        .local(Method::PATCH, &path, Some(json!({"kept": false})))
        .await;
    assert_eq!(released.status, StatusCode::OK, "{}", released.json);
    assert_eq!(released.json["failed"], 0);
    let r = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(r.kept_bytes, 0);
    assert!(
        !r.marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| k.by == KeeperId::Set(id))
    );
}

#[tokio::test]
async fn a_set_only_keep_is_named_and_a_one_store_release_does_not_claim_it() {
    let env = env().await;
    remember(&env, "set point").await;
    let point = saved(&env).await;
    let set = scope_call(
        &env,
        Method::POST,
        "snapshots",
        Some(json!({
            "name": "Project archive", "keep": true
        })),
    )
    .await;
    let _ = finished_scope(&env, "snapshots", &set.json["id"]).await;
    let path = format!("/v1/stores/{}/snapshots/{point}", env.personal);
    let release = env
        .local(Method::PATCH, &path, Some(json!({"kept": false})))
        .await;
    assert_eq!(release.status, StatusCode::OK, "{}", release.json);
    assert_eq!(release.json["kept"], true);
    assert_eq!(
        release.json["keptBy"],
        json!({"kind": "set", "name": "Project archive"})
    );
    assert_eq!(release.json["canReleaseKeep"], false);
    assert_eq!(release.json["releasedKeep"], false);
    let set_id = set.json["id"].as_str().unwrap();
    let charged_bytes = release.json["restoreBytes"].as_u64().unwrap();
    assert!(charged_bytes > 0);
    let independent = env
        .local(Method::PATCH, &path, Some(json!({"kept": true})))
        .await;
    assert_eq!(independent.json["canReleaseKeep"], true);
    let release = env
        .local(Method::PATCH, &path, Some(json!({"kept": false})))
        .await;
    assert_eq!(release.json["kept"], true);
    assert_eq!(release.json["canReleaseKeep"], false);
    assert_eq!(release.json["releasedKeep"], true);
    assert_eq!(release.json["releaseRemoves"], false);
    assert_eq!(release.json["setIds"], json!([set_id]));
    let record = env.stores.get(env.personal).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, charged_bytes);
    let keepers: Vec<_> = record.marks.iter().flat_map(|m| &m.keepers).collect();
    assert_eq!(keepers.len(), 1);
    assert_eq!(keepers[0].by, KeeperId::Set(set_id.parse().unwrap()));
}

#[tokio::test]
async fn refused_keep_is_not_kept_and_failed_names_are_pageable() {
    let env = EdgeEnv::clocked(|c| c.kept_snapshots_per_store = 0).await;
    remember(&env, "set point").await;
    saved(&env).await;
    for n in 0..101 {
        env.stores
            .create_app(
                env.user,
                knoggin_state::NewStore {
                    id: StoreId::from_uuid(Uuid::now_v7()),
                    name: Sensitive::new(format!("Empty app {n}")),
                },
                env.clock.now(),
            )
            .await
            .unwrap();
    }
    // Wait on the header before asking the API to resolve the names in its first page.
    use knoggin_state::snapshots::{SetState, SnapshotScope, SnapshotScopes};
    let taken = scope_call(
        &env,
        Method::POST,
        "snapshots",
        Some(json!({"keep": false})),
    )
    .await;
    assert_eq!(taken.status, StatusCode::ACCEPTED, "{}", taken.json);
    let id = taken.json["id"].as_str().unwrap().parse().unwrap();
    let scopes = SnapshotScopes::new(env.db.clone(), env.fields.clone());
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let current = scopes
                .set(SnapshotScope::User(env.user), id)
                .await
                .unwrap()
                .unwrap();
            if current.value.state == SetState::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let set = finished_scope(&env, "snapshots", &taken.json["id"]).await;
    assert_eq!(set["failed"], 101, "{set}");
    assert_eq!(set["failedStores"].as_array().unwrap().len(), 100);
    let path = format!("snapshots/{}", set["id"].as_str().unwrap());
    let next = scope_call(
        &env,
        Method::GET,
        &format!(
            "{path}?failureCursor={}",
            set["nextFailureCursor"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.json);
    assert_eq!(next.json["failed"], 101);
    assert_eq!(next.json["failedStores"].as_array().unwrap().len(), 1);
    assert!(next.json["nextFailureCursor"].is_null());
    assert!(
        next.json["failedStores"][0]["name"]
            .as_str()
            .unwrap()
            .starts_with("Empty app ")
    );
    let refused = scope_call(&env, Method::PATCH, &path, Some(json!({"kept": true}))).await;
    assert_eq!(refused.status, StatusCode::OK, "{}", refused.json);
    assert_eq!(refused.json["failed"], 1);
    assert_eq!(refused.json["kept"], false);
    assert_eq!(refused.json["failedStores"][0]["name"], "Personal store");
    assert_eq!(refused.json["failedStores"][0]["reason"], "snapshot_limit");
    assert_ne!(refused.json["failureVersion"], set["failureVersion"]);
    for cursor in [
        set["nextFailureCursor"].as_str().unwrap(),
        set["failedStores"][99]["storeId"].as_str().unwrap(),
    ] {
        let stale = scope_call(
            &env,
            Method::GET,
            &format!("{path}?failureCursor={cursor}"),
            None,
        )
        .await;
        assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.json);
        assert_eq!(stale.json["error"]["reason"], "set_failures_changed");
    }
    let restarted = scope_call(&env, Method::GET, &path, None).await;
    assert_eq!(restarted.json["failed"], 1);
    assert_eq!(restarted.json["failedStores"], refused.json["failedStores"]);
}

#[tokio::test]
async fn interrupted_set_edits_leave_only_the_current_failure_rows() {
    let pause = Arc::new(Mutex::new(None));
    let env = EdgeEnv::clocked_over(
        |c| c.kept_snapshots_per_store = 0,
        |inner| {
            Arc::new(PausingDb {
                inner,
                pause: pause.clone(),
            })
        },
    )
    .await;
    remember(&env, "set point").await;
    saved(&env).await;
    let set = take_set(&env, false).await;
    let id = serde_json::from_value(set["id"].clone()).unwrap();
    let path = format!("snapshots/{id}");
    let failures = format!("set-failures#{}", env.user);
    let rows = || env.db.query(&failures, "", 10, None);
    let mut previous = None;
    for stop in [
        PauseAt::LostSetProgressReply(id),
        PauseAt::FailSetStoreList(env.user),
    ] {
        let (reached, resume) = WritePause::arm(&pause, stop);
        let (reply, ()) = tokio::join!(
            scope_call(&env, Method::PATCH, &path, Some(json!({"kept": true}))),
            async {
                wait_for_write(reached).await;
                let current = rows().await.unwrap();
                assert_eq!(current.len(), 1, "{current:?}");
                assert_eq!(
                    previous.get_or_insert_with(|| current[0].sk.clone()),
                    &current[0].sk
                );
                resume.send(()).unwrap();
            },
        );
        assert_eq!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            reply.json
        );
        env.clock.advance(5 * MINUTE + 1);
        let live = scope_call(&env, Method::GET, &path, None).await;
        assert_eq!(live.json["state"], "interrupted");
        assert_eq!(live.json["failed"], 1);
        assert_eq!(live.json["failedStores"][0]["reason"], "snapshot_limit");
    }
    let done = scope_call(&env, Method::PATCH, &path, Some(json!({"kept": true}))).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.json);
    assert_eq!(done.json["state"], "done");
    assert_eq!(done.json["kept"], false);
    assert_eq!(done.json["failed"], 1);
    assert_eq!(done.json["failedStores"][0]["name"], "Personal store");
    let current = rows().await.unwrap();
    assert_eq!(current.len(), 1);
    assert_ne!(previous.as_ref(), Some(&current[0].sk));
    assert!(current[0].expires_ms.is_some());
    env.clock.advance(8 * 24 * HOUR);
    assert!(rows().await.unwrap().is_empty());
    assert_eq!(
        scope_call(&env, Method::GET, &path, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_kept_sets_failure_rows_remain_until_removal() {
    let env = env().await;
    remember(&env, "kept point").await;
    saved(&env).await;
    let app = env.app("Empty store").await;
    let set = take_set(&env, true).await;
    let path = format!("snapshots/{}", set["id"].as_str().unwrap());
    assert_eq!(set["kept"], true);
    assert_eq!(set["failed"], 1);
    assert_eq!(set["failedStores"][0]["storeId"], json!(app));
    env.clock.advance(8 * 24 * HOUR);
    let later = scope_call(&env, Method::GET, &path, None).await;
    assert_eq!(later.json["failedStores"], set["failedStores"]);
    assert_eq!(
        scope_call(&env, Method::DELETE, &path, None).await.status,
        StatusCode::NO_CONTENT
    );
    let rows = env
        .db
        .query(&format!("set-failures#{}", env.user), "", 10, None)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn an_app_rename_prunes_expired_set_keepers_without_listing_or_recharging() {
    let env = env().await;
    let app = env.app("Before cleanup").await;
    let now = env.clock.now();
    env.stores
        .update(env.user, app, |r| {
            let point = SnapshotName::new(1, 1).unwrap().into();
            r.keep(
                point,
                Keeper {
                    by: KeeperId::Local,
                    operator: false,
                    at_ms: now,
                    until_ms: None,
                    request_id: None,
                },
                20,
                now,
            )
            .unwrap();
            for target in [point, SnapshotName::new(1, 2).unwrap().into()] {
                r.keep(
                    target,
                    Keeper {
                        by: KeeperId::Set(Uuid::now_v7()),
                        operator: false,
                        at_ms: now,
                        until_ms: Some(now + 10),
                        request_id: None,
                    },
                    0,
                    now,
                )
                .unwrap();
            }
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    env.clock.advance(10);
    env.place
        .fail_listing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let renamed = env
        .local(
            Method::PATCH,
            &format!("/v1/stores/{app}"),
            Some(json!({"name":"After cleanup"})),
        )
        .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.json);
    assert!(
        env.place
            .fail_listing
            .load(std::sync::atomic::Ordering::SeqCst)
    );
    let record = env.stores.get(app).await.unwrap().unwrap().value;
    assert_eq!(record.kept_bytes, 20);
    assert_eq!(record.marks.len(), 1);
    assert_eq!(record.marks[0].keepers.len(), 1);
    assert_eq!(record.marks[0].keepers[0].by, KeeperId::Local);
}

#[tokio::test]
async fn a_partial_set_keep_reports_the_refusal_and_preserves_the_success_on_retry() {
    let env = EdgeEnv::clocked(|c| c.kept_snapshots_per_store = 1).await;
    remember(&env, "independently kept").await;
    let old = saved(&env).await;
    let r = env
        .local(
            Method::PATCH,
            &format!("/v1/stores/{}/snapshots/{old}", env.personal),
            Some(json!({"kept": true})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    env.clock.advance(MINUTE + 1);
    remember(&env, "newer point for the set").await;
    saved(&env).await;
    let app = env.app("Notes").await;
    let r = env
        .call(
            Arrival::Socket,
            Method::POST,
            "/v1/memories",
            Some(json!({"summary": "app point"})),
            &[("Knoggin-Store", &app.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    env.host.save(app).await.unwrap();
    env.backend.flush_store(app).await.unwrap();

    let set = take_set(&env, false).await;
    assert_eq!(set["stores"], 2, "{set}");
    let set_id: Uuid = set["id"].as_str().unwrap().parse().unwrap();
    let path = format!("snapshots/{set_id}");
    let mut previous = None;
    for _ in 0..2 {
        let kept = scope_call(&env, Method::PATCH, &path, Some(json!({"kept": true}))).await;
        assert_eq!(kept.status, StatusCode::OK, "{}", kept.json);
        assert_eq!(kept.json["kept"], true);
        assert_eq!(kept.json["failed"], 1);
        assert_eq!(kept.json["failedStores"][0]["storeId"], json!(env.personal));
        let record = env.stores.get(app).await.unwrap().unwrap().value;
        let keeper = *record
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .find(|k| k.by == KeeperId::Set(set_id))
            .unwrap();
        assert!(keeper.until_ms.is_none());
        if let Some(preserved) = previous {
            assert_eq!(keeper, preserved);
        }
        previous = Some(keeper);
    }
}

#[tokio::test]
async fn a_scope_restore_recovers_the_exact_child_after_a_lost_write_reply() {
    let (env, pause) = paused_scope_env().await;
    remember(&env, "earlier").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "later").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    let (reached, resume) = WritePause::arm(&pause, PauseAt::LostScopedChildReply(env.personal));
    let body = json!({"set": set["id"], "preview": preview["id"]});
    let run = scope_call(&env, Method::POST, "restores", Some(body)).await;
    assert_eq!(run.status, StatusCode::ACCEPTED);
    wait_for_write(reached).await;
    let waiting = env
        .stores
        .get(env.personal)
        .await
        .unwrap()
        .unwrap()
        .value
        .last_restore
        .unwrap();
    assert_eq!(waiting.state, RestoreState::Waiting);
    resume.send(()).unwrap();
    let done = finished_scope(&env, "restores", &run.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    assert_eq!(finished(&env).await["id"], json!(waiting.id));
}

#[tokio::test]
async fn retry_renews_a_still_readable_linked_legacy_preview() {
    use knoggin_state::Cond;

    let (env, pause) = paused_scope_env().await;
    remember(&env, "earlier").await;
    saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "later").await;
    saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    let preview_id = preview["id"].as_str().unwrap();
    let legacy_expiry = env.clock.now() + HOUR;
    let (reached, resume) = WritePause::arm(&pause, PauseAt::AfterScopedChild(env.personal));
    let body = json!({"set": set["id"], "preview": preview_id});
    let first = scope_call(&env, Method::POST, "restores", Some(body.clone())).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.json);
    wait_for_write(reached).await;
    let header = (format!("restores#{}", env.user), preview_id.to_owned());
    let pick = (
        format!("restore-picks#{preview_id}"),
        env.personal.to_string(),
    );
    let mut writes = Vec::new();
    for (pk, sk) in [&header, &pick] {
        let row = env.db.get(pk, sk).await.unwrap().unwrap();
        let condition = Cond::Version(row.version);
        writes.push(Write::put(row.expiring(Some(legacy_expiry)), condition));
    }
    env.db.write(writes).await.unwrap();
    let waiting = env
        .stores
        .get(env.personal)
        .await
        .unwrap()
        .unwrap()
        .value
        .last_restore
        .unwrap();
    env.clock.advance(HOUR - MINUTE);
    let retry = scope_call(&env, Method::POST, "restores", Some(body.clone())).await;
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.json);
    assert_eq!(retry.json["id"], first.json["id"]);
    let done = finished_scope(&env, "restores", &retry.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    assert_eq!(finished(&env).await["id"], json!(waiting.id));
    resume.send(()).unwrap();

    env.clock.advance(MINUTE + 1);
    for (pk, sk) in [&header, &pick] {
        let renewed = env.db.get(pk, sk).await.unwrap().unwrap();
        assert!(renewed.expires_ms.unwrap() > legacy_expiry);
    }
    let late_retry = scope_call(&env, Method::POST, "restores", Some(body)).await;
    assert_eq!(
        late_retry.status,
        StatusCode::ACCEPTED,
        "{}",
        late_retry.json
    );
    assert_eq!(late_retry.json["id"], first.json["id"]);
    assert_eq!(finished(&env).await["id"], json!(waiting.id));
}

#[tokio::test]
async fn a_new_save_leaves_a_confirmed_set_pick_eligible_at_the_write() {
    let (env, pause) = paused_scope_env().await;
    remember(&env, "point in the set").await;
    let older = saved(&env).await;
    let set = take_set(&env, true).await;
    env.clock.advance(MINUTE + 1);
    remember(&env, "later point").await;
    let later = saved(&env).await;
    let preview = set_preview(&env, &set["id"]).await;
    assert_eq!(preview["totals"]["ready"], 1, "{preview}");

    let (reached, resume) = WritePause::arm(&pause, PauseAt::BeforeScopedChild(env.personal));
    let run = scope_call(
        &env,
        Method::POST,
        "restores",
        Some(json!({
            "set": set["id"], "preview": preview["id"]
        })),
    )
    .await;
    assert_eq!(run.status, StatusCode::ACCEPTED);
    wait_for_write(reached).await;
    remember(&env, "saved while the write is fenced").await;
    assert_ne!(saved(&env).await, later);
    resume.send(()).unwrap();

    let done = finished_scope(&env, "restores", &run.json["id"]).await;
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    assert_eq!(done["stores"][0]["snapshot"]["id"], older);
}
