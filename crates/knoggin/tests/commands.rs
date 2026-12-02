// SPDX-License-Identifier: AGPL-3.0-only
//! The local commands against a daemon in a temporary home, with their exit codes, and
//! the recalld import.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use std::path::PathBuf;

use serde_json::{Value, json};
use support::Home;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/recalld-data")
}

#[test]
fn without_a_daemon_commands_exit_3_and_send_nothing_to_the_usual_port() {
    // Another program holds the port the daemon would use.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let home = Home::new().with("KNOGGIN_SERVER__BIND", &format!("127.0.0.1:{port}"));
    for args in [
        vec!["status"],
        vec!["stop"],
        vec!["apps", "list"],
        vec!["keys", "list"],
        vec!["reembed"],
        vec!["healthcheck"],
    ] {
        let o = home.run(&args);
        let want = if args == ["healthcheck"] { 1 } else { 3 };
        assert_eq!(o.code, want, "{args:?}: {}{}", o.stdout, o.stderr);
    }
    let o = home.run(&["apps", "list"]);
    assert!(o.stderr.contains("knoggin start"), "{}", o.stderr);
    // `start` runs a daemon, which cannot take the port and says so.
    let o = home.run(&["start"]);
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("daemon.log"), "{}", o.stderr);
    // The detached daemon's standard error is its log file: the error line it wrote there
    // is the raw `knoggin: ...` line, once (the panic hook writes the same way).
    let log = std::fs::read_to_string(home.root().join("logs/daemon.log")).unwrap();
    assert!(log.contains("server.bind"), "{log}");
    assert_eq!(
        log.lines()
            .filter(|l| l.starts_with("knoggin: ") && l.contains("server.bind"))
            .count(),
        1,
        "{log}"
    );
    assert!(
        listener.accept().is_err(),
        "a command connected to the TCP port"
    );
}

