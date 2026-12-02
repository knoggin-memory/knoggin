// SPDX-License-Identifier: AGPL-3.0-only
//! The broker: the routes of the router's internal listener that user containers call.
//! Open a store, begin and commit a snapshot, report a park,
//! and on one host the blob route that forwards snapshot bytes to the bucket.
//!
//! Every call proves the container token of the container it names and names a slot
//! (`Knoggin-Slot`) whose lease names that container, is `claiming` or `warm`, and has the
//! caller's address. Anything else is 409 `lease_lost`. The router mounts
//! [`broker_router`] on its internal listener and admits connections with
//! [`PeerLimits::admit`].
//!
//! A container gets the key of a store only when the store belongs to its slot: `open`
//! answers 404 `not_found` for any other store, the same as for an unknown one. Only the
//! holder, the lease whose container last opened a store, may save it (snapshots, commit
//! and the blob route); a store that changes slot waits in `open` until its old holder
//! has parked.
//!
//! Every `open` makes a new data key, so a key taken from one container opens nothing
//! that the next one writes. The key that reads a snapshot comes from that snapshot's own
//! header; the store record holds no key.
//!
//! Every commit carries the store's forget counter. A commit whose counter is above the
//! record's schedules the purge of every older snapshot 24 to 25 hours later
//! (`StoreRecord::note_forget`). `open` hands out a waiting restore with its ID
//! (`StoreRecord::restore_to_load`), and only a commit that names that ID completes it
//! (`StoreRecord::finish_restore`: the snapshot newest until then marked before-restore, and
//! the undo rule). `open` answers the record's counter, so the store's counter never goes
//! back. Every commit ends by dropping the marks that protect nothing.
//!
//! The storage allowance of an account (a user's own stores, or one shared app) is kept by
//! four rules on each store's counted size (newest snapshot plus reserved room): `open`
//! counts the snapshot it hands out and nothing reserved; `room` reserves, write first and
//! check after, and gives back what passes the limit; `snapshots` grants a link no larger
//! than the counted size and checks a larger one against the hard line; `commit` counts the
//! object's real size and keeps reserved at most what was reserved before.

pub mod api;
mod blob;
mod chain;
mod limits;

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use knoggin_core::snapshot::{ChainPolicy, SnapshotFile, SnapshotName, must_rebase};
use knoggin_core::{StoreId, Timestamp};
use knoggin_crypto::{DataKey, KeyError, KeyProvider, KeyScope, container};
use knoggin_http::error::{Code, LockReason, QUOTA};
use knoggin_http::host::{ROOM_CHUNK, header_key};
use knoggin_state::record::{
    Account, ChainFigures, CleanupReason, Holder, Lease, LeaseState, Newest, NotCommitted,
    ParkReason, Slot, SnapshotWriter, StoreRecord,
};
use knoggin_state::stores::SnapshotGrantResult;
use knoggin_state::{Clock, Leases, Meta, StateError, Stores, Versioned};
use serde::Serialize;
use uuid::Uuid;

pub use limits::{PeerGuard, PeerLimits};

use self::api::{
    BrokerCode, ChainLink, CommitRequest, GenerationKey, KeyText, MAX_ROOM_BYTES, NAME_TAKEN,
    OpenAnswer, OpenPoint, OpenRequest, REBASE_REQUIRED, RESTORE_CHANGED, RestoreFailedRequest,
    RestoreLink, RoomAnswer, RoomRequest, SnapshotsRequest, UPLOAD_BUDGET, UploadLink, paths,
};
use self::limits::{CallLimits, CallSlot, HourlyBytes};
use crate::json;
use crate::link::{
    CallRefused, ContainerCaller, InternalSecret, LinkError, MAX_ANSWER_BYTES, PeerAddr,
    verify_container_call,
};
use crate::settings::store_budget;
use crate::storage::{ObjectStorage, SignedRequest, StorageError, names};
use knoggin_http::edge::snapshots::{counted_drop, counted_restore};

/// Counts in a commit must not pass this.
const MAX_COUNT: u64 = 1_000_000_000;
/// The bytes `open` reads of a snapshot for its header, which is at most 2,148.
const HEADER_BYTES: usize = 4096;
/// How long that read may take, answer and bytes.
const HEADER_READ_TIME: Duration = Duration::from_secs(10);
/// The longest `lastWriteClient` a commit may carry, in characters.
const MAX_CLIENT_CHARS: usize = 64;

/// The line no account's live data passes, whatever its containers do: the limit plus a
/// quarter of it, at least 64 MiB more. An honest container stays under the limit by
/// reserving; the margin covers what reserving cannot see ahead (one request per store
/// accepted with a little room left).
pub fn hard_line(limit: u64) -> u64 {
    limit.saturating_add((limit / 4).max(64 << 20))
}

/// What the router runs when a container reports `parked`: "Mark gone" without its stop
/// (how the container ended, then the record `gone` and the lease parked in one write)
/// for that container, then a stop in case it lingers. It belongs to the router's lease
/// code; the broker has checked the caller and its lease first.
pub type OnParked = Arc<
    dyn Fn(ContainerCaller) -> Pin<Box<dyn Future<Output = Result<(), BrokerError>> + Send>>
        + Send
        + Sync,
>;

/// What the broker runs to ask a slot's container to park: record the request on its lease
/// and send `park` to the container at once. It belongs to the router's lease code and
/// reports its failures itself.
pub type AskPark =
    Arc<dyn Fn(Slot, ParkReason) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What the broker is built with.
pub struct BrokerConfig {
    /// Hosted maintenance authority for this broker.
    pub maintenance: crate::maintenance::HostedMaintenance,
    /// `internal.secret`: every container token is recomputed from it.
    pub secret: Arc<InternalSecret>,
    /// Lease records.
    pub leases: Leases,
    /// Holds the rollout cutoff for refreshing old snapshot keys.
    pub meta: Meta,
    /// Store records.
    pub stores: Stores,
    /// Makes each open's data key and unwraps the key in a snapshot's header.
    pub keys: Arc<dyn KeyProvider>,
    /// The bucket.
    pub storage: Arc<dyn ObjectStorage>,
    /// The current time.
    pub clock: Clock,
    /// `storage.link_ttl_seconds`.
    pub link_ttl: Duration,
    /// `containers.memory_mib` in bytes: a snapshot may be twice its store budget.
    pub memory_limit_bytes: u64,
    /// `limits.upload_bytes_per_hour` (`RouterSettings::upload_bytes_per_hour`).
    pub upload_bytes_per_hour: u64,
    /// Hourly download budget on the one-host relay.
    pub download_bytes_per_hour: u64,
    /// `retention.days`: a restore that waited longer is dropped at open.
    pub retention_days: u32,
    /// `limits.stored_bytes_per_user`; `None` is no cap.
    pub stored_bytes_per_user: Option<u64>,
    /// `limits.stored_bytes_per_shared_app`; `None` is no cap.
    pub stored_bytes_per_shared_app: Option<u64>,
    /// One host: links are paths of the blob route, which each container sends to the
    /// router address it was started with, and the route is on.
    pub one_host: bool,
    /// The per-address counts that the listener's `admit` also uses.
    pub peers: Arc<PeerLimits>,
    /// What `parked` runs.
    pub on_parked: OnParked,
    /// How the broker asks a container to park (`moved`, `lifetime`).
    pub ask_park: AskPark,
}

impl std::fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("link_ttl", &self.link_ttl)
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("one_host", &self.one_host)
            .finish_non_exhaustive()
    }
}

struct Broker {
    config: BrokerConfig,
    calls: Arc<CallLimits>,
    uploads: HourlyBytes,
    downloads: HourlyBytes,
    bucket: reqwest::Client,
}

