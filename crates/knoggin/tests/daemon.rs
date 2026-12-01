// SPDX-License-Identifier: AGPL-3.0-only
//! The daemon's start-up, locked mode and shut-down, each in a temporary home in test
//! mode.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;
use support::{Home, refused};

fn state_files(home: &Home) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(home.data().join("state"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v.sort();
    v
}

fn snapshot_files(home: &Home) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for store in std::fs::read_dir(home.data().join("stores"))
        .unwrap()
        .flatten()
    {
        for f in std::fs::read_dir(store.path()).unwrap().flatten() {
            out.push(f.path());
        }
    }
    out.sort();
    out
}

/// Every file under the data folder with its bytes: "nothing written" compares two of these.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            out.extend(tree(&e.path()));
        } else {
            out.push((e.path(), std::fs::read(e.path()).unwrap()));
        }
    }
    out.sort();
    out
}

/// A home with one saved memory, stopped cleanly.
fn used_home() -> Home {
    let home = Home::new();
    let mut d = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "kept across restarts" })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(d.stop(), 0, "{}", d.stderr());
    home
}

/// Every API route: each path and method of `docs/openapi.json` (path parameters filled
/// with an ID), and the MCP endpoints.
fn api_routes() -> Vec<(String, String)> {
    let doc: serde_json::Value = serde_json::from_slice(
        &std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.json"))
            .unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        if path == "/healthz" || path == "/readyz" {
            continue;
        }
        let filled = path
            .split('/')
            .map(|seg| {
                if seg.starts_with('{') {
                    "01a21617-0000-7000-8000-000000000001"
                } else {
                    seg
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        for method in item.as_object().unwrap().keys() {
            out.push((method.to_uppercase(), filled.clone()));
        }
    }
    for path in ["/mcp", "/mcp/plugin"] {
        for method in ["GET", "POST", "DELETE"] {
            out.push((method.into(), path.into()));
        }
    }
    assert!(out.len() > 40, "{}", out.len());
    out
}

fn assert_locked(home: &Home, reason: &str) {
    for (method, path) in api_routes() {
        let body = (method != "GET").then(|| json!({}));
        let r = home.sock(&method, &path, &[], body.as_ref());
        assert_eq!(
            r.json()["error"]["code"],
            "store_locked",
            "{method} {path}: {}",
            r.text()
        );
        assert_eq!(r.json()["error"]["reason"], reason, "{method} {path}");
    }
    let r = home.sock("GET", "/v1/session", &[], None);
    assert!(r.json()["error"]["docsUrl"].is_string(), "{}", r.text());
    assert_eq!(home.sock("GET", "/healthz", &[], None).status, 200);
    assert_eq!(
        home.sock("GET", "/readyz", &[], None).json()["status"],
        "ready"
    );
    assert_eq!(home.run(&["status"]).code, 4);
}

#[test]
fn a_first_run_makes_the_key_the_state_and_the_personal_store() {
    let home = Home::new();
    let mut d = home.daemon();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.data().join("key-source.json")).unwrap())
            .unwrap();
    assert_eq!(record["source"], "key_file");
    assert!(record["kekId"].as_str().unwrap().starts_with("local:"));
    let key = home.root().join("master.key");
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!state_files(&home).is_empty());
    let stores = home.sock("GET", "/v1/stores", &[], None).json();
    assert_eq!(stores["items"][0]["kind"], "personal");
    assert_eq!(stores["items"][0]["name"], "Personal");
    assert!(
        d.stderr()
            .contains("Losing every copy of the master key loses the data"),
        "{}",
        d.stderr()
    );
    // The socket has mode 0600, and the folders 0700.
    let sock = std::fs::metadata(home.socket()).unwrap();
    assert!(sock.file_type().is_socket());
    assert_eq!(sock.permissions().mode() & 0o777, 0o600);
    for dir in [home.root(), home.root().join("run"), home.data()] {
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let lock = std::fs::metadata(home.root().join("run/daemon.lock")).unwrap();
    assert_eq!(lock.permissions().mode() & 0o777, 0o600);
    assert_eq!(d.stop(), 0);
}

#[test]
fn an_interrupted_first_run_carries_on() {
    let home = Home::new();
    let mut d = home.daemon();
    let kek = std::fs::read(home.data().join("key-source.json")).unwrap();
    d.stop();
    // The key and its record exist, but no state file, no snapshot and no anchor: the
    // anchor is written only after the first state file.
    for f in state_files(&home) {
        std::fs::remove_file(f).unwrap();
    }
    assert!(snapshot_files(&home).is_empty());
    std::fs::remove_file(anchor_file(&home.root())).unwrap();
    let mut d = home.daemon();
    assert_eq!(
        std::fs::read(home.data().join("key-source.json")).unwrap(),
        kek
    );
    let stores = home.sock("GET", "/v1/stores", &[], None);
    assert_eq!(stores.status, 200, "{}", stores.text());
    d.stop();
    assert_eq!(anchor(&home), newest_sequence(&home));
}

#[test]
fn a_missing_key_locks_the_install_and_writes_nothing() {
    let home = used_home();
    std::fs::remove_file(home.root().join("master.key")).unwrap();
    let before = tree(&home.data());
    let mut d = home.daemon();
    assert_locked(&home, "master_key_missing");
    assert_eq!(d.stop(), 0);
    assert_eq!(
        tree(&home.data()),
        before,
        "the locked daemon wrote into the data folder"
    );
}

#[test]
fn an_unreadable_state_file_locks_without_falling_back_until_use_previous() {
    let home = used_home();
    let files = state_files(&home);
    assert!(files.len() >= 2, "{files:?}");
    std::fs::write(files.last().unwrap(), b"not a state file").unwrap();
    let before = tree(&home.data());
    let mut d = home.daemon();
    assert_locked(&home, "state_unreadable");
    // A restore says why it cannot run, and how to get out of it.
    let o = home.run(&["restore", "--ago", "1h", "--yes"]);
    assert_eq!(o.code, 4, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("knoggin state use-previous"),
        "{}",
        o.stderr
    );
    // `use-previous` refuses while the daemon runs.
    assert_ne!(home.run(&["state", "use-previous", "--yes"]).code, 0);
    assert_eq!(d.stop(), 0);
    assert_eq!(tree(&home.data()), before);
    let o = home.run(&["state", "use-previous", "--yes"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("undone"), "{}", o.stdout);
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["items"][0]["summary"], "kept across restarts");
    d.stop();
}

#[test]
fn snapshots_without_a_state_file_lock_as_state_missing() {
    let home = used_home();
    assert!(!snapshot_files(&home).is_empty());
    for f in state_files(&home) {
        std::fs::remove_file(f).unwrap();
    }
    let mut d = home.daemon();
    assert_locked(&home, "state_missing");
    d.stop();
    assert!(
        state_files(&home).is_empty(),
        "an empty install was made beside the stores"
    );
}

#[test]
fn changes_without_a_full_copy_or_state_file_lock_as_state_missing() {
    let home = used_home();
    let files = snapshot_files(&home);
    let store = files.first().unwrap().parent().unwrap().to_owned();
    for file in files.into_iter().chain(state_files(&home)) {
        std::fs::remove_file(file).unwrap();
    }
    std::fs::write(
        store.join("0000000002-0000000001.0000000001-0000000001.kgc"),
        b"remaining change file",
    )
    .unwrap();
    let before = tree(&home.data());
    let mut d = home.daemon();
    assert_locked(&home, "state_missing");
    d.stop();
    assert_eq!(tree(&home.data()), before);
}

#[test]
fn a_second_daemon_says_one_is_running() {
    let home = Home::new();
    let mut d = home.daemon();
    let o = home.run(&["daemon"]);
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("already running"), "{}", o.stderr);
    d.stop();
}