#[test]
fn apps_keys_export_import_and_reembed() {
    let home = Home::new();
    let mut d = home.daemon();
    assert_eq!(home.json(&["apps", "create", "Notes"])["name"], "Notes");
    assert_ne!(home.run(&["apps", "create", "notes"]).code, 0);
    let list = home.json(&["apps", "list"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 2);

    let created = home.json(&[
        "keys",
        "create",
        "--app",
        "NOTES",
        "--name",
        "laptop",
        "--read-only",
        "--expires-days",
        "30",
    ]);
    assert!(
        created["secret"]
            .as_str()
            .unwrap()
            .starts_with("knoggin_live_")
    );
    assert_eq!(created["key"]["permissions"], json!(["memory:read"]));
    let keys = home.json(&["keys", "list", "--app", "notes"]);
    assert_eq!(keys["items"][0]["name"], "laptop");
    let id = keys["items"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(home.run(&["keys", "revoke", &id, "--app", "notes"]).code, 0);
    let keys = home.json(&["keys", "list", "--app", "notes"]);
    assert!(keys["items"][0]["revokedAt"].is_string());
    assert_eq!(home.json(&["keys", "create"])["key"]["name"], "cli");
    // Any whole number of days up to the maximum.
    let short = home.json(&["keys", "create", "--name", "short", "--expires-days", "3"]);
    let at = |f: &str| {
        knoggin_core::Timestamp::parse_rfc3339(short["key"][f].as_str().unwrap())
            .unwrap()
            .millis()
    };
    assert_eq!(at("expiresAt") - at("createdAt"), 3 * 86_400_000, "{short}");
    assert_ne!(home.run(&["keys", "list", "--app", "nope"]).code, 0);

    for s in ["first memory", "second memory"] {
        let r = home.sock("POST", "/v1/memories", &[], Some(&json!({ "summary": s })));
        assert_eq!(r.status, 201);
    }
    let file = home.dir.path().join("personal.jsonl");
    let f = file.to_str().unwrap();
    assert_eq!(home.run(&["export", "--out", f]).code, 0);
    // An existing path is refused.
    assert_ne!(home.run(&["export", "--out", f]).code, 0);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.starts_with("{\"type\":\"header\""), "{text}");
    let imported = home.json(&["import", f, "--app", "notes"]);
    assert_eq!(imported["errors"], json!([]));
    assert!(imported["imported"].as_u64().unwrap() >= 3, "{imported}");
    // Twice changes nothing; with `error` the memories are error lines.
    let again = home.json(&["import", f, "--app", "notes"]);
    assert_eq!(again["imported"], 0, "{again}");
    let o = home.run(&["import", f, "--app", "notes", "--on-conflict", "error"]);
    assert_eq!(o.code, 1, "{}", o.stdout);
    let notes = home.json(&["apps", "list"]);
    let id = notes["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Notes")
        .unwrap()["id"]
        .clone();
    let listed = home.sock(
        "GET",
        "/v1/memories",
        &[("Knoggin-Store", id.as_str().unwrap())],
        None,
    );
    assert_eq!(listed.json()["items"].as_array().unwrap().len(), 2);

    let r = home.json(&["reembed", "--app", "notes"]);
    assert_eq!(r["embedding"]["pending"], 0, "{r}");
    assert_eq!(home.run(&["healthcheck"]).code, 0);
    // `--url` calls the address as given, as the Compose health check does.
    let base = match home.address() {
        a if a.starts_with("http") => a,
        a => format!("http://{a}"),
    };
    let ready = format!("{base}/readyz");
    assert_eq!(home.run(&["healthcheck", "--url", &ready]).code, 0);
    // A path under `/v1` is the API's, so the UI's fallback page never answers it.
    let missing = format!("{base}/v1/readyz");
    assert_eq!(home.run(&["healthcheck", "--url", &missing]).code, 1);
    assert_eq!(
        home.json(&["status"])["stores"].as_array().unwrap().len(),
        2
    );

    let deleted = home.json(&["apps", "delete", "notes"]);
    assert_eq!(deleted["status"], "deleted");

    // The key commands refuse while the daemon runs.
    let out = home.dir.path().join("k.json");
    assert_ne!(
        home.run(&["key", "export", "--out", out.to_str().unwrap()])
            .code,
        0
    );
    assert_ne!(home.run(&["key", "rotate"]).code, 0);
    d.stop();

    // Rotation makes a new current key and keeps the old one; the next start reads
    // everything, and what it writes from then on is wrapped under the new key.
    let store_snapshots = || -> Vec<(PathBuf, Vec<u8>)> {
        let stores = home.data().join("stores");
        home.data_bytes()
            .into_iter()
            .filter(|(p, _)| p.starts_with(&stores) && p.extension().is_some_and(|e| e == "kgs"))
            .collect()
    };
    let old: Vec<PathBuf> = store_snapshots().into_iter().map(|(p, _)| p).collect();
    let before: Value =
        serde_json::from_slice(&std::fs::read(home.data().join("key-source.json")).unwrap())
            .unwrap();
    let r = home.json(&["key", "rotate"]);
    assert_ne!(r["kekId"], before["kekId"]);
    let mut d = home.daemon();
    let listed = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(
        listed.json()["items"].as_array().unwrap().len(),
        2,
        "{}",
        listed.text()
    );
    let after = json!({ "summary": "after the rotation" });
    let wrote = home.sock("POST", "/v1/memories", &[], Some(&after));
    assert_eq!(wrote.status, 201, "{}", wrote.text());
    d.stop();
    let new: Vec<(PathBuf, String)> = store_snapshots()
        .into_iter()
        .filter(|(p, _)| !old.contains(p))
        .map(|(p, b)| {
            let kek = knoggin_crypto::container::read_header(&b).unwrap().0.kek_id;
            (p, kek)
        })
        .collect();
    assert!(
        !new.is_empty(),
        "no store snapshot was written after the rotation"
    );
    for (p, kek) in &new {
        assert_eq!(r["kekId"], kek.as_str(), "{}", p.display());
    }
}

/// On a local install an app cannot be isolated: the flag and the command are refused with
/// what to do instead, and turning it off is what every local app already is.
#[test]
fn apps_isolated_on_a_local_install() {
    let home = Home::new();
    let mut d = home.daemon();
    let refused = |o: &support::Out| {
        assert_ne!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert!(
            o.stderr.contains("Isolated apps need a Knoggin server"),
            "{}",
            o.stderr
        );
    };
    refused(&home.run(&["apps", "create", "Agent", "--isolated"]));
    let list = home.json(&["apps", "list"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "no app made");
    let made = home.json(&["apps", "create", "Agent"]);
    assert_eq!(made["isolated"], false);
    refused(&home.run(&["apps", "isolate", "agent"]));
    let off = home.run(&["apps", "isolate", "agent", "--off"]);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert!(
        off.stdout.contains("owner's container again"),
        "{}",
        off.stdout
    );
    let list = home.run(&["apps", "list"]);
    assert!(
        list.stdout.contains("Agent (app, active), 0 memories"),
        "{}",
        list.stdout
    );
    let listed = home.json(&["apps", "list"]);
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["isolated"] == false),
        "{listed}"
    );
    assert_ne!(home.run(&["apps", "isolate", "nope"]).code, 0);
    d.stop();
}

