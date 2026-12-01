// SPDX-License-Identifier: AGPL-3.0-only
//! The local daemon: its start-up in
//! order, locked mode, the listeners, the background tasks and the shut-down; and the
//! process side of `knoggin start`, `stop`, `state use-previous` and `state accept-restore`.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use axum::Router;
use axum::extract::Request;
use knoggin_core::Sensitive;
use knoggin_crypto::source::SourceError;
use knoggin_crypto::{KeyProvider, LocalKeyProvider};
use knoggin_http::edge::listen::{ListenConfig, serve_tcp, serve_unix, serve_unix_open};
use knoggin_http::edge::{
    self, Arrival, AuthMode as EdgeAuth, DiscoveryError, EdgeConfig, EdgeParts, EdgeState,
    OauthConfig, Rate,
};
use knoggin_http::host::{EmbedWaits, Embedder, HostConfig, LocalBackend, StoreHost};
use knoggin_http::local::{self, LocalSessions, LocalState};
use knoggin_http::settings::StoreLimits;
use knoggin_http::{LockReason, store_layer};
use knoggin_state::{
    FieldKeys, LocalFileDb, Meta, StateDb, StateError, Stores, Users, system_clock,
};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::config::{AuthMode, Config, Env, Home, Role};
use crate::keys::{self, Anchor, SourceKind};
use crate::model;

/// How long requests in flight may run on after a stop signal.
const DRAIN: Duration = Duration::from_secs(30);
/// While locked, the key source and the state file are tried again this often.
const LOCKED_RETRY: Duration = Duration::from_secs(60);
/// The erase step runs now and this often.
const ERASE_EVERY: Duration = Duration::from_secs(3600);
/// Store records are flushed, and old `open-*.html` files removed, this often.
const MINUTE: Duration = Duration::from_secs(60);
/// After writing the state anchor, the next write waits this long, so a burst costs one.
const ANCHOR_EVERY: Duration = Duration::from_secs(10);

/// What `run/daemon.lock` holds once the listeners are bound. `address` is the fixed TCP
/// listener's, `null` while it is off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LockInfo {
    pub(crate) pid: i32,
    pub(crate) address: Option<String>,
}

/// Reads the lock file's content; `None` when it is missing or empty.
pub(crate) fn read_lock_info(home: &Home) -> Option<LockInfo> {
    let text = std::fs::read(home.lock()).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Whether a daemon holds the lock now.
pub(crate) fn is_running(home: &Home) -> bool {
    match OpenOptions::new().read(true).open(home.lock()) {
        Ok(f) => matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)),
        Err(_) => false,
    }
}

/// The start-up checks of the settings alone.
pub(crate) fn check_settings(config: &Config, test_mode: bool) -> anyhow::Result<()> {
    if let Some(bind) = config.bind()
        && !bind.ip().is_loopback()
    {
        bail!(
            "server.bind {bind} is not a loopback address: the daemon's listener speaks plain \
             HTTP, and a tunnel needs only loopback"
        );
    }
    let public = config.server.public_url.as_deref();
    if let Some(url) = public {
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| anyhow!("server.public_url {url:?} is not a URL"))?;
        let loopback = crate::bridge::loopback_host(&parsed);
        if test_mode && !loopback {
            bail!("test mode refuses a server.public_url that is not a loopback address");
        }
        let https = parsed.scheme() == "https";
        if !https && !(test_mode && loopback && parsed.scheme() == "http") {
            bail!(
                "server.public_url must be https (plain http only in test mode, on a loopback address)"
            );
        }
    }
    if config.auth.open_sign_up {
        bail!(
            "the daemon refuses auth.open_sign_up: anyone with an account at the provider could read your memories"
        );
    }
    if config.secret("auth.workos_api_key", Role::Local)?.is_some() {
        bail!(
            "the daemon refuses auth.workos_api_key_file: the identity provider's event sync runs on a server's router"
        );
    }
    if config.auth_mode() == AuthMode::Oauth {
        if config.auth.allowed_emails.is_empty() {
            bail!("with auth.mode = \"oauth\" the daemon needs auth.allowed_emails");
        }
        if !config.auth.allowed_email_domains.is_empty() {
            bail!(
                "the daemon refuses auth.allowed_email_domains: a domain would let in everyone who has an address there"
            );
        }
        let Some(public) = public else {
            bail!("with auth.mode = \"oauth\" the daemon needs an https server.public_url");
        };
        if config.bind().is_none() && config.server.key_socket.is_none() {
            bail!(
                "with auth.mode = \"oauth\" the daemon needs server.bind or server.key_socket: the tunnel forwards to it"
            );
        }
        let p = public.trim_end_matches('/');
        let own = [p.to_owned(), format!("{p}/mcp"), format!("{p}/mcp/plugin")];
        if let Some(a) = config
            .auth
            .audiences
            .iter()
            .find(|a| own.contains(&a.trim_end_matches('/').to_owned()))
        {
            bail!(
                "auth.audiences must not name this server's own addresses ({a}): each address already accepts the audiences it should"
            );
        }
        let issuer = config.auth.issuer.as_deref().unwrap_or_default();
        let issuer_ok = reqwest::Url::parse(issuer)
            .is_ok_and(|u| u.scheme() == "https" || (test_mode && u.scheme() == "http"));
        if !issuer_ok {
            bail!("with auth.mode = \"oauth\" the daemon needs an https auth.issuer");
        }
        if config
            .auth
            .web_client_id
            .as_deref()
            .is_none_or(str::is_empty)
        {
            bail!("with auth.mode = \"oauth\" the daemon needs auth.web_client_id");
        }
        if config
            .secret("auth.web_client_secret", Role::Local)?
            .is_none_or(|s| s.expose().is_empty())
        {
            bail!("with auth.mode = \"oauth\" the daemon needs auth.web_client_secret");
        }
    }
    let data = std::path::absolute(&config.local.data_dir)?;
    let key = std::path::absolute(&config.local.master_key_file)?;
    if key.starts_with(&data) {
        bail!(
            "local.master_key_file {} lies inside local.data_dir; keep the key outside the data folder",
            key.display()
        );
    }
    Ok(())
}

