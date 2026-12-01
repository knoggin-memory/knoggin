// SPDX-License-Identifier: AGPL-3.0-only
//! The storage room of open stores, against a scripted backend: how much room each write
//! reserves, what a commit keeps, and what a refusal does.

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use knoggin_core::ops::{ForgetMemory, StoreMemory};
use knoggin_core::snapshot::WRITE_CONTENT_FORMAT;
use knoggin_crypto::container::{Header, TAG_LEN};
use serde_json::json;
use tokio::sync::oneshot;

use knoggin_core::transfer::OnConflict;

use super::*;
use crate::Permissions;
use crate::testing::{TestHost, fake_config};

/// The scripted account's limit.
const LIMIT: u64 = 64 << 20;

/// A backend over `LocalBackend` whose account is scripted: `reserve` grants at most what
/// is `left`, saves can be refused, and a save can be held before or after it takes the
/// store's room lock.
#[derive(Debug)]
struct Scripted {
    inner: Arc<LocalBackend>,
    /// The limit opens answer; `None` is no cap.
    limit: Option<u64>,
    /// Room the account has left.
    left: Mutex<u64>,
    /// The bytes each reserve asked for.
    asked: Mutex<Vec<u64>>,
    fail_reserve: AtomicBool,
    /// Each commit's length, estimate at its encode and pending vector bytes.
    commits: Mutex<Vec<(u64, u64, u64)>>,
    /// Each commit's `keep`.
    keeps: Mutex<Vec<u64>>,
    /// The next saves answer these.
    refuse: Mutex<VecDeque<BackendError>>,
    /// The next save waits here before it takes the room lock (its upload)...
    hold_upload: Mutex<Option<oneshot::Receiver<()>>>,
    /// ...or after it (its commit).
    hold_commit: Mutex<Option<oneshot::Receiver<()>>>,
    held: Notify,
}

impl Scripted {
    fn new(inner: Arc<LocalBackend>, limit: Option<u64>) -> Self {
        Self {
            inner,
            limit,
            left: Mutex::new(limit.unwrap_or(0)),
            asked: Mutex::new(Vec::new()),
            fail_reserve: AtomicBool::new(false),
            commits: Mutex::new(Vec::new()),
            keeps: Mutex::new(Vec::new()),
            refuse: Mutex::new(VecDeque::new()),
            hold_upload: Mutex::new(None),
            hold_commit: Mutex::new(None),
            held: Notify::new(),
        }
    }

    fn asked(&self) -> Vec<u64> {
        lock(&self.asked).clone()
    }

    fn set_left(&self, left: u64) {
        *lock(&self.left) = left;
    }

    /// Holds the next save at its upload or its commit; send to let it go on.
    fn hold(&self, at_commit: bool) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        let slot = if at_commit {
            &self.hold_commit
        } else {
            &self.hold_upload
        };
        *lock(slot) = Some(rx);
        tx
    }

    async fn wait_held(&self, hold: &Mutex<Option<oneshot::Receiver<()>>>) {
        let held = lock(hold).take();
        if let Some(rx) = held {
            self.held.notify_one();
            let _ = rx.await;
        }
    }
}

#[async_trait]
impl StoreBackend for Scripted {
    async fn open(
        &self,
        store: StoreId,
        after: Option<SnapshotName>,
    ) -> Result<OpenedStore, BackendError> {
        let mut opened = self.inner.open(store, after).await?;
        opened.quota_limit = self.limit;
        Ok(opened)
    }

    async fn save(&self, store: StoreId, mut snapshot: SealedSnapshot) -> Result<(), BackendError> {
        if let Some(e) = lock(&self.refuse).pop_front() {
            return Err(e);
        }
        let room = snapshot.room.take();
        let len = snapshot.len;
        self.wait_held(&self.hold_upload).await;
        self.inner.save(store, snapshot).await?;
        let lock_held = match &room {
            Some(room) => Some(room.lock().await),
            None => None,
        };
        self.wait_held(&self.hold_commit).await;
        if let (Some(room), Some(l)) = (&room, &lock_held) {
            lock(&self.keeps).push(l.keep());
            lock(&self.commits).push((len, room.encoded, room.pending_bytes));
        }
        if let Some(l) = lock_held {
            l.committed();
        }
        Ok(())
    }

