// SPDX-License-Identifier: AGPL-3.0-only
//! The command tree and every command's output. Output for people goes to standard output, logs and
//! errors to standard error; `--json` prints the route's body unchanged, or one flat object.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::io::{BufRead, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use http::Method;
use knoggin_core::transfer::OnConflict;
use serde_json::{Value, json};

use crate::bridge::{self, Bridge, Target, ToolSet};
use crate::client::{Client, EXIT_LOCKED, EXIT_UNREACHABLE, Failure};
use crate::config::{Config, Env, Flags, Home, LauncherKind, LogLevel, Role};
use crate::logging::{self, Sink};
use crate::{daemon, keys, model, transfer};

/// Knoggin: a memory server for AI agents.
#[derive(Debug, Parser)]
#[command(name = "knoggin", version, about, propagate_version = true)]
pub(crate) struct Cli {
    /// The config file (default `~/.knoggin/config.toml`).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// `error`, `warn`, `info`, `debug` or `trace`.
    #[arg(long, global = true, value_enum, value_name = "LEVEL")]
    log_level: Option<LogLevel>,
    /// Print data as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the local daemon in the foreground.
    Daemon {
        /// Start in a session of its own (what `knoggin start` asks for).
        #[arg(long, hide = true)]
        new_session: bool,
    },
    /// Start the daemon detached, if it is not running.
    Start,
    /// Stop the daemon and wait for a clean exit.
    Stop,
    /// Show the daemon, the model, the master-key source and each store.
    Status,
    /// Open the web UI with a one-time code.
    Open {
        /// Only print the address.
        #[arg(long)]
        print_url: bool,
    },
    /// The stdio MCP bridge.
    Mcp {
        /// `full` (/mcp) or `plugin` (/mcp/plugin).
        #[arg(long, value_enum, default_value = "full")]
        tool_set: ToolSet,
        /// A remote server's MCP address; needs KNOGGIN_API_KEY.
        #[arg(long)]
        url: Option<String>,
        /// The absolute path of another account's key-only socket; needs KNOGGIN_API_KEY.
        #[arg(long, conflicts_with = "url")]
        socket: Option<PathBuf>,
    },
    /// Manage apps.
    #[command(subcommand)]
    Apps(AppsCommand),
    /// Manage a store's API keys.
    #[command(subcommand)]
    Keys(KeysCommand),
    /// A store's snapshots: list them, take one now, keep, rename or delete one.
    #[command(subcommand)]
    Snapshots(SnapshotsCommand),
    /// Restore a store to one of its snapshots, or undo or cancel its restore.
    Restore(RestoreArgs),
    /// Write a store as an export file.
    Export {
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Read an export file into a store, or `import recalld <dir>`.
    Import(ImportArgs),
    /// Wait until the store's embedding queue is empty.
    Reembed {
        #[arg(long)]
        app: Option<String>,
    },
    /// Back up, restore or rotate the local master key (daemon stopped).
    #[command(subcommand)]
    Key(KeyCommand),
    /// Download or re-check the model files.
    #[command(subcommand)]
    Model(ModelCommand),
    /// The local state file.
    #[command(subcommand)]
    State(StateCommand),
    /// Validate and print the config.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Call `/readyz` and exit 0 or 1.
    Healthcheck {
        /// An http address to call instead of the local daemon's socket.
        #[arg(long)]
        url: Option<String>,
    },
    /// Recovery tools that also work on a local install.
    #[command(subcommand)]
    Admin(AdminCommand),
    /// Run the router (server).
    Router,
    /// Run inside a user container; reads its settings from the environment only.
    Serve,
    /// Run the lifecycle pass once, or with `--every 10m` forever (server).
    Lifecycle {
        /// Repeat after this long: a whole number followed by s, m or h.
        #[arg(long, value_parser = crate::server::parse_every)]
        every: Option<Duration>,
    },
    /// Run the launcher service (one host only).
    Launcher,
    /// A small identity provider for tests; needs test mode. Never for real users.
    TestIssuer {
        /// The address to listen on.
        #[arg(long)]
        bind: std::net::SocketAddr,
        /// The issuer URL it names itself by.
        #[arg(long)]
        issuer_url: String,
    },
}

#[derive(Debug, Subcommand)]
enum AppsCommand {
    List,
    Create {
        name: String,
        /// Serve the app from a container of its own (a Knoggin server only).
        #[arg(long)]
        isolated: bool,
    },
    /// Serve an app from a container of its own, or with `--off` from its owner's again (a
    /// Knoggin server only).
    Isolate {
        name: String,
        #[arg(long)]
        off: bool,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum KeysCommand {
    List {
        #[arg(long)]
        app: Option<String>,
    },
    Create {
        #[arg(long)]
        app: Option<String>,
        #[arg(long, default_value = "cli")]
        name: String,
        #[arg(long)]
        read_only: bool,
        /// Days until the key stops working: from 1 up to the server's maximum (365 unless
        /// the operator changed it); 90 by default.
        #[arg(long, value_name = "N")]
        expires_days: Option<u32>,
    },
    Revoke {
        key_id: String,
        #[arg(long)]
        app: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SnapshotsCommand {
    List {
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
    },
    /// Save the store now if it changed, and mark its newest snapshot manual.
    Now {
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        note: Option<String>,
        /// Also keep it until you release it.
        #[arg(long)]
        keep: bool,
        /// On a local install, write a standalone full copy.
        #[arg(long)]
        full: bool,
    },
    /// Keep a snapshot until you release it.
    Keep {
        id: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
    },
    /// Stop keeping a snapshot.
    Release {
        id: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
    },
    /// Set a snapshot's name or note; an empty name goes back to the default.
    Rename {
        id: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Delete a snapshot in 24 hours; `undelete` takes it back until then.
    Delete {
        id: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long, conflicts_with = "app")]
        all: bool,
    },
    Undelete {
        id: String,
        #[arg(long)]
        app: Option<String>,
    },
}

#[derive(Debug, Args)]
struct RestoreArgs {
    /// The snapshot to go back to (`knoggin snapshots list` shows them).
    #[arg(conflicts_with_all = ["at", "ago", "undo", "cancel"])]
    id: Option<String>,
    /// The newest snapshot at or before this time: RFC 3339, or `YYYY-MM-DD HH:MM` in this
    /// machine's time zone.
    #[arg(long, conflicts_with_all = ["ago", "undo", "cancel"])]
    at: Option<String>,
    /// The newest snapshot at least this long ago: a whole number and m, h or d.
    #[arg(long, conflicts_with_all = ["undo", "cancel"])]
    ago: Option<String>,
    /// Undo the store's last restore.
    #[arg(long, conflicts_with = "cancel")]
    undo: bool,
    /// Cancel a restore that is not finished.
    #[arg(long)]
    cancel: bool,
    #[arg(long)]
    app: Option<String>,
    #[arg(long, conflicts_with_all = ["app", "cancel"])]
    all: bool,
    /// Show what would be restored, and restore nothing.
    #[arg(long, conflicts_with_all = ["undo", "cancel"])]
    dry_run: bool,
    /// Do not ask.
    #[arg(long)]
    yes: bool,
    /// Go ahead when the snapshot is from before a forget: the forgotten memories come back.
    #[arg(long)]
    undo_forgets: bool,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct ImportArgs {
    #[command(subcommand)]
    source: Option<ImportSource>,
    /// The export file. A file named `recalld` must be given as `./recalld`.
    #[arg(required = true)]
    file: Option<PathBuf>,
    #[arg(long)]
    app: Option<String>,
    #[arg(long, value_enum, default_value = "skip")]
    on_conflict: Conflict,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Conflict {
    Skip,
    Error,
}

#[derive(Debug, Subcommand)]
enum ImportSource {
    /// Import a stopped recalld data directory.
    Recalld {
        dir: PathBuf,
        #[arg(long)]
        app: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum KeyCommand {
    Export {
        #[arg(long)]
        out: PathBuf,
    },
    Import {
        file: PathBuf,
    },
    Rotate,
    /// Make a new key set file, mode 0600: a master key, or on one host the state key.
    Generate {
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum ModelCommand {
    Fetch {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Verify,
}

#[derive(Debug, Subcommand)]
enum StateCommand {
    /// Move an unreadable newest state file aside (daemon stopped).
    UsePrevious {
        /// Do not ask.
        #[arg(long)]
        yes: bool,
    },
    /// Accept a state file older than the newest one this machine has seen, such as a
    /// restored backup (daemon stopped).
    AcceptRestore {
        /// Do not ask.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    Check {
        #[arg(long, value_enum, default_value = "local")]
        role: Role,
    },
}

#[derive(Debug, Subcommand)]
enum AdminCommand {
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
    /// Check the state database, the key provider and the bucket.
    Selftest,
    /// List a store's snapshots.
    #[command(group = clap::ArgGroup::new("scope").required(true).args(["store", "user", "all"]))]
    Snapshots {
        #[arg(long)]
        store: Option<String>,
        #[arg(long)]
        user: Option<uuid::Uuid>,
        #[arg(long)]
        all: bool,
    },
    /// Request a hosted full copy (unavailable in this release).
    FullCopy {
        #[arg(long)]
        store: Option<String>,
    },
    /// Restore a store from one of its snapshots, undo its last restore, or cancel a
    /// restore. Not held to the store's restore rate.
    #[command(group = clap::ArgGroup::new("what").required(true).args(["snapshot", "at", "undo", "cancel"]))]
    #[command(group = clap::ArgGroup::new("scope").required(true).args(["store", "user", "all"]))]
    Restore {
        #[arg(long)]
        store: Option<String>,
        #[arg(long)]
        user: Option<uuid::Uuid>,
        #[arg(long)]
        all: bool,
        /// `<generation>-<sequence>`; shorter numbers are padded.
        #[arg(long, requires = "store")]
        snapshot: Option<String>,
        /// The newest snapshot at or before this time: RFC 3339, or `YYYY-MM-DD HH:MM` in
        /// UTC.
        #[arg(long, value_parser = utc_at)]
        at: Option<knoggin_core::time::Timestamp>,
        /// Undo the store's last restore, named by its ID: restore the snapshot it left.
        #[arg(long, value_name = "RESTORE_ID")]
        undo: Option<uuid::Uuid>,
        #[arg(long, requires = "store")]
        cancel: bool,
        /// Confirm that memories forgotten after the snapshot come back.
        #[arg(long, conflicts_with = "cancel")]
        undo_forgets: bool,
        /// Restore a snapshot older than the floor, brought back from bucket versions.
        #[arg(long, requires_all = ["undo_forgets", "store"])]
        below_floor: bool,
    },
    /// Replace the master key, the state key and the field key, and seal every record again
    /// (routers and the lifecycle task stopped). Everyone signs in again. Refuses while the
    /// database's schema record is missing: restore it from a backup first.
    RotateMasterKey {
        /// Where the key files are a read-only mount: add the new keys to the files, where
        /// they can be written. Touches no database and removes no key: the state key file
        /// keeps the keys before, which open nothing once the rotation has finished and may
        /// then be removed by hand.
        #[arg(long, conflicts_with = "prepared")]
        prepare: bool,
        /// Rotate with the key files as they are, after `--prepare`. A run that stopped is
        /// finished by running `--prepared` again, also after another `--prepare`.
        #[arg(long)]
        prepared: bool,
    },
    /// Park containers started before a time: `now`, an RFC 3339 time, or `clear`.
    RetireBefore {
        when: String,
        /// Then wait up to this many seconds (1 to 3600) until none of those containers
        /// runs; exit 1 if some still do.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
        wait: Option<u64>,
        /// After the wait, stop every user pod and wait up to 150 seconds until none is
        /// left (Kubernetes only).
        #[arg(long, requires = "wait")]
        stop_all: bool,
    },
    /// Make the routers' shared internal certificate and key.
    InternalCert {
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// Manage the people of a server.
    #[command(subcommand)]
    Users(UsersCommand),
}

#[derive(Debug, Subcommand)]
enum UsersCommand {
    /// Remove a person: their sessions end and their keys stop at once, for good.
    #[command(group = clap::ArgGroup::new("who").required(true).args(["subject", "email"]))]
    Remove {
        /// Their sign-in subject at `auth.issuer`.
        #[arg(long)]
        subject: Option<String>,
        /// Every account whose verified email this is, ignoring letter case.
        #[arg(long)]
        email: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SnapshotCommand {
    Inspect {
        file: PathBuf,
    },
    Export {
        file: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        chain_dir: Option<PathBuf>,
    },
}

impl Cli {
    /// `daemon` and `serve` exit with 101 from the panic hook; the router and the
    /// commands do not.
    pub(crate) fn exits_on_panic(&self) -> bool {
        self.is_daemon() || self.is_serve()
    }

    pub(crate) fn is_serve(&self) -> bool {
        matches!(self.command, Command::Serve)
    }

    /// The daemon and the server roles get every core; a command gets two.
    pub(crate) fn is_long_running(&self) -> bool {
        matches!(
            self.command,
            Command::Daemon { .. }
                | Command::Router
                | Command::Serve
                | Command::Lifecycle { .. }
                | Command::Launcher
        )
    }

    pub(crate) fn is_daemon(&self) -> bool {
        matches!(self.command, Command::Daemon { .. })
    }
}

/// Prints `message` and returns exit code 1, before the runtime exists.
pub(crate) fn fail_early(message: &str) -> ExitCode {
    eprintln!("knoggin: {message}");
    ExitCode::from(1)
}

/// Runs the command and returns the exit code. `warnings` came before logging existed.
pub(crate) async fn run(cli: Cli, env: Env, warnings: Vec<&'static str>) -> u8 {
    match dispatch(cli, &env, warnings).await {
        Ok(code) => code,
        Err(e) => {
            let code = e.downcast_ref::<Failure>().map_or(1, |f| f.exit);
            eprintln!("knoggin: {e:#}");
            code
        }
    }
}

struct Ctx<'a> {
    env: &'a Env,
    home: Home,
    json: bool,
    config_path: Option<PathBuf>,
    flags: Flags,
}

impl Ctx<'_> {
    fn config(&self, role: Role) -> anyhow::Result<Config> {
        Config::load(self.env, role, self.config_path.as_deref(), &self.flags)
    }

    fn client(&self) -> Client {
        Client::new(&self.home)
    }

    /// Prints `value` as JSON, or `text` for people.
    fn print(&self, value: &Value, text: impl FnOnce() -> String) {
        if self.json {
            println!("{value}");
        } else {
            let t = text();
            if !t.is_empty() {
                println!("{t}");
            }
        }
    }
}

async fn dispatch(cli: Cli, env: &Env, warnings: Vec<&'static str>) -> anyhow::Result<u8> {
    let ctx = Ctx {
        env,
        home: env.paths(),
        json: cli.json,
        config_path: cli.config.clone(),
        flags: Flags {
            log_level: cli.log_level,
        },
    };
    let role = match &cli.command {
        Command::Config(ConfigCommand::Check { role }) => *role,
        Command::Healthcheck { .. }
        | Command::Admin(_)
        | Command::TestIssuer { .. }
        | Command::Key(KeyCommand::Generate { .. }) => Role::Admin,
        Command::Router => Role::Router,
        Command::Serve => Role::Serve,
        Command::Lifecycle { .. } => Role::Lifecycle,
        Command::Launcher => Role::Launcher,
        _ => Role::Local,
    };
    let config = ctx.config(role)?;
    let log_file = matches!(cli.command, Command::Daemon { .. }).then(|| ctx.home.log_file());
    // A detached daemon's standard error is its log file already (`spawn_detached`). The
    // server roles log to standard output, where container platforms collect log lines.
    let sink = match cli.command {
        Command::Daemon { new_session: true } => Sink::FileOnly,
        Command::Router | Command::Serve | Command::Lifecycle { .. } | Command::Launcher => {
            Sink::Stdout
        }
        _ => Sink::Stderr,
    };
    logging::init(&config, sink, log_file.as_deref())?;
    for w in warnings {
        tracing::warn!(kind = "core_dumps", "{w}");
    }
    match cli.command {
        Command::Daemon { new_session } => {
            if new_session {
                // `knoggin start` runs the daemon in a session of its own.
                let _ = rustix::process::setsid();
            }
            daemon::run(config, env).await
        }
        Command::Start => start(&ctx).await,
        Command::Stop => {
            if daemon::stop(&ctx.home).await? {
                ctx.print(&json!({ "stopped": true }), || "Knoggin stopped.".into());
                Ok(0)
            } else {
                ctx.print(&json!({ "stopped": false }), || {
                    "Knoggin is not running.".into()
                });
                Ok(EXIT_UNREACHABLE)
            }
        }
        Command::Status => status(&ctx, &config).await,
        Command::Open { print_url } => open(&ctx, print_url).await,
        Command::Mcp {
            tool_set,
            url,
            socket,
        } => mcp(&ctx, tool_set, url, socket).await,
        Command::Apps(c) => apps(&ctx, c).await,
        Command::Keys(c) => api_keys(&ctx, c).await,
        Command::Snapshots(c) => snapshots(&ctx, c).await,
        Command::Restore(args) => restore(&ctx, args).await,
        Command::Export { app, out } => {
            let client = ctx.client();
            let store = store_of(&client, app.as_deref()).await?;
            let n = transfer::export(&client, store.as_deref(), &out).await?;
            ctx.print(
                &json!({ "out": out.display().to_string(), "bytes": n }),
                || format!("Wrote {} ({n} bytes).", out.display()),
            );
            Ok(0)
        }
        Command::Import(args) => import(&ctx, args).await,
        Command::Reembed { app } => reembed(&ctx, app.as_deref()).await,
        Command::Key(c) => key(&ctx, &config, c).await,
        Command::Model(c) => model_command(&ctx, &config, c).await,
        Command::State(StateCommand::UsePrevious { yes }) => use_previous(&ctx, &config, yes).await,
        Command::State(StateCommand::AcceptRestore { yes }) => {
            accept_restore(&ctx, &config, yes).await
        }
        Command::Config(ConfigCommand::Check { .. }) => {
            let values = config.effective();
            let mut object = serde_json::Map::new();
            for (k, v) in &values {
                object.insert(k.clone(), serde_json::to_value(v)?);
            }
            ctx.print(&Value::Object(object), || {
                values
                    .iter()
                    .map(|(k, v)| match v {
                        // A secret's state is printed bare: `[set]` or `[not set]`.
                        toml::Value::String(s) if crate::config::SECRETS.contains(&k.as_str()) => {
                            format!("{k} = {s}")
                        }
                        other => format!("{k} = {other}"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            Ok(0)
        }
        Command::Healthcheck { url } => healthcheck(&ctx, url).await,
        Command::TestIssuer { bind, issuer_url } => {
            if !env.test_mode {
                bail!("knoggin test-issuer runs in test mode only (KNOGGIN_TEST_MODE=1)");
            }
            let listener = tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("binding {bind}"))?;
            let issuer =
                knoggin_http::testing::issuer::TestIssuer::serve(listener, Some(issuer_url), true)
                    .map_err(|e| anyhow!(e))?;
            {
                use tokio::signal::unix::{SignalKind, signal};
                let (mut term, mut int) = (
                    signal(SignalKind::terminate())?,
                    signal(SignalKind::interrupt())?,
                );
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            }
            drop(issuer);
            Ok(0)
        }
        Command::Router => crate::server::router(&config, env).await,
        Command::Serve => crate::server::serve(&config, env).await,
        Command::Lifecycle { every } => crate::server::lifecycle(&config, every).await,
        Command::Launcher => crate::server::launcher(&config, env).await,
        Command::Admin(AdminCommand::Snapshot(SnapshotCommand::Inspect { file })) => {
            let i = transfer::inspect(&file)?;
            let v = serde_json::to_value(&i)?;
            ctx.print(&v, || flat_text(&v));
            Ok(0)
        }
        Command::Admin(AdminCommand::Snapshot(SnapshotCommand::Export {
            file,
            out,
            chain_dir,
        })) => {
            let lines =
                transfer::snapshot_export(&config, &ctx.home, &file, chain_dir.as_deref(), &out)
                    .await?;
            ctx.print(
                &json!({ "out": out.display().to_string(), "lines": lines }),
                || format!("Wrote {} ({lines} lines).", out.display()),
            );
            Ok(0)
        }
        Command::Admin(c) => admin(&ctx, &config, c).await,
    }
}

/// The server's admin commands.
async fn admin(ctx: &Ctx<'_>, config: &Config, c: AdminCommand) -> anyhow::Result<u8> {
    use knoggin_server::admin::{self, Admin, RestoreOutcome};
    use knoggin_state::system_clock;

    use crate::server;
    let clock = system_clock();
    let store_id = |text: &str| {
        uuid::Uuid::parse_str(text)
            .map(knoggin_core::StoreId::from_uuid)
            .map_err(|_| anyhow!("--store {text:?} is not a store ID"))
    };
    if let AdminCommand::InternalCert { out_dir } = &c {
        let now = knoggin_core::Timestamp::from_millis(clock());
        let (cert, key) = knoggin_server::link::new_internal_cert(now)
            .map_err(|e| anyhow!("making the certificate: {e}"))?;
        let cert_path = out_dir.join("internal_cert.pem");
        let key_path = out_dir.join("internal_key.pem");
        transfer::create_private(&cert_path)?.write_all(cert.as_bytes())?;
        transfer::create_private(&key_path)?.write_all(key.as_bytes())?;
        ctx.print(
            &json!({ "cert": cert_path.display().to_string(), "key": key_path.display().to_string() }),
            || format!("Wrote {} and {}.", cert_path.display(), key_path.display()),
        );
        return Ok(0);
    }
    if let AdminCommand::RotateMasterKey { prepare, prepared } = c {
        return rotate_master_key(ctx, config, prepare, prepared).await;
    }
    // `retire-before`'s refusals and its launcher come before the connections.
    let mut pods = None;
    let mut clear = false;
    if let AdminCommand::RetireBefore {
        when,
        wait,
        stop_all,
    } = &c
    {
        clear = when.parse::<admin::RetireBefore>()? == admin::RetireBefore::Clear;
        if wait.is_some() && clear {
            bail!("--wait is not for clear: it waits for containers started before a time");
        }
        if *stop_all {
            if config.launcher.kind != Some(LauncherKind::Kubernetes) {
                bail!(
                    "--stop-all is only for Kubernetes, where ended pods stay until they are deleted"
                );
            }
            pods = Some(server::kubernetes_launcher(config, ctx.env)?);
        }
    }
    let keys = server::keys_setting(config)?;
    let state = server::state_setting(config, Role::Admin)?;
    let initialized_only = state.initialized_only();
    let storage_settings = server::storage_settings(config)?;
    let provider = server::key_provider(&keys).await?;
    let connected = server::connect_state(&state, clock.clone(), false, Some(&*provider)).await;
    // The chart runs `clear` on every install, maybe before any router has started.
    if clear && nothing_to_clear(&connected).await? {
        ctx.print(&json!({ "nothingToClear": true }), || {
            "Nothing to clear: no router has started against this state database yet.".into()
        });
        return Ok(0);
    }
    let db: Arc<dyn knoggin_state::StateDb> = connected?.db;
    let storage = server::storage(&storage_settings).await;
    if let AdminCommand::Selftest = c {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let report = admin::selftest(
            db,
            &*provider,
            &*storage,
            &http,
            knoggin_core::Timestamp::from_millis(clock()),
            storage_settings.router_may_delete,
            initialized_only,
        )
        .await;
        let show = |r: Result<(), String>| r.err().unwrap_or_else(|| "ok".into());
        let v = json!({
            "stateDatabase": show(report.database.clone()),
            "keyProvider": show(report.key_provider.clone()),
            "bucket": show(report.bucket.clone().map_err(|e| e.to_string())),
            "passed": report.passed(),
        });
        ctx.print(&v, || flat_text(&v));
        return Ok(u8::from(!report.passed()));
    }
    let meta = knoggin_state::Meta::new(db.clone());
    let fields = Arc::new(
        if initialized_only {
            meta.initialized_field_keys(&*provider).await
        } else {
            meta.field_keys(&*provider).await
        }
        .map_err(|e| anyhow!("the field key: {e}"))?,
    );
    if let AdminCommand::Users(UsersCommand::Remove { subject, email }) = &c {
        return remove_users(
            ctx,
            config,
            db,
            fields,
            subject.as_deref(),
            email.as_deref(),
        )
        .await;
    }
    let admin = Admin::new(db, fields, storage, clock);
    match c {
        AdminCommand::FullCopy { store } => {
            use knoggin_state::record::FullCopyResult;

            let requests = admin
                .request_full_copies(store.as_deref().map(store_id).transpose()?)
                .await?;
            let deadline = tokio::time::Instant::now()
                + Duration::from_secs(knoggin_server::admin::full_copy_poll_seconds(
                    requests.len(),
                ));
            let mut items = Vec::new();
            let mut failed = false;
            for (id, request) in requests {
                let result = loop {
                    if let Some(result) = admin.full_copy_result(id, request).await? {
                        break result;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        bail!("The full copy for {id} is still waiting for the router.");
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                };
                items.push(match result {
                    FullCopyResult::Done { committed, .. } => json!({
                        "storeId": id, "state": "done",
                        "snapshot": committed.and_then(|n| n.name()).map(|n| n.to_string()),
                        "reason": null,
                    }),
                    FullCopyResult::Failed(reason) => {
                        failed = true;
                        json!({ "storeId": id, "state": "failed", "snapshot": null, "reason": reason.as_str() })
                    }
                });
            }
            ctx.print(&json!({ "items": items }), || {
                items
                    .iter()
                    .map(|item| {
                        let id = item["storeId"].as_str().unwrap_or_default();
                        match item["reason"].as_str() {
                            Some(reason) => format!("{id}: Full copy failed ({reason})."),
                            None => format!("{id}: Full copy ready."),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            Ok(u8::from(failed))
        }
        AdminCommand::Snapshots { store, user, all } => {
            if let Some(scope) = operator_scope(user, all) {
                let v = admin.scope_snapshots(scope, config.retention.days).await?;
                ctx.print(&v, || admin_scope_snapshot_text(&v));
                return Ok(0);
            }
            let v = admin
                .snapshots(
                    store_id(store.as_deref().unwrap_or_default())?,
                    config.retention.days,
                )
                .await?;
            ctx.print(&v, || {
                v["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(admin_snapshot_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            Ok(0)
        }
        AdminCommand::Restore {
            store,
            user,
            all,
            snapshot,
            at,
            undo,
            cancel,
            undo_forgets,
            below_floor,
        } => {
            let flags = admin::RestoreFlags {
                undo_forgets,
                below_floor,
            };
            if let Some(scope) = operator_scope(user, all) {
                let operation = match (at, undo) {
                    (Some(at), _) => admin::ScopeOperation::At(at),
                    (_, Some(id)) => admin::ScopeOperation::Undo(id),
                    _ => bail!("A scope restore needs --at or --undo."),
                };
                let result = admin
                    .restore_scope(scope, operation, flags, config.retention.days)
                    .await?;
                ctx.print(&result, || {
                    let mut text = format!(
                        "Restore {}: {} waiting, {} unchanged, {} failed.",
                        result["id"],
                        result["totals"]["waiting"],
                        result["totals"]["unchanged"],
                        result["totals"]["failed"]
                    );
                    for row in result["stores"].as_array().into_iter().flatten() {
                        if let Some(hint) = row["hint"].as_str() {
                            text.push_str(&format!(
                                "\nStore {}: {hint}",
                                row["storeId"].as_str().unwrap_or_default()
                            ));
                        }
                    }
                    text
                });
                return Ok(u8::from(
                    result["totals"]["failed"].as_u64().unwrap_or_default() > 0,
                ));
            }
            let store = store_id(store.as_deref().unwrap_or_default())?;
            if cancel {
                admin.cancel_restore(store).await?;
                ctx.print(&json!({ "cancelled": true }), || {
                    "The restore is cancelled. Scheduled purges stay.".into()
                });
                return Ok(0);
            }
            let (name, outcome) = match (snapshot, at, undo) {
                (_, _, Some(id)) => {
                    admin
                        .undo_restore(store, id, flags, admin::RESTORE_WAIT)
                        .await?
                }
                (snapshot, at, None) => {
                    let name = match at {
                        Some(at) => admin.pick_at(store, at, config.retention.days).await?,
                        None => admin::parse_snapshot(snapshot.as_deref().unwrap_or_default())?,
                    };
                    let outcome = admin
                        .restore(store, name, flags, admin::RESTORE_WAIT)
                        .await?;
                    (name, outcome)
                }
            };
            let caveat = "It will not happen if a purge removes the snapshot first.";
            match outcome {
                RestoreOutcome::Parked => {
                    ctx.print(
                        &json!({ "snapshot": name.to_string(), "parked": true }),
                        || {
                            format!(
                                "The restore takes effect when the store is next opened: it \
                                 opens from {name} on its next request. {caveat}"
                            )
                        },
                    );
                    Ok(0)
                }
                RestoreOutcome::Waiting => {
                    ctx.print(&json!({ "snapshot": name.to_string(), "parked": false }), || {
                        format!(
                            "The user's container did not park within 150 seconds; the restore of \
                             {name} takes effect when the store is next opened, after that \
                             container parks. {caveat}"
                        )
                    });
                    Ok(1)
                }
            }
        }
        AdminCommand::RetireBefore { when, wait, .. } => {
            // `now` is read here, so that the wait counts from the time that was set.
            let at = match when.parse()? {
                admin::RetireBefore::Now => {
                    admin::RetireBefore::At(knoggin_core::Timestamp::from_millis((admin.clock)()))
                }
                at => at,
            };
            let done = admin
                .retire_and_stop(
                    at,
                    wait.map(Duration::from_secs),
                    pods.as_ref()
                        .map(|p| p as &dyn knoggin_server::launcher::Launcher),
                )
                .await?;
            let waited = match (wait, at, done.running) {
                (Some(seconds), admin::RetireBefore::At(t), Some(running)) => {
                    // `--stop-all` still ran.
                    let running = running
                        .inspect_err(|e| eprintln!("knoggin: waiting for the containers: {e}"))
                        .ok();
                    Some((t, seconds, running))
                }
                _ => None,
            };
            let (value, text, code) = retire_report(done.active, waited, done.stopped);
            ctx.print(&value, || text);
            Ok(code)
        }
        AdminCommand::Snapshot(_)
        | AdminCommand::Selftest
        | AdminCommand::RotateMasterKey { .. }
        | AdminCommand::InternalCert { .. }
        | AdminCommand::Users(_) => Ok(0),
    }
}

/// `admin retire-before clear` before any router has started against the state database:
/// a DynamoDB table without its state key, a Postgres database without its table, or no
/// rollout record. It only reads: the key, the table and the records are a router's to make.
/// A connection that failed for another reason is not this question; the caller reports it.
async fn nothing_to_clear(
    connected: &anyhow::Result<crate::server::State>,
) -> anyhow::Result<bool> {
    let state = match connected {
        Ok(state) => state,
        Err(e) => {
            return Ok(matches!(
                e.downcast_ref(),
                Some(knoggin_state::StateError::StateKeyMissing)
            ));
        }
    };
    if let Some(postgres) = &state.postgres
        && !postgres.migrated().await?
    {
        return Ok(true);
    }
    Ok(knoggin_server::admin::nothing_to_clear(state.db.clone()).await?)
}

/// `admin retire-before`'s one JSON document, its text and its exit code, from the leases
/// still active, `--wait`'s time, seconds and older containers still running (`None` when
/// the last look failed), and what `--stop-all` did. 1 when the wait failed or pods remain.
fn retire_report(
    active: usize,
    waited: Option<(knoggin_core::Timestamp, u64, Option<usize>)>,
    stopped: Option<knoggin_server::admin::StopAll>,
) -> (Value, String, u8) {
    let mut value = json!({ "activeLeases": active });
    let mut lines = vec![format!("{active} leases are still active.")];
    let mut code = 0;
    if let Some((t, seconds, running)) = waited {
        value["running"] = json!(running);
        match running {
            Some(0) => lines.push(format!("no container started before {t} is running")),
            Some(n) => {
                code = 1;
                lines.push(format!(
                    "{n} containers started before {t} are still running after {seconds} s"
                ));
            }
            None => code = 1,
        }
    }
    if let Some(done) = stopped {
        value["stoppedPods"] = json!(done.stopped);
        value["podsLeft"] = json!(done.left);
        lines.push("no router launches a user container until `admin retire-before clear`".into());
        lines.push(format!("stopped {} user pods", done.stopped));
        let wait = knoggin_server::admin::STOP_ALL_WAIT.as_secs();
        match done.left {
            Some(0) => {}
            Some(n) => lines.push(format!("{n} user pods are still there after {wait} s")),
            None => lines.push(format!(
                "the cluster API could not be reached to see whether user pods are left after {wait} s"
            )),
        }
        if done.left != Some(0) {
            code = 1;
        }
    }
    (value, lines.join("\n"), code)
}

/// `knoggin admin rotate-master-key [--prepare | --prepared]`. It connects in re-seal mode,
/// so that it gets past the start-up check that keeps every other role out of an
/// unfinished rotation, and finishes that rotation.
async fn rotate_master_key(
    ctx: &Ctx<'_>,
    config: &Config,
    prepare: bool,
    prepared: bool,
) -> anyhow::Result<u8> {
    use knoggin_server::admin::{self, MasterKey};

    use crate::config::Backend;
    use crate::server::{self, Keys};
    let keys = server::keys_setting(config)?;
    if prepare || prepared {
        let master = match &keys {
            Keys::File(path) => Some(path.as_path()),
            Keys::Kms(_) => None,
        };
        let state = match config.state.backend {
            Some(Backend::Postgres) => Some(
                config
                    .state
                    .postgres_doc_key_file
                    .as_deref()
                    .ok_or_else(|| {
                        anyhow!("state.backend = \"postgres\" needs state.postgres_doc_key_file")
                    })?,
            ),
            _ => None,
        };
        if master.is_none() && state.is_none() {
            bail!(
                "there is no key file to prepare; KMS keeps the master key and the table keeps \
                 the state key, so run the command without --prepare or --prepared"
            );
        }
        if prepare {
            let p = admin::prepare_rotation(master, state).await?;
            ctx.print(
                &json!({ "masterKekId": p.master_kek_id, "stateKeyId": p.state_key_id }),
                || {
                    "The key files hold new keys. Put them where the routers read them, stop \
                     the routers and the lifecycle task, then run `knoggin admin \
                     rotate-master-key --prepared`."
                        .into()
                },
            );
            return Ok(0);
        }
    }
    let state = server::state_setting(config, Role::Admin)?;
    let clock = knoggin_state::system_clock();
    let master = match &keys {
        Keys::File(path) => MasterKey::File(path),
        Keys::Kms(_) => MasterKey::Service(server::key_provider(&keys).await?),
    };
    let kms = matches!(master, MasterKey::Service(_));
    let item_key = server::item_key(&state, clock.clone());
    let days = config.retention.days;
    let r = admin::rotate_master_key(&*item_key, master, prepared, clock, days).await?;
    let made = if r.finished_earlier {
        "replaced by an earlier run"
    } else {
        "replaced"
    };
    let v = json!({
        "kekId": r.kek_id,
        "fieldKey": made,
        "stateKey": made,
        "itemsResealed": r.walk.items_resealed,
        "sessionsEnded": r.walk.sessions_ended,
        "containersRetired": true,
        "olderSnapshotsReadableUntil": r.older_snapshots_readable_until.to_rfc3339(),
        "removableStateKeys": r.removable_state_keys,
    });
    ctx.print(&v, || {
        let keys = if r.finished_earlier {
            format!(
                "This run finished a key rotation that an earlier run started, with the keys \
                 that run made; if no rotation was started before, run the command again to \
                 replace the keys. The master key is {}.",
                r.kek_id
            )
        } else {
            format!(
                "The master key is {}. The state key and the field key are new.",
                r.kek_id
            )
        };
        let mut text = format!(
            "{keys} {} records are sealed again, and {} sessions ended: everyone signs in \
             again. Every container is retired.\nSnapshots written before now stay readable \
             with the old key until they expire: automatic snapshots within {days} days, and \
             the newest snapshot of an idle store until it is next written.",
            r.walk.items_resealed, r.walk.sessions_ended
        );
        if kms {
            text.push_str(
                "\nKMS rotates its own key material; every store gets a new data key at its next \
                 open.",
            );
        }
        if !r.removable_state_keys.is_empty() {
            text.push_str(&format!(
                "\nThe state key file still holds state keys that nothing uses any more: {}. \
                 They can be removed from it now, and must be when this rotation was done \
                 because a key leaked.",
                r.removable_state_keys.join(", ")
            ));
        }
        text
    });
    Ok(0)
}

/// `knoggin admin users remove`: removes everyone the subject or email names, as an admin
/// on the Users page does. Exit 0 when each was removed, or was already; 1 when nobody
/// matches or a removal failed.
async fn remove_users(
    ctx: &Ctx<'_>,
    config: &Config,
    db: Arc<dyn knoggin_state::StateDb>,
    fields: Arc<knoggin_state::FieldKeys>,
    subject: Option<&str>,
    email: Option<&str>,
) -> anyhow::Result<u8> {
    use knoggin_state::record::DeletedBy;
    use knoggin_state::{Removal, Users, remove_user, system_clock};
    let users = Users::new(db.clone(), fields.clone());
    let found = match (subject, email) {
        (Some(subject), _) => {
            let issuer = config
                .auth
                .issuer
                .as_deref()
                .filter(|i| !i.is_empty())
                .ok_or_else(|| anyhow!("--subject needs auth.issuer"))?;
            users.find(issuer, subject).await?.into_iter().collect()
        }
        (None, Some(email)) => users_with_email(&users, email).await?,
        (None, None) => Vec::new(),
    };
    if found.is_empty() {
        bail!("nobody here has that sign-in");
    }
    let removal = Removal::new(db, fields, config.limits.shared_apps_per_user);
    let mut removed = Vec::new();
    let mut failed = false;
    for user in found {
        let id = user.value.id;
        match remove_user(&removal, id, DeletedBy::Admin, None, system_clock()()).await {
            Ok(_) => removed.push(id.to_string()),
            Err(e) => {
                eprintln!("knoggin: removing {id}: {e}");
                failed = true;
            }
        }
    }
    ctx.print(&json!({ "removed": removed }), || {
        removed
            .iter()
            .map(|id| format!("Removed {id}."))
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(u8::from(failed))
}

/// Every account whose verified email is `email`, ignoring letter case.
async fn users_with_email(
    users: &knoggin_state::Users,
    email: &str,
) -> anyhow::Result<Vec<knoggin_state::Versioned<knoggin_state::record::User>>> {
    // ponytail: reads every user record. The email index (`Users::find_by_email`) holds a
    // user only once their record has been written since the index came, at their next
    // sign-in, so it would miss someone who has not signed in since; switch to it once
    // every record is in the index.
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let page = users.list(200, after).await?;
        after = page.last().map(|u| u.value.id);
        let full = page.len() == 200;
        out.extend(page.into_iter().filter(|u| {
            u.value.email_verified
                && u.value
                    .email
                    .as_ref()
                    .is_some_and(|e| e.expose().eq_ignore_ascii_case(email))
        }));
        if !full {
            return Ok(out);
        }
    }
}

fn flat_text(v: &Value) -> String {
    v.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| {
                    format!(
                        "{k}: {}",
                        v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Whether the daemon answers `/healthz` on the socket.
async fn healthy(client: &Client) -> bool {
    client.json(Method::GET, "/healthz", None).await.is_ok()
}

/// Starts the daemon if it is not running and waits for `/healthz`.
async fn ensure_running(ctx: &Ctx<'_>) -> anyhow::Result<bool> {
    let client = ctx.client();
    if healthy(&client).await {
        return Ok(false);
    }
    let mut child =
        daemon::spawn_detached(&ctx.home, ctx.config_path.as_deref(), ctx.flags.log_level)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait()? {
            if healthy(&client).await {
                // Another start won the race; that daemon is the one that runs.
                return Ok(false);
            }
            bail!(
                "the daemon exited with {} before it answered; see {}",
                status
                    .code()
                    .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}")),
                ctx.home.log_file().display()
            );
        }
        if healthy(&client).await {
            return Ok(true);
        }
        if tokio::time::Instant::now() > deadline {
            bail!(
                "the daemon did not answer within 60 seconds; see {}",
                ctx.home.log_file().display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `, listening on http://<address>` when the fixed TCP listener is on, else nothing.
fn listening(address: Option<&str>) -> String {
    address.map_or_else(String::new, |a| format!(", listening on http://{a}"))
}

async fn start(ctx: &Ctx<'_>) -> anyhow::Result<u8> {
    let started = ensure_running(ctx).await?;
    let address = daemon::read_lock_info(&ctx.home).and_then(|i| i.address);
    ctx.print(&json!({ "started": started, "address": address }), || {
        let first = if started {
            "Knoggin started"
        } else {
            "Knoggin is already running"
        };
        format!(
            "{first}{}.\nRun `knoggin open` for the web UI.",
            listening(address.as_deref())
        )
    });
    Ok(0)
}

async fn status(ctx: &Ctx<'_>, config: &Config) -> anyhow::Result<u8> {
    let client = ctx.client();
    let source = keys::read_record(&config.local.data_dir)
        .ok()
        .flatten()
        .map(|r| r.source.as_str());
    let stores = match client.json(Method::GET, "/v1/stores", None).await {
        Ok(v) => v,
        Err(f) if f.exit == EXIT_UNREACHABLE => {
            ctx.print(&json!({ "running": false }), || {
                "Knoggin is not running. Start it with `knoggin start`.".into()
            });
            return Ok(EXIT_UNREACHABLE);
        }
        Err(f) if f.exit == EXIT_LOCKED => {
            ctx.print(&json!({ "running": true, "locked": f.message }), || {
                let mut t = format!("Knoggin is running, but its data is locked: {}", f.message);
                if f.message.ends_with(": state_rolled_back)") {
                    t.push_str(ROLLED_BACK);
                }
                t
            });
            return Ok(EXIT_LOCKED);
        }
        Err(f) => return Err(f.into()),
    };
    let address = daemon::read_lock_info(&ctx.home).and_then(|i| i.address);
    let mut rows = Vec::new();
    let mut model = Value::Null;
    let mut locked = false;
    for s in stores["items"].as_array().into_iter().flatten() {
        let id = s["id"].as_str().unwrap_or_default();
        let st = client
            .json(Method::GET, &format!("/v1/stores/{id}/status"), None)
            .await
            .unwrap_or(Value::Null);
        if model.is_null() {
            model = st["model"].clone();
        }
        locked |= st["state"] == "locked";
        rows.push(json!({
            "id": id, "name": s["name"], "kind": s["kind"], "status": s["status"],
            "memoryCount": s["memoryCount"], "state": st["state"], "lockedReason": st["lockedReason"],
        }));
    }
    let out = json!({
        "running": true, "address": address, "model": model, "masterKeySource": source, "stores": rows,
    });
    ctx.print(&out, || {
        let mut t = format!(
            "Knoggin is running{}.\nModel: {} ({})\nMaster key: {}\nStores:",
            listening(address.as_deref()),
            model["name"].as_str().unwrap_or("?"),
            model["state"].as_str().unwrap_or("?"),
            source.unwrap_or("?"),
        );
        for r in &rows {
            let state = match r["lockedReason"].as_str() {
                Some(reason) => format!("locked: {reason}"),
                None => r["state"].as_str().unwrap_or("?").to_owned(),
            };
            t.push_str(&format!(
                "\n  {} ({}): {} memories, {state}",
                r["name"].as_str().unwrap_or("?"),
                r["kind"].as_str().unwrap_or("?"),
                r["memoryCount"],
            ));
        }
        t
    });
    Ok(if locked { EXIT_LOCKED } else { 0 })
}

async fn open(ctx: &Ctx<'_>, print_url: bool) -> anyhow::Result<u8> {
    ensure_running(ctx).await?;
    let answer = ctx
        .client()
        .json(Method::POST, "/v1/local/browser-code", None)
        .await?;
    let url = answer["url"]
        .as_str()
        .ok_or_else(|| anyhow!("the daemon gave no address"))?
        .to_owned();
    if std::env::consts::OS == "linux" && url.starts_with("http://127.0.0.1") {
        eprintln!(
            "knoggin: the web UI is on 127.0.0.1, not on a name under localhost: this system's \
             resolver cannot keep such a name local, so another account's earlier page on that \
             port could be reused"
        );
    }
    if print_url {
        ctx.print(&answer, || url.clone());
        return Ok(0);
    }
    // The code goes into a private file, so it never appears in a process list.
    let token = knoggin_crypto::token::random_token().map_err(|_| anyhow!("no random bytes"))?;
    let file = ctx.home.run().join(format!("open-{}.html", &token[..16]));
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"refresh\" content=\"0;url={url}\"><title>Knoggin</title>"
    );
    let path = file.clone();
    tokio::task::spawn_blocking(move || {
        transfer::create_private(&path)?.write_all(page.as_bytes())?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow!("internal error"))??;
    let opener = if std::env::consts::OS == "macos" {
        "open"
    } else {
        "xdg-open"
    };
    let status = std::process::Command::new(opener)
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .status()
        .with_context(|| format!("running {opener}"))?;
    if !status.success() {
        bail!(
            "{opener} could not open the page; run `knoggin open --print-url` and open the address yourself"
        );
    }
    Ok(0)
}

async fn mcp(
    ctx: &Ctx<'_>,
    tool_set: ToolSet,
    url: Option<String>,
    socket: Option<PathBuf>,
) -> anyhow::Result<u8> {
    let target = match (url, socket) {
        (_, Some(socket)) => {
            if !socket.is_absolute() {
                bail!("`knoggin mcp --socket` needs an absolute path");
            }
            let key = ctx
                .env
                .api_key
                .clone()
                .ok_or_else(|| anyhow!("`knoggin mcp --socket` needs KNOGGIN_API_KEY"))?;
            Target::Local {
                client: Client::key_socket(socket, key),
                start: None,
            }
        }
        (Some(url), None) => {
            bridge::check_url(&url).map_err(|m| anyhow!(m))?;
            let key = ctx
                .env
                .api_key
                .clone()
                .ok_or_else(|| anyhow!("`knoggin mcp --url` needs KNOGGIN_API_KEY"))?;
            let http = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()?;
            Target::Remote { http, url, key }
        }
        (None, None) => {
            let (home, config_path, level) = (
                ctx.home.clone(),
                ctx.config_path.clone(),
                ctx.flags.log_level,
            );
            Target::Local {
                client: ctx.client().with_api_key(ctx.env.api_key.clone()),
                start: Some(Box::new(move || {
                    daemon::spawn_detached(&home, config_path.as_deref(), level).map(drop)
                })),
            }
        }
    };
    let mut b = Bridge::new(target, tool_set, bridge::find_namespace(&ctx.env.cwd));
    b.run(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
    .context("the stdio bridge")?;
    Ok(0)
}

/// The store ID for `--app <name>`; `None` means the personal store.
async fn store_of(client: &Client, app: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(name) = app else { return Ok(None) };
    let stores = client.json(Method::GET, "/v1/stores", None).await?;
    let mut matches: Vec<&Value> = stores["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["kind"] == "app")
        .filter(|s| {
            s["name"]
                .as_str()
                .is_some_and(|n| n.to_lowercase() == name.trim().to_lowercase())
        })
        .collect();
    // An active app wins over a deleted one of the same name.
    matches.sort_by_key(|s| s["status"] != "active");
    matches
        .first()
        .and_then(|s| s["id"].as_str())
        .map(|id| Some(id.to_owned()))
        .ok_or_else(|| anyhow!("there is no app named {name:?}; `knoggin apps list` shows them"))
}

/// The store ID for `--app`, or the personal store's.
async fn store_id(client: &Client, app: Option<&str>) -> anyhow::Result<String> {
    if let Some(id) = store_of(client, app).await? {
        return Ok(id);
    }
    let stores = client.json(Method::GET, "/v1/stores", None).await?;
    stores["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["kind"] == "personal")
        .and_then(|s| s["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("the daemon listed no personal store"))
}

/// One store of `knoggin apps list`.
fn app_line(s: &Value) -> String {
    format!(
        "{}  {} ({}, {}{}), {} memories",
        s["id"].as_str().unwrap_or(""),
        s["name"].as_str().unwrap_or(""),
        s["kind"].as_str().unwrap_or(""),
        s["status"].as_str().unwrap_or(""),
        if s["isolated"] == true {
            ", isolated"
        } else {
            ""
        },
        s["memoryCount"]
    )
}

async fn apps(ctx: &Ctx<'_>, c: AppsCommand) -> anyhow::Result<u8> {
    let client = ctx.client();
    match c {
        AppsCommand::List => {
            let v = client.json(Method::GET, "/v1/stores", None).await?;
            ctx.print(&v, || {
                v["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(app_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        AppsCommand::Create { name, isolated } => {
            let body = json!({ "name": name, "isolated": isolated });
            let v = client.json(Method::POST, "/v1/stores", Some(&body)).await?;
            ctx.print(&v, || {
                format!(
                    "Created the app {} ({}){}.",
                    v["name"].as_str().unwrap_or(""),
                    v["id"].as_str().unwrap_or(""),
                    if isolated { ", isolated" } else { "" }
                )
            });
        }
        AppsCommand::Isolate { name, off } => {
            let id = store_id(&client, Some(&name)).await?;
            let v = client
                .json(
                    Method::PATCH,
                    &format!("/v1/stores/{id}"),
                    Some(&json!({ "isolated": !off })),
                )
                .await?;
            ctx.print(&v, || {
                if off {
                    format!("The app {name} is served by its owner's container again.")
                } else {
                    format!("The app {name} is served by a container of its own.")
                }
            });
        }
        AppsCommand::Delete { name } => {
            let id = store_id(&client, Some(&name)).await?;
            let v = client
                .json(Method::DELETE, &format!("/v1/stores/{id}"), None)
                .await?;
            ctx.print(&v, || {
                format!(
                    "Deleted the app {name}. It can be undone until {}.",
                    v["deleteAfter"].as_str().unwrap_or("?")
                )
            });
        }
    }
    Ok(0)
}

async fn api_keys(ctx: &Ctx<'_>, c: KeysCommand) -> anyhow::Result<u8> {
    let client = ctx.client();
    match c {
        KeysCommand::List { app } => {
            let id = store_id(&client, app.as_deref()).await?;
            let v = client
                .json(Method::GET, &format!("/v1/stores/{id}/keys"), None)
                .await?;
            ctx.print(&v, || {
                v["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|k| {
                        let state = if k["revokedAt"].is_null() {
                            "active"
                        } else {
                            "revoked"
                        };
                        format!(
                            "{}  {}  knoggin_live_{}...  expires {}  {state}",
                            k["id"].as_str().unwrap_or(""),
                            k["name"].as_str().unwrap_or(""),
                            k["prefix"].as_str().unwrap_or(""),
                            k["expiresAt"].as_str().unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        KeysCommand::Create {
            app,
            name,
            read_only,
            expires_days,
        } => {
            let id = store_id(&client, app.as_deref()).await?;
            let mut body = json!({ "name": name });
            if read_only {
                body["permissions"] = json!(["memory:read"]);
            }
            if let Some(d) = expires_days {
                body["expiresInDays"] = json!(d);
            }
            let v = client
                .json(Method::POST, &format!("/v1/stores/{id}/keys"), Some(&body))
                .await?;
            ctx.print(&v, || {
                format!(
                    "{}\nThis is the only time the key is shown. It expires {}.",
                    v["secret"].as_str().unwrap_or(""),
                    v["key"]["expiresAt"].as_str().unwrap_or("?")
                )
            });
        }
        KeysCommand::Revoke { key_id, app } => {
            let id = store_id(&client, app.as_deref()).await?;
            client
                .json(
                    Method::DELETE,
                    &format!("/v1/stores/{id}/keys/{key_id}"),
                    None,
                )
                .await?;
            ctx.print(&json!({ "revoked": key_id }), || {
                format!("Revoked the key {key_id}.")
            });
        }
    }
    Ok(0)
}

/// The machine's offset from UTC now, in seconds, as `date +%z` gives it; 0 when that
/// fails.
// ponytail: one offset for every time shown and read, so a time on the other side of a
// daylight saving change is an hour off; read the zone database if that matters
fn local_offset() -> i64 {
    let text = std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let text = text.trim();
    let (sign, digits) = match text.split_at_checked(1) {
        Some(("+", d)) => (1, d),
        Some(("-", d)) => (-1, d),
        _ => return 0,
    };
    match (
        digits.get(..2).map(str::parse::<i64>),
        digits.get(2..4).map(str::parse::<i64>),
    ) {
        (Some(Ok(h)), Some(Ok(m))) => sign * (h * 3600 + m * 60),
        _ => 0,
    }
}

/// An API time drawn in this machine's time zone, to the minute.
fn local_time(api: &Value, offset: i64) -> String {
    api.as_str()
        .and_then(|t| knoggin_core::time::Timestamp::parse_rfc3339(t).ok())
        .and_then(|t| {
            knoggin_core::time::Timestamp::from_millis(t.millis() + offset * 1000).utc_minute()
        })
        .unwrap_or_else(|| "?".into())
}

fn operator_scope(
    user: Option<uuid::Uuid>,
    all: bool,
) -> Option<knoggin_state::snapshots::SnapshotScope> {
    use knoggin_state::snapshots::SnapshotScope;
    if all {
        Some(SnapshotScope::Server)
    } else {
        user.map(|id| SnapshotScope::User(knoggin_core::UserId::from_uuid(id)))
    }
}

fn admin_scope_snapshot_text(v: &Value) -> String {
    v["stores"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| {
            let id = s["storeId"].as_str().unwrap_or_default();
            let title = match s["reason"].as_str() {
                Some(reason) => format!("Store {id} (skipped: {reason})"),
                None => format!("Store {id}"),
            };
            let lines: Vec<_> = s["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(admin_snapshot_line)
                .collect();
            std::iter::once(title).chain(lines)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One line of `admin snapshots`: the name, where it is (storage, the file it is built on,
/// its path), its size and time, and why it stays.
fn admin_snapshot_line(i: &Value) -> String {
    let removed = match i["removeAt"].as_str() {
        Some(at) => format!("  removed at {at}"),
        None => String::new(),
    };
    let prev = match i["prev"].as_str() {
        Some(p) => format!("  on {p}"),
        None => String::new(),
    };
    let path = i["chain"].as_array().filter(|p| p.len() > 1).map_or_else(
        || i["path"].as_str().unwrap_or("").to_owned(),
        |p| {
            p.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" -> ")
        },
    );
    format!(
        "{}  {}{prev}  {}  {} bytes  {}  {}{removed}{}",
        i["name"].as_str().unwrap_or(""),
        i["storage"].as_str().unwrap_or(""),
        path,
        i["sizeBytes"],
        i["lastModified"].as_str().unwrap_or(""),
        i["retainedBecause"]
            .as_str()
            .unwrap_or("(goes at the next lifecycle run)"),
        if i["holdsForgotten"] == true {
            "  holds forgotten memories"
        } else {
            ""
        }
    )
}

/// `admin restore --at`: RFC 3339, or `YYYY-MM-DD HH:MM` in UTC.
fn utc_at(text: &str) -> Result<knoggin_core::time::Timestamp, String> {
    parse_at(text, 0).map_err(|e| e.to_string())
}

/// `--at`: RFC 3339, or `YYYY-MM-DD HH:MM` at `offset` seconds from UTC.
fn parse_at(text: &str, offset: i64) -> anyhow::Result<knoggin_core::time::Timestamp> {
    use knoggin_core::time::Timestamp;
    if let Ok(t) = Timestamp::parse_rfc3339(text) {
        return Ok(t);
    }
    let utc = text
        .split_once(' ')
        .and_then(|(day, minute)| Timestamp::parse_rfc3339(&format!("{day}T{minute}:00Z")).ok())
        .ok_or_else(|| anyhow!("--at takes RFC 3339 or YYYY-MM-DD HH:MM, not {text:?}"))?;
    Ok(Timestamp::from_millis(utc.millis() - offset * 1000))
}

/// `--ago`: `<N>m`, `<N>h` or `<N>d` before `now_ms`.
fn parse_ago(text: &str, now_ms: i64) -> anyhow::Result<knoggin_core::time::Timestamp> {
    let wrong = || anyhow!("--ago takes a whole number and m, h or d, not {text:?}");
    let (n, unit) = text
        .split_at_checked(text.len().saturating_sub(1))
        .ok_or_else(wrong)?;
    let n: i64 = n.parse().map_err(|_| wrong())?;
    let ms = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(wrong()),
    };
    Ok(knoggin_core::time::Timestamp::from_millis(
        now_ms - n.saturating_mul(ms),
    ))
}

/// An API time drawn in this machine's time zone as `26 Nov 09:12`.
fn local_day_minute(api: &Value, offset: i64) -> String {
    api.as_str()
        .and_then(|t| knoggin_core::time::Timestamp::parse_rfc3339(t).ok())
        .and_then(|t| {
            knoggin_core::time::Timestamp::from_millis(t.millis() + offset * 1000).utc_day_minute()
        })
        .unwrap_or_else(|| "?".into())
}

/// The store's name for people: `the personal store` or the app's name.
fn store_label(app: Option<&str>) -> String {
    app.map_or_else(|| "the personal store".into(), str::to_owned)
}

/// The store ID for snapshots and restore. In locked mode the daemon cannot reach the
/// stores, so the message says so and how to get out of it.
async fn snapshot_store(client: &Client, app: Option<&str>) -> anyhow::Result<String> {
    match store_id(client, app).await {
        Err(e) => match e.downcast::<Failure>() {
            Ok(f) if f.exit == EXIT_LOCKED => Err(Failure {
                exit: EXIT_LOCKED,
                message: format!(
                    "Knoggin is running, but its data is locked: {}. Snapshots and restore need \
                     it. `knoggin status` says what to do; when Knoggin's own records cannot \
                     be read, run `knoggin stop`, then `knoggin state use-previous`.",
                    f.message
                ),
            }
            .into()),
            Ok(f) => Err(f.into()),
            Err(e) => Err(e),
        },
        ok => ok,
    }
}

async fn require_snapshot_daemon(client: &Client) -> anyhow::Result<()> {
    snapshot_store(client, None).await.map(|_| ())
}

fn set_line(set: &Value, offset: i64) -> String {
    let stamp = local_time(&set["takenAt"], offset);
    let name = if set["nameIsDefault"] == true {
        format!("All stores, {stamp}")
    } else {
        set["name"].as_str().unwrap_or_default().to_owned()
    };
    let kept = if set["kept"] == true { " · kept" } else { "" };
    format!(
        "{}  {name}  {} stores{kept}  {} failed",
        set["id"].as_str().unwrap_or_default(),
        set["stores"],
        set["failed"]
    )
}

async fn complete_set_outcome(
    client: &Client,
    path: &str,
    mut set: Value,
) -> anyhow::Result<Value> {
    while let Some(after) = set["nextFailureCursor"].as_str() {
        anyhow::ensure!(
            set["failureVersion"].is_string(),
            "Update the daemon to read all failed stores from the same snapshot set outcome."
        );
        let page = client
            .json(Method::GET, &format!("{path}?failureCursor={after}"), None)
            .await?;
        merge_set_failure_page(&mut set, page)?;
    }
    Ok(set)
}

fn merge_set_failure_page(set: &mut Value, page: Value) -> anyhow::Result<()> {
    let changed = "The failed stores changed. Load the snapshot set again.";
    anyhow::ensure!(
        set["failureVersion"] == page["failureVersion"] && set["failed"] == page["failed"],
        changed
    );
    let reported = set["failed"].as_u64().context("Missing failure count")?;
    let next = page["failedStores"]
        .as_array()
        .context("Missing failed stores")?;
    let failed = set["failedStores"]
        .as_array_mut()
        .context("Missing failed stores")?;
    let received = (failed.len() + next.len()) as u64;
    anyhow::ensure!(
        !next.is_empty()
            && if page["nextFailureCursor"].is_null() {
                received == reported
            } else {
                received < reported
            },
        changed
    );
    failed.extend(next.iter().cloned());
    set["nextFailureCursor"] = page["nextFailureCursor"].clone();
    Ok(())
}

fn set_outcome_text(set: &Value, offset: i64) -> String {
    let mut text = set_line(set, offset);
    for failure in set["failedStores"].as_array().into_iter().flatten() {
        let name = failure["name"].as_str().unwrap_or_default();
        let reason = failure["reason"].as_str().unwrap_or_default();
        text.push_str(&format!("\n  {name}: {reason}"));
    }
    text
}

async fn wait_for_scope(client: &Client, path: &str, mut value: Value) -> anyhow::Result<Value> {
    let id = value["id"].as_str().context("The operation has no ID")?;
    let path = format!("{path}/{id}");
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while value["state"] == "running" {
        if std::time::Instant::now() >= deadline {
            bail!("The operation is still running. Its ID is {}.", value["id"]);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        value = client.json(Method::GET, &path, None).await?;
    }
    Ok(value)
}

fn scope_plan_text(plan: &Value, offset: i64) -> String {
    plan["stores"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let result = match row["state"].as_str() {
                Some("ready" | "done" | "waiting") => {
                    local_time(&row["snapshot"]["takenAt"], offset)
                }
                Some("unchanged") => "no change".into(),
                _ => row["reason"]
                    .as_str()
                    .unwrap_or("could not restore")
                    .replace('_', " "),
            };
            format!("{}  {result}", row["name"].as_str().unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn restore_scope(
    ctx: &Ctx<'_>,
    client: &Client,
    a: &RestoreArgs,
    offset: i64,
) -> anyhow::Result<u8> {
    const PATH: &str = "/v1/account/restores";
    let started = if a.undo {
        let list = client
            .json(Method::GET, "/v1/account/snapshots", None)
            .await?;
        let id = list["restores"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["state"] == "done")
            .and_then(|r| r["id"].as_str())
            .context("No completed restore to undo")?;
        client
            .json(Method::POST, &format!("{PATH}/{id}/undo"), Some(&json!({})))
            .await?
    } else {
        let mut body = if let Some(id) = &a.id {
            json!({ "set": id })
        } else if let Some(at) = &a.at {
            json!({ "at": parse_at(at, offset)? })
        } else if let Some(ago) = &a.ago {
            json!({ "at": parse_ago(ago, daemon::now_ms())? })
        } else {
            let list = client
                .json(Method::GET, "/v1/account/snapshots", None)
                .await?;
            ctx.print(&list, || {
                let mut lines = list["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|s| set_line(s, offset))
                    .collect::<Vec<_>>();
                lines.push("Pick a set ID, --at <time> or --ago <N>(m|h|d).".into());
                lines.join("\n")
            });
            return Ok(0);
        };
        body["undoForgets"] = json!(a.undo_forgets);
        body["dryRun"] = json!(true);
        let plan = client.json(Method::POST, PATH, Some(&body)).await?;
        let text = scope_plan_text(&plan, offset);
        if a.dry_run {
            ctx.print(&plan, || text);
            return Ok(0);
        }
        if ctx.json && !a.yes {
            return Err(Failure {
                exit: 2,
                message: "`restore --json` needs `--yes`".into(),
            }
            .into());
        }
        if plan["totals"]["skippedByReason"]["would_undo_forget"]
            .as_u64()
            .unwrap_or_default()
            > 0
            && !a.undo_forgets
        {
            return Err(Failure {
                exit: 1,
                message: UNDOES_FORGETS.into(),
            }
            .into());
        }
        if !a.yes {
            println!("{text}");
            print!("Restore? Type yes: ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().lock().read_line(&mut answer)?;
            if answer.trim_end_matches(['\r', '\n']) != "yes" {
                println!("Nothing was restored.");
                return Ok(1);
            }
        }
        body["dryRun"] = json!(false);
        body["preview"] = plan["id"].clone();
        client.json(Method::POST, PATH, Some(&body)).await?
    };
    let job = wait_for_scope(client, PATH, started).await?;
    ctx.print(&job, || format!("{} restored, {} waiting, {} unchanged, {} skipped, {} failed.\nTo undo: knoggin restore --undo --all",
        job["totals"]["restored"], job["totals"]["waiting"], job["totals"]["unchanged"], job["totals"]["skipped"], job["totals"]["failed"]));
    Ok(u8::from(
        job["state"] != "done" || job["totals"]["failed"].as_u64().unwrap_or_default() > 0,
    ))
}

/// One snapshot of `knoggin snapshots list`.
fn snapshot_line(s: &Value, offset: i64) -> String {
    let until = !s["staysUntil"].is_null();
    let stays = match s["stays"].as_str().unwrap_or("") {
        "latest" => "latest".to_owned(),
        "kept" => "kept".to_owned(),
        "until" => format!("until {}", local_time(&s["staysUntil"], offset)),
        "removing" if until => format!("removed {}", local_time(&s["staysUntil"], offset)),
        "removing" => "removed at the next clean-up".to_owned(),
        _ if until => format!(
            "may thin out before {}",
            local_time(&s["staysUntil"], offset)
        ),
        _ => "may thin out at any time".to_owned(),
    };
    let name = if s["nameIsDefault"] == true {
        // The default name holds the time in UTC; it is drawn in local time here.
        let kind = s["name"]
            .as_str()
            .unwrap_or("")
            .split(',')
            .next()
            .unwrap_or("");
        let at = if s["kind"] == "automatic" {
            &s["takenAt"]
        } else {
            &s["markedAt"]
        };
        format!("{kind}, {}", local_time(at, offset))
    } else {
        s["name"].as_str().unwrap_or("").to_owned()
    };
    let note = s["note"]
        .as_str()
        .map(|n| format!("\n    {n}"))
        .unwrap_or_default();
    format!(
        "{}  {name}  taken {}  {} bytes  {stays}{}{note}",
        s["id"].as_str().unwrap_or(""),
        local_time(&s["takenAt"], offset),
        s["restoreBytes"],
        if s["holdsForgotten"] == true {
            "  (from before a forget)"
        } else {
            ""
        }
    )
}

async fn snapshots(ctx: &Ctx<'_>, c: SnapshotsCommand) -> anyhow::Result<u8> {
    let client = ctx.client();
    let offset = local_offset();
    let (app, all) = match &c {
        SnapshotsCommand::List { app, all }
        | SnapshotsCommand::Now { app, all, .. }
        | SnapshotsCommand::Keep { app, all, .. }
        | SnapshotsCommand::Release { app, all, .. }
        | SnapshotsCommand::Rename { app, all, .. }
        | SnapshotsCommand::Delete { app, all, .. } => (app.clone(), *all),
        SnapshotsCommand::Undelete { app, .. } => (app.clone(), false),
    };
    let base = if all {
        require_snapshot_daemon(&client).await?;
        "/v1/account/snapshots".to_owned()
    } else {
        format!(
            "/v1/stores/{}/snapshots",
            snapshot_store(&client, app.as_deref()).await?
        )
    };
    let one = |id: &str| format!("{base}/{id}");
    let (v, text) = match c {
        SnapshotsCommand::List { .. } => {
            let v = client.json(Method::GET, &base, None).await?;
            let lines: Vec<String> = v["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| {
                    if all {
                        set_line(s, offset)
                    } else {
                        snapshot_line(s, offset)
                    }
                })
                .collect();
            let text = if lines.is_empty() {
                "No snapshots yet.".to_owned()
            } else {
                lines.join("\n")
            };
            (v, text)
        }
        SnapshotsCommand::Now {
            name,
            note,
            keep,
            full,
            ..
        } => {
            let body = json!({ "name": name, "note": note, "keep": keep, "full": full });
            let v = client.json(Method::POST, &base, Some(&body)).await?;
            if all {
                let v = wait_for_scope(&client, &base, v).await?;
                let key = v["id"].as_str().context("The snapshot set has no ID")?;
                let path = one(key);
                let v = complete_set_outcome(&client, &path, v).await?;
                let text = format!("Took a snapshot set: {}", set_outcome_text(&v, offset));
                let failed = v["failed"].as_u64().unwrap_or_default() > 0;
                ctx.print(&v, || text);
                return Ok(u8::from(failed));
            }
            let text = if v["created"] == false {
                format!(
                    "Nothing has changed since {}. No new snapshot was made.",
                    v["id"].as_str().unwrap_or("")
                )
            } else {
                format!("Took the snapshot {}.", v["id"].as_str().unwrap_or(""))
            };
            (v, text)
        }
        SnapshotsCommand::Keep { id, .. } => {
            let body = json!({ "kept": true });
            let v = client.json(Method::PATCH, &one(&id), Some(&body)).await?;
            if all {
                let v = complete_set_outcome(&client, &one(&id), v).await?;
                let kept = v["kept"] == true;
                let text = set_outcome_text(&v, offset);
                let failed = v["failed"].as_u64().unwrap_or_default() > 0;
                ctx.print(&v, || {
                    if kept {
                        text
                    } else {
                        format!("No snapshots were kept. {text}")
                    }
                });
                return Ok(u8::from(failed || !kept));
            }
            (v, format!("Kept {id} until you release it."))
        }
        SnapshotsCommand::Release { id, .. } => {
            let body = json!({ "kept": false });
            let v = client.json(Method::PATCH, &one(&id), Some(&body)).await?;
            if all {
                let v = complete_set_outcome(&client, &one(&id), v).await?;
                let failed = v["failed"].as_u64().unwrap_or_default() > 0 || v["kept"] == true;
                ctx.print(&v, || set_outcome_text(&v, offset));
                return Ok(u8::from(failed));
            }
            let text = if v["releasedKeep"] == false {
                format!("There was no independent keep to release for {id}.")
            } else if v["stays"] == "removing" {
                format!(
                    "Nothing else holds {id}. It will be removed on {}; you can keep it again until then.",
                    local_time(&v["staysUntil"], offset)
                )
            } else {
                format!("Stopped keeping {id}.")
            };
            (v, text)
        }
        SnapshotsCommand::Rename { id, name, note, .. } => {
            let mut body = json!({});
            if let Some(n) = name {
                body["name"] = if n.trim().is_empty() {
                    Value::Null
                } else {
                    json!(n)
                };
            }
            if let Some(n) = note {
                body["note"] = if n.trim().is_empty() {
                    Value::Null
                } else {
                    json!(n)
                };
            }
            let v = client.json(Method::PATCH, &one(&id), Some(&body)).await?;
            (v, format!("Changed {id}."))
        }
        SnapshotsCommand::Delete { id, .. } => {
            client.json(Method::DELETE, &one(&id), None).await?;
            let v = json!({ "deleted": id });
            (
                v,
                if all {
                    format!("Removed snapshot set {id}.")
                } else {
                    format!(
                        "{id} is removed in 24 hours. Until then: knoggin snapshots undelete {id}"
                    )
                },
            )
        }
        SnapshotsCommand::Undelete { id, .. } => {
            let body = json!({ "deleted": false });
            let v = client.json(Method::PATCH, &one(&id), Some(&body)).await?;
            (v, format!("{id} is no longer deleted."))
        }
    };
    ctx.print(&v, || text);
    Ok(0)
}

/// The refusal of a restore that would bring forgotten memories back.
const UNDOES_FORGETS: &str = "This snapshot is from before a forget. Restoring it brings the \
                              forgotten memories back. Add --undo-forgets to go ahead.";

/// The sentence for a restore that did not go through.
/// What `knoggin restore` says of a restore dropped before it began.
const RESTORE_DROPPED: &str = "The restore was dropped before it began: the store could not be saved or opened \
     for it (on a server, its account may be over its storage allowance or upload budget). The store is \
     unchanged; ask again later.";

/// Whether the restore `started` (as the restore route answered it) was dropped before it
/// began, by the store's last restore as `GET …/restore` now answers it (`status`, `now`):
/// that leaves the last restore as it was, another one or none (404).
fn dropped(started: &Value, status: http::StatusCode, now: &Value) -> bool {
    status == http::StatusCode::NOT_FOUND || now["id"] != started["id"]
}

fn restore_failure(r: &Value) -> String {
    let why = match r["reason"].as_str() {
        Some("snapshot_unreadable") => "it could not be read",
        Some("snapshot_missing") => "it no longer exists",
        Some("out_of_memory") => "it is too large for this machine",
        Some("format_too_new") => "it was made by a newer version",
        Some("key_unavailable") => "its key could not be opened",
        Some("forgot_meanwhile") => {
            "a memory was forgotten after you asked, and restoring would bring it back"
        }
        _ => "it could not be used",
    };
    match r["state"].as_str() {
        Some("expired") => {
            "The restore was dropped because that snapshot was removed first. The store is unchanged."
                .to_owned()
        }
        Some("cancelled") => "The restore was cancelled. The store is unchanged.".to_owned(),
        _ => format!("That snapshot could not be used ({why}). The store is unchanged."),
    }
}

async fn restore(ctx: &Ctx<'_>, a: RestoreArgs) -> anyhow::Result<u8> {
    let client = ctx.client();
    let offset = local_offset();
    if a.all {
        require_snapshot_daemon(&client).await?;
        return restore_scope(ctx, &client, &a, offset).await;
    }
    let path = format!(
        "/v1/stores/{}/restore",
        snapshot_store(&client, a.app.as_deref()).await?
    );
    let label = store_label(a.app.as_deref());
    let undo_hint = match &a.app {
        Some(app) => format!("knoggin restore --undo --app {app}"),
        None => "knoggin restore --undo".to_owned(),
    };
    if a.cancel {
        client.json(Method::DELETE, &path, None).await?;
        ctx.print(&json!({ "cancelled": true }), || {
            format!("Cancelled the restore of {label}. The store is unchanged.")
        });
        return Ok(0);
    }
    let started = if a.undo {
        let last = client.json(Method::GET, &path, None).await?;
        let body = json!({ "restore": last["id"], "undoForgets": a.undo_forgets });
        client
            .json(Method::POST, &format!("{path}/undo"), Some(&body))
            .await?
    } else {
        let mut body = if let Some(id) = &a.id {
            json!({ "snapshot": id })
        } else if let Some(at) = &a.at {
            json!({ "at": parse_at(at, offset)? })
        } else if let Some(ago) = &a.ago {
            json!({ "at": parse_ago(ago, daemon::now_ms())? })
        } else {
            let base = path.replace("/restore", "/snapshots");
            let v = client.json(Method::GET, &base, None).await?;
            ctx.print(&v, || {
                let mut lines: Vec<String> = v["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|s| snapshot_line(s, offset))
                    .collect();
                lines.push(
                    "Pick one: knoggin restore <id>, --at <time> or --ago <N>(m|h|d).".into(),
                );
                lines.join("\n")
            });
            return Ok(0);
        };
        body["undoForgets"] = json!(a.undo_forgets);
        body["dryRun"] = json!(true);
        let plan = client.json(Method::POST, &path, Some(&body)).await?;
        let pick = &plan["stores"][0]["snapshot"];
        let plan_text = format!(
            "Restore {label} to {} ({}).{}",
            pick["id"].as_str().unwrap_or(""),
            local_time(&pick["takenAt"], offset),
            if plan["bringsBackForgotten"] == true {
                " This brings back memories that were forgotten since."
            } else {
                ""
            }
        );
        if a.dry_run {
            ctx.print(&plan, || plan_text);
            return Ok(0);
        }
        if !a.yes && ctx.json {
            // The question cannot be part of JSON output.
            return Err(Failure {
                exit: 2,
                message: "`restore --json` needs `--yes`".into(),
            }
            .into());
        }
        if plan["bringsBackForgotten"] == true && !a.undo_forgets {
            return Err(Failure {
                exit: 1,
                message: UNDOES_FORGETS.into(),
            }
            .into());
        }
        if !a.yes {
            println!("{plan_text}");
            print!("Restore? Type yes: ");
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            std::io::stdin().lock().read_line(&mut answer)?;
            if answer.trim() != "yes" {
                println!("Nothing was restored.");
                return Ok(1);
            }
        }
        // The snapshot the plan showed, not the time again: if it went meanwhile, the
        // restore is refused instead of going to another one.
        let body = json!({ "snapshot": pick["id"], "undoForgets": a.undo_forgets });
        match client.json(Method::POST, &path, Some(&body)).await {
            Ok(v) => v,
            Err(e) if e.to_string().contains("would_undo_forget") => {
                return Err(Failure {
                    exit: 1,
                    message: UNDOES_FORGETS.into(),
                }
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    };
    // It waits until the restore is done. One dropped before it began leaves the store's
    // last restore as it was: another one, or none.
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    let mut last = started.clone();
    while matches!(last["state"].as_str(), Some("waiting" | "running")) {
        if std::time::Instant::now() > deadline {
            bail!("the restore of {label} is still running; `knoggin restore` shows it");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let reply = client
            .call(Method::GET, &path, &[], None)
            .await
            .map_err(Failure::from)?;
        let status = reply.status;
        if status != http::StatusCode::NOT_FOUND {
            last = reply.ok()?;
        }
        if dropped(&started, status, &last) {
            return Err(Failure {
                exit: 1,
                message: RESTORE_DROPPED.into(),
            }
            .into());
        }
    }
    if last["state"] != "done" {
        let text = restore_failure(&last);
        if ctx.json {
            println!("{last}");
        }
        return Err(Failure {
            exit: 1,
            message: text,
        }
        .into());
    }
    let to = &last["stores"][0]["snapshot"];
    ctx.print(&last, || {
        format!(
            "Restored {label} to {}. To undo: {undo_hint}",
            local_day_minute(&to["takenAt"], offset)
        )
    });
    Ok(0)
}

async fn import(ctx: &Ctx<'_>, args: ImportArgs) -> anyhow::Result<u8> {
    let client = ctx.client();
    match (args.source, args.file) {
        (Some(ImportSource::Recalld { dir, app }), _) => {
            let store = store_of(&client, app.as_deref()).await?;
            if !ctx.json {
                eprintln!(
                    "knoggin: reading {}; its two database files are copied into {} while they are read, \
                     with memory text in plain text, and deleted afterwards",
                    dir.display(),
                    ctx.home.run().display()
                );
            }
            let s = transfer::import_recalld(&client, &ctx.home, store.as_deref(), &dir).await?;
            let v = serde_json::to_value(&s)?;
            ctx.print(&v, || {
                let mut t = format!(
                    "Namespaces: {}\nMemories: {} full, {} summary, {} ghost\nForgotten memories skipped: {}\n\
                     Edges: {}\nEdges skipped: {}\nWaiting for embedding: {}\nErrors: {}",
                    s.namespaces, s.memories.full, s.memories.summary, s.memories.ghost, s.forgotten_skipped,
                    s.edges, s.edges_skipped, s.pending_embedding, s.errors
                );
                for r in &s.renamed {
                    t.push_str(&format!("\nRenamed {:?} to {:?}", r.from, r.to));
                }
                t.push_str("\nThe daemon embeds them in the background; `knoggin reembed` shows progress.");
                t
            });
            Ok(if s.errors > 0 { 1 } else { 0 })
        }
        (None, Some(file)) => {
            let store = store_of(&client, args.app.as_deref()).await?;
            let on_conflict = match args.on_conflict {
                Conflict::Skip => OnConflict::Skip,
                Conflict::Error => OnConflict::Error,
            };
            let v = transfer::import_file(&client, store.as_deref(), on_conflict, &file).await?;
            ctx.print(&v, || {
                let mut t = format!(
                    "Imported {} lines, skipped {}.",
                    v["imported"], v["skipped"]
                );
                for e in v["errors"].as_array().into_iter().flatten() {
                    t.push_str(&format!(
                        "\nline {}: {} ({})",
                        e["line"],
                        e["message"].as_str().unwrap_or(""),
                        e["code"].as_str().unwrap_or("")
                    ));
                }
                t
            });
            let failed = v["errors"].as_array().is_some_and(|e| !e.is_empty());
            Ok(u8::from(failed))
        }
        (None, None) => bail!("name an export file, or `import recalld <dir>`"),
    }
}

async fn reembed(ctx: &Ctx<'_>, app: Option<&str>) -> anyhow::Result<u8> {
    let client = ctx.client();
    let id = store_id(&client, app).await?;
    let store = store_of(&client, app).await?;
    // Opens the store, if it is parked.
    client
        .json_on(Method::GET, "/v1/namespaces", store.as_deref(), None)
        .await?;
    loop {
        let st = client
            .json(Method::GET, &format!("/v1/stores/{id}/status"), None)
            .await?;
        let pending = st["embedding"]["pending"].as_u64().unwrap_or(0);
        let total = st["embedding"]["total"].as_u64().unwrap_or(0);
        if !ctx.json {
            println!(
                "{} of {total} embedded, {pending} waiting",
                total.saturating_sub(pending)
            );
        }
        if pending == 0 {
            ctx.print(&st, String::new);
            return Ok(0);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn key(ctx: &Ctx<'_>, config: &Config, c: KeyCommand) -> anyhow::Result<u8> {
    match c {
        KeyCommand::Export { out } => {
            let (cf, h, o) = (config.clone(), ctx.home.clone(), out.clone());
            tokio::task::spawn_blocking(move || keys::export(&cf, &h, &o))
                .await
                .map_err(|_| anyhow!("internal error"))??;
            eprintln!(
                "knoggin: anyone with {} and the data folder can read the memories; keep it apart from the data",
                out.display()
            );
            ctx.print(&json!({ "out": out.display().to_string() }), || {
                format!("Wrote {}.", out.display())
            });
        }
        KeyCommand::Import { file } => {
            let (cf, h, f) = (config.clone(), ctx.home.clone(), file.clone());
            let source = tokio::task::spawn_blocking(move || keys::import(&cf, &h, &f))
                .await
                .map_err(|_| anyhow!("internal error"))??;
            ctx.print(&json!({ "source": source.as_str() }), || {
                format!("Loaded the master key into the {}.", source.as_str())
            });
        }
        KeyCommand::Generate { out } => {
            let set = knoggin_crypto::MasterKeySet::generate()?;
            knoggin_crypto::source::create_key_file(&out, &set)
                .with_context(|| format!("writing {}", out.display()))?;
            ctx.print(
                &json!({ "out": out.display().to_string(), "kekId": set.current_kek_id() }),
                || {
                    format!(
                        "Wrote the key set {} to {}.",
                        set.current_kek_id(),
                        out.display()
                    )
                },
            );
        }
        KeyCommand::Rotate => {
            let r = keys::rotate(config, &ctx.home).await?;
            let days = config.retention.days;
            ctx.print(&serde_json::to_value(&r)?, || {
                format!(
                    "The master key is {}. The state file's key and the field key are new, {} \
                     records are sealed again, and {} sessions ended: sign in again. Every \
                     store's next open makes its key under the new master key.\nSnapshots \
                     written before now stay readable with the old key until they expire: \
                     automatic snapshots within {days} days, and the newest files of an idle \
                     local store until it is next written.",
                    r.kek_id, r.items_resealed, r.sessions_ended
                )
            });
        }
    }
    Ok(0)
}

async fn model_command(ctx: &Ctx<'_>, config: &Config, c: ModelCommand) -> anyhow::Result<u8> {
    match c {
        ModelCommand::Fetch { dir } => {
            if dir.is_none() && !config.model.download {
                bail!(
                    "model.download is false, so nothing is written to model.dir {}; \
                     give `--dir <dir>` to fetch the files elsewhere",
                    config.model.dir.display()
                );
            }
            let root = dir.unwrap_or_else(|| config.model.dir.clone());
            let mut last = 0u64;
            let path = model::fetch(&root, |done, total| {
                // One line per 10%.
                let tenth = done.saturating_mul(10) / total.max(1);
                if tenth > last && !ctx.json {
                    last = tenth;
                    eprintln!("knoggin: {done} of {total} bytes");
                }
            })
            .await?;
            ctx.print(&json!({ "dir": path.display().to_string() }), || {
                format!("The model files are in {}.", path.display())
            });
            Ok(0)
        }
        ModelCommand::Verify => {
            let library = model::library_or_hint(ctx.env.ort_dylib.as_deref())?;
            let root = config.model.dir.clone();
            let v = tokio::task::spawn_blocking(move || model::verify(&root, &library))
                .await
                .map_err(|_| anyhow!("internal error"))??;
            let value = serde_json::to_value(&v)?;
            ctx.print(&value, || flat_text(&value));
            Ok(u8::from(!v.ok))
        }
    }
}

/// What `knoggin status` adds for `state_rolled_back`.
const ROLLED_BACK: &str = "\nThe data folder is older than the newest one this machine has seen, or the record \
     of it is missing. If you restored a backup on purpose: `knoggin stop`, then `knoggin state \
     accept-restore`.";

async fn accept_restore(ctx: &Ctx<'_>, config: &Config, yes: bool) -> anyhow::Result<u8> {
    if ctx.json && !yes {
        // The question cannot be part of JSON output.
        return Err(Failure {
            exit: 2,
            message: "`state accept-restore --json` needs `--yes`".into(),
        }
        .into());
    }
    let h = ctx.home.clone();
    let _lock = tokio::task::spawn_blocking(move || keys::hold_daemon_lock(&h))
        .await
        .map_err(|_| anyhow!("internal error"))??;
    let r = daemon::restore(config, &ctx.home).await?;
    let mut out = serde_json::to_value(&r)?;
    if !r.rolled_back() {
        out["accepted"] = json!(false);
        ctx.print(&out, || {
            format!(
                "This state file (sequence {}) is not older than the newest one this machine has \
                 seen. There is nothing to accept.",
                r.sequence
            )
        });
        return Ok(0);
    }
    if !ctx.json {
        let seen = r.anchor.map_or_else(
            || "This machine has no record of the sequence it last saw.".to_owned(),
            |a| format!("This machine last saw sequence {a}."),
        );
        println!(
            "This state file was written at {} (sequence {}). {seen} Accepting it brings back \
             what changed after {}: revoked API keys, deleted apps, ended sessions.",
            r.written_at, r.sequence, r.written_at
        );
    }
    if !yes {
        print!("Accept it? Type yes: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            println!("Nothing was changed.");
            return Ok(1);
        }
    }
    let sequence = r.sequence;
    r.accept().await?;
    out["accepted"] = json!(true);
    ctx.print(&out, || {
        format!("Accepted sequence {sequence}. Start Knoggin with `knoggin start`.")
    });
    Ok(0)
}

async fn use_previous(ctx: &Ctx<'_>, config: &Config, yes: bool) -> anyhow::Result<u8> {
    if ctx.json && !yes {
        // The question cannot be part of JSON output.
        return Err(Failure {
            exit: 2,
            message: "`state use-previous --json` needs `--yes`".into(),
        }
        .into());
    }
    let Some(p) = daemon::previous(config, &ctx.home).await? else {
        bail!("there is no earlier state file to fall back to");
    };
    if !ctx.json {
        println!(
            "The previous state file {} was written at {}. It holds {} stores and {} API keys.\n\
             Anything changed after that time is undone: apps, keys, revocations and deletions.",
            p.file, p.written_at, p.stores, p.keys
        );
        for s in &p.unrecorded_stores {
            println!(
                "The store folder {s} has no record in it; `knoggin admin snapshot export` still reads its snapshots."
            );
        }
    }
    if !yes {
        print!("Use it? Type yes: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            println!("Nothing was changed.");
            return Ok(1);
        }
    }
    let bad = daemon::use_previous(config, &ctx.home, &p).await?;
    let moved = bad.map(|b| b.display().to_string());
    let mut out = serde_json::to_value(&p)?;
    out["setAside"] = json!(moved);
    ctx.print(&out, || {
        format!(
            "Moved the newest state file aside to {}.",
            moved.as_deref().unwrap_or("?")
        )
    });
    Ok(0)
}

async fn healthcheck(ctx: &Ctx<'_>, url: Option<String>) -> anyhow::Result<u8> {
    let ready = match url {
        // The address as given, such as `http://127.0.0.1:8080/readyz`.
        Some(url) => {
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?;
            http.get(url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        }
        None => ctx
            .client()
            .json(Method::GET, "/readyz", None)
            .await
            .is_ok(),
    };
    ctx.print(&json!({ "ready": ready }), || {
        if ready { "ready" } else { "not ready" }.into()
    });
    Ok(u8::from(!ready))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[test]
    fn snapshot_set_pages_keep_one_outcome_and_its_full_count() {
        use serde_json::json;

        use super::merge_set_failure_page;

        let mut first = json!({
            "failureVersion": "old", "failed": 2, "nextFailureCursor": "next",
            "failedStores": [{"name": "First store", "reason": "quota"}],
        });
        let different = json!({
            "failureVersion": "new", "failed": 2, "nextFailureCursor": null,
            "failedStores": [{"name": "Other store", "reason": "snapshot_limit"}],
        });
        let original = first.clone();
        assert!(merge_set_failure_page(&mut first, different).is_err());
        assert_eq!(first, original);
        assert!(merge_set_failure_page(&mut first, json!({
            "failureVersion": "old", "failed": 2, "nextFailureCursor": null, "failedStores": [],
        })).is_err());
        merge_set_failure_page(
            &mut first,
            json!({
                "failureVersion": "old", "failed": 2, "nextFailureCursor": null,
                "failedStores": [{"name": "Second store", "reason": "quota"}],
            }),
        )
        .unwrap();
        assert_eq!(first["failedStores"].as_array().unwrap().len(), 2);
        assert_eq!(first["failedStores"][1]["name"], "Second store");
        assert!(first["nextFailureCursor"].is_null());
    }

    #[test]
    fn admin_scope_snapshot_text_names_shared_and_deleted_store_skips() {
        use serde_json::json;

        use super::admin_scope_snapshot_text;

        let text = admin_scope_snapshot_text(&json!({"stores": [
            {"storeId":"a", "state":"skipped", "reason":"shared"},
            {"storeId":"b", "state":"skipped", "reason":"deleted"},
        ]}));
        assert_eq!(
            text,
            "Store a (skipped: shared)\nStore b (skipped: deleted)"
        );
    }

    #[test]
    fn a_restore_is_dropped_when_the_last_restore_is_another_or_none() {
        use http::StatusCode;
        use serde_json::json;
        let started = json!({ "id": "b", "state": "waiting" });
        let ours = json!({ "id": "b", "state": "done" });
        let earlier = json!({ "id": "a", "state": "done" });
        assert!(!super::dropped(&started, StatusCode::OK, &ours));
        assert!(super::dropped(&started, StatusCode::OK, &earlier));
        assert!(super::dropped(&started, StatusCode::NOT_FOUND, &started));
    }

    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::testing::{TestClock, test_field_keys};
    use knoggin_state::{LocalFileDb, NewStore, NewUser, StateDb, Users};

    #[tokio::test]
    async fn an_email_names_every_account_whose_verified_email_it_is_in_any_case() {
        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let users = Users::new(db, Arc::new(test_field_keys()));
        let mut ids = Vec::new();
        for (subject, email, verified) in [
            ("a", "Pat@Example.com", true),
            ("b", "pat@example.com", true),
            ("c", "pat@example.com", false),
            ("d", "other@example.com", true),
        ] {
            let id = UserId::from_uuid(uuid::Uuid::now_v7());
            users
                .create(
                    NewUser {
                        id,
                        issuer: "https://idp.example".into(),
                        subject: Sensitive::new(subject.into()),
                        email: Some(Sensitive::new(email.into())),
                        email_verified: verified,
                        name: None,
                    },
                    NewStore {
                        id: StoreId::from_uuid(uuid::Uuid::now_v7()),
                        name: Sensitive::new("Personal".into()),
                    },
                    clock.now(),
                )
                .await
                .unwrap();
            ids.push(id);
        }
        let mut found: Vec<UserId> = super::users_with_email(&users, "PAT@example.COM")
            .await
            .unwrap()
            .into_iter()
            .map(|u| u.value.id)
            .collect();
        found.sort_by_key(|id| id.uuid());
        assert_eq!(found, ids[..2].to_vec());
        assert!(
            super::users_with_email(&users, "nobody@example.com")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn admin_full_copy_selects_one_store_or_all_stores() {
        use clap::Parser as _;

        let parse = |args: &[&str]| {
            let mut words = vec!["knoggin", "admin", "full-copy"];
            words.extend_from_slice(args);
            match super::Cli::try_parse_from(words).unwrap().command {
                super::Command::Admin(super::AdminCommand::FullCopy { store }) => store,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(parse(&[]), None);
        let id = uuid::Uuid::now_v7().to_string();
        assert_eq!(parse(&["--store", &id]), Some(id));
    }

    #[test]
    fn admin_restore_reads_at_in_utc_and_undo_as_a_restore_id() {
        use clap::Parser as _;
        use knoggin_core::Timestamp;

        use super::{AdminCommand, Cli, Command};
        let parse = |extra: &[&str]| {
            let mut all = vec!["knoggin", "admin", "restore", "--store", "x"];
            all.extend_from_slice(extra);
            Cli::try_parse_from(all)
        };
        let asked = |cli: Cli| match cli.command {
            Command::Admin(AdminCommand::Restore { at, undo, .. }) => (at, undo),
            other => panic!("{other:?}"),
        };
        let t = Timestamp::parse_rfc3339("2026-11-27T14:05:00Z").unwrap();
        for at in ["2026-11-27 14:05", "2026-11-27T15:05:00+01:00"] {
            assert_eq!(
                asked(parse(&["--at", at]).unwrap()),
                (Some(t), None),
                "{at}"
            );
        }
        let id = uuid::Uuid::now_v7();
        assert_eq!(
            asked(parse(&["--undo", &id.to_string()]).unwrap()),
            (None, Some(id))
        );
        for bad in [
            ["--at", "yesterday"],
            ["--undo", "1-1"],
            ["--at", "2026-11-27"],
        ] {
            let e = parse(&bad).unwrap_err();
            assert!(e.to_string().contains(bad[0]), "{bad:?}: {e}");
        }
    }

    #[test]
    fn admin_snapshots_prints_each_snapshots_storage_and_path() {
        let line = super::admin_snapshot_line(&serde_json::json!({
            "name": "0000000007-0000000002", "path": "stores/s/snapshots/0000000007-0000000002",
            "storage": "changes", "prev": "0000000007-0000000001", "sizeBytes": 9,
            "lastModified": "2026-11-27T14:05:00Z", "retainedBecause": "newest",
            "removeAt": null, "holdsForgotten": false
        }));
        assert_eq!(
            line,
            "0000000007-0000000002  changes  on 0000000007-0000000001  \
             stores/s/snapshots/0000000007-0000000002  9 bytes  2026-11-27T14:05:00Z  newest"
        );
    }

    #[test]
    fn the_app_list_shows_which_apps_are_isolated() {
        let app = |isolated: bool| {
            super::app_line(&serde_json::json!({
                "id": "0193b7c2", "name": "Agent", "kind": "app", "status": "active",
                "memoryCount": 3, "isolated": isolated
            }))
        };
        assert_eq!(
            app(true),
            "0193b7c2  Agent (app, active, isolated), 3 memories"
        );
        assert_eq!(app(false), "0193b7c2  Agent (app, active), 3 memories");
    }

    #[test]
    fn a_snapshot_with_no_time_of_its_own_says_so() {
        let line = |stays: &str, until: serde_json::Value| {
            super::snapshot_line(
                &serde_json::json!({
                    "id": "0000000001-0000000002", "name": "Before the cleanup",
                    "nameIsDefault": false, "kind": "manual", "stays": stays,
                    "staysUntil": until, "restoreBytes": 2048
                }),
                0,
            )
        };
        let at = serde_json::json!("2026-12-04T10:00:00Z");
        assert!(line("thinning", at.clone()).contains("may thin out before 2026-12-04 10:00"));
        assert!(line("thinning", serde_json::Value::Null).contains("may thin out at any time"));
        assert!(line("removing", at).contains("removed 2026-12-04 10:00"));
        assert!(line("removing", serde_json::Value::Null).contains("removed at the next clean-up"));
    }

    #[test]
    fn retire_before_prints_one_document_and_exits_1_when_the_wait_or_the_stop_falls_short() {
        use knoggin_core::Timestamp;
        use knoggin_server::admin::StopAll;
        use serde_json::json;

        use super::retire_report;
        let t = Timestamp::from_millis(1_700_000_000_000);
        let at = t.to_string();
        let stop = |stopped, left| Some(StopAll { stopped, left });

        assert_eq!(
            retire_report(2, None, None),
            (
                json!({ "activeLeases": 2 }),
                "2 leases are still active.".into(),
                0
            )
        );
        assert_eq!(
            retire_report(0, Some((t, 300, Some(0))), None),
            (
                json!({ "activeLeases": 0, "running": 0 }),
                format!("0 leases are still active.\nno container started before {at} is running"),
                0
            )
        );
        assert_eq!(
            retire_report(1, Some((t, 300, Some(3))), None),
            (
                json!({ "activeLeases": 1, "running": 3 }),
                format!(
                    "1 leases are still active.\n3 containers started before {at} are still running after 300 s"
                ),
                1
            )
        );
        // The last look failed (the error went to stderr).
        assert_eq!(
            retire_report(1, Some((t, 5, None)), None),
            (
                json!({ "activeLeases": 1, "running": null }),
                "1 leases are still active.".into(),
                1
            )
        );
        assert_eq!(
            retire_report(0, Some((t, 300, Some(0))), stop(2, Some(0))),
            (
                json!({ "activeLeases": 0, "running": 0, "stoppedPods": 2, "podsLeft": 0 }),
                format!(
                    "0 leases are still active.\nno container started before {at} is running\n\
                     no router launches a user container until `admin retire-before clear`\n\
                     stopped 2 user pods"
                ),
                0
            )
        );
        // A failed wait still fails the command when the stop goes well.
        assert_eq!(
            retire_report(0, Some((t, 300, Some(1))), stop(3, Some(0))).2,
            1
        );
        let (value, text, code) = retire_report(0, Some((t, 300, Some(0))), stop(1, Some(2)));
        assert_eq!(code, 1);
        assert_eq!(value["podsLeft"], 2);
        assert!(text.ends_with("stopped 1 user pods\n2 user pods are still there after 150 s"));
        let (value, text, code) = retire_report(0, Some((t, 300, Some(0))), stop(1, None));
        assert_eq!(code, 1);
        assert_eq!(value["podsLeft"], json!(null));
        assert!(text.ends_with(
            "stopped 1 user pods\nthe cluster API could not be reached to see whether user pods are left after 150 s"
        ));
    }
}
