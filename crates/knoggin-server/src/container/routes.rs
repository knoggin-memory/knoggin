// SPDX-License-Identifier: AGPL-3.0-only
//! The container's routes: `hello`, `claim`,
//! `park`, `status` and the store call for the router, and every forwarded store request, which passes
//! the router token, the claim's user, the parking state and the 64 MiB of bodies in
//! flight before the store layer sees it with a `RequestContext` rebuilt from the
//! internal headers.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, HttpBody};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use hyper::body::Frame;
use knoggin_core::StoreId;
use knoggin_core::snapshot::SnapshotName;
use knoggin_http::ctx::{self, RequestContext, headers};
use knoggin_http::error::{ApiError, Code, LockReason};
use knoggin_http::host::{EmbedWaits, Embedder, HostConfig, SnapshotTiming, StoreHost};
use knoggin_http::mcp::McpConfig;
use knoggin_http::settings::{IMPORT_LINE_BYTES, StoreLimits};
use knoggin_http::store_api::store_layer;
use knoggin_state::record::Slot;
use serde::Deserialize;
use tower::ServiceExt;
use uuid::Uuid;

use super::{
    ActivityGuard, BODY_BYTES_IN_FLIGHT, Claim, EMBED_ALLOWANCE, Phase, RouterBackend, Shared,
};
use crate::broker::api::NameParts;
use crate::link::api::{
    ClaimRequest, ContainerPhase, Counters, HelloAnswer, PROTOCOLS, ParkRequest, StatusAnswer,
    StoreCall, StoreCallAnswer, StoreCallState, StoreLock, StoreReport, StoreVerb, paths,
};
use crate::link::{CallRefused, MAX_ANSWER_BYTES, Nonce, verify_router_call};
use crate::settings::store_budget;
use crate::{json, lock};

/// How many `hello` nonces are remembered.
const NONCES_KEPT: usize = 64;

type S = State<Arc<Shared>>;

/// Every route of the container.
pub(super) fn app(shared: Arc<Shared>) -> Router {
    let internal = Router::new()
        .route(paths::CLAIM, post(claim))
        .route(paths::PARK, post(park))
        .route(paths::STATUS, get(status))
        .route(paths::STORE, post(store_call))
        .route(paths::SYSTEM_JOB, get(system_job))
        .route_layer(middleware::from_fn_with_state(shared.clone(), router_call));
    Router::new()
        .route(paths::HELLO, get(hello))
        .merge(internal)
        .fallback(forward)
        .layer(middleware::from_fn(no_user_on_internal))
        .with_state(shared)
}

fn refused(e: CallRefused) -> Response {
    match e {
        CallRefused::Protocol => ApiError::internal().into_response(),
        CallRefused::Identity | CallRefused::Token => ApiError::new(
            Code::Unauthenticated,
            "The router token is missing or wrong",
        )
        .into_response(),
    }
}

/// No client path reaches an internal route: a request that carries `Knoggin-User-Id`
/// (a forwarded one) is never served under `/internal/`.
async fn no_user_on_internal(req: Request, next: Next) -> Response {
    if req.uri().path().starts_with("/internal/") && req.headers().contains_key(headers::USER_ID) {
        return ApiError::not_found("No such route").into_response();
    }
    next.run(req).await
}

/// The router token on every route but `hello`.
async fn router_call(State(s): S, req: Request, next: Next) -> Response {
    match verify_router_call(&s.router_token, req.headers()) {
        Ok(()) => next.run(req).await,
        Err(e) => refused(e),
    }
}

async fn json_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, ApiError> {
    let bytes = axum::body::to_bytes(body, MAX_ANSWER_BYTES)
        .await
        .map_err(|_| ApiError::invalid_argument("body", "The body is too large"))?;
    serde_json::from_slice(&bytes).map_err(|_| ApiError::invalid_argument("body", "Bad body"))
}

#[derive(Deserialize)]
struct HelloQuery {
    nonce: Option<String>,
}