    async fn reserve(&self, _store: StoreId, bytes: u64) -> Result<Reserved, BackendError> {
        lock(&self.asked).push(bytes);
        if self.fail_reserve.load(Ordering::SeqCst) {
            return Err(BackendError::Unavailable);
        }
        let mut left = lock(&self.left);
        let granted = bytes.min(*left);
        *left -= granted;
        let limit = self.limit.unwrap_or(0);
        Ok(Reserved {
            granted,
            used: limit - *left,
            limit,
        })
    }
}

async fn host(limit: Option<u64>, ready: bool) -> (tempfile::TempDir, TestHost, Arc<Scripted>) {
    let dir = tempfile::tempdir().unwrap();
    let mut scripted = None;
    let t = TestHost::with_backend(
        dir.path(),
        fake_config(),
        ready,
        EmbedWaits::default(),
        |inner| {
            let s = Arc::new(Scripted::new(inner, limit));
            scripted = Some(s.clone());
            s
        },
    )
    .await;
    (dir, t, scripted.unwrap())
}

fn memory(summary: &str) -> StoreMemory {
    serde_json::from_value(json!({ "summary": summary })).unwrap()
}

fn fresh<T>(reply: Reply<T>) -> T {
    match reply {
        Reply::Fresh(t) => t,
        Reply::Replayed(_) => panic!("not a replay"),
    }
}

async fn save(t: &TestHost, summary: &str) -> Result<MemoryId, ApiError> {
    let ctx = t.ctx(Permissions::READ_WRITE);
    Ok(fresh(t.host.store_memory(&ctx, memory(summary), None).await?).id)
}

async fn forget(t: &TestHost, id: MemoryId) -> Result<(), ApiError> {
    let ctx = t.ctx(Permissions::READ_WRITE);
    let req = ForgetMemory {
        id,
        namespace: None,
    };
    t.host.forget_memory(&ctx, req, None).await.map(|_| ())
}

async fn opened(t: &TestHost) -> Arc<OpenStore> {
    t.host.open_for(&t.ctx(Permissions::READ)).await.unwrap().0
}

async fn count(t: &TestHost) -> usize {
    let ctx = t.ctx(Permissions::READ);
    let req = serde_json::from_value(json!({})).unwrap();
    t.host.list_memories(&ctx, req).await.unwrap().items.len()
}

#[tokio::test]
async fn a_client_write_reserves_room_before_it_is_accepted() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    save(&t, "one").await.unwrap();
    assert_eq!(
        s.asked(),
        vec![ROOM_CHUNK],
        "one chunk, asked before the write"
    );
    assert_eq!(*lock(&s.left), LIMIT - ROOM_CHUNK);
    assert_eq!(count(&t).await, 1);
}

#[tokio::test]
async fn a_client_write_with_no_room_is_refused_with_reason_quota() {
    let (_dir, t, s) = host(Some(8 << 20), false).await;
    s.set_left(0);
    let e = save(&t, "no room").await.unwrap_err();
    assert_eq!(
        (e.code, e.status().as_u16(), e.reason),
        (Code::ResourceExhausted, 507, Some("quota"))
    );
    assert_eq!(
        e.message,
        "Storage is full: 8.0 MiB of 8.0 MiB used. Forget memories to make room."
    );
    assert!(t.host.store_status(t.store).full);
    assert_eq!(count(&t).await, 0);
}

#[tokio::test]
async fn room_is_asked_for_in_chunks() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    for i in 0..20 {
        save(&t, &format!("memory {i}")).await.unwrap();
    }
    assert_eq!(s.asked().len(), 1, "{:?}", s.asked());
}

