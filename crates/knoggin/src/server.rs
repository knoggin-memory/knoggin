// SPDX-License-Identifier: AGPL-3.0-only
//! The server roles' wiring: builds the
//! settings, the state database, the key provider, the bucket and the launcher from the
//! config, and runs `knoggin router`, `serve`, `lifecycle` and `launcher`. Every setting a
//! role needs is checked before it connects to anything, so a refusal is quick and says
//! which setting to set. The admin commands use the same builders (`cli`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use knoggin_core::Timestamp;
use knoggin_crypto::source::{FileRule, read_key_file};
use knoggin_crypto::{KeyProvider, LocalKeyProvider, MasterKeySet};
use knoggin_http::edge;
use knoggin_server::admin::{AdminError, ItemKey, cannot_write, finish_key_set, replace_key_set};
use knoggin_server::kms::KmsKeyProvider;
use knoggin_server::launcher::kubernetes::{ApiServer, DryRunError};
use knoggin_server::launcher::{
    BuildInfo, ContainerEnv, DockerLauncher, EcsLauncher, KubernetesLauncher, Launcher,
};
use knoggin_server::link::{InternalSecret, ServerIdentity};
use knoggin_server::router::{
    Backends, Listeners, RouterStart, forward::Timing, pods_router_url, reserve, run_router,
};
use knoggin_server::settings::{
    Cidr, ContainerSettings, EcsSettings, InternalSettings, LauncherServiceSettings,
    ProviderEventsSettings, RateSetting, RetentionSettings, RolloutSettings, RouterLimits,
    RouterSettings, SecretText, StorageSettings,
};
use knoggin_server::storage::{ObjectStorage, S3Storage};
use knoggin_state::{Clock, DynamoDb, Meta, PostgresDb, StateDb, system_clock};
use tokio::sync::watch;

use crate::config::{Backend, Config, Env, KeyProviderKind, LauncherKind, LogLevel, Role};

/// How long a server role keeps trying its database and the launcher at start.
const START_TRIES: Duration = Duration::from_secs(60);

/// Where the master key lives, checked before anything connects.
pub(crate) enum Keys {
    /// `keys.provider = "key_file"`: the key set file.
    File(PathBuf),
    /// `keys.provider = "kms"`: the KMS key ARN.
    Kms(String),
}

impl Keys {
    /// The admin status's name of the provider.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::File(_) => "key_file",
            Self::Kms(_) => "kms",
        }
    }
}

/// `keys.*`: the provider a server role uses.
pub(crate) fn keys_setting(config: &Config) -> anyhow::Result<Keys> {
    match config.keys.provider {
        None => bail!("keys.provider is required on a server: key_file (one host) or kms (AWS)"),
        Some(KeyProviderKind::Kms) => config
            .keys
            .kms_key_id
            .clone()
            .filter(|id| !id.is_empty())
            .map(Keys::Kms)
            .ok_or_else(|| anyhow!("keys.provider = \"kms\" needs keys.kms_key_id")),
        Some(KeyProviderKind::KeyFile) => config
            .keys
            .master_key_file
            .clone()
            .map(Keys::File)
            .ok_or_else(|| anyhow!("keys.provider = \"key_file\" needs keys.master_key_file")),
    }
}

/// The master key provider: the key set file (a server role reads a file that others
/// cannot write), or the KMS key through the AWS default chain.
pub(crate) async fn key_provider(keys: &Keys) -> anyhow::Result<Arc<dyn KeyProvider>> {
    match keys {
        Keys::File(path) => {
            let set = read_key_file(path, FileRule::NotWritableByOthers)
                .with_context(|| format!("keys.master_key_file {}", path.display()))?;
            Ok(Arc::new(LocalKeyProvider::new(set)))
        }
        Keys::Kms(id) => Ok(Arc::new(KmsKeyProvider::new(&aws_config().await, id))),
    }
}

/// The shared AWS config of DynamoDB, KMS and ECS: the default chain's region and
/// credentials (the task role on AWS). Knoggin has no endpoint setting for these three; a
/// test points a child process at its stand-in with `AWS_ENDPOINT_URL`.
async fn aws_config() -> knoggin_server::aws::SdkConfig {
    knoggin_server::aws::sdk_config(None, None).await
}

/// What `state.*` names, checked before anything connects.
pub(crate) enum StateSetting {
    /// One host: the URL and the state key set, with the file it was read from.
    Postgres {
        url: knoggin_core::Sensitive<String>,
        doc_keys: MasterKeySet,
        doc_key_file: PathBuf,
        initialize: bool,
    },
    /// AWS: the table.
    Dynamodb { table: String, initialize: bool },
}

impl StateSetting {
    /// The admin status's name of the backend.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Postgres { .. } => "postgres",
            Self::Dynamodb { .. } => "dynamodb",
        }
    }

    pub(crate) fn initialized_only(&self) -> bool {
        match self {
            Self::Postgres { initialize, .. } | Self::Dynamodb { initialize, .. } => !initialize,
        }
    }
}