impl Broker {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis((self.config.clock)())
    }

    /// The largest snapshot: twice the store budget of a container.
    fn size_bound(&self) -> u64 {
        store_budget(self.config.memory_limit_bytes).saturating_mul(2)
    }

    /// The limit of an account; `None` when no cap applies.
    fn limit_of(&self, account: Account) -> Option<u64> {
        match account {
            Account::Owner(_) => self.config.stored_bytes_per_user,
            Account::SharedApp(_) => self.config.stored_bytes_per_shared_app,
        }
    }

    /// An account's usage, read consistently: what makes "write first, check after" sound.
    async fn used(&self, account: Account) -> Result<u64, BrokerError> {
        self.config.stores.used(account).await.map_err(state_failed)
    }

    /// Sets a store's reserved room to what `f` makes of its record, only while the caller
    /// holds the store. Answers how much it rose (or 0).
    async fn change_reserved(
        &self,
        record: &StoreRecord,
        me: Holder,
        f: impl Fn(&StoreRecord) -> u64,
    ) -> Result<u64, BrokerError> {
        self.config
            .stores
            .update(record.user_id, record.id, |r| {
                if r.deleted_at_ms.is_some() {
                    return Err(CommitError::Deleted);
                }
                if r.holder != Some(me) {
                    return Err(CommitError::NotHolder);
                }
                let before = r.reserved_bytes;
                r.reserved_bytes = f(r);
                Ok(r.reserved_bytes.saturating_sub(before))
            })
            .await
            .map(|(rose, _)| rose)
            .map_err(commit_failed)
    }

    /// A signed request as the container gets it: on one host the bucket's address and
    /// path are replaced by the path of the blob route, which the container sends to its
    /// own router address; the signed query stays.
    fn link_for(&self, key: &str, signed: SignedRequest) -> (String, BTreeMap<String, String>) {
        let url = if self.config.one_host {
            let query = signed.url.split_once('?').map_or("", |(_, q)| q);
            format!("{}{key}?{query}", paths::BLOB_PREFIX)
        } else {
            signed.url
        };
        (url, signed.headers.into_iter().collect())
    }
}

/// An error answer of the broker: the JSON shape of the REST API with a [`BrokerCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokerError {
    /// The code.
    pub code: BrokerCode,
    /// The reason, where one is given.
    pub reason: Option<&'static str>,
}

impl BrokerError {
    fn api(code: Code) -> Self {
        Self {
            code: BrokerCode::Api(code),
            reason: None,
        }
    }

    /// 409 `lease_lost`.
    pub fn lease_lost() -> Self {
        Self {
            code: BrokerCode::LeaseLost,
            reason: None,
        }
    }

    /// 503 `unavailable`: a dependency is down.
    pub fn unavailable() -> Self {
        Self::api(Code::Unavailable)
    }

    /// 500 `internal`.
    pub fn internal() -> Self {
        Self::api(Code::Internal)
    }

    fn invalid() -> Self {
        Self::api(Code::InvalidArgument)
    }

    fn locked(reason: LockReason) -> Self {
        Self {
            code: BrokerCode::Api(Code::StoreLocked),
            reason: Some(reason.as_str()),
        }
    }

    fn status(self) -> StatusCode {
        match self.code {
            BrokerCode::LeaseLost => StatusCode::CONFLICT,
            BrokerCode::Api(code) => code.status(),
        }
    }
}

#[derive(Serialize)]
struct ErrorOut {
    error: ErrorFields,
}

#[derive(Serialize)]
struct ErrorFields {
    code: &'static str,
    message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl IntoResponse for BrokerError {
    fn into_response(self) -> Response {
        let body = ErrorOut {
            error: ErrorFields {
                code: self.code.as_str(),
                message: "The broker refused the call",
                reason: self.reason,
            },
        };
        let mut response = (
            self.status(),
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            serde_json::to_vec(&body).unwrap_or_default(),
        )
            .into_response();
        if self.code == BrokerCode::Api(Code::Unavailable) {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(2));
        }
        response
    }
}

// The errors themselves are not logged: a state error's text can quote a database
// message, a storage error a service code with a key in it.
fn state_failed(_: StateError) -> BrokerError {
    tracing::warn!(kind = "state", "the state database failed in a broker call");
    BrokerError::unavailable()
}

fn storage_failed(_: StorageError) -> BrokerError {
    tracing::warn!(kind = "bucket", "the bucket failed in a broker call");
    BrokerError::unavailable()
}

/// The broker's routes. The router mounts them on its internal listener (after
/// `serve_tls`, which puts [`PeerAddr`] in every request); every other path is 404.
/// Fails only when the HTTP client for the blob route cannot be built.
pub fn broker_router(mut config: BrokerConfig) -> Result<Router, LinkError> {
    let bucket = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(crate::link::CONNECT_TIMEOUT)
        .build()
        .map_err(|_| LinkError::Tls)?;
    config.stores = config
        .stores
        .with_owner_allowance(config.stored_bytes_per_user.is_some());
    let broker = Arc::new(Broker {
        calls: CallLimits::new(config.clock.clone()),
        uploads: HourlyBytes::new(config.clock.clone(), config.upload_bytes_per_hour),
        downloads: HourlyBytes::new(config.clock.clone(), config.download_bytes_per_hour),
        bucket,
        config,
    });
    let mut router = Router::new()
        .route(paths::OPEN, post(open))
        .route(paths::REFRESH, post(refresh))
        .route(paths::OPENED, post(confirm_open))
        .route(paths::SNAPSHOTS, post(snapshots))
        .route(paths::COMMIT, post(commit))
        .route(paths::ROOM, post(room))
        .route(paths::RESTORE_FAILED, post(restore_failed))
        .route(paths::PARKED, post(parked));
    if broker.config.maintenance.enabled() {
        router = router
            .route(paths::FULL_COPY, post(full_copy))
            .route(paths::FULL_COPY_WRITE_FAILED, post(full_copy_write_failed))
            .route(paths::SYSTEM_JOB_FINISHED, post(system_job_finished))
            .route(paths::SYSTEM_JOB_START, post(system_job_start));
    }
    if broker.config.one_host {
        router = router.route(&format!("{}{{*key}}", paths::BLOB_PREFIX), any(blob::blob));
    }
    Ok(router
        .fallback(|| async { BrokerError::api(Code::NotFound) })
        .with_state(broker))
}

/// A checked caller: its identity, its lease, and its place among the container's calls.
struct Checked {
    caller: ContainerCaller,
    lease: Versioned<Lease>,
    call: CallSlot,
}

impl Checked {
    /// The caller as a store's holder: its slot and its lease's generation.
    fn me(&self) -> Holder {
        Holder {
            slot: self.caller.slot,
            generation: self.lease.value.generation,
        }
    }
}

/// The checks of every call: the peer address is not refused, protocol, container token,
/// the lease of the slot the call names (it names this container, is `claiming` or `warm`,
/// and has the caller's IP), then the per-container limits.
async fn check(
    broker: &Broker,
    peer: PeerAddr,
    headers: &HeaderMap,
) -> Result<Checked, BrokerError> {
    check_call(broker, peer, headers, true).await
}

async fn check_call(
    broker: &Broker,
    peer: PeerAddr,
    headers: &HeaderMap,
    rate_limited: bool,
) -> Result<Checked, BrokerError> {
    // An address refused for failed tokens gets nothing on a connection it already holds.
    if broker.config.peers.is_refused(peer.ip()) {
        return Err(BrokerError::api(Code::RateLimited));
    }
    let caller = match verify_container_call(&broker.config.secret, headers) {
        Ok(caller) => caller,
        Err(CallRefused::Protocol) => return Err(BrokerError::internal()),
        Err(CallRefused::Identity | CallRefused::Token) => {
            broker.config.peers.token_failed(peer.ip());
            return Err(BrokerError::lease_lost());
        }
    };
    let lease = broker
        .config
        .leases
        .get(caller.slot)
        .await
        .map_err(state_failed)?
        .ok_or_else(BrokerError::lease_lost)?;
    let l = &lease.value;
    let at_address = l
        .address
        .as_deref()
        .and_then(|a| a.parse::<SocketAddr>().ok())
        .is_some_and(|a| a.ip().to_canonical() == peer.ip());
    if l.container_id != Some(caller.container_id)
        || !matches!(l.state, LeaseState::Claiming | LeaseState::Warm)
        || !at_address
    {
        return Err(BrokerError::lease_lost());
    }
    // Only after the lease and the address: a leaked secret used from elsewhere cannot
    // use up the calls of the container it names.
    let call = broker
        .calls
        .enter(caller.container_id, rate_limited)
        .ok_or_else(|| BrokerError::api(Code::RateLimited))?;
    Ok(Checked {
        caller,
        lease,
        call,
    })
}

