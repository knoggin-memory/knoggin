// SPDX-License-Identifier: AGPL-3.0-only
//! The store host: snapshot timing on paused time (no test here crosses the embedding
//! threads: the model is never ready), saves on close and shutdown, panics, the memory
//! budget, loading with fall-back, the model change and the request hash.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use knoggin_core::embed::EmbeddingProvider;
use knoggin_core::ops::{GetMemory, StoreMemory};
use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
use knoggin_core::testing::FakeProvider;
use knoggin_http::edge::snapshots::SnapshotPlace;
use knoggin_http::error::{Code, LockReason};
use knoggin_http::host::{HostConfig, StoreState, request_hash};
use knoggin_http::local::LocalPlace;
use knoggin_http::testing::{TestHost, fake_config};
use knoggin_http::{Permissions, RequestContext};
use knoggin_state::record::{BeginRefused, RestoreRefused, RestoreState};
use serde_json::json;
use tokio::time::{Instant, sleep};

use support::{Env, WAITS};

fn mem(summary: &str) -> StoreMemory {
    serde_json::from_value(json!({ "summary": summary })).unwrap()
}

async fn save(env: &Env, ctx: &RequestContext, summary: &str) -> knoggin_core::MemoryId {
    match env
        .t
        .host
        .store_memory(ctx, mem(summary), None)
        .await
        .unwrap()
    {
        knoggin_http::host::Reply::Fresh(m) => m.id,
        knoggin_http::host::Reply::Replayed(_) => unreachable!(),
    }
}

#[test]
fn the_request_hash_of_the_fixed_request_is_pinned() {
    let req: StoreMemory = serde_json::from_value(json!({
        "summary": "Maya prefers window seats",
        "namespace": "default",
        "tags": ["travel"],
    }))
    .unwrap();
    let hash = request_hash("store_memory", &req).unwrap();
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "d2d25a61f99d2215c890a333bdc6a8afcce9a0e714bda2d4af5f6991123457f9"
    );
}

#[tokio::test(start_paused = true)]
async fn a_content_change_is_saved_after_the_quiet_time() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let t0 = Instant::now();
    save(&env, &ctx, "one").await;
    sleep(Duration::from_millis(450)).await;
    assert_eq!(env.counting.count(), 0);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(env.counting.count(), 1);
    let at = env.counting.times()[0] - t0;
    assert!(
        at >= Duration::from_millis(500) && at < Duration::from_millis(520),
        "{at:?}"
    );
    // Nothing more to save: no second snapshot.
    sleep(Duration::from_secs(600)).await;
    assert_eq!(env.counting.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_burst_is_saved_by_the_longest_delay() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let t0 = Instant::now();
    for i in 0..10 {
        save(&env, &ctx, &format!("m{i}")).await;
        sleep(Duration::from_millis(400)).await;
    }
    let times = env.counting.times();
    assert!(!times.is_empty());
    let first = times[0] - t0;
    assert!(
        first >= Duration::from_secs(2) && first < Duration::from_millis(2100),
        "{first:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn bookkeeping_waits_five_minutes() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let id = save(&env, &ctx, "one").await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(env.counting.count(), 1);
    let t1 = Instant::now();
    let get = GetMemory {
        id,
        namespace: None,
        record_access: true,
        include_history: false,
    };
    env.t.host.get_memory(&ctx, get).await.unwrap();
    sleep(Duration::from_secs(299)).await;
    assert_eq!(env.counting.count(), 1, "access recording waits");
    sleep(Duration::from_secs(2)).await;
    assert_eq!(env.counting.count(), 2);
    let at = env.counting.times()[1] - t1;
    assert!(
        at >= Duration::from_secs(300) && at < Duration::from_secs(301),
        "{at:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_snapshot_is_retried_with_back_off_and_takes_the_next_sequence() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    env.counting.fail_next.store(3, Ordering::SeqCst);
    let t0 = Instant::now();
    save(&env, &ctx, "one").await;
    // Tries at 0.5 s, then 1, 2 and 4 seconds later.
    sleep(Duration::from_millis(7400)).await;
    assert_eq!(
        (
            env.counting.failures.load(Ordering::SeqCst),
            env.counting.count()
        ),
        (3, 0)
    );
    sleep(Duration::from_millis(200)).await;
    assert_eq!(env.counting.count(), 1);
    let at = env.counting.times()[0] - t0;
    assert!(
        at >= Duration::from_millis(7500) && at < Duration::from_millis(7600),
        "{at:?}"
    );
    // A taken name moves to the next sequence at once.
    let dir = env.t.backend.store_dir(env.t.store);
    let next = knoggin_core::snapshot::SnapshotName::new(1, 2).unwrap();
    std::fs::write(dir.join(next.file_name()), b"taken").unwrap();
    save(&env, &ctx, "two").await;
    sleep(Duration::from_secs(1)).await;
    let saves = env.counting.saves.lock().unwrap().clone();
    assert_eq!(saves.last().unwrap().2.name.sequence(), 3);
}

#[tokio::test(start_paused = true)]
async fn close_and_shutdown_save_what_is_unsaved() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    env.t.host.close(env.t.store).await.unwrap();
    assert_eq!(env.counting.count(), 1);
    assert!(!env.t.host.is_open(env.t.store));
    save(&env, &ctx, "two").await;
    assert!(env.t.host.save_all().await.is_empty());
    assert_eq!(env.counting.count(), 2);
    // Nothing unsaved: a second final save writes nothing.
    assert!(env.t.host.save_all().await.is_empty());
    assert_eq!(env.counting.count(), 2);
    env.t.host.shutdown();
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
}

#[tokio::test(start_paused = true)]
async fn an_idle_store_is_saved_and_closed_once_its_queue_allows() {
    // The model never loads, so the memory stays in the queue.
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    sleep(Duration::from_secs(11 * 60)).await;
    assert!(
        env.t.host.is_open(env.t.store),
        "the daemon waits for the queue"
    );
    let mut config = fake_config();
    config.embed_allowance = Some(Duration::from_secs(30 * 60));
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    sleep(Duration::from_secs(29 * 60)).await;
    assert!(env.t.host.is_open(env.t.store));
    sleep(Duration::from_secs(2 * 60)).await;
    assert!(
        !env.t.host.is_open(env.t.store),
        "closed after the 30-minute allowance"
    );
    assert_eq!(env.counting.count(), 1);
}

#[tokio::test]
async fn the_budget_refuses_writes_and_reports_full_until_a_forget() {
    let mut config = fake_config();
    config.memory_budget = Some(4_000);
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let mut ids = Vec::new();
    let refused = loop {
        match env
            .t
            .host
            .store_memory(&ctx, mem("a memory that takes room"), None)
            .await
        {
            Ok(knoggin_http::host::Reply::Fresh(m)) => ids.push(m.id),
            Ok(_) => unreachable!(),
            Err(e) => break e,
        }
        assert!(ids.len() < 100);
    };
    assert_eq!(refused.code, Code::ResourceExhausted);
    assert!(env.t.host.store_status(env.t.store).full);
    // Reads keep working; forgetting is let through and makes room.
    env.t.host.list_namespaces(&ctx).await.unwrap();
    let forget = serde_json::from_value(json!({ "ids": ids })).unwrap();
    env.t
        .host
        .forget_memories(&ctx, forget, None)
        .await
        .unwrap();
    assert!(!env.t.host.store_status(env.t.store).full);
    env.t
        .host
        .store_memory(&ctx, mem("fits again"), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_unreadable_newest_snapshot_falls_back_and_three_lock_the_store() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let files = one_file_per_open(&env, &["one", "two", "three", "four"]).await;
    let flip = |path: &std::path::Path| {
        let mut bytes = std::fs::read(path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(path, bytes).unwrap();
    };
    flip(&files[3]);
    let all = |env: &Env| {
        let ctx = ctx.clone();
        let host = env.t.host.clone();
        async move {
            host.list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
                .await
                .map(|p| p.items.len())
        }
    };
    assert_eq!(
        all(&env).await.unwrap(),
        3,
        "the snapshot before the damaged one"
    );
    env.t.host.drop_store(env.t.store);
    flip(&files[2]);
    flip(&files[1]);
    let e = all(&env).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("snapshot_unreadable"))
    );
    assert_eq!(
        env.t.host.store_status(env.t.store).state,
        StoreState::Locked(LockReason::SnapshotUnreadable)
    );
}

/// Saves `summaries` one per open (each close writes a file, marked manual so that
/// thinning keeps it), and returns the store's snapshot files, oldest first.
async fn one_file_per_open(env: &Env, summaries: &[&str]) -> Vec<std::path::PathBuf> {
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    for summary in summaries {
        save(env, &ctx, summary).await;
        let name = env.t.host.close(env.t.store).await.unwrap().unwrap();
        hold(env, name).await;
    }
    let mut files: Vec<_> = std::fs::read_dir(env.t.backend.store_dir(env.t.store))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    assert_eq!(files.len(), summaries.len());
    files
}

/// Damages the wrapped key in a file's header: the header still parses and names the
/// file, but its key does not unwrap.
fn break_header_key(path: &std::path::Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let (_, header_len) = knoggin_crypto::container::read_header(&bytes).unwrap();
    bytes[header_len - 1] ^= 1;
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn each_open_seals_under_a_new_data_key() {
    use knoggin_crypto::container;
    let env = Env::new(false).await;
    let files = one_file_per_open(&env, &["one", "two"]).await;
    let mut opened = Vec::new();
    for path in &files {
        let bytes = std::fs::read(path).unwrap();
        let (header, n) = container::read_header(&bytes).unwrap();
        let scope = knoggin_crypto::KeyScope {
            store: env.t.store,
            generation: header.generation,
        };
        let key = env
            .t
            .keys
            .unwrap(scope, &header.wrapped_key())
            .await
            .unwrap();
        opened.push((header, key, bytes[n..].to_vec()));
    }
    let [(h1, k1, b1), (h2, k2, b2)] = &opened[..] else {
        unreachable!()
    };
    assert_ne!(h1.generation, h2.generation);
    assert_ne!(h1.wrapped_key, h2.wrapped_key);
    assert_ne!(k1.expose(), k2.expose());
    assert!(container::open(h1, k1, &b1[..], u64::MAX).is_ok());
    assert!(container::open(h2, k2, &b2[..], u64::MAX).is_ok());
    assert!(container::open(h1, k2, &b1[..], u64::MAX).is_err());
    assert!(container::open(h2, k1, &b2[..], u64::MAX).is_err());
    // A key is bound to its own generation too.
    let other = knoggin_crypto::KeyScope {
        store: env.t.store,
        generation: h2.generation,
    };
    assert!(env.t.keys.unwrap(other, &h1.wrapped_key()).await.is_err());
}

#[tokio::test]
async fn a_header_whose_key_does_not_unwrap_falls_back_to_the_older_snapshot() {
    let env = Env::new(false).await;
    let files = one_file_per_open(&env, &["one", "two"]).await;
    break_header_key(&files[1]);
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
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let page = env
        .t
        .host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    let summaries: Vec<_> = page.items.iter().map(|m| m.summary.clone()).collect();
    assert_eq!(summaries, [Some("one".to_owned())]);
    // The snapshot whose header gives no key is logged once.
    let logs = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert_eq!(logs.matches("kind=\"header_key\"").count(), 1, "{logs}");
}

#[tokio::test]
async fn the_recorded_newest_with_a_bad_header_key_locks_the_store() {
    let env = Env::new(false).await;
    let files = one_file_per_open(&env, &["one", "two"]).await;
    // The record names the newest file.
    env.t.backend.flush_records().await.unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    let newest = record.newest.unwrap();
    let name =
        knoggin_core::snapshot::SnapshotName::new(newest.generation, newest.sequence).unwrap();
    assert_eq!(
        files[1].file_name().unwrap().to_str(),
        Some(&*name.file_name())
    );
    break_header_key(&files[1]);
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("snapshot_unreadable"))
    );
}