/// `state.*` for a server role: Postgres with its URL and the state key file, or DynamoDB
/// with its table.
pub(crate) fn state_setting(config: &Config, role: Role) -> anyhow::Result<StateSetting> {
    match config.state.backend {
        None => {
            bail!("state.backend is required on a server: postgres (one host) or dynamodb (AWS)")
        }
        Some(Backend::Dynamodb) => {
            return config
                .state
                .dynamodb_table
                .clone()
                .filter(|t| !t.is_empty())
                .map(|table| StateSetting::Dynamodb {
                    table,
                    initialize: config.state.dynamodb_initialize.unwrap_or(true),
                })
                .ok_or_else(|| anyhow!("state.backend = \"dynamodb\" needs state.dynamodb_table"));
        }
        Some(Backend::LocalFile) => bail!(
            "state.backend = \"local_file\" is the local daemon's; a server uses postgres or dynamodb"
        ),
        Some(Backend::Postgres) => {}
    }
    let url = config.secret("state.postgres_url", role)?.ok_or_else(|| {
        anyhow!(
            "state.backend = \"postgres\" needs state.postgres_url (or state.postgres_url_file)"
        )
    })?;
    let path =
        config.state.postgres_doc_key_file.clone().ok_or_else(|| {
            anyhow!("state.backend = \"postgres\" needs state.postgres_doc_key_file")
        })?;
    let doc_keys = read_key_file(&path, FileRule::NotWritableByOthers)
        .with_context(|| format!("state.postgres_doc_key_file {}", path.display()))?;
    Ok(StateSetting::Postgres {
        url,
        doc_keys,
        doc_key_file: path,
        initialize: config.state.postgres_migrate.unwrap_or(true),
    })
}

/// The state database, and on Postgres the backend itself for the lifecycle task's
/// housekeeping.
pub(crate) struct State {
    pub(crate) db: Arc<dyn StateDb>,
    pub(crate) postgres: Option<Arc<PostgresDb>>,
}

/// What every role says when the schema record does not open: the state key is not the one
/// that sealed the database.
const STATE_KEY_WRONG: &str = "the state database does not open with the current state key; \
     if a key rotation was interrupted, run \"knoggin admin rotate-master-key\" again";

/// What every role says when the field key record still holds the key before.
const ROTATION_UNFINISHED: &str =
    "a key rotation did not finish: run \"knoggin admin rotate-master-key\" again";

/// Connects, trying Postgres for up to 60 seconds. A default router migrates Postgres or
/// initializes an empty DynamoDB table. Default roles keep the permissive startup probe for
/// a database that has never started. Initialized-only callers validate the existing
/// metadata before doing their work, after the early retire-before clear check for admin.
pub(crate) async fn connect_state(
    s: &StateSetting,
    clock: Clock,
    router: bool,
    keys: Option<&dyn KeyProvider>,
) -> anyhow::Result<State> {
    let initialize = router && !s.initialized_only();
    let state = match s {
        StateSetting::Postgres { url, doc_keys, .. } => {
            connect_postgres(url, doc_keys, clock, initialize).await?
        }
        StateSetting::Dynamodb { table, .. } => {
            let keys = keys.ok_or_else(|| {
                anyhow!("state.backend = \"dynamodb\" needs keys.provider and its key")
            })?;
            let conf = aws_sdk_dynamodb::config::Builder::from(&aws_config().await);
            // Kept as the error it is, so that `retire-before clear` can tell a table no
            // router has opened yet.
            let db = DynamoDb::open(conf, table.clone(), clock, keys, initialize)
                .await
                .map_err(|e| anyhow::Error::new(e).context("the state database"))?;
            State {
                db: Arc::new(db),
                postgres: None,
            }
        }
    };
    if s.initialized_only() {
        return Ok(state);
    }
    match Meta::new(state.db.clone()).schema_opens().await {
        Err(knoggin_state::StateError::Corrupt(_)) => Err(anyhow!(STATE_KEY_WRONG)),
        Err(knoggin_state::StateError::RotationUnfinished) => Err(anyhow!(ROTATION_UNFINISHED)),
        Ok(()) => Ok(state),
        Err(e) => {
            tracing::warn!(
                kind = "state",
                error = %e,
                "the schema record could not be read at start"
            );
            Ok(state)
        }
    }
}

/// The key that seals the state database's items, as `admin rotate-master-key` replaces it.
pub(crate) fn item_key(s: &StateSetting, clock: Clock) -> Box<dyn ItemKey> {
    match s {
        StateSetting::Postgres {
            url, doc_key_file, ..
        } => Box::new(PostgresItemKey {
            url: url.clone(),
            file: doc_key_file.clone(),
            clock,
        }),
        StateSetting::Dynamodb { table, .. } => Box::new(DynamoItemKey {
            table: table.clone(),
            clock,
        }),
    }
}

/// One host: the state key set file. A rotation adds a new current key to it, and at the
/// end keeps only that one where the file can be written.
struct PostgresItemKey {
    url: knoggin_core::Sensitive<String>,
    file: PathBuf,
    clock: Clock,
}

impl PostgresItemKey {
    fn read(&self) -> Result<MasterKeySet, AdminError> {
        read_key_file(&self.file, FileRule::NotWritableByOthers).map_err(|e| {
            AdminError::Keys(format!(
                "state.postgres_doc_key_file {}: {e}",
                self.file.display()
            ))
        })
    }
}

