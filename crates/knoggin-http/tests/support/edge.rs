// SPDX-License-Identifier: AGPL-3.0-only
//! The edge layer over a real store layer, a local state database on a clock the test
//! moves, the fake model, and requests tagged with the listener they arrive on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use http::{Method, Request, StatusCode};
use knoggin_core::embed::EmbeddingProvider;
use knoggin_core::ops::ModelStatus;
use knoggin_core::snapshot::{SnapshotName, SnapshotObject};
use knoggin_core::testing::FakeProvider;
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::{DataKey, KeyError, KeyProvider, KeyScope, WrappedKey};
use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
use knoggin_http::edge::{Arrival, EdgeConfig, EdgeParts, EdgeState, Rate, edge_layer};
use knoggin_http::error::ApiError;
use knoggin_http::host::{Embedder, HostConfig, LocalBackend, Providers, StoreHost};
use knoggin_http::local::{LocalPlace, LocalSessions, LocalState, ensure_local_user, mode_routes};
use knoggin_http::store_layer;
use knoggin_http::testing::fake_model_state;
use knoggin_state::testing::{TestClock, test_field_keys};
use knoggin_state::{FieldKeys, LocalFileDb, NewStore, NewUser, StateDb, Stores, Users};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{OnceCell, watch};
use tower::ServiceExt;
use uuid::Uuid;

use super::{Resp, WAITS};

/// The fixed listener's port in these tests.
pub const PORT: u16 = 7690;
/// The local web listener's authority in these tests.
pub const WEB: &str = "127.0.0.1:50123";

/// The fixed listener.
pub fn fixed() -> Arrival {
    Arrival::Fixed { port: PORT }
}

/// The local web listener.
pub fn web() -> Arrival {
    Arrival::Web {
        authority: WEB.into(),
    }
}

/// The test key provider, counting every call.
#[derive(Debug)]
pub struct CountingKeys {
    inner: knoggin_crypto::LocalKeyProvider,
    pub calls: AtomicUsize,
    /// The master key of this generation's data keys is gone: they do not unwrap.
    pub gone: Mutex<Option<u64>>,
}

#[async_trait::async_trait]
impl KeyProvider for CountingKeys {
    async fn generate(&self, scope: KeyScope) -> Result<(DataKey, WrappedKey), KeyError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.generate(scope).await
    }

    async fn unwrap(&self, scope: KeyScope, wrapped: &WrappedKey) -> Result<DataKey, KeyError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if *self.gone.lock().unwrap() == Some(scope.generation) {
            return Err(KeyError::UnknownMasterKey {
                kek_id: wrapped.kek_id.clone(),
            });
        }
        self.inner.unwrap(scope, wrapped).await
    }
}

/// The daemon's snapshot place, with a step a test runs once, right after the next listing
/// (as thinning would between a route's listing and its record write), and a refusal the
/// next `close` answers instead of closing (as a save the account has no room for).
pub struct HookedPlace {
    inner: LocalPlace,
    pub after_files: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub after_compact: Mutex<Option<futures_util::future::BoxFuture<'static, ()>>>,
    pub after_listing: Mutex<Option<futures_util::future::BoxFuture<'static, ()>>>,
    pub fail_listing: std::sync::atomic::AtomicBool,
    pub listing_omissions: Mutex<VecDeque<Vec<SnapshotName>>>,
    pub saves: AtomicUsize,
    pub refuse_close: Mutex<Option<ApiError>>,
    /// How many opens to answer `unavailable` before one goes through.
    pub refuse_opens: Mutex<u32>,
    /// A refusal the next `open` answers instead of opening (as a container whose park
    /// failed refuses the save of the close sent before it).
    pub refuse_open: Mutex<Option<ApiError>>,
    /// How many times a restore's end took back a park its close asked for.
    pub ended: AtomicUsize,
    /// While set, every `open` answers this refusal (as a container whose park failed
    /// refuses each save of the close sent before it).
    pub refuse_saves: Mutex<Option<ApiError>>,
}

impl HookedPlace {
    /// The daemon's place over `host` and `backend`, with no hook set.
    fn over(host: &Arc<StoreHost>, backend: &Arc<LocalBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner: LocalPlace {
                host: host.clone(),
                backend: backend.clone(),
            },
            after_files: Mutex::new(None),
            after_compact: Mutex::new(None),
            after_listing: Mutex::new(None),
            fail_listing: std::sync::atomic::AtomicBool::new(false),
            listing_omissions: Mutex::new(VecDeque::new()),
            saves: AtomicUsize::new(0),
            refuse_close: Mutex::new(None),
            refuse_opens: Mutex::new(0),
            refuse_open: Mutex::new(None),
            ended: AtomicUsize::new(0),
            refuse_saves: Mutex::new(None),
        })
    }
}

