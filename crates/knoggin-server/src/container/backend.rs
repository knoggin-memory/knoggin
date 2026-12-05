// SPDX-License-Identifier: AGPL-3.0-only
//! `RouterBackend`: the container's `StoreBackend`. It opens and saves stores through the
//! router's broker and moves snapshot bytes with the signed links the broker hands out:
//! over the pinned link to the router's blob route on one host, straight to the bucket
//! on AWS. Once the broker answers `lease_lost`, it calls the broker never again.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Limited};
use knoggin_core::StoreId;
use knoggin_core::snapshot::{ChainPolicy, SnapshotFile, SnapshotName};
use knoggin_crypto::{DataKey, WrappedKey};
use knoggin_http::error::{Code, LockReason, QUOTA};
use knoggin_http::host::{
    BackendError, OpenedStore, Reserved, RestoreRef, SealedSnapshot, SnapshotSource, StoreBackend,
};
use knoggin_state::record::Slot;
use tokio::sync::watch;
use tokio_util::io::{StreamReader, SyncIoBridge};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::broker::api::{
    BrokerCode, COMMIT_REJECTED, ChainLink, CommitRequest, ErrorBody, ErrorEnvelope, FORGET_REBASE,
    FullCopyProof, NAME_TAKEN, OpenAnswer, OpenPoint, OpenRequest, REBASE_REQUIRED,
    RESTORE_CHANGED, RestoreFailedRequest, RestoreLink, RoomAnswer, RoomRequest, SnapshotsRequest,
    UPLOAD_BUDGET, UploadLink, paths,
};
use crate::link::{
    LaunchSecret, MAX_ANSWER_BYTES, RouterClient, TRANSFER_IDLE, write_container_call,
};

/// The time limit of one broker call.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Tries of a broker call that is answered 429 without a reason (too many calls).
const BUSY_TRIES: u32 = 5;
/// Tries of `parked`...
const PARKED_TRIES: u32 = 3;
/// ...each and each pause after it at most this long: 3 tries within 10 seconds.
const PARKED_STEP: Duration = Duration::from_secs(2);

/// The container's side of the link to the router: its client with the routers'
/// certificate pinned, its identity, and the mark that the lease is lost.
pub(crate) struct Link {
    pub(crate) client: RouterClient<Body>,
    pub(crate) bucket: reqwest::Client,
    /// `KNOGGIN_ROUTER_URL` without a trailing slash.
    pub(crate) router_url: String,
    pub(crate) launch: LaunchSecret,
    pub(crate) container_id: Uuid,
    /// Becomes true on the first `lease_lost`; from then on nothing is sent.
    pub(crate) lost: watch::Sender<bool>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("container_id", &self.container_id)
            .finish_non_exhaustive()
    }
}

/// What a refused broker call means, by the broker's own error code in the body; never by
/// the bare status, which a bucket's answer could carry. Only `lease_lost`,
/// `store_deleting` and a commit of a restore that changed (`conflict`, `restore_changed`)
/// end the lease or drop a store; an upload link refused for the storage line
/// (`resource_exhausted`, `quota`) blocks client writes; anything unknown is an outage.
/// `not_found` never gets here: its callers decide by the route what it means.
fn refusal(link: &Link, error: Option<ErrorBody>) -> BackendError {
    let Some(error) = error else {
        return BackendError::Unavailable;
    };
    let reason = error.reason.as_deref();
    match error.code.as_str() {
        c if c == Code::Conflict.as_str() && reason == Some(NAME_TAKEN) => BackendError::NameTaken,
        c if c == Code::Conflict.as_str() && reason == Some(REBASE_REQUIRED) => {
            BackendError::RebaseRequired
        }
        c if c == BrokerCode::LeaseLost.as_str() => {
            link.lost.send_replace(true);
            BackendError::LeaseLost
        }
        c if c == Code::StoreDeleting.as_str() => BackendError::Deleted,
        c if c == Code::Conflict.as_str() && reason == Some(RESTORE_CHANGED) => {
            BackendError::Deleted
        }
        c if c == Code::StoreLocked.as_str() => BackendError::Locked(
            reason
                .and_then(|r| serde_json::from_value(serde_json::Value::from(r)).ok())
                .unwrap_or(LockReason::SnapshotUnreadable),
        ),
        c if c == Code::RateLimited.as_str() && reason == Some(UPLOAD_BUDGET) => {
            BackendError::OverBudget
        }
        c if c == Code::ResourceExhausted.as_str() && reason == Some(QUOTA) => {
            BackendError::OverQuota
        }
        _ => BackendError::Unavailable,
    }
}

