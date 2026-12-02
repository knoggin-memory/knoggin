// SPDX-License-Identifier: AGPL-3.0-only
//! Shared helpers of the store-layer tests: a host in a temporary folder, requests with
//! an inserted context, and a backend that counts and fails saves.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

pub mod edge;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use knoggin_core::StoreId;
use knoggin_core::snapshot::{SnapshotFile, SnapshotName};
use knoggin_http::RequestContext;
use knoggin_http::error::{Code, LockReason};
use knoggin_http::host::{
    BackendError, EmbedWaits, HostConfig, LocalBackend, OpenedStore, Reserved, RestoreRef,
    SealedSnapshot, StoreBackend,
};
use knoggin_http::store_layer;
use knoggin_http::testing::{TestHost, fake_config};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};
use tower::ServiceExt;

/// Short waits for tests that cross the embedding threads.
pub const WAITS: EmbedWaits = EmbedWaits {
    query: Duration::from_secs(2),
    duplicate_check: Duration::from_secs(2),
};

/// A host with its folder and its router.
pub struct Env {
    pub t: TestHost,
    pub app: Router,
    pub counting: Arc<Counting>,
    _dir: TempDir,
}

impl Env {
    /// A local host with the fake model ready (or not).
    pub async fn new(ready: bool) -> Self {
        Self::with_config(fake_config(), ready).await
    }

    /// A host with `config`.
    pub async fn with_config(config: HostConfig, ready: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut counting = None;
        let t = TestHost::with_backend(dir.path(), config, ready, WAITS, |inner| {
            let c = Arc::new(Counting::new(inner));
            counting = Some(c.clone());
            c
        })
        .await;
        let app = store_layer(t.host.clone());
        Self {
            t,
            app,
            counting: counting.unwrap(),
            _dir: dir,
        }
    }

    /// A request with a context, an optional JSON body and extra headers.
    pub async fn call(
        &self,
        ctx: Option<&RequestContext>,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Resp {
        let mut builder = Request::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let mut request = builder.body(body).unwrap();
        if let Some(ctx) = ctx {
            request.extensions_mut().insert(ctx.clone());
        }
        self.send(request).await
    }

    /// Sends a prepared request.
    pub async fn send(&self, request: Request<Body>) -> Resp {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Resp {
            status,
            headers,
            json,
            bytes: bytes.to_vec(),
        }
    }
}

/// One answer.
#[derive(Debug)]
pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub json: Value,
    pub bytes: Vec<u8>,
}

impl Resp {
    /// Asserts an error answer of the shape, with a code from the list, and returns it.
    pub fn error(&self) -> Code {
        let e = &self.json["error"];
        let code: Code = serde_json::from_value(e["code"].clone()).unwrap_or_else(|_| {
            panic!(
                "not an error body: {}",
                String::from_utf8_lossy(&self.bytes)
            )
        });
        assert!(e["message"].is_string(), "{}", self.json);
        assert!(e["requestId"].is_string(), "{}", self.json);
        let expected = if self.status == StatusCode::METHOD_NOT_ALLOWED {
            StatusCode::METHOD_NOT_ALLOWED
        } else {
            code.status()
        };
        assert_eq!(self.status, expected, "{}", self.json);
        assert_eq!(self.headers["cache-control"], "no-store");
        code
    }
}

/// A backend over `LocalBackend` that counts opens and saves, can fail the next few saves
/// (with `fail_with`), lock or slow down opens, and hold a save until released.
#[derive(Debug)]
pub struct Counting {
    pub inner: Arc<LocalBackend>,
    pub saves: Mutex<Vec<(tokio::time::Instant, StoreId, SnapshotFile)>>,
    pub fail_next: AtomicU32,
    pub fail_with: Mutex<BackendError>,
    /// Full copies fail with `Unavailable` while set.
    pub fail_full: AtomicBool,
    pub failures: AtomicU32,
    /// The next successful save answers unavailable after publishing its file.
    pub lose_save_answer: AtomicBool,
    pub opens: AtomicU32,
    /// Each open waits this long first.
    pub open_delay: Mutex<Duration>,
    /// Opens answer this lock while it is set.
    pub lock_with: Mutex<Option<LockReason>>,
    /// The next fallback announces that it started and waits for release.
    pub stall_fallback: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Notified when a save starts.
    pub save_entered: Notify,
    /// Notified after a successful file and record write.
    pub save_finished: Notify,
    /// The next save waits until this is sent (or dropped).
    pub stall_save: Mutex<Option<oneshot::Receiver<()>>>,
    /// The bytes each `reserve` asked for.
    pub reserves: Mutex<Vec<u64>>,
}

