// SPDX-License-Identifier: AGPL-3.0-only
//! An in-process rig for the container and the broker: a state database in memory,
//! `MemoryStorage` as the bucket, the broker on a pinned TLS listener on loopback (with a
//! stand-in for the router's "Mark gone" on `parked`), and containers that run the real
//! `serve` role on loopback ports. The test plays the router's part on the link.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::{BodyExt, Empty};
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::{DataKey, KeyError, KeyProvider, KeyScope, WrappedKey};
use knoggin_http::ctx::{CredentialKind, CredentialRef, Permissions, RequestContext};
use knoggin_server::broker::{AskPark, BrokerConfig, OnParked, PeerLimits, broker_router};
use knoggin_server::container::{
    ServeConfig, ServeEnd, ServeModel, ServeTimings, StartChecks, serve_on,
};
use knoggin_server::launcher::{BuildInfo, ContainerEnv, LogLevel};
use knoggin_server::link::api::{
    ClaimLimits, ClaimRequest, ClaimSettings, HelloAnswer, ParkRequest, StatusAnswer, paths,
};
use knoggin_server::link::{
    CertPin, ForwardClient, InternalSecret, LaunchSecret, Nonce, Peer, Peers, RouterClient,
    ServerIdentity, fetch_unpinned, forwarding_client, new_internal_cert, router_client, serve_tls,
    server_config, write_container_call, write_router_call,
};
use knoggin_server::storage::{MemoryStorage, ObjectStorage, names};
use knoggin_state::record::{ContainerState, Holder, Lease, LeaseState, ParkReason, Slot};
use knoggin_state::testing::TestClock;
use knoggin_state::{
    Cond, Containers, Item, Leases, LocalFileDb, NewStore, NewUser, StateDb, StateError, Stores,
    Users, Write,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// How the rig's broker is set up.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The broker uses the shipped mixed-mode rules.
    pub mixed: bool,
    /// Links point at the blob route.
    pub one_host: bool,
    /// Load a master key set that can unwrap old files and wraps with a new key.
    pub rotated_keys: bool,
    /// `limits.upload_bytes_per_hour`.
    pub upload_bytes_per_hour: u64,
    /// `limits.download_bytes_per_hour`.
    pub download_bytes_per_hour: u64,
    /// `containers.memory_mib` in bytes, for the broker's size bound.
    pub memory_limit_bytes: u64,
    /// `limits.stored_bytes_per_user`.
    pub stored_bytes_per_user: Option<u64>,
    /// `limits.stored_bytes_per_shared_app`.
    pub stored_bytes_per_shared_app: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mixed: false,
            one_host: true,
            rotated_keys: false,
            upload_bytes_per_hour: u64::MAX,
            download_bytes_per_hour: u64::MAX,
            memory_limit_bytes: 1 << 30,
            stored_bytes_per_user: None,
            stored_bytes_per_shared_app: None,
        }
    }
}

type IndexReadHook = Arc<Mutex<Option<(StoreId, BoxFuture<'static, ()>)>>>;

struct WithIndexHook {
    db: LocalFileDb,
    after_read: IndexReadHook,
}

impl std::fmt::Debug for WithIndexHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithIndexHook").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl StateDb for WithIndexHook {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        let found = self.db.get(pk, sk).await?;
        let action = {
            let mut hook = self.after_read.lock().unwrap();
            if hook
                .as_ref()
                .is_some_and(|(id, _)| pk == format!("store#{id}") && sk == "-")
            {
                hook.take()
            } else {
                None
            }
        };
        if let Some((_, action)) = action {
            action.await;
        }
        Ok(found)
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
        self.db.write(writes).await
    }
}