#[test]
fn a_stale_socket_is_replaced_and_a_crash_leaves_no_lock_behind() {
    let home = Home::new();
    std::fs::create_dir_all(home.root().join("run")).unwrap();
    for dir in [home.root(), home.root().join("run")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(home.socket(), b"left over").unwrap();
    let mut d = home.daemon();
    assert!(
        std::fs::metadata(home.socket())
            .unwrap()
            .file_type()
            .is_socket()
    );
    d.kill();
    // The socket file of the crashed daemon is still there; the next start replaces it.
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/healthz", &[], None).status, 200);
    d.stop();
}

#[test]
fn a_clean_stop_leaves_a_readable_snapshot_and_no_lock() {
    let home = used_home();
    let snaps = snapshot_files(&home);
    assert!(!snaps.is_empty());
    assert!(!home.socket().exists());
    // The key commands run only when no daemon holds the lock.
    let out = home.dir.path().join("key.json");
    assert_eq!(
        home.run(&["key", "export", "--out", out.to_str().unwrap()])
            .code,
        0
    );
    let export = home.dir.path().join("store.jsonl");
    let o = home.run(&[
        "admin",
        "snapshot",
        "export",
        snaps.last().unwrap().to_str().unwrap(),
        "--out",
        export.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let text = std::fs::read_to_string(&export).unwrap();
    assert!(text.contains("kept across restarts"));
    assert_eq!(
        std::fs::metadata(&export).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let i = home.json(&[
        "admin",
        "snapshot",
        "inspect",
        snaps.last().unwrap().to_str().unwrap(),
    ]);
    assert_eq!(i["containerFormat"], 1);
}

fn chmod(path: &Path, mode: u32) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The start-up checks of the settings, folders and key file: each refusal, on the process.
#[test]
fn start_up_refuses_unsafe_settings_folders_and_key_files() {
    // A folder that group or others can write: home, run, data, state, stores, key folder.
    for (dir, mode) in [
        ("", 0o770),
        ("run", 0o777),
        ("data", 0o777),
        ("data/state", 0o770),
        ("data/stores", 0o707),
        ("keys", 0o777),
    ] {
        let home = Home::new();
        let key = home.root().join("keys/master.key");
        let home = home.with("KNOGGIN_LOCAL__MASTER_KEY_FILE", key.to_str().unwrap());
        chmod(&home.root(), 0o700);
        chmod(&home.root().join(dir), mode);
        let e = refused(&home);
        assert!(e.contains("cannot write"), "{dir}: {e}");
    }
    // A key file with any permission bit for group or others.
    let home = Home::new();
    let mut d = home.daemon();
    d.stop();
    let key = home.root().join("master.key");
    for mode in [0o640, 0o604, 0o660] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        let e = refused(&home);
        assert!(e.contains("no permission for group"), "{mode:o}: {e}");
    }
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    // The key file inside the data folder.
    let other = Home::new();
    let inside = other.data().join("master.key");
    let e = refused(&other.with("KNOGGIN_LOCAL__MASTER_KEY_FILE", inside.to_str().unwrap()));
    assert!(e.contains("inside local.data_dir"), "{e}");
    // A socket path longer than 100 bytes.
    let long = Home::new();
    let root = long.dir.path().join("h".repeat(100));
    let e = refused(&long.with("KNOGGIN_HOME", root.to_str().unwrap()));
    assert!(e.contains("longer than"), "{e}");
    // A bind that is not loopback, in both sign-in modes.
    for mode in ["none", "oauth"] {
        let home = Home::new()
            .with("KNOGGIN_SERVER__BIND", "0.0.0.0:0")
            .with("KNOGGIN_AUTH__MODE", mode);
        assert!(refused(&home).contains("loopback"), "{mode}");
    }
    // Sign-in on: allowed emails required, domains refused, an https public address.
    let oauth = || {
        Home::new()
            .with("KNOGGIN_AUTH__MODE", "oauth")
            .with("KNOGGIN_SERVER__PUBLIC_URL", "http://127.0.0.1:7690")
    };
    assert!(refused(&oauth()).contains("allowed_emails"));
    let e = refused(
        &oauth()
            .with("KNOGGIN_AUTH__ALLOWED_EMAILS", "me@example.com")
            .with("KNOGGIN_AUTH__ALLOWED_EMAIL_DOMAINS", "example.com"),
    );
    assert!(e.contains("allowed_email_domains"), "{e}");
    // Open sign-up, in either sign-in mode.
    for mode in ["none", "oauth"] {
        let e = refused(
            &Home::new()
                .with("KNOGGIN_AUTH__MODE", mode)
                .with("KNOGGIN_AUTH__OPEN_SIGN_UP", "true")
                .with("KNOGGIN_AUTH__ALLOWED_EMAILS", "me@example.com"),
        );
        assert!(
            e.contains("the daemon refuses auth.open_sign_up: anyone with an account at the provider could read your memories"),
            "{mode}: {e}"
        );
    }
    let e = refused(
        &Home::new()
            .with("KNOGGIN_AUTH__MODE", "oauth")
            .with("KNOGGIN_AUTH__ALLOWED_EMAILS", "me@example.com")
            .with(
                "KNOGGIN_SERVER__PUBLIC_URL",
                "http://localhost.example:7690",
            ),
    );
    assert!(e.contains("public_url"), "{e}");
    // Test mode and a public address that is not loopback.
    let e = refused(&Home::new().with("KNOGGIN_SERVER__PUBLIC_URL", "https://memory.example.com"));
    assert!(e.contains("test mode refuses"), "{e}");
    // The identity provider's event sync is a router's.
    let home = Home::new();
    let key = home.dir.path().join("workos_api_key");
    std::fs::write(&key, "sk_test\n").unwrap();
    let e = refused(&home.with("KNOGGIN_AUTH__WORKOS_API_KEY_FILE", key.to_str().unwrap()));
    assert!(
        e.contains("the daemon refuses auth.workos_api_key_file"),
        "{e}"
    );
}

/// CPU seconds a process has used, from `ps -o time=` (`[[dd-]hh:]mm:ss[.cc]`).
fn cpu_seconds(pid: u32) -> f64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let (days, rest) = text.split_once('-').unwrap_or(("0", &text));
    let mut secs = days.parse::<f64>().unwrap() * 86_400.0;
    for (i, part) in rest.rsplit(':').enumerate() {
        secs += part.parse::<f64>().unwrap() * 60f64.powi(i as i32);
    }
    secs
}

#[test]
fn an_idle_daemon_uses_no_cpu() {
    let home = Home::new();
    let mut d = home.daemon();
    let pid = d.child.as_ref().unwrap().id();
    // Let start-up finish, then measure five quiet seconds. A busy loop uses about five.
    std::thread::sleep(std::time::Duration::from_secs(2));
    let before = cpu_seconds(pid);
    std::thread::sleep(std::time::Duration::from_secs(5));
    let used = cpu_seconds(pid) - before;
    assert!(used < 1.5, "the idle daemon used {used:.2} s of CPU in 5 s");
    assert_eq!(d.stop(), 0);
}

/// `GET /healthz` on the socket; `None` while nothing answers.
fn healthz_now(home: &Home) -> Option<u16> {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(home.socket()).ok()?;
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).ok()?;
    raw.get(9..12)?.parse().ok()
}

#[test]
fn the_lock_file_is_complete_before_the_daemon_answers() {
    let home = Home::new();
    // As soon as `/healthz` answers, the lock file holds the PID and the address.
    for _ in 0..5 {
        let mut child = home
            .cmd(&["daemon"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if healthz_now(&home) == Some(200) {
                let lock = std::fs::read(home.root().join("run/daemon.lock")).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&lock)
                    .unwrap_or_else(|_| panic!("lock file: {:?}", String::from_utf8_lossy(&lock)));
                assert!(!v["address"].as_str().unwrap().is_empty());
                assert_eq!(v["pid"].as_u64().unwrap(), u64::from(child.id()));
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no answer");
            assert!(child.try_wait().unwrap().is_none(), "the daemon exited");
        }
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }
    // `knoggin start` prints the address it reads from there, never an empty one.
    let _guard = support::Started(&home);
    for _ in 0..3 {
        let o = home.run(&["start", "--json"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        let address = o.json()["address"].as_str().unwrap().to_owned();
        assert!(!address.is_empty());
        assert_eq!(address, home.address());
        assert_eq!(home.run(&["stop"]).code, 0);
    }
}

#[test]
fn an_open_event_stream_does_not_hold_up_a_stop() {
    use std::io::{Read, Write};
    let home = Home::new();
    let mut d = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "open" })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    let mut stream = std::os::unix::net::UnixStream::connect(home.socket()).unwrap();
    stream
        .write_all(b"GET /v1/ui/events HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
    // The stream ends as soon as the stop begins, so the drain does not wait 30 seconds.
    let started = std::time::Instant::now();
    assert_eq!(home.run(&["stop"]).code, 0);
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(10),
        "stop took {took:?}"
    );
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert_eq!(d.stop(), 0);
    assert!(!d.stderr().contains("drain_timeout"), "{}", d.stderr());
}

/// A home in sign-in mode against `issuer`, on a fixed port that is also the public URL.
fn oauth_home(issuer: &str) -> (Home, u16) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let home = Home::new()
        .with("KNOGGIN_SERVER__BIND", &format!("127.0.0.1:{port}"))
        .with(
            "KNOGGIN_SERVER__PUBLIC_URL",
            &format!("http://127.0.0.1:{port}"),
        )
        .with("KNOGGIN_AUTH__MODE", "oauth")
        .with("KNOGGIN_AUTH__ISSUER", issuer)
        .with("KNOGGIN_AUTH__WEB_CLIENT_ID", "web-client")
        .with("KNOGGIN_AUTH__WEB_CLIENT_SECRET", "test-secret")
        .with("KNOGGIN_AUTH__ALLOWED_EMAILS", "alice@test.example");
    (home, port)
}

/// Polls `f` for up to 10 seconds.
fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !f() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Discovery runs in the background: the daemon serves the socket at once whatever the
/// identity provider does, and the sign-in routes answer `unavailable` until it works.
#[test]
fn sign_in_discovery_at_start() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let issuer = rt
        .block_on(knoggin_http::testing::issuer::TestIssuer::start(true))
        .unwrap();
    // A discovery document that names another issuer: logged with both values, and
    // sign-in stays off.
    let (home, _) = oauth_home(&format!("{}/", issuer.url()));
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/stores", &[], None).status, 200);
    eventually("the mismatch is logged", || {
        let e = d.stderr();
        e.contains("is not auth.issuer") && e.contains(&format!("{:?}", issuer.url()))
    });
    assert_eq!(home.tcp("GET", "/auth/login", &[], None).status, 503);
    assert_eq!(d.stop(), 0);
    // An unreachable provider: the daemon serves the socket and answers `unavailable` on
    // the sign-in routes.
    let gone = format!("http://127.0.0.1:{}", {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    });
    let (home, _) = oauth_home(&gone);
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/stores", &[], None).status, 200);
    assert_eq!(home.tcp("GET", "/auth/login", &[], None).status, 503);
    assert_eq!(d.stop(), 0);
    // A provider that takes the connection and never answers (each discovery fetch waits
    // 5 seconds for it) does not delay the start.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (home, _) = oauth_home(&format!("http://{}", silent.local_addr().unwrap()));
    let started = std::time::Instant::now();
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/stores", &[], None).status, 200);
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(5),
        "start took {took:?}"
    );
    assert_eq!(home.tcp("GET", "/auth/login", &[], None).status, 503);
    assert_eq!(d.stop(), 0);
    drop(silent);
    // A provider that answers: the sign-in route sends the browser to it.
    let (home, _) = oauth_home(issuer.url());
    let mut d = home.daemon();
    eventually("discovery works", || {
        home.tcp("GET", "/auth/login", &[], None).status == 303
    });
    let r = home.tcp("GET", "/auth/login", &[], None);
    assert_eq!(r.status, 303, "{}", r.text());
    assert!(r.headers.contains(&format!("{}/authorize?", issuer.url())));
    assert_eq!(d.stop(), 0);
}