#[tokio::test]
async fn a_store_saved_under_another_model_queues_every_memory_again() {
    let dir = tempfile::tempdir().unwrap();
    let t = TestHost::new(dir.path(), fake_config(), true, WAITS).await;
    let ctx = t.ctx(Permissions::READ_WRITE);
    for s in ["one", "two"] {
        t.host.store_memory(&ctx, mem(s), None).await.unwrap();
    }
    for _ in 0..200 {
        if t.host.store_status(t.store).embedding.unwrap().pending == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(t.host.store_status(t.store).embedding.unwrap().pending, 0);
    assert!(t.host.save_all().await.is_empty());
    t.host.shutdown();
    // The same files under a host that runs another model.
    let other = HostConfig::local(FakeProvider::with_dim(32).identity().clone());
    let backend = t.backend.clone();
    let (_tx, rx) = tokio::sync::watch::channel(knoggin_http::testing::fake_model_state(
        knoggin_core::ops::ModelStatus::Loading,
    ));
    let embedder = knoggin_http::host::Embedder::new(rx, Default::default(), WAITS);
    let host = knoggin_http::StoreHost::new(other, backend, embedder);
    host.list_namespaces(&ctx).await.unwrap();
    let status = host.store_status(t.store);
    assert_eq!(status.embedding.unwrap().pending, 2);
}

#[tokio::test(start_paused = true)]
async fn a_write_racing_a_close_is_never_lost() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "before the close").await;
    let (release, stalled) = tokio::sync::oneshot::channel();
    *env.counting.stall_save.lock().unwrap() = Some(stalled);
    let host = env.t.host.clone();
    let store = env.t.store;
    let close = tokio::spawn(async move { host.close(store).await });
    // The final snapshot is being written.
    env.counting.save_entered.notified().await;
    let host = env.t.host.clone();
    let c = ctx.clone();
    let write =
        tokio::spawn(async move { host.store_memory(&c, mem("during the close"), None).await });
    // Paused time moves on only once every task waits: the write has done what it can.
    sleep(Duration::from_millis(100)).await;
    release.send(()).unwrap();
    close.await.unwrap().unwrap();
    write.await.unwrap().unwrap();
    // Whatever was acknowledged is in a snapshot.
    assert!(env.t.host.save_all().await.is_empty());
    env.t.host.drop_store(env.t.store);
    let list = env
        .t
        .host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    assert_eq!(list.items.len(), 2, "the write during the close was kept");
}

#[tokio::test]
async fn queued_writes_each_meet_the_budget_after_the_gate() {
    let mut config = fake_config();
    config.memory_budget = Some(4_000);
    // One at a time: how many fit.
    let one_by_one = Env::with_config(config.clone(), false).await;
    let ctx = one_by_one.t.ctx(Permissions::READ_WRITE);
    let mut fit = 0;
    while one_by_one
        .t
        .host
        .store_memory(&ctx, mem("a memory that takes room"), None)
        .await
        .is_ok()
    {
        fit += 1;
        assert!(fit < 100);
    }
    // All at once, queued behind the write gate: no more fit.
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    env.t.host.list_namespaces(&ctx).await.unwrap();
    let writes: Vec<_> = (0..fit * 3)
        .map(|_| {
            let host = env.t.host.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                host.store_memory(&ctx, mem("a memory that takes room"), None)
                    .await
            })
        })
        .collect();
    let mut stored = 0;
    for w in writes {
        match w.await.unwrap() {
            Ok(_) => stored += 1,
            Err(e) => assert_eq!(e.code, Code::ResourceExhausted),
        }
    }
    assert_eq!(stored, fit);
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_gives_up_does_not_cancel_the_load() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    env.t.host.close(env.t.store).await.unwrap();
    *env.counting.open_delay.lock().unwrap() = Duration::from_secs(5);
    let before = env.counting.opens.load(Ordering::SeqCst);
    let gave_up =
        tokio::time::timeout(Duration::from_secs(1), env.t.host.list_namespaces(&ctx)).await;
    assert!(gave_up.is_err());
    assert_eq!(
        env.t.host.store_status(env.t.store).state,
        StoreState::Waking
    );
    // A second caller waits for the same load.
    let list = env
        .t
        .host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(
        env.counting.opens.load(Ordering::SeqCst) - before,
        1,
        "one load"
    );
}

#[tokio::test(start_paused = true)]
async fn local_snapshot_place_distinguishes_a_closed_store_from_an_opening_store() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let store = env.t.store;
    let place = LocalPlace {
        host: env.t.host.clone(),
        backend: env.t.backend.clone(),
    };
    save(&env, &ctx, "saved before opening again").await;
    place.host.close(store).await.unwrap();
    assert!(!place.unsaved(store).await.unwrap());

    *env.counting.open_delay.lock().unwrap() = Duration::from_secs(5);
    let host = place.host.clone();
    let opening = tokio::spawn(async move { host.open(store).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(place.host.store_status(store).state, StoreState::Waking);
    assert_eq!(
        place.unsaved(store).await.unwrap_err().code,
        Code::Unavailable
    );
    opening.await.unwrap().unwrap();
    save(&env, &ctx, "new unsaved change").await;
    assert!(place.unsaved(store).await.unwrap());
    place.host.save(store).await.unwrap();
    assert!(!place.unsaved(store).await.unwrap());
}

/// Another host over the same files and records, its backend counted.
fn second_host(
    env: &Env,
    config: HostConfig,
) -> (
    std::sync::Arc<knoggin_http::StoreHost>,
    std::sync::Arc<support::Counting>,
) {
    let counting = std::sync::Arc::new(support::Counting::new(env.t.backend.clone()));
    let (_tx, rx) = tokio::sync::watch::channel(knoggin_http::testing::fake_model_state(
        knoggin_core::ops::ModelStatus::Loading,
    ));
    let embedder = knoggin_http::host::Embedder::new(rx, Default::default(), WAITS);
    let host = knoggin_http::StoreHost::new(config, counting.clone(), embedder);
    (host, counting)
}

#[tokio::test(start_paused = true)]
async fn a_store_too_large_for_the_budget_stays_locked_in_this_container() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.t.host.shutdown();
    let mut config = fake_config();
    config.memory_budget = Some(10);
    let (host, counting) = second_host(&env, config);
    let e = host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("out_of_memory"))
    );
    let opens = counting.opens.load(Ordering::SeqCst);
    // Neither a request nor the status route tries it again, even after a minute.
    sleep(Duration::from_secs(120)).await;
    assert_eq!(
        host.store_status(env.t.store).state,
        StoreState::Locked(LockReason::OutOfMemory)
    );
    let e = host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(e.reason, Some("out_of_memory"));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(counting.opens.load(Ordering::SeqCst), opens);
}

#[tokio::test(start_paused = true)]
async fn a_locked_store_is_tried_again_after_a_minute() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    *env.counting.lock_with.lock().unwrap() = Some(LockReason::MasterKeyMissing);
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("master_key_missing"))
    );
    // The key comes back, but for a minute the lock holds without a new try.
    *env.counting.lock_with.lock().unwrap() = None;
    let opens = env.counting.opens.load(Ordering::SeqCst);
    sleep(Duration::from_secs(59)).await;
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(e.reason, Some("master_key_missing"));
    assert_eq!(env.counting.opens.load(Ordering::SeqCst), opens);
    // After the minute, the status route tries again in the background.
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        env.t.host.store_status(env.t.store).state,
        StoreState::Locked(LockReason::MasterKeyMissing)
    );
    sleep(Duration::from_millis(10)).await;
    assert_eq!(
        env.t.host.store_status(env.t.store).state,
        StoreState::Ready
    );
    env.t.host.list_namespaces(&ctx).await.unwrap();
}

#[tokio::test]
async fn a_data_key_no_master_key_unwraps_locks_the_store() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.t.host.shutdown();
    // The same files and records under a master key set that never wrapped the key.
    let other: std::sync::Arc<dyn knoggin_crypto::KeyProvider> = std::sync::Arc::new(
        knoggin_crypto::LocalKeyProvider::new(knoggin_crypto::MasterKeySet::generate().unwrap()),
    );
    let data = env.t.backend.store_dir(env.t.store);
    let data_dir = data.parent().unwrap().parent().unwrap();
    let backend = std::sync::Arc::new(knoggin_http::host::LocalBackend::new(
        data_dir,
        other,
        env.t.stores.clone(),
        7,
        knoggin_state::system_clock(),
    ));
    let (_tx, rx) = tokio::sync::watch::channel(knoggin_http::testing::fake_model_state(
        knoggin_core::ops::ModelStatus::Loading,
    ));
    let embedder = knoggin_http::host::Embedder::new(rx, Default::default(), WAITS);
    let host = knoggin_http::StoreHost::new(fake_config(), backend, embedder);
    let e = host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("master_key_missing"))
    );
}