#[tokio::test]
async fn forgets_and_bookkeeping_need_no_room() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "to forget").await.unwrap();
    s.fail_reserve.store(true, Ordering::SeqCst);
    s.set_left(0);
    let asked = s.asked().len();
    // Bookkeeping: reading records access.
    let ctx = t.ctx(Permissions::READ_WRITE);
    let req = serde_json::from_value(json!({ "id": id.to_string() })).unwrap();
    t.host.get_memory(&ctx, req).await.unwrap();
    forget(&t, id).await.unwrap();
    assert_eq!(s.asked().len(), asked);
    assert_eq!(count(&t).await, 0);
}

#[tokio::test]
async fn a_forget_is_still_refused_while_uploads_are_blocked() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "kept").await.unwrap();
    lock(&s.refuse).push_back(BackendError::OverBudget);
    let open = opened(&t).await;
    assert_eq!(
        schedule::snapshot(&t.host, &open).await,
        Err(BackendError::OverBudget)
    );
    let e = forget(&t, id).await.unwrap_err();
    assert_eq!(e.code, Code::RateLimited);
}

#[tokio::test]
async fn a_failed_reserve_refuses_the_write_as_unavailable() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    s.fail_reserve.store(true, Ordering::SeqCst);
    let e = save(&t, "no answer").await.unwrap_err();
    assert_eq!((e.code, e.retry_after), (Code::Unavailable, Some(2)));
    assert_eq!(count(&t).await, 0);
}

#[tokio::test]
async fn a_commit_keeps_growth_since_the_encode_and_pending_vectors() {
    // The model never loads: every memory's vector stays pending.
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    save(&t, "in the snapshot").await.unwrap();
    let open = opened(&t).await;
    let encoded = open.estimated.load(Ordering::SeqCst);
    let release = s.hold(false);
    let saving = {
        let (host, open) = (t.host.clone(), open.clone());
        tokio::spawn(async move { schedule::snapshot(&host, &open).await })
    };
    s.held.notified().await;
    // Written while the snapshot uploads: not in it.
    save(&t, "after the encode").await.unwrap();
    let now = open.estimated.load(Ordering::SeqCst);
    release.send(()).unwrap();
    saving.await.unwrap().unwrap();
    let vector = t.host.vector_bytes();
    assert_eq!(*lock(&s.keeps), vec![(now - encoded) + vector]);
    let state = open.room.state.lock().await;
    assert_eq!((state.base, state.granted), (encoded, now - encoded));
}

#[tokio::test]
async fn a_reserve_waits_for_a_commit_in_flight() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    save(&t, "saved").await.unwrap();
    let open = opened(&t).await;
    let release = s.hold(true);
    let saving = {
        let (host, open) = (t.host.clone(), open.clone());
        tokio::spawn(async move { schedule::snapshot(&host, &open).await })
    };
    s.held.notified().await;
    let mut writing = {
        let t_host = t.host.clone();
        let ctx = t.ctx(Permissions::READ_WRITE);
        tokio::spawn(async move { t_host.store_memory(&ctx, memory("waits"), None).await })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut writing)
            .await
            .is_err(),
        "the write waits for the commit"
    );
    let asked = s.asked().len();
    release.send(()).unwrap();
    saving.await.unwrap().unwrap();
    writing.await.unwrap().unwrap();
    assert!(s.asked().len() >= asked);
}

