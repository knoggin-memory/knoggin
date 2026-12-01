// SPDX-License-Identifier: AGPL-3.0-only
//! The Kubernetes suite's harness: a local kind cluster that `scripts/kind-up.sh` made, the
//! Knoggin chart from a checkout of `charts/knoggin`, and the image the script pushed to the
//! cluster's local registry. It needs three variables (the suite returns early without
//! them):
//!
//! - `KNOGGIN_KIND_KUBECONFIG`: the kubeconfig file the script wrote. Its only context must
//!   be `kind-knoggin-test` (or `kind-knoggin-test-<suffix>`) and its server a loopback
//!   address, or the harness refuses to run. Every `kubectl` and `helm` call names that file
//!   and that context; `.cargo/config.toml` points `KUBECONFIG` at `/dev/null`.
//! - `KNOGGIN_KIND_IMAGE`: `localhost:<port>/knoggin@sha256:<digest>`.
//! - `KNOGGIN_CHART_DIR`: the chart.
//!
//! A [`Release`] puts the stand-ins in the namespace `knoggin-deps` (Postgres, the S3
//! stand-in and the test issuer, `kind-deps.yaml`), makes the chart's two Secrets, installs
//! the chart in one of its two modes, and forwards a fixed loopback port to a ready router
//! (`server.public_url` names it) and another to the test issuer. A [`Stack`] built with
//! [`Stack::forwarded`] then signs people in and sends their requests.
//!
//! Included by `stack_kubernetes.rs` next to `support/stack.rs`.

use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::stack::{self, ROOT, Stack, free_port, pinned_image, tail, text};

pub const KUBECONFIG_VAR: &str = "KNOGGIN_KIND_KUBECONFIG";
pub const IMAGE_VAR: &str = "KNOGGIN_KIND_IMAGE";
pub const CHART_VAR: &str = "KNOGGIN_CHART_DIR";
/// The context `scripts/kind-up.sh` makes.
pub const CONTEXT: &str = "kind-knoggin-test";
/// The release name, so the chart's objects are `knoggin-router` and the like.
pub const RELEASE: &str = "knoggin";
/// The stand-ins' namespace.
pub const DEPS: &str = "knoggin-deps";
/// The labels of the routers' pods.
pub const ROUTERS: &str = "app.kubernetes.io/name=knoggin,app.kubernetes.io/instance=knoggin,app.kubernetes.io/component=router";
/// The labels of user pods and their launch Secrets.
pub const USERS: &str = "app.kubernetes.io/name=knoggin,app.kubernetes.io/instance=knoggin,app.kubernetes.io/component=user";

/// The two ways to install the chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A cluster admin installs; user pods run in a namespace of their own.
    Cluster,
    /// Someone with the `admin` role in one namespace installs; user pods run there.
    Namespace,
}

impl Mode {
    pub fn value(self) -> &'static str {
        match self {
            Mode::Cluster => "cluster",
            Mode::Namespace => "namespace",
        }
    }
}

/// The checked cluster.
#[derive(Debug, Clone)]
pub struct Kind {
    pub kubeconfig: PathBuf,
    pub context: String,
    /// The node's Docker container.
    pub node: String,
    /// `<repository>@sha256:<digest>`.
    pub image: String,
    pub chart: PathBuf,
}

impl Kind {
    /// The cluster named by the variables, or `None` (with the reason printed) when one is
    /// not set. Panics when the kubeconfig could reach anything but a local kind cluster.
    pub fn from_env() -> Option<Kind> {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let (Some(kubeconfig), Some(image), Some(chart)) =
            (get(KUBECONFIG_VAR), get(IMAGE_VAR), get(CHART_VAR))
        else {
            eprintln!(
                "skipped: the Kubernetes suite needs {KUBECONFIG_VAR} and {IMAGE_VAR} (printed by \
                 scripts/kind-up.sh) and {CHART_VAR} (a checkout of charts/knoggin)"
            );
            return None;
        };
        assert!(
            image.contains("@sha256:"),
            "{IMAGE_VAR} must be <repository>@sha256:<digest>, not {image}"
        );
        let kubeconfig = PathBuf::from(kubeconfig);
        let context = checked_context(&kubeconfig);
        let node = format!(
            "{}-control-plane",
            context.strip_prefix("kind-").unwrap_or(&context)
        );
        Some(Kind {
            kubeconfig,
            context,
            node,
            image,
            chart: PathBuf::from(chart),
        })
    }