#[tokio::test]
async fn a_snapshot_of_a_newer_format_locks_the_store_and_changes_nothing() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    // A newer snapshot, sealed under a key of its own, in a format this build lacks.
    let (key, wrapped) = env
        .t
        .keys
        .generate(knoggin_crypto::KeyScope {
            store: env.t.store,
            generation: 9,
        })
        .await
        .unwrap();
    let name = knoggin_core::snapshot::SnapshotName::new(9, 1).unwrap();
    let header = knoggin_crypto::container::Header::new(
        env.t.store,
        9,
        1,
        0,
        knoggin_core::snapshot::WRITE_CONTENT_FORMAT + 1,
        wrapped,
    );
    let bytes = knoggin_crypto::testing::seal_to_vec(header, key, b"from the future".to_vec());
    let dir = env.t.backend.store_dir(env.t.store);
    std::fs::write(dir.join(name.file_name()), &bytes).unwrap();
    let files = std::fs::read_dir(&dir).unwrap().count();
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("format_too_new"))
    );
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        files,
        "nothing written"
    );
    assert_eq!(std::fs::read(dir.join(name.file_name())).unwrap(), bytes);
}

#[tokio::test]
async fn a_store_over_what_is_left_of_the_budget_opens_for_reading_only() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    for i in 0..20 {
        save(&env, &ctx, &format!("memory {i} of the first store")).await;
    }
    let second = env.t.new_store("Second").await;
    let ctx2 = env.t.ctx_for(second, Permissions::READ_WRITE);
    save(&env, &ctx2, "the second store").await;
    let sizes: Vec<u64> = env
        .t
        .host
        .report()
        .stores
        .iter()
        .map(|s| s.estimated_bytes)
        .collect();
    assert!(env.t.host.save_all().await.is_empty());
    env.t.host.shutdown();
    let total: u64 = sizes.iter().sum();
    let mut config = fake_config();
    config.memory_budget = Some(total - 1);
    let (host, _) = second_host(&env, config);
    host.list_namespaces(&ctx).await.unwrap();
    // The second store loads, but over what the first left: reads only.
    host.list_namespaces(&ctx2).await.unwrap();
    assert!(host.store_status(second).full);
    let e = host
        .store_memory(&ctx2, mem("does not fit"), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::ResourceExhausted);
    // Forgetting in the first store makes room, and the second takes writes again.
    let all = host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    let ids: Vec<_> = all.items.iter().map(|m| m.id).collect();
    let forget = serde_json::from_value(json!({ "ids": ids })).unwrap();
    host.forget_memories(&ctx, forget, None).await.unwrap();
    host.store_memory(&ctx2, mem("fits now"), None)
        .await
        .unwrap();
    // `full` lasts until a write to the store succeeds.
    assert!(!host.store_status(second).full);
}

#[tokio::test(start_paused = true)]
async fn an_upload_refused_for_the_budget_blocks_writes_until_one_goes_through() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    *env.counting.fail_with.lock().unwrap() = knoggin_http::host::BackendError::OverBudget;
    env.counting.fail_next.store(1, Ordering::SeqCst);
    save(&env, &ctx, "one").await;
    sleep(Duration::from_millis(600)).await;
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 1);
    let e = env
        .t
        .host
        .store_memory(&ctx, mem("refused"), None)
        .await
        .unwrap_err();
    assert_eq!((e.code, e.retry_after), (Code::RateLimited, Some(60)));
    env.t.host.list_namespaces(&ctx).await.unwrap();
    // The retry a second later goes through; writes are taken again.
    sleep(Duration::from_secs(2)).await;
    assert_eq!(env.counting.count(), 1);
    save(&env, &ctx, "taken again").await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_lease_stops_serving_and_writes_nothing_more() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let lost = env.t.host.lease_lost();
    *env.counting.fail_with.lock().unwrap() = knoggin_http::host::BackendError::LeaseLost;
    env.counting.fail_next.store(1, Ordering::SeqCst);
    save(&env, &ctx, "one").await;
    sleep(Duration::from_millis(600)).await;
    assert!(*lost.borrow());
    assert!(!env.t.host.is_open(env.t.store));
    let e = env.t.host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    assert!(env.t.host.save_all().await.is_empty());
    sleep(Duration::from_secs(600)).await;
    assert_eq!(
        env.counting.count(),
        0,
        "no snapshot after the lease was lost"
    );
}

fn forget_req(id: knoggin_core::MemoryId) -> knoggin_core::ops::ForgetMemory {
    knoggin_core::ops::ForgetMemory {
        id,
        namespace: None,
    }
}

/// The summaries a new host over the same folder lists after this one stopped without a
/// final save, as after a crash.
async fn after_a_crash(env: &Env) -> Vec<String> {
    env.t.host.shutdown();
    let (host, _) = second_host(env, fake_config());
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let page = host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    page.items.into_iter().filter_map(|m| m.summary).collect()
}

/// How many memories the store lists now.
async fn listed(env: &Env, ctx: &RequestContext) -> usize {
    let page = env
        .t
        .host
        .list_memories(ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    page.items.len()
}

#[tokio::test]
async fn an_answered_forget_survives_a_crash() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    save(&env, &ctx, "to keep").await;
    assert!(env.t.host.save_all().await.is_empty());
    let done = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap();
    assert!(matches!(done, knoggin_http::host::Reply::Fresh(f) if f.deleted));
    assert_eq!(after_a_crash(&env).await, ["to keep"]);
}

#[tokio::test]
async fn a_forget_that_cannot_be_saved_answers_not_saved() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.counting.fail_next.store(1, Ordering::SeqCst);
    let key = Some("forget-once".to_owned());
    let e = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), key.clone())
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::Unavailable, Some("not_saved"), Some(1))
    );
    assert_eq!(listed(&env, &ctx).await, 0, "the memory stays removed");
    // The store task tries again by itself; the same key gets the first run's answer once
    // that save has gone through.
    let again = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), key)
        .await
        .unwrap();
    assert!(again.is_replayed());
    let answer: serde_json::Value = serde_json::from_slice(&again.into_json().unwrap()).unwrap();
    assert_eq!(answer["deleted"], true);
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 1);
    assert!(after_a_crash(&env).await.is_empty());
}

#[tokio::test]
async fn concurrent_forgets_share_snapshots() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let mut ids = Vec::new();
    for i in 0..20 {
        ids.push(save(&env, &ctx, &format!("memory {i}")).await);
    }
    assert!(env.t.host.save_all().await.is_empty());
    let before = env.counting.count();
    // The first save is held until every forget has been applied.
    let (release, stalled) = tokio::sync::oneshot::channel();
    *env.counting.stall_save.lock().unwrap() = Some(stalled);
    let forgets: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let host = env.t.host.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move { host.forget_memory(&ctx, forget_req(id), None).await })
        })
        .collect();
    while listed(&env, &ctx).await > 0 {
        sleep(Duration::from_millis(5)).await;
    }
    release.send(()).unwrap();
    for f in forgets {
        f.await.unwrap().unwrap();
    }
    let taken = env.counting.count() - before;
    assert!((1..=3).contains(&taken), "{taken} snapshots");
    assert!(after_a_crash(&env).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_forget_of_an_unknown_id_takes_no_snapshot() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let host = &env.t.host;
    let id = save(&env, &ctx, "kept").await;
    host.create_namespace(
        &ctx,
        serde_json::from_value(json!({ "name": "trip" })).unwrap(),
        None,
    )
    .await
    .unwrap();
    host.store_memory(
        &ctx,
        serde_json::from_value(json!({ "summary": "on the trip", "namespace": "trip" })).unwrap(),
        None,
    )
    .await
    .unwrap();
    assert!(host.save_all().await.is_empty());
    let saves = env.counting.count();
    let unknown = knoggin_core::MemoryId::from_uuid(uuid::Uuid::now_v7());
    let done = host
        .forget_memory(&ctx, forget_req(unknown), Some("unknown".into()))
        .await
        .unwrap();
    assert!(matches!(done, knoggin_http::host::Reply::Fresh(f) if !f.deleted));
    let namespace = |dry_run| knoggin_core::ops::DeleteNamespace {
        name: "trip".into(),
        force: true,
        dry_run,
    };
    // Dry runs remove nothing and answer without a snapshot.
    let dry = serde_json::from_value(json!({ "ids": [id], "dryRun": true })).unwrap();
    host.forget_memories(&ctx, dry, None).await.unwrap();
    host.delete_namespace(&ctx, namespace(true), None)
        .await
        .unwrap();
    assert_eq!(env.counting.count(), saves, "nothing was waited for");
    assert_eq!(listed(&env, &ctx).await, 1);
    // The real runs answer once a snapshot holds them.
    let real = serde_json::from_value(json!({ "ids": [id] })).unwrap();
    host.forget_memories(&ctx, real, None).await.unwrap();
    assert_eq!(env.counting.count(), saves + 1);
    host.delete_namespace(&ctx, namespace(false), None)
        .await
        .unwrap();
    assert_eq!(env.counting.count(), saves + 2);
}

#[tokio::test]
async fn a_cancelled_forget_request_does_not_cut_off_the_save() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    let saves = env.counting.count();
    let (release, stalled) = tokio::sync::oneshot::channel();
    *env.counting.stall_save.lock().unwrap() = Some(stalled);
    let host = env.t.host.clone();
    let c = ctx.clone();
    let request = tokio::spawn(async move { host.forget_memory(&c, forget_req(gone), None).await });
    // The forget's snapshot is being written when its request goes away.
    while env.counting.stall_save.lock().unwrap().is_some() {
        sleep(Duration::from_millis(5)).await;
    }
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    for _ in 0..400 {
        if env.counting.count() > saves {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(env.counting.count(), saves + 1);
    assert!(after_a_crash(&env).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_forget_while_the_upload_budget_is_used_up_answers_rate_limited() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    *env.counting.fail_with.lock().unwrap() = knoggin_http::host::BackendError::OverBudget;
    env.counting.fail_next.store(1, Ordering::SeqCst);
    let id = save(&env, &ctx, "one").await;
    sleep(Duration::from_millis(600)).await;
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 1);
    let e = env
        .t
        .host
        .forget_memory(&ctx, forget_req(id), None)
        .await
        .unwrap_err();
    assert_eq!((e.code, e.retry_after), (Code::RateLimited, Some(60)));
    assert_eq!(listed(&env, &ctx).await, 1, "nothing was removed");
}

#[tokio::test(start_paused = true)]
async fn a_forget_whose_save_hangs_answers_not_saved_after_twenty_seconds() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    let (_release, stalled) = tokio::sync::oneshot::channel::<()>();
    *env.counting.stall_save.lock().unwrap() = Some(stalled);
    let t0 = Instant::now();
    let e = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap_err();
    let waited = t0.elapsed();
    assert_eq!(
        (e.code, e.reason, e.retry_after),
        (Code::Unavailable, Some("not_saved"), Some(1))
    );
    assert!(
        waited >= Duration::from_secs(20) && waited < Duration::from_secs(21),
        "{waited:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_forget_answers_not_saved_with_the_stores_back_off() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.counting.fail_next.store(3, Ordering::SeqCst);
    let key = Some("forget-backoff".to_owned());
    // Each try sent again waits for the store task's next save, which fails and doubles
    // the back-off.
    let mut waits = Vec::new();
    for _ in 0..3 {
        let e = env
            .t
            .host
            .forget_memory(&ctx, forget_req(gone), key.clone())
            .await
            .unwrap_err();
        assert_eq!((e.code, e.reason), (Code::Unavailable, Some("not_saved")));
        waits.push(e.retry_after);
    }
    assert_eq!(waits, [Some(1), Some(2), Some(4)]);
    let again = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), key)
        .await
        .unwrap();
    assert!(again.is_replayed());
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_forget_waiting_for_its_save_leaves_room_for_other_requests() {
    let mut config = fake_config();
    config.limits.store_concurrency = 1;
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    let (release, stalled) = tokio::sync::oneshot::channel();
    *env.counting.stall_save.lock().unwrap() = Some(stalled);
    let host = env.t.host.clone();
    let c = ctx.clone();
    let forget = tokio::spawn(async move { host.forget_memory(&c, forget_req(gone), None).await });
    while env.counting.stall_save.lock().unwrap().is_some() {
        sleep(Duration::from_millis(5)).await;
    }
    // The forget waits for its snapshot; the store's one request place is free again.
    assert_eq!(listed(&env, &ctx).await, 0);
    release.send(()).unwrap();
    let done = forget.await.unwrap().unwrap();
    assert!(matches!(done, knoggin_http::host::Reply::Fresh(f) if f.deleted));
}

