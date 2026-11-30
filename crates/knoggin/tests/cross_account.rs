// SPDX-License-Identifier: AGPL-3.0-only
//! A second OS account, `knoggin-agent`, against the owner's daemon: through the key-only
//! socket in its documented folder it reaches one app with that app's key and nothing else
//! of the owner's, and it can neither take nor share the TCP listener's port.
//!
//! Needs that account, the socket folder and passwordless `sudo`, which
//! `scripts/cross-account-setup.sh` makes. Runs only with `KNOGGIN_CROSS_ACCOUNT=1`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::json;
use support::{Home, bridge_cmd, call, refused, tool_json};

const AGENT: &str = "knoggin-agent";
const PORT: &str = "7690";

/// Connects to the Unix socket `$ARGV[0]`: `connected`, or the error's name.
const CONNECT: &str = r#"use Socket;
sub e { my ($n) = grep { $!{$_} } keys %!; $n // "$!" }
socket(my $s, AF_UNIX, SOCK_STREAM, 0) or die "socket: $!";
print connect($s, pack_sockaddr_un($ARGV[0])) ? "connected\n" : e() . "\n";"#;

/// Listens on `127.0.0.1:$ARGV[0]` until its standard input closes.
const SQUAT: &str = r#"use Socket qw(:all);
socket(my $s, AF_INET, SOCK_STREAM, 0) or die "socket: $!";
bind($s, pack_sockaddr_in($ARGV[0], inet_aton("127.0.0.1"))) or die "bind: $!";
listen($s, 8) or die "listen: $!";
$| = 1; print "listening\n"; my $rest = <STDIN>;"#;

/// Binds port `$ARGV[0]` on three addresses, with and without each reuse option: one line
/// per try, `<address> <options>: bound` or the error's name.
const BINDS: &str = r#"use Socket qw(:all);
sub e { my ($n) = grep { $!{$_} } keys %!; $n // "$!" }
my %opt = (SO_REUSEADDR => SO_REUSEADDR, SO_REUSEPORT => SO_REUSEPORT);
for my $h (["127.0.0.1", AF_INET], ["::1", AF_INET6], ["0.0.0.0", AF_INET]) {
    my ($host, $family) = @$h;
    my $addr = $family == AF_INET
        ? pack_sockaddr_in($ARGV[0], inet_aton($host))
        : pack_sockaddr_in6($ARGV[0], inet_pton(AF_INET6, $host));
    for my $o ([], ["SO_REUSEADDR"], ["SO_REUSEPORT"], ["SO_REUSEADDR", "SO_REUSEPORT"]) {
        socket(my $s, $family, SOCK_STREAM, 0) or die "socket: $!";
        for (@$o) { setsockopt($s, SOL_SOCKET, $opt{$_}, 1) or die "$_: $!" }
        my $label = @$o ? join("+", @$o) : "no options";
        print "$host $label: ", (bind($s, $addr) ? "bound" : e()), "\n";
        close $s;
    }
}"#;

/// Whether to run: `KNOGGIN_CROSS_ACCOUNT=1`, and then the agent account must be another user.
fn enabled() -> bool {
    if std::env::var("KNOGGIN_CROSS_ACCOUNT").as_deref() != Ok("1") {
        eprintln!("KNOGGIN_CROSS_ACCOUNT is not 1: skipped");
        return false;
    }
    let o = as_agent(Path::new("/usr/bin/id"), &["-u"], &[])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "no account {AGENT} to run as; run scripts/cross-account-setup.sh first: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let uid = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    assert_ne!(uid, rustix::process::getuid().as_raw().to_string());
    true
}

/// `program` as the agent account, from `/`, with only the environment in `env`. `sudo` is
/// the one step here that needs root.
fn as_agent(program: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut c = Command::new("sudo");
    c.args(["-n", "-u", AGENT, "/usr/bin/env", "-i"])
        .args(env.iter().map(|(k, v)| format!("{k}={v}")))
        .arg(program)
        .args(args)
        .current_dir("/");
    c
}

/// A Perl script run as the agent, and its output lines. Perl comes with both systems and
/// sets socket options that no command-line tool does.
fn agent_perl(script: &str, args: &[&str]) -> Vec<String> {
    let mut all = vec!["-e", script];
    all.extend_from_slice(args);
    let o = as_agent(Path::new("/usr/bin/perl"), &all, &[])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The key-only socket's folder at its documented place for this account.
fn socket_folder() -> PathBuf {
    let o = Command::new("id").arg("-un").output().unwrap();
    let owner = String::from_utf8(o.stdout).unwrap().trim().to_owned();
    let base = if cfg!(target_os = "macos") {
        "/Library/Application Support/Knoggin"
    } else {
        "/var/lib/knoggin"
    };
    Path::new(base).join(owner)
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
#[ignore = "needs a second OS account: run scripts/cross-account-setup.sh, then with KNOGGIN_CROSS_ACCOUNT=1"]
fn another_account_reaches_one_app_through_the_key_socket_and_nothing_else() {
    if !enabled() {
        return;
    }
    // The owner's home sits in a folder every account may enter, as a home folder can be,
    // and the owner made the Knoggin folder by hand, readable by all (`mkdir` gives 0755),
    // which Knoggin accepts. So only the modes of the run and data folders and of the key
    // file, which Knoggin makes, keep the agent out.
    let dir = tempfile::Builder::new()
        .prefix("kg")
        .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
        .unwrap();
    chmod(dir.path(), 0o755);
    let folder = socket_folder();
    let socket = folder.join("key.sock");
    let path = socket.to_str().unwrap();
    let home = Home {
        dir,
        extra: Vec::new(),
    }
    .with("KNOGGIN_SERVER__KEY_SOCKET", path);
    std::fs::create_dir(home.root()).unwrap();
    chmod(&home.root(), 0o755);
    let mut d = home.daemon_with(|c| {
        c.env_remove("KNOGGIN_SERVER__BIND");
    });
    let app = home.json(&["apps", "create", "research-agent"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let secret = home.json(&["keys", "create", "--app", "research-agent"])["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let personal = home.sock("GET", "/v1/session", &[], None).json()["personalStoreId"]
        .as_str()
        .unwrap()
        .to_owned();
    for (store, summary) in [
        (personal.as_str(), "Marker of the personal store"),
        (app.as_str(), "Marker of the research app"),
    ] {
        let r = home.sock(
            "POST",
            "/v1/memories",
            &[("Knoggin-Store", store)],
            Some(&json!({ "summary": summary })),
        );
        assert_eq!(r.status, 201, "{}", r.text());
    }

    // The agent's copy of the program, in a folder it can read, and an empty home of the
    // owner's, which it can read but not write.
    let bin = home.dir.path().join("knoggin");
    std::fs::copy(support::BIN, &bin).unwrap();
    chmod(&bin, 0o755);
    let empty = home.dir.path().join("agent-home");
    std::fs::create_dir(&empty).unwrap();
    chmod(&empty, 0o755);
    let empty_path = empty.to_str().unwrap();
    let bridge = |key: Option<&str>| {
        let mut env = vec![("HOME", empty_path), ("KNOGGIN_HOME", empty_path)];
        env.extend(key.map(|k| ("KNOGGIN_API_KEY", k)));
        as_agent(&bin, &["mcp", "--socket", path], &env)
    };

    // With the app's key the bridge reaches that app only.
    let (out, err) = bridge_cmd(
        bridge(Some(&secret)),
        &[call(1, "recall_memories", json!({ "query": "marker" }))],
    );
    assert_eq!(out.len(), 1, "{err}");
    let recalled = tool_json(&out[0]);
    let found: Vec<&str> = recalled["memories"]
        .as_array()
        .unwrap_or_else(|| panic!("{recalled}"))
        .iter()
        .map(|m| m["summary"].as_str().unwrap())
        .collect();
    assert_eq!(found, ["Marker of the research app"], "{err}");
    // Without a key the bridge sends nothing; a key that does not exist is refused.
    let o = bridge(None).stdin(Stdio::null()).output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{stderr}");
    assert!(stderr.contains("needs KNOGGIN_API_KEY"), "{stderr}");
    let made_up = format!("knoggin_live_{}", "B".repeat(43));
    let (out, err) = bridge_cmd(
        bridge(Some(&made_up)),
        &[call(1, "list_memories", json!({}))],
    );
    assert_eq!(out.len(), 1, "{err}");
    assert_eq!(out[0]["error"]["data"]["code"], "unauthenticated", "{err}");
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);

    // The owner's own socket, data folder and key file are closed to the agent, though it
    // can list the Knoggin folder that holds them.
    let o = as_agent(Path::new("/bin/ls"), &[home.root().to_str().unwrap()], &[])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(home.sock("GET", "/healthz", &[], None).status, 200);
    assert_eq!(
        agent_perl(CONNECT, &[home.socket().to_str().unwrap()]),
        ["EACCES"]
    );
    for (program, target) in [
        ("/bin/ls", home.data()),
        ("/bin/cat", home.root().join("master.key")),
    ] {
        assert!(target.exists(), "{target:?}");
        let o = as_agent(Path::new(program), &[target.to_str().unwrap()], &[])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{program} {target:?}");
        assert!(stderr.contains("Permission denied"), "{stderr}");
    }
    // Nor can it put anything into the socket's folder.
    let squat = folder.join("squat");
    let o = as_agent(Path::new("/usr/bin/touch"), &[squat.to_str().unwrap()], &[])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{stderr}");
    assert!(stderr.contains("Permission denied"), "{stderr}");
    assert!(!squat.exists());
    assert_eq!(d.stop(), 0);
    assert!(!socket.exists(), "a clean stop removes the key socket");
}

#[test]
#[ignore = "needs a second OS account: run scripts/cross-account-setup.sh, then with KNOGGIN_CROSS_ACCOUNT=1"]
fn another_account_can_neither_take_nor_share_the_listener_port() {
    if !enabled() {
        return;
    }
    let home = Home::new().with("KNOGGIN_SERVER__BIND", &format!("127.0.0.1:{PORT}"));
    // The agent holds the port while Knoggin is stopped: the daemon refuses to start.
    let mut squatter = as_agent(Path::new("/usr/bin/perl"), &["-e", SQUAT, PORT], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(squatter.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "listening\n");
    let e = refused(&home);
    assert!(e.contains("is taken by another program"), "{e}");
    drop(squatter.stdin.take());
    assert!(squatter.wait().unwrap().success());
    // While Knoggin runs, no bind of the agent's gets the port, whatever the address or
    // the reuse options.
    let mut d = home.daemon();
    let binds = agent_perl(BINDS, &[PORT]);
    assert_eq!(binds.len(), 12, "{binds:?}");
    assert!(
        binds.iter().all(|b| b.ends_with(": EADDRINUSE")),
        "{binds:#?}"
    );
    assert_eq!(d.stop(), 0);
}
