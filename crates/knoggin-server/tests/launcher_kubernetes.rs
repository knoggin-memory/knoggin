// SPDX-License-Identifier: AGPL-3.0-only
//! `KubernetesLauncher` against a stub of the cluster's API (wiremock on loopback): the pod
//! it creates, the launch Secret after it, the launch spec checks, how pods map to container
//! facts, stop, the error mapping, the tidy-up of ended pods, the client's token and trust,
//! and the trial pod at router start. No cluster is involved.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use knoggin_core::Timestamp;
use knoggin_server::launcher::kubernetes::{
    ApiServer, DryRunError, KubernetesLauncher, LaunchSpec,
};
use knoggin_server::launcher::{
    ContainerEnv, ContainerInfo, ContainerSpec, EndReason, LaunchError, LaunchHandle, Launcher,
    LogLevel, RunState,
};
use knoggin_server::link::{CertPin, InternalSecret, ServerIdentity, serve_tls, server_config};
use knoggin_server::settings::{KubernetesSettings, NodeLabel, Toleration};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const NS: &str = "users";
const REPO: &str = "ghcr.io/knoggin-memory/knoggin";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const PODS: &str = "/api/v1/namespaces/users/pods";
const SECRETS: &str = "/api/v1/namespaces/users/secrets";
const SELECTOR: &str =
    "app.kubernetes.io/name=knoggin,app.kubernetes.io/instance=kn,app.kubernetes.io/component=user";
/// 2026-11-30T12:00:00Z.
const NOW: i64 = 1_796_040_000_000;
const MARKER: &str = "api-message-marker-7f3a";

fn image() -> String {
    format!("{REPO}@sha256:{DIGEST}")
}

fn settings() -> KubernetesSettings {
    KubernetesSettings {
        namespace: NS.into(),
        instance: "kn".into(),
        image: image(),
        service_account: "kn-user".into(),
        cpu_request_millis: 100,
        cpu_limit_millis: 1000,
        priority_class: None,
        node_selector: vec![],
        tolerations: vec![],
        image_pull_secrets: vec![],
        host_users: true,
        read_nodes: false,
    }
}

/// Every placement setting on.
fn placed() -> KubernetesSettings {
    KubernetesSettings {
        priority_class: Some("kn-users".into()),
        node_selector: vec!["pool=users".parse().unwrap(), "zone=".parse().unwrap()],
        tolerations: vec![
            "dedicated=users:NoSchedule".parse().unwrap(),
            "gpu:NoExecute".parse().unwrap(),
        ],
        image_pull_secrets: vec!["pull".into()],
        host_users: false,
        ..settings()
    }
}

struct Rig {
    server: MockServer,
    launcher: KubernetesLauncher,
    clock: Arc<AtomicI64>,
    token: PathBuf,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Self {
        Self::with(settings(), "", false).await
    }

    async fn with(settings: KubernetesSettings, runtime: &str, test_mode: bool) -> Self {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "token-one\n").unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let c = clock.clone();
        let launcher = KubernetesLauncher::new(
            ApiServer {
                url: server.uri(),
                ca_pem: None,
                token_file: token.clone(),
            },
            settings,
            1536,
            runtime,
            test_mode,
            Arc::new(move || c.load(Ordering::SeqCst)),
        )
        .unwrap();
        Self {
            server,
            launcher,
            clock,
            token,
            _dir: dir,
        }
    }

    async fn requests(&self) -> Vec<Request> {
        self.server.received_requests().await.unwrap()
    }

    /// The requests of `verb` to exactly `at`.
    async fn calls(&self, verb: &str, at: &str) -> Vec<Request> {
        self.requests()
            .await
            .into_iter()
            .filter(|r| r.method.as_str() == verb && r.url.path() == at)
            .collect()
    }

    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }
}

fn env(id: Uuid) -> ContainerEnv {
    ContainerEnv {
        container_id: id,
        launch_secret: InternalSecret::from_bytes([7; 32]).launch_secret(id),
        router_url: "https://10.0.0.5:8443".into(),
        router_cert_sha256: CertPin::of(b"router cert"),
        log_level: LogLevel::Info,
    }
}

fn spec(id: Uuid, launch: &str) -> ContainerSpec {
    ContainerSpec {
        container_id: id,
        spec: launch.into(),
        env: env(id),
    }
}

fn own(runtime: &str) -> String {
    LaunchSpec::new(&settings(), 1536, runtime).to_string()
}

fn name(id: Uuid) -> String {
    format!("knoggin-user-{id}")
}

/// The API's answer to a created pod.
fn created(uid: &str) -> ResponseTemplate {
    ResponseTemplate::new(201).set_body_json(json!({"metadata": {"uid": uid}}))
}

/// An API `Status` answer.
fn status(code: u16, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(
        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "message": message, "code": code}),
    )
}

/// The log lines written on this thread while it is held; a `#[tokio::test]` runs the
/// launcher's calls and tasks on its own thread.
struct Logs {
    sink: Arc<std::sync::Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logs {
    fn capture() -> Self {
        // A global subscriber that takes every line and writes none. With only this thread's
        // subscriber, another test's thread that reaches a log line first records that
        // nobody listens to it, for every thread, and this one never sees it.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
        });
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || LogWriter(writer.clone()))
            .with_ansi(false)
            .finish();
        Self {
            sink,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// The warnings written since the last call.
    fn warnings(&self) -> Vec<String> {
        let text = String::from_utf8(std::mem::take(&mut *self.sink.lock().unwrap())).unwrap();
        text.lines()
            .filter(|l| l.contains(" WARN "))
            .map(str::to_owned)
            .collect()
    }
}

struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn mount_launch(rig: &Rig) {
    Mock::given(method("POST"))
        .and(path(PODS))
        .respond_with(created("pod-uid-1"))
        .mount(&rig.server)
        .await;
    Mock::given(method("POST"))
        .and(path(SECRETS))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .mount(&rig.server)
        .await;
}

/// The pod the launcher must send for `id` with default settings.
fn golden(id: Uuid) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name(id),
            "labels": {
                "app.kubernetes.io/name": "knoggin",
                "app.kubernetes.io/instance": "kn",
                "app.kubernetes.io/component": "user",
                "knoggin.dev/container-id": id.to_string(),
            },
            "annotations": {
                "cluster-autoscaler.kubernetes.io/safe-to-evict": "true",
                "sidecar.istio.io/inject": "false",
                "linkerd.io/inject": "disabled",
            },
        },
        "spec": {
            "restartPolicy": "Never",
            "terminationGracePeriodSeconds": 120,
            "serviceAccountName": "kn-user",
            "automountServiceAccountToken": false,
            "enableServiceLinks": false,
            "dnsPolicy": "None",
            "dnsConfig": {"nameservers": ["127.0.0.1"]},
            "securityContext": {
                "runAsNonRoot": true,
                "runAsUser": 65532,
                "runAsGroup": 65532,
                "seccompProfile": {"type": "RuntimeDefault"},
            },
            "containers": [{
                "name": "store",
                "image": image(),
                "imagePullPolicy": "IfNotPresent",
                "args": ["serve"],
                "env": [
                    {"name": "KNOGGIN_CONTAINER_ID", "value": id.to_string()},
                    {"name": "KNOGGIN_LAUNCH_SECRET", "valueFrom": {"secretKeyRef": {"name": name(id), "key": "launch_secret"}}},
                    {"name": "KNOGGIN_ROUTER_URL", "value": "https://10.0.0.5:8443"},
                    {"name": "KNOGGIN_ROUTER_CERT_SHA256", "value": CertPin::of(b"router cert").to_hex()},
                    {"name": "KNOGGIN_LOG__LEVEL", "value": "info"},
                ],
                "ports": [{"name": "link", "containerPort": 8443, "protocol": "TCP"}],
                "terminationMessagePolicy": "File",
                "resources": {
                    "requests": {"cpu": "100m", "memory": "1536Mi"},
                    "limits": {"cpu": "1000m", "memory": "1536Mi"},
                },
                "securityContext": {
                    "privileged": false,
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": {"drop": ["ALL"]},
                },
            }],
        },
    })
}