/// The router's side.
pub struct Rig {
    pub clock: TestClock,
    pub db: Arc<dyn StateDb>,
    pub users: Users,
    pub stores: Stores,
    pub leases: Leases,
    pub keys: Arc<dyn KeyProvider>,
    pub storage: Arc<MemoryStorage>,
    pub secret: Arc<InternalSecret>,
    pub router_pin: CertPin,
    pub router_addr: SocketAddr,
    pub router_url: String,
    /// The path of every broker call, in order.
    pub broker_calls: Arc<Mutex<Vec<String>>>,
    /// The containers that reported `parked`.
    pub parked: Arc<Mutex<Vec<Uuid>>>,
    /// Every park the broker asked for, in order.
    pub asked: Arc<Mutex<Vec<(Slot, ParkReason)>>>,
    /// While set, the key provider answers that the key service cannot be reached.
    pub keys_down: Arc<std::sync::atomic::AtomicBool>,
    /// While above zero, each commit is answered 503 and counts it down.
    pub lose_full_copy_reply: Arc<std::sync::atomic::AtomicBool>,
    pub fail_commits: Arc<std::sync::atomic::AtomicUsize>,
    /// Refuse the next commit after its upload, as an account over quota would.
    pub quota_commit: Arc<std::sync::atomic::AtomicBool>,
    before_commit: Arc<Mutex<Option<BoxFuture<'static, ()>>>>,
    after_commit: Arc<Mutex<Option<BoxFuture<'static, ()>>>>,
    /// Serve the previous standalone-snapshot open wire instead of the broker's open.
    pub standalone_open: Arc<std::sync::atomic::AtomicBool>,
    /// The body of every commit that reached the broker, in order.
    pub commits: Arc<Mutex<Vec<serde_json::Value>>>,
    /// When set, the next download of that store through the blob route first makes the
    /// store's record name that holder, as if another container opened the store between
    /// the caller's open and its download.
    pub holder_before_download: Arc<Mutex<Option<(StoreId, Holder)>>>,
    /// One pooled client to the broker, as a container has.
    client: RouterClient<Body>,
    _stop: oneshot::Sender<()>,
}

/// The test key provider, which can be told the key service is down.
#[derive(Debug)]
struct DownKeys {
    inner: knoggin_crypto::LocalKeyProvider,
    down: Arc<std::sync::atomic::AtomicBool>,
}