/// With sign-in on, the daemon takes an access token only at the address it names, or a
/// narrower one: a token for `/mcp/plugin` does not open the REST API.
#[test]
fn a_plugin_token_does_not_open_the_rest_api_of_the_daemon() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let issuer = rt
        .block_on(knoggin_http::testing::issuer::TestIssuer::start(true))
        .unwrap();
    let (home, port) = oauth_home(issuer.url());
    let mut d = home.daemon();
    eventually("discovery works", || {
        home.tcp("GET", "/auth/login", &[], None).status == 303
    });
    let public = format!("http://127.0.0.1:{port}");
    let token = |aud: &str| format!("Bearer {}", issuer.mint(&issuer.claims("alice", aud)));
    let plugin = token(&format!("{public}/mcp/plugin"));
    let r = home.tcp("GET", "/v1/namespaces", &[("Authorization", &plugin)], None);
    assert_eq!(r.status, 401, "{}", r.text());
    assert!(
        r.headers.contains(&format!(
            "resource_metadata=\"{public}/.well-known/oauth-protected-resource\""
        )),
        "{}",
        r.headers
    );
    // The same person with the REST API's audience gets in.
    let root = token(&public);
    let r = home.tcp("GET", "/v1/namespaces", &[("Authorization", &root)], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
}