#[tokio::test(start_paused = true)]
async fn a_forget_sent_again_without_a_key_answers_once_the_first_is_saved() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    assert!(env.t.host.save_all().await.is_empty());
    let saves = env.counting.count();
    env.counting.fail_next.store(1, Ordering::SeqCst);
    let e = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap_err();
    assert_eq!((e.code, e.reason), (Code::Unavailable, Some("not_saved")));
    // Nothing is left to remove, but the answer waits for the store task's next save,
    // which holds the first removal.
    let again = env
        .t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap();
    assert!(matches!(again, knoggin_http::host::Reply::Fresh(f) if !f.deleted));
    assert_eq!(env.counting.count(), saves + 1);
    assert!(after_a_crash(&env).await.is_empty());
}

const HOUR_MS: i64 = 3_600_000;

/// The names of the store's snapshot files, lowest first.
fn snapshot_files(env: &Env) -> Vec<knoggin_core::snapshot::SnapshotName> {
    let dir = env.t.backend.store_dir(env.t.store);
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name();
            knoggin_core::snapshot::SnapshotName::from_file_name(name.to_str()?).ok()
        })
        .collect();
    names.sort();
    names
}

/// Whether the snapshot file `name` holds a memory with `summary`, opened with its own key.
fn file_holds(env: &Env, name: knoggin_core::snapshot::SnapshotName, summary: &str) -> bool {
    let path = env.t.backend.store_dir(env.t.store).join(name.file_name());
    let bytes = std::fs::read(path).unwrap();
    let (header, content) = knoggin_crypto::testing::open_snapshot(&bytes).unwrap();
    let store = knoggin_core::Store::decode(header.content_format, &content).unwrap();
    store.memories().any(|m| m.summary == summary)
}

/// A store with an older file, then a marked memory saved in a file of its own, then
/// forgotten (the forget's own snapshot), then `saves_after` more saves. Returns the file
/// before the forget, the undo point. With saves after it in the same ten minutes, the
/// windows alone no longer keep it.
async fn forgotten_marker(
    env: &Env,
    ctx: &RequestContext,
    saves_after: usize,
) -> knoggin_core::snapshot::SnapshotName {
    save(env, ctx, "kept").await;
    assert!(env.t.host.save_all().await.is_empty());
    let marker = save(env, ctx, "the marker").await;
    assert!(env.t.host.save_all().await.is_empty());
    let undo = *snapshot_files(env).last().unwrap();
    assert!(file_holds(env, undo, "the marker"));
    env.t
        .host
        .forget_memory(ctx, forget_req(marker), None)
        .await
        .unwrap();
    for i in 0..saves_after {
        save(env, ctx, &format!("after {i}")).await;
        assert!(env.t.host.save_all().await.is_empty());
    }
    undo
}

#[tokio::test]
async fn a_forget_keeps_older_snapshot_files_for_a_day() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let undo = forgotten_marker(&env, &ctx, 3).await;
    env.t.backend.thin_all(env.t.clock.now()).await;
    let files = snapshot_files(&env);
    // The file from before the forget is the undo point; the file older than it goes now,
    // and so do the later saves the windows do not keep: the forget's own snapshot stays
    // as the recorded newest, and the highest.
    assert_eq!(files[0], undo, "{files:?}");
    assert_eq!(files.len(), 3, "{files:?}");
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.pending_purges.len(), 1);
    // Almost a day later, at the next pass, it is still there.
    env.t.clock.advance(24 * HOUR_MS - 1);
    env.t.backend.thin_all(env.t.clock.now()).await;
    assert_eq!(snapshot_files(&env), files);
}

#[tokio::test]
async fn a_forget_removes_older_snapshot_files_after_a_day() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let undo = forgotten_marker(&env, &ctx, 0).await;
    env.t.clock.advance(25 * HOUR_MS);
    // The minute pass thins by the record: nothing from before the forget is left.
    save(&env, &ctx, "a day later").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.t.backend.thin_all(env.t.clock.now()).await;
    let files = snapshot_files(&env);
    assert!(!files.contains(&undo), "{files:?}");
    assert!(!files.is_empty());
    for name in files {
        assert!(!file_holds(&env, name, "the marker"), "{name}");
    }
}

#[tokio::test]
async fn a_due_purge_reaches_a_store_nobody_opens() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let undo = forgotten_marker(&env, &ctx, 0).await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.host.shutdown();
    env.t.clock.advance(25 * HOUR_MS);
    env.t.backend.thin_all(env.t.clock.now()).await;
    let files = snapshot_files(&env);
    assert!(!files.contains(&undo), "{files:?}");
    for name in files {
        assert!(!file_holds(&env, name, "the marker"), "{name}");
    }
}

#[tokio::test]
async fn an_interrupted_purge_finishes_at_the_next_pass() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let undo = forgotten_marker(&env, &ctx, 0).await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.clock.advance(25 * HOUR_MS);
    // A folder that refuses removals stops the pass.
    let dir = env.t.backend.store_dir(env.t.store);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Someone who may remove anything anyway (root) cannot see the interruption.
    let enforced = std::fs::write(dir.join("probe"), b"").is_err();
    env.t.backend.thin_all(env.t.clock.now()).await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_file(dir.join("probe"));
    if enforced {
        assert!(snapshot_files(&env).contains(&undo), "the pass was stopped");
    }
    env.t.backend.thin_all(env.t.clock.now()).await;
    assert!(!snapshot_files(&env).contains(&undo));
}

#[tokio::test]
async fn an_unreadable_newest_file_after_a_forget_locks_the_store() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "kept").await;
    let marker = save(&env, &ctx, "the marker").await;
    assert!(env.t.host.save_all().await.is_empty());
    env.t
        .host
        .forget_memory(&ctx, forget_req(marker), None)
        .await
        .unwrap();
    // No flush of the records: the forget's save wrote its record by itself.
    let newest = *snapshot_files(&env).last().unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.newest.and_then(|n| n.name()), Some(newest));
    env.t.host.shutdown();
    let path = env
        .t
        .backend
        .store_dir(env.t.store)
        .join(newest.file_name());
    std::fs::write(path, b"not a snapshot").unwrap();
    let (host, _) = second_host(&env, fake_config());
    let e = host.list_namespaces(&ctx).await.unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("snapshot_unreadable")),
        "never the older file that still holds the memory"
    );
}

#[tokio::test]
async fn the_local_open_answers_the_records_forget_counter() {
    // The host raises the loaded store's counter to it at every open.
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    env.t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.forget_epoch, 1);
    env.t.host.shutdown();
    let opened = knoggin_http::host::StoreBackend::open(&*env.t.backend, env.t.store, None)
        .await
        .unwrap();
    assert_eq!((opened.forget_epoch, opened.restore), (1, None));
}

#[tokio::test]
async fn a_forget_sent_again_after_its_record_write_was_lost_schedules_its_purge() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let gone = save(&env, &ctx, "to forget").await;
    save(&env, &ctx, "kept").await;
    assert!(env.t.host.save_all().await.is_empty());
    let before = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    let key = Some("forget-once".to_owned());
    env.t
        .host
        .forget_memory(&ctx, forget_req(gone), key.clone())
        .await
        .unwrap();
    env.t.host.shutdown();
    // The daemon died after the forget's file was written and before its record was.
    env.t
        .stores
        .update(env.t.user, env.t.store, |r| {
            *r = before.clone();
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    // The next daemon: a new backend and host over the same folder and records.
    let data = env.t.backend.store_dir(env.t.store);
    let data = data.parent().unwrap().parent().unwrap();
    let backend = std::sync::Arc::new(knoggin_http::host::LocalBackend::new(
        data,
        env.t.keys.clone(),
        env.t.stores.clone(),
        7,
        env.t.clock.clock(),
    ));
    let (_tx, rx) = tokio::sync::watch::channel(knoggin_http::testing::fake_model_state(
        knoggin_core::ops::ModelStatus::Loading,
    ));
    let embedder = knoggin_http::host::Embedder::new(rx, Default::default(), WAITS);
    let host = knoggin_http::StoreHost::new(fake_config(), backend, embedder);
    // It loads the forget's file; the forget sent again answers once the record holds it.
    let again = host
        .forget_memory(&ctx, forget_req(gone), key)
        .await
        .unwrap();
    assert!(again.is_replayed());
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.forget_epoch, 1, "{record:?}");
    assert_eq!(record.pending_purges.len(), 1, "{record:?}");
}