impl DownKeys {
    fn up(&self) -> Result<(), KeyError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(KeyError::Unavailable("down".into()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl KeyProvider for DownKeys {
    async fn generate(&self, scope: KeyScope) -> Result<(DataKey, WrappedKey), KeyError> {
        self.up()?;
        self.inner.generate(scope).await
    }

    async fn unwrap(&self, scope: KeyScope, wrapped: &WrappedKey) -> Result<DataKey, KeyError> {
        self.up()?;
        self.inner.unwrap(scope, wrapped).await
    }
}

/// One user with a personal store.
#[derive(Debug, Clone, Copy)]
pub struct Account {
    pub user: UserId,
    pub store: StoreId,
}

impl Account {
    /// The user's own slot.
    pub fn slot(&self) -> Slot {
        Slot::User(self.user)
    }
}

impl Rig {
    pub async fn start(options: Options) -> Self {
        Self::start_with_index_hook(options, Arc::default()).await
    }

    pub async fn start_with_index_hook(options: Options, after_read: IndexReadHook) -> Self {
        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(WithIndexHook {
            db: LocalFileDb::in_memory(clock.clock()),
            after_read,
        });
        let fields = Arc::new(knoggin_state::testing::test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
        let stores = Stores::new(db.clone(), fields);
        let leases = Leases::new(db.clone());
        let keys_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut key_set = knoggin_crypto::testing::test_key_set();
        if options.rotated_keys {
            key_set.rotate().unwrap();
        }
        let keys: Arc<dyn KeyProvider> = Arc::new(DownKeys {
            inner: knoggin_crypto::LocalKeyProvider::new(key_set),
            down: keys_down.clone(),
        });
        let storage = Arc::new(MemoryStorage::start(clock.clock()).await.unwrap());
        let secret = Arc::new(InternalSecret::from_bytes([7u8; 32]));
        let (cert, key) =
            new_internal_cert(knoggin_core::Timestamp::from_millis(clock.now())).unwrap();
        let identity = ServerIdentity::from_pem(&cert, &key).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router_addr = listener.local_addr().unwrap();
        let router_url = format!("https://127.0.0.1:{}", router_addr.port());
        let parked = Arc::new(Mutex::new(Vec::new()));
        let on_parked: OnParked = {
            let leases = leases.clone();
            let parked = parked.clone();
            let clock = clock.clone();
            Arc::new(move |caller| {
                let leases = leases.clone();
                let parked = parked.clone();
                let now = clock.now();
                Box::pin(async move {
                    // The records the router's "Mark gone" writes, cut down to the lease.
                    let lease = leases.get(caller.slot).await.unwrap().unwrap();
                    let mut value = lease.value.clone();
                    value.set_state(LeaseState::Parked, now);
                    leases.put(caller.slot, &value, lease.cond()).await.unwrap();
                    parked.lock().unwrap().push(caller.container_id);
                    Ok(())
                })
            })
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let ask_park: AskPark = {
            let leases = leases.clone();
            let asked = asked.clone();
            let clock = clock.clone();
            Arc::new(move |slot, reason| {
                let leases = leases.clone();
                let asked = asked.clone();
                let now = clock.now();
                Box::pin(async move {
                    // The router records the request on the lease (and sends `park`,
                    // which the test does itself where it matters).
                    if let Some(lease) = leases.get(slot).await.unwrap() {
                        let mut value = lease.value.clone();
                        if value.request_park(reason, now) {
                            let _ = leases.put(slot, &value, lease.cond()).await;
                        }
                    }
                    asked.lock().unwrap().push((slot, reason));
                })
            })
        };
        let peers = PeerLimits::new(clock.clock());
        let config = BrokerConfig {
            maintenance: if options.mixed {
                Default::default()
            } else {
                knoggin_server::testing::hosted_maintenance()
            },
            secret: secret.clone(),
            leases: leases.clone(),
            meta: knoggin_state::Meta::new(db.clone()),
            stores: stores.clone(),
            keys: keys.clone(),
            storage: Arc::new(storage.without_delete()),
            clock: clock.clock(),
            link_ttl: Duration::from_secs(300),
            memory_limit_bytes: options.memory_limit_bytes,
            upload_bytes_per_hour: options.upload_bytes_per_hour,
            download_bytes_per_hour: options.download_bytes_per_hour,
            retention_days: 7,
            stored_bytes_per_user: options.stored_bytes_per_user,
            stored_bytes_per_shared_app: options.stored_bytes_per_shared_app,
            one_host: options.one_host,
            peers: peers.clone(),
            on_parked,
            ask_park,
        };
        let broker_calls = Arc::new(Mutex::new(Vec::new()));
        let seen = broker_calls.clone();
        let fail_commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let failing = fail_commits.clone();
        let lose_full_copy_reply = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let losing = lose_full_copy_reply.clone();
        let quota_commit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let quota = quota_commit.clone();
        let before_commit: Arc<Mutex<Option<BoxFuture<'static, ()>>>> = Arc::default();
        let commit_hook = before_commit.clone();
        let after_commit: Arc<Mutex<Option<BoxFuture<'static, ()>>>> = Arc::default();
        let answer_hook = after_commit.clone();
        let standalone_open = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let standalone = standalone_open.clone();
        let bucket = storage.clone();
        let commits = Arc::new(Mutex::new(Vec::new()));
        let committed = commits.clone();
        let holder_before_download = Arc::new(Mutex::new(None::<(StoreId, Holder)>));
        let moving = holder_before_download.clone();
        let records = stores.clone();
        let router = broker_router(config)
            .unwrap()
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| {
                    let path = req.uri().path().to_owned();
                    seen.lock().unwrap().push(path.clone());
                    let fail = path.ends_with("/commit")
                        && failing
                            .try_update(
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                                |n| n.checked_sub(1),
                            )
                            .is_ok();
                    let committed = committed.clone();
                    let hook = path.ends_with("/commit").then(|| commit_hook.lock().unwrap().take()).flatten();
                    let answer_hook = path.ends_with("/commit").then(|| answer_hook.lock().unwrap().take()).flatten();
                    let lost = path.ends_with("/full-copy")
                        && losing.swap(false, std::sync::atomic::Ordering::SeqCst);
                    let over_quota = path.ends_with("/commit") && quota.swap(false, std::sync::atomic::Ordering::SeqCst);
                    let moved = (req.method() == Method::GET
                        && path.starts_with(knoggin_server::broker::api::paths::BLOB_PREFIX))
                    .then(|| moving.lock().unwrap().take())
                    .flatten();
                    let records = records.clone();
                    let previous_open = standalone.load(std::sync::atomic::Ordering::SeqCst)
                        && path.ends_with("/open");
                    let bucket = bucket.clone();
                    async move {
                        if previous_open {
                            let uuid = path.trim_end_matches("/open").rsplit('/').next().unwrap().parse().unwrap();
                            let store = StoreId::from_uuid(uuid);
                            return standalone_open_answer(&records, &bucket, store, req.into_body()).await;
                        }
                        if let Some((store, holder)) = moved {
                            let user = records.get(store).await.unwrap().unwrap().value.user_id;
                            records
                                .update(user, store, |r| {
                                    r.holder = Some(holder);
                                    Ok::<_, knoggin_state::StateError>(())
                                })
                                .await
                                .unwrap();
                        }
                        if fail {
                            return axum::response::IntoResponse::into_response(
                                StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                        if over_quota {
                            use axum::response::IntoResponse;
                            return (StatusCode::INSUFFICIENT_STORAGE, axum::Json(serde_json::json!({
                                "error": {"code": "resource_exhausted", "reason": "quota", "message": "Storage full"}
                            }))).into_response();
                        }
                        if lost {
                            use axum::response::IntoResponse;
                            let written = next.run(req).await;
                            assert_eq!(written.status(), StatusCode::OK);
                            let failed = futures_util::stream::once(async {
                                Err::<bytes::Bytes, _>(std::io::Error::other("reply lost"))
                            });
                            return (StatusCode::OK, Body::from_stream(failed)).into_response();
                        }
                        if !path.ends_with("/commit") {
                            return next.run(req).await;
                        }
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                        if let Ok(v) = serde_json::from_slice(&bytes) {
                            committed.lock().unwrap().push(v);
                        }
                        if let Some(hook) = hook {
                            hook.await;
                        }
                        let response = next.run(Request::from_parts(parts, Body::from(bytes))).await;
                        if let Some(hook) = answer_hook {
                            hook.await;
                        }
                        response
                    }
                },
            ));
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(serve_tls(
            listener,
            server_config(&identity).unwrap(),
            router,
            move |peer| peers.admit(peer),
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            clock,
            db,
            users,
            stores,
            leases,
            keys,
            storage,
            secret,
            router_pin: identity.pin(),
            router_addr,
            router_url,
            broker_calls,
            parked,
            asked,
            keys_down,
            lose_full_copy_reply,
            fail_commits,
            quota_commit,
            before_commit,
            after_commit,
            standalone_open,
            commits,
            holder_before_download,
            client: router_client(identity.pin(), None).unwrap(),
            _stop: stop,
        }
    }

    /// Holds the next commit on the wire before sending it to the real broker.
    pub fn pause_next_commit(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::pause_commit(&self.before_commit)
    }

    /// Holds the next real commit answer before the container can act on it.
    pub fn pause_next_commit_answer(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        Self::pause_commit(&self.after_commit)
    }

    fn pause_commit(
        hook: &Mutex<Option<BoxFuture<'static, ()>>>,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, reached) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *hook.lock().unwrap() = Some(Box::pin(async move {
            let _ = arrived.send(());
            let _ = resume.await;
        }));
        (reached, release)
    }

    /// A new user with a personal store.
    pub async fn account(&self) -> Account {
        let user = UserId::from_uuid(Uuid::now_v7());
        let store = StoreId::from_uuid(Uuid::now_v7());
        self.users
            .create(
                NewUser {
                    id: user,
                    issuer: "https://issuer.test".into(),
                    subject: Sensitive::new(user.to_string()),
                    email: None,
                    email_verified: false,
                    name: None,
                },
                NewStore {
                    id: store,
                    name: Sensitive::new("Personal".into()),
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        Account { user, store }
    }

    /// Another store (an app) of the user.
    pub async fn app(&self, user: UserId, name: &str) -> StoreId {
        let store = StoreId::from_uuid(Uuid::now_v7());
        self.stores
            .create_app(
                user,
                NewStore {
                    id: store,
                    name: Sensitive::new(name.into()),
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        store
    }

    /// The generation a claim at the rig's time gets.
    pub fn generation(&self) -> u64 {
        u64::try_from(self.clock.now() / 1000).unwrap()
    }

    /// Writes a warm lease of `slot` naming `c`, including the charge for an app slot.
    pub async fn lease(&self, slot: Slot, c: &Container, generation: u64) {
        let old = self.leases.get(slot).await.unwrap();
        let mut lease = old.as_ref().map(|l| l.value.clone()).unwrap_or_default();
        lease.generation = generation;
        lease.container_id = Some(c.id);
        lease.address = Some(c.addr.to_string());
        lease.cert_sha256 = c.pin.map(|p| p.to_hex());
        lease.set_state(LeaseState::Warm, self.clock.now());
        let cond = old.map_or(Cond::Absent, |l| l.cond());
        if let Slot::Store(store) = slot {
            let now = self.clock.now();
            let owner = self.stores.get(store).await.unwrap().unwrap().value.user_id;
            let mut record = knoggin_state::record::Container::starting(
                c.id,
                "0.1.0".into(),
                String::new(),
                now,
                i64::MAX,
            );
            record.state = ContainerState::Claimed;
            record.slot = Some(slot);
            record.charged_to = Some(owner);
            record.claimed_ms = Some(now);
            record.address.clone_from(&lease.address);
            record.cert_sha256.clone_from(&lease.cert_sha256);
            let mut writes = Leases::writes(slot, &lease, cond).unwrap();
            writes.push(Containers::write(&record, Cond::Any).unwrap());
            self.db.write(writes).await.unwrap();
        } else {
            self.leases.put(slot, &lease, cond).await.unwrap();
        }
    }

    /// The lease of `slot`.
    pub async fn lease_of(&self, slot: Slot) -> Lease {
        self.leases.get(slot).await.unwrap().unwrap().value
    }

    /// Marks a store isolated or shared through the state layer.
    pub async fn set_slot_flags(&self, store: StoreId, isolated: bool, shared: bool) {
        let record = self.stores.get(store).await.unwrap().unwrap();
        self.stores
            .update(record.value.user_id, store, |r| {
                r.isolated = isolated;
                r.shared = shared;
                Ok::<_, knoggin_state::StateError>(())
            })
            .await
            .unwrap();
    }

    /// Starts a container role on a loopback port and passes `hello` with it.
    pub async fn container(&self, timings: ServeTimings) -> Container {
        self.limited_container(timings, None).await
    }

    /// [`Rig::container`] with this cgroup memory limit.
    pub async fn limited_container(
        &self,
        timings: ServeTimings,
        memory_max: Option<u64>,
    ) -> Container {
        let mut c = self
            .unchecked_container(timings, StartChecks::default(), memory_max)
            .await;
        let nonce = Nonce::random().unwrap();
        let (answer, cert) = c.hello(&nonce).await;
        let answer = answer.expect("hello");
        assert_eq!(answer.container_id, c.id);
        assert!(c.launch.check_proof(&nonce, &cert, &answer.proof));
        let pin = CertPin::of(&cert);
        c.pin = Some(pin);
        let std::net::SocketAddr::V4(v4) = c.addr else {
            unreachable!()
        };
        c.peers.set(c.id, Peer { address: v4, pin });
        c
    }

    /// Starts a container role on a loopback port with these start checks and cgroup
    /// memory limit, without `hello`.
    pub async fn unchecked_container(
        &self,
        timings: ServeTimings,
        checks: StartChecks,
        memory_max: Option<u64>,
    ) -> Container {
        let id = Uuid::now_v7();
        let launch = self.secret.launch_secret(id);
        let env = ContainerEnv {
            container_id: id,
            launch_secret: launch.clone(),
            router_url: self.router_url.clone(),
            router_cert_sha256: self.router_pin,
            log_level: LogLevel::Info,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_on(
            listener,
            ServeConfig {
                env,
                build: BuildInfo::new("0.1.0"),
                test_mode: true,
                local_address: None,
                model: ServeModel::fake(),
                timings,
                checks,
                memory_max,
            },
            async {
                let _ = stopped.await;
            },
        ));
        let peers = Arc::new(Peers::default());
        Container {
            id,
            addr,
            launch,
            pin: None,
            peers: peers.clone(),
            client: forwarding_client(peers).unwrap(),
            task: Some(task),
            stop: Some(stop),
        }
    }

    /// The rig's pooled client to the broker (a clone shares its connections).
    pub fn broker_client(&self) -> RouterClient<Body> {
        self.client.clone()
    }

    /// A broker call with `id`'s identity (naming `slot`), raw.
    pub async fn broker_call(
        &self,
        id: Uuid,
        slot: Slot,
        method: Method,
        path: &str,
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let launch = self.secret.launch_secret(id);
        let mut req = http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.router_url))
            .body(body.into())
            .unwrap();
        write_container_call(req.headers_mut(), &launch, slot, id);
        let answer = self.broker_client().request(req).await.unwrap();
        let status = answer.status();
        let headers = answer.headers().clone();
        let bytes = answer.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes)
    }
}

/// The previous wire accepted only `after`, and could select only standalone files at
/// or above the recorded newest. The successful fixture is its empty-store answer.
async fn standalone_open_answer(
    records: &Stores,
    bucket: &MemoryStorage,
    store: StoreId,
    body: Body,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use knoggin_core::snapshot::SnapshotName;
    use knoggin_server::broker::api::NameParts;

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct StandaloneOpenRequest {
        #[serde(default)]
        after: Option<NameParts>,
    }

    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let Ok(request) = serde_json::from_slice::<StandaloneOpenRequest>(if bytes.is_empty() {
        b"{}"
    } else {
        &bytes
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": {"code": "invalid_argument", "message": "The broker refused the call"}
            })),
        )
            .into_response();
    };
    let floor = records
        .get(store)
        .await
        .unwrap()
        .unwrap()
        .value
        .newest
        .and_then(|n| n.name());
    let prefix = names::snapshot_prefix(store);
    let listed = bucket.list(&prefix).await.unwrap();
    let after = request.after.map(|a| SnapshotName::try_from(a).unwrap());
    assert!(
        !listed
            .iter()
            .filter_map(|o| o.key.strip_prefix(&prefix))
            .filter_map(|key| key.strip_suffix(".kgs"))
            .filter_map(|key| key.parse::<SnapshotName>().ok())
            .any(|n| floor.is_none_or(|f| n >= f) && after.is_none_or(|a| n < a)),
        "the fixture only serves a store with no eligible standalone copy"
    );
    if floor.is_some() || after.is_some() {
        return (StatusCode::LOCKED, axum::Json(serde_json::json!({
            "error": {"code": "store_locked", "reason": "snapshot_unreadable", "message": "The broker refused the call"}
        }))).into_response();
    }
    axum::Json(serde_json::json!({
        "generation": 1, "nextSequence": 1, "dataKey": DataKey::from_bytes([1; 32]).to_base64url().as_str(),
        "wrappedKey": "", "kekId": "test", "readKey": null, "snapshot": null, "forgetEpoch": 0
    })).into_response()
}

/// One running container role, seen from the router.
pub struct Container {
    pub id: Uuid,
    pub addr: SocketAddr,
    pub launch: LaunchSecret,
    pub pin: Option<CertPin>,
    pub peers: Arc<Peers>,
    pub client: ForwardClient<Body>,
    task: Option<JoinHandle<ServeEnd>>,
    stop: Option<oneshot::Sender<()>>,
}

/// The default claim settings with these few changed.
pub fn settings(idle_seconds: u64, memory_limit_bytes: u64) -> ClaimSettings {
    ClaimSettings {
        idle_seconds,
        memory_limit_bytes,
        public_url: "https://knoggin.test".into(),
        source_url: "https://source.test".into(),
        limits: ClaimLimits {
            body_bytes: 10 * 1024 * 1024,
            request_timeout_ms: 30_000,
            store_concurrency: 64,
        },
    }
}

impl Container {
    /// `hello` with `nonce` on a connection of its own: the answer (if 200) and the
    /// certificate of that connection.
    pub async fn hello(&self, nonce: &Nonce) -> (Option<HelloAnswer>, Vec<u8>) {
        let (_, answer, cert) = self.hello_reply(nonce).await;
        (answer, cert)
    }