#[async_trait]
impl ItemKey for PostgresItemKey {
    async fn open(
        &self,
        _: &dyn KeyProvider,
        reseal: bool,
    ) -> Result<Arc<dyn StateDb>, AdminError> {
        let (url, keys, clock) = (self.url.expose(), self.read()?, self.clock.clone());
        Ok(Arc::new(if reseal {
            PostgresDb::connect_resealing(url, &keys, clock).await?
        } else {
            PostgresDb::connect(url, &keys, clock).await?
        }))
    }

    async fn replace(&self, _: &dyn KeyProvider) -> Result<(), AdminError> {
        let mut keys = self.read()?;
        keys.rotate().map_err(|e| AdminError::Keys(e.to_string()))?;
        replace_key_set(&self.file, &keys).map_err(|e| cannot_write(&self.file, &e))
    }

    async fn finish(&self, _: &dyn KeyProvider) -> Result<Vec<String>, AdminError> {
        Ok(finish_key_set(&self.file, self.read()?))
    }

    fn in_file(&self) -> bool {
        true
    }
}

/// AWS: the state key record in the table, with the previous key beside it while a
/// rotation runs.
struct DynamoItemKey {
    table: String,
    clock: Clock,
}

impl DynamoItemKey {
    async fn resealing(&self, keys: &dyn KeyProvider) -> Result<DynamoDb, AdminError> {
        let conf = aws_sdk_dynamodb::config::Builder::from(&aws_config().await);
        Ok(DynamoDb::open_resealing(conf, self.table.clone(), self.clock.clone(), keys).await?)
    }
}

#[async_trait]
impl ItemKey for DynamoItemKey {
    async fn open(
        &self,
        keys: &dyn KeyProvider,
        reseal: bool,
    ) -> Result<Arc<dyn StateDb>, AdminError> {
        if reseal {
            return Ok(Arc::new(self.resealing(keys).await?));
        }
        let conf = aws_sdk_dynamodb::config::Builder::from(&aws_config().await);
        let db = DynamoDb::open(conf, self.table.clone(), self.clock.clone(), keys, false).await?;
        Ok(Arc::new(db))
    }

    async fn replace(&self, keys: &dyn KeyProvider) -> Result<(), AdminError> {
        Ok(self.resealing(keys).await?.replace_state_key(keys).await?)
    }

    async fn finish(&self, keys: &dyn KeyProvider) -> Result<Vec<String>, AdminError> {
        self.resealing(keys)
            .await?
            .drop_previous_state_key()
            .await?;
        Ok(Vec::new())
    }

    fn in_file(&self) -> bool {
        false
    }
}

async fn connect_postgres(
    url: &knoggin_core::Sensitive<String>,
    doc_keys: &MasterKeySet,
    clock: Clock,
    migrate: bool,
) -> anyhow::Result<State> {
    let deadline = tokio::time::Instant::now() + START_TRIES;
    let db = loop {
        match PostgresDb::connect(url.expose(), doc_keys, clock.clone()).await {
            Ok(db) => break db,
            Err(knoggin_state::StateError::Unavailable(_))
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => return Err(anyhow!("the state database: {e}")),
        }
    };
    if migrate {
        db.migrate()
            .await
            .map_err(|e| anyhow!("migrating the state database: {e}"))?;
    }
    let db = Arc::new(db);
    Ok(State {
        db: db.clone(),
        postgres: Some(db),
    })
}

/// `storage.*`: the bucket must be named.
pub(crate) fn storage_settings(config: &Config) -> anyhow::Result<StorageSettings> {
    let s = &config.storage;
    Ok(StorageSettings {
        bucket: s
            .bucket
            .clone()
            .ok_or_else(|| anyhow!("storage.bucket is required on a server"))?,
        region: s.region.clone(),
        endpoint_url: s.endpoint_url.clone(),
        force_path_style: s.force_path_style,
        credentials_file: s.credentials_file.clone(),
        link_ttl_seconds: s.link_ttl_seconds,
        router_may_delete: s.router_may_delete,
    })
}

pub(crate) async fn storage(settings: &StorageSettings) -> Arc<dyn ObjectStorage> {
    Arc::new(S3Storage::connect(settings).await)
}

fn retention(config: &Config) -> RetentionSettings {
    RetentionSettings {
        days: config.retention.days,
        soft_delete_days: config.retention.soft_delete_days,
    }
}

fn cidr(name: &str, text: &str) -> anyhow::Result<Cidr> {
    text.parse()
        .map_err(|_| anyhow!("{name}: {text:?} is not an address range like 10.0.0.0/8"))
}

fn log_level(level: LogLevel) -> knoggin_server::launcher::LogLevel {
    use knoggin_server::launcher::LogLevel as L;
    match level {
        LogLevel::Error => L::Error,
        LogLevel::Warn => L::Warn,
        LogLevel::Info => L::Info,
        LogLevel::Debug => L::Debug,
        LogLevel::Trace => L::Trace,
    }
}

fn containers(config: &Config) -> anyhow::Result<ContainerSettings> {
    let c = &config.containers;
    Ok(ContainerSettings {
        user_net_cidr: cidr("containers.user_net_cidr", &c.user_net_cidr)?,
        memory_mib: c.memory_mib,
        pool_target: c.pool_target,
        max: c.max,
        idle_seconds: c.idle_seconds,
        max_lifetime_hours: c.max_lifetime_hours,
        claim_wait_ms: c.claim_wait_ms,
        max_per_user: c.max_per_user,
        start_seconds: c.start_seconds,
    })
}