/// The start-up rule for an existing key file: this user's own
/// regular file, with no permission bit for group or others.
fn check_key_file(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    };
    let own = rustix::process::geteuid().as_raw();
    if !key_file_is_private(meta.is_file(), meta.uid(), meta.mode(), own) {
        bail!(
            "the key file {} must be a file of this user with no permission for group or \
             others; fix it with `chmod 600` (and `chown` if it belongs to another user)",
            path.display()
        );
    }
    Ok(())
}

fn key_file_is_private(is_file: bool, uid: u32, mode: u32, own: u32) -> bool {
    is_file && uid == own && mode & 0o077 == 0
}

fn make_private_dir(path: &Path) -> anyhow::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    local::check_private_dir(path).map_err(anyhow::Error::from)
}

/// Whether `dir` holds a file whose name passes `keep`, or (with `nested`) a folder that does.
fn has_file(dir: &Path, nested: bool, keep: &dyn Fn(&str) -> bool) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if nested && entry.file_type()?.is_dir() {
            if has_file(&entry.path(), false, keep)? {
                return Ok(true);
            }
        } else if !nested && keep(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn state_files_exist(data: &Path) -> std::io::Result<bool> {
    has_file(&data.join("state"), false, &|n| {
        n.starts_with("state-") && n.ends_with(".kgs")
    })
}

fn snapshots_exist(data: &Path) -> std::io::Result<bool> {
    has_file(&data.join("stores"), true, &|n| n.ends_with(".kgs"))
}

/// An install whose key and state file could be read.
pub(crate) struct Unlocked {
    pub(crate) db: Arc<LocalFileDb>,
    pub(crate) keys: Arc<LocalKeyProvider>,
    pub(crate) fields: Arc<FieldKeys>,
    pub(crate) source: SourceKind,
    /// The state anchor, and the value it held (or was given) at start.
    pub(crate) anchor: Arc<Keeper>,
}

impl std::fmt::Debug for Unlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Unlocked")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// At start-up: the key source and the state file, or the reason the install is locked.
pub(crate) async fn open_install(
    config: &Config,
    home: &Home,
) -> anyhow::Result<Result<Unlocked, LockReason>> {
    let data = config.local.data_dir.clone();
    let (c, h) = (config.clone(), home.clone());
    // The folder scans, `key-source.json` and the key source are file and keychain work:
    // all on the blocking pool (the locked daemon repeats this once a minute).
    let opened = tokio::task::spawn_blocking(move || {
        let data = &c.local.data_dir;
        let (has_state, has_snapshots) = (state_files_exist(data)?, snapshots_exist(data)?);
        let record = keys::read_record(data).unwrap_or_else(|e| {
            tracing::warn!(kind = "key_source_unreadable", error = %format!("{e:#}"), "key-source.json cannot be read");
            None
        });
        let loaded = match record {
        None if !has_state && !has_snapshots => {
            let chosen = keys::first_run(&c, &h)?;
            if let Some(why) = &chosen.fell_back {
                tracing::warn!(kind = "keychain_fallback", reason = %why, "the keychain could not be used; the master key is in a key file instead");
            }
            keys::record_choice(&c.local.data_dir, &chosen)?;
            tracing::warn!(
                kind = "first_run",
                source = chosen.source.kind().as_str(),
                "first run: a master key was made. Losing every copy of the master key loses the data; back it up with `knoggin key export`"
            );
            Ok(Some((chosen.source.kind(), chosen.keys)))
        }
        None => Ok(None),
        Some(r) => match keys::load(&c, &h, &r) {
            Ok(k) => Ok(Some((r.source, k))),
            Err(e) => {
                tracing::warn!(kind = "master_key_unreadable", error = %format!("{e:#}"), "the master key cannot be read");
                Ok(None)
            }
        },
        };
        loaded.map(|l| (has_state, has_snapshots, l))
    })
    .await
    .map_err(|_| anyhow!("internal error"))?;
    let (has_state, has_snapshots, loaded): (bool, bool, Option<_>) =
        opened.map_err(|e: anyhow::Error| e)?;
    // The key is looked at first.
    let Some((source, master)) = loaded else {
        return Ok(Err(LockReason::MasterKeyMissing));
    };
    if !has_state && has_snapshots {
        return Ok(Err(LockReason::StateMissing));
    }
    let provider = Arc::new(LocalKeyProvider::new(master));
    let state_dir = data.join("state");
    let (db, created) = match LocalFileDb::open(&state_dir, provider.as_ref(), system_clock()).await
    {
        Ok(Some(db)) => (db, false),
        // The first run, or an interrupted one.
        Ok(None) => (
            LocalFileDb::create(&state_dir, provider.as_ref(), system_clock()).await?,
            true,
        ),
        Err(StateError::Key(_)) => return Ok(Err(LockReason::MasterKeyMissing)),
        Err(e) => {
            tracing::warn!(kind = "state_unreadable", error = %e, "the newest state file cannot be read");
            return Ok(Err(LockReason::StateUnreadable));
        }
    };
    // The anchor, before anything is written: a state file older than the newest this
    // machine has written would bring back revoked keys and deleted apps.
    let anchor = Anchor::of(source, config, home)
        .ok_or_else(|| anyhow!("this system has no keychain that Knoggin can use"))?;
    let sequence = *db.sequence().borrow();
    let a = anchor.clone();
    let mut seen = tokio::task::spawn_blocking(move || a.read())
        .await
        .map_err(|_| anyhow!("internal error"))?;
    if created && matches!(seen, Ok(None)) {
        // A new state file and no anchor: the first run. An anchor that is there already
        // stays, so a start on an emptied data folder cannot lower it.
        let a = anchor.clone();
        tokio::task::spawn_blocking(move || a.write(sequence))
            .await
            .map_err(|_| anyhow!("internal error"))?
            .context("writing the state anchor")?;
        seen = Ok(Some(sequence));
    }
    let seen = match seen {
        Err(e) => {
            tracing::warn!(kind = "anchor_unreadable", error = %e, "the state anchor cannot be read");
            return Ok(Err(LockReason::MasterKeyMissing));
        }
        Ok(Some(seen)) if sequence >= seen => seen,
        Ok(seen) => {
            tracing::warn!(
                kind = "state_rolled_back",
                state_sequence = sequence,
                anchor = seen.map_or_else(|| "missing".to_owned(), |a| a.to_string()),
                "the state file is older than the newest one this machine has written, or the record of it is missing"
            );
            return Ok(Err(LockReason::StateRolledBack));
        }
    };
    let db = Arc::new(db);
    let meta = Meta::new(db.clone());
    meta.check_schema().await?;
    let fields = Arc::new(meta.field_keys(provider.as_ref()).await?);
    let users = Users::new(db.clone(), fields.clone());
    local::ensure_local_user(&users, now_ms()).await?;
    Ok(Ok(Unlocked {
        db,
        keys: provider,
        fields,
        source,
        anchor: Arc::new(Keeper {
            anchor,
            last: std::sync::Mutex::new(seen),
        }),
    }))
}

/// The state anchor and the value last written to it. Writes run one at a time on the
/// blocking pool, even when the task that started one is gone, and only ever raise it.
pub(crate) struct Keeper {
    anchor: Anchor,
    last: std::sync::Mutex<u64>,
}

impl Keeper {
    /// Writes `sequence` unless the anchor holds it or more already.
    async fn raise(self: &Arc<Self>, sequence: u64) -> Result<(), SourceError> {
        let k = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut last = k.last.lock().unwrap_or_else(PoisonError::into_inner);
            if sequence > *last {
                k.anchor.write(sequence)?;
                *last = sequence;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| {
            Err(SourceError::Io(std::io::Error::other(
                "the write was cut off",
            )))
        })
    }
}

/// Follows the state sequence: writes the newest value, then waits 10 seconds. A failed
/// write is logged and tried again a minute later; it never fails the request that wrote
/// the state.
async fn keep_anchor(keeper: Arc<Keeper>, mut sequence: watch::Receiver<u64>) {
    loop {
        let newest = *sequence.borrow_and_update();
        if let Err(e) = keeper.raise(newest).await {
            tracing::warn!(kind = "anchor_write_failed", error = %e, "the state anchor could not be written; trying again in a minute");
            tokio::time::sleep(MINUTE).await;
            continue;
        }
        tokio::time::sleep(ANCHOR_EVERY).await;
        if sequence.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    (system_clock())()
}

/// Removes what an earlier run left in `run/`.
fn clean_run_dir(run: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(run)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("import-") && entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else if (name.starts_with("open-") && name.ends_with(".html")) || name == "daemon.sock" {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Removes `open-*.html` files older than 60 seconds.
fn remove_old_open_files(run: &Path) {
    let Ok(entries) = std::fs::read_dir(run) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > MINUTE);
        if name.starts_with("open-") && name.ends_with(".html") && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A router that the listeners keep while what it serves changes: locked mode first, the
/// whole API once the install can be read.
#[derive(Clone)]
struct Swap(Arc<RwLock<Router>>);

impl Swap {
    fn router(&self) -> Router {
        let inner = self.0.clone();
        Router::new().fallback_service(tower::service_fn(move |request: Request| {
            let router = inner.read().unwrap_or_else(PoisonError::into_inner).clone();
            router.oneshot(request)
        }))
    }

    fn set(&self, router: Router) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = router;
    }
}

/// The running install behind the API.
struct Live {
    host: Arc<StoreHost>,
    backend: Arc<LocalBackend>,
    anchor: Arc<Keeper>,
    sequence: watch::Receiver<u64>,
    tasks: Vec<JoinHandle<()>>,
    /// Keeps the model state channel open for the daemon's life (see `model::Model`).
    _model_state: watch::Sender<knoggin_core::ops::ModelState>,
}

/// What `go_live` needs besides the install.
struct Wiring {
    config: Config,
    home: Home,
    test_mode: bool,
    ort_dylib: Option<PathBuf>,
    own_url: Option<String>,
    sessions: Arc<LocalSessions>,
}

/// The `auth.*` settings of mode `oauth` for the edge (`None` with sign-in off).
fn oauth_config(config: &Config, role: Role) -> anyhow::Result<Option<OauthConfig>> {
    if config.auth_mode() != AuthMode::Oauth {
        return Ok(None);
    }
    let a = &config.auth;
    Ok(Some(OauthConfig {
        issuer: a.issuer.clone().unwrap_or_default(),
        audiences: a.audiences.clone(),
        provider_name: a.provider_name.clone(),
        web_client_id: a.web_client_id.clone().unwrap_or_default(),
        web_client_secret: config
            .secret("auth.web_client_secret", role)?
            .unwrap_or_else(|| Sensitive::new(String::new())),
        admin_emails: a.admin_emails.clone(),
        admin_subjects: a.admin_subjects.clone(),
        allowed_emails: a.allowed_emails.clone(),
        allowed_email_domains: a.allowed_email_domains.clone(),
        open_sign_up: a.open_sign_up,
        email_claim: a.email_claim.clone(),
        session_max_days: a.session_max_days,
        session_idle_hours: a.session_idle_hours,
    }))
}

pub(crate) fn edge_config(
    config: &Config,
    own_url: Option<String>,
    test_mode: bool,
    role: Role,
) -> anyhow::Result<EdgeConfig> {
    let l = &config.limits;
    let mut e = EdgeConfig::local(own_url, env!("CARGO_PKG_VERSION").to_owned());
    e.auth_mode = match config.auth_mode() {
        AuthMode::None => EdgeAuth::None,
        AuthMode::Oauth => EdgeAuth::Oauth,
    };
    e.public_url.clone_from(&config.server.public_url);
    e.source_url.clone_from(&config.source_url);
    e.retention_days = config.retention.days;
    e.soft_delete_days = config.retention.soft_delete_days;
    e.per_credential = Rate {
        per_second: l.per_credential_rps,
        burst: l.per_credential_burst,
    };
    e.limits = store_limits(config);
    e.key_max_days = l.key_max_days;
    e.test_mode = test_mode;
    e.oauth = oauth_config(config, role)?;
    e.stored_bytes_per_user = config.stored_bytes_per_user();
    e.kept_snapshots_per_store = l.kept_snapshots_per_store;
    e.shared_apps_per_user = l.shared_apps_per_user;
    // Shared apps exist only on a server.
    if role != Role::Local {
        e.stored_bytes_per_shared_app = config.stored_bytes_per_shared_app();
    }
    Ok(e)
}

fn store_limits(config: &Config) -> StoreLimits {
    let l = &config.limits;
    StoreLimits {
        body_bytes: usize::try_from(l.body_bytes).unwrap_or(usize::MAX),
        request_timeout_ms: l.request_timeout_ms,
        store_concurrency: l.store_concurrency as usize,
    }
}

/// Builds the whole API over an unlocked install and starts its tasks.
async fn go_live(w: &Wiring, u: Unlocked) -> anyhow::Result<(Router, Live)> {
    let config = &w.config;
    let model = if w.test_mode {
        model::fake()
    } else {
        let library = model::library_path(w.ort_dylib.as_deref())?;
        model::start(config.model.dir.clone(), config.model.download, library)
    };
    let mut host_config = HostConfig::local(model.identity.clone());
    host_config.limits = store_limits(config);
    host_config.web_url.clone_from(&config.server.public_url);
    host_config.mcp.source_url.clone_from(&config.source_url);
    let db: Arc<dyn StateDb> = u.db.clone();
    let stores = Stores::new(db.clone(), u.fields.clone());
    let keys: Arc<dyn KeyProvider> = u.keys.clone();
    let backend = Arc::new(LocalBackend::new(
        &config.local.data_dir,
        keys.clone(),
        stores,
        config.retention.days,
        system_clock(),
    ));
    backend.set_quota(config.stored_bytes_per_user());
    let embedder = Embedder::new(
        model.state.clone(),
        model.providers.clone(),
        EmbedWaits::default(),
    );
    let host = StoreHost::new(host_config, backend.clone(), embedder);
    let edge = EdgeState::new(
        edge_config(config, w.own_url.clone(), w.test_mode, Role::Local)?,
        EdgeParts {
            db: db.clone(),
            field_keys: u.fields.clone(),
            clock: system_clock(),
            host: Some(host.clone()),
            local: Some(w.sessions.clone()),
        },
    )
    .await?;
    edge.set_snapshot_place(Arc::new(local::LocalPlace {
        host: host.clone(),
        backend: backend.clone(),
    }));
    let mode = local::mode_routes(LocalState {
        edge: edge.clone(),
        host: host.clone(),
        sessions: w.sessions.clone(),
        data_dir: config.local.data_dir.clone(),
        key_provider: u.source.as_str(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        clock: system_clock(),
    });
    let router = edge::edge_layer(edge.clone(), store_layer(host.clone()), mode);

    let mut tasks = Vec::new();
    let sequence = u.db.sequence();
    tasks.push(tokio::spawn(keep_anchor(
        u.anchor.clone(),
        sequence.clone(),
    )));
    // Sign-in: discovery in the background, so that the socket and API keys serve at once.
    // Until it works the sign-in routes and access tokens answer `unavailable`. A provider
    // that cannot be reached is tried again once a minute; a document that names another
    // issuer or a plain-http address is logged with both values, and sign-in stays off.
    if !edge.discovered() {
        let edge = edge.clone();
        tasks.push(tokio::spawn(async move {
            let mut warned = false;
            loop {
                match edge.discover().await {
                    Ok(()) => {
                        tracing::info!(kind = "discovered", "the identity provider answers");
                        return;
                    }
                    Err(DiscoveryError::Unreachable) if !warned => {
                        warned = true;
                        tracing::warn!(
                            kind = "discovery_failed",
                            "the identity provider cannot be reached; sign-in answers unavailable until it can"
                        );
                    }
                    Err(DiscoveryError::Unreachable) => {}
                    Err(e) => {
                        tracing::error!(kind = "discovery_refused", error = %e, "sign-in stays off");
                        return;
                    }
                }
                tokio::time::sleep(MINUTE).await;
            }
        }));
    }
    tasks.extend(model.task);
    let (h, b, d) = (host.clone(), backend.clone(), db.clone());
    let soft = config.retention.soft_delete_days;
    tasks.push(tokio::spawn(async move {
        let mut every = tokio::time::interval(ERASE_EVERY);
        loop {
            every.tick().await;
            match local::erase_step(d.clone(), &h, &b, now_ms(), soft).await {
                Ok(report) => tracing::info!(kind = "erase", report = ?report, "erase step done"),
                Err(e) => {
                    tracing::warn!(kind = "erase_failed", error = %e, "the erase step failed")
                }
            }
            // At start (the first tick is at once) and then with every erase step: purges
            // that fell due, also while the daemon was stopped, and stores nobody opens.
            b.thin_all(now_ms()).await;
        }
    }));
    let (b, run) = (backend.clone(), w.home.run());
    tasks.push(tokio::spawn(async move {
        let mut every = tokio::time::interval(MINUTE);
        loop {
            every.tick().await;
            if let Err(e) = b.flush_records().await {
                tracing::warn!(kind = "flush_failed", error = %e, "the store records could not be written");
            }
            let r = run.clone();
            let _ = tokio::task::spawn_blocking(move || remove_old_open_files(&r)).await;
        }
    }));
    Ok((
        router,
        Live {
            host,
            backend,
            anchor: u.anchor,
            sequence,
            tasks,
            _model_state: model.sender,
        },
    ))
}

fn docs_url(config: &Config) -> String {
    format!(
        "{}/blob/v{}/docs",
        config.source_url,
        env!("CARGO_PKG_VERSION")
    )
}

/// Binds the fixed listener: on `127.0.0.1` the same port on `[::1]` as well.
fn bind_fixed(addr: SocketAddr) -> anyhow::Result<Vec<TcpListener>> {
    let taken = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            anyhow!(
                "port {} is taken by another program; stop it, or set server.bind to another loopback address and port",
                addr.port()
            )
        } else {
            anyhow!("binding {addr} (server.bind): {e}")
        }
    };
    if addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) {
        local::bind_loopback(addr.port()).map_err(taken)
    } else {
        let l = std::net::TcpListener::bind(addr).map_err(taken)?;
        l.set_nonblocking(true)?;
        Ok(vec![TcpListener::from_std(l)?])
    }
}

/// Runs the daemon until a stop signal. Returns the exit code: 0, or 1 when a final
/// snapshot could not be written.
pub(crate) async fn run(config: Config, env: &Env) -> anyhow::Result<u8> {
    let home = env.paths();
    if env.test_mode {
        tracing::warn!(
            kind = "test_mode",
            "test mode is on: the fake embedding model is used"
        );
    }
    // The lock, held for the daemon's life.
    make_private_dir(home.root())?;
    let run_dir = local::prepare_run_dir(home.root())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.lock())
        .with_context(|| format!("opening {}", home.lock().display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("Knoggin is already running"),
        Err(std::fs::TryLockError::Error(e)) => return Err(e).context("taking the daemon lock"),
    }
    lock.set_len(0)?;
    // The settings, the folders and the key file.
    check_settings(&config, env.test_mode)?;
    if home.socket().as_os_str().len() > local::MAX_SOCKET_PATH {
        bail!(
            "the socket path {} is longer than {} bytes; set a shorter KNOGGIN_HOME",
            home.socket().display(),
            local::MAX_SOCKET_PATH
        );
    }
    let data = &config.local.data_dir;
    for dir in [data.clone(), data.join("state"), data.join("stores")] {
        make_private_dir(&dir)?;
    }
    if let Some(dir) = config.local.master_key_file.parent()
        && dir.exists()
    {
        local::check_private_dir(dir)?;
    }
    check_key_file(&config.local.master_key_file)?;
    // What an earlier run left behind.
    clean_run_dir(&run_dir)?;
    // The key source and the state file.
    let opened = open_install(&config, &home).await?;

    // The listeners. The fixed TCP listener only when `server.bind` asks for it.
    let fixed = match config.bind() {
        Some(addr) => bind_fixed(addr)?,
        None => Vec::new(),
    };
    let fixed_addr = fixed.first().map(TcpListener::local_addr).transpose()?;
    if fixed_addr.is_some() {
        tracing::warn!(
            kind = "tcp_listener_on",
            "the TCP listener is on: while Knoggin is stopped, another account on this machine \
             can take the port and receive the keys sent to it. Use `knoggin mcp` where you can."
        );
    }
    let key_socket = match &config.server.key_socket {
        Some(path) => Some(
            local::bind_key_socket(path, home.root())
                .with_context(|| format!("binding server.key_socket {}", path.display()))?,
        ),
        None => None,
    };
    let web = local::bind_loopback(0).context("binding the local web listener")?;
    let web_port = web
        .first()
        .ok_or_else(|| anyhow!("no web listener"))?
        .local_addr()?
        .port();
    // The metrics listener and the signal handlers before anything serves, so that neither
    // can fail once a client has been answered.
    let metrics = match config.metrics_bind() {
        Some(addr) => {
            let handle = metrics_exporter_prometheus::PrometheusBuilder::new()
                .install_recorder()
                .context("installing the metrics recorder")?;
            let l = TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding metrics.bind {addr}"))?;
            Some((addr, l, handle))
        }
        None => None,
    };
    let signals = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate()).context("installing the stop signal handler")?,
            signal(SignalKind::interrupt()).context("installing the stop signal handler")?,
        )
    };
    let label = local::web_label().map_err(|_| anyhow!("no random bytes for the web label"))?;
    let authority = tokio::task::spawn_blocking(move || local::web_authority(&label, web_port))
        .await
        .map_err(|_| anyhow!("internal error"))?;
    let wiring = Wiring {
        own_url: fixed_addr.map(|a| format!("http://{a}")),
        sessions: Arc::new(LocalSessions::new(format!("http://{authority}"))),
        config: config.clone(),
        home: home.clone(),
        test_mode: env.test_mode,
        ort_dylib: env.ort_dylib.clone(),
    };

    let swap = Swap(Arc::new(RwLock::new(Router::new())));
    let live: Arc<tokio::sync::Mutex<Option<Live>>> = Arc::new(tokio::sync::Mutex::new(None));
    let mut retry = None;
    match opened {
        Ok(u) => {
            let (router, l) = go_live(&wiring, u).await?;
            swap.set(router);
            *live.lock().await = Some(l);
        }
        Err(reason) => {
            tracing::warn!(
                kind = "locked",
                reason = reason.as_str(),
                "the install is locked; `knoggin status` says what to do"
            );
            swap.set(local::locked_router(
                reason,
                env!("CARGO_PKG_VERSION").into(),
                docs_url(&config),
            ));
            let (swap, live, wiring) = (swap.clone(), live.clone(), Arc::new(wiring));
            retry = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(LOCKED_RETRY).await;
                    match open_install(&wiring.config, &wiring.home).await {
                        Ok(Ok(u)) => match go_live(&wiring, u).await {
                            Ok((router, l)) => {
                                swap.set(router);
                                *live.lock().await = Some(l);
                                tracing::info!(kind = "unlocked", "the install can be read again");
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(kind = "unlock_failed", error = %format!("{e:#}"), "starting after the lock failed")
                            }
                        },
                        Ok(Err(_)) => {}
                        Err(e) => {
                            tracing::warn!(kind = "unlock_failed", error = %format!("{e:#}"), "the install could not be opened")
                        }
                    }
                }
            }));
        }
    }

    // The socket last: a daemon that cannot take its port must not be found on it. The lock
    // file is complete before anything serves, so `knoggin start` never reads it empty.
    let ready = (|| -> anyhow::Result<_> {
        let socket = local::bind_socket(&run_dir)?;
        let info = LockInfo {
            pid: i32::try_from(std::process::id()).unwrap_or(0),
            address: fixed_addr.map(|a| a.to_string()),
        };
        (&lock).write_all(&serde_json::to_vec(&info)?)?;
        lock.sync_all()?;
        Ok(socket)
    })();
    let socket = match ready {
        Ok(socket) => socket,
        Err(e) => {
            let _ = std::fs::remove_file(home.socket());
            remove_key_socket(&config);
            if let Some(t) = retry {
                t.abort();
            }
            if let Some(l) = live.lock().await.take() {
                for t in &l.tasks {
                    t.abort();
                }
                l.host.shutdown();
            }
            return Err(e);
        }
    };

    let (stop_tx, stop_rx) = watch::channel(false);
    let stopped = move || {
        let mut rx = stop_rx.clone();
        async move {
            let _ = rx.wait_for(|s| *s).await;
        }
    };
    let router = swap.router();
    let mut listeners = Vec::new();
    listeners.push(tokio::spawn(serve_unix(
        socket,
        router.clone(),
        ListenConfig::DEFAULT,
        stopped(),
    )));
    for l in fixed {
        let port = l.local_addr()?.port();
        listeners.push(tokio::spawn(serve_tcp(
            l,
            router.clone(),
            Arrival::Fixed { port },
            ListenConfig::DEFAULT,
            stopped(),
        )));
    }
    if let Some(l) = key_socket {
        listeners.push(tokio::spawn(serve_unix_open(
            l,
            router.clone(),
            Arrival::KeySocket,
            ListenConfig::DEFAULT,
            stopped(),
        )));
    }
    for l in web {
        let arrival = Arrival::Web {
            authority: authority.clone(),
        };
        listeners.push(tokio::spawn(serve_tcp(
            l,
            router.clone(),
            arrival,
            ListenConfig::DEFAULT,
            stopped(),
        )));
    }
    let mut upkeep = None;
    if let Some((addr, l, handle)) = metrics {
        let h = handle.clone();
        upkeep = Some(tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(5));
            loop {
                every.tick().await;
                h.run_upkeep();
            }
        }));
        let arrival = Arrival::Fixed { port: addr.port() };
        listeners.push(tokio::spawn(serve_tcp(
            l,
            edge::metrics_router(handle),
            arrival,
            ListenConfig::DEFAULT,
            stopped(),
        )));
    }
    match fixed_addr {
        Some(a) => tracing::info!(kind = "listening", port = a.port(), "the daemon is ready"),
        None => tracing::info!(kind = "listening", "the daemon is ready"),
    }

    wait_for_stop(signals).await;
    tracing::info!(
        kind = "stopping",
        "stop signal: finishing requests in flight"
    );
    // An event stream never ends by itself: end them first, or the drain waits its full
    // 30 seconds for them.
    if let Some(l) = live.lock().await.as_ref() {
        l.host.end_event_streams();
    }
    let _ = stop_tx.send(true);
    let drain = async {
        for l in &mut listeners {
            let _ = l.await;
        }
    };
    if tokio::time::timeout(DRAIN, drain).await.is_err() {
        tracing::warn!(
            kind = "drain_timeout",
            "requests still in flight after 30 seconds were cut off"
        );
    }
    for l in &listeners {
        l.abort();
    }
    if let Some(t) = retry {
        t.abort();
    }
    if let Some(t) = upkeep {
        t.abort();
    }
    let mut code = 0;
    if let Some(l) = live.lock().await.take() {
        code = shut_down(l).await;
    }
    let _ = std::fs::remove_file(home.socket());
    remove_key_socket(&config);
    drop(lock);
    Ok(code)
}