#[tokio::test]
async fn a_store_with_pending_embeddings_reserves_their_vectors_at_open() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    save(&t, "one").await.unwrap();
    save(&t, "two").await.unwrap();
    t.host.close(t.store).await.unwrap();
    lock(&s.asked).clear();
    opened(&t).await;
    let want = 2 * t.host.vector_bytes();
    for _ in 0..100 {
        if s.asked() == vec![want] {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("asked {:?}, not {want}", s.asked());
}

#[tokio::test]
async fn an_upload_refused_for_quota_blocks_client_writes_not_forgets() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "big").await.unwrap();
    save(&t, "bigger").await.unwrap();
    lock(&s.refuse).push_back(BackendError::OverQuota);
    let open = opened(&t).await;
    assert_eq!(
        schedule::snapshot(&t.host, &open).await,
        Err(BackendError::OverQuota)
    );
    let e = save(&t, "refused").await.unwrap_err();
    assert_eq!((e.code, e.reason), (Code::ResourceExhausted, Some("quota")));
    assert!(t.host.store_status(t.store).full);
    // A forget is taken, and its save (now granted) clears the block.
    forget(&t, id).await.unwrap();
    save(&t, "taken again").await.unwrap();
    assert!(!open.quota_blocked.load(Ordering::SeqCst));
    assert_eq!(count(&t).await, 2);
}

/// A save refused right after an open, before any reserve: the refusal reports the
/// account's figures, asked for with an empty reserve, not the limit as the usage.
#[tokio::test]
async fn a_refusal_before_any_reserve_reports_the_accounts_usage() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "saved").await.unwrap();
    t.host.close(t.store).await.unwrap();
    s.set_left(3 << 20);
    let open = opened(&t).await;
    // Only bookkeeping, then its save refused.
    let ctx = t.ctx(Permissions::READ_WRITE);
    let req = serde_json::from_value(json!({ "id": id.to_string() })).unwrap();
    t.host.get_memory(&ctx, req).await.unwrap();
    lock(&s.refuse).push_back(BackendError::OverQuota);
    assert_eq!(
        schedule::snapshot(&t.host, &open).await,
        Err(BackendError::OverQuota)
    );
    let e = save(&t, "refused").await.unwrap_err();
    assert_eq!((e.code, e.reason), (Code::ResourceExhausted, Some("quota")));
    assert_eq!(
        e.message,
        "Storage is full: 61.0 MiB of 64.0 MiB used. Forget memories to make room."
    );
    assert_eq!(s.asked().last(), Some(&0), "an empty reserve");
}

#[tokio::test]
async fn a_bookkeeping_only_store_refused_for_quota_closes_without_saving() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "saved").await.unwrap();
    let open = opened(&t).await;
    schedule::snapshot(&t.host, &open).await.unwrap();
    // Only bookkeeping since: reading records access.
    let ctx = t.ctx(Permissions::READ_WRITE);
    let req = serde_json::from_value(json!({ "id": id.to_string() })).unwrap();
    t.host.get_memory(&ctx, req).await.unwrap();
    assert!(open.unsaved());
    lock(&s.refuse).push_back(BackendError::OverQuota);
    let commits = lock(&s.commits).len();
    t.host.close(t.store).await.unwrap();
    assert!(!t.host.is_open(t.store));
    assert_eq!(lock(&s.commits).len(), commits, "nothing saved");
    assert_eq!(count(&t).await, 1);
}

#[tokio::test]
async fn a_store_with_client_writes_refused_for_quota_stays_open() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    save(&t, "unsaved").await.unwrap();
    lock(&s.refuse).push_back(BackendError::OverQuota);
    assert_eq!(t.host.close(t.store).await, Err(BackendError::OverQuota));
    assert!(t.host.is_open(t.store));
    lock(&s.refuse).push_back(BackendError::OverQuota);
    let failed = t.host.save_all().await;
    assert_eq!(failed, vec![(t.store, BackendError::OverQuota)]);
    assert!(t.host.is_open(t.store));
    assert_eq!(count(&t).await, 1);
}