/// The router's settings from the config, with its secrets read.
pub(crate) fn router_settings(config: &Config) -> anyhow::Result<RouterSettings> {
    let role = Role::Router;
    let need = |key: &str| -> anyhow::Result<knoggin_core::Sensitive<String>> {
        config
            .secret(key, role)?
            .ok_or_else(|| anyhow!("{key} is required (set {key}_file)"))
    };
    let secret = InternalSecret::from_base64(need("internal.secret")?.expose().trim())
        .map_err(|_| anyhow!("internal.secret must be 32 bytes in standard base64"))?;
    let internal = InternalSettings {
        bind: parse_addr("internal.bind", &config.internal.bind)?,
        router_url: config.internal.router_url.clone(),
        secret,
        cert: need("internal.cert")?.expose().clone(),
        key: SecretText::new(need("internal.key")?.expose()),
    };
    let l = &config.limits;
    Ok(RouterSettings {
        trusted_proxies: config
            .server
            .trusted_proxies
            .iter()
            .map(|t| cidr("server.trusted_proxies", t))
            .collect::<anyhow::Result<_>>()?,
        image_digest: config.server.image_digest.clone(),
        limits: RouterLimits {
            per_address: RateSetting {
                rps: l.per_address_rps,
                burst: l.per_address_burst,
            },
            per_user: RateSetting {
                rps: l.per_user_rps,
                burst: l.per_user_burst,
            },
            upload_bytes_per_hour: l.upload_bytes_per_hour,
            download_bytes_per_hour: l.download_bytes_per_hour,
            stored_bytes_per_user: config.stored_bytes_per_user(),
            stored_bytes_per_shared_app: config.stored_bytes_per_shared_app(),
        },
        storage: storage_settings(config)?,
        retention: retention(config),
        containers: containers(config)?,
        internal,
        rollout: RolloutSettings {
            allow_downgrade: config.rollout.allow_downgrade,
        },
        log_level: log_level(config.log.level),
        provider_events: provider_events(config)?,
    })
}

/// `auth.workos_api_key` (read once, here) and `auth.workos_api_url`.
fn provider_events(config: &Config) -> anyhow::Result<Option<ProviderEventsSettings>> {
    let Some(key) = config.secret("auth.workos_api_key", Role::Router)? else {
        return Ok(None);
    };
    if key.expose().trim().is_empty() {
        bail!(
            "auth.workos_api_key_file is empty (on the one-host stack, set KNOGGIN_WORKOS_API_KEY_FILE in .env so Compose mounts the file)"
        );
    }
    Ok(Some(ProviderEventsSettings {
        api_key: SecretText::new(key.expose()),
        api_url: config.auth.workos_api_url.clone(),
    }))
}

fn parse_addr(name: &str, text: &str) -> anyhow::Result<SocketAddr> {
    text.parse()
        .map_err(|_| anyhow!("{name}: {text:?} is not an address and port"))
}

/// `launcher.*` as the router reads it.
enum LauncherSetting {
    /// One host: the launcher service's client.
    Docker(DockerLauncher),
    /// AWS: ECS.
    Ecs(EcsSettings),
    /// Kubernetes: the client of the cluster's API server.
    Kubernetes(KubernetesLauncher),
}

/// `launcher.*`: on one host the launcher service's client, on AWS the ECS settings, on
/// Kubernetes the launcher, which reads the service account's CA certificate and connects
/// to nothing yet.
fn launcher_setting(config: &Config, env: &Env) -> anyhow::Result<LauncherSetting> {
    match config.launcher.kind {
        None => bail!(
            "launcher.kind is required on a server: docker (one host), ecs (AWS) or kubernetes"
        ),
        Some(LauncherKind::Ecs) => return ecs_settings(config).map(LauncherSetting::Ecs),
        Some(LauncherKind::Kubernetes) => {
            return kubernetes_launcher(config, env).map(LauncherSetting::Kubernetes);
        }
        Some(LauncherKind::Docker) => {}
    }
    let token = config
        .secret("launcher.docker.token", Role::Router)?
        .ok_or_else(|| {
            anyhow!("launcher.kind = \"docker\" needs launcher.docker.token (or its _file)")
        })?;
    DockerLauncher::new(&config.launcher.docker.url, SecretText::new(token.expose()))
        .map(LauncherSetting::Docker)
        .map_err(|e| anyhow!("launcher.docker.url: {e}"))
}

/// `launcher.ecs.*`: every value is needed, and containers reach the
/// router at `internal.router_url`.
fn ecs_settings(config: &Config) -> anyhow::Result<EcsSettings> {
    let e = &config.launcher.ecs;
    let need = |key: &str, value: &Option<String>| {
        value
            .clone()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("launcher.kind = \"ecs\" needs launcher.ecs.{key}"))
    };
    if e.subnets.is_empty() || e.security_groups.is_empty() {
        bail!(
            "launcher.kind = \"ecs\" needs launcher.ecs.subnets and launcher.ecs.security_groups"
        );
    }
    if config
        .internal
        .router_url
        .as_deref()
        .is_none_or(str::is_empty)
    {
        bail!("launcher.kind = \"ecs\" needs internal.router_url, the address containers use");
    }
    Ok(EcsSettings {
        cluster: need("cluster", &e.cluster)?,
        task_definition: need("task_definition", &e.task_definition)?,
        subnets: e.subnets.clone(),
        security_groups: e.security_groups.clone(),
        capacity_provider: need("capacity_provider", &e.capacity_provider)?,
    })
}