/// The store a route names: a UUID, a store that exists, not marked deleted.
async fn named_store(broker: &Broker, store: &str) -> Result<Versioned<StoreRecord>, BrokerError> {
    let id = Uuid::parse_str(store).map_err(|_| BrokerError::invalid())?;
    let record = broker
        .config
        .stores
        .get(StoreId::from_uuid(id))
        .await
        .map_err(state_failed)?
        .ok_or_else(|| BrokerError::api(Code::NotFound))?;
    if record.value.deleted_at_ms.is_some() {
        return Err(BrokerError::api(Code::StoreDeleting));
    }
    Ok(record)
}

/// The store of a route that saves (snapshots, the blob route): only its holder may.
/// Slot membership is not asked on purpose: a container whose store has just moved away
/// must still be able to save it once while it parks.
async fn held_store(
    broker: &Broker,
    checked: &Checked,
    store: &str,
) -> Result<Versioned<StoreRecord>, BrokerError> {
    let record = named_store(broker, store).await?;
    if record.value.holder != Some(checked.me()) {
        return Err(BrokerError::api(Code::NotFound));
    }
    Ok(record)
}

/// A JSON body of at most 1 MiB.
async fn body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, BrokerError> {
    let bytes = axum::body::to_bytes(body, MAX_ANSWER_BYTES)
        .await
        .map_err(|_| BrokerError::invalid())?;
    let text: &[u8] = if bytes.is_empty() { b"{}" } else { &bytes };
    serde_json::from_slice(text).map_err(|_| BrokerError::invalid())
}

fn name_of(n: Newest) -> Option<SnapshotName> {
    SnapshotName::new(n.generation, n.sequence).ok()
}

async fn open(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = named_store(&broker, &store).await?;
    // Only a store of the caller's own slot; a container that lost a race with a slot
    // change drops that one store and keeps its others.
    if record.value.slot() != checked.caller.slot {
        return Err(BrokerError::api(Code::NotFound));
    }
    let request: OpenRequest = body(request_body).await?;
    if !request.chain_open {
        return Err(named_conflict("chain_open_required"));
    }
    let me = checked.me();
    if let Some(holder) = record.value.holder
        && holder != me
        && holds_unsaved(&broker, holder).await?
    {
        // ponytail: that one app waits up to 2 hours behind a hung container; give
        // "moved" a shorter limit if it is ever seen
        (broker.config.ask_park)(holder.slot, ParkReason::Moved).await;
        return Err(BrokerError::unavailable());
    }
    let after = match request.after {
        Some(a) => {
            Some(SnapshotName::new(a.generation, a.sequence).map_err(|_| BrokerError::invalid())?)
        }
        None => None,
    };
    let generation = checked.lease.value.generation;
    let store_id = record.value.id;
    let (grants, grant_check) = broker
        .config
        .stores
        .guarded_snapshot_grants(&record.value)
        .await
        .map_err(state_failed)?;
    let prefix = names::snapshot_prefix(store_id);
    let listed_at_ms = (broker.config.clock)();
    let listed: Vec<_> = broker
        .config
        .storage
        .list(&prefix)
        .await
        .map_err(storage_failed)?
        .into_iter()
        .filter_map(|o| names::listed(&prefix, &o))
        .collect();
    let listing = chain::Listing::new(&listed);
    let unreadable = || BrokerError::locked(LockReason::SnapshotUnreadable);
    // A name above the lease's generation: saving now would put new snapshots below it.
    if let Some(ahead) = listed
        .iter()
        .map(|o| o.name)
        .chain(grants.iter().filter_map(|g| g.name.name()))
        .max()
        && ahead.generation() > generation
    {
        let now_secs = u64::try_from((broker.config.clock)().div_euclid(1000)).unwrap_or(0);
        if now_secs > ahead.generation() {
            // The next claim brings a generation above it. A store moved into a container
            // older than its last snapshots gets here too: it waits for that claim.
            (broker.config.ask_park)(checked.caller.slot, ParkReason::Lifetime).await;
            return Err(BrokerError::unavailable());
        }
        return Err(unreadable());
    }
    let now_ms = (broker.config.clock)();
    let floor = record.value.floor_at(now_ms).and_then(Newest::name);
    let restore_path = |n: Newest| {
        listing
            .eligible_path(&record.value, n.name()?)
            .filter(|path| floor.is_none_or(|f| path[0].name >= f))
    };
    let is_listed = |n: Newest| restore_path(n).is_some();
    let (restore, dropped) =
        match record
            .value
            .restore_to_load(is_listed, now_ms, broker.config.retention_days)
        {
            Ok(restore) => (restore, None),
            Err(why) => {
                tracing::warn!(
                    store_id = %record.value.id,
                    kind = "restore_dropped",
                    reason = why.as_str(),
                    "a waiting restore was dropped; the store opens from its newest"
                );
                counted_drop(why);
                (None, Some(why))
            }
        };
    let restore_target = restore.map(|(_, target)| target);
    let next_sequence = record.value.first_sequence(
        generation,
        listed
            .iter()
            .map(|o| o.name)
            .chain(grants.iter().filter_map(|g| g.name.name()))
            .filter(|n| n.generation() == generation)
            .map(SnapshotName::sequence)
            .max(),
    );
    // The record this open writes: the caller becomes the holder, a dropped restore is
    // cleared without its commit (first, so its uploads count as its target while every
    // abandoned range still exists), an evicted abandoned range whose names thinning
    // removed is dropped once no upload whose link was signed before its eviction can still
    // land, what this open writes is its own (never part of an abandoned range), and a
    // restore this open loads notes where its uploads begin.
    let mut next = record.value.clone();
    let mut missing = Vec::new();
    for name in next.missing_delete_marks(&listed, listed_at_ms) {
        if let Ok(false) = names::snapshot_exists(&*broker.config.storage, store_id, name).await {
            missing.push(name);
        }
    }
    next.drop_confirmed_delete_marks(&missing, listed_at_ms);
    next.holder = Some(me);
    if let Some(why) = dropped {
        next.drop_restore(why, Some(now_ms));
    }
    if broker.config.maintenance.enabled() {
        next.separate_rejected_changes();
    }
    let names: Vec<SnapshotName> = listed.iter().map(|o| o.name).collect();
    let link_ttl_ms = i64::try_from(broker.config.link_ttl.as_millis()).unwrap_or(i64::MAX);
    next.drop_evicted(&names, now_ms, link_ttl_ms);
    next.note_open(
        Newest {
            generation,
            sequence: next_sequence,
        },
        restore_target.is_some(),
    );
    let normal = listing.normal(&next, &grants, after, now_ms);
    let chosen = match restore_target {
        Some(name) if after.is_none() => restore_path(name.into()).ok_or_else(unreadable)?,
        Some(_) => return Err(unreadable()),
        None => normal.as_ref().map_err(|()| unreadable())?.0.clone(),
    };
    let candidates = normal.map_or_else(|()| Vec::new(), |(_, candidates)| candidates);
    let verified = record
        .value
        .snapshot_writer
        .as_ref()
        .filter(|w| w.recovered_verified)
        .and_then(|w| w.recovered)
        .filter(|g| candidates.contains(g));
    let recovered = if restore.is_some() {
        verified
    } else {
        candidates.first().copied()
    };
    let recovered_verified = recovered.is_some() && recovered == verified;
    let confirm_recovered = restore.is_none() && recovered.is_some() && !recovered_verified;
    let chosen_figures = chain::figures(&chosen);
    let same_generation = chosen_figures.is_some_and(|f| f.tip.generation == generation);
    next.snapshot_writer = Some(SnapshotWriter {
        first: Newest {
            generation,
            sequence: next_sequence,
        },
        head: chosen_figures,
        previous: None,
        must_full: same_generation
            || restore_target.is_some()
            || chosen
                .first()
                .is_some_and(|base| floor.is_some_and(|f| base.name < f)),
        recovered,
        recovered_verified,
        candidates,
        rejected_change: None,
    });
    let limit = broker.limit_of(record.value.account());
    let committed = record
        .value
        .newest
        .and_then(name_of)
        .and_then(|n| listing.eligible_path(&record.value, n));
    let committed_bytes = committed
        .as_deref()
        .map_or(record.value.snapshot_bytes, chain::bytes);
    let chosen_bytes = chain::bytes(&chosen);
    next.snapshot_bytes = match limit {
        Some(_) => chosen_bytes.max(committed_bytes),
        None => chosen_bytes,
    };
    next.reserved_bytes = 0;
    // An open that makes the store count more than it did hands out something no check has
    // counted yet (an upload granted before the store's counted size fell, say): it is
    // checked against the hard line like a larger link, once the record is written. A
    // restore is never refused.
    let hard = limit.filter(|_| {
        restore_target.is_none() && next.counted_bytes() > record.value.counted_bytes()
    });
    let mut keys = Vec::new();
    let mut base_header = None;
    for object in &chosen {
        let file = chain::file(*object);
        let read_generation = file.name.generation();
        if keys
            .last()
            .is_some_and(|key: &GenerationKey| key.generation == read_generation)
        {
            continue;
        }
        let (header, key) = header_read_key(&broker, store_id, file).await?;
        let read_key = match key {
            Ok(key) => key,
            Err(KeyError::UnknownMasterKey { .. }) if restore.is_some() => {
                let (id, _) = restore.ok_or_else(unreadable)?;
                fail_restore(&broker, &record.value, id, "key_unavailable").await?;
                return Err(BrokerError::unavailable());
            }
            Err(KeyError::UnknownMasterKey { .. })
                if record.value.newest.is_none()
                    || committed
                        .as_ref()
                        .is_some_and(|path| path.iter().any(|o| o.name == file.name)) =>
            {
                return Err(BrokerError::locked(LockReason::MasterKeyMissing));
            }
            Err(KeyError::UnknownMasterKey { .. }) => None,
            Err(e) => return Err(key_failed(e)),
        };
        if keys.is_empty() {
            base_header = header;
        }
        keys.push(GenerationKey {
            generation: read_generation,
            read_key: read_key.map(|key| KeyText(key.to_base64url())),
        });
    }
    // A new data key for what this open writes: a key taken from one container opens
    // nothing the next one writes.
    let scope = KeyScope {
        store: store_id,
        generation,
    };
    let (key, wrapped) = broker
        .config
        .keys
        .generate(scope)
        .await
        .map_err(key_failed)?;
    let cutoff = if base_header.is_some() {
        broker
            .config
            .meta
            .rollout()
            .await
            .map_err(state_failed)?
            .and_then(|rollout| rollout.value.retire_before_ms)
    } else {
        None
    };
    let deferred_forget = broker.config.maintenance.enabled();
    let rebase = (deferred_forget && next.rebase.is_some())
        || next.snapshot_writer.as_ref().is_some_and(|w| w.must_full)
        || base_header.is_some_and(|h| {
            h.kek_id != wrapped.kek_id
                || cutoff.is_some_and(|before| {
                    u64::try_from(before).is_ok_and(|before| {
                        h.created_ms < before || h.generation.saturating_mul(1_000) < before
                    })
                })
        });
    let links = signed_path(&broker, store_id, &chosen).await?;
    // One conditional record update writes `next`. A record that changed since it was read
    // (another container took it, it changed slot, or the restore was cancelled) is a
    // conflict.
    if next != record.value {
        let read = record.value.clone();
        broker
            .config
            .stores
            .update_with(
                read.user_id,
                read.id,
                |r| {
                    if *r != read {
                        return Err(OpenError::Changed);
                    }
                    *r = next.clone();
                    Ok(())
                },
                |_, _| Ok(grant_check.iter().cloned().collect()),
            )
            .await
            .map_err(|e| match e {
                OpenError::Changed => BrokerError::unavailable(),
                OpenError::State(e) => state_failed(e),
            })?;
    }
    if let Some(limit) = hard
        && broker.used(record.value.account()).await? > hard_line(limit)
    {
        // Nothing was handed out: the store counts what it did before, so the next open is
        // checked again.
        let before = (record.value.snapshot_bytes, record.value.reserved_bytes);
        broker
            .config
            .stores
            .update(record.value.user_id, store_id, |r| {
                if r.holder == Some(me) {
                    (r.snapshot_bytes, r.reserved_bytes) = before;
                    if r.snapshot_writer == next.snapshot_writer {
                        r.snapshot_writer.clone_from(&record.value.snapshot_writer);
                    }
                }
                Ok::<_, StateError>(())
            })
            .await
            .map_err(state_failed)?;
        return Err(over_quota());
    }
    Ok(json(&OpenAnswer {
        generation,
        next_sequence,
        data_key: KeyText(key.to_base64url()),
        wrapped_key: URL_SAFE_NO_PAD.encode(&wrapped.blob),
        kek_id: wrapped.kek_id,
        keys,
        rebase,
        deferred_forget,
        confirm_recovered,
        restore: restore.map(|(id, from)| RestoreLink {
            id,
            from: from.to_string(),
        }),
        forget_epoch: record.value.forget_epoch,
        quota_limit_bytes: limit,
        chain: links,
    }))
}