/// The newest state file's sequence, from its name.
fn newest_sequence(home: &Home) -> u64 {
    state_files(home)
        .iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            name.strip_prefix("state-")?
                .strip_suffix(".kgs")?
                .parse()
                .ok()
        })
        .max()
        .unwrap()
}

/// The state anchor file in `dir`, the key file's folder.
fn anchor_file(dir: &Path) -> PathBuf {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state-anchor-"))
        })
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap()
}

/// The anchor's value; in key-file mode the key file is in the home's root.
fn anchor_in(dir: &Path) -> u64 {
    let text = std::fs::read_to_string(anchor_file(dir)).unwrap();
    text.strip_suffix('\n').unwrap().parse().unwrap()
}

fn anchor(home: &Home) -> u64 {
    anchor_in(&home.root())
}

/// `cp -Rp`: modes are kept, so the daemon's folder checks still pass.
fn copy_dir(from: &Path, to: &Path) {
    let ok = std::process::Command::new("cp")
        .arg("-Rp")
        .arg(from)
        .arg(to)
        .status()
        .unwrap()
        .success();
    assert!(ok, "cp -Rp {} {}", from.display(), to.display());
}

fn personal_store(home: &Home) -> String {
    let stores = home.sock("GET", "/v1/stores", &[], None).json();
    stores["items"][0]["id"].as_str().unwrap().to_owned()
}

/// Makes an API key on the personal store: (its ID, its `Authorization` header).
fn make_key(home: &Home) -> (String, String) {
    let store = personal_store(home);
    let r = home.sock(
        "POST",
        &format!("/v1/stores/{store}/keys"),
        &[],
        Some(&json!({ "name": "agent" })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    let v = r.json();
    (
        v["key"]["id"].as_str().unwrap().to_owned(),
        format!("Bearer {}", v["secret"].as_str().unwrap()),
    )
}

fn revoke(home: &Home, key: &str) {
    let store = personal_store(home);
    let r = home.sock(
        "DELETE",
        &format!("/v1/stores/{store}/keys/{key}"),
        &[],
        None,
    );
    assert!(r.status < 300, "{}", r.text());
}

/// A home whose data folder was replaced, with the daemon stopped, by a copy made before
/// an API key was revoked. Returns the key's `Authorization` header.
fn rolled_back_home() -> (Home, String) {
    let home = Home::new();
    let mut d = home.daemon();
    let (id, bearer) = make_key(&home);
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
    let copy = home.dir.path().join("data-copy");
    copy_dir(&home.data(), &copy);
    let mut d = home.daemon();
    revoke(&home, &id);
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.status, 401, "{}", r.text());
    assert_eq!(d.stop(), 0);
    assert!(newest_sequence(&home) <= anchor(&home));
    std::fs::remove_dir_all(home.data()).unwrap();
    std::fs::rename(&copy, home.data()).unwrap();
    assert!(newest_sequence(&home) < anchor(&home));
    (home, bearer)
}

#[test]
fn an_older_copy_of_the_data_folder_locks_the_daemon() {
    let (home, bearer) = rolled_back_home();
    let before = tree(&home.data());
    let mut d = home.daemon();
    // The revoked key does not come back.
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.json()["error"]["code"], "store_locked", "{}", r.text());
    assert_eq!(r.json()["error"]["reason"], "state_rolled_back");
    assert_locked(&home, "state_rolled_back");
    let o = home.run(&["status"]);
    assert_eq!(o.code, 4, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("state_rolled_back"), "{}", o.stdout);
    assert!(
        o.stdout.contains(
            "The data folder is older than the newest one this machine has seen, or the record of it is missing. If you restored a backup on purpose: `knoggin stop`, then `knoggin state accept-restore`."
        ),
        "{}",
        o.stdout
    );
    assert_eq!(d.stop(), 0);
    assert!(d.stderr().contains("state_rolled_back"), "{}", d.stderr());
    assert_eq!(
        tree(&home.data()),
        before,
        "the locked daemon wrote into the data folder"
    );
}