/// Marks snapshot `name` manual, as Snapshot now does, so that thinning keeps it while
/// later saves land in the same ten minutes.
async fn hold(env: &Env, name: knoggin_core::snapshot::SnapshotName) {
    let now = env.t.clock.now();
    env.t
        .stores
        .update(env.t.user, env.t.store, |r| {
            let mark = r.mark_of(name.into(), now).unwrap();
            mark.kind = knoggin_state::record::MarkKind::Manual;
            mark.keep_until_ms = Some(now + 7 * 24 * HOUR_MS);
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

/// A restore of `name` asked for at the backend's clock, as the restore route writes it.
async fn ask_restore(env: &Env, name: knoggin_core::snapshot::SnapshotName) {
    let now = env.t.clock.now();
    env.t
        .stores
        .update(env.t.user, env.t.store, |r| {
            r.ask_restore(name.into(), false, false, now).unwrap();
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
}

/// A local restore loads its snapshot, and its first save writes the record at once with
/// the restore done: a write saved after it survives a crash before any flush, instead of
/// the next open going back to the restore's snapshot.
#[tokio::test]
async fn a_local_restore_then_a_write_then_a_kill_keeps_the_write() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    save(&env, &ctx, "second").await;
    let second = env.t.host.close(env.t.store).await.unwrap().unwrap();
    env.t.backend.flush_records().await.unwrap();
    ask_restore(&env, first).await;
    assert_eq!(listed(&env, &ctx).await, 1, "the restore is loaded");
    env.t.host.save(env.t.store).await.unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.restore, None);
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.before),
        (
            knoggin_state::record::RestoreState::Done,
            Some(second.into())
        )
    );
    assert!(record.newest > Some(second.into()));
    save(&env, &ctx, "third").await;
    env.t.host.save(env.t.store).await.unwrap().unwrap();
    let mut got = after_a_crash(&env).await;
    got.sort();
    assert_eq!(got, ["first", "third"]);
}

/// A local restore whose snapshot is gone by the open fails as `snapshot_missing`, and the
/// store opens from its newest, as on a server.
#[tokio::test]
async fn a_local_restore_whose_snapshot_is_gone_fails_and_the_store_opens() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    save(&env, &ctx, "second").await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    ask_restore(&env, first).await;
    std::fs::remove_file(env.t.backend.store_dir(env.t.store).join(first.file_name())).unwrap();
    assert_eq!(listed(&env, &ctx).await, 2, "the newest is loaded");
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.restore, None);
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref()),
        (
            knoggin_state::record::RestoreState::Failed,
            Some("snapshot_missing")
        )
    );
}

/// The store call's `close` while the store's load still runs waits for the load and
/// closes what it opened: a store answered closed never opens afterwards, so a restore
/// asked before the close is what the next open loads.
#[tokio::test(start_paused = true)]
async fn a_close_during_a_load_waits_for_it_and_the_store_stays_closed() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "one").await;
    env.t.host.close(env.t.store).await.unwrap();
    *env.counting.open_delay.lock().unwrap() = Duration::from_secs(5);
    let (host, store) = (env.t.host.clone(), env.t.store);
    let opening = tokio::spawn(async move { host.open(store).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(env.t.host.store_status(store).state, StoreState::Waking);
    env.t.host.close(store).await.unwrap();
    assert!(!env.t.host.is_open(store), "closed after its load");
    opening.await.unwrap().unwrap();
    assert!(!env.t.host.is_open(store));
    // `save` waits for a load the same way, and leaves the store open.
    let (host, store) = (env.t.host.clone(), env.t.store);
    let opening = tokio::spawn(async move { host.open(store).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    env.t.host.save(store).await.unwrap();
    assert!(env.t.host.is_open(store));
    opening.await.unwrap().unwrap();
}

/// A local restore whose open before it was never flushed into the record keeps that
/// open's last save as the snapshot from before the restore, not the record's older
/// newest.
#[tokio::test]
async fn a_local_restore_keeps_an_unflushed_last_save_as_the_one_from_before() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    env.t.backend.flush_records().await.unwrap();
    save(&env, &ctx, "second").await;
    let second = env.t.host.close(env.t.store).await.unwrap().unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.newest, Some(first.into()), "not flushed");
    ask_restore(&env, first).await;
    assert_eq!(listed(&env, &ctx).await, 1, "the restore is loaded");
    env.t.host.save(env.t.store).await.unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.before),
        (
            knoggin_state::record::RestoreState::Done,
            Some(second.into())
        )
    );
    assert!(record.newest > Some(second.into()));
}

async fn chain_env(base_records: u32) -> (Env, SnapshotName) {
    let mut config = fake_config();
    config.timing.quiet = Duration::from_secs(3600);
    config.timing.longest = config.timing.quiet;
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let text = "x".repeat(63 * 1024);
    for i in 0..base_records {
        let req = serde_json::from_value(json!({
            "summary": format!("base memory {i}"),
            "fullText": text,
        }))
        .unwrap();
        env.t.host.store_memory(&ctx, req, None).await.unwrap();
    }
    let base = env.t.host.save(env.t.store).await.unwrap().unwrap();
    assert_eq!(
        env.counting.saves.lock().unwrap()[0].2,
        SnapshotFile {
            name: base,
            prev: None
        }
    );
    (env, base)
}

#[tokio::test(start_paused = true)]
async fn a_forget_in_fifteen_thousand_memories_writes_kilobytes_and_compacts_on_both_timers() {
    use knoggin_core::snapshot::WRITE_CONTENT_FORMAT;
    use knoggin_core::transfer::{ImportOutcome, OnConflict};
    use knoggin_core::{MemoryId, Store, Timestamp};
    use knoggin_crypto::container::Header;
    use tokio::time::{advance, timeout};

    let mut config = fake_config();
    config.timing.quiet = Duration::from_secs(3600);
    config.timing.longest = config.timing.quiet;
    let model = config.model.clone();
    let env = Env::with_config(config, false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let now = Timestamp::from_millis(env.t.clock.now());
    let store = env.t.store;
    let name = SnapshotName::new(1, 1).unwrap();
    let mut seed = Store::create(store, model, now);
    let text = "x".repeat(1024);
    let mut ids = Vec::new();
    for i in 0..15_000 {
        let id = MemoryId::from_uuid(uuid::Uuid::from_u128(i + 1));
        // Import preserves the shape of an existing store. Saving all the fixtures in
        // one timestamp would give the oldest IDs thousands of automatic temporal edges.
        let memory = serde_json::from_value(json!({
            "type": "memory", "id": id, "namespace": "default", "createdAt": now,
            "summary": "seed memory", "fullText": text, "phase": "full",
        }))
        .unwrap();
        assert_eq!(
            seed.import_record(memory, OnConflict::Error, now).unwrap(),
            ImportOutcome::Imported
        );
        if i < 22 {
            ids.push(id);
        }
    }
    assert_eq!(seed.summary().memory_count, 15_000);
    let (key, wrapped) = env
        .t
        .keys
        .generate(knoggin_crypto::KeyScope {
            store,
            generation: 1,
        })
        .await
        .unwrap();
    let header = Header::new(
        store,
        1,
        1,
        now.millis() as u64,
        WRITE_CONTENT_FORMAT,
        wrapped,
    );
    let bytes = knoggin_crypto::testing::seal_to_vec(header, key, seed.encode_full().0);
    assert!(bytes.len() > 12 * 1024 * 1024);
    let dir = env.t.backend.store_dir(store);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name.file_name()), bytes).unwrap();
    drop(seed);
    env.t.host.open(store).await.unwrap();

    env.t
        .host
        .forget_memory(&ctx, forget_req(ids[0]), None)
        .await
        .unwrap();
    let first = env.counting.saves.lock().unwrap()[0];
    assert_eq!(first.2.prev, Some(name));
    let bytes = std::fs::metadata(dir.join(first.2.file_name()))
        .unwrap()
        .len();
    eprintln!("First forget in a 15,000-memory store wrote {bytes} bytes");
    assert!(bytes < 4 * 1024, "the forget uploaded {bytes} bytes");
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.forget_epoch, 1);
    assert_eq!(record.newest, Some(first.2.name.into()));
    assert_eq!(record.pending_purges[0].due_ms, None);
    assert!(record.rebase.is_some());
    env.counting.save_finished.notified().await;
    advance(Duration::from_millis(29_999)).await;
    assert_eq!(env.counting.count(), 1);
    advance(Duration::from_millis(1)).await;
    timeout(
        Duration::from_secs(1),
        env.counting.save_finished.notified(),
    )
    .await
    .unwrap();
    assert_eq!(env.counting.count(), 2);
    assert_eq!(env.counting.saves.lock().unwrap()[1].2.prev, None);
    assert!(env.counting.times()[1] - first.0 <= Duration::from_millis(30_001));
    let armed = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert!(armed.rebase.is_none());
    assert!(armed.pending_purges[0].due_ms.is_some());

    let first_forget = Instant::now();
    for (i, id) in ids[1..].iter().enumerate() {
        if i != 0 {
            advance(Duration::from_secs(29)).await;
        }
        env.t
            .host
            .forget_memory(&ctx, forget_req(*id), None)
            .await
            .unwrap();
        assert_eq!(env.counting.count(), 3 + i);
        assert!(
            env.counting
                .saves
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .2
                .prev
                .is_some()
        );
        env.counting.save_finished.notified().await;
    }
    advance(Duration::from_millis(599_999).saturating_sub(first_forget.elapsed())).await;
    assert_eq!(env.counting.count(), 23);
    advance(Duration::from_millis(1)).await;
    timeout(
        Duration::from_secs(1),
        env.counting.save_finished.notified(),
    )
    .await
    .unwrap();
    assert_eq!(env.counting.count(), 24);
    assert!(env.counting.saves.lock().unwrap()[23].2.prev.is_none());
    assert!(env.counting.times()[23] - first_forget <= Duration::from_millis(600_001));
}