#[async_trait::async_trait]
impl SnapshotPlace for HookedPlace {
    async fn files(&self, store: StoreId) -> Result<Vec<SnapshotObject>, ApiError> {
        if self.fail_listing.swap(false, Ordering::SeqCst) {
            return Err(ApiError::unavailable(2));
        }
        let mut files = self.inner.files(store).await;
        if let Some(omitted) = self.listing_omissions.lock().unwrap().pop_front()
            && let Ok(files) = &mut files
        {
            files.retain(|o| !omitted.contains(&o.name));
        }
        let hook = self.after_files.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let hook = self.after_listing.lock().unwrap().take();
        if let Some(hook) = hook {
            hook.await;
        }
        files
    }

    async fn unsaved(&self, store: StoreId) -> Result<bool, ApiError> {
        self.inner.unsaved(store).await
    }

    async fn is_open(&self, store: StoreId) -> Result<bool, ApiError> {
        self.inner.is_open(store).await
    }

    async fn call(&self, store: StoreId, verb: StoreVerb) -> Result<(), ApiError> {
        if verb == StoreVerb::Save {
            self.saves.fetch_add(1, Ordering::SeqCst);
        }
        if verb == StoreVerb::Close
            && let Some(e) = self.refuse_close.lock().unwrap().take()
        {
            return Err(e);
        }
        if verb == StoreVerb::Open
            && let Some(e) = self.refuse_open.lock().unwrap().take()
        {
            return Err(e);
        }
        if verb == StoreVerb::Open
            && let Some(e) = self.refuse_saves.lock().unwrap().clone()
        {
            return Err(e);
        }
        if verb == StoreVerb::Open {
            let mut refuse = self.refuse_opens.lock().unwrap();
            if *refuse > 0 {
                *refuse -= 1;
                return Err(ApiError::unavailable(1));
            }
        }
        self.inner.call(store, verb).await
    }

    async fn compact(&self, store: StoreId) -> Result<SnapshotName, ApiError> {
        let name = self.inner.compact(store).await?;
        let hook = self.after_compact.lock().unwrap().take();
        if let Some(hook) = hook {
            hook.await;
        }
        Ok(name)
    }

    async fn restore_ended(&self, store: StoreId) {
        self.ended.fetch_add(1, Ordering::SeqCst);
        self.inner.restore_ended(store).await;
    }
}

/// A daemon's edge in one process.
pub struct EdgeEnv {
    pub clock: TestClock,
    pub db: Arc<dyn StateDb>,
    pub fields: Arc<FieldKeys>,
    /// The key provider of the store backend.
    pub keys: Arc<CountingKeys>,
    pub users: Users,
    pub stores: Stores,
    pub host: Arc<StoreHost>,
    pub backend: Arc<LocalBackend>,
    pub place: Arc<HookedPlace>,
    pub local: Arc<LocalSessions>,
    pub edge: EdgeState,
    pub app: Router,
    pub user: UserId,
    pub personal: StoreId,
    pub dir: TempDir,
    _model: watch::Sender<knoggin_core::ops::ModelState>,
}

impl EdgeEnv {
    /// The daemon's defaults.
    pub async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// With the settings changed by `f`.
    pub async fn with(f: impl FnOnce(&mut EdgeConfig)) -> Self {
        Self::build(f, false, |db| db).await
    }

    /// The daemon's defaults, with the store backend on the test's clock too, so that
    /// moving it moves the snapshot rules.
    pub async fn clocked(f: impl FnOnce(&mut EdgeConfig)) -> Self {
        Self::clocked_over(f, |db| db).await
    }

    /// As in `clocked`, with the edge's database calls passing through `wrap`.
    pub async fn clocked_over(
        f: impl FnOnce(&mut EdgeConfig),
        wrap: impl FnOnce(Arc<dyn StateDb>) -> Arc<dyn StateDb>,
    ) -> Self {
        Self::build(f, true, wrap).await
    }