/// An export file of `n` memories with full texts of `text` bytes.
fn export(n: usize, text: usize) -> Vec<u8> {
    let mut out = String::from(
        r#"{"type":"header","format":"knoggin-export","version":1,"exportedAt":"2026-11-26T12:00:00.000Z","model":"m","counts":{"namespaces":0,"memories":0,"edges":0}}"#,
    );
    for i in 0..n {
        let line = json!({
            "type": "memory",
            "id": new_memory_id(now()).to_string(),
            "namespace": "default",
            "createdAt": "2026-11-01T09:00:00.000Z",
            "summary": format!("imported {i}"),
            "fullText": "x".repeat(text),
            "phase": "full",
            "stability": 12.5,
            "difficulty": 4.25,
            "isPermastore": false,
            "decayAnchorAt": "2026-11-20T10:00:00.000Z",
            "phaseChangedAt": "2026-11-01T09:00:00.000Z",
            "accessCount": 0,
        });
        out.push('\n');
        out.push_str(&line.to_string());
    }
    out.push('\n');
    out.into_bytes()
}

async fn import(t: &TestHost, body: Vec<u8>) -> super::transfer::ImportResult {
    let ctx = t.ctx(Permissions::READ_WRITE);
    t.host
        .import(&ctx, OnConflict::Error, axum::body::Body::from(body))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_import_reserves_per_batch_and_stops_line_by_line() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    // Room for a few memories of 20,000 bytes of text beyond the first chunk's request.
    s.set_left(200_000);
    let result = import(&t, export(50, 20_000)).await;
    let asked = s.asked();
    assert_eq!(asked.len(), 1, "one batch, one reserve: {asked:?}");
    assert!(asked[0] > 3 * 50 * 20_000, "the batch's size is asked for");
    assert!(result.imported > 0 && result.imported < 50, "{result:?}");
    assert_eq!(result.imported as usize + result.errors.len(), 50);
    let first_refused = result.errors[0].line;
    for e in &result.errors {
        assert_eq!(
            (e.code, e.reason),
            (Code::ResourceExhausted, Some("quota")),
            "{e:?}"
        );
        assert!(e.line >= first_refused);
    }
    assert_eq!(first_refused, result.imported + 2, "a prefix was imported");
    assert_eq!(count(&t).await, result.imported as usize);
}