/// Launches `id` and returns the pod body the stub received.
async fn launched_pod(rig: &Rig, id: Uuid, launch: &str) -> Value {
    mount_launch(rig).await;
    let handle = rig.launcher.launch(&spec(id, launch)).await.unwrap();
    assert_eq!(handle, LaunchHandle(name(id)));
    rig.calls("POST", PODS).await[0].body_json().unwrap()
}

#[tokio::test]
async fn the_pod_is_exactly_the_fixed_shape() {
    let rig = Rig::new().await;
    let id = Uuid::now_v7();
    let body = launched_pod(&rig, id, &own("")).await;
    assert_eq!(body, golden(id));
    // The secret's value never goes into the pod.
    let hex = env(id).launch_secret.to_hex();
    assert!(!body.to_string().contains(hex.as_str()));
}

#[tokio::test]
async fn test_mode_adds_one_variable() {
    let rig = Rig::with(settings(), "", true).await;
    let id = Uuid::now_v7();
    let body = launched_pod(&rig, id, &own("")).await;
    let mut want = golden(id);
    want["spec"]["containers"][0]["env"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "KNOGGIN_TEST_MODE", "value": "1"}));
    assert_eq!(body, want);
}

#[tokio::test]
async fn placement_settings_and_the_runtime_class_reach_the_pod() {
    let rig = Rig::with(placed(), "gvisor", false).await;
    let id = Uuid::now_v7();
    let body = launched_pod(&rig, id, &own("gvisor")).await;
    let mut want = golden(id);
    let spec = want["spec"].as_object_mut().unwrap();
    spec.insert("runtimeClassName".into(), json!("gvisor"));
    spec.insert("priorityClassName".into(), json!("kn-users"));
    spec.insert("nodeSelector".into(), json!({"pool": "users", "zone": ""}));
    spec.insert(
        "tolerations".into(),
        json!([
            {"key": "dedicated", "operator": "Equal", "value": "users", "effect": "NoSchedule"},
            {"key": "gpu", "operator": "Exists", "effect": "NoExecute"},
        ]),
    );
    spec.insert("imagePullSecrets".into(), json!([{"name": "pull"}]));
    spec.insert("hostUsers".into(), json!(false));
    assert_eq!(body, want);
}

#[tokio::test]
async fn each_placement_setting_alone() {
    let cases: [(KubernetesSettings, &str, Value); 4] = [
        (
            KubernetesSettings {
                priority_class: Some("p".into()),
                ..settings()
            },
            "priorityClassName",
            json!("p"),
        ),
        (
            KubernetesSettings {
                node_selector: vec![NodeLabel {
                    key: "a".into(),
                    value: "b".into(),
                }],
                ..settings()
            },
            "nodeSelector",
            json!({"a": "b"}),
        ),
        (
            KubernetesSettings {
                image_pull_secrets: vec!["s".into()],
                ..settings()
            },
            "imagePullSecrets",
            json!([{"name": "s"}]),
        ),
        (
            KubernetesSettings {
                host_users: false,
                ..settings()
            },
            "hostUsers",
            json!(false),
        ),
    ];
    for (s, key, value) in cases {
        let rig = Rig::with(s, "", false).await;
        let id = Uuid::now_v7();
        let body = launched_pod(&rig, id, &own("")).await;
        let mut want = golden(id);
        want["spec"][key] = value;
        assert_eq!(body, want, "{key}");
    }
    // An empty priority class is no priority class.
    let rig = Rig::with(
        KubernetesSettings {
            priority_class: Some(String::new()),
            ..settings()
        },
        "",
        false,
    )
    .await;
    let id = Uuid::now_v7();
    assert_eq!(launched_pod(&rig, id, &own("")).await, golden(id));
}

/// The rules of Pod Security `restricted` (which includes `baseline`), each as a check of
/// the pod.
/// A named check of a pod.
type Rule = (&'static str, fn(&Value) -> bool);

fn restricted_rules() -> Vec<Rule> {
    fn containers(pod: &Value) -> Vec<&Value> {
        ["containers", "initContainers", "ephemeralContainers"]
            .iter()
            .filter_map(|k| pod["spec"][k].as_array())
            .flatten()
            .collect()
    }
    fn not_true(v: &Value) -> bool {
        v.is_null() || v == &json!(false)
    }
    let rules: [Rule; 14] = [
        ("host process", |p| {
            not_true(&p["spec"]["securityContext"]["windowsOptions"]["hostProcess"])
                && containers(p)
                    .iter()
                    .all(|c| not_true(&c["securityContext"]["windowsOptions"]["hostProcess"]))
        }),
        ("host namespaces", |p| {
            ["hostNetwork", "hostPID", "hostIPC"]
                .iter()
                .all(|k| not_true(&p["spec"][k]))
        }),
        ("privileged", |p| {
            containers(p)
                .iter()
                .all(|c| not_true(&c["securityContext"]["privileged"]))
        }),
        ("capabilities", |p| {
            containers(p).iter().all(|c| {
                let caps = &c["securityContext"]["capabilities"];
                caps["drop"]
                    .as_array()
                    .is_some_and(|d| d.contains(&json!("ALL")))
                    && caps["add"]
                        .as_array()
                        .is_none_or(|a| a.iter().all(|x| x == "NET_BIND_SERVICE"))
            })
        }),
        ("volumes", |p| {
            p["spec"]["volumes"].as_array().is_none_or(|v| v.is_empty())
        }),
        ("host ports", |p| {
            containers(p).iter().all(|c| {
                c["ports"]
                    .as_array()
                    .is_none_or(|ps| ps.iter().all(|x| x["hostPort"].as_u64().unwrap_or(0) == 0))
            })
        }),
        ("apparmor", |p| {
            p["spec"]["securityContext"]["appArmorProfile"].is_null()
                && containers(p)
                    .iter()
                    .all(|c| c["securityContext"]["appArmorProfile"].is_null())
        }),
        ("selinux", |p| {
            p["spec"]["securityContext"]["seLinuxOptions"].is_null()
                && containers(p)
                    .iter()
                    .all(|c| c["securityContext"]["seLinuxOptions"].is_null())
        }),
        ("proc mount", |p| {
            containers(p).iter().all(|c| {
                let m = &c["securityContext"]["procMount"];
                m.is_null() || m == "Default"
            })
        }),
        ("sysctls", |p| {
            p["spec"]["securityContext"]["sysctls"].is_null()
        }),
        ("privilege escalation", |p| {
            containers(p)
                .iter()
                .all(|c| c["securityContext"]["allowPrivilegeEscalation"] == json!(false))
        }),
        ("non-root", |p| {
            let pod = p["spec"]["securityContext"]["runAsNonRoot"] == json!(true);
            containers(p).iter().all(|c| {
                let own = &c["securityContext"]["runAsNonRoot"];
                own == &json!(true) || (own.is_null() && pod)
            })
        }),
        ("non-root user", |p| {
            p["spec"]["securityContext"]["runAsUser"] != json!(0)
                && containers(p)
                    .iter()
                    .all(|c| c["securityContext"]["runAsUser"] != json!(0))
        }),
        ("seccomp", |p| {
            let ok = |v: &Value| v == "RuntimeDefault" || v == "Localhost";
            let pod = ok(&p["spec"]["securityContext"]["seccompProfile"]["type"]);
            containers(p).iter().all(|c| {
                let own = &c["securityContext"]["seccompProfile"]["type"];
                ok(own) || (own.is_null() && pod)
            })
        }),
    ];
    rules.to_vec()
}

#[tokio::test]
async fn the_pod_meets_pod_security_restricted() {
    for (s, runtime) in [(settings(), ""), (placed(), "gvisor")] {
        let rig = Rig::with(s, runtime, true).await;
        let pod = launched_pod(&rig, Uuid::now_v7(), &own(runtime)).await;
        for (rule, check) in restricted_rules() {
            assert!(check(&pod), "{rule}");
        }
    }
    // The checks can fail: a pod that breaks each rule is caught.
    let mut bad = golden(Uuid::now_v7());
    bad["spec"]["hostNetwork"] = json!(true);
    bad["spec"]["volumes"] = json!([{"name": "h", "hostPath": {"path": "/"}}]);
    let c = &mut bad["spec"]["containers"][0];
    c["securityContext"] = json!({"privileged": true, "capabilities": {"add": ["SYS_ADMIN"]}, "runAsUser": 0, "procMount": "Unmasked", "seccompProfile": {"type": "Unconstrained"}});
    c["ports"] = json!([{"containerPort": 1, "hostPort": 1}]);
    bad["spec"]["securityContext"] = json!({"sysctls": [{"name": "x"}], "seLinuxOptions": {"type": "x"}, "appArmorProfile": {"type": "Unconfined"}, "windowsOptions": {"hostProcess": true}});
    for (rule, check) in restricted_rules() {
        assert!(!check(&bad), "{rule}");
    }
}

#[tokio::test]
async fn the_secret_comes_after_the_pod_and_is_owned_by_it() {
    let rig = Rig::new().await;
    let id = Uuid::now_v7();
    launched_pod(&rig, id, &own("")).await;
    let order: Vec<(String, String)> = rig
        .requests()
        .await
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_owned()))
        .collect();
    assert_eq!(
        order,
        [
            ("POST".to_owned(), PODS.to_owned()),
            ("POST".to_owned(), SECRETS.to_owned())
        ]
    );
    let secret: Value = rig.calls("POST", SECRETS).await[0].body_json().unwrap();
    let hex = env(id).launch_secret.to_hex();
    assert_eq!(
        secret,
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": name(id),
                "labels": golden(id)["metadata"]["labels"],
                "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": name(id), "uid": "pod-uid-1"}],
            },
            "type": "Opaque",
            "immutable": true,
            "stringData": {"launch_secret": hex.as_str()},
        })
    );
}