/// `launcher.kubernetes.*` with the cluster's API server from the pod's environment, for
/// the router and for `admin retire-before --stop-all`.
pub(crate) fn kubernetes_launcher(
    config: &Config,
    env: &Env,
) -> anyhow::Result<KubernetesLauncher> {
    let inside = |name: &str, value: &Option<String>| {
        value.clone().ok_or_else(|| {
            anyhow!(
                "launcher.kind = \"kubernetes\" needs to run inside a cluster ({name} is not set)"
            )
        })
    };
    let host = inside("KUBERNETES_SERVICE_HOST", &env.kubernetes_host)?;
    let port = inside("KUBERNETES_SERVICE_PORT", &env.kubernetes_port)?;
    let api = ApiServer::in_cluster(&host, &port)
        .context("reading the service account's CA certificate")?;
    let c = &config.containers;
    KubernetesLauncher::new(
        api,
        config.launcher.kubernetes.settings()?,
        c.memory_mib,
        &c.runtime,
        env.test_mode,
        system_clock(),
    )
    .map_err(|e| anyhow!(e))
}

/// Where user pods run, whose start-check warnings the router reports:
/// `launcher.kubernetes.namespace` with `launcher.kind = "kubernetes"`, none for the other
/// launchers, whose containers make no start checks.
fn user_pod_namespace(config: &Config) -> Option<String> {
    (config.launcher.kind == Some(LauncherKind::Kubernetes))
        .then(|| config.launcher.kubernetes.namespace.clone())
}

/// The trial user pod at start ([`KubernetesLauncher::dry_run`]), tried again while the
/// cluster's API cannot be reached, for up to `limit`. A refusal is printed on standard error
/// as well as logged, and stops the start.
#[allow(clippy::print_stderr)]
async fn trial_pod(
    launcher: &KubernetesLauncher,
    env: &ContainerEnv,
    limit: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match launcher.dry_run(env).await {
            Ok(()) => return Ok(()),
            Err(DryRunError::Unavailable) if tokio::time::Instant::now() < deadline => {
                tracing::warn!(kind = "start", "the cluster API cannot be reached yet");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(DryRunError::Unavailable) => {
                return Err(format!(
                    "the trial user pod: the cluster API could not be reached in {} seconds",
                    limit.as_secs()
                ));
            }
            Err(DryRunError::Refused(text)) => {
                eprintln!("knoggin: {text}");
                return Err(text);
            }
        }
    }
}

/// A task that ends when this is dropped, so that a role's helpers end with it.
pub(crate) struct Owned(tokio::task::JoinHandle<()>);

impl Drop for Owned {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A watch that turns true on SIGTERM or SIGINT, and the task that watches for them,
/// which ends when the returned [`Owned`] is dropped.
pub(crate) fn stop_signal() -> anyhow::Result<(watch::Receiver<bool>, Owned)> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).context("installing the stop signal handler")?;
    let mut int = signal(SignalKind::interrupt()).context("installing the stop signal handler")?;
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        let _ = tx.send(true);
    });
    Ok((rx, Owned(task)))
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

/// The start warning for `auth.open_sign_up` set while sign-in is off, which the edge's
/// own checks never see: with sign-in off it has no sign-in settings.
fn ignored_sign_up(config: &Config) -> Option<&'static str> {
    (config.auth_mode() == crate::config::AuthMode::None && config.auth.open_sign_up)
        .then_some("auth.open_sign_up does nothing while sign-in is off (auth.mode = \"none\")")
}