    /// `kubectl` as the cluster admin.
    pub fn kubectl(&self, args: &[&str]) -> Output {
        self.kubectl_with(&self.kubeconfig, args, None)
    }

    /// The same, which must succeed: its standard output.
    pub fn kubectl_ok(&self, args: &[&str]) -> String {
        ok(&self.kubectl(args), "kubectl", args)
    }

    /// `kubectl` with another kubeconfig of the same cluster, and standard input.
    pub fn kubectl_with(&self, config: &Path, args: &[&str], input: Option<&str>) -> Output {
        let mut c = Command::new("kubectl");
        c.arg("--kubeconfig")
            .arg(config)
            .args(["--context", &self.context])
            .args(args);
        run(c, input)
    }

    /// Applies or creates (`verb`) the objects of `manifest` as the cluster admin.
    pub fn feed(&self, verb: &str, manifest: &str) {
        let out = self.kubectl_with(&self.kubeconfig, &[verb, "-f", "-"], Some(manifest));
        assert!(out.status.success(), "kubectl {verb}: {}", text(&out));
    }

    /// The JSON of `kubectl get <args> -o json`, or `None` when it is not found.
    pub fn get(&self, args: &[&str]) -> Option<Value> {
        let mut all = vec!["get"];
        all.extend(args);
        all.extend(["-o", "json"]);
        let out = self.kubectl(&all);
        if !out.status.success() {
            let err = text(&out);
            assert!(err.contains("NotFound"), "kubectl {}: {err}", all.join(" "));
            return None;
        }
        Some(serde_json::from_slice(&out.stdout).unwrap())
    }

    /// The items of a list `kubectl get <args>`.
    pub fn items(&self, args: &[&str]) -> Vec<Value> {
        self.get(args)
            .and_then(|v| v["items"].as_array().cloned())
            .unwrap_or_default()
    }

    /// `kubectl <args>` as the cluster admin, started and left running (`logs -f`), with
    /// its standard output piped.
    pub fn spawn(&self, args: &[&str]) -> Child {
        let mut c = Command::new("kubectl");
        c.arg("--kubeconfig")
            .arg(&self.kubeconfig)
            .args(["--context", &self.context])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        c.spawn().expect("kubectl starts")
    }

    /// `helm` with `config` (the admin's or the namespace admin's kubeconfig).
    pub fn helm(&self, config: &Path, args: &[&str]) -> Output {
        let mut c = Command::new("helm");
        c.arg("--kubeconfig")
            .arg(config)
            .args(["--kube-context", &self.context])
            .args(args);
        run(c, None)
    }

    /// `docker exec` on the cluster's node.
    pub fn on_node(&self, args: &[&str]) -> String {
        let mut all = vec!["exec", self.node.as_str()];
        all.extend(args);
        stack::docker_ok(&all)
    }

    /// Deletes what an earlier run may have left: the chart's cluster-wide objects and
    /// `namespaces`, waiting until they are gone.
    pub fn clean(&self, namespaces: &[&str]) {
        let _ = self.kubectl(&[
            "delete",
            "validatingadmissionpolicy,validatingadmissionpolicybinding,clusterrole,clusterrolebinding,runtimeclass",
            "-l",
            "app.kubernetes.io/instance=knoggin",
            "--ignore-not-found",
        ]);
        let mut args = vec![
            "delete",
            "namespace",
            "--ignore-not-found",
            "--timeout=300s",
        ];
        args.extend(namespaces);
        let out = self.kubectl(&args);
        assert!(out.status.success(), "{}", text(&out));
    }
}