    /// [`Container::hello`] with the answer's status.
    pub async fn hello_reply(&self, nonce: &Nonce) -> (StatusCode, Option<HelloAnswer>, Vec<u8>) {
        let req = http::Request::get(format!("{}?nonce={}", paths::HELLO, nonce.to_hex()))
            .header(http::header::HOST, self.id.to_string())
            .header("knoggin-protocol", "2")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let reply = fetch_unpinned(self.addr, &self.id.to_string(), req)
            .await
            .unwrap();
        let answer =
            (reply.status == StatusCode::OK).then(|| serde_json::from_slice(&reply.body).unwrap());
        (reply.status, answer, reply.cert_der)
    }

    /// A call to one of the container's routes with the router token (or `token`).
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: impl Into<Body>,
        token: Option<&knoggin_server::link::Token>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut req = http::Request::builder()
            .method(method)
            .uri(format!("https://{}:{}{path}", self.id, self.addr.port()))
            .body(body.into())
            .unwrap();
        let router = self.launch.router_token();
        write_router_call(req.headers_mut(), token.unwrap_or(&router));
        self.send(req).await
    }

    pub async fn send(&self, req: http::Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
        let answer = self.client.request(req).await.unwrap();
        let status = answer.status();
        let headers = answer.headers().clone();
        let bytes = answer
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();
        (status, headers, bytes)
    }