/// `knoggin router`.
pub(crate) async fn router(config: &Config, env: &Env) -> anyhow::Result<u8> {
    // Every setting first, then the connections.
    let launcher = launcher_setting(config, env)?;
    if matches!(launcher, LauncherSetting::Docker(_)) && config.containers.max == 0 {
        bail!(
            "with launcher.kind = \"docker\" containers.max must be set: one host has a fixed amount of memory"
        );
    }
    let keys = keys_setting(config)?;
    let state = state_setting(config, Role::Router)?;
    let settings = router_settings(config)?;
    let public_url = config
        .server
        .public_url
        .clone()
        .ok_or_else(|| anyhow!("server.public_url is required for the router"))?;
    let mut edge = crate::daemon::edge_config(
        config,
        Some(public_url.clone()),
        env.test_mode,
        Role::Router,
    )?;
    edge.role = edge::Role::Server;
    if let Some(warning) = ignored_sign_up(config) {
        tracing::warn!(kind = "start", "{warning}");
    }
    // `run_router` sets the rates per address and per user, and the idle time, from
    // `settings`.

    let clock = system_clock();
    let backends = Backends {
        state_db: state.name(),
        key_provider: keys.name(),
        launcher: match launcher {
            LauncherSetting::Docker(_) => "docker",
            LauncherSetting::Ecs(_) => "ecs",
            LauncherSetting::Kubernetes(_) => "kubernetes",
        },
    };
    let keys = key_provider(&keys).await?;
    let db: Arc<dyn StateDb> = connect_state(&state, clock.clone(), true, Some(&*keys))
        .await?
        .db;
    let initialized_fields = if state.initialized_only() {
        Some(
            Meta::new(db.clone())
                .initialized_field_keys(&*keys)
                .await
                .context("the initialized state database")?,
        )
    } else {
        None
    };
    let bucket = storage(&settings.storage).await;
    // The sockets are bound now and listen only at the last start-up step.
    let bind = config
        .bind()
        .ok_or_else(|| anyhow!("server.bind is required for the router"))?;
    let public = reserve(bind).with_context(|| format!("binding server.bind {bind}"))?;
    let internal = reserve(settings.internal.bind)
        .with_context(|| format!("binding internal.bind {}", settings.internal.bind))?;
    let (metrics_listener, metrics, _upkeep) = match config.metrics_bind() {
        Some(addr) => {
            let handle = metrics_exporter_prometheus::PrometheusBuilder::new()
                .install_recorder()
                .context("installing the metrics recorder")?;
            let l = reserve(addr).with_context(|| format!("binding metrics.bind {addr}"))?;
            let h = handle.clone();
            let upkeep = Owned(tokio::spawn(async move {
                let mut every = tokio::time::interval(Duration::from_secs(5));
                loop {
                    every.tick().await;
                    h.run_upkeep();
                }
            }));
            (Some(l), Some(edge::metrics_router(handle)), Some(upkeep))
        }
        None => (None, None, None),
    };
    let (stop, _watching) = stop_signal()?;
    let namespace = user_pod_namespace(config);
    // On one host the launcher service's client and its `attach`; on AWS ECS, whose spec is
    // the router's own task definition; on Kubernetes the launcher, whose spec it builds
    // from its settings, and the router's address for pods.
    let (docker, kubernetes, launcher, one_host, relay, spec): (_, _, Arc<dyn Launcher>, _, _, _) =
        match launcher {
            LauncherSetting::Docker(d) => {
                let d = Arc::new(d);
                (
                    Some(d.clone()),
                    None,
                    d,
                    true,
                    // Named in each launch; the launcher service gives every container the
                    // router's address on the container's own network instead.
                    Some("https://router:8443".to_owned()),
                    String::new(),
                )
            }
            LauncherSetting::Ecs(e) => {
                let spec = e.task_definition.clone();
                (
                    None,
                    None,
                    Arc::new(EcsLauncher::new(&aws_config().await, e)),
                    false,
                    None,
                    spec,
                )
            }
            LauncherSetting::Kubernetes(k) => {
                // Checked at config load.
                let url = settings.internal.router_url.clone().unwrap_or_default();
                let url = pods_router_url(&url).await.map_err(|e| anyhow!(e))?;
                let identity = ServerIdentity::from_pem(
                    &settings.internal.cert,
                    settings.internal.key.expose(),
                )
                .map_err(|e| anyhow!("internal.cert and internal.key: {e}"))?;
                // What a launch gives a pod; the trial pod takes a container ID of its own and
                // names the launch secret only by reference.
                let env = ContainerEnv {
                    container_id: uuid::Uuid::nil(),
                    launch_secret: settings.internal.secret.launch_secret(uuid::Uuid::nil()),
                    router_url: url.clone(),
                    router_cert_sha256: identity.pin(),
                    log_level: settings.log_level,
                };
                let spec = k.own_spec();
                (
                    None,
                    Some((k.clone(), env)),
                    Arc::new(k),
                    false,
                    Some(url),
                    spec,
                )
            }
        };
    // After discovery, before the rollout record: the bucket self-test, then on one host the
    // launcher's `attach`, on Kubernetes the trial user pod.
    let before_rollout = {
        let (bucket, clock) = (bucket.clone(), clock.clone());
        let router_may_delete = settings.storage.router_may_delete;
        Box::pin(async move {
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| "no HTTP client".to_owned())?;
            knoggin_server::admin::bucket_selftest(
                &*bucket,
                &http,
                Timestamp::from_millis(clock()),
                router_may_delete,
            )
            .await
            .map_err(|e| e.to_string())?;
            if let Some((launcher, env)) = kubernetes {
                return trial_pod(&launcher, &env, START_TRIES).await;
            }
            let Some(launcher) = docker else {
                return Ok(());
            };
            let deadline = tokio::time::Instant::now() + START_TRIES;
            loop {
                match launcher.attach().await {
                    Ok(()) => return Ok(()),
                    Err(knoggin_server::LaunchError::Unavailable)
                        if tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(e) => return Err(format!("the launcher's attach: {e}")),
                }
            }
        }) as futures_util::future::BoxFuture<'static, Result<(), String>>
    };
    let code = run_router(
        RouterStart {
            maintenance: Default::default(),
            edge,
            settings,
            one_host,
            relay,
            build: BuildInfo::new(env!("CARGO_PKG_VERSION")),
            spec,
            db,
            keys,
            initialized_fields,
            storage: bucket,
            launcher,
            clock,
            listeners: Listeners {
                public,
                internal,
                metrics: metrics_listener,
            },
            metrics,
            before_rollout: Some(before_rollout),
            backends,
            timing: Timing::default(),
            namespace,
        },
        stopped(stop),
    )
    .await;
    Ok(exit_code(code))
}