async fn confirm_open(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let request: OpenPoint = body(request_body).await?;
    let tip = SnapshotName::try_from(request.tip).map_err(|_| BrokerError::invalid())?;
    broker
        .config
        .stores
        .update(record.value.user_id, record.value.id, |r| {
            if r.deleted_at_ms.is_some() || r.holder != Some(checked.me()) {
                return Err(BrokerError::api(Code::NotFound));
            }
            let writer = r
                .snapshot_writer
                .as_mut()
                .filter(|w| {
                    w.first.generation == checked.lease.value.generation
                        && w.first.sequence == request.next_sequence
                        && w.head.is_some_and(|f| f.tip.name() == Some(tip))
                        && w.recovered.is_some_and(|g| g.name.name() == Some(tip))
                })
                .ok_or_else(BrokerError::unavailable)?;
            writer.recovered_verified = true;
            Ok(())
        })
        .await?;
    Ok(StatusCode::OK.into_response())
}

async fn refresh(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let request: OpenPoint = body(request_body).await?;
    let tip = SnapshotName::try_from(request.tip).map_err(|_| BrokerError::invalid())?;
    let writer = record
        .value
        .snapshot_writer
        .as_ref()
        .filter(|w| {
            w.first.generation == checked.lease.value.generation
                && w.first.sequence == request.next_sequence
                && w.head.is_some_and(|head| head.tip.name() == Some(tip))
        })
        .ok_or_else(BrokerError::unavailable)?;
    let prefix = names::snapshot_prefix(record.value.id);
    let objects: Vec<_> = broker
        .config
        .storage
        .list(&prefix)
        .await
        .map_err(storage_failed)?
        .iter()
        .filter_map(|o| names::listed(&prefix, o))
        .collect();
    let path = chain::Listing::new(&objects)
        .eligible_path(&record.value, tip)
        .ok_or_else(BrokerError::unavailable)?;
    if chain::figures(&path) != writer.head {
        return Err(BrokerError::unavailable());
    }
    let current = held_store(&broker, &checked, &store).await?;
    if current.version != record.version {
        return Err(BrokerError::unavailable());
    }
    Ok(json(&signed_path(&broker, record.value.id, &path).await?))
}

async fn signed_path(
    broker: &Broker,
    store: StoreId,
    path: &[knoggin_core::snapshot::SnapshotObject],
) -> Result<Vec<ChainLink>, BrokerError> {
    let mut links = Vec::with_capacity(path.len());
    for &object in path {
        let key = names::file_key(store, chain::file(object));
        let signed = broker
            .config
            .storage
            .presign_get(&key, broker.config.link_ttl, broker.now())
            .await
            .map_err(storage_failed)?;
        let expires_ms = signed.expires_ms;
        let (url, headers) = broker.link_for(&key, signed);
        links.push(ChainLink {
            generation: object.name.generation(),
            sequence: object.name.sequence(),
            prev: object.prev.map(Into::into),
            size_bytes: object.size_bytes,
            expires_ms,
            url,
            headers,
        });
    }
    Ok(links)
}

/// A key error in `open`: a master key the key set lacks locks the store; anything else is
/// an outage.
fn key_failed(e: KeyError) -> BrokerError {
    if let KeyError::UnknownMasterKey { .. } = e {
        return BrokerError::locked(LockReason::MasterKeyMissing);
    }
    tracing::warn!(kind = "key", "the key provider failed in a broker call");
    BrokerError::unavailable()
}