#[tokio::test(start_paused = true)]
async fn the_daemons_minute_pass_recovers_a_crash_and_purges_the_old_chain_when_due() {
    let (env, base) = chain_env(26).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let id = save(&env, &ctx, "the forgotten marker").await;
    let before = env.t.host.save(env.t.store).await.unwrap().unwrap();
    env.t
        .host
        .forget_memory(&ctx, forget_req(id), None)
        .await
        .unwrap();
    let change = env.counting.saves.lock().unwrap().last().unwrap().2;
    assert_eq!(change.prev, Some(before));
    let r = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(r.pending_purges[0].due_ms, None);
    env.t.host.shutdown();

    env.t.clock.advance(60_000);
    let restarted = restarted_host(&env);
    env.t.backend.maintain(env.t.clock.now(), &restarted).await;
    let r = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(r.rebase, None);
    let purge = r.pending_purges[0];
    assert_eq!(purge.first, change.name.into());
    assert_eq!(purge.below, r.newest.unwrap());
    assert!(r.newest.unwrap() > change.name.into());
    let file = purge.below.name().unwrap();
    assert!(!file_holds(&env, file, "the forgotten marker"));
    let due = purge.due_ms.unwrap();
    assert!(due > env.t.clock.now() + 24 * HOUR_MS);
    env.t.backend.thin_all(due - 1).await;
    assert!(snapshot_files(&env).contains(&base));
    env.t.backend.thin_all(due).await;
    assert_eq!(snapshot_files(&env), [file]);
    assert_eq!(
        std::fs::read_dir(env.t.backend.store_dir(env.t.store))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn a_small_forget_checks_current_sibling_and_kept_usage_after_ack() {
    use knoggin_core::{Sensitive, StoreId};
    use knoggin_state::{NewStore, StateError};

    let (env, _) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let marker = save(&env, &ctx, "low-cost forget").await;
    let parent = env.t.host.save(store).await.unwrap().unwrap();
    env.t.host.close(store).await.unwrap();
    env.t.backend.flush_store(store).await.unwrap();
    let path = env
        .t
        .stores
        .get(store)
        .await
        .unwrap()
        .unwrap()
        .value
        .snapshot_bytes;
    let sibling = StoreId::from_uuid(uuid::Uuid::now_v7());
    env.t
        .stores
        .create_app(
            env.t.user,
            NewStore {
                id: sibling,
                name: Sensitive::new("sibling".into()),
            },
            env.t.clock.now(),
        )
        .await
        .unwrap();
    // The opened store has no fresh allowance sample when its sibling grows.
    let sibling_bytes = 2_000_000;
    let kept = 1_000_000;
    env.t
        .backend
        .set_quota(Some(path + sibling_bytes + kept + 1));
    env.t.host.open(store).await.unwrap();
    env.t
        .stores
        .update(env.t.user, sibling, |r| {
            r.snapshot_bytes = sibling_bytes;
            r.kept_bytes = kept;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    env.counting.fail_full.store(true, Ordering::SeqCst);
    env.t
        .host
        .forget_memory(&ctx, forget_req(marker), None)
        .await
        .unwrap();
    let waiting = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert!(waiting.rebase.is_some());
    assert_eq!(
        env.counting.saves.lock().unwrap().last().unwrap().2.prev,
        Some(parent)
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while env.counting.failures.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(env.counting.reserves.lock().unwrap().contains(&0));

    env.counting.fail_full.store(false, Ordering::SeqCst);
    env.t.host.save(store).await.unwrap();
    let clean = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(clean.rebase, None);
    assert!(clean.pending_purges[0].due_ms.is_some());
}

#[tokio::test]
async fn close_compacts_when_an_ordinary_change_does_not_fit() {
    use knoggin_http::host::BackendError;

    let (env, _) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let marker = save(&env, &ctx, "a marker to forget").await;
    env.t.host.save(store).await.unwrap();
    env.t
        .host
        .forget_memory(&ctx, forget_req(marker), None)
        .await
        .unwrap();
    let waiting = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert!(waiting.rebase.is_some());
    save(&env, &ctx, "buffered change").await;
    let expected = exported_records(&env.t.host, &ctx).await;

    *env.counting.fail_with.lock().unwrap() = BackendError::OverQuota;
    env.counting.fail_next.store(1, Ordering::SeqCst);
    let full = env.t.host.close(store).await.unwrap().unwrap();
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.counting.saves.lock().unwrap().last().unwrap().2,
        SnapshotFile {
            name: full,
            prev: None
        }
    );
    let done = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(done.rebase, None);
    assert_eq!(done.pending_purges[0].below, full.into());
    assert_eq!(
        exported_records(&restarted_host(&env), &ctx).await,
        expected
    );
}

async fn append_change(env: &Env, prev: SnapshotName, summary: &str) -> SnapshotFile {
    save(env, &env.t.ctx(Permissions::READ_WRITE), summary).await;
    let name = env.t.host.save(env.t.store).await.unwrap().unwrap();
    let file = SnapshotFile {
        name,
        prev: Some(prev),
    };
    assert_eq!(env.counting.saves.lock().unwrap().last().unwrap().2, file);
    file
}

fn restarted_host(env: &Env) -> std::sync::Arc<knoggin_http::StoreHost> {
    let dir = env.t.backend.store_dir(env.t.store);
    let backend = knoggin_http::host::LocalBackend::new(
        dir.parent().unwrap().parent().unwrap(),
        env.t.keys.clone(),
        env.t.stores.clone(),
        7,
        env.t.clock.clock(),
    );
    let embedder =
        knoggin_http::host::Embedder::new(env.t.model.subscribe(), Default::default(), WAITS);
    knoggin_http::StoreHost::new(fake_config(), std::sync::Arc::new(backend), embedder)
}

async fn exported_records(host: &knoggin_http::StoreHost, ctx: &RequestContext) -> Vec<u8> {
    use futures_util::StreamExt;
    let mut export = host.export(ctx).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(frame) = export.next().await {
        bytes.extend_from_slice(&frame.unwrap());
    }
    // The first line's export time changes. Every saved record must be byte-identical.
    let header_end = bytes.iter().position(|b| *b == b'\n').unwrap();
    bytes.split_off(header_end + 1)
}

#[tokio::test]
async fn a_full_copy_and_changes_reopen_equal_after_a_crash_before_record_flush() {
    let (env, base) = chain_env(10).await;
    // The change in the next open uses a different data key from the base.
    env.t.host.close(env.t.store).await.unwrap();
    let change = append_change(&env, base, "later").await;
    assert!(base.generation() < change.name.generation());
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(
        record.newest,
        Some(base.into()),
        "the change reached disk before its record"
    );
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let before = exported_records(&env.t.host, &ctx).await;
    env.t.host.shutdown();
    let reopened = restarted_host(&env);
    assert_eq!(exported_records(&reopened, &ctx).await, before);
}

#[tokio::test]
async fn a_cold_restore_can_undo_to_a_change_saved_before_the_record_flush() {
    // Leave room for the forget itself and both of the changes after it.
    let (env, base) = chain_env(40).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let forgotten = save(&env, &ctx, "before forgetting").await;
    let target = env.t.host.save(store).await.unwrap().unwrap();
    assert!(target > base);
    env.t
        .host
        .forget_memory(&ctx, forget_req(forgotten), None)
        .await
        .unwrap();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    let forget = record.newest.unwrap().name().unwrap();
    let recovered = append_change(&env, forget, "published before the crash").await;
    let expected = exported_records(&env.t.host, &ctx).await;
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.newest, Some(forget.into()));
    let corrupt = append_change(&env, recovered.name, "unreadable after the crash").await;
    env.t.host.shutdown();
    damage_body(&env, corrupt);

    assert!(matches!(
        try_restore(&env, target, false, None).await,
        Err(BeginRefused::Refused(RestoreRefused::UndoesForgets))
    ));
    let id = try_restore(&env, target, true, None).await.unwrap();
    let cold = restarted_host(&env);
    cold.open(store).await.unwrap();
    cold.save(store).await.unwrap().unwrap();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.id, last.state, last.before),
        (id, RestoreState::Done, Some(recovered.name.into()))
    );
    assert_ne!(exported_records(&cold, &ctx).await, expected);
    assert!(file_holds(
        &env,
        record.newest.unwrap().name().unwrap(),
        "before forgetting"
    ));
    cold.close(store).await.unwrap();

    try_restore(&env, recovered.name, false, Some(id))
        .await
        .unwrap();
    cold.open(store).await.unwrap();
    cold.save(store).await.unwrap().unwrap();
    assert_eq!(exported_records(&cold, &ctx).await, expected);
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.last_restore.unwrap().undoes, Some(id));
    assert!(!record.pending_purges.is_empty());
}

type PausedCommit = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Pause at the durable record write, after the real backend has published its file.
#[derive(Debug)]
struct PauseRestoreCommit {
    inner: knoggin_state::LocalFileDb,
    next: std::sync::Mutex<Option<PausedCommit>>,
}

impl PauseRestoreCommit {
    fn pause_next(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (ready, published) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        *self.next.lock().unwrap() = Some((ready, wait));
        (published, resume)
    }
}

#[async_trait::async_trait]
impl knoggin_state::StateDb for PauseRestoreCommit {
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
        let commits = writes.iter().any(|write| {
            matches!(write, knoggin_state::Write::Put { item, .. } if item.doc["last_restore"]["state"] == "done")
        });
        if commits {
            let pause = self.next.lock().unwrap().take();
            if let Some((ready, wait)) = pause {
                ready.send(()).unwrap();
                wait.await.map_err(|_| {
                    knoggin_state::StateError::Unavailable("restore interrupted".into())
                })?;
            }
        }
        self.inner.write(writes).await
    }
}