/// The error of a broker answer's body, if it has the broker's shape.
fn error_of(body: &[u8]) -> Option<ErrorBody> {
    serde_json::from_slice::<ErrorEnvelope>(body)
        .ok()
        .map(|e| e.error)
}

struct BrokerCallError {
    error: BackendError,
    quota_rejected_commit: bool,
}

impl From<BackendError> for BrokerCallError {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            quota_rejected_commit: false,
        }
    }
}

impl Link {
    fn is_lost(&self) -> bool {
        *self.lost.borrow()
    }

    /// A request to the router with the container's identity.
    fn request(&self, slot: Slot, method: Method, url: &str, body: Body) -> Option<Request<Body>> {
        let mut req = Request::builder().method(method).uri(url).body(body).ok()?;
        write_container_call(req.headers_mut(), &self.launch, slot, self.container_id);
        Some(req)
    }

    /// One broker call with a JSON body; the answer's body on success, read into a
    /// buffer that wipes itself. A 429 without a reason is tried again after a pause.
    /// A `not_found` answer becomes `not_found`, since what it means depends on the route.
    pub(crate) async fn call(
        &self,
        slot: Slot,
        path: &str,
        body: Vec<u8>,
        not_found: BackendError,
    ) -> Result<Zeroizing<Vec<u8>>, BackendError> {
        self.call_with_headers(slot, path, body, not_found)
            .await
            .map(|(_, body)| body)
            .map_err(|e| e.error)
    }

    async fn call_with_headers(
        &self,
        slot: Slot,
        path: &str,
        body: Vec<u8>,
        not_found: BackendError,
    ) -> Result<(http::HeaderMap, Zeroizing<Vec<u8>>), BrokerCallError> {
        let mut pause = Duration::from_millis(250);
        for _ in 0..BUSY_TRIES {
            if self.is_lost() {
                return Err(BackendError::LeaseLost.into());
            }
            let url = format!("{}{path}", self.router_url);
            let mut req = self
                .request(slot, Method::POST, &url, Body::from(body.clone()))
                .ok_or(BackendError::Internal)?;
            req.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            let read = async {
                let answer = self.client.request(req).await.ok()?;
                let status = answer.status();
                let headers = answer.headers().clone();
                let bytes = Limited::new(answer.into_body(), MAX_ANSWER_BYTES)
                    .collect()
                    .await
                    .ok()?
                    .to_bytes();
                Some((status, headers, Zeroizing::new(bytes.to_vec())))
            };
            let Ok(Some((status, headers, bytes))) = tokio::time::timeout(CALL_TIMEOUT, read).await
            else {
                tracing::warn!(kind = "broker", "a broker call failed");
                return Err(BackendError::Unavailable.into());
            };
            if status.is_success() {
                return Ok((headers, bytes));
            }
            let error = error_of(&bytes);
            if error
                .as_ref()
                .is_some_and(|e| e.code == Code::RateLimited.as_str() && e.reason.is_none())
            {
                tokio::time::sleep(pause).await;
                pause *= 2;
                continue;
            }
            if error
                .as_ref()
                .is_some_and(|e| e.code == Code::NotFound.as_str())
            {
                return Err(not_found.into());
            }
            let failure = refusal(self, error);
            if matches!(failure, BackendError::RebaseRequired) && status != StatusCode::CONFLICT {
                return Err(BackendError::Unavailable.into());
            }
            let quota_rejected_commit = failure == BackendError::OverQuota
                && status == StatusCode::INSUFFICIENT_STORAGE
                && headers.get(COMMIT_REJECTED).is_some_and(|v| v == QUOTA);
            return Err(BrokerCallError {
                error: failure,
                quota_rejected_commit,
            });
        }
        Err(BackendError::Unavailable.into())
    }

    /// `parked`: tried 3 times within 10 seconds (each try and each pause at most
    /// [`PARKED_STEP`]). Returns whether it went through; a `lease_lost` answer marks the
    /// lease lost and is not tried again.
    pub(crate) async fn parked(&self, slot: Slot) -> bool {
        for attempt in 0..PARKED_TRIES {
            if attempt > 0 {
                tokio::time::sleep(PARKED_STEP).await;
            }
            if self.is_lost() {
                return false;
            }
            let url = format!("{}{}", self.router_url, paths::PARKED);
            let Some(req) = self.request(slot, Method::POST, &url, Body::empty()) else {
                return false;
            };
            let sent = async {
                let answer = self.client.request(req).await.ok()?;
                let status = answer.status();
                let body = Limited::new(answer.into_body(), MAX_ANSWER_BYTES)
                    .collect()
                    .await
                    .ok()?
                    .to_bytes();
                Some((status, body))
            };
            match tokio::time::timeout(PARKED_STEP, sent).await {
                Ok(Some((status, _))) if status.is_success() => return true,
                Ok(Some((_, body)))
                    if refusal(self, error_of(&body)) == BackendError::LeaseLost =>
                {
                    return false;
                }
                _ => {}
            }
        }
        false
    }