#[test]
fn a_start_on_an_emptied_data_folder_locks_and_keeps_the_anchor() {
    let (home, bearer) = rolled_back_home();
    let seen = anchor(&home);
    let older = home.dir.path().join("data-older");
    copy_dir(&home.data(), &older);
    // Only the key's record is left: a new state file is made, but it is older than
    // what this machine has seen.
    std::fs::remove_dir_all(home.data().join("state")).unwrap();
    std::fs::remove_dir_all(home.data().join("stores")).unwrap();
    let mut d = home.daemon();
    assert_locked(&home, "state_rolled_back");
    assert_eq!(d.stop(), 0);
    assert_eq!(anchor(&home), seen);
    // So the older copy put back afterwards still locks.
    std::fs::remove_dir_all(home.data()).unwrap();
    std::fs::rename(&older, home.data()).unwrap();
    let mut d = home.daemon();
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.json()["error"]["code"], "store_locked", "{}", r.text());
    assert_eq!(r.json()["error"]["reason"], "state_rolled_back");
    assert_eq!(d.stop(), 0);
    assert_eq!(anchor(&home), seen);
    // Starting afresh on purpose takes one `accept-restore`.
    std::fs::remove_dir_all(home.data().join("state")).unwrap();
    std::fs::remove_dir_all(home.data().join("stores")).unwrap();
    let mut d = home.daemon();
    assert_locked(&home, "state_rolled_back");
    assert_eq!(d.stop(), 0);
    let v = home.json(&["state", "accept-restore", "--yes"]);
    assert_eq!(v["accepted"], true, "{v}");
    assert_eq!(anchor(&home), newest_sequence(&home));
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/memories", &[], None).status, 200);
    assert_eq!(d.stop(), 0);
}

#[test]
fn an_unreadable_anchor_locks_as_master_key_missing_and_writes_nothing() {
    let home = used_home();
    let path = anchor_file(&home.root());
    let text = std::fs::read(&path).unwrap();
    let locks_and_writes_nothing = || {
        let anchor_bytes = std::fs::read(&path).unwrap();
        let before = tree(&home.data());
        let mut d = home.daemon();
        assert_locked(&home, "master_key_missing");
        assert_eq!(d.stop(), 0);
        assert!(d.stderr().contains("anchor_unreadable"), "{}", d.stderr());
        assert_eq!(
            tree(&home.data()),
            before,
            "the locked daemon wrote into the data folder"
        );
        assert_eq!(std::fs::read(&path).unwrap(), anchor_bytes);
    };
    // Others may read it.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    locks_and_writes_nothing();
    // It holds no number.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&path, b"x\n").unwrap();
    locks_and_writes_nothing();
    // The anchor as it was opens the install again.
    std::fs::write(&path, &text).unwrap();
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/memories", &[], None).status, 200);
    assert_eq!(d.stop(), 0);
}