/// An import refused for the quota before any reserve, while the account's figures cannot
/// be read: the request fails as a whole, and no line is answered `unavailable` alone.
#[tokio::test]
async fn an_import_whose_figures_cannot_be_read_fails_as_a_whole() {
    let (_dir, t, s) = host(Some(LIMIT), false).await;
    let id = save(&t, "saved").await.unwrap();
    t.host.close(t.store).await.unwrap();
    let open = opened(&t).await;
    // Only bookkeeping, then its save refused.
    let ctx = t.ctx(Permissions::READ_WRITE);
    let req = serde_json::from_value(json!({ "id": id.to_string() })).unwrap();
    t.host.get_memory(&ctx, req).await.unwrap();
    lock(&s.refuse).push_back(BackendError::OverQuota);
    assert_eq!(
        schedule::snapshot(&t.host, &open).await,
        Err(BackendError::OverQuota)
    );
    s.fail_reserve.store(true, Ordering::SeqCst);
    let e = t
        .host
        .import(
            &ctx,
            OnConflict::Error,
            axum::body::Body::from(export(3, 100)),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    assert_eq!(count(&t).await, 1);
}

#[tokio::test]
async fn no_limit_means_no_reserve_calls() {
    let (_dir, t, s) = host(None, false).await;
    let id = save(&t, "one").await.unwrap();
    import(&t, export(3, 100)).await;
    forget(&t, id).await.unwrap();
    t.host.close(t.store).await.unwrap();
    opened(&t).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(s.asked().is_empty());
    assert!(lock(&s.keeps).is_empty(), "no room travels with a save");
}

/// A small generator, so that each seed replays.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

/// The sealed length of the store as it is now, and its estimate.
async fn sealed_now(t: &TestHost, open: &Arc<OpenStore>) -> (u64, u64) {
    let header = Header::new(
        open.id,
        open.generation,
        1,
        0,
        WRITE_CONTENT_FORMAT,
        open.wrapped.clone(),
    );
    let (len, estimated) = t
        .host
        .read_on(open, |s| Ok((s.encode().len() as u64, s.estimated_bytes())))
        .await
        .unwrap();
    (container::sealed_len(&header, len), estimated)
}

/// What room reserving rests on: a store never grows past its last snapshot by more than
/// its estimate grew since that snapshot's encode, the vectors pending at that encode, and
/// one chunk's sealing overhead. Snapshots are taken at random points and by the store's
/// own timers.
#[tokio::test]
async fn the_snapshot_never_grows_past_what_was_reserved() {
    const LONG_LINE_SEEDS: u64 = 1;
    let mut long_lines = 0_u64;
    for seed in 1..=24_u64 {
        let (_dir, t, s) = host(Some(u64::MAX / 4), true).await;
        let ctx = t.ctx(Permissions::READ_WRITE);
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let open = opened(&t).await;
        let (mut last_len, mut encoded) = sealed_now(&t, &open).await;

        let mut pending = 0;
        let mut ids: Vec<MemoryId> = Vec::new();
        let text = |rng: &mut Rng| {
            let n = match rng.below(3) {
                0 => 65_536,
                _ => 1 + rng.below(4_000) as usize,
            };
            "y".repeat(n)
        };
        for step in 0..30 {
            let op = rng.below(6);
            match op {
                0 => {
                    let req = serde_json::from_value(json!({
                        "summary": "s".repeat(1 + rng.below(2_000) as usize),
                        "fullText": text(&mut rng),
                    }))
                    .unwrap();
                    ids.push(fresh(t.host.store_memory(&ctx, req, None).await.unwrap()).id);
                }
                1 => {
                    let n = 1 + rng.below(20) as usize;
                    let items: Vec<_> = (0..n)
                        .map(|i| json!({ "summary": format!("{step} {i} {}", "z".repeat(1_990)), "fullText": text(&mut rng) }))
                        .collect();
                    let req = serde_json::from_value(json!({ "memories": items })).unwrap();
                    let done = fresh(t.host.store_memories(&ctx, req, None).await.unwrap());
                    ids.extend(
                        done.results
                            .iter()
                            .filter_map(|r| r.memory.as_ref().map(|m| m.id)),
                    );
                }
                // Lines of the largest full text a save takes, or near the import line
                // limit: one such line is a batch on its own. The long lines only in the
                // first seed, as each one makes every later step slow.
                2 if rng.below(3) == 0 && seed <= LONG_LINE_SEEDS => {
                    let n = 1 + rng.below(2) as usize;
                    let text = crate::settings::IMPORT_LINE_BYTES - 1_024;
                    long_lines += import(&t, export(n, text)).await.imported;
                }
                2 => {
                    let n = 1 + rng.below(5) as usize;
                    import(&t, export(n, 65_536)).await;
                }
                3 if !ids.is_empty() => {
                    let id = ids.swap_remove(rng.below(ids.len() as u64) as usize);
                    forget(&t, id).await.unwrap();
                }
                4 => schedule::snapshot(&t.host, &open).await.unwrap(),
                _ => tokio::time::sleep(Duration::from_millis(5)).await,
            }
            // The last snapshot committed, by this test or by the store's timers.
            if let Some(&(len, at, vectors)) = lock(&s.commits).last() {
                (last_len, encoded, pending) = (len, at, vectors);
            }
            let (len, estimated) = sealed_now(&t, &open).await;
            let bound = last_len + estimated.saturating_sub(encoded) + pending + TAG_LEN as u64;
            assert!(
                len <= bound,
                "seed {seed} step {step} op {op}: {len} > {bound} (last {last_len}, estimate \
                 {estimated} from {encoded}, pending {pending})"
            );
        }
    }
    assert!(
        long_lines > 0,
        "no line near the import line limit was imported"
    );
}