#[tokio::test]
async fn a_failed_secret_deletes_the_pod() {
    let rig = Rig::new().await;
    Mock::given(method("POST"))
        .and(path(PODS))
        .respond_with(created("pod-uid-1"))
        .mount(&rig.server)
        .await;
    Mock::given(method("POST"))
        .and(path(SECRETS))
        .respond_with(status(403, &format!("secrets is forbidden {MARKER}")))
        .mount(&rig.server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&rig.server)
        .await;
    let id = Uuid::now_v7();
    let e = rig.launcher.launch(&spec(id, &own(""))).await.unwrap_err();
    assert_eq!(
        e,
        LaunchError::Refused("the router may not create pods there")
    );
    let deletes = rig.calls("DELETE", &format!("{PODS}/{}", name(id))).await;
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].body_json::<Value>().unwrap(),
        json!({"gracePeriodSeconds": 120})
    );
    // A secret call with no answer: the pod is deleted too, and the launch is Unavailable.
    rig.server.reset().await;
    Mock::given(method("POST"))
        .and(path(PODS))
        .respond_with(created("pod-uid-2"))
        .mount(&rig.server)
        .await;
    Mock::given(method("POST"))
        .and(path(SECRETS))
        .respond_with(status(503, "down"))
        .mount(&rig.server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&rig.server)
        .await;
    let id = Uuid::now_v7();
    let e = rig.launcher.launch(&spec(id, &own(""))).await.unwrap_err();
    assert_eq!(e, LaunchError::Unavailable);
    assert_eq!(
        rig.calls("DELETE", &format!("{PODS}/{}", name(id)))
            .await
            .len(),
        1
    );
}

#[test]
fn the_launch_spec_is_canonical_and_checked() {
    let text = own("");
    assert_eq!(
        text,
        format!(
            "{{\"v\":1,\"image\":\"{REPO}@sha256:{DIGEST}\",\"memory_mib\":1536,\"cpu_request_millis\":100,\"cpu_limit_millis\":1000,\"runtime_class\":\"\"}}"
        )
    );
    let spec = LaunchSpec::parse(&text, REPO, "").unwrap();
    assert_eq!(spec.to_string(), text);
    assert_eq!(spec, LaunchSpec::new(&settings(), 1536, ""));
    assert!(LaunchSpec::parse(&own("gvisor"), REPO, "gvisor").is_some());
    let with = |f: &dyn Fn(&mut Value)| {
        let mut v: Value = serde_json::from_str(&text).unwrap();
        f(&mut v);
        v.to_string()
    };
    let refused = [
        (
            "another repository",
            with(&|v| v["image"] = json!(format!("ghcr.io/other/knoggin@sha256:{DIGEST}"))),
        ),
        (
            "a longer repository",
            with(&|v| v["image"] = json!(format!("{REPO}x@sha256:{DIGEST}"))),
        ),
        (
            "a tag",
            with(&|v| v["image"] = json!(format!("{REPO}:0.1.0"))),
        ),
        (
            "a short digest",
            with(&|v| v["image"] = json!(format!("{REPO}@sha256:{}", &DIGEST[1..]))),
        ),
        (
            "an upper-case digest",
            with(&|v| v["image"] = json!(format!("{REPO}@sha256:{}", DIGEST.to_uppercase()))),
        ),
        (
            "too little memory",
            with(&|v| v["memory_mib"] = json!(1023)),
        ),
        (
            "too much memory",
            with(&|v| v["memory_mib"] = json!(65_537)),
        ),
        (
            "too little CPU",
            with(&|v| v["cpu_request_millis"] = json!(9)),
        ),
        (
            "too much CPU",
            with(&|v| v["cpu_limit_millis"] = json!(16_001)),
        ),
        (
            "request above limit",
            with(&|v| v["cpu_request_millis"] = json!(1001)),
        ),
        (
            "another runtime class",
            with(&|v| v["runtime_class"] = json!("runc")),
        ),
        ("version 2", with(&|v| v["v"] = json!(2))),
        ("an unknown field", with(&|v| v["extra"] = json!(1))),
        ("not JSON", "knoggin-user:3".to_owned()),
        ("empty", String::new()),
    ];
    for (what, text) in &refused {
        assert_eq!(LaunchSpec::parse(text, REPO, ""), None, "{what}");
    }
    // The edges are allowed.
    for edge in [
        with(&|v| v["memory_mib"] = json!(1024)),
        with(&|v| v["memory_mib"] = json!(65_536)),
        with(&|v| {
            v["cpu_request_millis"] = json!(10);
            v["cpu_limit_millis"] = json!(16_000);
        }),
    ] {
        assert!(LaunchSpec::parse(&edge, REPO, "").is_some(), "{edge}");
    }
}