/// Runs `c`, feeding `input` to its standard input.
fn run(mut c: Command, input: Option<&str>) -> Output {
    c.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn().expect("the command starts");
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

fn ok(out: &Output, program: &str, args: &[&str]) -> String {
    assert!(
        out.status.success(),
        "{program} {}: {}",
        args.join(" "),
        text(out)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The only context of `kubeconfig`, after checking that it names the kind cluster and
/// that every server in the file is a loopback address.
fn checked_context(kubeconfig: &Path) -> String {
    let out = Command::new("kubectl")
        .args(["config", "view", "--raw", "-o", "json", "--kubeconfig"])
        .arg(kubeconfig)
        .stdin(Stdio::null())
        .output()
        .expect("kubectl runs");
    assert!(out.status.success(), "{}", text(&out));
    let view: Value = serde_json::from_slice(&out.stdout).unwrap();
    let contexts = view["contexts"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        contexts.len(),
        1,
        "{KUBECONFIG_VAR} must hold exactly one context, {CONTEXT}"
    );
    let name = contexts[0]["name"].as_str().unwrap_or_default().to_owned();
    assert!(
        name == CONTEXT || name.starts_with(&format!("{CONTEXT}-")),
        "refusing to run: the context of {KUBECONFIG_VAR} is {name}, not {CONTEXT}"
    );
    let clusters = view["clusters"].as_array().cloned().unwrap_or_default();
    assert!(!clusters.is_empty());
    for c in clusters {
        let server = c["cluster"]["server"].as_str().unwrap_or_default();
        assert!(
            loopback(server),
            "refusing to run: the cluster server {server} is not a loopback address"
        );
    }
    name
}

/// True for `https://127.x.x.x:<port>`, `https://localhost:<port>` and `https://[::1]:<port>`.
fn loopback(server: &str) -> bool {
    let Some(rest) = server.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A port-forward from a fixed loopback port to one ready pod that matches a selector. When
/// the process ends, or the pod starts to terminate, it forwards again to a ready pod.
pub struct Forward {
    stop: Arc<AtomicBool>,
    /// The pod it forwards to now.
    pub target: Arc<Mutex<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Forward {
    pub fn start(kind: &Kind, ns: &str, selector: &str, local: u16, remote: u16) -> Forward {
        let stop = Arc::new(AtomicBool::new(false));
        let target = Arc::new(Mutex::new(String::new()));
        let (kind, ns, selector) = (kind.clone(), ns.to_owned(), selector.to_owned());
        let thread = {
            let (stop, target) = (stop.clone(), target.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let Some(pod) = ready_pods(&kind, &ns, &selector).into_iter().next() else {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    };
                    *target.lock().unwrap() = pod.clone();
                    let mut child = forward(&kind, &ns, &pod, local, remote);
                    let mut checked = Instant::now();
                    loop {
                        if stop.load(Ordering::SeqCst) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                        if child.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        if checked.elapsed() > Duration::from_secs(2) {
                            checked = Instant::now();
                            let gone = kind
                                .get(&["pod", "-n", &ns, &pod])
                                .is_none_or(|p| !p["metadata"]["deletionTimestamp"].is_null());
                            if gone {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
        };
        Forward {
            stop,
            target,
            thread: Some(thread),
        }
    }

    pub fn target(&self) -> String {
        self.target.lock().unwrap().clone()
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn forward(kind: &Kind, ns: &str, pod: &str, local: u16, remote: u16) -> Child {
    let mut c = Command::new("kubectl");
    c.arg("--kubeconfig")
        .arg(&kind.kubeconfig)
        .args(["--context", &kind.context, "port-forward", "-n", ns])
        .args(["--address", "127.0.0.1"])
        .arg(format!("pod/{pod}"))
        .arg(format!("{local}:{remote}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c.spawn().expect("kubectl port-forward starts")
}

/// The names of the ready pods of `selector` that are not terminating, by name.
pub fn ready_pods(kind: &Kind, ns: &str, selector: &str) -> Vec<String> {
    let mut names: Vec<String> = kind
        .items(&["pods", "-n", ns, "-l", selector])
        .iter()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null() && ready(p))
        .filter_map(|p| p["metadata"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// The pod's `Ready` condition is true.
pub fn ready(pod: &Value) -> bool {
    pod["status"]["conditions"].as_array().is_some_and(|cs| {
        cs.iter()
            .any(|c| c["type"] == "Ready" && c["status"] == "True")
    })
}

/// The chart installed in one mode, with its stand-ins and port-forwards.
pub struct Release {
    pub kind: Kind,
    pub mode: Mode,
    /// The release namespace.
    pub ns: String,
    /// Where user pods run.
    pub users: String,
    /// The kubeconfig `helm` uses: the admin's in cluster mode, the namespace admin's in
    /// namespace mode.
    pub installer: PathBuf,
    pub port: u16,
    pub issuer: String,
    pub s: Stack,
    pub values: Value,
    pub router: Forward,
    _issuer: Forward,
    dir: tempfile::TempDir,
}

impl Release {
    /// Stand-ins, Secrets and the chart installed and waited for, with both port-forwards.
    pub async fn up(kind: &Kind, mode: Mode) -> Release {
        let ns = match mode {
            Mode::Cluster => "knoggin-c",
            Mode::Namespace => "knoggin-n",
        };
        let users = match mode {
            Mode::Cluster => format!("{ns}-users"),
            Mode::Namespace => ns.to_owned(),
        };
        kind.clean(&[ns, &users, DEPS]);
        let dir = tempfile::tempdir().unwrap();
        let issuer = format!("http://test-issuer.{DEPS}.svc:9000");
        secrets_and_deps(kind, dir.path(), ns, &issuer);
        if mode == Mode::Namespace {
            kind.kubectl_ok(&[
                "label",
                "namespace",
                ns,
                "pod-security.kubernetes.io/enforce=restricted",
                "pod-security.kubernetes.io/audit=restricted",
                "pod-security.kubernetes.io/warn=restricted",
            ]);
        }
        let installer = match mode {
            Mode::Cluster => kind.kubeconfig.clone(),
            Mode::Namespace => namespace_admin(kind, ns, dir.path()),
        };
        let port = free_port();
        let mut issuer_port = free_port();
        while issuer_port == port {
            issuer_port = free_port();
        }
        let base = format!("http://127.0.0.1:{port}");
        let (repository, digest) = kind.image.split_once('@').unwrap();
        let values = json!({
            "installMode": mode.value(),
            "image": { "repository": repository, "digest": digest },
            "server": { "publicUrl": base },
            "auth": {
                "issuer": issuer,
                "providerName": "Test issuer",
                "webClientId": "knoggin-web",
                "adminEmails": ["admin@test.example"],
                "allowedEmailDomains": ["test.example"],
            },
            "storage": {
                "bucket": "knoggin",
                "region": "us-east-1",
                "endpointUrl": format!("http://object-store.{DEPS}.svc:8333"),
                "forcePathStyle": true,
                // The stand-in cannot give the routers a key that writes but cannot delete.
                "routerMayDelete": true,
            },
            "secrets": { "existingSecret": "knoggin", "existingLifecycleSecret": "knoggin-lifecycle" },
            "containers": { "memoryMib": 1024, "poolTarget": 1, "max": 3, "idleSeconds": 5 },
            "router": {
                "replicas": 2,
                "resources": { "requests": { "cpu": "100m", "memory": "256Mi" }, "limits": { "memory": "1Gi" } },
                "extraEnv": [{ "name": "KNOGGIN_TEST_MODE", "value": "1" }],
            },
            "metrics": {
                "enabled": true,
                "from": [{
                    "namespaceSelector": { "matchLabels": { "kubernetes.io/metadata.name": ns } },
                    "podSelector": { "matchLabels": { "app.kubernetes.io/component": "metrics-scraper" } },
                }],
            },
        });
        let router = Forward::start(kind, ns, ROUTERS, port, 8080);
        let issuer_forward = Forward::start(kind, DEPS, "app=test-issuer", issuer_port, 9000);
        let release = Release {
            kind: kind.clone(),
            mode,
            ns: ns.to_owned(),
            users,
            installer,
            port,
            s: Stack::forwarded(&base, &issuer, issuer_port),
            issuer,
            values,
            router,
            _issuer: issuer_forward,
            dir,
        };
        release.install();
        release.wait_ready().await;
        release
    }

    /// `helm` with the installer's kubeconfig, in the release namespace.
    pub fn helm(&self, args: &[&str]) -> Output {
        let mut all = args.to_vec();
        all.extend(["-n", &self.ns]);
        self.kind.helm(&self.installer, &all)
    }

    pub fn helm_ok(&self, args: &[&str]) -> String {
        ok(&self.helm(args), "helm", args)
    }

    /// Merges `changes` into the values of every later install and upgrade.
    pub fn keep(&mut self, changes: &Value) {
        merge(&mut self.values, changes);
    }

    /// The values with `changes` merged in, written to a file.
    pub fn values_file(&self, changes: &Value) -> PathBuf {
        let mut values = self.values.clone();
        merge(&mut values, changes);
        let path = self
            .dir
            .path()
            .join(format!("values-{}.json", stack::random_hex(4)));
        std::fs::write(&path, values.to_string()).unwrap();
        path
    }

    /// `helm install`, waiting for every object.
    pub fn install(&self) {
        self.install_with(&[]);
    }

    /// `helm install` with `extra` arguments, waiting for every object.
    pub fn install_with(&self, extra: &[&str]) {
        let values = self.values_file(&json!({}));
        let chart = self.kind.chart.to_str().unwrap().to_owned();
        let mut args = vec![
            "install",
            RELEASE,
            &chart,
            "-f",
            values.to_str().unwrap(),
            "--wait",
            "--timeout",
            "10m",
        ];
        args.extend(extra);
        self.helm_ok(&args);
    }

    /// `helm upgrade` with `changes`; `wait` waits for every object.
    pub fn upgrade(&self, changes: &Value, wait: bool) -> Output {
        let values = self.values_file(changes);
        let chart = self.kind.chart.to_str().unwrap();
        let mut args = vec!["upgrade", RELEASE, chart, "-f", values.to_str().unwrap()];
        if wait {
            args.extend(["--wait", "--timeout", "10m"]);
        }
        self.helm(&args)
    }

    /// Waits until `/readyz` answers through the forward.
    pub async fn wait_ready(&self) {
        let http = reqwest::Client::new();
        let url = format!("{}/readyz", self.s.base);
        let ok = stack::eventually(Duration::from_secs(180), || async {
            http.get(&url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| r.status() == 200)
        })
        .await;
        assert!(ok, "no router answered /readyz:\n{}", self.router_logs());
    }

    /// Every user pod of the release.
    pub fn user_pods(&self) -> Vec<Value> {
        self.kind.items(&["pods", "-n", &self.users, "-l", USERS])
    }

    /// The router pods.
    pub fn router_pods(&self) -> Vec<Value> {
        self.kind.items(&["pods", "-n", &self.ns, "-l", ROUTERS])
    }

    /// One pod, or `None`.
    pub fn pod(&self, ns: &str, name: &str) -> Option<Value> {
        self.kind.get(&["pod", "-n", ns, name])
    }

    /// A pod's log; `previous` reads the container's last run.
    pub fn logs(&self, ns: &str, pod: &str, container: &str, previous: bool) -> String {
        let mut args = vec!["logs", "-n", ns, pod, "-c", container];
        if previous {
            args.push("--previous");
        }
        text(&self.kind.kubectl(&args))
    }

    /// The logs of every router pod there is now.
    pub fn router_logs(&self) -> String {
        self.router_pods()
            .iter()
            .filter_map(|p| p["metadata"]["name"].as_str())
            .map(|name| {
                format!(
                    "---- router {name}\n{}",
                    self.logs(&self.ns, name, "router", false)
                )
            })
            .collect()
    }

    /// The running user pod that a `claimed` log line ties to `user_id`.
    pub fn claimed_pod(&self, user_id: &str) -> Option<Value> {
        self.user_pods().into_iter().find(|p| {
            p["status"]["phase"] == "Running" && p["metadata"]["deletionTimestamp"].is_null() && {
                let name = p["metadata"]["name"].as_str().unwrap_or_default();
                self.logs(&self.users, name, "store", false)
                    .lines()
                    .any(|l| l.contains("\"claimed\"") && l.contains(user_id))
            }
        })
    }

    fn dump(&self) {
        eprintln!("{}", tail(&self.router_logs(), 200));
        for p in self.user_pods() {
            let name = p["metadata"]["name"].as_str().unwrap_or_default();
            eprintln!(
                "---- user pod {name} ({})\n{}",
                p["status"]["phase"],
                tail(&self.logs(&self.users, name, "store", false), 40)
            );
        }
        eprintln!(
            "---- events\n{}",
            tail(
                &text(
                    &self
                        .kind
                        .kubectl(&["get", "events", "-A", "--sort-by=.lastTimestamp"])
                ),
                60
            )
        );
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.dump();
        }
        let _ = self.kind.kubectl(&[
            "delete",
            "validatingadmissionpolicy,validatingadmissionpolicybinding,clusterrole,clusterrolebinding,runtimeclass",
            "-l",
            "app.kubernetes.io/instance=knoggin",
            "--ignore-not-found",
        ]);
        let _ = self.kind.kubectl(&[
            "delete",
            "namespace",
            &self.ns,
            &self.users,
            DEPS,
            "--ignore-not-found",
            "--wait=false",
        ]);
    }
}

/// Merges `changes` into `values`, object by object.
pub fn merge(values: &mut Value, changes: &Value) {
    match (values, changes) {
        (Value::Object(v), Value::Object(c)) => {
            for (k, change) in c {
                merge(v.entry(k.clone()).or_insert(Value::Null), change);
            }
        }
        (v, c) => *v = c.clone(),
    }
}

/// Makes the stand-ins in `knoggin-deps` and the release namespace `ns` with its two
/// Secrets, from one set of secret files (the one-host stack's, with the database host of
/// the cluster).
fn secrets_and_deps(kind: &Kind, dir: &Path, ns: &str, issuer: &str) {
    let files = dir.join("secrets");
    stack::write_secrets(&files);
    let read = |name: &str| {
        std::fs::read_to_string(files.join(name))
            .unwrap()
            .replace("@db:5432/", &format!("@postgres.{DEPS}.svc:5432/"))
    };
    let s3 = json!({ "identities": [
        identity("router", &read("s3_credentials"), &["Read", "Write", "List"]),
        identity("lifecycle", &read("s3_credentials_lifecycle"), &["Admin", "Read", "Write", "List", "Tagging"]),
    ]})
    .to_string();

    for n in [DEPS, ns] {
        kind.kubectl_ok(&["create", "namespace", n]);
    }
    secret(
        kind,
        DEPS,
        "deps",
        &[
            (
                "postgres_superuser_password",
                read("postgres_superuser_password"),
            ),
            ("postgres_url", read("postgres_url")),
            ("postgres_url_lifecycle", read("postgres_url_lifecycle")),
            ("postgres_url_backup", read("postgres_url_backup")),
            ("s3.json", s3),
        ],
    );
    let init = format!("10-knoggin.sh={ROOT}/deploy/docker/db-init.sh");
    kind.kubectl_ok(&[
        "create",
        "configmap",
        "db-init",
        "-n",
        DEPS,
        "--from-file",
        &init,
    ]);
    let manifest = include_str!("kind-deps.yaml")
        .replace("@NS@", DEPS)
        .replace("@POSTGRES@", &pinned_image("postgres"))
        .replace("@SEAWEEDFS@", &pinned_image("seaweedfs"))
        .replace("@KNOGGIN@", &kind.image)
        .replace("@ISSUER@", issuer);
    kind.feed("apply", &manifest);

    secret(
        kind,
        ns,
        "knoggin",
        &[
            "internal_secret",
            "internal_cert.pem",
            "internal_key.pem",
            "web_client_secret",
            "master_key",
            "state_key",
            "postgres_url",
            "s3_credentials",
        ]
        .map(|f| (f, read(f))),
    );
    secret(
        kind,
        ns,
        "knoggin-lifecycle",
        &[
            ("postgres_url", read("postgres_url_lifecycle")),
            ("state_key", read("state_key")),
            ("s3_credentials", read("s3_credentials_lifecycle")),
        ],
    );

    for d in ["postgres", "object-store", "test-issuer"] {
        let deployment = format!("deployment/{d}");
        let out = kind.kubectl(&[
            "rollout",
            "status",
            "-n",
            DEPS,
            &deployment,
            "--timeout=300s",
        ]);
        assert!(
            out.status.success(),
            "{d} did not start: {}\n{}\n{}",
            text(&out),
            text(&kind.kubectl(&["describe", "pods", "-n", DEPS, "-l", &format!("app={d}")])),
            text(&kind.kubectl(&[
                "logs",
                "-n",
                DEPS,
                &deployment,
                "--all-containers",
                "--tail=60"
            ])),
        );
    }
    // The bucket, as the one-host stack's s3-init makes it.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let out = kind.kubectl(&[
            "exec",
            "-n",
            DEPS,
            "deployment/object-store",
            "--",
            "sh",
            "-c",
            "echo 's3.bucket.list' | timeout 60 weed shell -master=127.0.0.1:9333 | grep -qw knoggin \
             || echo 's3.bucket.create -name knoggin' | timeout 60 weed shell -master=127.0.0.1:9333; \
             echo 's3.bucket.list' | timeout 60 weed shell -master=127.0.0.1:9333 | grep -qw knoggin",
        ]);
        if out.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the bucket could not be made: {}",
            text(&out)
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// An S3 identity of the stand-in, from a credentials file's text.
fn identity(name: &str, credentials: &str, actions: &[&str]) -> Value {
    let value = |key: &str| {
        credentials
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == key).then(|| v.trim().to_owned())
            })
            .unwrap()
    };
    json!({
        "name": name,
        "credentials": [{
            "accessKey": value("aws_access_key_id"),
            "secretKey": value("aws_secret_access_key"),
        }],
        "actions": actions,
    })
}

/// Creates the Secret `name` in `ns` with `data`.
fn secret(kind: &Kind, ns: &str, name: &str, data: &[(&str, String)]) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let data: Map<String, Value> = data
        .iter()
        .map(|(k, v)| ((*k).to_owned(), json!(b64.encode(v))))
        .collect();
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": { "name": name, "namespace": ns },
        "data": data,
    });
    kind.feed("create", &secret.to_string());
}

/// A kubeconfig for the same cluster whose user is a service account with only the
/// built-in `admin` role in `ns`.
fn namespace_admin(kind: &Kind, ns: &str, dir: &Path) -> PathBuf {
    kind.kubectl_ok(&["create", "serviceaccount", "installer", "-n", ns]);
    kind.kubectl_ok(&[
        "create",
        "rolebinding",
        "installer-admin",
        "-n",
        ns,
        "--clusterrole=admin",
        &format!("--serviceaccount={ns}:installer"),
    ]);
    let token = kind.kubectl_ok(&["create", "token", "installer", "-n", ns, "--duration=6h"]);
    let view: Value = serde_json::from_str(
        &kind.kubectl_ok(&["config", "view", "--raw", "--minify", "-o", "json"]),
    )
    .unwrap();
    let cluster = &view["clusters"][0]["cluster"];
    let config = json!({
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": [{ "name": "kind", "cluster": {
            "server": cluster["server"],
            "certificate-authority-data": cluster["certificate-authority-data"],
        }}],
        "users": [{ "name": "installer", "user": { "token": token.trim() } }],
        "contexts": [{ "name": kind.context, "context": {
            "cluster": "kind", "user": "installer", "namespace": ns,
        }}],
        "current-context": kind.context,
    });
    let path = dir.join("namespace-admin.kubeconfig");
    std::fs::write(&path, config.to_string()).unwrap();
    assert_eq!(checked_context(&path), kind.context);
    path
}

/// Builds and pushes a second image: the one under test with one more label, so it has
/// another digest. Returns its `<repository>@sha256:<digest>`.
pub fn second_image(kind: &Kind) -> String {
    let (repository, _) = kind.image.split_once('@').unwrap();
    let tag = format!("{repository}:second-{}", stack::random_hex(4));
    let dockerfile = format!("FROM {}\nLABEL dev.knoggin.test.second=\"1\"\n", kind.image);
    let mut c = Command::new("docker");
    c.args(["build", "-t", &tag, "-"]);
    let out = run(c, Some(&dockerfile));
    assert!(out.status.success(), "docker build: {}", text(&out));
    let pushed = stack::docker_ok(&["push", &tag]);
    let digest = pushed
        .split_whitespace()
        .find(|w| w.starts_with("sha256:"))
        .unwrap_or_else(|| panic!("no digest in the push output: {pushed}"))
        .to_owned();
    let _ = stack::docker(&["image", "rm", &tag]);
    format!("{repository}@{digest}")
}