#[test]
fn import_recalld_prints_the_expected_counts() {
    let home = Home::new();
    let mut d = home.daemon();
    let o = home.run(&["import", "recalld", fixture().to_str().unwrap(), "--json"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let expected: Value =
        serde_json::from_slice(&std::fs::read(fixture().join("expected-counts.json")).unwrap())
            .unwrap();
    assert_eq!(o.json(), expected);
    // The copies are gone.
    let left: Vec<_> = std::fs::read_dir(home.root().join("run"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("import-"))
        .collect();
    assert!(left.is_empty());
    d.stop();
}

#[test]
fn import_reads_the_export_fixtures() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/export");
    let home = Home::new();
    let mut d = home.daemon();
    let good = dir.join("good.jsonl");
    let r = home.json(&["import", good.to_str().unwrap()]);
    assert_eq!(r, json!({ "imported": 16, "skipped": 1, "errors": [] }));
    // The bad file in a store of its own: exit code 1 and the listed error lines.
    home.json(&["apps", "create", "Bad"]);
    let bad = dir.join("bad.jsonl");
    let o = home.run(&[
        "import",
        bad.to_str().unwrap(),
        "--app",
        "bad",
        "--on-conflict",
        "error",
        "--json",
    ]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    let r = o.json();
    let expected: Value =
        serde_json::from_slice(&std::fs::read(dir.join("bad-expected.json")).unwrap()).unwrap();
    let lines = |v: &Value| -> Vec<(Value, Value)> {
        v["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["line"].clone(), e["code"].clone()))
            .collect()
    };
    assert_eq!(lines(&r), lines(&expected), "{r}");
    assert_eq!(
        (&r["imported"], &r["skipped"]),
        (&expected["imported"], &expected["skipped"])
    );
    d.stop();
}

#[test]
fn config_check_model_verify_and_test_mode() {
    let home = Home::new().with("KNOGGIN_AUTH__WEB_CLIENT_SECRET", "secret-marker-123");
    let o = home.run(&["config", "check"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("auth.web_client_secret = [set]"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("server.bind = \"127.0.0.1:0\""),
        "{}",
        o.stdout
    );
    assert!(!o.stdout.contains("secret-marker-123"));
    let v = home.json(&["config", "check", "--role", "router"]);
    // Real JSON values: strings, booleans, numbers and arrays.
    assert_eq!(v["auth.mode"], "oauth");
    assert_eq!(v["model.download"], true);
    assert_eq!(v["retention.days"], 7);
    assert_eq!(v["auth.audiences"], json!([]));
    assert_eq!(v["auth.web_client_secret"], "[set]");
    let bad = Home::new().with("KNOGGIN_TEST_MODE", "yes");
    assert_eq!(bad.run(&["config", "check"]).code, 1);
    let unknown = Home::new();
    std::fs::create_dir_all(unknown.root()).unwrap();
    std::fs::write(unknown.root().join("config.toml"), "[server]\nbnd = 1\n").unwrap();
    let o = unknown.run(&["config", "check"]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("bnd"), "{}", o.stderr);
    // No model files: verify reports them and exits 1, without loading anything.
    let o = home.run(&["model", "verify", "--json"]);
    assert_eq!(o.code, 1);
    assert_eq!(o.json()["graph"], "missing");
    // Wrong usage is 2.
    for days in ["seven", "-1", "1.5"] {
        assert_eq!(
            home.run(&["keys", "create", "--expires-days", days]).code,
            2,
            "{days}"
        );
    }
    assert_eq!(home.run(&["frobnicate"]).code, 2);
}

/// A fake `open` and `xdg-open` first on `PATH`, which only note the file they are given,
/// so that no test opens a real browser.
fn with_fake_opener(home: Home) -> (Home, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.dir.path().join("bin");
    let noted = home.dir.path().join("opened");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["open", "xdg-open"] {
        let script = bin.join(name);
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$1\" >> '{}'\n", noted.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (home.with("PATH", &path), noted)
}

#[test]
fn open_starts_the_daemon_and_opens_a_private_page() {
    use std::os::unix::fs::PermissionsExt;
    let (home, noted) = with_fake_opener(Home::new());
    let _stop = support::Started(&home);
    // `--print-url` starts the daemon and only prints the address.
    let o = home.run(&["open", "--print-url"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let url = o.stdout.trim().to_owned();
    assert!(url.starts_with("http://") && url.contains("/?t="), "{url}");
    assert!(!noted.exists(), "--print-url opened something");
    // Without it the address goes into a private file under run/, and that file is opened.
    let o = home.run(&["open"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let opened = std::fs::read_to_string(&noted).unwrap();
    let page = PathBuf::from(opened.trim());
    assert_eq!(page.parent().unwrap(), home.root().join("run"));
    let name = page.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(
        name.starts_with("open-") && name.ends_with(".html"),
        "{name}"
    );
    assert_eq!(
        std::fs::metadata(&page).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let html = std::fs::read_to_string(&page).unwrap();
    assert!(html.contains("/?t="), "{html}");
    assert!(!html.contains(&url), "a one-time code was used twice");
    assert!(!o.stdout.contains("/?t=") && !o.stderr.contains("/?t="));
}

#[test]
fn open_exits_4_and_opens_nothing_when_the_install_is_locked() {
    let (home, noted) = with_fake_opener(Home::new());
    let mut d = home.daemon();
    d.stop();
    std::fs::remove_file(home.root().join("master.key")).unwrap();
    let _stop = support::Started(&home);
    for args in [vec!["open", "--print-url"], vec!["open"]] {
        let o = home.run(&args);
        assert_eq!(o.code, 4, "{args:?}: {}{}", o.stdout, o.stderr);
        assert!(o.stderr.contains("master_key_missing"), "{}", o.stderr);
    }
    assert!(!noted.exists(), "a locked install opened a page");
}

#[test]
fn key_import_loads_a_backup_into_a_copied_data_folder() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let mut d = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "opened again" })),
    );
    assert_eq!(r.status, 201);
    let backup = home.dir.path().join("backup.json");
    let b = backup.to_str().unwrap();
    // Refused while the daemon runs.
    assert_ne!(home.run(&["key", "import", b]).code, 0);
    d.stop();
    assert_eq!(home.run(&["key", "export", "--out", b]).code, 0);
    // The data folder on a new machine: no key, no record.
    std::fs::remove_file(home.root().join("master.key")).unwrap();
    std::fs::remove_file(home.data().join("key-source.json")).unwrap();
    // A backup that others can write is refused.
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert_ne!(home.run(&["key", "import", b]).code, 0);
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(home.json(&["key", "import", b])["source"], "key_file");
    assert!(home.data().join("key-source.json").exists());
    let mut d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &[], None);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["items"][0]["summary"], "opened again");
    d.stop();
}

#[test]
fn without_test_mode_the_daemon_uses_the_real_model() {
    let home = Home::new();
    let models = home.dir.path().join("models");
    std::fs::create_dir_all(&models).unwrap();
    // The real model's files are missing and downloads are off, so nothing is fetched,
    // loaded or written; the state says so under the real model's identity.
    let mut d = home.daemon_with(|c| {
        c.env_remove("KNOGGIN_TEST_MODE")
            .env("KNOGGIN_MODEL__DOWNLOAD", "false")
            .env("KNOGGIN_MODEL__DIR", &models);
    });
    let model = home.json(&["status"])["model"].clone();
    assert_eq!(model["state"], "unavailable", "{model}");
    assert_eq!(model["reason"], "files_missing", "{model}");
    let identity = model["identity"].as_str().unwrap();
    assert!(identity.starts_with("embeddinggemma"), "{model}");
    assert!(!d.stderr().contains("test mode is on"));
    assert_eq!(std::fs::read_dir(&models).unwrap().count(), 0);
    d.stop();
}

#[test]
fn a_detached_daemon_logs_each_line_once() {
    let home = Home::new();
    let _stop = support::Started(&home);
    assert_eq!(home.run(&["start"]).code, 0);
    assert_eq!(home.run(&["stop"]).code, 0);
    let log = std::fs::read_to_string(home.root().join("logs/daemon.log")).unwrap();
    assert_eq!(log.matches("the daemon is ready").count(), 1, "{log}");
}

#[test]
fn start_passes_the_log_level_and_not_the_api_key() {
    let home = Home::new().with("KNOGGIN_API_KEY", "knoggin_live_mkrapikey");
    let _stop = support::Started(&home);
    let o = home.run(&["start", "--log-level", "warn"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let pid = home.pid().to_string();
    let cmdline = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid])
        .output()
        .unwrap();
    let cmdline = String::from_utf8_lossy(&cmdline.stdout).into_owned();
    assert!(cmdline.contains("--log-level warn"), "{cmdline}");
    if cfg!(target_os = "linux") {
        // On Linux the daemon marks itself not dumpable, which also makes its
        // environment unreadable to the same user: the check that matters there.
        let err = std::fs::read(format!("/proc/{pid}/environ")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
    } else {
        let out = std::process::Command::new("ps")
            .args(["eww", "-o", "command=", "-p", &pid])
            .output()
            .unwrap();
        let env = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            env.contains("KNOGGIN_HOME="),
            "ps shows no environment: {env}"
        );
        assert!(!env.contains("KNOGGIN_API_KEY"), "{env}");
    }
    assert_eq!(home.run(&["stop"]).code, 0);
    let log = std::fs::read_to_string(home.root().join("logs/daemon.log")).unwrap();
    assert!(
        !log.contains("the daemon is ready"),
        "an info line at warn: {log}"
    );
}

#[test]
fn model_fetch_writes_nothing_into_model_dir_when_downloads_are_off() {
    let home = Home::new().with("KNOGGIN_MODEL__DOWNLOAD", "false");
    let o = home.run(&["model", "fetch"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("model.download"), "{}", o.stderr);
    assert!(!home.root().join("models").exists());
}

#[test]
fn use_previous_with_json_needs_yes() {
    let home = Home::new();
    let o = home.run(&["state", "use-previous", "--json"]);
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.is_empty(), "{}", o.stdout);
    assert!(o.stderr.contains("--yes"), "{}", o.stderr);
}

#[test]
fn the_test_issuer_refuses_to_start_outside_test_mode() {
    let home = Home::new();
    let o = home
        .cmd(&[
            "test-issuer",
            "--bind",
            "127.0.0.1:0",
            "--issuer-url",
            "http://127.0.0.1:1",
        ])
        .env_remove("KNOGGIN_TEST_MODE")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("test mode only"));
}

/// The IDs of the personal store's memories, by summary.
fn memories(home: &Home, store: Option<&str>) -> Vec<String> {
    let headers: Vec<(&str, &str)> = store.map(|s| ("Knoggin-Store", s)).into_iter().collect();
    let r = home.sock("GET", "/v1/memories?limit=100", &headers, None);
    assert_eq!(r.status, 200, "{}", r.text());
    let mut out: Vec<String> = r.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["summary"].as_str().unwrap().to_owned())
        .collect();
    out.sort();
    out
}

/// Waits until the timers saved a snapshot other than `than`; returns its ID.
fn newer_snapshot(home: &Home, app: &[&str], than: &str) -> String {
    for _ in 0..200 {
        let mut args = vec!["snapshots", "list"];
        args.extend_from_slice(app);
        let list = home.json(&args);
        let top = list["items"][0]["id"].as_str().unwrap_or("").to_owned();
        if top != than {
            return top;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("no newer snapshot was saved");
}

fn seed_snapshot_chain(home: &Home) -> String {
    let seeds: Vec<_> = (0..18)
        .map(|i| json!({ "summary": format!("memory {i}"), "fullText": "x".repeat(50_000) }))
        .collect();
    let saved = home.sock(
        "POST",
        "/v1/memories/batch",
        &[],
        Some(&json!({"memories": seeds})),
    );
    assert_eq!(saved.status, 200, "{}", saved.text());
    let base = newer_snapshot(home, &[], "");
    assert_eq!(
        home.sock(
            "POST",
            "/v1/memories",
            &[],
            Some(&json!({"summary": "new"}))
        )
        .status,
        201
    );
    let change = newer_snapshot(home, &[], &base);
    let before = home.json(&["snapshots", "list"]);
    assert_eq!(before["items"][0]["id"], change);
    assert_eq!(before["items"][0]["storage"]["kind"], "changes");
    change
}

#[test]
fn snapshots_now_full_replaces_a_chain_with_a_standalone_point() {
    let home = Home::new();
    let _d = home.daemon();
    let change = seed_snapshot_chain(&home);
    let copy = home.json(&["snapshots", "now", "--full"]);
    assert_ne!(copy["id"], change);
    assert_eq!(copy["storage"]["kind"], "full");
    assert_eq!(copy["storage"]["basedOn"], Value::Null);
    assert_eq!(memories(&home, None).len(), 19);
}

#[test]
fn snapshots_now_all_full_keeps_a_standalone_point() {
    let home = Home::new();
    let _d = home.daemon();
    let change = seed_snapshot_chain(&home);
    let set = home.json(&["snapshots", "now", "--all", "--full", "--keep"]);
    assert_eq!(set["stores"], 1);
    assert_eq!(set["failed"], 0);
    assert_eq!(set["kept"], true);
    let list = home.json(&["snapshots", "list"]);
    let point = &list["items"][0];
    assert_ne!(point["id"], change);
    assert_eq!(point["storage"]["kind"], "full");
    assert_eq!(point["storage"]["basedOn"], Value::Null);
    assert_eq!(point["kept"], true);
    let preview = home.json(&["restore", set["id"].as_str().unwrap(), "--all", "--dry-run"]);
    assert_eq!(preview["stores"][0]["snapshot"]["id"], point["id"]);
}

#[test]
fn snapshots_and_restore_from_the_command_line() {
    let home = Home::new();
    let _d = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "first" })),
    );
    assert_eq!(r.status, 201);
    let first_memory = r.json()["id"].as_str().unwrap().to_owned();
    let now = home.json(&[
        "snapshots",
        "now",
        "--name",
        "Before the cleanup",
        "--note",
        "why",
    ]);
    assert_eq!(
        (&now["created"], &now["kind"]),
        (&json!(true), &json!("manual"))
    );
    let first = now["id"].as_str().unwrap().to_owned();
    let o = home.run(&["snapshots", "list"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains(&format!("{first}  Before the cleanup  taken ")),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("\n    why"), "{}", o.stdout);
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({ "summary": "second" })),
    );
    assert_eq!(r.status, 201);
    newer_snapshot(&home, &[], &first);

    let kept = home.json(&["snapshots", "keep", &first]);
    assert_eq!(kept["kept"], true);
    let released = home.json(&["snapshots", "release", &first]);
    assert_eq!(
        (&released["kept"], &released["stays"]),
        (&json!(false), &json!("until"))
    );
    let renamed = home.json(&["snapshots", "rename", &first, "--name", "Renamed"]);
    assert_eq!(renamed["name"], "Renamed");
    let renamed = home.json(&["snapshots", "rename", &first, "--name", ""]);
    assert_eq!(renamed["nameIsDefault"], true);
    assert_eq!(
        home.json(&["snapshots", "delete", &first])["deleted"],
        first
    );
    let o = home.run(&["snapshots", "list"]);
    assert!(o.stdout.contains("removed "), "{}", o.stdout);
    let undeleted = home.json(&["snapshots", "undelete", &first]);
    assert_ne!(undeleted["stays"], "removing");

    // Nothing is an hour old yet.
    let o = home.run(&["restore", "--ago", "1h", "--dry-run"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("The oldest snapshot is from"),
        "{}",
        o.stderr
    );
    let plan = home.json(&["restore", &first, "--dry-run"]);
    assert_eq!(plan["dryRun"], true);
    assert_eq!(plan["target"]["snapshot"], first);
    // `knoggin restore` alone lists what to pick from.
    let o = home.run(&["restore"]);
    assert!(
        o.stdout.contains("Pick one: knoggin restore <id>"),
        "{}",
        o.stdout
    );
    // It asks first; anything but yes restores nothing.
    let o = home.run(&["restore", &first]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("Restore? Type yes:"), "{}", o.stdout);
    assert!(o.stdout.contains("Nothing was restored."), "{}", o.stdout);
    // Nothing to cancel.
    let o = home.run(&["restore", "--cancel"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("No restore of this store"),
        "{}",
        o.stderr
    );

    // A forget: restoring the snapshot from before it needs the flag.
    let r = home.sock("DELETE", &format!("/v1/memories/{first_memory}"), &[], None);
    assert!(r.status < 300, "{}", r.text());
    let o = home.run(&["restore", &first, "--json"]);
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("--yes"), "{}", o.stderr);
    // Refused before the question: the plan shows it would bring them back.
    let o = home.run(&["restore", &first]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("Add --undo-forgets"), "{}", o.stderr);
    assert!(!o.stdout.contains("Restore? Type yes:"), "{}", o.stdout);
    let o = home.run(&["restore", &first, "--yes"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("Add --undo-forgets"), "{}", o.stderr);
    assert_eq!(memories(&home, None), ["second"]);
    let o = home.run(&["restore", &first, "--yes", "--undo-forgets"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.starts_with("Restored the personal store to "),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("To undo: knoggin restore --undo"),
        "{}",
        o.stdout
    );
    assert_eq!(memories(&home, None), ["first"]);
    let undone = home.json(&["restore", "--undo"]);
    assert_eq!(
        (&undone["state"], &undone["dryRun"]),
        (&json!("done"), &json!(false))
    );
    assert_eq!(memories(&home, None), ["second"]);
}

#[test]
fn restore_brings_back_a_store_whose_newest_snapshot_cannot_be_read() {
    let home = Home::new();
    let mut d = home.daemon();
    let app = home.json(&["apps", "create", "notes"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let store = [("Knoggin-Store", app.as_str())];
    let r = home.sock(
        "POST",
        "/v1/memories",
        &store,
        Some(&json!({ "summary": "first" })),
    );
    assert_eq!(r.status, 201);
    let first = home.json(&["snapshots", "now", "--app", "notes"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &store,
        Some(&json!({ "summary": "second" })),
    );
    assert_eq!(r.status, 201);
    newer_snapshot(&home, &["--app", "notes"], &first);
    d.stop();
    // The newest file, which the stop may have written.
    let dir = home.data().join(format!("stores/{app}"));
    let newest = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".kgs"))
        .max()
        .unwrap();
    assert_ne!(newest, format!("{first}.kgs"));
    std::fs::write(dir.join(newest), b"not a snapshot").unwrap();
    let _d = home.daemon();
    let r = home.sock("GET", "/v1/memories", &store, None);
    assert_eq!(
        r.json()["error"]["reason"],
        "snapshot_unreadable",
        "{}",
        r.text()
    );
    let o = home.run(&["restore", &first, "--app", "notes", "--yes"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("knoggin restore --undo --app notes"),
        "{}",
        o.stdout
    );
    assert_eq!(memories(&home, Some(&app)), ["first"]);
}

#[test]
fn snapshot_sets_and_restore_all_from_the_command_line() {
    let home = Home::new();
    let _d = home.daemon();
    let write = |summary: &str| {
        let r = home.sock(
            "POST",
            "/v1/memories",
            &[],
            Some(&json!({ "summary": summary })),
        );
        assert_eq!(r.status, 201);
    };
    write("one");
    let set = home.json(&["snapshots", "now", "--all", "--name", "Before cleanup"]);
    let id = set["id"].as_str().unwrap();
    assert_eq!(set["stores"], 1);
    assert_eq!(set["kept"], false);
    let list = home.json(&["snapshots", "list", "--all"]);
    assert_eq!(list["items"][0]["name"], "Before cleanup");
    assert_eq!(home.json(&["snapshots", "keep", id, "--all"])["kept"], true);
    assert_eq!(
        home.json(&["snapshots", "release", id, "--all"])["kept"],
        false
    );
    assert_eq!(
        home.json(&["snapshots", "rename", id, "--all", "--name", "Earlier"])["name"],
        "Earlier"
    );

    write("two");
    let dry = home.json(&["restore", id, "--all", "--dry-run"]);
    assert_eq!(dry["target"]["set"], id);
    assert_eq!(dry["totals"]["ready"], 1);
    let refusal = home.run(&["restore", id, "--all"]);
    assert_eq!(refusal.code, 1);
    assert!(refusal.stdout.contains("Nothing was restored."));
    let done = home.json(&["restore", id, "--all", "--yes"]);
    assert_eq!(done["totals"]["restored"], 1, "{done}");
    let undo = home.json(&["restore", "--all", "--undo"]);
    assert_eq!(undo["undoes"], done["id"]);
    assert_eq!(undo["totals"]["restored"], 1, "{undo}");
    assert_eq!(
        home.json(&["snapshots", "delete", id, "--all"])["deleted"],
        id
    );
    assert_eq!(
        home.json(&["snapshots", "list", "--all"])["items"],
        json!([])
    );
}

#[test]
fn a_snapshot_set_keep_that_is_refused_exits_nonzero_and_names_the_store() {
    let home = Home::new().with("KNOGGIN_LIMITS__KEPT_SNAPSHOTS_PER_STORE", "0");
    let _daemon = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({"summary": "point to keep"})),
    );
    assert_eq!(r.status, 201);
    let set = home.json(&["snapshots", "now", "--all"]);
    let id = set["id"].as_str().unwrap();
    let kept = home.run(&["snapshots", "keep", id, "--all"]);
    assert_eq!(kept.code, 1, "{}{}", kept.stdout, kept.stderr);
    assert!(kept.stdout.contains("No snapshots were kept."));
    assert!(kept.stdout.contains("Personal store: snapshot_limit"));
    let kept = home.run(&["snapshots", "keep", id, "--all", "--json"]);
    assert_eq!(kept.code, 1);
    let outcome = kept.json();
    assert_eq!(outcome["kept"], false);
    assert_eq!(outcome["failed"], 1);
    assert_eq!(outcome["failedStores"][0]["name"], "Personal store");
}

#[test]
fn a_one_store_cli_release_reports_when_only_a_set_keeps_the_point() {
    let home = Home::new();
    let _daemon = home.daemon();
    let r = home.sock(
        "POST",
        "/v1/memories",
        &[],
        Some(&json!({"summary":"set point"})),
    );
    assert_eq!(r.status, 201);
    home.json(&["snapshots", "now", "--all", "--keep"]);
    let list = home.json(&["snapshots", "list"]);
    let point = list["items"][0]["id"].as_str().unwrap();
    let release = home.run(&["snapshots", "release", point]);
    assert_eq!(release.code, 0, "{}", release.stderr);
    assert!(
        release
            .stdout
            .contains("There was no independent keep to release")
    );
    assert_eq!(home.json(&["snapshots", "list"])["items"][0]["kept"], true);
}