    /// Whether a link points at the router (one host): then it goes over the pinned link
    /// with the container's identity, else straight to the bucket.
    /// The blob route's links are paths: they go to this container's own router address,
    /// never to a host a link could name.
    fn via_router(&self, url: &str) -> bool {
        url.starts_with(paths::BLOB_PREFIX)
    }

    /// Sends a signed request exactly as given, with `body`. Returns the status (a success
    /// or 412) and the answer's bytes as a stream. Any other answer is an error: by the
    /// broker's code from the blob route, `Unavailable` from a bucket. The blob route's
    /// `not_found` (the store is held by another container now) becomes `not_found`, since
    /// what it means depends on the transfer.
    async fn send_signed(
        &self,
        slot: Slot,
        method: Method,
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        body: Option<BodyStream>,
        not_found: BackendError,
    ) -> Result<(StatusCode, BodyStream), BackendError> {
        if self.is_lost() {
            return Err(BackendError::LeaseLost);
        }
        let unavailable = || {
            // The address is a secret: it is never logged.
            tracing::warn!(kind = "transfer", "a snapshot transfer failed");
            BackendError::Unavailable
        };
        if self.via_router(url) {
            let body = body.map_or_else(Body::empty, Body::from_stream);
            let url = format!("{}{url}", self.router_url);
            let mut req = self
                .request(slot, method, &url, body)
                .ok_or(BackendError::Internal)?;
            for (name, value) in headers {
                let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| unavailable())?;
                let value = HeaderValue::from_str(value).map_err(|_| unavailable())?;
                req.headers_mut().insert(name, value);
            }
            let answer = tokio::time::timeout(TRANSFER_IDLE, self.client.request(req))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
            let status = answer.status();
            if !status.is_success() && status != StatusCode::PRECONDITION_FAILED {
                let read = Limited::new(answer.into_body(), MAX_ANSWER_BYTES).collect();
                let body = tokio::time::timeout(CALL_TIMEOUT, read).await;
                let error = match body {
                    Ok(Ok(b)) => error_of(&b.to_bytes()),
                    _ => None,
                };
                tracing::warn!(
                    kind = "transfer",
                    status = status.as_u16(),
                    "the blob route refused a transfer"
                );
                if error
                    .as_ref()
                    .is_some_and(|e| e.code == Code::NotFound.as_str())
                {
                    return Err(not_found);
                }
                return Err(refusal(self, error));
            }
            let stream = answer
                .into_body()
                .into_data_stream()
                .map_err(io::Error::other);
            return Ok((status, Box::pin(stream)));
        }
        let mut req = self.bucket.request(method, url);
        for (name, value) in headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            req = req.body(reqwest::Body::wrap_stream(body));
        }
        let answer = tokio::time::timeout(TRANSFER_IDLE, req.send())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
        let status = StatusCode::from_u16(answer.status().as_u16()).map_err(|_| unavailable())?;
        if !status.is_success() && status != StatusCode::PRECONDITION_FAILED {
            tracing::warn!(
                kind = "transfer",
                status = status.as_u16(),
                "the bucket refused a transfer"
            );
            return Err(BackendError::Unavailable);
        }
        Ok((
            status,
            Box::pin(answer.bytes_stream().map_err(io::Error::other)),
        ))
    }
}

/// A stream of bytes that ends with an error when nothing arrives for a minute.
type BodyStream = std::pin::Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

fn idle_limited(stream: BodyStream) -> BodyStream {
    Box::pin(crate::link::idle_limited(stream, ()))
}

/// A commit whose upload went through but whose commit failed: it is tried again, for
/// the same name and without a new upload, before the store's next save.
#[derive(Clone)]
struct Pending {
    name: SnapshotName,
    change: bool,
    forget_epoch: u64,
    body: Vec<u8>,
}

#[derive(Default)]
struct CommitState {
    forget_epoch: u64,
    waiting_for_full: bool,
    deferred_forget: bool,
}