#[tokio::test]
async fn a_spec_that_is_not_this_launchers_starts_nothing() {
    let rig = Rig::new().await;
    for bad in [own("gvisor"), String::new(), format!("{REPO}:latest")] {
        let e = rig
            .launcher
            .launch(&spec(Uuid::now_v7(), &bad))
            .await
            .unwrap_err();
        assert_eq!(
            e,
            LaunchError::Refused("the launch spec is not this launcher's")
        );
    }
    assert!(rig.requests().await.is_empty());
}

#[tokio::test]
async fn launch_errors_map_without_the_apis_message() {
    let rig = Rig::new().await;
    let logs = Logs::capture();
    let refused = LaunchError::Refused;
    let cases = [
        (
            403,
            "exceeded quota: users, requested: pods=1",
            refused("the users namespace is full"),
        ),
        (
            403,
            "pods is forbidden",
            refused("the router may not create pods there"),
        ),
        (
            404,
            "namespaces \"users\" not found",
            refused("the users namespace does not exist"),
        ),
        (400, "bad request", refused("the cluster refused the pod")),
        (
            409,
            "already exists",
            refused("the cluster refused the pod"),
        ),
        (422, "invalid", refused("the cluster refused the pod")),
        (401, "Unauthorized", LaunchError::Unavailable),
        (429, "too many requests", LaunchError::Unavailable),
        (500, "internal error", LaunchError::Unavailable),
        (503, "unavailable", LaunchError::Unavailable),
    ];
    for (code, message, want) in cases {
        rig.server.reset().await;
        Mock::given(method("POST"))
            .and(path(PODS))
            .respond_with(status(code, &format!("{message} {MARKER}")))
            .mount(&rig.server)
            .await;
        let e = rig
            .launcher
            .launch(&spec(Uuid::now_v7(), &own("")))
            .await
            .unwrap_err();
        assert_eq!(e, want, "{code} {message}");
        assert!(!e.to_string().contains(MARKER));
        assert!(!format!("{e:?}").contains(MARKER));
        // The API's message goes to the log, as a warning of its own field.
        let warnings = logs.warnings();
        assert_eq!(warnings.len(), 1, "{code}: {warnings:?}");
        assert!(
            warnings[0].contains(&format!("api_message={message} {MARKER}")),
            "{code}: {warnings:?}"
        );
        // Nothing follows a refused pod.
        assert!(rig.calls("POST", SECRETS).await.is_empty());
    }
    // No answer at all.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let launcher = launcher_at(&format!("http://{closed}"), None, &rig.token);
    let e = launcher
        .launch(&spec(Uuid::now_v7(), &own("")))
        .await
        .unwrap_err();
    assert_eq!(e, LaunchError::Unavailable);
}

fn launcher_at(url: &str, ca_pem: Option<Vec<u8>>, token: &std::path::Path) -> KubernetesLauncher {
    KubernetesLauncher::new(
        ApiServer {
            url: url.into(),
            ca_pem,
            token_file: token.to_owned(),
        },
        settings(),
        1536,
        "",
        false,
        Arc::new(|| NOW),
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_call_that_gets_no_answer_ends_after_30_seconds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Accepts and never answers.
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let launcher = launcher_at(&format!("http://{addr}"), None, &token);
    let started = tokio::time::Instant::now();
    let e = launcher
        .describe(&[LaunchHandle(name(Uuid::now_v7()))])
        .await
        .unwrap_err();
    assert_eq!(e, LaunchError::Unavailable);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(30) && took < Duration::from_secs(31),
        "{took:?}"
    );
}

/// A pod as the API lists it.
fn pod(id: Uuid, status: Value) -> Value {
    json!({
        "metadata": {
            "name": name(id),
            "uid": "u",
            "creationTimestamp": "2026-11-30T10:00:00Z",
            "labels": {
                "app.kubernetes.io/name": "knoggin",
                "app.kubernetes.io/instance": "kn",
                "app.kubernetes.io/component": "user",
                "knoggin.dev/container-id": id.to_string(),
            },
        },
        "spec": {"nodeName": "node-a"},
        "status": status,
    })
}

fn running_status() -> Value {
    json!({
        "phase": "Running",
        "podIPs": [{"ip": "10.1.2.3"}],
        "conditions": [{"type": "Ready", "status": "True"}],
        "containerStatuses": [{"name": "store", "state": {"running": {"startedAt": "2026-11-30T11:00:00Z"}}}],
    })
}

fn ended_status(phase: &str, reason: Option<&str>, exit: i64, why: &str, finished: &str) -> Value {
    let mut s = json!({
        "phase": phase,
        "podIPs": [{"ip": "10.1.2.3"}],
        "containerStatuses": [{"name": "store", "state": {"terminated": {
            "exitCode": exit, "reason": why,
            "startedAt": "2026-11-30T11:00:00Z", "finishedAt": finished,
        }}}],
    });
    if let Some(r) = reason {
        s["reason"] = json!(r);
    }
    s
}

/// `describe` of one pod the stub answers with `body`.
async fn described(rig: &Rig, id: Uuid, body: Value) -> Vec<ContainerInfo> {
    rig.server.reset().await;
    Mock::given(method("GET"))
        .and(path(format!("{PODS}/{}", name(id))))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&rig.server)
        .await;
    rig.launcher
        .describe(&[LaunchHandle(name(id))])
        .await
        .unwrap()
}