#[test]
fn accept_restore_unlocks_and_lowers_the_anchor() {
    let (home, bearer) = rolled_back_home();
    let seen = anchor(&home);
    let restored = newest_sequence(&home);
    assert_eq!(home.run(&["state", "accept-restore", "--json"]).code, 2);
    // Refused while the daemon runs.
    let mut d = home.daemon();
    assert_ne!(home.run(&["state", "accept-restore", "--yes"]).code, 0);
    assert_eq!(d.stop(), 0);
    // It shows what it would accept and asks first; no answer changes nothing.
    let o = home.run(&["state", "accept-restore"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    for part in [
        format!("(sequence {restored}). This machine last saw sequence {seen}."),
        "Accepting it brings back what changed after".to_owned(),
        "revoked API keys, deleted apps, ended sessions.".to_owned(),
        "Nothing was changed.".to_owned(),
    ] {
        assert!(o.stdout.contains(&part), "{part}: {}", o.stdout);
    }
    assert_eq!(anchor(&home), seen);
    let v = home.json(&["state", "accept-restore", "--yes"]);
    assert_eq!(v["accepted"], true, "{v}");
    assert_eq!(v["sequence"], restored);
    assert_eq!(v["anchor"], seen);
    assert_eq!(anchor(&home), restored);
    // Once accepted there is nothing left to accept.
    let o = home.run(&["state", "accept-restore", "--yes"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("nothing to accept"), "{}", o.stdout);
    // The daemon serves the restored state, the key it holds included.
    let mut d = home.daemon();
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
}

#[test]
fn deleting_the_newest_state_file_locks_the_daemon() {
    let home = used_home();
    let seen = anchor(&home);
    assert_eq!(seen, newest_sequence(&home));
    std::fs::remove_file(state_files(&home).last().unwrap()).unwrap();
    let before = tree(&home.data());
    let mut d = home.daemon();
    assert_locked(&home, "state_rolled_back");
    assert_eq!(d.stop(), 0);
    assert_eq!(tree(&home.data()), before);
    assert_eq!(anchor(&home), seen);
}

#[test]
fn use_previous_moves_the_anchor_down_and_does_not_lock() {
    let home = used_home();
    let seen = anchor(&home);
    let o = home.run(&["state", "use-previous", "--yes", "--json"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let previous = o.json()["sequence"].as_u64().unwrap();
    assert!(previous < seen, "{previous} {seen}");
    assert_eq!(anchor(&home), previous);
    assert_eq!(newest_sequence(&home), previous);
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
}

#[test]
fn a_missing_anchor_locks_and_key_import_sets_it() {
    let home = used_home();
    let backup = home.dir.path().join("backup.json");
    let b = backup.to_str().unwrap();
    assert_eq!(home.run(&["key", "export", "--out", b]).code, 0);
    std::fs::remove_file(anchor_file(&home.root())).unwrap();
    let mut d = home.daemon();
    assert_locked(&home, "state_rolled_back");
    assert_eq!(d.stop(), 0);
    let o = home.run(&["key", "import", b]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(anchor(&home), newest_sequence(&home));
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
}

#[test]
fn key_rotate_moves_the_anchor_up() {
    let home = used_home();
    let seen = anchor(&home);
    let o = home.run(&["key", "rotate"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(anchor(&home) > seen);
    assert_eq!(anchor(&home), newest_sequence(&home));
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(d.stop(), 0);
    // A rotation does not accept an older state file on the way.
    let seen = anchor(&home);
    std::fs::remove_file(state_files(&home).last().unwrap()).unwrap();
    let before = tree(&home.data());
    let o = home.run(&["key", "rotate"]);
    assert_ne!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("accept-restore"), "{}", o.stderr);
    assert_eq!(anchor(&home), seen);
    assert_eq!(tree(&home.data()), before);
}

/// The master key set as it is now, from `key export`.
fn exported_keys(home: &Home, name: &str) -> knoggin_crypto::LocalKeyProvider {
    use knoggin_crypto::source::{FileRule, read_key_file};
    let out = home.dir.path().join(name);
    let o = home.run(&["key", "export", "--out", out.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    knoggin_crypto::LocalKeyProvider::new(
        read_key_file(&out, FileRule::NotWritableByOthers).unwrap(),
    )
}

/// A file's header and the data key in it, unwrapped with `keys`.
fn file_key(
    keys: &knoggin_crypto::LocalKeyProvider,
    file: &Path,
) -> (
    knoggin_crypto::container::Header,
    Result<knoggin_crypto::DataKey, knoggin_crypto::KeyError>,
) {
    use futures_util::FutureExt as _;
    use knoggin_crypto::KeyProvider as _;
    let bytes = std::fs::read(file).unwrap();
    let header = knoggin_crypto::container::read_header(&bytes).unwrap().0;
    let scope = knoggin_crypto::KeyScope {
        store: header.store_id,
        generation: header.generation,
    };
    let key = keys
        .unwrap(scope, &header.wrapped_key())
        .now_or_never()
        .unwrap();
    (header, key)
}

#[test]
fn rotation_replaces_the_state_file_key() {
    let home = used_home();
    let before = state_files(&home).last().unwrap().clone();
    let o = home.run(&["key", "rotate"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let newest = state_files(&home).last().unwrap().clone();
    assert_ne!(newest, before);
    let keys = exported_keys(&home, "keys.json");
    let (_, old_key) = file_key(&keys, &before);
    let (header, new_key) = file_key(&keys, &newest);
    let (old_key, new_key) = (old_key.unwrap(), new_key.unwrap());
    assert_ne!(old_key.expose(), new_key.expose());
    let bytes = std::fs::read(&newest).unwrap();
    let body = knoggin_crypto::container::read_header(&bytes).unwrap().1;
    assert!(knoggin_crypto::container::open(&header, &old_key, &bytes[body..], 1 << 30).is_err());
    assert!(knoggin_crypto::container::open(&header, &new_key, &bytes[body..], 1 << 30).is_ok());
    // The file before keeps its key, and `state use-previous` opens it through the master
    // key the set keeps.
    let o = home.run(&["state", "use-previous", "--yes"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let kept: Vec<PathBuf> = state_files(&home)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "kgs"))
        .collect();
    assert_eq!(kept.last(), Some(&before));
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["items"][0]["summary"], "kept across restarts");
    assert_eq!(d.stop(), 0);
}

#[test]
fn after_rotation_the_next_save_is_under_the_new_master_key() {
    let home = used_home();
    let snapshots = snapshot_files(&home);
    let r = home.json(&["key", "rotate"]);
    let kek = r["kekId"].as_str().unwrap().to_owned();
    assert_eq!(r["fieldKey"], "replaced");
    assert_eq!(r["stateKey"], "replaced");
    let mut d = home.daemon();
    let w = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "after the rotation" })),
    );
    assert_eq!(w.status, 201, "{}", w.text());
    assert_eq!(d.stop(), 0);
    let keys = exported_keys(&home, "keys.json");
    let written: Vec<PathBuf> = snapshot_files(&home)
        .into_iter()
        .filter(|p| !snapshots.contains(p))
        .collect();
    assert!(!written.is_empty());
    for file in written.iter().chain([state_files(&home).last().unwrap()]) {
        let (header, key) = file_key(&keys, file);
        assert_eq!(header.kek_id, kek, "{}", file.display());
        assert!(key.is_ok(), "{}", file.display());
    }
}

/// Whoever kept a copy of the master key set before the rotation opens no state file and
/// no snapshot written after it.
#[test]
fn a_leaked_master_key_opens_nothing_written_after_rotation() {
    let home = used_home();
    let leaked = exported_keys(&home, "leaked.json");
    let (state, snapshots) = (state_files(&home), snapshot_files(&home));
    for file in state.iter().chain(&snapshots) {
        assert!(file_key(&leaked, file).1.is_ok(), "{}", file.display());
    }
    let o = home.run(&["key", "rotate"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let mut d = home.daemon();
    let w = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "after the rotation" })),
    );
    assert_eq!(w.status, 201, "{}", w.text());
    make_key(&home);
    assert_eq!(d.stop(), 0);
    let after: Vec<PathBuf> = state_files(&home)
        .into_iter()
        .chain(snapshot_files(&home))
        .filter(|p| !state.contains(p) && !snapshots.contains(p))
        .collect();
    assert!(after.len() >= 2, "{after:?}");
    for file in &after {
        assert!(
            matches!(
                file_key(&leaked, file).1,
                Err(knoggin_crypto::KeyError::UnknownMasterKey { .. })
            ),
            "{}",
            file.display()
        );
    }
}

/// A state file that holds records but not the schema record does not say which keys it
/// is under: `key rotate` refuses, and the state files stay as they were.
#[test]
fn key_rotate_refuses_a_state_file_without_its_schema_record() {
    let home = used_home();
    let keys = exported_keys(&home, "keys.json");
    let state = home.data().join("state");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use knoggin_state::StateDb as _;
            let db = knoggin_state::LocalFileDb::open(&state, &keys, knoggin_state::system_clock())
                .await
                .unwrap()
                .unwrap();
            db.write(vec![knoggin_state::Write::delete(
                "meta",
                "schema",
                knoggin_state::Cond::Any,
            )])
            .await
            .unwrap();
        });
    let before = tree(&state);
    let o = home.run(&["key", "rotate"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr
            .contains("the schema record is missing: restore it from a backup before rotating"),
        "{}",
        o.stderr
    );
    assert_eq!(tree(&state), before);
}

#[test]
fn a_failed_anchor_write_does_not_fail_the_revoke() {
    let home = Home::new();
    let keys = home.dir.path().join("keys");
    let home = home.with(
        "KNOGGIN_LOCAL__MASTER_KEY_FILE",
        keys.join("master.key").to_str().unwrap(),
    );
    let mut d = home.daemon();
    let (id, bearer) = make_key(&home);
    // The anchor's folder cannot be written: its next write fails.
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o500)).unwrap();
    revoke(&home, &id);
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.status, 401, "{}", r.text());
    // The write is tried within 10 seconds of the last one, and its failure is logged.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !d.stderr().contains("anchor_write_failed") {
        assert!(std::time::Instant::now() < deadline, "{}", d.stderr());
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700)).unwrap();
    // The stop writes it once more, after the last state write.
    assert_eq!(d.stop(), 0);
    assert_eq!(anchor_in(&keys), newest_sequence(&home));
    let mut d = home.daemon();
    let r = home.tcp("GET", "/v1/memories", &[("Authorization", &bearer)], None);
    assert_eq!(r.status, 401, "{}", r.text());
    assert_eq!(d.stop(), 0);
}