impl CommitState {
    fn acknowledge(&mut self, pending: &Pending, rebase: Option<&str>) -> Result<(), BackendError> {
        if !self.deferred_forget {
            self.forget_epoch = self.forget_epoch.max(pending.forget_epoch);
            return Ok(());
        }
        match rebase {
            Some("clear") => self.waiting_for_full = false,
            Some("pending") if pending.change => self.waiting_for_full = true,
            _ if !pending.change && self.waiting_for_full => {
                // An older broker can commit the object but cannot arm a wait at
                // this epoch. Replay the exact full commit to a capable broker.
                return Err(BackendError::Unavailable);
            }
            _ if pending.change && pending.forget_epoch > self.forget_epoch => {
                // The older broker only accepts this change on replay. A newer
                // broker admitted it, but its original response may have been lost.
                self.waiting_for_full = true;
            }
            _ => {}
        }
        self.forget_epoch = self.forget_epoch.max(pending.forget_epoch);
        Ok(())
    }
}

/// The container's `StoreBackend`: every open and save goes through the broker.
pub struct RouterBackend {
    link: Arc<Link>,
    slot: Slot,
    pending: Mutex<HashMap<StoreId, Pending>>,
    committed: Mutex<HashMap<StoreId, CommitState>>,
    confirm: Mutex<HashSet<StoreId>>,
}

impl std::fmt::Debug for RouterBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterBackend")
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

impl RouterBackend {
    pub(crate) fn new(link: Arc<Link>, slot: Slot) -> Self {
        Self {
            link,
            slot,
            pending: Mutex::new(HashMap::new()),
            committed: Mutex::new(HashMap::new()),
            confirm: Mutex::new(HashSet::new()),
        }
    }

    /// Whether `store` may be asked of the broker. A user's own container may ask for any
    /// store (the broker answers for its slot); an app's own container only for its app.
    fn may_ask(&self, store: StoreId) -> Result<(), BackendError> {
        match self.slot {
            Slot::Store(own) if own != store => Err(BackendError::Deleted),
            Slot::Store(_) | Slot::User(_) => Ok(()),
        }
    }

