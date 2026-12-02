// SPDX-License-Identifier: AGPL-3.0-only
//! The config loader: one strict TOML
//! schema for every role, in four layers (defaults, the file, `KNOGGIN_<PATH>` variables,
//! flags), and secrets that come only from `<key>_file` or their environment variable.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use knoggin_core::Sensitive;
use knoggin_server::launcher::kubernetes::check_runtime_class;
use knoggin_server::settings::KubernetesSettings;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

/// What `main` read from the process environment, handed down as plain values: no other
/// code reads an environment variable.
#[derive(Clone)]
pub(crate) struct Env {
    /// `KNOGGIN_HOME`, else `~/.knoggin`, made absolute.
    pub(crate) home: PathBuf,
    /// Whether `KNOGGIN_HOME` was set: it moves the default key file into the home.
    pub(crate) home_set: bool,
    /// `HOME`.
    pub(crate) user_home: PathBuf,
    /// `KNOGGIN_CONFIG`.
    pub(crate) config: Option<PathBuf>,
    /// `KNOGGIN_TEST_MODE=1`.
    pub(crate) test_mode: bool,
    /// `KNOGGIN_API_KEY`.
    pub(crate) api_key: Option<Sensitive<String>>,
    /// Every `KNOGGIN_*` variable, for the settings layer. Values are kept, not logged.
    pub(crate) vars: BTreeMap<String, Sensitive<String>>,
    /// The working directory, where `knoggin mcp` starts looking for `.knoggin.toml`.
    pub(crate) cwd: PathBuf,
    /// `ORT_DYLIB_PATH`, the ONNX Runtime library; read, never set.
    pub(crate) ort_dylib: Option<PathBuf>,
    /// `KUBERNETES_SERVICE_HOST`, which the kubelet sets in every pod: the cluster's API
    /// server.
    pub(crate) kubernetes_host: Option<String>,
    /// `KUBERNETES_SERVICE_PORT`.
    pub(crate) kubernetes_port: Option<String>,
}

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Env")
            .field("home", &self.home)
            .field("test_mode", &self.test_mode)
            .finish_non_exhaustive()
    }
}

impl Env {
    /// Reads the process environment. Called once, by `main`.
    pub(crate) fn from_process() -> anyhow::Result<Self> {
        let vars: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let cwd = std::env::current_dir().context("reading the working directory")?;
        Self::from_vars(vars, cwd)
    }

    /// [`Env::from_process`] over given variables, for tests.
    pub(crate) fn from_vars(vars: BTreeMap<String, String>, cwd: PathBuf) -> anyhow::Result<Self> {
        let test_mode = match vars.get("KNOGGIN_TEST_MODE").map(String::as_str) {
            None => false,
            Some("1") => true,
            // A typo must never be read as on or as off.
            Some(_) => bail!("KNOGGIN_TEST_MODE must be 1 or unset"),
        };
        let user_home = vars
            .get("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("HOME is not set"))?;
        let (home, home_set) = match vars.get("KNOGGIN_HOME").filter(|h| !h.is_empty()) {
            Some(h) => (PathBuf::from(h), true),
            None => (user_home.join(".knoggin"), false),
        };
        let home = std::path::absolute(&home).context("making KNOGGIN_HOME absolute")?;
        let ort_dylib = vars
            .get("ORT_DYLIB_PATH")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let named = |name: &str| vars.get(name).filter(|v| !v.is_empty()).cloned();
        let (kubernetes_host, kubernetes_port) = (
            named("KUBERNETES_SERVICE_HOST"),
            named("KUBERNETES_SERVICE_PORT"),
        );
        Ok(Self {
            home,
            home_set,
            user_home,
            config: vars.get("KNOGGIN_CONFIG").map(PathBuf::from),
            test_mode,
            api_key: vars
                .get("KNOGGIN_API_KEY")
                .filter(|k| !k.is_empty())
                .map(|k| Sensitive::new(k.clone())),
            vars: vars
                .into_iter()
                .filter(|(k, _)| k.starts_with("KNOGGIN_"))
                .map(|(k, v)| (k, Sensitive::new(v)))
                .collect(),
            cwd,
            ort_dylib,
            kubernetes_host,
            kubernetes_port,
        })
    }

    /// The files under the Knoggin home folder.
    pub(crate) fn paths(&self) -> Home {
        Home(self.home.clone())
    }
}

/// `~/.knoggin` (or `KNOGGIN_HOME`) and the fixed names inside it.
#[derive(Debug, Clone)]
pub(crate) struct Home(pub(crate) PathBuf);

impl Home {
    pub(crate) fn root(&self) -> &Path {
        &self.0
    }
    pub(crate) fn run(&self) -> PathBuf {
        self.0.join("run")
    }
    pub(crate) fn socket(&self) -> PathBuf {
        self.0.join("run/daemon.sock")
    }
    pub(crate) fn lock(&self) -> PathBuf {
        self.0.join("run/daemon.lock")
    }
    pub(crate) fn log_file(&self) -> PathBuf {
        self.0.join("logs/daemon.log")
    }
}

/// Which role loads the config: it picks the default file and the defaults that differ
/// between the local install and a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Role {
    /// The local daemon and the local commands.
    Local,
    /// The router.
    Router,
    /// The lifecycle task.
    Lifecycle,
    /// The launcher service.
    Launcher,
    /// `admin`, `healthcheck`, `key generate`, `test-issuer`.
    Admin,
    /// `serve`, inside a user container: no file, only the environment.
    Serve,
}

impl Role {
    fn is_server(self) -> bool {
        !matches!(self, Self::Local)
    }
}

const ETC_CONFIG: &str = "/etc/knoggin/config.toml";

// The settings. `#[serde(default)]` holds the local defaults; the few that differ on a
// server are `Option`s filled in by `resolve`.

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) source_url: String,
    pub(crate) server: Server,
    pub(crate) auth: Auth,
    pub(crate) limits: Limits,
    pub(crate) model: Model,
    pub(crate) local: Local,
    pub(crate) log: Log,
    pub(crate) metrics: Metrics,
    pub(crate) state: State,
    pub(crate) storage: Storage,
    pub(crate) retention: Retention,
    pub(crate) keys: Keys,
    pub(crate) launcher: Launcher,
    pub(crate) containers: Containers,
    pub(crate) internal: Internal,
    pub(crate) rollout: Rollout,
    /// Secret values given through their environment variable. Never serialized.
    #[serde(skip)]
    secrets: BTreeMap<&'static str, Sensitive<String>>,
}