#[tokio::test]
async fn pods_map_to_container_facts() {
    let rig = Rig::new().await;
    let id = Uuid::now_v7();
    let one = |infos: Vec<ContainerInfo>| {
        assert_eq!(infos.len(), 1);
        infos.into_iter().next().unwrap()
    };

    let i = one(described(&rig, id, pod(id, json!({"phase": "Pending"}))).await);
    assert_eq!(
        (i.state, i.address, i.ended),
        (RunState::Pending, None, None)
    );

    let i = one(described(&rig, id, pod(id, running_status())).await);
    assert_eq!(i.handle, LaunchHandle(name(id)));
    assert_eq!(i.container_id, Some(id));
    assert_eq!(i.state, RunState::Running);
    assert_eq!(i.address.unwrap().to_string(), "10.1.2.3:8443");
    assert_eq!(i.host.as_deref(), Some("node-a"));
    assert_eq!(
        i.started_at,
        Some(Timestamp::parse_rfc3339("2026-11-30T11:00:00Z").unwrap())
    );
    assert!(!i.draining);

    // Running, then not ready (its node was lost): unknown.
    let mut s = running_status();
    s["conditions"] = json!([{"type": "Ready", "status": "False"}]);
    assert!(described(&rig, id, pod(id, s.clone())).await.is_empty());
    // Being deleted while the container still runs: it is parking, and still ready (it has
    // no readiness probe).
    let mut p = pod(id, running_status());
    p["metadata"]["deletionTimestamp"] = json!("2026-11-30T11:59:00Z");
    let i = one(described(&rig, id, p).await);
    assert_eq!(
        (i.state, i.address.unwrap().to_string()),
        (RunState::Running, "10.1.2.3:8443".into())
    );
    // Being deleted and not ready: its node was lost while it parked, or the node's pods were
    // evicted after it was lost. Unknown too.
    let mut p = pod(id, s);
    p["metadata"]["deletionTimestamp"] = json!("2026-11-30T11:59:00Z");
    assert!(described(&rig, id, p).await.is_empty());
    // Phase Unknown: unknown.
    assert!(
        described(&rig, id, pod(id, json!({"phase": "Unknown"})))
            .await
            .is_empty()
    );

    let fin = "2026-11-30T11:30:00Z";
    let ended = [
        (
            ended_status("Failed", None, 137, "OOMKilled", fin),
            EndReason::Memory,
            Some(137),
        ),
        (
            ended_status("Failed", Some("Evicted"), 143, "Error", fin),
            EndReason::Stopped,
            Some(143),
        ),
        (
            json!({"phase": "Failed", "reason": "DeadlineExceeded"}),
            EndReason::Stopped,
            None,
        ),
        (
            ended_status("Failed", None, 1, "Error", fin),
            EndReason::Exited,
            Some(1),
        ),
        (
            ended_status("Succeeded", None, 0, "Completed", fin),
            EndReason::Exited,
            Some(0),
        ),
        // The container ended while the phase still says Running.
        (
            ended_status("Running", None, 2, "Error", fin),
            EndReason::Exited,
            Some(2),
        ),
    ];
    for (s, reason, code) in ended {
        let i = one(described(&rig, id, pod(id, s.clone())).await);
        assert_eq!(i.state, RunState::Ended, "{s}");
        let e = i.ended.unwrap();
        assert_eq!((e.reason, e.exit_code), (reason, code), "{s}");
    }
    // Ended while being deleted: stopped.
    let mut p = pod(id, ended_status("Succeeded", None, 0, "Completed", fin));
    p["metadata"]["deletionTimestamp"] = json!("2026-11-30T11:29:00Z");
    assert_eq!(
        one(described(&rig, id, p).await).ended.unwrap().reason,
        EndReason::Stopped
    );

    // Addresses: no IPv4 gives none; dual stack picks the IPv4 one.
    let mut s = running_status();
    s["podIPs"] = json!([{"ip": "fd00::1"}]);
    assert_eq!(
        one(described(&rig, id, pod(id, s.clone())).await).address,
        None
    );
    s["podIPs"] = json!([{"ip": "fd00::1"}, {"ip": "10.1.2.4"}]);
    assert_eq!(
        one(described(&rig, id, pod(id, s)).await)
            .address
            .unwrap()
            .to_string(),
        "10.1.2.4:8443"
    );

    // A pod about to be evicted is draining.
    let mut s = running_status();
    s["conditions"] = json!([{"type": "Ready", "status": "True"}, {"type": "DisruptionTarget", "status": "True"}]);
    assert!(one(described(&rig, id, pod(id, s)).await).draining);

    // A pod the API does not know is left out.
    rig.server.reset().await;
    Mock::given(method("GET"))
        .respond_with(status(404, "pods not found"))
        .mount(&rig.server)
        .await;
    assert!(
        rig.launcher
            .describe(&[LaunchHandle(name(id))])
            .await
            .unwrap()
            .is_empty()
    );
    // A handle that is not a pod name is never sent.
    rig.server.reset().await;
    assert!(
        rig.launcher
            .describe(&[LaunchHandle("../secrets/x".into())])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rig.requests().await.is_empty());
}

#[tokio::test]
async fn with_node_reads_a_cordoned_or_marked_node_is_draining() {
    let rig = Rig::with(
        KubernetesSettings {
            read_nodes: true,
            ..settings()
        },
        "",
        false,
    )
    .await;
    let nodes = [
        (
            "node-cordoned",
            json!({"spec": {"unschedulable": true}}),
            200_u16,
            true,
        ),
        (
            "node-ca",
            json!({"spec": {"taints": [{"key": "ToBeDeletedByClusterAutoscaler", "effect": "NoSchedule"}]}}),
            200,
            true,
        ),
        (
            "node-karpenter",
            json!({"spec": {"taints": [{"key": "karpenter.sh/disrupted", "effect": "NoSchedule"}]}}),
            200,
            true,
        ),
        (
            "node-other",
            json!({"spec": {"taints": [{"key": "dedicated", "effect": "NoSchedule"}]}}),
            200,
            false,
        ),
        (
            "node-refused",
            json!({"kind": "Status", "message": "forbidden"}),
            403,
            false,
        ),
    ];
    let logs = Logs::capture();
    for (node, body, code, draining) in nodes {
        let id = Uuid::now_v7();
        let mut p = pod(id, running_status());
        p["spec"]["nodeName"] = json!(node);
        rig.server.reset().await;
        Mock::given(method("GET"))
            .and(path(format!("{PODS}/{}", name(id))))
            .respond_with(ResponseTemplate::new(200).set_body_json(p))
            .mount(&rig.server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/nodes/{node}")))
            .respond_with(ResponseTemplate::new(code).set_body_json(body))
            .mount(&rig.server)
            .await;
        let handle = [LaunchHandle(name(id))];
        let infos = rig.launcher.describe(&handle).await.unwrap();
        assert_eq!(infos[0].draining, draining, "{node}");
        // A second look within 30 seconds reads the node from the cache.
        rig.advance(29_000);
        assert_eq!(
            rig.launcher.describe(&handle).await.unwrap()[0].draining,
            draining
        );
        let node_path = format!("/api/v1/nodes/{node}");
        assert_eq!(rig.calls("GET", &node_path).await.len(), 1, "{node}");
        // After 30 seconds it is read again.
        rig.advance(2_000);
        rig.launcher.describe(&handle).await.unwrap();
        assert_eq!(rig.calls("GET", &node_path).await.len(), 2, "{node}");
        // A refused read is logged once, not on every read.
        let warnings = logs.warnings();
        if code == 403 {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("the router may not read nodes"),
                "{warnings:?}"
            );
        } else {
            assert!(warnings.is_empty(), "{node}: {warnings:?}");
        }
    }
    // Nor again for another node.
    let id = Uuid::now_v7();
    let mut p = pod(id, running_status());
    p["spec"]["nodeName"] = json!("node-refused-too");
    rig.server.reset().await;
    Mock::given(method("GET"))
        .and(path(format!("{PODS}/{}", name(id))))
        .respond_with(ResponseTemplate::new(200).set_body_json(p))
        .mount(&rig.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/nodes/node-refused-too"))
        .respond_with(status(403, "forbidden"))
        .mount(&rig.server)
        .await;
    let infos = rig
        .launcher
        .describe(&[LaunchHandle(name(id))])
        .await
        .unwrap();
    assert!(!infos[0].draining);
    assert_eq!(
        rig.calls("GET", "/api/v1/nodes/node-refused-too")
            .await
            .len(),
        1
    );
    assert!(logs.warnings().is_empty());
}

#[tokio::test]
async fn without_node_reads_no_node_is_read() {
    let rig = Rig::new().await;
    let id = Uuid::now_v7();
    described(&rig, id, pod(id, running_status())).await;
    assert!(
        rig.requests()
            .await
            .iter()
            .all(|r| !r.url.path().starts_with("/api/v1/nodes"))
    );
}

fn list_body(items: Vec<Value>, next: Option<&str>) -> Value {
    let mut meta = json!({});
    if let Some(n) = next {
        meta["continue"] = json!(n);
    }
    json!({"kind": "PodList", "metadata": meta, "items": items})
}

#[tokio::test]
async fn describe_of_one_reads_one_and_of_several_lists_once() {
    let rig = Rig::new().await;
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    Mock::given(method("GET"))
        .and(path(PODS))
        .and(query_param("labelSelector", SELECTOR))
        .and(query_param("limit", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list_body(
            ids.iter().map(|i| pod(*i, running_status())).collect(),
            None,
        )))
        .mount(&rig.server)
        .await;
    let wanted = [LaunchHandle(name(ids[0])), LaunchHandle(name(ids[2]))];
    let infos = rig.launcher.describe(&wanted).await.unwrap();
    let mut got: Vec<_> = infos.iter().map(|i| i.handle.clone()).collect();
    got.sort();
    let mut want = wanted.to_vec();
    want.sort();
    assert_eq!(got, want);
    let requests = rig.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), PODS);

    let id = Uuid::now_v7();
    described(&rig, id, pod(id, running_status())).await;
    let requests = rig.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), format!("{PODS}/{}", name(id)));
}