fn exit_code(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

/// `knoggin serve`, inside a user container: five environment values and the model.
pub(crate) async fn serve(config: &Config, env: &Env) -> anyhow::Result<u8> {
    use knoggin_server::container::{
        ServeConfig, ServeModel, ServeTimings, StartChecks, memory_max, serve, swap_enabled,
    };
    let container_env = ContainerEnv::from_lookup(|k| env.vars.get(k).map(|v| v.expose().clone()))
        .map_err(|e| anyhow!("{e}: knoggin serve runs in a container a launcher started"))?;
    // The sender must outlive the role (a dropped sender makes the host's wait spin).
    let (model, _keep) = if env.test_mode {
        (ServeModel::fake(), None)
    } else {
        let library = crate::model::library_path(env.ort_dylib.as_deref())?;
        let m = crate::model::start(config.model.dir.clone(), config.model.download, library);
        (
            ServeModel::new(m.identity.clone(), m.state.clone(), m.providers.clone()),
            Some(m),
        )
    };
    // The start checks run on Kubernetes only; the memory limit is read everywhere.
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let checks = match &env.kubernetes_host {
        Some(host) => StartChecks::kubernetes(
            host,
            env.kubernetes_port.as_deref(),
            swap_enabled(
                read("/sys/fs/cgroup/memory.swap.max").as_deref(),
                read("/proc/meminfo").as_deref(),
            ),
        ),
        None => StartChecks::default(),
    };
    let (stop, _watching) = stop_signal()?;
    let end = serve(
        SocketAddr::from(([0, 0, 0, 0], 8443)),
        ServeConfig {
            env: container_env,
            build: BuildInfo::new(env!("CARGO_PKG_VERSION")),
            test_mode: env.test_mode,
            local_address: None,
            model,
            timings: ServeTimings::default(),
            checks,
            memory_max: memory_max(read("/sys/fs/cgroup/memory.max").as_deref()),
        },
        stopped(stop),
    )
    .await;
    tracing::info!(kind = "end", reason = ?end.reason, "the container role ended");
    Ok(exit_code(end.exit_code))
}

/// `--every <n>s|m|h`.
pub(crate) fn parse_every(text: &str) -> Result<Duration, String> {
    let bad = || format!("{text:?} is a whole number followed by s, m or h, such as 10m");
    let (number, unit) = text.split_at(text.len().saturating_sub(1));
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = number.parse().map_err(|_| bad())?;
    let seconds = match unit {
        "s" => n,
        "m" => n.checked_mul(60).ok_or_else(bad)?,
        "h" => n.checked_mul(3600).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    if seconds == 0 {
        return Err(bad());
    }
    Ok(Duration::from_secs(seconds))
}

/// `knoggin lifecycle [--every <duration>]`.
pub(crate) async fn lifecycle(config: &Config, every: Option<Duration>) -> anyhow::Result<u8> {
    let state = state_setting(config, Role::Lifecycle)?;
    let initialized_only = state.initialized_only();
    let storage_settings = storage_settings(config)?;
    let clock = system_clock();
    // On DynamoDB the state key is wrapped by the master key; Postgres has its own file.
    let keys = match state {
        StateSetting::Dynamodb { .. } => Some(key_provider(&keys_setting(config)?).await?),
        StateSetting::Postgres { .. } => None,
    };
    let state = connect_state(&state, clock.clone(), false, keys.as_deref()).await?;
    if initialized_only {
        Meta::new(state.db.clone())
            .require_initialized()
            .await
            .context("the initialized state database")?;
        if let Some(keys) = keys.as_deref() {
            state
                .db
                .validate_state_key(keys)
                .await
                .context("the initialized state database")?;
        }
    }
    let (stop, _watching) = stop_signal()?;
    let code = knoggin_server::lifecycle::run(
        knoggin_server::lifecycle::Lifecycle {
            db: state.db,
            postgres: state.postgres,
            storage: storage(&storage_settings).await,
            retention: retention(config),
        },
        every,
        clock,
        stop,
    )
    .await;
    Ok(exit_code(code))
}

/// `knoggin launcher`: the one-host launcher service.
pub(crate) async fn launcher(config: &Config, env: &Env) -> anyhow::Result<u8> {
    let token = config
        .secret("launcher.docker.token", Role::Launcher)?
        .ok_or_else(|| {
            anyhow!("launcher.docker.token is required (set launcher.docker.token_file)")
        })?;
    let settings = LauncherServiceSettings {
        bind: parse_addr("launcher.bind", &config.launcher.bind)?,
        token: SecretText::new(token.expose()),
        user_net_cidr: cidr("containers.user_net_cidr", &config.containers.user_net_cidr)?,
        memory_mib: config.containers.memory_mib,
        runtime: config.containers.runtime.clone(),
    };
    // Docker sets a container's hostname to its ID.
    let own = std::fs::read_to_string("/etc/hostname")
        .context("reading /etc/hostname: the launcher runs in a container")?;
    let docker = bollard::Docker::connect_with_unix_defaults()
        .map_err(|e| anyhow!("the Docker socket: {e}"))?;
    let (stop, _watching) = stop_signal()?;
    let code =
        knoggin_server::launcher_service::run(settings, env.test_mode, docker, own.trim(), stop)
            .await;
    Ok(exit_code(code))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;
    use knoggin_server::link::CertPin;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn open_sign_up_with_sign_in_off_warns_at_start() {
        let mut config = Config::default();
        assert_eq!(ignored_sign_up(&config), None);
        config.auth.open_sign_up = true;
        assert_eq!(
            ignored_sign_up(&config),
            Some("auth.open_sign_up does nothing while sign-in is off (auth.mode = \"none\")")
        );
        config.auth.mode = Some(crate::config::AuthMode::Oauth);
        assert_eq!(ignored_sign_up(&config), None);
    }

    /// A launcher whose API server answers each pod create with `answer(n, body)`, `n` the
    /// call's number from 0.
    async fn launcher_answering(
        dir: &std::path::Path,
        answer: fn(usize, Value) -> (StatusCode, Value),
    ) -> KubernetesLauncher {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/api/v1/namespaces/users/pods",
                axum::routing::post(
                    move |State(calls): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                        let (status, body) = answer(calls.fetch_add(1, Ordering::SeqCst), body);
                        (status, Json(body))
                    },
                ),
            )
            .with_state(calls);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let token = dir.join("token");
        std::fs::write(&token, "t0ken").unwrap();
        let settings = serde_json::from_value(json!({
            "namespace": "users",
            "image": format!("ghcr.io/knoggin-memory/knoggin@sha256:{}", "a".repeat(64)),
        }))
        .unwrap();
        let api = ApiServer {
            url,
            ca_pem: None,
            token_file: token,
        };
        KubernetesLauncher::new(api, settings, 1536, "", false, system_clock()).unwrap()
    }

    fn pod_env() -> ContainerEnv {
        ContainerEnv {
            container_id: uuid::Uuid::nil(),
            launch_secret: InternalSecret::from_bytes([7; 32]).launch_secret(uuid::Uuid::nil()),
            router_url: "https://10.96.0.7:8443".into(),
            router_cert_sha256: CertPin::of(b"router"),
            log_level: knoggin_server::launcher::LogLevel::Info,
        }
    }

    #[tokio::test]
    async fn the_trial_pod_waits_for_the_cluster_api_and_a_refusal_stops_the_start() {
        let d = tempfile::tempdir().unwrap();
        let limit = Duration::from_secs(30);
        // Not answering at first, then the pod comes back unchanged.
        let k = launcher_answering(d.path(), |n, body| match n {
            0 => (StatusCode::SERVICE_UNAVAILABLE, json!({})),
            _ => (StatusCode::CREATED, body),
        })
        .await;
        assert_eq!(trial_pod(&k, &pod_env(), limit).await, Ok(()));
        // Never answering: refused once the limit has passed.
        let k = launcher_answering(d.path(), |_, _| {
            (StatusCode::SERVICE_UNAVAILABLE, json!({}))
        })
        .await;
        assert_eq!(
            trial_pod(&k, &pod_env(), Duration::ZERO).await,
            Err("the trial user pod: the cluster API could not be reached in 0 seconds".into())
        );
        // Refused by admission: the start stops with the cluster's own message.
        let k = launcher_answering(d.path(), |_, _| {
            (
                StatusCode::FORBIDDEN,
                json!({"kind": "Status", "message": "violates PodSecurity \"restricted:latest\""}),
            )
        })
        .await;
        assert_eq!(
            trial_pod(&k, &pod_env(), limit).await,
            Err("the cluster refused a trial user pod in namespace users: violates PodSecurity \"restricted:latest\"".into())
        );
    }

    #[test]
    fn a_router_on_kubernetes_reports_start_checks_for_its_users_namespace() {
        let mut config = Config::default();
        config.launcher.kubernetes.namespace = "knoggin-users".into();
        for kind in [None, Some(LauncherKind::Docker), Some(LauncherKind::Ecs)] {
            config.launcher.kind = kind;
            assert_eq!(user_pod_namespace(&config), None, "{kind:?}");
        }
        config.launcher.kind = Some(LauncherKind::Kubernetes);
        assert_eq!(user_pod_namespace(&config), Some("knoggin-users".into()));
    }

    #[test]
    fn every_takes_a_whole_number_and_a_unit() {
        assert_eq!(parse_every("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_every("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_every("2h"), Ok(Duration::from_secs(7200)));
        for bad in ["", "m", "10", "10x", "1.5m", "-1m", "0s", "10 m"] {
            assert!(parse_every(bad).is_err(), "{bad}");
        }
    }

    /// The one-host stack always mounts a WorkOS key file, empty when it is off: the router
    /// reads it only when `auth.workos_api_key_file` names it, and refuses an empty one.
    #[test]
    fn the_workos_key_file_is_read_only_when_named_and_never_empty() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("workos_api_key");
        std::fs::write(&key, "").unwrap();
        let load = |text: &str| {
            let file = d.path().join("config.toml");
            std::fs::write(&file, text).unwrap();
            let env = Env::from_vars(
                [("HOME".to_owned(), d.path().display().to_string())].into(),
                d.path().to_owned(),
            )
            .unwrap();
            Config::load(
                &env,
                Role::Router,
                Some(&file),
                &crate::config::Flags::default(),
            )
            .unwrap()
        };
        assert!(provider_events(&load("")).unwrap().is_none());
        let named = format!("[auth]\nworkos_api_key_file = \"{}\"\n", key.display());
        let e = provider_events(&load(&named)).unwrap_err();
        assert!(
            format!("{e:#}").contains("auth.workos_api_key_file is empty"),
            "{e:#}"
        );
    }
}