/// Names no person: no email, subject, path under a home folder or URL that the owner set.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("server.bind", &self.server.bind)
            .field("auth", &self.auth)
            .field("log", &self.log)
            .field("metrics.bind", &self.metrics.bind.is_some())
            .field("state.backend", &self.state.backend)
            .field("secrets", &self.secrets.len())
            .finish_non_exhaustive()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source_url: env!("CARGO_PKG_REPOSITORY").to_owned(),
            server: Server::default(),
            auth: Auth::default(),
            limits: Limits::default(),
            model: Model::default(),
            local: Local::default(),
            log: Log::default(),
            metrics: Metrics::default(),
            state: State::default(),
            storage: Storage::default(),
            retention: Retention::default(),
            keys: Keys::default(),
            launcher: Launcher::default(),
            containers: Containers::default(),
            internal: Internal::default(),
            rollout: Rollout::default(),
            secrets: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Server {
    pub(crate) bind: Option<SocketAddr>,
    pub(crate) key_socket: Option<PathBuf>,
    pub(crate) public_url: Option<String>,
    pub(crate) trusted_proxies: Vec<String>,
    pub(crate) image_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuthMode {
    None,
    Oauth,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Auth {
    pub(crate) mode: Option<AuthMode>,
    pub(crate) issuer: Option<String>,
    pub(crate) audiences: Vec<String>,
    pub(crate) provider_name: String,
    pub(crate) web_client_id: Option<String>,
    pub(crate) web_client_secret_file: Option<PathBuf>,
    pub(crate) admin_emails: Vec<String>,
    pub(crate) admin_subjects: Vec<String>,
    pub(crate) allowed_emails: Vec<String>,
    pub(crate) allowed_email_domains: Vec<String>,
    pub(crate) open_sign_up: bool,
    pub(crate) email_claim: Option<String>,
    pub(crate) session_max_days: u32,
    pub(crate) session_idle_hours: u32,
    pub(crate) workos_api_key_file: Option<PathBuf>,
    pub(crate) workos_api_url: String,
}

/// Counts only: the lists hold people's emails and subjects.
impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth")
            .field("mode", &self.mode)
            .field("admin_emails", &self.admin_emails.len())
            .field("admin_subjects", &self.admin_subjects.len())
            .field("allowed_emails", &self.allowed_emails.len())
            .field("allowed_email_domains", &self.allowed_email_domains.len())
            .finish_non_exhaustive()
    }
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            mode: None,
            issuer: None,
            audiences: Vec::new(),
            provider_name: "Identity provider".into(),
            web_client_id: None,
            web_client_secret_file: None,
            admin_emails: Vec::new(),
            admin_subjects: Vec::new(),
            allowed_emails: Vec::new(),
            allowed_email_domains: Vec::new(),
            open_sign_up: false,
            email_claim: None,
            session_max_days: 7,
            session_idle_hours: 24,
            workos_api_key_file: None,
            workos_api_url: knoggin_server::settings::WORKOS_API_URL.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Limits {
    pub(crate) body_bytes: u64,
    pub(crate) request_timeout_ms: u64,
    pub(crate) per_address_rps: f64,
    pub(crate) per_address_burst: f64,
    pub(crate) per_credential_rps: f64,
    pub(crate) per_credential_burst: f64,
    pub(crate) per_user_rps: f64,
    pub(crate) per_user_burst: f64,
    pub(crate) store_concurrency: u32,
    pub(crate) upload_bytes_per_hour: Option<u64>,
    pub(crate) download_bytes_per_hour: Option<u64>,
    pub(crate) key_max_days: u32,
    /// The most one user may store; 0 is no cap. Unset: 256 MiB on a server, 0 locally.
    pub(crate) stored_bytes_per_user: Option<u64>,
    /// The most one shared app may store; 0 is no cap. Unset: 256 MiB.
    pub(crate) stored_bytes_per_shared_app: Option<u64>,
    /// Kept snapshots per store; 0 refuses new keeps.
    pub(crate) kept_snapshots_per_store: u32,
    /// Shared apps one person may own; 0 turns sharing off.
    pub(crate) shared_apps_per_user: u32,
}

/// The default storage allowance of a user and of a shared app on a server: 256 MiB.
pub(crate) const STORED_BYTES_DEFAULT: u64 = 256 << 20;

impl Default for Limits {
    fn default() -> Self {
        Self {
            body_bytes: 10_485_760,
            request_timeout_ms: 30_000,
            per_address_rps: 50.0,
            per_address_burst: 100.0,
            per_credential_rps: 20.0,
            per_credential_burst: 40.0,
            per_user_rps: 100.0,
            per_user_burst: 200.0,
            store_concurrency: 64,
            upload_bytes_per_hour: None,
            download_bytes_per_hour: None,
            key_max_days: 365,
            stored_bytes_per_user: None,
            stored_bytes_per_shared_app: None,
            kept_snapshots_per_store: 10,
            shared_apps_per_user: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Model {
    /// Empty until `resolve` puts in `<home>/models`.
    pub(crate) dir: PathBuf,
    pub(crate) download: bool,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            download: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MasterKeyChoice {
    #[default]
    Auto,
    Keychain,
    KeyFile,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Local {
    /// Empty until `resolve` puts in `<home>/data`.
    pub(crate) data_dir: PathBuf,
    pub(crate) master_key: MasterKeyChoice,
    /// Empty until `resolve` puts in the default key file.
    pub(crate) master_key_file: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Log {
    pub(crate) level: LogLevel,
    pub(crate) format: Option<LogFormat>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Metrics {
    /// Off when unset or empty.
    pub(crate) bind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Backend {
    LocalFile,
    Postgres,
    Dynamodb,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct State {
    pub(crate) backend: Option<Backend>,
    pub(crate) postgres_url_file: Option<PathBuf>,
    pub(crate) postgres_doc_key_file: Option<PathBuf>,
    pub(crate) postgres_migrate: Option<bool>,
    pub(crate) dynamodb_table: Option<String>,
    pub(crate) dynamodb_initialize: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Storage {
    pub(crate) bucket: Option<String>,
    pub(crate) region: Option<String>,
    pub(crate) endpoint_url: Option<String>,
    pub(crate) force_path_style: bool,
    pub(crate) credentials_file: Option<PathBuf>,
    pub(crate) link_ttl_seconds: u64,
    pub(crate) router_may_delete: bool,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            bucket: None,
            region: None,
            endpoint_url: None,
            force_path_style: false,
            credentials_file: None,
            link_ttl_seconds: 300,
            router_may_delete: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Retention {
    pub(crate) days: u32,
    pub(crate) soft_delete_days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            days: 7,
            soft_delete_days: 7,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KeyProviderKind {
    Kms,
    KeyFile,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Keys {
    pub(crate) provider: Option<KeyProviderKind>,
    pub(crate) kms_key_id: Option<String>,
    pub(crate) master_key_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LauncherKind {
    Ecs,
    Docker,
    Kubernetes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Launcher {
    pub(crate) kind: Option<LauncherKind>,
    pub(crate) bind: String,
    pub(crate) ecs: Ecs,
    pub(crate) docker: Docker,
    pub(crate) kubernetes: Kubernetes,
}

impl Default for Launcher {
    fn default() -> Self {
        Self {
            kind: None,
            bind: "0.0.0.0:7070".into(),
            ecs: Ecs::default(),
            docker: Docker::default(),
            kubernetes: Kubernetes::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Ecs {
    pub(crate) cluster: Option<String>,
    pub(crate) task_definition: Option<String>,
    pub(crate) subnets: Vec<String>,
    pub(crate) security_groups: Vec<String>,
    pub(crate) capacity_provider: Option<String>,
}

/// `launcher.kubernetes.*`, read only with `launcher.kind = "kubernetes"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Kubernetes {
    pub(crate) namespace: String,
    pub(crate) instance: String,
    pub(crate) image: String,
    pub(crate) service_account: String,
    pub(crate) cpu_request_millis: u32,
    pub(crate) cpu_limit_millis: u32,
    pub(crate) priority_class: Option<String>,
    pub(crate) node_selector: Vec<String>,
    pub(crate) tolerations: Vec<String>,
    pub(crate) image_pull_secrets: Vec<String>,
    pub(crate) host_users: bool,
    pub(crate) read_nodes: bool,
}

impl Default for Kubernetes {
    fn default() -> Self {
        Self {
            namespace: String::new(),
            instance: "knoggin".into(),
            image: String::new(),
            service_account: "knoggin-user".into(),
            cpu_request_millis: 100,
            cpu_limit_millis: 1000,
            priority_class: None,
            node_selector: Vec::new(),
            tolerations: Vec::new(),
            image_pull_secrets: Vec::new(),
            host_users: true,
            read_nodes: false,
        }
    }
}

impl Kubernetes {
    /// The launcher's settings, each item read and every value checked.
    pub(crate) fn settings(&self) -> anyhow::Result<KubernetesSettings> {
        fn items<T: std::str::FromStr<Err = String>>(list: &[String]) -> anyhow::Result<Vec<T>> {
            list.iter()
                .map(|i| i.parse().map_err(|e: String| anyhow!(e)))
                .collect()
        }
        let settings = KubernetesSettings {
            namespace: self.namespace.clone(),
            instance: self.instance.clone(),
            image: self.image.clone(),
            service_account: self.service_account.clone(),
            cpu_request_millis: self.cpu_request_millis,
            cpu_limit_millis: self.cpu_limit_millis,
            priority_class: self.priority_class.clone().filter(|c| !c.is_empty()),
            node_selector: items(&self.node_selector)?,
            tolerations: items(&self.tolerations)?,
            image_pull_secrets: self.image_pull_secrets.clone(),
            host_users: self.host_users,
            read_nodes: self.read_nodes,
        };
        settings.validate().map_err(|e| anyhow!(e))?;
        Ok(settings)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Docker {
    pub(crate) url: String,
    pub(crate) token_file: Option<PathBuf>,
}

impl Default for Docker {
    fn default() -> Self {
        Self {
            url: "http://launcher:7070".into(),
            token_file: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Containers {
    pub(crate) user_net_cidr: String,
    pub(crate) memory_mib: u64,
    pub(crate) pool_target: u32,
    pub(crate) max: u32,
    pub(crate) idle_seconds: u64,
    pub(crate) max_lifetime_hours: u64,
    pub(crate) claim_wait_ms: u64,
    pub(crate) max_per_user: u32,
    pub(crate) runtime: String,
    pub(crate) start_seconds: u64,
}

impl Default for Containers {
    fn default() -> Self {
        Self {
            user_net_cidr: "10.201.0.0/16".into(),
            memory_mib: 1536,
            pool_target: 2,
            max: 0,
            idle_seconds: 600,
            max_lifetime_hours: 24,
            claim_wait_ms: 20_000,
            max_per_user: 6,
            runtime: String::new(),
            start_seconds: 120,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Internal {
    pub(crate) bind: String,
    pub(crate) router_url: Option<String>,
    pub(crate) secret_file: Option<PathBuf>,
    pub(crate) cert_file: Option<PathBuf>,
    pub(crate) key_file: Option<PathBuf>,
}

impl Default for Internal {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8443".into(),
            router_url: None,
            secret_file: None,
            cert_file: None,
            key_file: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Rollout {
    pub(crate) allow_downgrade: bool,
}

/// How an environment variable's text becomes a TOML value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Str,
    Int,
    Float,
    Bool,
    List,
}

/// Every setting, with its kind: the environment layer reads only these names.
const KEYS: &[(&str, Kind)] = {
    use Kind::*;
    &[
        ("source_url", Str),
        ("server.bind", Str),
        ("server.key_socket", Str),
        ("server.public_url", Str),
        ("server.trusted_proxies", List),
        ("server.image_digest", Str),
        ("auth.mode", Str),
        ("auth.issuer", Str),
        ("auth.audiences", List),
        ("auth.provider_name", Str),
        ("auth.web_client_id", Str),
        ("auth.web_client_secret_file", Str),
        ("auth.admin_emails", List),
        ("auth.admin_subjects", List),
        ("auth.allowed_emails", List),
        ("auth.allowed_email_domains", List),
        ("auth.open_sign_up", Bool),
        ("auth.email_claim", Str),
        ("auth.session_max_days", Int),
        ("auth.session_idle_hours", Int),
        ("auth.workos_api_key_file", Str),
        ("auth.workos_api_url", Str),
        ("limits.body_bytes", Int),
        ("limits.request_timeout_ms", Int),
        ("limits.per_address_rps", Float),
        ("limits.per_address_burst", Float),
        ("limits.per_credential_rps", Float),
        ("limits.per_credential_burst", Float),
        ("limits.per_user_rps", Float),
        ("limits.per_user_burst", Float),
        ("limits.store_concurrency", Int),
        ("limits.upload_bytes_per_hour", Int),
        ("limits.download_bytes_per_hour", Int),
        ("limits.key_max_days", Int),
        ("limits.stored_bytes_per_user", Int),
        ("limits.stored_bytes_per_shared_app", Int),
        ("limits.kept_snapshots_per_store", Int),
        ("limits.shared_apps_per_user", Int),
        ("model.dir", Str),
        ("model.download", Bool),
        ("local.data_dir", Str),
        ("local.master_key", Str),
        ("local.master_key_file", Str),
        ("log.level", Str),
        ("log.format", Str),
        ("metrics.bind", Str),
        ("state.backend", Str),
        ("state.postgres_url_file", Str),
        ("state.postgres_doc_key_file", Str),
        ("state.postgres_migrate", Bool),
        ("state.dynamodb_table", Str),
        ("state.dynamodb_initialize", Bool),
        ("storage.bucket", Str),
        ("storage.region", Str),
        ("storage.endpoint_url", Str),
        ("storage.force_path_style", Bool),
        ("storage.credentials_file", Str),
        ("storage.link_ttl_seconds", Int),
        ("storage.router_may_delete", Bool),
        ("retention.days", Int),
        ("retention.soft_delete_days", Int),
        ("keys.provider", Str),
        ("keys.kms_key_id", Str),
        ("keys.master_key_file", Str),
        ("launcher.kind", Str),
        ("launcher.bind", Str),
        ("launcher.ecs.cluster", Str),
        ("launcher.ecs.task_definition", Str),
        ("launcher.ecs.subnets", List),
        ("launcher.ecs.security_groups", List),
        ("launcher.ecs.capacity_provider", Str),
        ("launcher.docker.url", Str),
        ("launcher.docker.token_file", Str),
        ("launcher.kubernetes.namespace", Str),
        ("launcher.kubernetes.instance", Str),
        ("launcher.kubernetes.image", Str),
        ("launcher.kubernetes.service_account", Str),
        ("launcher.kubernetes.cpu_request_millis", Int),
        ("launcher.kubernetes.cpu_limit_millis", Int),
        ("launcher.kubernetes.priority_class", Str),
        ("launcher.kubernetes.node_selector", List),
        ("launcher.kubernetes.tolerations", List),
        ("launcher.kubernetes.image_pull_secrets", List),
        ("launcher.kubernetes.host_users", Bool),
        ("launcher.kubernetes.read_nodes", Bool),
        ("containers.user_net_cidr", Str),
        ("containers.memory_mib", Int),
        ("containers.pool_target", Int),
        ("containers.max", Int),
        ("containers.idle_seconds", Int),
        ("containers.max_lifetime_hours", Int),
        ("containers.claim_wait_ms", Int),
        ("containers.max_per_user", Int),
        ("containers.runtime", Str),
        ("containers.start_seconds", Int),
        ("internal.bind", Str),
        ("internal.router_url", Str),
        ("internal.secret_file", Str),
        ("internal.cert_file", Str),
        ("internal.key_file", Str),
        ("rollout.allow_downgrade", Bool),
    ]
};

/// The secret settings: in the file only as `<key>_file`, or the value in their variable.
pub(crate) const SECRETS: &[&str] = &[
    "auth.web_client_secret",
    "auth.workos_api_key",
    "state.postgres_url",
    "launcher.docker.token",
    "internal.secret",
    "internal.cert",
    "internal.key",
];

/// `auth.mode` -> `KNOGGIN_AUTH__MODE`.
fn env_name(key: &str) -> String {
    format!("KNOGGIN_{}", key.to_ascii_uppercase().replace('.', "__"))
}

fn convert(name: &str, text: &str, kind: Kind) -> anyhow::Result<Value> {
    let bad = || anyhow!("{name}: {text:?} is not a valid {kind:?} value");
    Ok(match kind {
        Kind::Str => Value::String(text.to_owned()),
        Kind::Int => Value::Integer(text.trim().parse().map_err(|_| bad())?),
        Kind::Float => Value::Float(text.trim().parse().map_err(|_| bad())?),
        Kind::Bool => match text.trim() {
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            _ => return Err(bad()),
        },
        Kind::List => Value::Array(
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()))
                .collect(),
        ),
    })
}

fn set_path(table: &mut Table, key: &str, value: Value) {
    let mut parts: Vec<&str> = key.split('.').collect();
    let Some(last) = parts.pop() else { return };
    let mut at = table;
    for part in parts {
        let entry = at
            .entry(part.to_owned())
            .or_insert_with(|| Value::Table(Table::new()));
        if !entry.is_table() {
            *entry = Value::Table(Table::new());
        }
        let Value::Table(next) = entry else { return };
        at = next;
    }
    at.insert(last.to_owned(), value);
}

fn get_path<'a>(table: &'a Table, key: &str) -> Option<&'a Value> {
    let mut parts = key.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.as_table()?.get(part)?;
    }
    Some(value)
}

/// Lays `over` onto `base`, key by key.
fn merge(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// Settings given on the command line, such as `--log-level`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Flags {
    pub(crate) log_level: Option<LogLevel>,
}

impl Config {
    /// Loads the config for `role`: the file at `explicit` (`--config`), else
    /// `KNOGGIN_CONFIG`, else the role's default file; then the environment and `flags`.
    pub(crate) fn load(
        env: &Env,
        role: Role,
        explicit: Option<&Path>,
        flags: &Flags,
    ) -> anyhow::Result<Self> {
        let (path, named) = match explicit.or(env.config.as_deref()) {
            Some(p) => (p.to_owned(), true),
            None => (default_file(env, role), false),
        };
        let read = if role == Role::Serve {
            // A user container reads no config file.
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        } else {
            std::fs::read_to_string(&path)
        };
        let mut table = match read {
            Ok(text) => text
                .parse::<Table>()
                .with_context(|| format!("config file {}", path.display()))?,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound && (!named || role == Role::Serve) =>
            {
                Table::new()
            }
            Err(e) => return Err(e).with_context(|| format!("config file {}", path.display())),
        };
        for secret in SECRETS {
            if get_path(&table, secret).is_some() {
                bail!(
                    "config file {}: `{secret}` is a secret and cannot be written in the file; \
                     set `{secret}_file` to a file that holds it, or {}",
                    path.display(),
                    env_name(secret)
                );
            }
        }
        let mut secrets = BTreeMap::new();
        for (name, value) in &env.vars {
            if name == "KNOGGIN_SOURCE_URL" {
                set_path(
                    &mut table,
                    "source_url",
                    Value::String(value.expose().clone()),
                );
            } else if let Some((key, kind)) = KEYS.iter().find(|(k, _)| env_name(k) == *name) {
                set_path(&mut table, key, convert(name, value.expose(), *kind)?);
            } else if let Some(key) = SECRETS.iter().find(|k| env_name(k) == *name) {
                secrets.insert(*key, value.clone());
            } else if name.starts_with("KNOGGIN_WRITER_ADMISSION__")
                || matches!(
                    name.as_str(),
                    "KNOGGIN_WRITER_ADMISSION"
                        | "KNOGGIN_INTERNAL__COMPATIBLE_SECRET"
                        | "KNOGGIN_INTERNAL__COMPATIBLE_SECRET_FILE"
                )
            {
                bail!("{name} is for hosted writer admission, which this build does not support");
            }
            // Any other name is not a setting and is ignored.
        }
        let mut over = Table::new();
        if let Some(level) = flags.log_level {
            over.insert(
                "log".into(),
                Value::Table(Table::try_from(Log {
                    level,
                    format: None,
                })?),
            );
        }
        merge(&mut table, over);
        let mut config: Self = Value::Table(table)
            .try_into()
            .with_context(|| format!("config file {}", path.display()))?;
        config.secrets = secrets;
        config.resolve(env, role);
        config.validate()?;
        Ok(config)
    }

    /// Fills in the defaults that depend on the role or the home folder.
    fn resolve(&mut self, env: &Env, role: Role) {
        let server = role.is_server();
        // The daemon opens no TCP port for agents unless `server.bind` asks for one.
        if server {
            self.server.bind.get_or_insert(SERVER_BIND);
        }
        // The storage cap is on by default on a server and off on the daemon.
        let stored = if server { STORED_BYTES_DEFAULT } else { 0 };
        self.limits.stored_bytes_per_user.get_or_insert(stored);
        self.limits
            .stored_bytes_per_shared_app
            .get_or_insert(STORED_BYTES_DEFAULT);
        self.auth.mode.get_or_insert(if server {
            AuthMode::Oauth
        } else {
            AuthMode::None
        });
        self.log.format.get_or_insert(if server {
            LogFormat::Json
        } else {
            LogFormat::Text
        });
        if server {
            self.metrics
                .bind
                .get_or_insert_with(|| "0.0.0.0:9091".into());
        } else {
            self.state.backend.get_or_insert(Backend::LocalFile);
        }
        let home = &env.home;
        if self.model.dir.as_os_str().is_empty() {
            self.model.dir = home.join("models");
        }
        if self.local.data_dir.as_os_str().is_empty() {
            self.local.data_dir = home.join("data");
        }
        if self.local.master_key_file.as_os_str().is_empty() {
            self.local.master_key_file = if env.home_set {
                home.join("master.key")
            } else {
                env.user_home.join(".config/knoggin/master.key")
            };
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.state.postgres_migrate.is_some() && self.state.backend != Some(Backend::Postgres) {
            bail!("state.postgres_migrate needs state.backend = \"postgres\"");
        }
        if self.state.dynamodb_initialize.is_some() && self.state.backend != Some(Backend::Dynamodb)
        {
            bail!("state.dynamodb_initialize needs state.backend = \"dynamodb\"");
        }
        let positive = |name: &str, v: f64| {
            if v.is_finite() && v > 0.0 {
                Ok(())
            } else {
                Err(anyhow!("{name} must be greater than 0"))
            }
        };
        let l = &self.limits;
        positive("limits.body_bytes", l.body_bytes as f64)?;
        positive("limits.request_timeout_ms", l.request_timeout_ms as f64)?;
        positive("limits.store_concurrency", f64::from(l.store_concurrency))?;
        for (name, v) in [
            ("limits.per_address_rps", l.per_address_rps),
            ("limits.per_address_burst", l.per_address_burst),
            ("limits.per_credential_rps", l.per_credential_rps),
            ("limits.per_credential_burst", l.per_credential_burst),
            ("limits.per_user_rps", l.per_user_rps),
            ("limits.per_user_burst", l.per_user_burst),
        ] {
            positive(name, v)?;
        }
        positive(
            "auth.session_max_days",
            f64::from(self.auth.session_max_days),
        )?;
        positive(
            "auth.session_idle_hours",
            f64::from(self.auth.session_idle_hours),
        )?;
        for (name, v) in [
            ("retention.days", self.retention.days),
            (
                "retention.soft_delete_days",
                self.retention.soft_delete_days,
            ),
            ("limits.key_max_days", self.limits.key_max_days),
        ] {
            if !(1..=3650).contains(&v) {
                bail!("{name} must be between 1 and 3650");
            }
        }
        for (name, v) in [
            ("limits.stored_bytes_per_user", l.stored_bytes_per_user),
            (
                "limits.stored_bytes_per_shared_app",
                l.stored_bytes_per_shared_app,
            ),
        ] {
            if v.is_some_and(|v| (1..1 << 20).contains(&v)) {
                bail!("{name} must be 0 or at least 1 MiB");
            }
        }
        if self.containers.max_per_user == 1 {
            bail!(
                "containers.max_per_user must be 0 or at least 2: 0 turns the bound off, and the \
                 smallest bound is 2, the user's own container and one app"
            );
        }
        let runtime = &self.containers.runtime;
        if !runtime.is_empty() {
            if runtime.len() > 64
                || !runtime
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                bail!(
                    "containers.runtime: {runtime:?} is not a runtime name (1 to 64 of A-Z, a-z, 0-9, '.', '_' and '-')"
                );
            }
            if self.launcher.kind == Some(LauncherKind::Ecs) {
                bail!(
                    "containers.runtime has no effect on ECS; choose user_compute in the AWS module instead"
                );
            }
        }
        if !(30..=1800).contains(&self.containers.start_seconds) {
            bail!("containers.start_seconds must be between 30 and 1800");
        }
        if self.launcher.kind == Some(LauncherKind::Kubernetes) {
            self.launcher.kubernetes.settings()?;
            if self
                .internal
                .router_url
                .as_deref()
                .is_none_or(str::is_empty)
            {
                bail!("internal.router_url must be set with launcher.kind = \"kubernetes\"");
            }
            check_runtime_class(runtime).map_err(|e| anyhow!(e))?;
        }
        if let Some(path) = &self.server.key_socket
            && !path.is_absolute()
        {
            bail!(
                "server.key_socket must be an absolute path, not {}",
                path.display()
            );
        }
        if let Some(bind) = self.metrics.bind.as_deref().filter(|b| !b.is_empty()) {
            bind.parse::<SocketAddr>()
                .map_err(|_| anyhow!("metrics.bind: {bind:?} is not an address and port"))?;
        }
        Ok(())
    }

    /// `limits.stored_bytes_per_user`, `None` when it is 0 (no cap).
    pub(crate) fn stored_bytes_per_user(&self) -> Option<u64> {
        self.limits.stored_bytes_per_user.filter(|v| *v > 0)
    }

    /// `limits.stored_bytes_per_shared_app`, `None` when it is 0 (no cap).
    pub(crate) fn stored_bytes_per_shared_app(&self) -> Option<u64> {
        self.limits.stored_bytes_per_shared_app.filter(|v| *v > 0)
    }

    /// The fixed listener's address: always set on a server role, and on the daemon only
    /// when `server.bind` turns its TCP listener on.
    pub(crate) fn bind(&self) -> Option<SocketAddr> {
        self.server.bind
    }

    /// `auth.mode` after the role's default.
    pub(crate) fn auth_mode(&self) -> AuthMode {
        self.auth.mode.unwrap_or(AuthMode::None)
    }

    /// The metrics listener, if it is on.
    pub(crate) fn metrics_bind(&self) -> Option<SocketAddr> {
        self.metrics.bind.as_deref()?.parse().ok()
    }

    /// Reads the secret `key` (one of [`SECRETS`]): its variable, else the file in
    /// `<key>_file`, trailing newline ignored. A server role refuses a file that group or
    /// others can write. `None` when neither is given.
    pub(crate) fn secret(
        &self,
        key: &str,
        role: Role,
    ) -> anyhow::Result<Option<Sensitive<String>>> {
        if let Some(v) = self.secrets.get(key) {
            return Ok(Some(v.clone()));
        }
        let Some(path) = self.secret_file(key) else {
            return Ok(None);
        };
        let meta =
            std::fs::metadata(&path).with_context(|| format!("{key}_file {}", path.display()))?;
        if role.is_server() && meta.mode() & 0o022 != 0 {
            bail!(
                "{key}_file {}: group or others can write it; make it writable by its owner only",
                path.display()
            );
        }
        let mut text = std::fs::read_to_string(&path)
            .with_context(|| format!("{key}_file {}", path.display()))?;
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        Ok(Some(Sensitive::new(text)))
    }

    fn secret_file(&self, key: &str) -> Option<PathBuf> {
        let table = Table::try_from(self).ok()?;
        get_path(&table, &format!("{key}_file"))?
            .as_str()
            .map(PathBuf::from)
    }

    /// Every effective value as `(dotted key, value)`, secrets as the text `[set]` or
    /// `[not set]`, for `knoggin config check`.
    pub(crate) fn effective(&self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        if let Ok(table) = Table::try_from(self) {
            flatten("", &table, &mut out);
        }
        for key in SECRETS {
            let set = self.secrets.contains_key(key) || self.secret_file(key).is_some();
            out.push((
                (*key).to_owned(),
                Value::String(if set { "[set]" } else { "[not set]" }.to_owned()),
            ));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

const SERVER_BIND: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::UNSPECIFIED,
    8080,
));

fn default_file(env: &Env, role: Role) -> PathBuf {
    let home = env.home.join("config.toml");
    match role {
        Role::Local => home,
        Role::Router | Role::Lifecycle | Role::Launcher => PathBuf::from(ETC_CONFIG),
        Role::Serve => PathBuf::new(),
        Role::Admin if Path::new(ETC_CONFIG).exists() => PathBuf::from(ETC_CONFIG),
        Role::Admin => home,
    }
}

fn flatten(prefix: &str, table: &Table, out: &mut Vec<(String, Value)>) {
    for (k, v) in table {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Table(t) => flatten(&key, t, out),
            other => out.push((key, other.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn env(dir: &Path, vars: &[(&str, &str)]) -> Env {
        let mut all: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        all.insert("HOME".into(), dir.display().to_string());
        all.insert("KNOGGIN_HOME".into(), dir.join("k").display().to_string());
        Env::from_vars(all, dir.to_owned()).unwrap()
    }

    fn file(dir: &Path, text: &str) -> PathBuf {
        let p = dir.join("c.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn load(
        dir: &Path,
        text: &str,
        vars: &[(&str, &str)],
        flags: &Flags,
    ) -> anyhow::Result<Config> {
        let p = file(dir, text);
        Config::load(&env(dir, vars), Role::Local, Some(&p), flags)
    }

    #[test]
    fn debug_names_no_person() {
        let d = tempfile::tempdir().unwrap();
        let c = load(
            d.path(),
            "[auth]\nallowed_emails = [\"mkr@example.com\"]\nadmin_subjects = [\"mkrsubject\"]\n",
            &[],
            &Flags::default(),
        )
        .unwrap();
        let shown = format!("{c:?}");
        assert!(!shown.contains("mkr"), "{shown}");
        assert!(shown.contains("allowed_emails: 1"), "{shown}");
        assert!(!shown.contains(&d.path().display().to_string()), "{shown}");
    }

    #[test]
    fn initialized_only_settings_use_normal_boolean_overrides_and_match_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        for (backend, setting, variable) in [
            (
                "postgres",
                "postgres_migrate",
                "KNOGGIN_STATE__POSTGRES_MIGRATE",
            ),
            (
                "dynamodb",
                "dynamodb_initialize",
                "KNOGGIN_STATE__DYNAMODB_INITIALIZE",
            ),
        ] {
            let config = load(
                dir.path(),
                &format!("[state]\nbackend = \"{backend}\"\n{setting} = true\n"),
                &[(variable, "false")],
                &Flags::default(),
            )
            .unwrap();
            assert!(
                config
                    .effective()
                    .contains(&(format!("state.{setting}"), Value::Boolean(false)))
            );
            let error =
                load(dir.path(), "", &[(variable, "false")], &Flags::default()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("state.{setting} needs state.backend"))
            );
        }
    }

    #[test]
    fn writer_admission_environment_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for variable in [
            "KNOGGIN_WRITER_ADMISSION__ENDPOINT",
            "KNOGGIN_INTERNAL__COMPATIBLE_SECRET_FILE",
        ] {
            let error =
                load(dir.path(), "", &[(variable, "/fixture")], &Flags::default()).unwrap_err();
            assert!(error.to_string().contains(variable));
            assert!(error.to_string().contains("this build does not support"));
        }
    }

    #[test]
    fn each_layer_overrides_the_one_below() {
        let d = tempfile::tempdir().unwrap();
        let c = load(d.path(), "", &[], &Flags::default()).unwrap();
        assert_eq!(c.log.level, LogLevel::Info);
        assert_eq!(c.bind(), None);
        let c = load(
            d.path(),
            "[log]\nlevel = \"warn\"\n",
            &[],
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(c.log.level, LogLevel::Warn);
        let vars = [
            ("KNOGGIN_LOG__LEVEL", "error"),
            ("KNOGGIN_AUTH__ALLOWED_EMAILS", "a@x, b@y"),
        ];
        let c = load(
            d.path(),
            "[log]\nlevel = \"warn\"\n",
            &vars,
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(c.log.level, LogLevel::Error);
        assert_eq!(c.auth.allowed_emails, ["a@x", "b@y"]);
        let flags = Flags {
            log_level: Some(LogLevel::Debug),
        };
        let c = load(d.path(), "[log]\nlevel = \"warn\"\n", &vars, &flags).unwrap();
        assert_eq!(c.log.level, LogLevel::Debug);
        let c = load(
            d.path(),
            "",
            &[("KNOGGIN_SOURCE_URL", "https://x.example/src")],
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(c.source_url, "https://x.example/src");
    }

    #[test]
    fn the_local_role_has_no_tcp_listener_by_default() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        let c = load(d.path(), "", &[], &f).unwrap();
        assert_eq!(c.bind(), None);
        assert_eq!(c.server.key_socket, None);
        assert!(
            !c.effective().iter().any(|(k, _)| k == "server.bind"),
            "{:?}",
            c.effective()
        );
        // A loopback address turns it on, from the file or the environment.
        let c = load(d.path(), "[server]\nbind = \"127.0.0.1:7690\"\n", &[], &f).unwrap();
        assert_eq!(
            c.bind().map(|b| b.to_string()).as_deref(),
            Some("127.0.0.1:7690")
        );
        let vars = [
            ("KNOGGIN_SERVER__BIND", "[::1]:7691"),
            ("KNOGGIN_SERVER__KEY_SOCKET", "/var/lib/knoggin/me/key.sock"),
        ];
        let c = load(d.path(), "", &vars, &f).unwrap();
        assert_eq!(
            c.bind().map(|b| b.to_string()).as_deref(),
            Some("[::1]:7691")
        );
        assert_eq!(
            c.server.key_socket.as_deref(),
            Some(Path::new("/var/lib/knoggin/me/key.sock"))
        );
        let e = load(
            d.path(),
            "[server]\nkey_socket = \"run/key.sock\"\n",
            &[],
            &f,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            e.contains("server.key_socket must be an absolute path"),
            "{e}"
        );
    }

    #[test]
    fn a_server_role_keeps_its_bind_default() {
        let d = tempfile::tempdir().unwrap();
        let p = file(d.path(), "");
        for role in [Role::Router, Role::Lifecycle, Role::Launcher, Role::Admin] {
            let c = Config::load(&env(d.path(), &[]), role, Some(&p), &Flags::default()).unwrap();
            assert_eq!(
                c.bind().map(|b| b.to_string()).as_deref(),
                Some("0.0.0.0:8080"),
                "{role:?}"
            );
        }
        let vars = [("KNOGGIN_SERVER__BIND", "0.0.0.0:9000")];
        let c = Config::load(
            &env(d.path(), &vars),
            Role::Router,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(
            c.bind().map(|b| b.to_string()).as_deref(),
            Some("0.0.0.0:9000")
        );
    }

    #[test]
    fn the_router_may_delete_only_when_the_setting_says_so() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        let c = load(d.path(), "", &[], &f).unwrap();
        assert!(!c.storage.router_may_delete);
        let vars = [("KNOGGIN_STORAGE__ROUTER_MAY_DELETE", "true")];
        assert!(
            load(d.path(), "", &vars, &f)
                .unwrap()
                .storage
                .router_may_delete
        );
        let c = load(d.path(), "[storage]\nrouter_may_delete = true\n", &[], &f).unwrap();
        assert!(c.storage.router_may_delete);
    }

    #[test]
    fn the_longest_key_lifetime_is_365_days_unless_set_within_1_to_3650() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        assert_eq!(
            load(d.path(), "", &[], &f).unwrap().limits.key_max_days,
            365
        );
        for ok in [1, 30, 3650] {
            let c = load(
                d.path(),
                &format!("[limits]\nkey_max_days = {ok}\n"),
                &[],
                &f,
            )
            .unwrap();
            assert_eq!(c.limits.key_max_days, ok);
        }
        let vars = [("KNOGGIN_LIMITS__KEY_MAX_DAYS", "30")];
        assert_eq!(
            load(d.path(), "", &vars, &f).unwrap().limits.key_max_days,
            30
        );
        for bad in ["0", "3651"] {
            let e = load(d.path(), "", &[("KNOGGIN_LIMITS__KEY_MAX_DAYS", bad)], &f).unwrap_err();
            assert!(
                format!("{e:#}").contains("limits.key_max_days must be between 1 and 3650"),
                "{bad}: {e:#}"
            );
        }
    }

    #[test]
    fn the_workos_api_key_is_a_secret_read_from_its_file() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        let c = load(d.path(), "", &[], &f).unwrap();
        assert!(
            c.secret("auth.workos_api_key", Role::Router)
                .unwrap()
                .is_none()
        );
        assert_eq!(c.auth.workos_api_url, "https://api.workos.com");
        assert!(load(d.path(), "[auth]\nworkos_api_key = \"sk\"\n", &[], &f).is_err());
        let key = d.path().join("workos");
        std::fs::write(&key, "sk_test_marker\n").unwrap();
        let text = format!("[auth]\nworkos_api_key_file = \"{}\"\n", key.display());
        let c = load(d.path(), &text, &[], &f).unwrap();
        let secret = c
            .secret("auth.workos_api_key", Role::Router)
            .unwrap()
            .unwrap();
        assert_eq!(secret.expose(), "sk_test_marker");
        assert!(!format!("{c:?}").contains("sk_test_marker"));
        let vars = [("KNOGGIN_AUTH__WORKOS_API_URL", "http://127.0.0.1:1")];
        assert_eq!(
            load(d.path(), "", &vars, &f).unwrap().auth.workos_api_url,
            "http://127.0.0.1:1"
        );
    }

    #[test]
    fn open_sign_up_is_off_unless_set() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        assert!(!load(d.path(), "", &[], &f).unwrap().auth.open_sign_up);
        let c = load(d.path(), "[auth]\nopen_sign_up = true\n", &[], &f).unwrap();
        assert!(c.auth.open_sign_up);
        let vars = [("KNOGGIN_AUTH__OPEN_SIGN_UP", "true")];
        assert!(load(d.path(), "", &vars, &f).unwrap().auth.open_sign_up);
        assert!(load(d.path(), "", &[("KNOGGIN_AUTH__OPEN_SIGN_UP", "maybe")], &f).is_err());
    }

    #[test]
    fn the_container_runtime_is_empty_unless_set_and_refused_on_ecs() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        assert_eq!(load(d.path(), "", &[], &f).unwrap().containers.runtime, "");
        let vars = [("KNOGGIN_CONTAINERS__RUNTIME", "")];
        assert_eq!(
            load(d.path(), "", &vars, &f).unwrap().containers.runtime,
            ""
        );
        let vars = [("KNOGGIN_CONTAINERS__RUNTIME", "runsc")];
        let c = load(d.path(), "", &vars, &f).unwrap();
        assert_eq!(c.containers.runtime, "runsc");
        let c = load(
            d.path(),
            "[containers]\nruntime = \"kata-qemu.v2_x\"\n",
            &[],
            &f,
        )
        .unwrap();
        assert_eq!(c.containers.runtime, "kata-qemu.v2_x");
        let long = "a".repeat(65);
        for bad in ["run sc", "runsc;rm", "rünsc", "a/b", long.as_str()] {
            let e = load(d.path(), "", &[("KNOGGIN_CONTAINERS__RUNTIME", bad)], &f).unwrap_err();
            assert!(
                format!("{e:#}").contains("is not a runtime name"),
                "{bad}: {e:#}"
            );
        }
        let max = "a".repeat(64);
        let vars = [("KNOGGIN_CONTAINERS__RUNTIME", max.as_str())];
        assert!(load(d.path(), "", &vars, &f).is_ok());
        let ecs = "[launcher]\nkind = \"ecs\"\n[containers]\nruntime = \"runsc\"\n";
        let e = load(d.path(), ecs, &[], &f).unwrap_err();
        assert!(
            format!("{e:#}").contains(
                "containers.runtime has no effect on ECS; choose user_compute in the AWS module instead"
            ),
            "{e:#}"
        );
        assert!(load(d.path(), "[launcher]\nkind = \"ecs\"\n", &[], &f).is_ok());
    }

    const IMAGE: &str = "ghcr.io/knoggin-memory/knoggin@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn the_kubernetes_launcher_takes_every_setting_from_the_file_or_the_environment() {
        use knoggin_server::settings::{NodeLabel, Toleration};
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        // The least: the namespace, the image and the router's address.
        let least = format!(
            "[launcher]\nkind = \"kubernetes\"\n[launcher.kubernetes]\nnamespace = \"users\"\n\
             image = \"{IMAGE}\"\n[internal]\nrouter_url = \"https://knoggin-internal.k.svc:8443\"\n"
        );
        let c = load(d.path(), &least, &[], &f).unwrap();
        assert_eq!(c.launcher.kind, Some(LauncherKind::Kubernetes));
        let k = c.launcher.kubernetes.settings().unwrap();
        assert_eq!(
            (k.namespace.as_str(), k.instance.as_str(), k.image.as_str()),
            ("users", "knoggin", IMAGE)
        );
        assert_eq!(k.service_account, "knoggin-user");
        assert_eq!((k.cpu_request_millis, k.cpu_limit_millis), (100, 1000));
        assert_eq!(k.priority_class, None);
        assert!(k.node_selector.is_empty() && k.tolerations.is_empty());
        assert!(k.image_pull_secrets.is_empty());
        assert!(k.host_users && !k.read_nodes);
        assert_eq!(c.containers.start_seconds, 120);
        assert_eq!(c.containers.runtime, "");

        let label = |k: &str, v: &str| NodeLabel {
            key: k.into(),
            value: v.into(),
        };
        let taint = |k: &str, v: Option<&str>, e: &str| Toleration {
            key: k.into(),
            value: v.map(Into::into),
            effect: e.into(),
        };
        let check = |c: &Config| {
            let k = c.launcher.kubernetes.settings().unwrap();
            assert_eq!(
                (k.namespace.as_str(), k.instance.as_str()),
                ("knoggin-users", "blue")
            );
            assert_eq!(k.service_account, "store");
            assert_eq!((k.cpu_request_millis, k.cpu_limit_millis), (250, 2000));
            assert_eq!(k.priority_class.as_deref(), Some("knoggin-users"));
            assert_eq!(
                k.node_selector,
                vec![label("pool", "users"), label("zone", "")]
            );
            assert_eq!(
                k.tolerations,
                vec![
                    taint("dedicated", Some("knoggin"), "NoSchedule"),
                    taint("spot", None, "NoExecute"),
                ]
            );
            assert_eq!(k.image_pull_secrets, vec!["ghcr".to_owned()]);
            assert!(!k.host_users && k.read_nodes);
            assert_eq!(c.containers.start_seconds, 300);
            assert_eq!(c.containers.runtime, "gvisor");
        };
        let file = format!(
            "[launcher]\nkind = \"kubernetes\"\n[launcher.kubernetes]\n\
             namespace = \"knoggin-users\"\ninstance = \"blue\"\nimage = \"{IMAGE}\"\n\
             service_account = \"store\"\ncpu_request_millis = 250\ncpu_limit_millis = 2000\n\
             priority_class = \"knoggin-users\"\nnode_selector = [\"pool=users\", \"zone=\"]\n\
             tolerations = [\"dedicated=knoggin:NoSchedule\", \"spot:NoExecute\"]\n\
             image_pull_secrets = [\"ghcr\"]\nhost_users = false\nread_nodes = true\n\
             [containers]\nstart_seconds = 300\nruntime = \"gvisor\"\n\
             [internal]\nrouter_url = \"https://knoggin-internal.k.svc:8443\"\n"
        );
        check(&load(d.path(), &file, &[], &f).unwrap());
        let vars = [
            ("KNOGGIN_LAUNCHER__KIND", "kubernetes"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__NAMESPACE", "knoggin-users"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__INSTANCE", "blue"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__IMAGE", IMAGE),
            ("KNOGGIN_LAUNCHER__KUBERNETES__SERVICE_ACCOUNT", "store"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__CPU_REQUEST_MILLIS", "250"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__CPU_LIMIT_MILLIS", "2000"),
            (
                "KNOGGIN_LAUNCHER__KUBERNETES__PRIORITY_CLASS",
                "knoggin-users",
            ),
            (
                "KNOGGIN_LAUNCHER__KUBERNETES__NODE_SELECTOR",
                "pool=users, zone=",
            ),
            (
                "KNOGGIN_LAUNCHER__KUBERNETES__TOLERATIONS",
                "dedicated=knoggin:NoSchedule,spot:NoExecute",
            ),
            ("KNOGGIN_LAUNCHER__KUBERNETES__IMAGE_PULL_SECRETS", "ghcr"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__HOST_USERS", "false"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__READ_NODES", "true"),
            ("KNOGGIN_CONTAINERS__START_SECONDS", "300"),
            ("KNOGGIN_CONTAINERS__RUNTIME", "gvisor"),
            (
                "KNOGGIN_INTERNAL__ROUTER_URL",
                "https://knoggin-internal.k.svc:8443",
            ),
        ];
        check(&load(d.path(), "", &vars, &f).unwrap());
        // An empty priority class is none.
        let vars = [("KNOGGIN_LAUNCHER__KUBERNETES__PRIORITY_CLASS", "")];
        let c = load(d.path(), &least, &vars, &f).unwrap();
        assert_eq!(
            c.launcher.kubernetes.settings().unwrap().priority_class,
            None
        );
    }

    #[test]
    fn the_kubernetes_launcher_refuses_each_bad_setting_with_its_text() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        let base = [
            ("KNOGGIN_LAUNCHER__KIND", "kubernetes"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__NAMESPACE", "users"),
            ("KNOGGIN_LAUNCHER__KUBERNETES__IMAGE", IMAGE),
            ("KNOGGIN_INTERNAL__ROUTER_URL", "https://r.k.svc:8443"),
        ];
        assert!(load(d.path(), "", &base, &f).is_ok());
        let refused = |change: &[(&str, &str)], text: &str| {
            let mut vars: BTreeMap<&str, &str> = base.iter().copied().collect();
            for &(k, v) in change {
                vars.insert(k, v);
            }
            let vars: Vec<(&str, &str)> = vars.into_iter().collect();
            let e = load(d.path(), "", &vars, &f).unwrap_err();
            assert_eq!(format!("{e:#}"), text, "{change:?}");
        };
        refused(
            &[("KNOGGIN_LAUNCHER__KUBERNETES__NAMESPACE", "")],
            "launcher.kubernetes.namespace must be set",
        );
        let tagged = IMAGE.split_once('@').unwrap().0.to_owned() + ":0.1.0";
        let short = &IMAGE[..IMAGE.len() - 1];
        for image in ["", tagged.as_str(), short] {
            refused(
                &[("KNOGGIN_LAUNCHER__KUBERNETES__IMAGE", image)],
                "launcher.kubernetes.image must be <repository>@sha256:<64 hex digits>",
            );
        }
        refused(
            &[
                ("KNOGGIN_LAUNCHER__KUBERNETES__CPU_REQUEST_MILLIS", "500"),
                ("KNOGGIN_LAUNCHER__KUBERNETES__CPU_LIMIT_MILLIS", "400"),
            ],
            "launcher.kubernetes.cpu_limit_millis must be at least cpu_request_millis",
        );
        refused(
            &[("KNOGGIN_LAUNCHER__KUBERNETES__CPU_LIMIT_MILLIS", "16001")],
            "launcher.kubernetes.cpu_limit_millis must be between 10 and 16000",
        );
        for item in ["dedicated", "dedicated=knoggin:Never", "=x:NoSchedule"] {
            refused(
                &[("KNOGGIN_LAUNCHER__KUBERNETES__TOLERATIONS", item)],
                &format!(
                    "launcher.kubernetes.tolerations: {item:?} is not key=value:Effect or key:Effect"
                ),
            );
        }
        for item in ["pool", "=users", "a=b=c"] {
            refused(
                &[("KNOGGIN_LAUNCHER__KUBERNETES__NODE_SELECTOR", item)],
                &format!("launcher.kubernetes.node_selector: {item:?} is not key=value"),
            );
        }
        refused(
            &[("KNOGGIN_INTERNAL__ROUTER_URL", "")],
            "internal.router_url must be set with launcher.kind = \"kubernetes\"",
        );
        for runtime in ["runsc.v2", "Gvisor", "kata_qemu"] {
            refused(
                &[("KNOGGIN_CONTAINERS__RUNTIME", runtime)],
                &format!(
                    "containers.runtime: {runtime:?} is not a RuntimeClass name (a DNS label: up \
                     to 63 of a-z, 0-9 and '-', starting and ending with a letter or digit)"
                ),
            );
        }
        let vars = [
            base.as_slice(),
            &[("KNOGGIN_CONTAINERS__RUNTIME", "kata-qemu")],
        ]
        .concat();
        assert!(load(d.path(), "", &vars, &f).is_ok());
        // The settings are read only for this launcher.
        assert!(load(d.path(), "[launcher.kubernetes]\nimage = \"x\"\n", &[], &f).is_ok());
        // `containers.start_seconds` holds on every launcher.
        for bad in ["29", "1801"] {
            let e = load(
                d.path(),
                "",
                &[("KNOGGIN_CONTAINERS__START_SECONDS", bad)],
                &f,
            )
            .unwrap_err();
            assert_eq!(
                format!("{e:#}"),
                "containers.start_seconds must be between 30 and 1800"
            );
        }
        for good in ["30", "1800"] {
            let vars = [("KNOGGIN_CONTAINERS__START_SECONDS", good)];
            assert!(load(d.path(), "", &vars, &f).is_ok(), "{good}");
        }
    }

    #[test]
    fn unknown_keys_wrong_types_bad_values_and_plain_secrets_are_errors() {
        let d = tempfile::tempdir().unwrap();
        let f = Flags::default();
        let e = load(d.path(), "[log]\nlevle = \"warn\"\n", &[], &f).unwrap_err();
        assert!(format!("{e:#}").contains("levle"), "{e:#}");
        let e = load(d.path(), "[nonsense]\n", &[], &f).unwrap_err();
        assert!(format!("{e:#}").contains("nonsense"), "{e:#}");
        let e = load(d.path(), "[limits]\nbody_bytes = \"big\"\n", &[], &f).unwrap_err();
        assert!(format!("{e:#}").contains("body_bytes"), "{e:#}");
        assert!(load(d.path(), "[retention]\ndays = 0\n", &[], &f).is_err());
        assert!(load(d.path(), "[log]\nlevel = \"loud\"\n", &[], &f).is_err());
        assert!(load(d.path(), "", &[("KNOGGIN_LIMITS__BODY_BYTES", "x")], &f).is_err());
        let e = load(d.path(), "[auth]\nweb_client_secret = \"s\"\n", &[], &f).unwrap_err();
        assert!(
            format!("{e:#}").contains("auth.web_client_secret_file"),
            "{e:#}"
        );
        assert!(
            load(
                d.path(),
                "[auth]\nweb_client_secret_file = \"/x\"\n",
                &[],
                &f
            )
            .is_ok()
        );
    }

    #[test]
    fn an_unknown_variable_is_ignored_and_a_missing_named_file_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let vars = [("KNOGGIN_NOPE__THING", "1"), ("KNOGGIN_WHATEVER", "x")];
        assert!(load(d.path(), "", &vars, &Flags::default()).is_ok());
        let e = env(d.path(), &[]);
        assert!(
            Config::load(
                &e,
                Role::Local,
                Some(&d.path().join("missing.toml")),
                &Flags::default()
            )
            .is_err()
        );
        // The default file may be missing.
        assert!(Config::load(&e, Role::Local, None, &Flags::default()).is_ok());
    }

    #[test]
    fn containers_per_user_is_off_or_at_least_two() {
        let d = tempfile::tempdir().unwrap();
        let p = file(d.path(), "");
        for role in [Role::Router, Role::Lifecycle, Role::Launcher] {
            let load = |value: &str| {
                Config::load(
                    &env(d.path(), &[("KNOGGIN_CONTAINERS__MAX_PER_USER", value)]),
                    role,
                    Some(&p),
                    &Flags::default(),
                )
            };
            let e = load("1").err().unwrap().to_string();
            assert!(
                e.contains("containers.max_per_user") && e.contains("0 turns the bound off"),
                "{e}"
            );
            for ok in ["0", "2", "6"] {
                assert_eq!(
                    load(ok).unwrap().containers.max_per_user.to_string(),
                    ok,
                    "{role:?}"
                );
            }
        }
        let c = Config::load(
            &env(d.path(), &[]),
            Role::Router,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(c.containers.max_per_user, 6);
    }

    #[test]
    fn the_storage_caps_are_on_for_a_server_off_locally_and_at_least_one_mib() {
        let d = tempfile::tempdir().unwrap();
        let p = file(d.path(), "");
        let load = |role: Role, vars: &[(&str, &str)]| {
            Config::load(&env(d.path(), vars), role, Some(&p), &Flags::default())
        };
        let local = load(Role::Local, &[]).unwrap();
        assert_eq!(local.stored_bytes_per_user(), None);
        let router = load(Role::Router, &[]).unwrap();
        assert_eq!(router.stored_bytes_per_user(), Some(256 << 20));
        assert_eq!(router.stored_bytes_per_shared_app(), Some(256 << 20));
        assert_eq!(router.limits.shared_apps_per_user, 5);
        let set = load(
            Role::Local,
            &[
                ("KNOGGIN_LIMITS__STORED_BYTES_PER_USER", "1048576"),
                ("KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP", "0"),
                ("KNOGGIN_LIMITS__SHARED_APPS_PER_USER", "0"),
            ],
        )
        .unwrap();
        assert_eq!(set.limits.shared_apps_per_user, 0, "0 turns sharing off");
        assert_eq!(set.stored_bytes_per_user(), Some(1 << 20));
        assert_eq!(set.stored_bytes_per_shared_app(), None, "0 is no cap");
        let off = load(
            Role::Router,
            &[("KNOGGIN_LIMITS__STORED_BYTES_PER_USER", "0")],
        )
        .unwrap();
        assert_eq!(off.stored_bytes_per_user(), None);
        for name in [
            "KNOGGIN_LIMITS__STORED_BYTES_PER_USER",
            "KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP",
        ] {
            for bad in ["1", "1048575"] {
                let e = load(Role::Router, &[(name, bad)])
                    .err()
                    .unwrap()
                    .to_string();
                assert!(e.contains("must be 0 or at least 1 MiB"), "{e}");
            }
        }
    }

    #[test]
    fn server_roles_take_their_own_defaults() {
        let d = tempfile::tempdir().unwrap();
        let p = file(d.path(), "");
        let c = Config::load(
            &env(d.path(), &[]),
            Role::Router,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(
            c.bind().map(|b| b.to_string()).as_deref(),
            Some("0.0.0.0:8080")
        );
        assert_eq!(c.auth_mode(), AuthMode::Oauth);
        assert_eq!(c.log.format, Some(LogFormat::Json));
        assert_eq!(
            c.metrics_bind().map(|a| a.to_string()).as_deref(),
            Some("0.0.0.0:9091")
        );
        assert_eq!(c.state.backend, None);
        assert!(c.state.postgres_migrate.is_none());
        assert!(c.state.dynamodb_initialize.is_none());
        let c = Config::load(
            &env(d.path(), &[]),
            Role::Local,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(c.metrics_bind(), None);
        assert_eq!(c.state.backend, Some(Backend::LocalFile));
        assert_eq!(c.local.master_key_file, d.path().join("k/master.key"));
    }

    #[test]
    fn secret_files_follow_the_server_rule_and_check_prints_no_secret() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("secret");
        std::fs::write(&s, "hunter2-marker\n").unwrap();
        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o644)).unwrap();
        let text = format!("[internal]\nsecret_file = \"{}\"\n", s.display());
        let p = file(d.path(), &text);
        let c = Config::load(
            &env(d.path(), &[]),
            Role::Router,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(
            c.secret("internal.secret", Role::Router)
                .unwrap()
                .unwrap()
                .expose(),
            "hunter2-marker"
        );
        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(c.secret("internal.secret", Role::Router).is_err());
        // The local daemon does not apply the server rule to these.
        assert!(c.secret("internal.secret", Role::Local).is_ok());
        let vars = [("KNOGGIN_AUTH__WEB_CLIENT_SECRET", "env-marker")];
        let c = Config::load(
            &env(d.path(), &vars),
            Role::Router,
            Some(&p),
            &Flags::default(),
        )
        .unwrap();
        assert_eq!(
            c.secret("auth.web_client_secret", Role::Router)
                .unwrap()
                .unwrap()
                .expose(),
            "env-marker"
        );
        let shown = format!("{:?}", c.effective());
        assert!(!shown.contains("marker"), "{shown}");
        assert!(
            shown.contains("\"auth.web_client_secret\", String(\"[set]\")"),
            "{shown}"
        );
        assert!(
            shown.contains("\"state.postgres_url\", String(\"[not set]\")"),
            "{shown}"
        );
    }

    #[test]
    fn test_mode_takes_only_the_value_1() {
        let d = tempfile::tempdir().unwrap();
        assert!(env(d.path(), &[("KNOGGIN_TEST_MODE", "1")]).test_mode);
        assert!(!env(d.path(), &[]).test_mode);
        for bad in ["", "0", "true", "yes"] {
            let mut vars = BTreeMap::new();
            vars.insert("HOME".to_owned(), "/x".to_owned());
            vars.insert("KNOGGIN_TEST_MODE".to_owned(), bad.to_owned());
            assert!(Env::from_vars(vars, d.path().into()).is_err(), "{bad:?}");
        }
    }
}