#[tokio::test]
async fn stop_deletes_with_time_to_park() {
    let rig = Rig::new().await;
    let id = Uuid::now_v7();
    let at = format!("{PODS}/{}", name(id));
    Mock::given(method("DELETE"))
        .and(path(at.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&rig.server)
        .await;
    rig.launcher
        .stop(&LaunchHandle(name(id)), "idle")
        .await
        .unwrap();
    let deletes = rig.calls("DELETE", &at).await;
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].body_json::<Value>().unwrap(),
        json!({"gracePeriodSeconds": 120})
    );
    rig.server.reset().await;
    Mock::given(method("DELETE"))
        .respond_with(status(404, "not found"))
        .mount(&rig.server)
        .await;
    assert_eq!(
        rig.launcher.stop(&LaunchHandle(name(id)), "idle").await,
        Err(LaunchError::NotFound)
    );
    assert_eq!(
        rig.launcher
            .stop(&LaunchHandle("knoggin-user-x".into()), "idle")
            .await,
        Err(LaunchError::NotFound)
    );
}

/// The paths of every DELETE so far.
async fn deletes(rig: &Rig) -> Vec<String> {
    rig.requests()
        .await
        .into_iter()
        .filter(|r| r.method.as_str() == "DELETE")
        .map(|r| r.url.path().to_owned())
        .collect()
}