/// Removes the key-only socket's file at the end of a run, so that a client finds none.
fn remove_key_socket(config: &Config) {
    if let Some(path) = &config.server.key_socket {
        let _ = std::fs::remove_file(path);
    }
}

/// Final snapshots (3 tries in 10 seconds), the host's tasks, the store records, then the
/// state anchor once more.
async fn shut_down(live: Live) -> u8 {
    for t in &live.tasks {
        t.abort();
    }
    let mut code = 0;
    for attempt in 1..=3 {
        let failed = live.host.save_all().await;
        if failed.is_empty() {
            break;
        }
        if attempt == 3 {
            for (store, e) in &failed {
                tracing::error!(kind = "final_snapshot_failed", store = %store, error = e.kind(), "a final snapshot could not be written; changes since the last one are lost");
            }
            code = 1;
        } else {
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    }
    live.host.shutdown();
    if let Err(e) = live.backend.flush_records().await {
        tracing::warn!(kind = "flush_failed", error = %e, "the store records could not be written");
    }
    let newest = *live.sequence.borrow();
    if let Err(e) = live.anchor.raise(newest).await {
        tracing::warn!(kind = "anchor_write_failed", error = %e, "the state anchor could not be written");
    }
    code
}

async fn wait_for_stop(
    (mut term, mut int): (tokio::signal::unix::Signal, tokio::signal::unix::Signal),
) {
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Starts `knoggin daemon` detached: a child in a session of its own, standard input and
/// output on `/dev/null`, standard error appended to the daemon's log file, so that a
/// failure before logging starts and the panic hook's line are kept. Returns the child;
/// the caller waits for `/healthz`.
pub(crate) fn spawn_detached(
    home: &Home,
    config: Option<&Path>,
    log_level: Option<crate::config::LogLevel>,
) -> anyhow::Result<std::process::Child> {
    let log = crate::logging::open_log_file(&home.log_file())
        .with_context(|| format!("opening {}", home.log_file().display()))?;
    let exe = std::env::current_exe().context("finding the knoggin binary")?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(c) = config {
        cmd.arg("--config").arg(c);
    }
    if let Some(level) = log_level.and_then(|l| clap::ValueEnum::to_possible_value(&l)) {
        cmd.arg("--log-level").arg(level.get_name());
    }
    // The bridge's key is for its own requests, never the daemon's.
    cmd.env_remove("KNOGGIN_API_KEY");
    cmd.arg("daemon")
        .arg("--new-session")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    cmd.spawn().context("starting the daemon")
}

/// `knoggin stop`: sends the stop signal to the PID in the lock file and waits up to 60
/// seconds for the lock to be released. `false` when no daemon runs.
pub(crate) async fn stop(home: &Home) -> anyhow::Result<bool> {
    if !is_running(home) {
        return Ok(false);
    }
    let info = read_lock_info(home)
        .ok_or_else(|| anyhow!("the lock file holds no process ID yet; try again"))?;
    let pid = rustix::process::Pid::from_raw(info.pid)
        .ok_or_else(|| anyhow!("the lock file holds a bad process ID"))?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .map_err(|e| anyhow!("could not signal the daemon: {e}"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while is_running(home) {
        if tokio::time::Instant::now() > deadline {
            bail!("the daemon did not stop within 60 seconds");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(true)
}

/// What `knoggin state use-previous` would do.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Previous {
    pub(crate) file: String,
    pub(crate) sequence: u64,
    pub(crate) written_at: String,
    pub(crate) stores: usize,
    pub(crate) keys: usize,
    /// Store folders that the previous file has no record of.
    pub(crate) unrecorded_stores: Vec<String>,
}

/// Reads the previous state file, for the question before `use_previous`.
pub(crate) async fn previous(config: &Config, home: &Home) -> anyhow::Result<Option<Previous>> {
    let record = keys::read_record(&config.local.data_dir)?
        .ok_or_else(|| anyhow!("no master key is recorded; nothing to fall back to"))?;
    let (c, h) = (config.clone(), home.clone());
    let master = tokio::task::spawn_blocking(move || keys::load(&c, &h, &record))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let provider = LocalKeyProvider::new(master);
    let state_dir = config.local.data_dir.join("state");
    let Some(s) = knoggin_state::local::state_file_summary(&state_dir, &provider, 1).await? else {
        return Ok(None);
    };
    let known: Vec<String> = s.store_ids.iter().map(ToString::to_string).collect();
    let mut unrecorded = Vec::new();
    if let Ok(entries) = std::fs::read_dir(config.local.data_dir.join("stores")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !known.contains(&name) {
                unrecorded.push(name);
            }
        }
    }
    unrecorded.sort();
    Ok(Some(Previous {
        file: s.path.display().to_string(),
        sequence: s.sequence,
        written_at: knoggin_core::Timestamp::from_millis(i64::try_from(s.created_ms).unwrap_or(0))
            .to_string(),
        stores: s.store_ids.len(),
        keys: s.key_count,
        unrecorded_stores: unrecorded,
    }))
}

/// Renames the newest state file to `<name>.bad`, with the daemon stopped, and moves the
/// anchor down to the previous file's sequence.
pub(crate) async fn use_previous(
    config: &Config,
    home: &Home,
    previous: &Previous,
) -> anyhow::Result<Option<PathBuf>> {
    let h = home.clone();
    let _lock = tokio::task::spawn_blocking(move || keys::hold_daemon_lock(&h))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let anchor = recorded_anchor(config, home)?;
    let bad = knoggin_state::local::set_aside_newest(&config.local.data_dir.join("state")).await?;
    if bad.is_some() {
        let sequence = previous.sequence;
        tokio::task::spawn_blocking(move || anchor.write(sequence))
            .await
            .map_err(|_| anyhow!("internal error"))?
            .context("writing the state anchor")?;
    }
    Ok(bad)
}

/// The anchor of the recorded key source.
fn recorded_anchor(config: &Config, home: &Home) -> anyhow::Result<Anchor> {
    let record = keys::read_record(&config.local.data_dir)?.ok_or_else(|| {
        anyhow!(
            "no master key is recorded in {}",
            config.local.data_dir.display()
        )
    })?;
    Anchor::of(record.source, config, home)
        .ok_or_else(|| anyhow!("this system has no keychain that Knoggin can use"))
}

/// What `knoggin state accept-restore` shows, and the anchor it writes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Restore {
    pub(crate) written_at: String,
    pub(crate) sequence: u64,
    /// The newest sequence this machine has seen; `None` when its record is missing.
    pub(crate) anchor: Option<u64>,
    #[serde(skip)]
    at: Anchor,
}

impl Restore {
    /// Whether the daemon would lock: the state file is older than the anchor, or the
    /// anchor is missing.
    pub(crate) fn rolled_back(&self) -> bool {
        self.anchor.is_none_or(|a| self.sequence < a)
    }

    /// Accepts the state file: the anchor becomes its sequence.
    pub(crate) async fn accept(self) -> anyhow::Result<()> {
        let (at, sequence) = (self.at, self.sequence);
        tokio::task::spawn_blocking(move || at.write(sequence))
            .await
            .map_err(|_| anyhow!("internal error"))?
            .context("writing the state anchor")
    }
}

/// The newest state file and the anchor, for `knoggin state accept-restore`. The caller
/// holds the daemon lock.
pub(crate) async fn restore(config: &Config, home: &Home) -> anyhow::Result<Restore> {
    let record = keys::read_record(&config.local.data_dir)?
        .ok_or_else(|| anyhow!("no master key is recorded; there is no state to accept"))?;
    let (c, h, r) = (config.clone(), home.clone(), record.clone());
    let master = tokio::task::spawn_blocking(move || keys::load(&c, &h, &r))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let provider = LocalKeyProvider::new(master);
    let state_dir = config.local.data_dir.join("state");
    let s = knoggin_state::local::state_file_summary(&state_dir, &provider, 0)
        .await
        .context("reading the newest state file")?
        .ok_or_else(|| anyhow!("there is no state file in {}", state_dir.display()))?;
    let at = Anchor::of(record.source, config, home)
        .ok_or_else(|| anyhow!("this system has no keychain that Knoggin can use"))?;
    let a = at.clone();
    let anchor = tokio::task::spawn_blocking(move || a.read())
        .await
        .map_err(|_| anyhow!("internal error"))?
        .context("reading the state anchor")?;
    Ok(Restore {
        written_at: knoggin_core::Timestamp::from_millis(i64::try_from(s.created_ms).unwrap_or(0))
            .to_string(),
        sequence: s.sequence,
        anchor,
        at,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{Flags, Role};

    #[test]
    fn old_open_pages_go_once_a_minute_and_every_one_goes_at_start() {
        let run = tempfile::tempdir().unwrap();
        let file = |name: &str, age: u64| {
            let path = run.path().join(name);
            let f = std::fs::File::create(&path).unwrap();
            let then = std::time::SystemTime::now() - Duration::from_secs(age);
            f.set_modified(then).unwrap();
            path
        };
        let (old, new, other) = (
            file("open-aaaa.html", 61),
            file("open-bbbb.html", 5),
            file("notes.html", 600),
        );
        remove_old_open_files(run.path());
        assert!(!old.exists() && new.exists() && other.exists());
        std::fs::create_dir(run.path().join("import-1")).unwrap();
        file("daemon.sock", 0);
        clean_run_dir(run.path()).unwrap();
        assert!(!new.exists() && other.exists());
        assert!(!run.path().join("import-1").exists() && !run.path().join("daemon.sock").exists());
    }

    fn config(vars: &[(&str, &str)]) -> Config {
        let mut all: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        all.insert("HOME".into(), "/nonexistent-home".into());
        all.insert("KNOGGIN_HOME".into(), "/nonexistent-home/k".into());
        let env = Env::from_vars(all, "/".into()).unwrap();
        Config::load(&env, Role::Local, None, &Flags::default()).unwrap()
    }

    #[test]
    fn a_key_file_of_another_user_or_with_group_or_other_bits_is_refused() {
        assert!(key_file_is_private(true, 501, 0o100600, 501));
        assert!(key_file_is_private(true, 501, 0o100400, 501));
        assert!(!key_file_is_private(true, 0, 0o100600, 501));
        assert!(!key_file_is_private(false, 501, 0o040700, 501));
        for mode in [0o100640, 0o100604, 0o100610, 0o100601] {
            assert!(!key_file_is_private(true, 501, mode, 501), "{mode:o}");
        }
    }

    #[test]
    fn check_settings_refuses_unsafe_settings() {
        assert!(check_settings(&config(&[]), false).is_ok());
        for mode in ["none", "oauth"] {
            let c = config(&[
                ("KNOGGIN_SERVER__BIND", "0.0.0.0:7690"),
                ("KNOGGIN_AUTH__MODE", mode),
            ]);
            assert!(
                check_settings(&c, false)
                    .unwrap_err()
                    .to_string()
                    .contains("loopback"),
                "{mode}"
            );
        }
        let oauth = [
            ("KNOGGIN_AUTH__MODE", "oauth"),
            ("KNOGGIN_SERVER__PUBLIC_URL", "https://t.example"),
            ("KNOGGIN_SERVER__BIND", "127.0.0.1:7690"),
        ];
        assert!(
            check_settings(&config(&oauth), false)
                .unwrap_err()
                .to_string()
                .contains("allowed_emails")
        );
        let mut with = oauth.to_vec();
        with.push(("KNOGGIN_AUTH__ALLOWED_EMAILS", "me@example.com"));
        // The provider's settings, one at a time.
        for missing in [
            "auth.issuer",
            "auth.web_client_id",
            "auth.web_client_secret",
        ] {
            assert!(
                check_settings(&config(&with), false)
                    .unwrap_err()
                    .to_string()
                    .contains(missing),
                "{missing}"
            );
            with.push(match missing {
                "auth.issuer" => ("KNOGGIN_AUTH__ISSUER", "https://idp.example"),
                "auth.web_client_id" => ("KNOGGIN_AUTH__WEB_CLIENT_ID", "web"),
                _ => ("KNOGGIN_AUTH__WEB_CLIENT_SECRET", "s"),
            });
        }
        assert!(check_settings(&config(&with), false).is_ok());
        // An extra audience that names one of the daemon's own addresses.
        for own in [
            "https://t.example",
            "https://t.example/mcp/",
            "https://t.example/mcp/plugin",
        ] {
            let mut audiences = with.clone();
            audiences.push(("KNOGGIN_AUTH__AUDIENCES", own));
            let e = check_settings(&config(&audiences), false)
                .unwrap_err()
                .to_string();
            assert!(e.contains("auth.audiences must not name"), "{own}: {e}");
        }
        let mut extra = with.clone();
        extra.push(("KNOGGIN_AUTH__AUDIENCES", "urn:extra"));
        assert!(check_settings(&config(&extra), false).is_ok());
        let mut http_issuer = with.clone();
        http_issuer.push(("KNOGGIN_AUTH__ISSUER", "http://127.0.0.1:9"));
        assert!(check_settings(&config(&http_issuer), false).is_err());
        with.push(("KNOGGIN_AUTH__ALLOWED_EMAIL_DOMAINS", "example.com"));
        assert!(check_settings(&config(&with), false).is_err());
        let http = [("KNOGGIN_SERVER__PUBLIC_URL", "http://127.0.0.1:7690")];
        assert!(check_settings(&config(&http), false).is_err());
        assert!(check_settings(&config(&http), true).is_ok());
        // Test mode with a public address that is not loopback refuses to start.
        let public = [("KNOGGIN_SERVER__PUBLIC_URL", "https://memory.example.com")];
        assert!(check_settings(&config(&public), false).is_ok());
        assert!(check_settings(&config(&public), true).is_err());
        let inside = [(
            "KNOGGIN_LOCAL__MASTER_KEY_FILE",
            "/nonexistent-home/k/data/master.key",
        )];
        assert!(
            check_settings(&config(&inside), false)
                .unwrap_err()
                .to_string()
                .contains("inside")
        );
    }

    #[test]
    fn oauth_without_a_listener_is_refused() {
        let full = [
            ("KNOGGIN_AUTH__MODE", "oauth"),
            ("KNOGGIN_SERVER__PUBLIC_URL", "https://t.example"),
            ("KNOGGIN_AUTH__ALLOWED_EMAILS", "me@example.com"),
            ("KNOGGIN_AUTH__ISSUER", "https://idp.example"),
            ("KNOGGIN_AUTH__WEB_CLIENT_ID", "web"),
            ("KNOGGIN_AUTH__WEB_CLIENT_SECRET", "s"),
        ];
        let e = check_settings(&config(&full), false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "with auth.mode = \"oauth\" the daemon needs server.bind or server.key_socket: the tunnel forwards to it"
        );
        for listener in [
            ("KNOGGIN_SERVER__BIND", "127.0.0.1:7690"),
            ("KNOGGIN_SERVER__KEY_SOCKET", "/var/lib/knoggin/me/key.sock"),
        ] {
            let mut with = full.to_vec();
            with.push(listener);
            assert!(
                check_settings(&config(&with), false).is_ok(),
                "{listener:?}"
            );
        }
        // Sign-in off needs neither.
        assert!(check_settings(&config(&[]), false).is_ok());
        assert_eq!(config(&[]).bind(), None);
    }
}