async fn hello(State(s): S, headers: HeaderMap, Query(query): Query<HelloQuery>) -> Response {
    if !ctx::link_protocol_ok(&headers) {
        return ApiError::internal().into_response();
    }
    let Some(nonce) = query.nonce.as_deref().and_then(Nonce::from_hex) else {
        return ApiError::invalid_argument("nonce", "The nonce must be 64 hex characters")
            .into_response();
    };
    let model = s.model.state.borrow().clone();
    if model.state != knoggin_core::ops::ModelStatus::Ready {
        return ApiError::unavailable(1).into_response();
    }
    // Not yet, like a model that still loads, until the start checks are done.
    let Some(warnings) = s.warnings.get() else {
        return ApiError::unavailable(1).into_response();
    };
    {
        let mut seen = lock(&s.nonces);
        let hex = nonce.to_hex();
        if seen.contains(&hex) {
            return ApiError::new(Code::Conflict, "This nonce was used before").into_response();
        }
        if seen.len() >= NONCES_KEPT {
            seen.pop_front();
        }
        seen.push_back(hex);
    }
    json(&HelloAnswer {
        container_id: s.env.container_id,
        build: s.build.version.clone(),
        protocols: PROTOCOLS.to_vec(),
        model,
        test_mode: s.test_mode,
        proof: s
            .env
            .launch_secret
            .hello_proof(&nonce, &s.cert_der)
            .expose()
            .to_owned(),
        warnings: warnings.clone(),
    })
}