    fn sources(
        &self,
        store: StoreId,
        answer: &OpenAnswer,
        keys: &HashMap<u64, DataKey>,
    ) -> Result<Vec<SnapshotSource>, BackendError> {
        let Some(last) = answer.chain.last() else {
            return Ok(Vec::new());
        };
        let last = link_file(last)?.name;
        let refresh = OpenPoint {
            next_sequence: answer.next_sequence,
            tip: last.into(),
        };
        let refreshed = Arc::new(tokio::sync::Mutex::new(None));
        let mut files = Vec::with_capacity(answer.chain.len());
        let mut links = Vec::new();
        for link in &answer.chain {
            let file = link_file(link)?;
            if file.prev != files.last().map(|(f, _): &(SnapshotFile, _)| f.name) {
                return Err(BackendError::Unavailable);
            }
            files.push((file, keys.get(&link.generation).cloned()));
            if keys.contains_key(&link.generation) {
                links.push(link.clone());
            }
        }
        let link = self.link.clone();
        let slot = self.slot;
        let downloads = futures_util::stream::iter(links)
            .map(move |file| {
                let link = link.clone();
                let refreshed = refreshed.clone();
                async move { download(link, slot, store, file, refresh, refreshed).await }
            })
            .buffered(3);
        let downloads = Arc::new(tokio::sync::Mutex::new(Box::pin(downloads)));
        let runtime = tokio::runtime::Handle::current();
        Ok(files
            .into_iter()
            .map(|(file, read_key)| {
                let reader: Box<dyn io::Read + Send> = if read_key.is_some() {
                    let downloads = downloads.clone();
                    let stream = futures_util::stream::once(async move {
                        downloads
                            .lock()
                            .await
                            .next()
                            .await
                            .ok_or_else(|| io::Error::other("snapshot download missing"))?
                    })
                    .try_flatten();
                    Box::new(SyncIoBridge::new_with_handle(
                        StreamReader::new(idle_limited(Box::pin(stream))),
                        runtime.clone(),
                    ))
                } else {
                    Box::new(io::empty())
                };
                SnapshotSource {
                    file,
                    read_key,
                    reader,
                }
            })
            .collect())
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<StoreId, Pending>> {
        crate::lock(&self.pending)
    }

    async fn commit(&self, store: StoreId, pending: Pending) -> Result<(), BrokerCallError> {
        let path = paths::commit(store, pending.name.sequence());
        // The original body is retained until this commit is resolved.
        match self
            .link
            .call_with_headers(
                self.slot,
                &path,
                pending.body.clone(),
                BackendError::Deleted,
            )
            .await
        {
            Ok((headers, _)) => {
                crate::lock(&self.committed)
                    .entry(store)
                    .or_default()
                    .acknowledge(
                        &pending,
                        headers.get(FORGET_REBASE).and_then(|h| h.to_str().ok()),
                    )?;
                self.pending().remove(&store);
                Ok(())
            }
            Err(e) => {
                if matches!(e.error, BackendError::Deleted | BackendError::LeaseLost)
                    || (pending.change
                        && (e.error == BackendError::RebaseRequired || e.quota_rejected_commit))
                {
                    self.pending().remove(&store);
                }
                Err(e)
            }
        }
    }
}

fn link_file(link: &ChainLink) -> Result<SnapshotFile, BackendError> {
    Ok(SnapshotFile {
        name: SnapshotName::new(link.generation, link.sequence)
            .map_err(|_| BackendError::Unavailable)?,
        prev: link
            .prev
            .map(SnapshotName::try_from)
            .transpose()
            .map_err(|_| BackendError::Unavailable)?,
    })
}

async fn download(
    link: Arc<Link>,
    slot: Slot,
    store: StoreId,
    original: ChainLink,
    refresh: OpenPoint,
    refreshed: Arc<tokio::sync::Mutex<Option<Vec<ChainLink>>>>,
) -> io::Result<BodyStream> {
    let failed = |_| io::Error::other("snapshot download failed");
    let refreshed_link = |links: &[ChainLink]| {
        links
            .iter()
            .find(|l| {
                l.generation == original.generation
                    && l.sequence == original.sequence
                    && l.prev == original.prev
                    && l.size_bytes == original.size_bytes
            })
            .cloned()
    };
    let signed = refreshed
        .lock()
        .await
        .as_deref()
        .and_then(refreshed_link)
        .unwrap_or_else(|| original.clone());
    let first = link
        .send_signed(
            slot,
            Method::GET,
            &signed.url,
            &signed.headers,
            None,
            BackendError::Unavailable,
        )
        .await;
    match first {
        Ok((status, stream)) if status.is_success() => return Ok(stream),
        Ok((status, _)) if status == StatusCode::FORBIDDEN => {}
        Err(BackendError::Unavailable) => {}
        _ => return Err(failed(BackendError::Unavailable)),
    }
    let mut state = refreshed.lock().await;
    if state
        .as_deref()
        .and_then(refreshed_link)
        .is_none_or(|l| l.expires_ms <= signed.expires_ms)
    {
        let answer = link
            .call(
                slot,
                &paths::refresh(store),
                to_json(&refresh).map_err(failed)?,
                BackendError::Unavailable,
            )
            .await
            .map_err(failed)?;
        *state =
            Some(serde_json::from_slice(&answer).map_err(|_| failed(BackendError::Unavailable))?);
    }
    let signed = state
        .as_deref()
        .and_then(refreshed_link)
        .ok_or_else(|| failed(BackendError::Unavailable))?;
    drop(state);
    let (status, stream) = link
        .send_signed(
            slot,
            Method::GET,
            &signed.url,
            &signed.headers,
            None,
            BackendError::Unavailable,
        )
        .await
        .map_err(failed)?;
    if status.is_success() {
        Ok(stream)
    } else {
        Err(failed(BackendError::Unavailable))
    }
}

fn to_json(value: &impl serde::Serialize) -> Result<Vec<u8>, BackendError> {
    serde_json::to_vec(value).map_err(|_| BackendError::Internal)
}

#[async_trait]
impl StoreBackend for RouterBackend {
    fn deferred_forget(&self, store: StoreId) -> bool {
        crate::lock(&self.committed)
            .get(&store)
            .is_some_and(|state| state.deferred_forget)
    }