    pub async fn claim(&self, slot: Slot, generation: u64, settings: ClaimSettings) -> StatusCode {
        let body = serde_json::to_vec(&ClaimRequest {
            slot,
            generation,
            settings,
        })
        .unwrap();
        self.call(Method::POST, paths::CLAIM, body, None).await.0
    }

    pub async fn park(&self, reason: ParkReason) -> StatusCode {
        let body = serde_json::to_vec(&ParkRequest { reason }).unwrap();
        self.call(Method::POST, paths::PARK, body, None).await.0
    }

    pub async fn status(&self) -> StatusAnswer {
        let (status, _, body) = self
            .call(Method::GET, paths::STATUS, Body::empty(), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&body).unwrap()
    }

    /// A forwarded store request as `user` for `store`, with read and write.
    pub fn request(
        &self,
        user: UserId,
        store: StoreId,
        method: Method,
        path: &str,
        body: impl Into<Body>,
    ) -> http::Request<Body> {
        let mut req = http::Request::builder()
            .method(method)
            .uri(format!("https://{}:{}{path}", self.id, self.addr.port()))
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(body.into())
            .unwrap();
        let ctx = RequestContext {
            request_id: Uuid::now_v7(),
            user_id: user,
            store_id: store,
            permissions: Permissions::READ_WRITE,
            credential: CredentialRef {
                kind: CredentialKind::ApiKey,
                id: Some(Uuid::now_v7()),
            },
            default_namespace: None,
            client: None,
            create_namespace: false,
        };
        write_router_call(req.headers_mut(), &self.launch.router_token());
        ctx.write_internal_headers(req.headers_mut()).unwrap();
        req
    }