#[tokio::test]
async fn minute_thinning_keeps_the_undo_path_across_an_interrupted_restore() {
    use knoggin_core::Sensitive;
    use knoggin_http::host::{Embedder, LocalBackend};
    use knoggin_state::{LocalFileDb, NewStore, NewUser, StateError, Stores, Users};
    use std::sync::Arc;

    let (env, base) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let middle = append_change(&env, base, "first unflushed change").await;
    let tip = append_change(&env, middle.name, "latest unflushed change").await;
    let expected = exported_records(&env.t.host, &ctx).await;
    env.t.host.close(store).await.unwrap();
    let id = begin_restore(&env, base).await;
    let waiting = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(waiting.newest, Some(base.into()));
    env.t.host.shutdown();

    let now = env.t.clock.now();
    let db = Arc::new(PauseRestoreCommit {
        inner: LocalFileDb::in_memory(env.t.clock.clock()),
        next: Default::default(),
    });
    let fields = Arc::new(knoggin_state::testing::test_field_keys());
    let records = Stores::new(db.clone(), fields.clone());
    Users::new(db.clone(), fields)
        .create(
            NewUser {
                id: env.t.user,
                issuer: "local".into(),
                subject: Sensitive::new("local".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            NewStore {
                id: store,
                name: waiting.name.clone(),
            },
            now,
        )
        .await
        .unwrap();
    records
        .update(env.t.user, store, |r| {
            *r = waiting.clone();
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();

    let dir = env.t.backend.store_dir(store);
    let restart = || {
        let backend = Arc::new(LocalBackend::new(
            dir.parent().unwrap().parent().unwrap(),
            env.t.keys.clone(),
            records.clone(),
            7,
            env.t.clock.clock(),
        ));
        let embedder = Embedder::new(env.t.model.subscribe(), Default::default(), WAITS);
        (
            knoggin_http::StoreHost::new(fake_config(), backend.clone(), embedder),
            backend,
        )
    };
    let (first, backend) = restart();
    let (published, interrupt) = db.pause_next();
    first.open(store).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), published)
        .await
        .unwrap()
        .unwrap();
    let files = backend.files(store).await.unwrap();
    let interrupted_output = files[0].name;
    assert!(interrupted_output > tip.name);
    assert!(files[0].prev.is_none());
    assert!(file_holds(&env, interrupted_output, "base memory 0"));
    first.shutdown();
    drop(interrupt);

    // A cold minute pass sees the prior attempt's published file. All these files share
    // the same retention windows, so the output would otherwise beat the normal tip.
    let (retry, backend) = restart();
    backend.thin_all(now).await;
    assert!(dir.join(interrupted_output.file_name()).is_file());
    assert!(dir.join(middle.file_name()).is_file());
    assert!(dir.join(tip.file_name()).is_file());

    let (published, commit) = db.pause_next();
    retry.open(store).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), published)
        .await
        .unwrap()
        .unwrap();
    let running = records.get(store).await.unwrap().unwrap().value;
    let last = running.last_restore.unwrap();
    assert_eq!(
        (last.id, last.state, last.before),
        (id, RestoreState::Running, None)
    );
    assert_eq!(running.newest, Some(base.into()));
    let output = backend.files(store).await.unwrap()[0].name;
    assert!(output > interrupted_output);
    tokio::time::timeout(Duration::from_secs(10), backend.thin_all(now))
        .await
        .unwrap();
    assert!(dir.join(middle.file_name()).is_file());
    assert!(dir.join(tip.file_name()).is_file());
    assert!(dir.join(output.file_name()).is_file());
    commit.send(()).unwrap();
    assert_eq!(retry.save(store).await.unwrap(), Some(output));
    let done = records.get(store).await.unwrap().unwrap().value;
    let last = done.last_restore.unwrap();
    assert_eq!(
        (last.id, last.state, last.before),
        (id, RestoreState::Done, Some(tip.name.into()))
    );
    assert!(
        done.marks.iter().any(|m| m.name == tip.name.into()
            && m.kind == knoggin_state::record::MarkKind::BeforeRestore)
    );
    backend.thin_all(now).await;
    assert!(dir.join(middle.file_name()).is_file());
    assert!(dir.join(tip.file_name()).is_file());

    retry.close(store).await.unwrap();
    records
        .update(env.t.user, store, |r| {
            r.begin_restore(
                &knoggin_state::record::RestoreAsk {
                    id: uuid::Uuid::now_v7(),
                    target: tip.name.into(),
                    by: knoggin_state::record::Actor::Local,
                    person: true,
                    undo_forgets: false,
                    below_floor: false,
                    undoes: Some(id),
                    scope_restore: None,
                },
                now,
            )
            .unwrap();
            Ok::<(), StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(exported_records(&retry, &ctx).await, expected);
}

#[tokio::test]
async fn an_incomplete_unflushed_tip_is_not_written_to_the_record_after_reopen() {
    let (env, base) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let good = append_change(&env, base, "recorded").await;
    env.t.backend.flush_store(store).await.unwrap();
    let expected = exported_records(&env.t.host, &ctx).await;
    let middle = append_change(&env, good.name, "missing predecessor").await;
    let tip = append_change(&env, middle.name, "incomplete tip").await;
    env.t.host.close(store).await.unwrap();
    let dir = env.t.backend.store_dir(store);
    std::fs::remove_file(dir.join(middle.file_name())).unwrap();

    assert_eq!(exported_records(&env.t.host, &ctx).await, expected);
    assert!(
        dir.join(tip.file_name()).exists(),
        "the incomplete tip waits"
    );
    env.t.backend.flush_records().await.unwrap();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.newest, Some(good.name.into()));
    env.t.host.shutdown();
    assert_eq!(
        exported_records(&restarted_host(&env), &ctx).await,
        expected
    );
}

#[tokio::test]
async fn a_corrupt_newer_candidate_does_not_discard_the_loaded_saves_record() {
    let (env, base) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let good = append_change(&env, base, "unflushed but readable").await;
    let expected = exported_records(&env.t.host, &ctx).await;
    env.t.host.close(store).await.unwrap();

    // A separate process publishes a newer change without handing its metadata to the
    // backend that still tracks the good save.
    let writer = restarted_host(&env);
    writer
        .store_memory(&ctx, mem("unreadable"), None)
        .await
        .unwrap();
    let bad = writer.save(store).await.unwrap().unwrap();
    writer.shutdown();
    let bad = SnapshotFile {
        name: bad,
        prev: Some(good.name),
    };
    damage_body(&env, bad);
    assert_eq!(
        env.t.stores.get(store).await.unwrap().unwrap().value.newest,
        Some(base.into())
    );

    let (entered, falling_back) = tokio::sync::oneshot::channel();
    let (finish, resume) = tokio::sync::oneshot::channel();
    *env.counting.stall_fallback.lock().unwrap() = Some((entered, resume));
    let host = env.t.host.clone();
    let opening = tokio::spawn(async move { host.open(store).await });
    tokio::time::timeout(Duration::from_secs(10), falling_back)
        .await
        .unwrap()
        .unwrap();
    let flushing = env.t.backend.flush_store(store);
    tokio::pin!(flushing);
    assert!(futures_util::poll!(&mut flushing).is_pending());
    finish.send(()).unwrap();
    opening.await.unwrap().unwrap();
    flushing.await.unwrap();
    assert_eq!(exported_records(&env.t.host, &ctx).await, expected);
    let files = env.t.backend.files(store).await.unwrap();
    let good_bytes = files
        .iter()
        .filter(|f| f.name == base || f.name == good.name)
        .map(|f| f.size_bytes)
        .sum();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(
        (record.newest, record.snapshot_bytes, record.memory_count),
        (Some(good.name.into()), good_bytes, 27)
    );
    env.t.host.shutdown();
    assert_eq!(
        exported_records(&restarted_host(&env), &ctx).await,
        expected
    );
}

#[tokio::test]
async fn an_explicit_restore_can_recover_when_the_normal_line_has_an_io_error() {
    let env = Env::new(false).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "recovery point").await;
    let target = env.t.host.save(store).await.unwrap().unwrap();
    hold(&env, target).await;
    let expected = exported_records(&env.t.host, &ctx).await;
    save(&env, &ctx, "later").await;
    let newest = env.t.host.close(store).await.unwrap().unwrap();
    env.t.backend.flush_store(store).await.unwrap();

    // A directory remains in the listing and deterministically fails the header read.
    let dir = env.t.backend.store_dir(store);
    let normal = dir.join(newest.file_name());
    std::fs::remove_file(&normal).unwrap();
    std::fs::create_dir(&normal).unwrap();
    let chosen = dir.join(target.file_name());
    let bytes = std::fs::read(&chosen).unwrap();
    std::fs::remove_file(&chosen).unwrap();
    std::fs::create_dir(&chosen).unwrap();
    let id = begin_restore(&env, target).await;
    assert_eq!(
        env.t.host.open(store).await.unwrap_err().code,
        Code::Unavailable
    );
    let running = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(running.waiting_restore(), Some((id, target.into())));
    assert_eq!(running.newest, Some(newest.into()));

    std::fs::remove_dir(&chosen).unwrap();
    std::fs::write(&chosen, bytes).unwrap();
    env.t.host.open(store).await.unwrap();
    assert!(env.t.host.save(store).await.unwrap().unwrap() > newest);
    assert_eq!(exported_records(&env.t.host, &ctx).await, expected);
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.id, last.state, last.before),
        (id, RestoreState::Done, None)
    );
    assert!(
        record
            .marks
            .iter()
            .all(|m| m.kind != knoggin_state::record::MarkKind::BeforeRestore)
    );
}

#[tokio::test]
async fn a_retried_change_replaces_a_sibling_with_the_bytes_of_its_own_path() {
    use knoggin_http::host::BackendError;

    let (env, base) = chain_env(10).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "in the first upload").await;
    env.counting.lose_save_answer.store(true, Ordering::SeqCst);
    assert_eq!(env.t.host.save(store).await, Err(BackendError::Unavailable));
    let sibling = env.counting.saves.lock().unwrap().last().unwrap().2;
    assert_eq!(sibling.prev, Some(base));
    env.t.backend.flush_store(store).await.unwrap();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.newest, Some(sibling.name.into()));

    let retry = append_change(&env, base, "with the retry").await;
    assert_eq!(retry.name.sequence(), sibling.name.sequence() + 1);
    let files = env.t.backend.files(store).await.unwrap();
    let bytes: u64 = files
        .iter()
        .filter(|f| f.name == base || f.name == retry.name)
        .map(|f| f.size_bytes)
        .sum();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(
        (record.newest, record.snapshot_bytes),
        (Some(retry.name.into()), bytes)
    );
    let before = exported_records(&env.t.host, &ctx).await;
    env.t.host.shutdown();
    assert_eq!(exported_records(&restarted_host(&env), &ctx).await, before);
}

fn damage_body(env: &Env, file: SnapshotFile) {
    let path = env.t.backend.store_dir(env.t.store).join(file.file_name());
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();
}

#[tokio::test]
async fn a_corrupt_middle_change_above_the_record_falls_back_to_the_last_good_point() {
    let (env, base) = chain_env(26).await;
    let good = append_change(&env, base, "committed").await;
    env.t.backend.flush_records().await.unwrap();
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let committed = exported_records(&env.t.host, &ctx).await;
    let bad = append_change(&env, good.name, "corrupt").await;
    append_change(&env, bad.name, "depends on corrupt").await;
    env.t.host.shutdown();
    damage_body(&env, bad);
    assert_eq!(
        exported_records(&restarted_host(&env), &ctx).await,
        committed
    );
}

#[tokio::test]
async fn a_corrupt_middle_change_on_the_committed_path_locks_the_store() {
    let (env, base) = chain_env(26).await;
    let bad = append_change(&env, base, "middle").await;
    append_change(&env, bad.name, "committed").await;
    env.t.backend.flush_records().await.unwrap();
    env.t.host.shutdown();
    damage_body(&env, bad);
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let e = restarted_host(&env)
        .list_namespaces(&ctx)
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.reason),
        (Code::StoreLocked, Some("snapshot_unreadable"))
    );
}