    fn chain_policy(&self) -> Option<ChainPolicy> {
        Some(ChainPolicy::SERVER)
    }
    async fn open(
        &self,
        store: StoreId,
        after: Option<SnapshotName>,
    ) -> Result<OpenedStore, BackendError> {
        self.may_ask(store)?;
        let request = OpenRequest {
            chain_open: true,
            after: after.map(Into::into),
        };
        // The broker answers a store outside this container's slot `not_found`; marked
        // deleted is `store_deleting`. A live store that has just changed slot reaches its
        // new container on the client's next try.
        let bytes = self
            .link
            .call(
                self.slot,
                &paths::open(store),
                to_json(&request)?,
                BackendError::Unavailable,
            )
            .await?;
        let answer: OpenAnswer =
            serde_json::from_slice(&bytes).map_err(|_| BackendError::Unavailable)?;
        let key =
            DataKey::from_base64url(&answer.data_key.0).map_err(|_| BackendError::Unavailable)?;
        let wrapped = WrappedKey {
            kek_id: answer.kek_id.clone(),
            blob: base64::Engine::decode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                &answer.wrapped_key,
            )
            .map_err(|_| BackendError::Unavailable)?,
        };
        let read_keys: HashMap<u64, DataKey> = answer
            .keys
            .iter()
            .filter_map(|k| Some((k.generation, k.read_key.as_ref()?)))
            .map(|(generation, k)| {
                DataKey::from_base64url(&k.0)
                    .map(|key| (generation, key))
                    .map_err(|_| BackendError::Unavailable)
            })
            .collect::<Result<_, _>>()?;
        let chain = self.sources(store, &answer, &read_keys)?;
        let restore = answer
            .restore
            .as_ref()
            .map(|r| {
                Ok::<_, BackendError>(RestoreRef {
                    id: r.id,
                    from: r.from.parse().map_err(|_| BackendError::Unavailable)?,
                })
            })
            .transpose()?;
        let first = SnapshotName::new(answer.generation, answer.next_sequence)
            .map_err(|_| BackendError::Unavailable)?;
        // The broker's new writer range supersedes any earlier pending commit. Its
        // authoritative open already selected the recoverable uploads for this range.
        let mut pending = self.pending();
        if pending.get(&store).is_some_and(|p| p.name < first) {
            pending.remove(&store);
        }
        drop(pending);
        let mut confirm = crate::lock(&self.confirm);
        if answer.confirm_recovered {
            confirm.insert(store);
        } else {
            confirm.remove(&store);
        }
        drop(confirm);
        crate::lock(&self.committed).insert(
            store,
            CommitState {
                forget_epoch: answer.forget_epoch,
                waiting_for_full: answer.deferred_forget && answer.rebase,
                deferred_forget: answer.deferred_forget,
            },
        );
        Ok(OpenedStore {
            key,
            wrapped,
            generation: answer.generation,
            next_sequence: answer.next_sequence,
            restore,
            forget_epoch: answer.forget_epoch,
            quota_limit: answer.quota_limit_bytes,
            chain,
            rebase: answer.rebase,
        })
    }

    async fn confirm_open(
        &self,
        store: StoreId,
        tip: Option<SnapshotName>,
        next_sequence: u64,
    ) -> Result<(), BackendError> {
        let confirm = crate::lock(&self.confirm).remove(&store);
        if let Some(tip) = tip
            && confirm
        {
            let request = OpenPoint {
                next_sequence,
                tip: tip.into(),
            };
            self.link
                .call(
                    self.slot,
                    &paths::opened(store),
                    to_json(&request)?,
                    BackendError::Unavailable,
                )
                .await?;
        }
        Ok(())
    }

