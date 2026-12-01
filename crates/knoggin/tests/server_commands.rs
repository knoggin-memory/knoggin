// SPDX-License-Identifier: AGPL-3.0-only
//! The server commands' arguments and refusals: every missing or unsupported setting is refused
//! before anything connects, with the setting's name, and wrong usage exits with 2. Nothing here
//! reaches a network.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use support::Home;

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Runs `args` with `--config <file>` holding `config`; asserts the exit code and that
/// stderr names `needle`.
fn refused(home: &Home, config: &str, args: &[&str], code: i32, needle: &str) {
    let file = home.dir.path().join("server.toml");
    write(&file, config);
    let mut all = vec!["--config", file.to_str().unwrap()];
    all.extend_from_slice(args);
    let o = home.run(&all);
    assert_eq!(o.code, code, "{args:?}: {}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains(needle),
        "{args:?} wants {needle:?}: {}",
        o.stderr
    );
}

#[test]
fn the_router_refuses_each_missing_or_unbuilt_setting_before_it_connects() {
    let home = Home::new();
    let d = home.dir.path();
    let token = d.join("launcher_token");
    write(&token, "t0ken\n");
    let o = home.run(&[
        "key",
        "generate",
        "--out",
        d.join("master_key").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = home.run(&[
        "key",
        "generate",
        "--out",
        d.join("state_key").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let secret = d.join("internal_secret");
    write(&secret, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n");
    let o = home.run(&["admin", "internal-cert", "--out-dir", d.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.stderr);

    let mut config = String::new();
    let step = |config: &mut String, add: &str, needle: &str| {
        config.push_str(add);
        refused(&home, config, &["router"], 1, needle);
    };
    step(&mut config, "", "launcher.kind is required");
    step(
        &mut config,
        "[launcher]\nkind = \"ecs\"\n",
        "launcher.ecs.subnets",
    );
    config = config.replace("kind = \"ecs\"", "kind = \"docker\"");
    step(&mut config, "", "launcher.docker.token");
    step(
        &mut config,
        &format!("[launcher.docker]\ntoken_file = \"{}\"\n", token.display()),
        "containers.max must be set",
    );
    step(
        &mut config,
        "[containers]\nmax = 4\n",
        "keys.provider is required",
    );
    step(
        &mut config,
        "[keys]\nprovider = \"kms\"\nkms_key_id = \"\"\n",
        "keys.kms_key_id",
    );
    config = config.replace("provider = \"kms\"", "provider = \"key_file\"");
    step(&mut config, "", "keys.master_key_file");
    config = config.replace(
        "kms_key_id = \"\"",
        &format!("master_key_file = \"{}\"", d.join("master_key").display()),
    );
    step(&mut config, "", "state.backend is required");
    step(
        &mut config,
        "[state]\nbackend = \"dynamodb\"\n",
        "state.dynamodb_table",
    );
    config = config.replace("backend = \"dynamodb\"", "backend = \"local_file\"");
    step(&mut config, "", "local daemon's");
    config = config.replace("backend = \"local_file\"", "backend = \"postgres\"");
    step(&mut config, "", "state.postgres_url");
    let url = d.join("postgres_url");
    // No `sslmode`: refused before any connection is tried.
    write(&url, "postgres://router@127.0.0.1:1/knoggin\n");
    config = config.replace(
        "backend = \"postgres\"",
        &format!(
            "backend = \"postgres\"\npostgres_url_file = \"{}\"",
            url.display()
        ),
    );
    step(&mut config, "", "state.postgres_doc_key_file");
    config = config.replace(
        "backend = \"postgres\"",
        &format!(
            "backend = \"postgres\"\npostgres_doc_key_file = \"{}\"",
            d.join("state_key").display()
        ),
    );
    step(&mut config, "", "internal.secret is required");
    step(
        &mut config,
        &format!(
            "[internal]\nsecret_file = \"{}\"\ncert_file = \"{}\"\nkey_file = \"{}\"\n",
            secret.display(),
            d.join("internal_cert.pem").display(),
            d.join("internal_key.pem").display()
        ),
        "storage.bucket is required",
    );
    step(
        &mut config,
        "[storage]\nbucket = \"snapshots\"\n",
        "server.public_url is required",
    );
    step(
        &mut config,
        "[server]\npublic_url = \"http://127.0.0.1:8080\"\n",
        "sslmode",
    );
}

/// The AWS settings: ECS, KMS and DynamoDB, each refused while incomplete. The walk stops
/// before every setting passes, so nothing ever reaches AWS.
#[test]
fn the_router_on_aws_refuses_each_missing_setting_before_it_connects() {
    let home = Home::new();
    let mut config = "[launcher]\nkind = \"ecs\"\n[launcher.ecs]\n".to_owned();
    let step = |config: &mut String, add: &str, needle: &str| {
        *config = config.replace("[launcher.ecs]\n", &format!("[launcher.ecs]\n{add}"));
        refused(&home, config, &["router"], 1, needle);
    };
    step(
        &mut config,
        "",
        "launcher.ecs.subnets and launcher.ecs.security_groups",
    );
    step(
        &mut config,
        "subnets = [\"subnet-a\"]\n",
        "launcher.ecs.security_groups",
    );
    step(
        &mut config,
        "security_groups = [\"sg-user\"]\n",
        "internal.router_url",
    );
    config.insert_str(
        0,
        "[internal]\nrouter_url = \"https://router.knoggin.internal:8443\"\n",
    );
    step(&mut config, "", "launcher.ecs.cluster");
    step(
        &mut config,
        "cluster = \"knoggin\"\n",
        "launcher.ecs.task_definition",
    );
    step(
        &mut config,
        "task_definition = \"knoggin-user:3\"\n",
        "launcher.ecs.capacity_provider",
    );
    // No containers.max is needed on AWS.
    step(
        &mut config,
        "capacity_provider = \"knoggin-hosts\"\n",
        "keys.provider is required",
    );
    config.insert_str(0, "[keys]\nprovider = \"kms\"\n");
    refused(&home, &config, &["router"], 1, "keys.kms_key_id");
    config = config.replace(
        "provider = \"kms\"\n",
        "provider = \"kms\"\nkms_key_id = \"arn:aws:kms:x\"\n",
    );
    refused(&home, &config, &["router"], 1, "state.backend is required");
    config.insert_str(0, "[state]\nbackend = \"dynamodb\"\n");
    refused(&home, &config, &["router"], 1, "state.dynamodb_table");
    config = config.replace(
        "backend = \"dynamodb\"\n",
        "backend = \"dynamodb\"\ndynamodb_table = \"knoggin\"\n",
    );
    refused(
        &home,
        &config,
        &["router"],
        1,
        "internal.secret is required",
    );
}

/// Kubernetes: the launcher's settings at load, then a router outside a cluster. Nothing
/// reaches a cluster.
#[test]
fn the_router_on_kubernetes_refuses_each_missing_setting_and_to_run_outside_a_cluster() {
    let home = Home::new();
    let mut config = "[launcher]\nkind = \"kubernetes\"\n[launcher.kubernetes]\n".to_owned();
    let step = |config: &mut String, add: &str, needle: &str| {
        *config = config.replace(
            "[launcher.kubernetes]\n",
            &format!("[launcher.kubernetes]\n{add}"),
        );
        refused(&home, config, &["router"], 1, needle);
    };
    step(&mut config, "", "launcher.kubernetes.namespace must be set");
    step(
        &mut config,
        "namespace = \"knoggin-users\"\n",
        "launcher.kubernetes.image must be <repository>@sha256:<64 hex digits>",
    );
    step(
        &mut config,
        &format!(
            "image = \"ghcr.io/knoggin-memory/knoggin@sha256:{}\"\n",
            "0".repeat(64)
        ),
        "internal.router_url must be set with launcher.kind = \"kubernetes\"",
    );
    config.insert_str(
        0,
        "[internal]\nrouter_url = \"https://knoggin-internal.knoggin.svc:8443\"\n",
    );
    step(
        &mut config,
        "",
        "launcher.kind = \"kubernetes\" needs to run inside a cluster (KUBERNETES_SERVICE_HOST is not set)",
    );
    let inside = Home::new().with("KUBERNETES_SERVICE_HOST", "10.96.0.1");
    refused(
        &inside,
        &config,
        &["router"],
        1,
        "launcher.kind = \"kubernetes\" needs to run inside a cluster (KUBERNETES_SERVICE_PORT is not set)",
    );
    // `admin retire-before --stop-all` builds the router's launcher, before it connects.
    refused(
        &home,
        &config,
        &["admin", "retire-before", "now", "--wait", "5", "--stop-all"],
        1,
        "launcher.kind = \"kubernetes\" needs to run inside a cluster (KUBERNETES_SERVICE_HOST is not set)",
    );
}

#[test]
fn the_other_roles_refuse_what_they_miss_and_wrong_usage_exits_2() {
    let home = Home::new();
    refused(
        &home,
        "",
        &["lifecycle", "--every", "10x"],
        2,
        "whole number",
    );
    refused(
        &home,
        "",
        &["lifecycle", "--every", "0s"],
        2,
        "whole number",
    );
    refused(&home, "", &["lifecycle"], 1, "state.backend is required");
    refused(
        &home,
        "[state]\nbackend = \"postgres\"\n",
        &["lifecycle", "--every", "10m"],
        1,
        "state.postgres_url",
    );
    refused(&home, "", &["launcher"], 1, "launcher.docker.token");
    // A user container reads no config file and needs its five values.
    refused(
        &home,
        "this is not toml",
        &["serve"],
        1,
        "KNOGGIN_CONTAINER_ID",
    );
    refused(
        &home,
        "",
        &["admin", "restore", "--store", "x"],
        2,
        "--snapshot",
    );
    refused(
        &home,
        "",
        &[
            "admin",
            "restore",
            "--store",
            "x",
            "--snapshot",
            "1-1",
            "--cancel",
        ],
        2,
        "cannot be used with",
    );
    // Lowering the floor is only for a restore that also undoes forgets.
    refused(
        &home,
        "",
        &[
            "admin",
            "restore",
            "--store",
            "x",
            "--snapshot",
            "1-1",
            "--below-floor",
        ],
        2,
        "--undo-forgets",
    );
    refused(&home, "", &["admin", "retire-before"], 2, "<WHEN>");
    // The wait and the stop: their ranges, and the stop only on Kubernetes, refused before
    // any connection.
    let retire = |args: &[&str], code, needle| {
        let mut all = vec!["admin", "retire-before"];
        all.extend_from_slice(args);
        refused(&home, "", &all, code, needle);
    };
    retire(&["now", "--stop-all"], 2, "--wait");
    retire(&["now", "--wait", "0"], 2, "--wait");
    retire(&["now", "--wait", "3601"], 2, "--wait");
    retire(&["clear", "--wait", "5"], 1, "--wait is not for clear");
    for config in [
        "",
        "[launcher]\nkind = \"docker\"\n",
        "[launcher]\nkind = \"ecs\"\n",
    ] {
        refused(
            &home,
            config,
            &["admin", "retire-before", "now", "--wait", "5", "--stop-all"],
            1,
            "--stop-all is only for Kubernetes, where ended pods stay until they are deleted",
        );
    }
    refused(
        &home,
        "[keys]\nprovider = \"kms\"\nkms_key_id = \"arn\"\n",
        &["admin", "selftest"],
        1,
        "state.backend is required",
    );
    refused(
        &home,
        "[keys]\nprovider = \"kms\"\n",
        &["admin", "selftest"],
        1,
        "keys.kms_key_id",
    );
    refused(
        &home,
        "[state]\nbackend = \"dynamodb\"\n",
        &["lifecycle"],
        1,
        "state.dynamodb_table",
    );
    // On KMS too, a rotation replaces the state database's keys: it needs the database.
    let kms = "[keys]\nprovider = \"kms\"\nkms_key_id = \"arn\"\n";
    refused(
        &home,
        kms,
        &["admin", "rotate-master-key"],
        1,
        "state.backend is required",
    );
    // With KMS and the table holding the state key there is no key file to prepare, nor
    // one prepared.
    for flag in ["--prepare", "--prepared"] {
        refused(
            &home,
            &format!("{kms}[state]\nbackend = \"dynamodb\"\ndynamodb_table = \"t\"\n"),
            &["admin", "rotate-master-key", flag],
            1,
            "no key file to prepare",
        );
    }
    refused(
        &home,
        kms,
        &["admin", "rotate-master-key", "--prepare", "--prepared"],
        2,
        "cannot be used with",
    );
}

#[test]
fn key_generate_and_internal_cert_write_new_private_files_only() {
    let home = Home::new();
    let d = home.dir.path();
    let out = d.join("state_key");
    let o = home.run(&["--json", "key", "generate", "--out", out.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.json()["kekId"].as_str().unwrap().starts_with("local:"));
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let set: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(set["version"], 1);
    let o = home.run(&["key", "generate", "--out", out.to_str().unwrap()]);
    assert_ne!(o.code, 0, "an existing file is never replaced");

    let o = home.run(&["admin", "internal-cert", "--out-dir", d.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    for name in ["internal_cert.pem", "internal_key.pem"] {
        let p = d.join(name);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "{name}"
        );
    }
    assert!(
        std::fs::read_to_string(d.join("internal_cert.pem"))
            .unwrap()
            .starts_with("-----BEGIN CERTIFICATE-----")
    );
    let o = home.run(&["admin", "internal-cert", "--out-dir", d.to_str().unwrap()]);
    assert_ne!(o.code, 0, "existing files are never replaced");
}

#[test]
fn a_server_role_logs_json_lines_to_standard_output() {
    // The port a user container listens on is held, so `serve` logs that and ends at once.
    let _held = std::net::TcpListener::bind("0.0.0.0:8443");
    let home = Home::new()
        .with(
            "KNOGGIN_CONTAINER_ID",
            "00000000-0000-4000-8000-000000000001",
        )
        .with("KNOGGIN_LAUNCH_SECRET", &"ab".repeat(32))
        .with("KNOGGIN_ROUTER_URL", "https://127.0.0.1:9")
        .with("KNOGGIN_ROUTER_CERT_SHA256", &"cd".repeat(32))
        .with("KNOGGIN_LOG__LEVEL", "info");
    let mut child = home
        .cmd(&["serve"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Should the port be free after all, a stop signal ends the role instead.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
    }
    let o = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not a JSON line: {l}")))
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["fields"]["message"] == "the container role ended"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(!stderr.contains("the container role ended"), "{stderr}");
}

/// `--prepare` needs no database: it adds a new current key to the master key file and to
/// the state key file, and keeps the old master key.
#[test]
fn prepare_adds_new_keys_to_the_key_files_without_a_database() {
    use knoggin_crypto::source::{FileRule, read_key_file};
    let home = Home::new();
    let d = home.dir.path();
    let (master, state) = (d.join("master_key"), d.join("state_key"));
    for f in [&master, &state] {
        let o = home.run(&["key", "generate", "--out", f.to_str().unwrap()]);
        assert_eq!(o.code, 0, "{}", o.stderr);
    }
    let read = |f: &Path| read_key_file(f, FileRule::NotWritableByOthers).unwrap();
    let (master_before, state_before) = (
        read(&master).current_kek_id(),
        read(&state).current_kek_id(),
    );
    let file = d.join("server.toml");
    write(
        &file,
        &format!(
            "[keys]\nprovider = \"key_file\"\nmaster_key_file = \"{}\"\n\
             [state]\nbackend = \"postgres\"\npostgres_doc_key_file = \"{}\"\n",
            master.display(),
            state.display()
        ),
    );
    let o = home.run(&[
        "--config",
        file.to_str().unwrap(),
        "--json",
        "admin",
        "rotate-master-key",
        "--prepare",
    ]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let v = o.json();
    let (m, s) = (read(&master), read(&state));
    assert_eq!(v["masterKekId"], m.current_kek_id().as_str());
    assert_eq!(v["stateKeyId"], s.current_kek_id().as_str());
    assert_ne!(m.current_kek_id(), master_before);
    assert_ne!(s.current_kek_id(), state_before);
    assert_eq!((m.len(), s.len()), (2, 2));
    for f in [&master, &state] {
        assert_eq!(
            std::fs::metadata(f).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }
}