#[tokio::test]
async fn restoring_a_middle_change_writes_a_self_contained_full_copy() {
    use knoggin_http::host::StoreBackend;

    let (env, base) = chain_env(26).await;
    let middle = append_change(&env, base, "restored").await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let expected = exported_records(&env.t.host, &ctx).await;
    let latest = append_change(&env, middle.name, "later").await;
    env.t.host.close(env.t.store).await.unwrap();
    ask_restore(&env, middle.name).await;
    env.t.host.open(env.t.store).await.unwrap();
    let restored = env.t.host.save(env.t.store).await.unwrap().unwrap();
    assert!(restored.generation() > latest.name.generation());
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(
        record.last_restore.unwrap().before,
        Some(latest.name.into())
    );
    assert_eq!(record.newest, Some(restored.into()));
    assert_eq!(exported_records(&env.t.host, &ctx).await, expected);
    env.t.host.shutdown();
    let opened = env.t.backend.open(env.t.store, None).await.unwrap();
    assert_eq!(
        opened.chain.into_iter().map(|s| s.file).collect::<Vec<_>>(),
        vec![SnapshotFile {
            name: restored,
            prev: None
        }]
    );
    assert_eq!(
        exported_records(&restarted_host(&env), &ctx).await,
        expected
    );
}

#[tokio::test]
async fn park_saves_the_change_before_compacting_the_chain() {
    let (env, base) = chain_env(10).await;
    let first = append_change(&env, base, "first change").await;
    save(&env, &env.t.ctx(Permissions::READ_WRITE), "last change").await;
    assert!(env.t.host.save_all().await.is_empty());
    let saves = env.counting.saves.lock().unwrap();
    assert_eq!(saves.len(), 4);
    assert_eq!(saves[2].2.prev, Some(first.name));
    assert_eq!(saves[3].2.prev, None);
    assert!(saves[2].2.name < saves[3].2.name);
}

#[tokio::test]
async fn park_saves_a_small_change_before_trying_the_full_copy() {
    use knoggin_core::snapshot::{ChainPolicy, ChainStats, must_rebase};
    use knoggin_http::host::BackendError;

    let (env, base) = chain_env(26).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    let first = append_change(&env, base, "small change").await;
    save(&env, &ctx, "last change before park").await;
    let expected = exported_records(&env.t.host, &ctx).await;
    env.counting.fail_full.store(true, Ordering::SeqCst);
    assert_eq!(
        env.t.host.save_all().await,
        vec![(store, BackendError::Unavailable)]
    );
    assert_eq!(env.counting.failures.load(Ordering::SeqCst), 1);
    assert!(!env.t.host.has_unsaved(store));
    let last = env.counting.saves.lock().unwrap().last().unwrap().2;
    assert_eq!(last.prev, Some(first.name));
    let dir = env.t.backend.store_dir(store);
    let len = |file: SnapshotFile| std::fs::metadata(dir.join(file.file_name())).unwrap().len();
    let stats = ChainStats {
        base_bytes: len(SnapshotFile {
            name: base,
            prev: None,
        }),
        change_bytes: len(first),
        change_files: 1,
        generations: 1,
    };
    assert_eq!(
        must_rebase(&ChainPolicy::LOCAL, &stats, len(last), false),
        None
    );

    let recovered = restarted_host(&env);
    assert_eq!(exported_records(&recovered, &ctx).await, expected);
    recovered.shutdown();
    env.counting.fail_full.store(false, Ordering::SeqCst);
    assert!(env.t.host.save_all().await.is_empty());
    let full = env.counting.saves.lock().unwrap().last().unwrap().2;
    assert_eq!(full.prev, None);
    assert!(full.name > last.name);
}

/// A restore of `name` as a person asks for it at the backend's clock.
async fn begin_restore(env: &Env, name: knoggin_core::snapshot::SnapshotName) -> uuid::Uuid {
    try_restore(env, name, false, None).await.unwrap()
}

async fn try_restore(
    env: &Env,
    name: SnapshotName,
    undo_forgets: bool,
    undoes: Option<uuid::Uuid>,
) -> Result<uuid::Uuid, BeginRefused> {
    let now = env.t.clock.now();
    let id = uuid::Uuid::now_v7();
    let ask = knoggin_state::record::RestoreAsk {
        id,
        target: name.into(),
        by: knoggin_state::record::Actor::Local,
        person: true,
        undo_forgets,
        below_floor: false,
        undoes,
        scope_restore: None,
    };
    let (result, _) = env
        .t
        .stores
        .update(env.t.user, env.t.store, |r| {
            Ok::<_, knoggin_state::StateError>(r.begin_restore(&ask, now))
        })
        .await
        .unwrap();
    result.map(|()| id)
}

#[tokio::test]
async fn a_cancelled_restore_reserves_its_names_after_thinning() {
    use knoggin_http::host::BackendError;

    let env = Env::new(false).await;
    let store = env.t.store;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "still here").await;
    let forgotten = save(&env, &ctx, "forgotten").await;
    let target = env.t.host.save(store).await.unwrap().unwrap();
    hold(&env, target).await;
    env.t
        .host
        .forget_memory(&ctx, forget_req(forgotten), None)
        .await
        .unwrap();
    let expected = exported_records(&env.t.host, &ctx).await;
    env.t.host.close(store).await.unwrap();
    // Consume the notification from the last save before waiting for the restore's save.
    env.counting.save_entered.notified().await;
    let (release, stall) = tokio::sync::oneshot::channel();
    *env.counting.stall_save.lock().unwrap() = Some(stall);
    let id = try_restore(&env, target, true, None).await.unwrap();
    env.t.host.open(store).await.unwrap();
    env.counting.save_entered.notified().await;
    let now = env.t.clock.now();
    env.t
        .stores
        .update(env.t.user, store, |r| {
            assert_eq!(
                r.last_restore.as_ref().unwrap().state,
                RestoreState::Running
            );
            assert_eq!(r.last_restore.as_ref().unwrap().id, id);
            r.cancel_restore(Some(now));
            Ok::<(), knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        env.t.host.close(store).await,
        Ok(None) | Err(BackendError::Deleted)
    ));
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(
        record.last_restore.as_ref().unwrap().state,
        RestoreState::Cancelled
    );
    let refused = env.t.backend.files(store).await.unwrap()[0].name;
    assert!(record.abandoned(refused.into()));
    assert!(file_holds(&env, refused, "forgotten"));

    assert_eq!(exported_records(&env.t.host, &ctx).await, expected);
    assert_eq!(env.t.host.close(store).await.unwrap(), None);
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    let boundary = record.abandoned[0].to.unwrap();
    assert!(boundary > refused.into());
    env.t.clock.advance(26 * HOUR_MS);
    env.t.backend.thin_all(env.t.clock.now()).await;
    assert!(
        !env.t
            .backend
            .store_dir(store)
            .join(refused.file_name())
            .exists()
    );

    save(&env, &ctx, "saved after thinning").await;
    let saved = env.t.host.close(store).await.unwrap().unwrap();
    assert!(knoggin_state::record::Newest::from(saved) >= boundary);
    env.t.backend.flush_store(store).await.unwrap();
    let record = env.t.stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(record.newest, Some(saved.into()));
    assert!(!record.abandoned(saved.into()));
    let reopened = restarted_host(&env);
    let page = reopened
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    let mut got: Vec<_> = page.items.into_iter().filter_map(|m| m.summary).collect();
    got.sort();
    assert_eq!(got, ["saved after thinning", "still here"]);
}

/// A restore asked for while the store is closed, with the daemon gone before the store
/// opened again: the next daemon's first open loads it and commits it.
#[tokio::test]
async fn a_restore_survives_a_crash_before_reopen() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    save(&env, &ctx, "second").await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    let second = env.t.backend.files(env.t.store).await.unwrap()[0].name;
    let id = begin_restore(&env, first).await;
    env.t.host.shutdown();
    let (host, _) = second_host(&env, fake_config());
    let page = host
        .list_memories(&ctx, serde_json::from_value(json!({})).unwrap())
        .await
        .unwrap();
    let got: Vec<String> = page.items.into_iter().filter_map(|m| m.summary).collect();
    assert_eq!(got, ["first"]);
    host.save(env.t.store).await.unwrap();
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.id, last.state, last.before),
        (
            id,
            knoggin_state::record::RestoreState::Done,
            Some(second.into())
        )
    );
}

/// A restore whose snapshot cannot be read ends as failed with the reason, and the store
/// opens from its newest instead of staying locked.
#[tokio::test]
async fn an_unusable_restore_snapshot_fails_and_the_store_still_opens() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    save(&env, &ctx, "second").await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    begin_restore(&env, first).await;
    let path = env.t.backend.store_dir(env.t.store).join(first.file_name());
    std::fs::write(path, b"not a snapshot").unwrap();
    assert_eq!(listed(&env, &ctx).await, 2, "the newest is loaded");
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(record.restore, None);
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref()),
        (
            knoggin_state::record::RestoreState::Failed,
            Some("snapshot_unreadable")
        )
    );
}

/// A forget after a restore's commit still schedules its purge: the restored store's
/// counter is above the record's, so the forget is new.
#[tokio::test]
async fn a_forget_after_a_restore_still_raises_the_floor() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let gone = save(&env, &ctx, "to forget").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    save(&env, &ctx, "second").await;
    env.t.host.close(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    begin_restore(&env, first).await;
    assert_eq!(listed(&env, &ctx).await, 2, "the restore is loaded");
    env.t.host.save(env.t.store).await.unwrap();
    let before = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert_eq!(
        before.last_restore.as_ref().map(|l| l.state),
        Some(knoggin_state::record::RestoreState::Done)
    );
    env.t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap();
    let after = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    assert!(after.forget_epoch > before.forget_epoch, "{after:?}");
    assert_eq!(after.pending_purges.len(), 1, "{after:?}");
}

/// A forget committed between a restore's request and its open fails the restore as
/// `forgot_meanwhile`: nobody agreed to bring that memory back.
#[tokio::test]
async fn a_forget_during_a_restore_request_fails_the_restore() {
    let env = Env::new(false).await;
    let ctx = env.t.ctx(Permissions::READ_WRITE);
    save(&env, &ctx, "first").await;
    let first = env.t.host.save(env.t.store).await.unwrap().unwrap();
    hold(&env, first).await;
    let gone = save(&env, &ctx, "to forget").await;
    env.t.host.save(env.t.store).await.unwrap();
    env.t.backend.flush_records().await.unwrap();
    begin_restore(&env, first).await;
    // The store is still open: the forget lands before the restore's close.
    env.t
        .host
        .forget_memory(&ctx, forget_req(gone), None)
        .await
        .unwrap();
    env.t.host.close(env.t.store).await.unwrap();
    assert_eq!(
        listed(&env, &ctx).await,
        1,
        "the newest, without the forgotten one"
    );
    let record = env.t.stores.get(env.t.store).await.unwrap().unwrap().value;
    let last = record.last_restore.unwrap();
    assert_eq!(
        (last.state, last.reason.as_deref()),
        (
            knoggin_state::record::RestoreState::Failed,
            Some("forgot_meanwhile")
        )
    );
}