    async fn save(&self, store: StoreId, snapshot: SealedSnapshot) -> Result<(), BackendError> {
        self.may_ask(store)?;
        let deferred_forget = self.deferred_forget(store);
        let leftover = self.pending().get(&store).cloned();
        if let Some(pending) = leftover {
            let same_name = pending.name == snapshot.name;
            let change = pending.change;
            match self.commit(store, pending).await {
                Ok(()) if same_name => {
                    // That name holds the older upload, now committed; the newer changes
                    // take the next sequence.
                    return Err(BackendError::NameTaken);
                }
                Ok(()) => {}
                Err(e)
                    if snapshot.prev.is_none()
                        && change
                        && (e.error == BackendError::RebaseRequired || e.quota_rejected_commit) => {
                }
                Err(e) => return Err(e.error),
            }
        }
        let SealedSnapshot {
            name,
            prev,
            chunks,
            len,
            path_bytes: _,
            memory_count,
            namespace_count,
            last_write_at,
            last_write_client,
            restored,
            forget_epoch,
            room,
        } = snapshot;
        let request = SnapshotsRequest {
            sequence: name.sequence(),
            prev: prev.map(Into::into),
            size_bytes: len,
        };
        let bytes = self
            .link
            .call(
                self.slot,
                &paths::snapshots(store),
                to_json(&request)?,
                BackendError::Deleted,
            )
            .await?;
        let link: UploadLink =
            serde_json::from_slice(&bytes).map_err(|_| BackendError::Unavailable)?;
        let method =
            Method::from_bytes(link.method.as_bytes()).map_err(|_| BackendError::Unavailable)?;
        // Sealing happens as the chunks are taken, on a blocking thread; the body takes
        // them from a small channel, so at most two chunks wait in memory.
        let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(2);
        // Once the body is dropped the channel closes and the task ends by itself; it is
        // joined below.
        let sealing = tokio::task::spawn_blocking(move || {
            for chunk in chunks {
                let item = chunk
                    .map(Bytes::from)
                    .map_err(|_| io::Error::other("sealing failed"));
                let failed = item.is_err();
                if tx.blocking_send(item).is_err() || failed {
                    return;
                }
            }
        });
        let body: BodyStream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let mut sent = self
            .link
            .send_signed(
                self.slot,
                method,
                &link.url,
                &link.headers,
                Some(idle_limited(body)),
                // Not the holder any more: drop the store.
                BackendError::Deleted,
            )
            .await;
        if let Ok((_, answer)) = sent.as_mut() {
            // Read the rest of the answer so the connection can be used again.
            let _ = tokio::time::timeout(TRANSFER_IDLE, answer.take(64).count()).await;
        }
        // The body has been sent or dropped by now, so the sealer has ended or ends at its
        // next chunk; the bound only guards against a body that is still held.
        if tokio::time::timeout(TRANSFER_IDLE, sealing).await.is_err() {
            tracing::warn!(store_id = %store, "the sealing task outlived its upload");
        }
        let written = match sent {
            Ok((status, _)) if status.is_success() => Ok(()),
            Ok((StatusCode::PRECONDITION_FAILED, _)) => Err(BackendError::NameTaken),
            Ok(_) => Err(BackendError::Unavailable),
            Err(e) => Err(e),
        };
        if deferred_forget && prev.is_none() && matches!(written, Err(BackendError::Unavailable)) {
            // A direct bucket PUT bypasses the broker. Tell it why the outstanding
            // cleanup failed, without replacing the original save error.
            if self
                .link
                .call(
                    self.slot,
                    &paths::full_copy_write_failed(store),
                    Vec::new(),
                    BackendError::Unavailable,
                )
                .await
                .is_err()
            {
                tracing::warn!(store_id = %store, "the failed full-copy write could not be reported");
            }
        }
        written?;
        // Under the store's room lock until the commit is answered: no reserve of the store
        // runs while the broker sets what stays reserved.
        let lock = match &room {
            Some(room) => Some(room.lock().await),
            None => None,
        };
        let commit = CommitRequest {
            prev: prev.map(Into::into),
            memory_count,
            namespace_count,
            last_write_at: last_write_at.and_then(|t| t.to_rfc3339()),
            last_write_client,
            size_bytes: len,
            restored: restored.map(|r| RestoreLink {
                id: r.id,
                from: r.from.to_string(),
            }),
            forget_epoch,
            keep_bytes: lock.as_ref().map_or(0, |l| l.keep()),
        };
        let pending = Pending {
            name,
            change: prev.is_some(),
            forget_epoch,
            body: to_json(&commit)?,
        };
        self.pending().insert(store, pending.clone());
        self.commit(store, pending).await.map_err(|e| e.error)?;
        if let Some(lock) = lock {
            lock.committed();
        }
        Ok(())
    }

    async fn record_full_copy(
        &self,
        store: StoreId,
        request: Uuid,
        name: SnapshotName,
    ) -> Result<(), BackendError> {
        self.may_ask(store)?;
        self.link
            .call(
                self.slot,
                &paths::full_copy(store),
                to_json(&FullCopyProof {
                    request,
                    name: name.into(),
                })?,
                BackendError::Unavailable,
            )
            .await
            .map(|_| ())
    }

    async fn restore_failed(
        &self,
        store: StoreId,
        restore: RestoreRef,
        reason: &'static str,
    ) -> Result<(), BackendError> {
        self.may_ask(store)?;
        let request = RestoreFailedRequest {
            id: restore.id,
            reason: reason.to_owned(),
        };
        // Not the holder any more: the store is live elsewhere, and opens there.
        self.link
            .call(
                self.slot,
                &paths::restore_failed(store),
                to_json(&request)?,
                BackendError::Unavailable,
            )
            .await
            .map(|_| ())
    }