    /// Forwards a store request and reads the whole answer.
    pub async fn forward(
        &self,
        user: UserId,
        store: StoreId,
        method: Method,
        path: &str,
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        self.send(self.request(user, store, method, path, body))
            .await
    }

    /// Saves one memory; the status.
    pub async fn save(&self, a: Account, summary: &str) -> StatusCode {
        let body = serde_json::json!({ "summary": summary }).to_string();
        self.forward(a.user, a.store, Method::POST, "/v1/memories", body)
            .await
            .0
    }

    /// Sends the stop signal.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// Waits for the role to return, at most `limit`.
    pub async fn end(&mut self, limit: Duration) -> ServeEnd {
        let task = self.task.take().expect("still running");
        tokio::time::timeout(limit, task)
            .await
            .expect("the role ended")
            .unwrap()
    }

    /// Whether the role has returned.
    pub fn ended(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

/// Waits up to `limit` for `check` to hold, looking every 20 ms. The store host cannot
/// run under paused time, so these tests wait in real time with short limits.
pub async fn eventually<F, Fut>(limit: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Short park waits for tests.
pub fn quick() -> ServeTimings {
    ServeTimings {
        drain: Duration::from_millis(500),
        park_retry: Duration::from_millis(300),
        ..ServeTimings::default()
    }
}

/// The snapshot objects of a store, in order.
pub fn snapshots(rig: &Rig, store: StoreId) -> Vec<String> {
    let prefix = knoggin_server::storage::names::snapshot_prefix(store);
    rig.storage
        .keys()
        .into_iter()
        .filter(|k| k.starts_with(&prefix))
        .collect()
}