    async fn build(
        f: impl FnOnce(&mut EdgeConfig),
        backend_on_clock: bool,
        wrap: impl FnOnce(Arc<dyn StateDb>) -> Arc<dyn StateDb>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new();
        let keys = Arc::new(CountingKeys {
            inner: knoggin_crypto::testing::test_provider(),
            calls: AtomicUsize::new(0),
            gone: Mutex::new(None),
        });
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let fields = Arc::new(test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
        let stores = Stores::new(db.clone(), fields.clone());
        let user = ensure_local_user(&users, clock.now()).await.unwrap();
        let personal = users
            .get(user)
            .await
            .unwrap()
            .unwrap()
            .value
            .personal_store_id;
        let backend = Arc::new(LocalBackend::new(
            &dir.path().join("data"),
            keys.clone(),
            stores.clone(),
            7,
            if backend_on_clock {
                clock.clock()
            } else {
                knoggin_state::system_clock()
            },
        ));
        let (model, rx) = watch::channel(fake_model_state(ModelStatus::Ready));
        let providers = Arc::new(OnceCell::new());
        let _ = providers.set(Providers {
            query: Arc::new(FakeProvider::new()),
            document: Arc::new(FakeProvider::new()),
        });
        let config = HostConfig::local(FakeProvider::new().identity().clone());
        let host = StoreHost::new(config, backend.clone(), Embedder::new(rx, providers, WAITS));
        let local = Arc::new(LocalSessions::new(format!("http://{WEB}")));
        let mut config =
            EdgeConfig::local(Some(format!("http://127.0.0.1:{PORT}")), "0.1.0".into());
        f(&mut config);
        let parts = EdgeParts {
            db: wrap(db.clone()),
            field_keys: fields.clone(),
            clock: clock.clock(),
            host: Some(host.clone()),
            local: Some(local.clone()),
        };
        let edge = EdgeState::new(config, parts).await.unwrap();
        let place = HookedPlace::over(&host, &backend);
        edge.set_snapshot_place(place.clone());
        let modes = mode_routes(LocalState {
            edge: edge.clone(),
            host: host.clone(),
            sessions: local.clone(),
            data_dir: dir.path().join("data"),
            key_provider: "key_file",
            version: "0.1.0".into(),
            clock: clock.clock(),
        });
        let app = edge_layer(edge.clone(), store_layer(host.clone()), modes);
        Self {
            clock,
            db,
            fields,
            keys,
            users,
            stores,
            host,
            backend,
            place,
            local,
            edge,
            app,
            user,
            personal,
            dir,
            _model: model,
        }
    }

    /// Another edge over `db` (this one's state database, or a wrapper of it) and a place
    /// of its own over the same stores, as a second router of the same server: it drives
    /// restores of its own.
    pub async fn another_edge(&self, db: Arc<dyn StateDb>) -> (EdgeState, Arc<HookedPlace>) {
        let config = EdgeConfig::local(Some(format!("http://127.0.0.1:{PORT}")), "0.1.0".into());
        let edge = EdgeState::new(
            config,
            EdgeParts {
                db,
                field_keys: self.fields.clone(),
                clock: self.clock.clock(),
                host: Some(self.host.clone()),
                local: Some(self.local.clone()),
            },
        )
        .await
        .unwrap();
        let place = HookedPlace::over(&self.host, &self.backend);
        edge.set_snapshot_place(place.clone());
        (edge, place)
    }

    /// A request on `arrival`, with the `Host` of that listener unless `headers` names one.
    pub async fn call(
        &self,
        arrival: Arrival,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Resp {
        let mut builder = Request::builder().method(method).uri(uri);
        let host = match &arrival {
            Arrival::Web { authority } => authority.clone(),
            Arrival::KeySocket => "localhost".into(),
            _ => format!("127.0.0.1:{PORT}"),
        };
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            builder = builder.header("host", host);
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let mut request = builder.body(body).unwrap();
        request.extensions_mut().insert(arrival);
        self.send(request).await
    }

    /// Sends a prepared request.
    pub async fn send(&self, request: Request<Body>) -> Resp {
        send(&self.app, request).await
    }

    /// A request on the socket.
    pub async fn local(&self, method: Method, uri: &str, body: Option<Value>) -> Resp {
        self.call(Arrival::Socket, method, uri, body, &[]).await
    }

    /// A request with a bearer value on `arrival`.
    pub async fn bearer(
        &self,
        arrival: Arrival,
        token: &str,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> Resp {
        let auth = format!("Bearer {token}");
        self.call(arrival, method, uri, body, &[("authorization", &auth)])
            .await
    }

    /// Makes an API key over the socket; returns the secret and the key's JSON.
    pub async fn key(&self, store: StoreId, permissions: Value, days: u32) -> (String, Value) {
        let r = self
            .local(
                Method::POST,
                &format!("/v1/stores/{store}/keys"),
                Some(
                    json!({ "name": "laptop", "permissions": permissions, "expiresInDays": days }),
                ),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        (
            r.json["secret"].as_str().unwrap().to_owned(),
            r.json["key"].clone(),
        )
    }

    /// Makes an app over the socket.
    pub async fn app(&self, name: &str) -> StoreId {
        let r = self
            .local(Method::POST, "/v1/stores", Some(json!({ "name": name })))
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        r.json["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .map(StoreId::from_uuid)
            .unwrap()
    }

    /// A second user, made directly in the database, with its personal store.
    pub async fn other_user(&self, subject: &str) -> (UserId, StoreId) {
        let store = StoreId::from_uuid(Uuid::now_v7());
        let (u, _) = self
            .users
            .create(
                NewUser {
                    id: UserId::from_uuid(Uuid::now_v7()),
                    issuer: "https://issuer.test".into(),
                    subject: Sensitive::new(subject.into()),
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
        (u.value.id, store)
    }
}

/// A tight bucket per credential, for the rate-limit tests.
pub fn tight(config: &mut EdgeConfig) {
    config.per_credential = Rate {
        per_second: 0.001,
        burst: 2.0,
    };
    config.unauthenticated = Rate {
        per_second: 0.001,
        burst: 3.0,
    };
}

/// Sends `request` through `app`.
pub async fn send(app: &Router, request: Request<Body>) -> Resp {
    use http_body_util::BodyExt;
    let response = app.clone().oneshot(request).await.unwrap();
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