#[test]
fn an_older_store_folder_under_a_current_state_locks_that_store() {
    let home = used_home();
    let stores: Vec<PathBuf> = std::fs::read_dir(home.data().join("stores"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(stores.len(), 1, "{stores:?}");
    let copy = home.dir.path().join("store-copy");
    copy_dir(&stores[0], &copy);
    let mut d = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "written after the copy" })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(d.stop(), 0);
    std::fs::remove_dir_all(&stores[0]).unwrap();
    std::fs::rename(&copy, &stores[0]).unwrap();
    let mut d = home.daemon();
    // The install opens; the store whose folder is older than its record does not.
    assert_eq!(home.sock("GET", "/v1/stores", &[], None).status, 200);
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.json()["error"]["code"], "store_locked", "{}", r.text());
    assert_eq!(r.json()["error"]["reason"], "snapshot_unreadable");
    assert_eq!(d.stop(), 0);
}

/// Deletes this home's two keychain items when dropped.
struct KeychainItems(PathBuf);

impl KeychainItems {
    fn names(&self) -> [String; 2] {
        [
            knoggin_crypto::source::account_name(&self.0),
            knoggin_crypto::source::anchor_name(&self.0),
        ]
    }

    /// The item's text; `None` when it is missing.
    fn read(&self, account: &str) -> Option<String> {
        let out = if cfg!(target_os = "macos") {
            std::process::Command::new("/usr/bin/security")
                .args([
                    "find-generic-password",
                    "-s",
                    "knoggin",
                    "-a",
                    account,
                    "-w",
                ])
                .output()
        } else {
            std::process::Command::new("secret-tool")
                .args(["lookup", "service", "knoggin", "account", account])
                .output()
        }
        .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        (out.status.success() && !text.is_empty()).then(|| text.trim().to_owned())
    }
}

impl Drop for KeychainItems {
    fn drop(&mut self) {
        for account in self.names() {
            let _ = if cfg!(target_os = "macos") {
                std::process::Command::new("/usr/bin/security")
                    .args(["delete-generic-password", "-s", "knoggin", "-a", &account])
                    .output()
            } else {
                std::process::Command::new("secret-tool")
                    .args(["clear", "service", "knoggin", "account", &account])
                    .output()
            };
        }
    }
}