/// Waits until `n` requests match, for at most 5 seconds.
async fn wait_for(rig: &Rig, verb: &str, at: &str, n: usize) {
    for _ in 0..100 {
        if rig.calls(verb, at).await.len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{verb} {at} was not called {n} times");
}

#[tokio::test]
async fn ended_pods_are_tidied_ten_minutes_after_they_finish() {
    let rig = Rig::new().await;
    let (fresh, old, live, never) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    // 9 and 11 minutes before NOW; a pod that ended without starting counts from when it
    // was made (10:00).
    let items = [
        pod(
            fresh,
            ended_status("Failed", None, 1, "Error", "2026-11-30T11:51:00Z"),
        ),
        pod(
            old,
            ended_status("Failed", None, 137, "OOMKilled", "2026-11-30T11:49:00Z"),
        ),
        pod(live, running_status()),
        pod(never, json!({"phase": "Failed", "reason": "Evicted"})),
    ];
    // Two pages.
    Mock::given(method("GET"))
        .and(path(PODS))
        .and(query_param("labelSelector", SELECTOR))
        .and(query_param_is_missing("continue"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(list_body(items[..2].to_vec(), Some("page-2"))),
        )
        .mount(&rig.server)
        .await;
    Mock::given(method("GET"))
        .and(path(PODS))
        .and(query_param("labelSelector", SELECTOR))
        .and(query_param("continue", "page-2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(list_body(items[2..].to_vec(), None)),
        )
        .mount(&rig.server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&rig.server)
        .await;

    let listed = rig.launcher.list().await.unwrap();
    // `list` answers with what it saw, before any delete.
    assert_eq!(listed.len(), 4);
    assert_eq!(rig.calls("GET", PODS).await.len(), 2);
    let old_at = format!("{PODS}/{}", name(old));
    let never_at = format!("{PODS}/{}", name(never));
    wait_for(&rig, "DELETE", &old_at, 1).await;
    wait_for(&rig, "DELETE", &never_at, 1).await;
    let mut first = deletes(&rig).await;
    first.sort();
    let mut want = vec![old_at.clone(), never_at.clone()];
    want.sort();
    assert_eq!(first, want);

    // Within 30 seconds no other tidy-up runs.
    rig.advance(29_000);
    rig.launcher.list().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(deletes(&rig).await.len(), 2);

    // Later it runs again, and the pod that was fresh is now old enough.
    rig.advance(2 * 60_000);
    rig.launcher.list().await.unwrap();
    wait_for(&rig, "DELETE", &format!("{PODS}/{}", name(fresh)), 1).await;
    wait_for(&rig, "DELETE", &old_at, 2).await;
    assert!(
        rig.calls("DELETE", &format!("{PODS}/{}", name(live)))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn the_token_file_is_read_before_every_call() {
    let rig = Rig::new().await;
    Mock::given(method("GET"))
        .respond_with(status(404, "not found"))
        .mount(&rig.server)
        .await;
    let handle = [LaunchHandle(name(Uuid::now_v7()))];
    rig.launcher.describe(&handle).await.unwrap();
    std::fs::write(&rig.token, "token-two").unwrap();
    rig.launcher.describe(&handle).await.unwrap();
    let auth: Vec<String> = rig
        .requests()
        .await
        .iter()
        .map(|r| r.headers["authorization"].to_str().unwrap().to_owned())
        .collect();
    assert_eq!(auth, ["Bearer token-one", "Bearer token-two"]);
    // No token, or an empty one: no call is made.
    rig.server.reset().await;
    std::fs::write(&rig.token, "\n").unwrap();
    assert_eq!(
        rig.launcher.describe(&handle).await,
        Err(LaunchError::Unavailable)
    );
    std::fs::remove_file(&rig.token).unwrap();
    assert_eq!(
        rig.launcher.describe(&handle).await,
        Err(LaunchError::Unavailable)
    );
    assert!(rig.requests().await.is_empty());
}

/// A CA and an API server on loopback whose certificate it signed.
fn ca(name: &str) -> (rcgen::CertificateParams, rcgen::KeyPair, String) {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = rcgen::KeyPair::generate().unwrap();
    let pem = params.self_signed(&key).unwrap().pem();
    (params, key, pem)
}

async fn https_api(ca_params: &rcgen::CertificateParams, ca_key: &rcgen::KeyPair) -> SocketAddr {
    let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "api");
    let key = rcgen::KeyPair::generate().unwrap();
    let issuer = rcgen::Issuer::from_params(ca_params, ca_key);
    let cert = params.signed_by(&key, &issuer).unwrap();
    let identity = ServerIdentity::from_pem(&cert.pem(), &key.serialize_pem()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(|| async {
        (
            http::StatusCode::NOT_FOUND,
            axum::Json(json!({"kind": "Status", "code": 404})),
        )
    });
    tokio::spawn(serve_tls(
        listener,
        server_config(&identity).unwrap(),
        router,
        |_| Some(()),
        std::future::pending(),
    ));
    addr
}

#[tokio::test]
async fn only_the_given_authority_is_trusted() {
    let (params, key, pem) = ca("cluster ca");
    let (_, _, other) = ca("other ca");
    let addr = https_api(&params, &key).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let url = format!("https://{addr}");
    let handle = [LaunchHandle(name(Uuid::now_v7()))];
    // The cluster's own CA: the call goes through (the pod is not there).
    let trusted = launcher_at(&url, Some(pem.into_bytes()), &token);
    assert_eq!(trusted.describe(&handle).await, Ok(vec![]));
    // Another CA, or none: no call goes through.
    for ca_pem in [Some(other.into_bytes()), None] {
        let launcher = launcher_at(&url, ca_pem, &token);
        assert_eq!(
            launcher.describe(&handle).await,
            Err(LaunchError::Unavailable)
        );
    }
}

/// A cluster's change to a pod.
type Change = fn(&mut Value);

/// Mounts a dry-run answer that echoes the pod after `change`.
async fn echo(rig: &Rig, change: Change) {
    rig.server.reset().await;
    Mock::given(method("POST"))
        .and(path(PODS))
        .and(query_param("dryRun", "All"))
        .respond_with(move |r: &Request| {
            let mut pod: Value = r.body_json().unwrap();
            pod["metadata"]["uid"] = json!("dry-run-uid");
            change(&mut pod);
            ResponseTemplate::new(201).set_body_json(pod)
        })
        .mount(&rig.server)
        .await;
}

fn refused_text(e: Result<(), DryRunError>) -> String {
    match e {
        Err(DryRunError::Refused(text)) => text,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_trial_pod_passes_when_the_cluster_keeps_it() {
    let rig = Rig::with(placed(), "gvisor", false).await;
    let env = env(Uuid::now_v7());
    echo(&rig, |_| {}).await;
    rig.launcher.dry_run(&env).await.unwrap();
    let sent: Value = rig.calls("POST", PODS).await[0].body_json().unwrap();
    // A pod of its own ID, with the router's own spec, and no Secret.
    let id: Uuid = sent["metadata"]["labels"]["knoggin.dev/container-id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(id, env.container_id);
    assert_eq!(sent["metadata"]["name"], json!(name(id)));
    assert_eq!(
        sent["spec"]["containers"][0]["env"][0]["value"],
        json!(id.to_string())
    );
    assert_eq!(sent["spec"]["runtimeClassName"], json!("gvisor"));
    assert_eq!(rig.requests().await.len(), 1);
    // Added defaults, a rewritten CPU and a canonical memory text are fine.
    echo(&rig, |p| {
        let spec = &mut p["spec"];
        spec["tolerations"]
            .as_array_mut()
            .unwrap()
            .push(json!({"key": "node.kubernetes.io/not-ready", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 300}));
        spec["priority"] = json!(0);
        let c = &mut spec["containers"][0];
        c["resources"]["requests"]["cpu"] = json!("250m");
        c["resources"]["limits"]["cpu"] = json!("1");
        c["resources"]["limits"]["memory"] = json!("1536Mi");
        c["securityContext"]["seLinuxOptions"] = json!({"type": "added"});
        // The pod's own security values, repeated for the container, change nothing.
        c["securityContext"]["runAsUser"] = json!(65532);
        c["securityContext"]["runAsNonRoot"] = json!(true);
        c["securityContext"]["seccompProfile"] = json!({"type": "RuntimeDefault"});
        c["securityContext"]["capabilities"]["add"] = json!([]);
        c["terminationMessagePath"] = json!("/dev/termination-log");
    })
    .await;
    rig.launcher.dry_run(&env).await.unwrap();
}

#[tokio::test]
async fn memory_written_back_in_another_unit_is_the_same() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let launcher = KubernetesLauncher::new(
        ApiServer {
            url: server.uri(),
            ca_pem: None,
            token_file: token,
        },
        settings(),
        1024,
        "",
        false,
        Arc::new(|| NOW),
    )
    .unwrap();
    Mock::given(method("POST"))
        .respond_with(|r: &Request| {
            let mut pod: Value = r.body_json().unwrap();
            pod["spec"]["containers"][0]["resources"]["requests"]["memory"] = json!("1Gi");
            pod["spec"]["containers"][0]["resources"]["limits"]["memory"] = json!("1073741824");
            ResponseTemplate::new(201).set_body_json(pod)
        })
        .mount(&server)
        .await;
    launcher.dry_run(&env(Uuid::now_v7())).await.unwrap();
}

#[tokio::test]
async fn the_trial_pod_refuses_a_rewritten_pod() {
    let rig = Rig::new().await;
    let env = env(Uuid::now_v7());
    let cases: [(Change, &str); 16] = [
        (
            |p| {
                p["spec"]["containers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "istio-proxy", "image": "proxy"}));
            },
            "containers",
        ),
        (
            |p| p["spec"]["initContainers"] = json!([{"name": "init", "image": "x"}]),
            "initContainers",
        ),
        (
            |p| p["spec"]["volumes"] = json!([{"name": "v", "emptyDir": {}}]),
            "volumes",
        ),
        (
            |p| {
                p["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "DD_AGENT_HOST", "value": "x"}));
            },
            "env",
        ),
        (
            |p| p["spec"]["containers"][0]["env"][2]["value"] = json!("https://10.9.9.9:8443"),
            "env",
        ),
        (
            |p| p["spec"]["containers"][0]["envFrom"] = json!([{"secretRef": {"name": "x"}}]),
            "envFrom",
        ),
        (
            |p| p["spec"]["containers"][0]["image"] = json!("evil@sha256:00"),
            "image",
        ),
        (
            |p| p["spec"]["containers"][0]["resources"]["limits"]["memory"] = json!("2Gi"),
            "resources.limits.memory",
        ),
        (
            |p| {
                p["spec"]["containers"][0]["securityContext"]
                    .as_object_mut()
                    .unwrap()
                    .remove("readOnlyRootFilesystem");
            },
            "containers[0].securityContext.readOnlyRootFilesystem",
        ),
        (
            |p| p["spec"]["securityContext"]["seccompProfile"]["type"] = json!("Unconfined"),
            "securityContext.seccompProfile.type",
        ),
        // A container's own value overrides the pod's.
        (
            |p| p["spec"]["containers"][0]["securityContext"]["runAsUser"] = json!(0),
            "containers[0].securityContext.runAsUser",
        ),
        (
            |p| p["spec"]["containers"][0]["securityContext"]["runAsGroup"] = json!(0),
            "containers[0].securityContext.runAsGroup",
        ),
        (
            |p| p["spec"]["containers"][0]["securityContext"]["runAsNonRoot"] = json!(false),
            "containers[0].securityContext.runAsNonRoot",
        ),
        (
            |p| {
                p["spec"]["containers"][0]["securityContext"]["seccompProfile"] =
                    json!({"type": "Unconfined"});
            },
            "containers[0].securityContext.seccompProfile.type",
        ),
        (
            |p| {
                p["spec"]["containers"][0]["securityContext"]["capabilities"]["add"] =
                    json!(["SYS_ADMIN"]);
            },
            "containers[0].securityContext.capabilities.add",
        ),
        (
            |p| p["spec"]["dnsPolicy"] = json!("ClusterFirst"),
            "dnsPolicy",
        ),
    ];
    for (change, field) in cases {
        echo(&rig, change).await;
        assert_eq!(
            refused_text(rig.launcher.dry_run(&env).await),
            format!(
                "the cluster changed the trial user pod in namespace users ({field}). Something \
                 rewrites pods there, for example a sidecar injector. Exclude that namespace \
                 from it."
            )
        );
    }
    echo(&rig, |p| p["spec"]["runtimeClassName"] = json!("runc")).await;
    assert!(refused_text(rig.launcher.dry_run(&env).await).contains("(runtimeClassName)"));
    echo(&rig, |p| {
        p["spec"]["automountServiceAccountToken"] = json!(true)
    })
    .await;
    assert!(
        refused_text(rig.launcher.dry_run(&env).await).contains("(automountServiceAccountToken)")
    );
}

/// The trial pod against a cluster that refuses it with `code` and `message`.
async fn refuse(
    rig: &Rig,
    env: &ContainerEnv,
    code: u16,
    message: &str,
) -> Result<(), DryRunError> {
    rig.server.reset().await;
    Mock::given(method("POST"))
        .and(query_param("dryRun", "All"))
        .respond_with(status(code, message))
        .mount(&rig.server)
        .await;
    rig.launcher.dry_run(env).await
}

#[tokio::test]
async fn the_trial_pod_reports_the_clusters_refusal() {
    let rig = Rig::with(settings(), "gvisor", false).await;
    let env = env(Uuid::now_v7());
    let text = refused_text(
        refuse(
            &rig,
            &env,
            403,
            "pods \"x\" is forbidden: violates PodSecurity \"restricted:latest\"",
        )
        .await,
    );
    assert_eq!(
        text,
        "the cluster refused a trial user pod in namespace users: pods \"x\" is forbidden: \
         violates PodSecurity \"restricted:latest\""
    );
    let text = refused_text(
        refuse(
            &rig,
            &env,
            403,
            "pods \"x\" is forbidden: pod rejected: RuntimeClass \"gvisor\" not found",
        )
        .await,
    );
    assert_eq!(
        text,
        "the cluster refused a trial user pod in namespace users: pods \"x\" is forbidden: pod \
         rejected: RuntimeClass \"gvisor\" not found\ncontainers.runtime = \"gvisor\" names a \
         RuntimeClass this cluster does not have. Install it, or remove the setting to use the \
         cluster's default runtime."
    );
    assert!(
        refused_text(refuse(&rig, &env, 404, "namespaces \"users\" not found").await)
            .ends_with("namespaces \"users\" not found")
    );
    assert!(
        refused_text(refuse(&rig, &env, 422, "admission policy denied the request").await)
            .contains("admission policy denied the request")
    );
    // A full namespace only warns.
    let logs = Logs::capture();
    refuse(
        &rig,
        &env,
        403,
        "exceeded quota: users-quota, requested: pods=1, used: pods=40",
    )
    .await
    .unwrap();
    let warnings = logs.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .contains("the users namespace is full; the trial user pod could not be checked")
            && warnings[0].contains("namespace=users"),
        "{warnings:?}"
    );
    // No answer, or not yet: worth another try.
    for code in [401, 429, 500, 503] {
        assert_eq!(
            refuse(&rig, &env, code, "x").await,
            Err(DryRunError::Unavailable),
            "{code}"
        );
    }
}

#[test]
fn settings_refusals_say_what_is_wrong() {
    let ok = settings();
    assert_eq!(ok.validate(), Ok(()));
    let cases = [
        (
            KubernetesSettings {
                namespace: String::new(),
                ..settings()
            },
            "launcher.kubernetes.namespace must be set",
        ),
        (
            KubernetesSettings {
                image: format!("{REPO}:0.1.0"),
                ..settings()
            },
            "launcher.kubernetes.image must be <repository>@sha256:<64 hex digits>",
        ),
        (
            KubernetesSettings {
                image: format!("@sha256:{DIGEST}"),
                ..settings()
            },
            "launcher.kubernetes.image must be <repository>@sha256:<64 hex digits>",
        ),
        (
            KubernetesSettings {
                cpu_request_millis: 500,
                cpu_limit_millis: 400,
                ..settings()
            },
            "launcher.kubernetes.cpu_limit_millis must be at least cpu_request_millis",
        ),
        (
            KubernetesSettings {
                cpu_request_millis: 9,
                ..settings()
            },
            "launcher.kubernetes.cpu_request_millis must be between 10 and 16000",
        ),
        (
            KubernetesSettings {
                cpu_limit_millis: 16_001,
                ..settings()
            },
            "launcher.kubernetes.cpu_limit_millis must be between 10 and 16000",
        ),
    ];
    for (s, text) in cases {
        assert_eq!(s.validate(), Err(text.to_owned()));
    }
    assert_eq!(
        "a=b".parse::<NodeLabel>(),
        Ok(NodeLabel {
            key: "a".into(),
            value: "b".into()
        })
    );
    for bad in ["a", "=b", "a=b=c", ""] {
        assert_eq!(
            bad.parse::<NodeLabel>(),
            Err(format!(
                "launcher.kubernetes.node_selector: {bad:?} is not key=value"
            ))
        );
    }
    assert_eq!(
        "k=v:NoExecute".parse::<Toleration>(),
        Ok(Toleration {
            key: "k".into(),
            value: Some("v".into()),
            effect: "NoExecute".into()
        })
    );
    assert_eq!(
        "example.com/k:PreferNoSchedule".parse::<Toleration>(),
        Ok(Toleration {
            key: "example.com/k".into(),
            value: None,
            effect: "PreferNoSchedule".into()
        })
    );
    assert_eq!(
        "k=:NoSchedule".parse::<Toleration>().unwrap().value,
        Some(String::new())
    );
    for bad in [
        "k",
        "k:Never",
        "k=v",
        ":NoSchedule",
        "=v:NoSchedule",
        "k=v=w:NoSchedule",
        "a:b:NoSchedule",
    ] {
        assert_eq!(
            bad.parse::<Toleration>(),
            Err(format!(
                "launcher.kubernetes.tolerations: {bad:?} is not key=value:Effect or key:Effect"
            ))
        );
    }
    // The settings read from TOML, with their defaults.
    let s: KubernetesSettings = toml::from_str(&format!(
        "namespace = \"users\"\nimage = \"{}\"\nnode_selector = [\"pool=users\"]\ntolerations = [\"gpu:NoSchedule\"]\n",
        image()
    ))
    .unwrap();
    assert_eq!(
        s,
        KubernetesSettings {
            instance: "knoggin".into(),
            service_account: "knoggin-user".into(),
            node_selector: vec!["pool=users".parse().unwrap()],
            tolerations: vec!["gpu:NoSchedule".parse().unwrap()],
            ..settings()
        }
    );
    assert!(
        toml::from_str::<KubernetesSettings>(
            "namespace = \"u\"\nimage = \"i\"\ntolerations = [\"x\"]\n"
        )
        .is_err()
    );
}

#[test]
fn the_launcher_refuses_settings_it_cannot_start_with() {
    let api = || ApiServer {
        url: "http://127.0.0.1:1".into(),
        ca_pem: None,
        token_file: "/nonexistent".into(),
    };
    let make = |s: KubernetesSettings, memory: u64, runtime: &str| {
        KubernetesLauncher::new(api(), s, memory, runtime, false, Arc::new(|| NOW)).map(drop)
    };
    assert_eq!(make(settings(), 1536, ""), Ok(()));
    let too_little = "containers.memory_mib must be between 1024 and 65536 on Kubernetes: a \
                      user pod's limit holds the model's 928 MiB too, and 1024 MiB is the \
                      least that leaves its memories a working budget";
    for memory in [512, 927, 928, 1000, 1023] {
        assert_eq!(
            make(settings(), memory, ""),
            Err(too_little.to_owned()),
            "{memory}"
        );
    }
    assert_eq!(make(settings(), 1024, ""), Ok(()));
    // The least a pod may have still leaves its stores some memory.
    assert!(
        knoggin_server::settings::store_budget(
            knoggin_server::launcher::kubernetes::MEMORY_MIB.start() * 1024 * 1024
        ) > 0
    );
    assert!(
        make(settings(), 1536, "Not_A_Label")
            .unwrap_err()
            .starts_with("containers.runtime: \"Not_A_Label\" is not a RuntimeClass name")
    );
    assert_eq!(
        make(
            KubernetesSettings {
                namespace: String::new(),
                ..settings()
            },
            1536,
            ""
        ),
        Err("launcher.kubernetes.namespace must be set".to_owned())
    );
    let bad_ca = KubernetesLauncher::new(
        ApiServer {
            ca_pem: Some(b"not a certificate".to_vec()),
            ..api()
        },
        settings(),
        1536,
        "",
        false,
        Arc::new(|| NOW),
    );
    assert!(bad_ca.is_err());
}