/// The key that reads snapshot `name` of `store`, from that snapshot's own header: a ranged
/// GET of its first [`HEADER_BYTES`], straight to the bucket. `None`, logged and counted as
/// a failed snapshot, when the header does not parse, names another snapshot, or holds a
/// key that does not unwrap for this store and the name's generation; an empty object
/// (416) has no header. A read that breaks in transit, or any other bucket answer, is an
/// outage: a snapshot is never declared unreadable for want of an answer.
async fn header_read_key(
    broker: &Broker,
    store: StoreId,
    file: SnapshotFile,
) -> Result<(Option<container::Header>, Result<Option<DataKey>, KeyError>), BrokerError> {
    let name = file.name;
    let object = names::file_key(store, file);
    let signed = broker
        .config
        .storage
        .presign_get(&object, broker.config.link_ttl, broker.now())
        .await
        .map_err(storage_failed)?;
    let mut request = broker
        .bucket
        .get(&signed.url)
        .timeout(HEADER_READ_TIME)
        .header(header::RANGE, format!("bytes=0-{}", HEADER_BYTES - 1));
    for (n, v) in &signed.headers {
        request = request.header(n.as_str(), v.as_str());
    }
    let broken = |_| {
        tracing::warn!(kind = "bucket", "a snapshot header could not be read");
        BrokerError::unavailable()
    };
    let mut answer = request.send().await.map_err(broken)?;
    let mut bytes = Vec::new();
    match answer.status().as_u16() {
        200 | 206 => {
            while bytes.len() < HEADER_BYTES {
                match answer.chunk().await.map_err(broken)? {
                    Some(chunk) => bytes.extend_from_slice(&chunk),
                    None => break,
                }
            }
            bytes.truncate(HEADER_BYTES);
        }
        // An empty object: no header.
        416 => {}
        code => {
            tracing::warn!(
                kind = "bucket",
                status = code,
                "the bucket refused a snapshot header read"
            );
            return Err(BrokerError::unavailable());
        }
    }
    let header = container::read_header(&bytes).ok().map(|(h, _)| h);
    let key = match &header {
        Some(h) => header_key(&*broker.config.keys, store, name, h).await,
        None => Ok(None),
    };
    if matches!(key, Ok(None)) {
        tracing::warn!(
            store_id = %store,
            snapshot = %name,
            kind = "header_key",
            "a snapshot's header gives no key"
        );
        metrics::counter!("knoggin_snapshot_failures_total").increment(1);
    }
    Ok((header, key))
}

/// Whether a store's holder may still have unsaved writes: its lease is not parked and
/// still has the holder's generation. A lease that is gone, parked or newer does not.
async fn holds_unsaved(broker: &Broker, holder: Holder) -> Result<bool, BrokerError> {
    let lease = broker
        .config
        .leases
        .get(holder.slot)
        .await
        .map_err(state_failed)?;
    Ok(lease.is_some_and(|l| {
        l.value.state != LeaseState::Parked && l.value.generation == holder.generation
    }))
}

enum OpenError {
    Changed,
    State(StateError),
}

impl From<StateError> for BrokerError {
    fn from(error: StateError) -> Self {
        state_failed(error)
    }
}

impl From<StateError> for OpenError {
    fn from(e: StateError) -> Self {
        Self::State(e)
    }
}

/// The writer can extend what it loaded or committed. The immediately preceding parent
/// is also eligible: retrying a completed upload can commit it and return NameTaken,
/// leaving the container to retry with the same parent.
fn write_parent(
    record: &StoreRecord,
    file: SnapshotFile,
    bytes: u64,
    now_ms: i64,
) -> Result<Option<ChainFigures>, BrokerError> {
    let Some(prev) = file.prev else {
        return Ok(None);
    };
    let require_full = || named_conflict(REBASE_REQUIRED);
    if prev >= file.name {
        return Err(BrokerError::invalid());
    }
    let writer = record.snapshot_writer.as_ref().ok_or_else(require_full)?;
    if writer.must_full
        || record.restore.is_some_and(|r| r.opened_after.is_some())
        || record
            .floor_at(now_ms)
            .and_then(Newest::name)
            .is_some_and(|f| prev < f)
        || record
            .newest_forget_full_copy()
            .and_then(Newest::name)
            .is_some_and(|f| prev < f)
    {
        return Err(require_full());
    }
    let parent = chain::parent(writer, prev).ok_or_else(BrokerError::invalid)?;
    if record
        .floor_at(now_ms)
        .and_then(Newest::name)
        .is_some_and(|floor| parent.base.name().is_none_or(|base| base < floor))
        || must_rebase(
            &ChainPolicy::BROKER,
            &chain::stats(parent),
            bytes,
            file.name.generation() != prev.generation(),
        )
        .is_some()
    {
        return Err(require_full());
    }
    Ok(Some(parent))
}

/// Records an observable failure only for the same writer and outstanding cleanup.
async fn note_rebase_refusal(broker: &Broker, record: &StoreRecord, reason: CleanupReason) {
    if !broker.config.maintenance.enabled() {
        return;
    }
    let Some(waiting) = record.rebase else { return };
    if let Err(e) = broker
        .config
        .stores
        .update_cleanup(record.user_id, record.id, |r, cleanup| {
            if r.holder == record.holder
                && r.snapshot_writer.as_ref().map(|w| w.first)
                    == record.snapshot_writer.as_ref().map(|w| w.first)
                && r.forget_epoch == record.forget_epoch
                && r.rebase.is_some_and(|w| w.since_ms == waiting.since_ms)
            {
                cleanup.notice_mut(r.forget_epoch, waiting.since_ms).reason = Some(reason);
            }
            Ok::<_, StateError>(())
        })
        .await
    {
        tracing::warn!(store_id = %record.id, error = %e, "the full-copy failure could not be recorded");
    }
}

fn named_conflict(reason: &'static str) -> BrokerError {
    BrokerError {
        code: BrokerCode::Api(Code::Conflict),
        reason: Some(reason),
    }
}

async fn snapshots(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let request: SnapshotsRequest = body(request_body).await?;
    if request.size_bytes > broker.size_bound() {
        return Err(BrokerError::invalid());
    }
    let name = SnapshotName::new(checked.lease.value.generation, request.sequence)
        .map_err(|_| BrokerError::invalid())?;
    let file = SnapshotFile {
        name,
        prev: request
            .prev
            .map(SnapshotName::try_from)
            .transpose()
            .map_err(|_| BrokerError::invalid())?,
    };
    let prefix = names::snapshot_prefix(record.value.id);
    if record.value.snapshot_path_rejected([name]) {
        return Err(named_conflict(NAME_TAKEN));
    }
    let names = match broker
        .config
        .storage
        .list(&format!("{prefix}{name}."))
        .await
    {
        Ok(names) => names,
        Err(e) => {
            if file.prev.is_none() {
                note_rebase_refusal(&broker, &record.value, CleanupReason::StorageUnavailable)
                    .await;
            }
            return Err(storage_failed(e));
        }
    };
    if names
        .iter()
        .any(|o| names::name_in(&prefix, &o.key).is_some_and(|f| f.name == name))
    {
        return Err(named_conflict(NAME_TAKEN));
    }
    let now_ms = broker.now().millis();
    let parent = write_parent(&record.value, file, request.size_bytes, now_ms)?;
    let register = || async {
        let Some(writer) = &record.value.snapshot_writer else {
            return Ok(());
        };
        let grant = chain::grant(file);
        if grant.name < writer.first {
            return Err(named_conflict(NAME_TAKEN));
        }
        let current = held_store(&broker, &checked, &store).await?;
        if current
            .value
            .snapshot_writer
            .as_ref()
            .is_none_or(|w| w.first != writer.first)
            || write_parent(&current.value, file, request.size_bytes, now_ms)? != parent
        {
            return Err(BrokerError::unavailable());
        }
        let stores = &broker.config.stores;
        let registered = if broker.config.maintenance.enabled() {
            stores
                .register_snapshot_grant(record.value.id, checked.me(), writer.first, grant)
                .await?
        } else {
            stores
                .register_legacy_snapshot_grant(record.value.id, checked.me(), writer.first, grant)
                .await?
        };
        match registered {
            SnapshotGrantResult::Granted => Ok(()),
            SnapshotGrantResult::NameTaken => Err(named_conflict(NAME_TAKEN)),
            SnapshotGrantResult::NeedsFullCopy => Err(named_conflict(REBASE_REQUIRED)),
        }
    };
    let reserve_refusal = broker.config.maintenance.enabled() && file.prev.is_some();
    if reserve_refusal {
        // A refusal slot must exist before charging quota, budget or a change link.
        register().await?;
    }
    let needed = parent
        .map_or(0, |f| f.base_bytes.saturating_add(f.change_bytes))
        .saturating_add(request.size_bytes);
    let account = record.value.account();
    // A link no larger than the counted size, or for a restore, is granted. A larger
    // path raises the counted size against the hard line.
    if let Some(limit) = broker.limit_of(account)
        && needed > record.value.counted_bytes()
        && record.value.restore.is_none()
    {
        raise_counted(&broker, &record.value, checked.me(), needed, limit).await?;
    }
    // The hourly budget belongs to the store's account, whichever container saves.
    if !broker.uploads.take(account, request.size_bytes) {
        if file.prev.is_none() {
            note_rebase_refusal(&broker, &record.value, CleanupReason::UploadBudget).await;
        }
        return Err(BrokerError {
            code: BrokerCode::Api(Code::RateLimited),
            reason: Some(UPLOAD_BUDGET),
        });
    }
    let object = names::file_key(record.value.id, file);
    let signed = match broker
        .config
        .storage
        .presign_put_new(
            &object,
            request.size_bytes,
            broker.config.link_ttl,
            broker.now(),
        )
        .await
    {
        Ok(signed) => signed,
        Err(e) => {
            if file.prev.is_none() {
                note_rebase_refusal(&broker, &record.value, CleanupReason::StorageUnavailable)
                    .await;
            }
            return Err(storage_failed(e));
        }
    };
    if !reserve_refusal {
        register().await?;
    }
    let method = signed.method.clone();
    let expires_at = Timestamp::from_millis(signed.expires_ms)
        .to_rfc3339()
        .ok_or_else(BrokerError::internal)?;
    let (url, headers) = broker.link_for(&object, signed);
    Ok(json(&UploadLink {
        method,
        url,
        headers,
        expires_at,
    }))
}