async fn claim(State(s): S, body: Body) -> Response {
    if s.claim.get().is_some() {
        return ApiError::new(Code::Conflict, "The container is claimed").into_response();
    }
    let request: ClaimRequest = match json_body(body).await {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let settings = &request.settings;
    let limits = StoreLimits {
        body_bytes: usize::try_from(settings.limits.body_bytes).unwrap_or(usize::MAX),
        request_timeout_ms: settings.limits.request_timeout_ms,
        store_concurrency: usize::try_from(settings.limits.store_concurrency).unwrap_or(usize::MAX),
    };
    let idle = Duration::from_secs(settings.idle_seconds);
    let config = HostConfig {
        timing: SnapshotTiming::SERVER,
        model: s.model.identity.clone(),
        limits,
        memory_budget: Some(store_budget(memory_limit(
            settings.memory_limit_bytes,
            s.memory_max,
        ))),
        idle_close: Some(idle),
        embed_allowance: Some(EMBED_ALLOWANCE),
        web_url: Some(settings.public_url.clone()),
        mcp: McpConfig {
            source_url: settings.source_url.clone(),
        },
    };
    let backend = Arc::new(RouterBackend::new(s.link.clone(), request.slot));
    let embedder = Embedder::new(
        s.model.state.clone(),
        s.model.providers.clone(),
        EmbedWaits::default(),
    );
    let host = StoreHost::new(config, backend, embedder);
    let claim = Arc::new(Claim {
        slot: request.slot,
        generation: request.generation,
        store: store_layer(host.clone()),
        host,
        idle,
        body_bytes: settings.limits.body_bytes,
    });
    let mut phase = lock(&s.phase);
    if *phase == Phase::Parking {
        claim.host.shutdown();
        return parking();
    }
    if let Err(extra) = s.claim.set(claim) {
        // Another claim won the race.
        extra.host.shutdown();
        return ApiError::new(Code::Conflict, "The container is claimed").into_response();
    }
    // The idle time counts from the claim, not from the container's start: a container
    // that waited in the pool longer than `idleSeconds` must not park before the request
    // it was claimed for arrives.
    crate::lock(&s.activity).last = tokio::time::Instant::now();
    *phase = Phase::Claimed;
    s.wake.notify_one();
    tracing::info!(
        container_id = %s.env.container_id,
        slot = %request.slot,
        generation = request.generation,
        "claimed"
    );
    StatusCode::OK.into_response()
}

async fn park(State(s): S, body: Body) -> Response {
    let request: ParkRequest = match json_body(body).await {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    tracing::info!(container_id = %s.env.container_id, reason = ?request.reason, "park requested");
    let mut reason = crate::lock(&s.park_reason);
    if reason.is_none() || *reason == Some(knoggin_state::record::ParkReason::Moved) {
        *reason = Some(request.reason);
    }
    s.wake.notify_one();
    StatusCode::ACCEPTED.into_response()
}

#[derive(Deserialize)]
struct StoreCallQuery {
    job: Option<Uuid>,
    request: Option<Uuid>,
    #[serde(default)]
    cold: bool,
}

async fn system_job(State(s): S, Path((job, store)): Path<(Uuid, StoreId)>) -> StatusCode {
    match lock(&s.activity).jobs.get(&job) {
        Some(&active) if active == store => StatusCode::OK,
        Some(_) => StatusCode::CONFLICT,
        None => StatusCode::NO_CONTENT,
    }
}

/// The store call: one verb on one store of the claim.
async fn store_call(State(s): S, Query(query): Query<StoreCallQuery>, body: Body) -> Response {
    let call: StoreCall = match json_body(body).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    if s.lease_lost() {
        return ApiError::unavailable(2).into_response();
    }
    let Some(claim) = s.claim.get().cloned() else {
        return ApiError::internal().into_response();
    };
    if s.phase() == Phase::Parking {
        return parking();
    }
    // An isolated or shared app's container holds that store only. The broker refuses to
    // open any other store of another slot.
    if let Slot::Store(own) = claim.slot
        && own != call.store_id
    {
        return ApiError::not_found("No such store").into_response();
    }
    let host = &claim.host;
    let id = call.store_id;
    let (saved, state) = match call.verb {
        StoreVerb::Save | StoreVerb::Close => {
            let _guard = s.begin();
            if s.phase() == Phase::Parking {
                return parking();
            }
            let mut cut = s.cut.subscribe();
            tokio::select! {
                biased;
                _ = cut.wait_for(|c| *c) => return parking(),
                result = async {
                    if call.verb == StoreVerb::Close {
                        return (host.close(id).await, StoreCallState::Closed);
                    }
                    let state = if host.is_open(id) {
                        StoreCallState::Open
                    } else {
                        StoreCallState::Closed
                    };
                    (host.save(id).await, state)
                } => result,
            }
        }
        StoreVerb::Open | StoreVerb::Compact => {
            if query.job.is_none() {
                if query.request.is_some() || query.cold {
                    return ApiError::unavailable(2).into_response();
                }
                // A mixed router uses the predecessor's request-scoped open.
                return open_or_compact(&s, &claim, call, query).await;
            }
            let Some(guard) = s.begin_maintenance(query.job, id) else {
                return ApiError::unavailable(2).into_response();
            };
            // Register before checking the phase and before claiming the durable admission.
            if s.phase() == Phase::Parking {
                return parking();
            }
            // Keep the operation and its activity guard alive if the router disconnects.
            return tokio::spawn(async move {
                let _guard = guard;
                open_or_compact(&s, &claim, call, query).await
            })
            .await
            .unwrap_or_else(|e| ApiError::from_join(&e).into_response());
        }
    };
    match saved {
        Ok(committed) => json(&answer(state, committed, None)),
        // The storage allowance and the upload budget answer as such: the caller says why.
        Err(e) => host.save_error(id, e).await.into_response(),
    }
}

async fn open_or_compact(
    s: &Shared,
    claim: &Claim,
    call: StoreCall,
    query: StoreCallQuery,
) -> Response {
    use crate::broker::api::paths::{system_job_finished, system_job_start};
    use knoggin_http::host::BackendError;

    let id = call.store_id;
    if let Some(job) = query.job
        && s.link
            .call(
                claim.slot,
                &system_job_start(job, id),
                Vec::new(),
                BackendError::Unavailable,
            )
            .await
            .is_err()
    {
        return ApiError::unavailable(2).into_response();
    }
    let host = &claim.host;
    // The snapshot a restore loads may be readable even if the previous one was locked.
    if call.verb == StoreVerb::Open {
        host.clear_lock(id);
    }
    let opened = match (call.verb, query.cold, query.job) {
        (StoreVerb::Compact, true, Some(_)) => host.compact_if_cold(id).await,
        (StoreVerb::Compact, false, Some(_)) => host.compact_for(id, query.request).await.map(Some),
        _ => host.open(id).await,
    };
    if let Some(job) = query.job
        && s.link
            .call(
                claim.slot,
                &system_job_finished(job),
                Vec::new(),
                BackendError::Unavailable,
            )
            .await
            .is_err()
    {
        tracing::debug!(job_id = %job, "the system job completion could not be reported");
    }
    match opened {
        Ok(committed) => json(&answer(StoreCallState::Open, committed, None)),
        Err(e) => match host.lock_of(id) {
            Some(reason) => json(&answer(StoreCallState::Locked, None, Some(reason))),
            None => e.into_response(),
        },
    }
}

fn answer(
    state: StoreCallState,
    committed: Option<SnapshotName>,
    reason: Option<LockReason>,
) -> StoreCallAnswer {
    StoreCallAnswer {
        state,
        committed: committed.map(|n| NameParts {
            generation: n.generation(),
            sequence: n.sequence(),
        }),
        reason,
    }
}

#[derive(Deserialize)]
struct StatusQuery {
    store: Option<String>,
}

async fn status(State(s): S, Query(query): Query<StatusQuery>) -> Response {
    let claim = s.claim.get();
    if let (Some(claim), Some(id)) = (claim, query.store)
        && let Ok(id) = Uuid::parse_str(&id)
        && *lock(&s.phase) != Phase::Parking
    {
        // Retries a stale lock in the background; not waited for.
        claim.host.store_status(StoreId::from_uuid(id));
    }
    let report = claim.map(|c| c.host.report()).unwrap_or_default();
    let counters = claim.map(|c| {
        let c = &c.host.counters;
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        (
            get(&c.snapshot_failures),
            Counters {
                requests: get(&c.requests),
                embed_count: get(&c.embed_count),
                embed_millis: get(&c.embed_millis),
                snapshot_count: get(&c.snapshot_count),
                snapshot_millis: get(&c.snapshot_millis),
                snapshot_bytes: get(&c.snapshot_bytes),
            },
        )
    });
    let (snapshot_failures, counters) = counters.unwrap_or_default();
    json(&StatusAnswer {
        state: match s.phase() {
            Phase::Ready => ContainerPhase::Ready,
            Phase::Claimed => ContainerPhase::Claimed,
            Phase::Parking => ContainerPhase::Parking,
        },
        slot: claim.map(|c| c.slot),
        generation: claim.map(|c| c.generation),
        build: s.build.version.clone(),
        idle_seconds: s.idle_seconds(),
        model: s.model.state.borrow().clone(),
        stores: report
            .stores
            .iter()
            .map(|r| StoreReport {
                store_id: r.store_id,
                memory_count: r.memory_count,
                estimated_bytes: r.estimated_bytes,
                unsaved: r.unsaved,
                last_sequence: r.last_sequence,
                pending_embeddings: r.pending_embeddings,
                total_embeddable: r.total_embeddable,
                full: r.full,
            })
            .collect(),
        opening: report.opening,
        locks: report
            .locks
            .iter()
            .map(|&(store_id, reason)| StoreLock { store_id, reason })
            .collect(),
        snapshot_failures,
        counters,
    })
}

/// The memory the budget follows: the claim's `memory_limit_bytes` is the claiming
/// router's setting, which during a size rollout is not this container's, so the cgroup
/// limit caps it.
fn memory_limit(claim: u64, memory_max: Option<u64>) -> u64 {
    memory_max.map_or(claim, |m| m.min(claim))
}

/// The 503 of a parking container: the router waits and tries again.
fn parking() -> Response {
    let mut response = ApiError::unavailable(2).into_response();
    response.headers_mut().insert(
        headers::INTERNAL_STATUS,
        HeaderValue::from_static(paths::PARKING),
    );
    response
}

/// What a request's body takes of the 64 MiB: its length, nothing for no body, and for a
/// body of unknown length the largest body the store layer buffers. An import streams
/// ("no limit on the whole body"), so it takes at most the 4 MiB of one line, whatever
/// its length.
fn reservation(headers: &HeaderMap, empty: bool, body_bytes: u64, streamed: bool) -> Option<u64> {
    let mut lengths = headers.get_all(header::CONTENT_LENGTH).iter();
    let bytes = match (lengths.next(), lengths.next()) {
        (Some(v), None) => v.to_str().ok()?.parse().ok()?,
        (None, _) if empty => 0,
        (None, _) => body_bytes,
        _ => return None,
    };
    Some(if streamed {
        bytes.min(IMPORT_LINE_BYTES as u64)
    } else {
        bytes
    })
}

/// A forwarded store request.
async fn forward(State(s): S, req: Request) -> Response {
    if req.uri().path().starts_with("/internal/") {
        return ApiError::not_found("No such route").into_response();
    }
    if let Err(e) = verify_router_call(&s.router_token, req.headers()) {
        return refused(e);
    }
    if s.lease_lost() {
        return ApiError::unavailable(2).into_response();
    }
    // A pool container serves no one.
    let Some(claim) = s.claim.get().cloned() else {
        return ApiError::internal().into_response();
    };
    // Counted before the phase is read: a park that sees no request in flight has set
    // `Parking` first, so a request that slips in after its count sees `Parking` here.
    // An open event stream is not activity.
    let events = req.method() == Method::GET && req.uri().path() == "/v1/ui/events";
    let guard = (!events).then(|| s.begin());
    if s.phase() == Phase::Parking {
        return parking();
    }
    let ctx = match RequestContext::from_internal_headers(req.headers()) {
        Ok(ctx) => ctx,
        Err(e) => return e.into_response(),
    };
    // Only requests for the claimed slot: its user's, or its one store's.
    let for_me = match claim.slot {
        Slot::User(u) => ctx.user_id == u,
        Slot::Store(store) => ctx.store_id == store,
    };
    if !for_me {
        tracing::warn!(kind = "wrong_slot", container_id = %s.env.container_id, "a request for another slot was refused");
        return ApiError::internal()
            .with_request_id(ctx.request_id)
            .into_response();
    }
    let busy = || {
        ApiError::unavailable(1)
            .with_request_id(ctx.request_id)
            .into_response()
    };
    let streamed = req.method() == Method::POST && req.uri().path() == "/v1/import";
    let Some(bytes) = reservation(
        req.headers(),
        req.body().is_end_stream(),
        claim.body_bytes,
        streamed,
    ) else {
        return ApiError::invalid_argument("Content-Length", "Bad Content-Length").into_response();
    };
    let permit = if bytes == 0 {
        None
    } else {
        let Some(permits) = u32::try_from(bytes)
            .ok()
            .filter(|n| *n <= BODY_BYTES_IN_FLIGHT)
        else {
            return busy();
        };
        match s.bodies.clone().try_acquire_many_owned(permits) {
            Ok(p) => Some(p),
            Err(_) => return busy(),
        }
    };
    let mut req = req;
    let request_id = ctx.request_id;
    req.extensions_mut().insert(ctx);
    let mut cut = s.cut.subscribe();
    let response = tokio::select! {
        r = claim.store.clone().oneshot(req) => r.into_response(),
        _ = cut.wait_for(|c| *c) => ApiError::unavailable(2).with_request_id(request_id).into_response(),
    };
    drop(permit);
    let (parts, body) = response.into_parts();
    let cut = s.cut.subscribe();
    Response::from_parts(
        parts,
        Body::new(Watched {
            inner: body,
            cut: Box::pin(async move {
                let mut cut = cut;
                if cut.wait_for(|c| *c).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }),
            _guard: guard,
        }),
    )
}

/// A response body that keeps its request counted as activity until it ends, and breaks
/// off when a park cuts the requests that outlived its wait (a long export).
struct Watched {
    inner: Body,
    cut: Pin<Box<dyn Future<Output = ()> + Send>>,
    _guard: Option<ActivityGuard>,
}

impl HttpBody for Watched {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if self.cut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(axum::Error::new("cut off by a park"))));
        }
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_follows_the_smaller_of_the_claim_and_the_cgroup() {
        const GIB: u64 = 1 << 30;
        assert_eq!(memory_limit(2 * GIB, Some(GIB)), GIB);
        assert_eq!(memory_limit(GIB, Some(2 * GIB)), GIB);
        assert_eq!(memory_limit(GIB, None), GIB);
    }

    #[test]
    fn a_body_reserves_its_length_or_the_batch_limit() {
        let mut h = HeaderMap::new();
        assert_eq!(reservation(&h, true, 10, false), Some(0));
        assert_eq!(reservation(&h, false, 10, false), Some(10));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("7"));
        assert_eq!(reservation(&h, false, 10, false), Some(7));
        let line = IMPORT_LINE_BYTES as u64;
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(1u64 << 30));
        assert_eq!(
            reservation(&h, false, 10, true),
            Some(line),
            "an import streams"
        );
        assert_eq!(reservation(&h, false, 10, false), Some(1 << 30));
        h.append(header::CONTENT_LENGTH, HeaderValue::from_static("7"));
        assert_eq!(reservation(&h, false, 10, false), None);
    }
}