impl Counting {
    pub fn new(inner: Arc<LocalBackend>) -> Self {
        Self {
            inner,
            saves: Mutex::new(Vec::new()),
            fail_next: AtomicU32::new(0),
            fail_with: Mutex::new(BackendError::Unavailable),
            fail_full: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            lose_save_answer: AtomicBool::new(false),
            opens: AtomicU32::new(0),
            open_delay: Mutex::new(Duration::ZERO),
            lock_with: Mutex::new(None),
            stall_fallback: Mutex::new(None),
            save_entered: Notify::new(),
            save_finished: Notify::new(),
            stall_save: Mutex::new(None),
            reserves: Mutex::new(Vec::new()),
        }
    }

    /// How many saves went through.
    pub fn count(&self) -> usize {
        self.saves.lock().unwrap().len()
    }

    /// The times of the saves that went through.
    pub fn times(&self) -> Vec<tokio::time::Instant> {
        self.saves.lock().unwrap().iter().map(|s| s.0).collect()
    }
}

#[async_trait]
impl StoreBackend for Counting {
    fn chain_policy(&self) -> Option<knoggin_core::snapshot::ChainPolicy> {
        self.inner.chain_policy()
    }

    async fn lock_open(&self, store: StoreId) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.inner.lock_open(store).await
    }

    fn open_result(
        &self,
        store: StoreId,
        result: Result<Option<SnapshotName>, SnapshotName>,
        restore: Option<RestoreRef>,
    ) {
        self.inner.open_result(store, result, restore);
    }

    async fn open(
        &self,
        store: StoreId,
        after: Option<SnapshotName>,
    ) -> Result<OpenedStore, BackendError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let delay = *self.open_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        let locked = *self.lock_with.lock().unwrap();
        if let Some(reason) = locked {
            return Err(BackendError::Locked(reason));
        }
        if after.is_some() {
            let stall = self.stall_fallback.lock().unwrap().take();
            if let Some((entered, resume)) = stall {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
        }
        self.inner.open(store, after).await
    }

    async fn save(&self, store: StoreId, snapshot: SealedSnapshot) -> Result<(), BackendError> {
        self.save_entered.notify_one();
        let stall = self.stall_save.lock().unwrap().take();
        if let Some(stall) = stall {
            let _ = stall.await;
        }
        if snapshot.prev.is_none() && self.fail_full.load(Ordering::SeqCst) {
            self.failures.fetch_add(1, Ordering::SeqCst);
            return Err(BackendError::Unavailable);
        }
        if self
            .fail_next
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            self.failures.fetch_add(1, Ordering::SeqCst);
            return Err(*self.fail_with.lock().unwrap());
        }
        let file = SnapshotFile {
            name: snapshot.name,
            prev: snapshot.prev,
        };
        self.inner.save(store, snapshot).await?;
        self.saves
            .lock()
            .unwrap()
            .push((tokio::time::Instant::now(), store, file));
        self.save_finished.notify_one();
        if self.lose_save_answer.swap(false, Ordering::SeqCst) {
            return Err(BackendError::Unavailable);
        }
        Ok(())
    }

    async fn reserve(&self, store: StoreId, bytes: u64) -> Result<Reserved, BackendError> {
        self.reserves.lock().unwrap().push(bytes);
        self.inner.reserve(store, bytes).await
    }

    async fn restore_failed(
        &self,
        store: StoreId,
        restore: knoggin_http::host::RestoreRef,
        reason: &'static str,
    ) -> Result<(), BackendError> {
        self.inner.restore_failed(store, restore, reason).await
    }
}

/// A minimal valid save body.
pub fn memory(summary: &str) -> Value {
    serde_json::json!({ "summary": summary })
}