async fn system_job_finished(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(job): Path<Uuid>,
    req: Request,
) -> Result<StatusCode, BrokerError> {
    let checked = check_call(&broker, peer, req.headers(), false).await?;
    broker
        .config
        .meta
        .finish_system_job(job, checked.caller.container_id)
        .await
        .map_err(state_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn system_job_start(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path((job, store)): Path<(Uuid, StoreId)>,
    req: Request,
) -> Result<StatusCode, BrokerError> {
    let checked = check_call(&broker, peer, req.headers(), false).await?;
    if !broker
        .config
        .meta
        .start_system_job(job, checked.caller.container_id, store)
        .await
        .map_err(state_failed)?
    {
        return Err(BrokerError::api(Code::Conflict));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn full_copy(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<StatusCode, BrokerError> {
    use knoggin_state::record::FullCopyResult;

    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let proof: api::FullCopyProof = body(request_body).await?;
    if record.value.slot() != checked.me().slot {
        return Err(commit_failed(CommitError::NotHolder));
    }
    let writer = record
        .value
        .snapshot_writer
        .as_ref()
        .map(|writer| writer.first);
    let name = SnapshotName::try_from(proof.name).map_err(|_| BrokerError::invalid())?;
    let point = Newest::from(name);
    let result = FullCopyResult::Done {
        committed: Some(point),
        verified: true,
    };
    let stores = &broker.config.stores;
    let cleanup = stores.snapshot_cleanup(&record.value).await?;
    match cleanup
        .full_copy
        .filter(|copy| copy.request.id == proof.request)
    {
        Some(copy) if copy.request.result.is_none() => {}
        Some(copy) if copy.request.result == Some(result) => return Ok(StatusCode::OK),
        None if stores
            .completed_full_copy(record.value.id, proof.request)
            .await?
            == Some(result) =>
        {
            return Ok(StatusCode::OK);
        }
        _ => return Err(BrokerError::invalid()),
    }
    let file = SnapshotFile { name, prev: None };
    let Some(bytes) = listed_size(&broker, record.value.id, file).await? else {
        return Err(BrokerError::unavailable());
    };
    let now = (broker.config.clock)();
    stores
        .update_cleanup(record.value.user_id, record.value.id, |r, cleanup| {
            if r.deleted_at_ms.is_some() {
                return Err(CommitError::Deleted);
            }
            if r.holder != Some(checked.me())
                || r.slot() != checked.me().slot
                || r.snapshot_writer.as_ref().map(|w| w.first) != writer
            {
                return Err(CommitError::NotHolder);
            }
            let Some(request) = cleanup
                .full_copy
                .as_mut()
                .filter(|p| p.request.id == proof.request)
            else {
                return Err(CommitError::Rejected(BrokerError::invalid()));
            };
            if request.request.result == Some(result) {
                return Ok(());
            }
            if request.request.result.is_some() {
                return Err(CommitError::Rejected(BrokerError::invalid()));
            }
            // An exact full object is insufficient on its own: a crashed upload can
            // leave an object that never became the committed base.
            if r.chain
                .is_none_or(|chain| chain.base != point || chain.base_bytes != bytes)
                || r.rebase.is_some()
            {
                return Err(CommitError::Rejected(named_conflict(REBASE_REQUIRED)));
            }
            request.finish(result, now);
            Ok(())
        })
        .await
        .map_err(commit_failed)?;
    Ok(StatusCode::OK)
}

async fn full_copy_write_failed(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<StatusCode, BrokerError> {
    let checked = check(&broker, peer, req.headers()).await?;
    let record = held_store(&broker, &checked, &store).await?;
    note_rebase_refusal(&broker, &record.value, CleanupReason::StorageUnavailable).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn commit(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path((store, sequence)): Path<(String, u64)>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    // Checked here before the body, and again inside the record update below.
    let record = held_store(&broker, &checked, &store).await?;
    let me = checked.me();
    let request: CommitRequest = body(request_body).await?;
    let name = SnapshotName::new(checked.lease.value.generation, sequence)
        .map_err(|_| BrokerError::invalid())?;
    let file = SnapshotFile {
        name,
        prev: request
            .prev
            .map(SnapshotName::try_from)
            .transpose()
            .map_err(|_| BrokerError::invalid())?,
    };
    // The forget counter only ever rises, one per forget that removed a memory (plus one
    // at a restore): a counter far past the record's would stop every later purge for good.
    if request.memory_count > MAX_COUNT
        || request.namespace_count > MAX_COUNT
        || request.forget_epoch > record.value.forget_epoch.saturating_add(MAX_COUNT)
        || request
            .last_write_client
            .as_ref()
            .is_some_and(|c| c.chars().count() > MAX_CLIENT_CHARS)
    {
        return Err(BrokerError::invalid());
    }
    let last_write_ms = match &request.last_write_at {
        Some(text) => Some(
            Timestamp::parse_rfc3339(text)
                .map_err(|_| BrokerError::invalid())?
                .millis(),
        ),
        None => None,
    };
    let restored = match &request.restored {
        Some(link) => Some((
            link.id,
            link.from
                .parse::<SnapshotName>()
                .map_err(|_| BrokerError::invalid())?,
        )),
        None => None,
    };
    if restored.is_some() && file.prev.is_some() {
        return Err(BrokerError::invalid());
    }
    // Count the exact object as stored, never the size in the body.
    let real = match listed_size(&broker, record.value.id, file).await {
        Ok(real) => real,
        Err(e) => {
            if file.prev.is_none() {
                note_rebase_refusal(&broker, &record.value, CleanupReason::StorageUnavailable)
                    .await;
            }
            return Err(e);
        }
    };
    let limit = broker.limit_of(record.value.account());
    let (grants, grant_check) = if file.prev.is_some() {
        broker
            .config
            .stores
            .guarded_snapshot_grants(&record.value)
            .await
            .map_err(state_failed)?
    } else {
        (Vec::new(), None)
    };
    let restore_bytes = record
        .value
        .snapshot_writer
        .as_ref()
        .and_then(|w| w.head)
        .filter(|head| restored.is_some_and(|(_, from)| head.tip.name() == Some(from)))
        .map_or(0, |head| head.base_bytes.saturating_add(head.change_bytes));
    // A change has a registered upload. Under a cap, a commit without its object
    // would never count it. A purge also needs proof of a durable object.
    let present = real.is_some();
    let real = real.unwrap_or(0);
    let now_ms = (broker.config.clock)();
    let retention_days = broker.config.retention_days;
    let deferred_forget = broker.config.maintenance.enabled();
    // An object larger than the store counts can only come from a link granted before the
    // store's counted size fell: it is checked against the hard line like a larger link,
    // then the record is written again. The update decides on the record it writes, so a
    // commit held open while the store's counted size falls is still checked.
    let mut raised = false;
    let (outcome, rebase) = loop {
        let updated = broker
            .config
            .stores
            .update_with(
                record.value.user_id,
                record.value.id,
                |r| {
                    if r.deleted_at_ms.is_some() {
                        return Err(CommitError::Deleted);
                    }
                    if r.holder != Some(me) {
                        return Err(CommitError::NotHolder);
                    }
                    let point = Newest::from(name);
                    if r.snapshot_path_rejected([name]) {
                        return if file.prev.is_some() {
                            Ok(Committed::QuotaRejected)
                        } else {
                            Err(CommitError::Rejected(named_conflict(NAME_TAKEN)))
                        };
                    }
                    // What a restore cleared without its commit uploaded is never the store's, even
                    // for a later restore of the same target.
                    if r.abandoned(point) {
                        return Err(CommitError::RestoreChanged);
                    }
                    let replay = r.newest.and_then(name_of).is_some_and(|n| n >= name);
                    if !present
                        && restored.is_none()
                        && (limit.is_some()
                            || file.prev.is_some()
                            || r.rebase.is_some()
                            || request.forget_epoch > r.forget_epoch)
                    {
                        return Err(CommitError::Rejected(BrokerError::invalid()));
                    }
                    let outcome = 'commit: {
                        if let Some((id, from)) = restored {
                            match r.restore_commit_check(id, from.into(), now_ms) {
                                Ok(()) if present => {}
                                Ok(()) => {
                                    return Err(CommitError::Rejected(BrokerError::unavailable()));
                                }
                                // Cancelled, ended or replaced since this open, even by a restore
                                // of the same target.
                                Err(NotCommitted::Changed) => {
                                    return Err(CommitError::RestoreChanged);
                                }
                                // Its day is over (its first save retried through an outage past
                                // the purge), or a forget came after it: the restore ends, and
                                // what was uploaded for it is abandoned.
                                Err(NotCommitted::Dropped(why)) => {
                                    r.drop_restore(why, Some(now_ms));
                                    break 'commit Committed::Dropped(why.as_str());
                                }
                            }
                        }
                        if !deferred_forget && restored.is_none() {
                            // As before, a new purge makes its change parent ineligible.
                            // A refused change leaves this purge unwritten.
                            r.note_legacy_forget(point, request.forget_epoch, now_ms);
                        }
                        // Only ever raise `newest`; a lower name is answered as done.
                        if replay {
                            if deferred_forget && restored.is_none() {
                                r.note_forget(
                                    point,
                                    request.forget_epoch,
                                    now_ms,
                                    file.prev.is_none(),
                                );
                            }
                            break 'commit Committed::Done(false);
                        }
                        let parent =
                            write_parent(r, file, real, now_ms).map_err(CommitError::Rejected)?;
                        let signed = chain::grant(file);
                        if let Some(writer) = &r.snapshot_writer
                            && (signed.name < writer.first
                                || file.prev.is_some()
                                    && (!grants.contains(&signed)
                                        || record
                                            .value
                                            .snapshot_writer
                                            .as_ref()
                                            .is_none_or(|w| w.first != writer.first)))
                        {
                            return Err(CommitError::Rejected(BrokerError::invalid()));
                        }
                        let figures = chain::appended(parent, name, real);
                        let path_bytes = figures.base_bytes.saturating_add(figures.change_bytes);
                        // A matching restore has room for its old path and new full copy.
                        let spared = match restored {
                            Some(_) => r
                                .counted_bytes()
                                .max(restore_bytes)
                                .saturating_add(ROOM_CHUNK),
                            None => r.counted_bytes(),
                        };
                        if limit.is_some() && path_bytes > spared {
                            if deferred_forget
                                && raised
                                && file.prev.is_some()
                                && r.snapshot_writer.is_some()
                            {
                                r.remember_rejected_change(point);
                                return Ok(Committed::QuotaRejected);
                            }
                            return Err(CommitError::Grew(path_bytes));
                        }
                        if deferred_forget && restored.is_none() {
                            r.note_forget(point, request.forget_epoch, now_ms, file.prev.is_none());
                        }
                        let before = r
                            .snapshot_writer
                            .as_ref()
                            .filter(|w| w.recovered_verified)
                            .and_then(|w| w.recovered)
                            .map(|g| g.name)
                            .filter(|n| !r.abandoned(*n))
                            .max(r.newest);
                        if let Some(writer) = &mut r.snapshot_writer {
                            writer.head = Some(figures);
                            writer.previous = parent;
                            writer.must_full = false;
                            writer.recovered = None;
                            writer.recovered_verified = false;
                            writer.candidates.clear();
                        }
                        r.chain = Some(figures);
                        r.newest = Some(Newest::from(name));
                        // Rule 4: the store counts at the object's size and keeps reserved at most
                        // the room it held beyond it. Without a cap nothing stays reserved.
                        let counted = r.counted_bytes();
                        r.snapshot_bytes = path_bytes;
                        r.reserved_bytes = match limit {
                            Some(_) => request.keep_bytes.min(counted.saturating_sub(path_bytes)),
                            None => 0,
                        };
                        // Abandoned ranges now below `newest` may no longer matter.
                        r.fold_due(now_ms);
                        r.memory_count = request.memory_count;
                        r.namespace_count = request.namespace_count;
                        if let Some(ms) = last_write_ms {
                            r.last_write_ms = Some(ms);
                            r.last_write_client = request
                                .last_write_client
                                .clone()
                                .map(knoggin_core::Sensitive::new);
                        }
                        // The restore's steps, in this same update: `before` marked
                        // before-restore, the restore done, the undo rules.
                        let undid = match restored {
                            Some((id, _)) => r
                                .finish_restore(
                                    id,
                                    Newest::from(name),
                                    before,
                                    request.forget_epoch,
                                    now_ms,
                                    retention_days,
                                )
                                .map_err(|_| CommitError::RestoreChanged)?,
                            None => false,
                        };
                        Committed::Done(undid)
                    };
                    // Last, at every commit: marks that protect nothing go.
                    r.drop_spent_marks(now_ms);
                    Ok(outcome)
                },
                |before, after| {
                    let decided_change = after.newest != before.value.newest
                        || (!before.value.snapshot_path_rejected([name])
                            && after.snapshot_path_rejected([name]));
                    Ok(grant_check
                        .iter()
                        .filter(|_| decided_change)
                        .cloned()
                        .collect())
                },
            )
            .await;
        match (updated, limit) {
            // Raised once and lowered again since by the holder itself: refused.
            (Err(CommitError::Grew(needed)), Some(limit)) if !raised => {
                match raise_counted(&broker, &record.value, me, needed, limit).await {
                    Err(e) if deferred_forget && file.prev.is_some() && e.reason == Some(QUOTA) => {
                    }
                    other => other?,
                }
                raised = true;
            }
            (updated, _) => {
                let (outcome, after) = updated.map_err(commit_failed)?;
                break (outcome, after.value.rebase.is_some());
            }
        }
    };
    let undid = match outcome {
        Committed::QuotaRejected => {
            let mut response = over_quota().into_response();
            response
                .headers_mut()
                .insert(api::COMMIT_REJECTED, HeaderValue::from_static(QUOTA));
            return Ok(response);
        }
        Committed::Done(undid) => {
            if restored.is_some() {
                counted_restore("done");
            }
            undid
        }
        Committed::Dropped(reason) => {
            counted_restore(if reason == "expired" {
                "expired"
            } else {
                "failed"
            });
            tracing::warn!(
                store_id = %record.value.id,
                kind = "restore_dropped",
                reason,
                "a restore was dropped at its commit; the store opens from its newest"
            );
            return Err(restore_changed());
        }
    };
    if undid {
        tracing::info!(
            store_id = %record.value.id,
            snapshot = %name,
            kind = "forget_undone",
            "a restore brought forgotten memories back"
        );
    }
    let mut response = StatusCode::OK.into_response();
    if deferred_forget {
        response.headers_mut().insert(
            api::FORGET_REBASE,
            HeaderValue::from_static(if rebase { "pending" } else { "clear" }),
        );
    }
    Ok(response)
}

/// The size the bucket lists for one snapshot of a store, `None` when it is not there.
async fn listed_size(
    broker: &Broker,
    store: StoreId,
    file: SnapshotFile,
) -> Result<Option<u64>, BrokerError> {
    let object = names::file_key(store, file);
    Ok(broker
        .config
        .storage
        .list(&object)
        .await
        .map_err(storage_failed)?
        .into_iter()
        .find(|o| o.key == object)
        .map(|o| o.size))
}

enum CommitError {
    Deleted,
    NotHolder,
    RestoreChanged,
    /// The object is larger than the store counts.
    Grew(u64),
    Rejected(BrokerError),
    State(StateError),
}

fn commit_failed(e: CommitError) -> BrokerError {
    match e {
        CommitError::Deleted => BrokerError::api(Code::StoreDeleting),
        CommitError::NotHolder => BrokerError::api(Code::NotFound),
        CommitError::RestoreChanged => restore_changed(),
        CommitError::Grew(_) => over_quota(),
        CommitError::Rejected(e) => e,
        CommitError::State(e) => state_failed(e),
    }
}

/// What a commit's record update did.
enum Committed {
    /// The update fenced an uploaded change without committing it.
    QuotaRejected,
    /// Done; `true` when it completed a restore that undid a forget.
    Done(bool),
    /// A restore commit dropped (`expired`, `forgot_meanwhile`): written, and answered
    /// `restore_changed`.
    Dropped(&'static str),
}

/// 409 `conflict`, reason `restore_changed`: the container drops the store unsaved.
fn restore_changed() -> BrokerError {
    BrokerError {
        code: BrokerCode::Api(Code::Conflict),
        reason: Some(RESTORE_CHANGED),
    }
}

impl From<StateError> for CommitError {
    fn from(e: StateError) -> Self {
        Self::State(e)
    }
}

/// Raises a store's counted size to `size`, write first and check after: when the account
/// would then pass its hard line, the raise is taken back and the call refused with
/// `resource_exhausted`, reason `quota`.
async fn raise_counted(
    broker: &Broker,
    record: &StoreRecord,
    me: Holder,
    size: u64,
    limit: u64,
) -> Result<(), BrokerError> {
    let rose = broker
        .change_reserved(record, me, |r| {
            r.reserved_bytes.max(size.saturating_sub(r.snapshot_bytes))
        })
        .await?;
    if broker.used(record.account()).await? > hard_line(limit) {
        broker
            .change_reserved(record, me, |r| r.reserved_bytes.saturating_sub(rose))
            .await?;
        return Err(over_quota());
    }
    Ok(())
}

fn over_quota() -> BrokerError {
    BrokerError {
        code: BrokerCode::Api(Code::ResourceExhausted),
        reason: Some(QUOTA),
    }
}

/// Rule 2: reserves up to `bytes` more for a store its caller holds. Write first, check
/// after: the bytes are added, then the account's usage is read, and what passes the limit
/// is given back. Two containers of one account that ask at the same moment can both come
/// away with less, never with more than the limit.
async fn room(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let request: RoomRequest = body(request_body).await?;
    if request.bytes > MAX_ROOM_BYTES {
        return Err(BrokerError::invalid());
    }
    let account = record.value.account();
    let Some(limit) = broker.limit_of(account) else {
        return Ok(json(&RoomAnswer {
            granted_bytes: request.bytes,
            used_bytes: 0,
            limit_bytes: 0,
        }));
    };
    if request.bytes == 0 {
        return Ok(json(&RoomAnswer {
            granted_bytes: 0,
            used_bytes: broker.used(account).await?,
            limit_bytes: limit,
        }));
    }
    let me = checked.me();
    let bytes = request.bytes;
    broker
        .change_reserved(&record.value, me, |r| {
            r.reserved_bytes.saturating_add(bytes)
        })
        .await?;
    let used = broker.used(account).await?;
    let back = used.saturating_sub(limit).min(bytes);
    if back > 0 {
        broker
            .change_reserved(&record.value, me, |r| r.reserved_bytes.saturating_sub(back))
            .await?;
    }
    Ok(json(&RoomAnswer {
        granted_bytes: bytes - back,
        used_bytes: used - back,
        limit_bytes: limit,
    }))
}

/// Ends the unfinished restore `id` of `record`'s store as failed for `reason`; a restore
/// that has ended or been replaced since is left alone.
async fn fail_restore(
    broker: &Broker,
    record: &StoreRecord,
    id: Uuid,
    reason: &str,
) -> Result<(), BrokerError> {
    let now_ms = (broker.config.clock)();
    let (failed, _) = broker
        .config
        .stores
        .update(record.user_id, record.id, |r| {
            let ours = r.waiting_restore().is_some_and(|(w, _)| w == id);
            if ours {
                r.fail_restore(reason, Some(now_ms));
            }
            Ok::<_, StateError>(ours)
        })
        .await
        .map_err(state_failed)?;
    if failed {
        counted_restore("failed");
        tracing::warn!(
            store_id = %record.id,
            kind = "restore_failed",
            reason,
            "a restore's snapshot could not be used; the store opens from its newest"
        );
    }
    Ok(())
}

/// A container reports that the snapshot a restore handed it cannot be used: the restore
/// ends as failed, and the next open hands out the store's newest. Only the store's holder
/// may.
async fn restore_failed(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    Path(store): Path<String>,
    req: Request,
) -> Result<Response, BrokerError> {
    let (parts, request_body) = req.into_parts();
    let checked = check(&broker, peer, &parts.headers).await?;
    let record = held_store(&broker, &checked, &store).await?;
    let request: RestoreFailedRequest = body(request_body).await?;
    if request.reason.len() > 32 {
        return Err(BrokerError::invalid());
    }
    fail_restore(&broker, &record.value, request.id, &request.reason).await?;
    Ok(StatusCode::OK.into_response())
}

async fn parked(
    State(broker): State<Arc<Broker>>,
    Extension(peer): Extension<PeerAddr>,
    headers: HeaderMap,
) -> Result<Response, BrokerError> {
    let checked = check(&broker, peer, &headers).await?;
    (broker.config.on_parked)(checked.caller).await?;
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod chain_write_tests {
    use super::*;
    use knoggin_state::record::StoreKind;

    #[test]
    fn a_write_gets_file_and_cost_headroom_within_the_read_bound() {
        let tip = SnapshotName::new(33, 1).unwrap();
        let base = SnapshotName::new(1, 1).unwrap();
        let mut record = StoreRecord::new(
            StoreId::default(),
            knoggin_core::UserId::default(),
            StoreKind::Personal,
            "personal".into(),
            0,
        );
        let figures = ChainFigures {
            base: base.into(),
            tip: tip.into(),
            base_bytes: 1 << 30,
            change_bytes: 0,
            change_files: 256,
            generations: 32,
        };
        let writer = SnapshotWriter {
            first: SnapshotName::new(34, 1).unwrap().into(),
            head: Some(figures),
            previous: None,
            must_full: false,
            recovered: None,
            recovered_verified: false,
            candidates: Vec::new(),
            rejected_change: None,
        };
        record.snapshot_writer = Some(writer);
        let change = SnapshotFile {
            name: SnapshotName::new(34, 1).unwrap(),
            prev: Some(tip),
        };
        assert_eq!(write_parent(&record, change, 1, 0), Ok(Some(figures)));
        let limits = [
            ChainFigures {
                generations: 33,
                ..figures
            },
            ChainFigures {
                change_files: 512,
                ..figures
            },
            ChainFigures {
                change_bytes: 1 << 30,
                ..figures
            },
        ];
        for limit in limits {
            record.snapshot_writer.as_mut().unwrap().head = Some(limit);
            assert_eq!(
                write_parent(&record, change, 1, 0),
                Err(named_conflict(REBASE_REQUIRED))
            );
        }
        record.snapshot_writer.as_mut().unwrap().head = Some(figures);
        record.purge_below = Some(SnapshotName::new(33, 2).unwrap().into());
        assert_eq!(
            write_parent(&record, change, 1, 0),
            Err(named_conflict(REBASE_REQUIRED))
        );
    }
}