    async fn reserve(&self, store: StoreId, bytes: u64) -> Result<Reserved, BackendError> {
        self.may_ask(store)?;
        // Not the holder any more: the store is live in another container, so the write
        // that asked is tried again there; its next save here drops it. Marked deleted is
        // `store_deleting`.
        let answer = self
            .link
            .call(
                self.slot,
                &paths::room(store),
                to_json(&RoomRequest { bytes })?,
                BackendError::Unavailable,
            )
            .await?;
        let answer: RoomAnswer =
            serde_json::from_slice(&answer).map_err(|_| BackendError::Unavailable)?;
        Ok(Reserved {
            granted: answer.granted_bytes.min(bytes),
            used: answer.used_bytes,
            limit: answer.limit_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{CertPin, InternalSecret, router_client};

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_empty_legacy_reply_after_a_lost_change_ack_preserves_the_wait() {
        let mut state = CommitState {
            deferred_forget: true,
            ..CommitState::default()
        };
        let change = Pending {
            name: SnapshotName::new(1, 2).unwrap(),
            change: true,
            forget_epoch: 1,
            body: vec![],
        };
        assert_eq!(state.acknowledge(&change, None), Ok(()));
        assert!(state.waiting_for_full);
        let full = Pending {
            name: SnapshotName::new(1, 3).unwrap(),
            change: false,
            ..change
        };
        assert_eq!(
            state.acknowledge(&full, None),
            Err(BackendError::Unavailable)
        );
        assert!(state.waiting_for_full);
        assert_eq!(state.acknowledge(&full, Some("clear")), Ok(()));
        assert!(!state.waiting_for_full);
        assert_eq!(state.forget_epoch, 1);
    }

    /// A router that takes the connection and never answers: `parked` gives up within
    /// 10 seconds, after 3 tries.
    #[tokio::test(start_paused = true)]
    async fn parked_is_tried_three_times_within_ten_seconds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                open.push(stream);
            }
        });
        let id = Uuid::now_v7();
        let link = Link {
            client: router_client(CertPin::of(b"no certificate"), None).unwrap(),
            bucket: reqwest::Client::new(),
            router_url: format!("https://127.0.0.1:{}", addr.port()),
            launch: InternalSecret::from_bytes([3u8; 32]).launch_secret(id),
            container_id: id,
            lost: watch::Sender::new(false),
        };
        let started = tokio::time::Instant::now();
        assert!(
            !link
                .parked(Slot::User(knoggin_core::UserId::from_uuid(Uuid::now_v7())))
                .await
        );
        assert!(
            started.elapsed() <= Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) <= 3);
        held.abort();
    }

    /// An app's own container opens and saves its app only: any other store is answered
    /// as gone (drop it) before anything is sent to the broker.
    #[tokio::test]
    async fn a_store_container_asks_the_broker_for_its_store_only() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        let held = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        let id = Uuid::now_v7();
        let link = Arc::new(Link {
            client: router_client(CertPin::of(b"no certificate"), None).unwrap(),
            bucket: reqwest::Client::new(),
            router_url: format!("https://127.0.0.1:{}", addr.port()),
            launch: InternalSecret::from_bytes([3u8; 32]).launch_secret(id),
            container_id: id,
            lost: watch::Sender::new(false),
        });
        let own = StoreId::from_uuid(Uuid::now_v7());
        let other = StoreId::from_uuid(Uuid::now_v7());
        let backend = RouterBackend::new(link, Slot::Store(own));
        assert_eq!(
            backend.open(other, None).await.err(),
            Some(BackendError::Deleted)
        );
        let name = SnapshotName::new(1, 1).unwrap();
        let header = knoggin_crypto::container::Header::new(
            other,
            1,
            1,
            0,
            1,
            WrappedKey {
                kek_id: "local:0000000000000001".into(),
                blob: vec![0; 60],
            },
        );
        let snapshot = SealedSnapshot {
            prev: None,
            path_bytes: 1,
            name,
            chunks: knoggin_crypto::container::seal(header, DataKey::from_bytes([1; 32]), vec![1]),
            len: 1,
            memory_count: 0,
            namespace_count: 0,
            last_write_at: None,
            last_write_client: None,
            restored: None,
            forget_epoch: 0,
            room: None,
        };
        assert_eq!(
            backend.save(other, snapshot).await.err(),
            Some(BackendError::Deleted)
        );
        tokio::task::yield_now().await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing reached the router"
        );
        // Its own app is asked of the broker (which here refuses the TLS handshake).
        assert_eq!(
            backend.open(own, None).await.err(),
            Some(BackendError::Unavailable)
        );
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        held.abort();
    }
}