/// With the master key in the system keychain, the anchor is a second item there, and
/// the same rules hold. Uses the real keychain, so it runs only on request.
#[test]
#[ignore = "uses the system keychain; run with KNOGGIN_REAL_KEYCHAIN=1"]
fn the_real_keychain_holds_the_master_key_and_the_anchor() {
    if std::env::var("KNOGGIN_REAL_KEYCHAIN").as_deref() != Ok("1") {
        eprintln!("KNOGGIN_REAL_KEYCHAIN is not 1: skipped");
        return;
    }
    let mut home = Home::new().with("KNOGGIN_LOCAL__MASTER_KEY", "keychain");
    // The Secret Service is reached over the session bus.
    for var in ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
        if let Ok(v) = std::env::var(var) {
            home = home.with(var, &v);
        }
    }
    let items = KeychainItems(home.root());
    let [master, anchor_account] = items.names();
    let mut d = home.daemon();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.data().join("key-source.json")).unwrap())
            .unwrap();
    assert_eq!(record["source"], "keychain", "{}", d.stderr());
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "in the keychain" })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(d.stop(), 0);
    assert!(items.read(&master).is_some());
    let seen: u64 = items.read(&anchor_account).unwrap().parse().unwrap();
    assert_eq!(seen, newest_sequence(&home));
    assert!(!home.root().join("master.key").exists());

    std::fs::remove_file(state_files(&home).last().unwrap()).unwrap();
    let mut d = home.daemon();
    assert_locked(&home, "state_rolled_back");
    assert_eq!(d.stop(), 0);
    let o = home.run(&["state", "accept-restore", "--yes"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let accepted: u64 = items.read(&anchor_account).unwrap().parse().unwrap();
    assert_eq!(accepted, newest_sequence(&home));
    assert!(accepted < seen);
    let mut d = home.daemon();
    assert_eq!(home.sock("GET", "/v1/memories", &[], None).status, 200);
    assert_eq!(d.stop(), 0);
}

/// The port of the web UI's address that `knoggin open --print-url` prints.
fn web_port(home: &Home) -> u16 {
    let o = home.run(&["open", "--print-url"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let authority = o.stdout.trim().strip_prefix("http://").unwrap();
    let authority = authority.split('/').next().unwrap();
    authority.rsplit(':').next().unwrap().parse().unwrap()
}

#[test]
fn with_no_bind_the_daemon_opens_no_fixed_port() {
    let home = Home::new();
    let mut d = home.daemon_with(|c| {
        c.env_remove("KNOGGIN_SERVER__BIND");
        c.env("KNOGGIN_TEST_KEEP_DUMPABLE", "1");
    });
    let lock: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.root().join("run/daemon.lock")).unwrap())
            .unwrap();
    assert_eq!(lock["address"], serde_json::Value::Null, "{lock}");
    // The only TCP port it holds is the web UI's, on the loopback addresses.
    let ports = support::listening_ports(d.child.as_ref().unwrap().id());
    let web = web_port(&home);
    assert!(
        !ports.is_empty() && ports.iter().all(|p| *p == web),
        "{ports:?} beside {web}"
    );
    // The commands and the session name no address.
    assert_eq!(home.json(&["status"])["address"], serde_json::Value::Null);
    let started = home.json(&["start"]);
    assert_eq!(started["address"], serde_json::Value::Null, "{started}");
    let o = home.run(&["start"]);
    assert_eq!(
        o.stdout,
        "Knoggin is already running.\nRun `knoggin open` for the web UI.\n"
    );
    assert!(
        home.run(&["status"])
            .stdout
            .starts_with("Knoggin is running.\n")
    );
    let session = home.sock("GET", "/v1/session", &[], None).json();
    assert_eq!(session["publicUrl"], serde_json::Value::Null, "{session}");
    assert_eq!(session["mcpUrl"], serde_json::Value::Null, "{session}");
    assert_eq!(d.stop(), 0);
    assert!(!d.stderr().contains("tcp_listener_on"), "{}", d.stderr());
}

#[test]
fn with_bind_set_the_address_is_served_and_logged() {
    let home = Home::new();
    let mut d = home.daemon_with(|c| {
        c.env("KNOGGIN_TEST_KEEP_DUMPABLE", "1");
    });
    let address = home.address();
    let port: u16 = address.rsplit(':').next().unwrap().parse().unwrap();
    assert!(support::listening_ports(d.child.as_ref().unwrap().id()).contains(&port));
    assert_eq!(home.tcp("GET", "/healthz", &[], None).status, 200);
    let o = home.run(&["start"]);
    assert_eq!(
        o.stdout,
        format!(
            "Knoggin is already running, listening on http://{address}.\nRun `knoggin open` for the web UI.\n"
        )
    );
    assert_eq!(home.json(&["status"])["address"], address.as_str());
    let session = home.sock("GET", "/v1/session", &[], None).json();
    assert_eq!(session["publicUrl"], format!("http://{address}"));
    assert_eq!(session["mcpUrl"], format!("http://{address}/mcp"));
    assert_eq!(d.stop(), 0);
    let log = d.stderr();
    assert_eq!(log.matches("tcp_listener_on").count(), 1, "{log}");
    assert!(
        log.contains(
            "the TCP listener is on: while Knoggin is stopped, another account on this machine \
             can take the port and receive the keys sent to it. Use `knoggin mcp` where you can."
        ),
        "{log}"
    );
}

#[test]
fn a_key_socket_in_an_unsafe_place_refuses_start() {
    let dir = support::key_socket_dir();
    // Inside the home's own run folder.
    let home = Home::new();
    let inside = home.root().join("run/key.sock");
    let e = refused(&home.with("KNOGGIN_SERVER__KEY_SOCKET", inside.to_str().unwrap()));
    assert!(e.contains("lies inside"), "{e}");
    // A relative path.
    let e = refused(&Home::new().with("KNOGGIN_SERVER__KEY_SOCKET", "key.sock"));
    assert!(e.contains("absolute"), "{e}");
    // A folder that others can write, or one that is not there.
    let open = dir.path().join("open");
    chmod(&open, 0o777);
    let e = refused(&Home::new().with(
        "KNOGGIN_SERVER__KEY_SOCKET",
        open.join("key.sock").to_str().unwrap(),
    ));
    assert!(e.contains("cannot write"), "{e}");
    let e = refused(&Home::new().with(
        "KNOGGIN_SERVER__KEY_SOCKET",
        dir.path().join("none/key.sock").to_str().unwrap(),
    ));
    assert!(e.contains("server.key_socket"), "{e}");
    // A file in the way stays.
    let file = dir.path().join("key.sock");
    std::fs::write(&file, b"not a socket").unwrap();
    let e = refused(&Home::new().with("KNOGGIN_SERVER__KEY_SOCKET", file.to_str().unwrap()));
    assert!(e.contains("not a socket"), "{e}");
    assert_eq!(std::fs::read(&file).unwrap(), b"not a socket");
}

/// Sign-in on with no TCP listener: the tunnel forwards to the key-only socket, where the
/// sign-in routes answer at the public host and an access token reaches the personal store.
#[test]
fn sign_in_through_the_key_socket_without_a_tcp_listener() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let issuer = rt
        .block_on(knoggin_http::testing::issuer::TestIssuer::start(true))
        .unwrap();
    let (home, port) = oauth_home(issuer.url());
    let dir = support::key_socket_dir();
    let socket = dir.path().join("key.sock");
    let home = home.with("KNOGGIN_SERVER__KEY_SOCKET", socket.to_str().unwrap());
    let mut d = home.daemon_with(|c| {
        c.env_remove("KNOGGIN_SERVER__BIND");
    });
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o666
    );
    let public = format!("127.0.0.1:{port}");
    let host = [("Host", public.as_str())];
    eventually("discovery works", || {
        home.at(&socket, "GET", "/auth/login", &host, None).status == 303
    });
    // Sign-in is served at the public host only.
    let r = home.at(&socket, "GET", "/auth/login", &[], None);
    assert_eq!(r.status, 404, "{}", r.text());
    let token = format!(
        "Bearer {}",
        issuer.mint(&issuer.claims("alice", &format!("http://{public}")))
    );
    let r = home.at(
        &socket,
        "GET",
        "/v1/memories",
        &[("Authorization", &token)],
        None,
    );
    assert_eq!(r.status, 200, "{}", r.text());
    // Without a credential the key socket serves nothing of the store.
    let r = home.at(&socket, "GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 401, "{}", r.text());
    assert_eq!(d.stop(), 0);
    assert!(!socket.exists(), "a clean stop removes the key socket");
}

/// With a storage cap of 1 MiB: saves are refused for the cap once it is reached, a forget
/// is still taken, and the room it makes takes the next save.
#[test]
fn a_daemon_with_a_storage_cap_refuses_saves_until_a_forget_makes_room() {
    let home = Home::new().with("KNOGGIN_LIMITS__STORED_BYTES_PER_USER", "1048576");
    let mut d = home.daemon();
    let session = home.sock("GET", "/v1/session", &[], None);
    assert_eq!(session.json()["quota"]["limitBytes"], 1_048_576);
    let body =
        |i: usize| json!({ "summary": format!("memory {i}"), "fullText": "x".repeat(60_000) });
    let mut ids = Vec::new();
    let refused = loop {
        assert!(ids.len() < 200, "never refused");
        let r = home.sock("POST", "/v1/memories", &[], Some(&body(ids.len())));
        if r.status != 201 {
            break r;
        }
        ids.push(r.json()["id"].as_str().unwrap().to_owned());
    };
    assert_eq!(refused.status, 507, "{}", refused.text());
    assert_eq!(refused.json()["error"]["code"], "resource_exhausted");
    assert_eq!(refused.json()["error"]["reason"], "quota");
    assert!(
        refused.json()["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Storage is full: "),
        "{}",
        refused.text()
    );
    assert!(ids.len() >= 2, "{} saved", ids.len());
    let forgotten = home.sock("DELETE", &format!("/v1/memories/{}", ids[0]), &[], None);
    assert_eq!(forgotten.status, 200, "{}", forgotten.text());
    let again = home.sock("POST", "/v1/memories", &[], Some(&body(1_000)));
    assert_eq!(again.status, 201, "{}", again.text());
    assert_eq!(d.stop(), 0, "{}", d.stderr());
}
