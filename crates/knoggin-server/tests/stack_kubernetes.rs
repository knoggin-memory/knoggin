// SPDX-License-Identifier: AGPL-3.0-only
//! Knoggin on Kubernetes, through the chart, on a local kind cluster with Calico
//! (`scripts/kind-up.sh`), in both install modes. One test per mode walks through:
//!
//! 1. install, the routers ready, `helm test` passes;
//! 2. a pool pod becomes ready, with its immutable launch Secret owned by the pod;
//! 3. sign-in, save, recall; the idle pod parks and it and its Secret go;
//! 4. a live user pod has the fixed shape and environment;
//! 5. from inside a user pod's network only the routers' link port answers;
//! 6. the admission policy (cluster mode), or no cluster-wide object (namespace mode);
//! 7. a router deleted during a claim: the other router answers;
//! 8. upgrades to another image and another memory size move claims to new pods;
//! 9. without the network policies a new pod still serves and the routers warn;
//! 10. a missing runtime class stops new routers at start while the old ones answer;
//! 11. uninstall parks a claimed pod and leaves no user pod; an install without hooks
//!     over the kept database launches nothing, and an install with them launches pods
//!     again and recalls what the parked pod saved.
//!
//! The harness is `support/kind.rs`; without its three variables the tests return at once.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

#[path = "support/kind.rs"]
mod kind;
#[path = "support/stack.rs"]
mod stack;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::time::Duration;

use kind::{Kind, Mode, Release, USERS, ready};
use serde_json::{Value, json};
use stack::{Cred, User, eventually, pinned_image, tail, text};

/// The pod start limit (`containers.startSeconds`, the chart's default).
const START: Duration = Duration::from_secs(300);
/// `containers.memoryMib` of the install, and the size step 8 moves to.
const MEMORY: u64 = 1024;
const MEMORY_AFTER: u64 = 1152;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs kind"]
async fn kubernetes_cluster_install() {
    suite(Mode::Cluster).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs kind"]
async fn kubernetes_namespace_install() {
    suite(Mode::Namespace).await;
}

async fn suite(mode: Mode) {
    let Some(kind) = Kind::from_env() else {
        return;
    };
    let mut r = Release::up(&kind, mode).await;
    eprintln!("step 1: installed in {} mode", mode.value());
    helm_test_passes(&r);

    eprintln!("step 2: a pool pod");
    pool_pod(&r).await;

    eprintln!("step 3: sign-in, save, recall, idle park");
    let ana = r.s.sign_in("ana").await;
    let first = "ana's first memory";
    saves(&r, &ana.token, first).await;
    recalls(&r, &ana.token, first).await;
    let pod = r.claimed_pod(&ana.id).expect("ana's pod");
    let name = name(&pod);
    let gone = eventually(Duration::from_secs(120), || async {
        r.pod(&r.users, &name).is_none() && r.kind.get(&["secret", "-n", &r.users, &name]).is_none()
    })
    .await;
    assert!(
        gone,
        "ana's idle pod {name} or its launch Secret is still there"
    );

    eprintln!("step 4: the live user pod");
    recalls(&r, &ana.token, first).await;
    let alive = r.s.keep_alive(vec![ana.token.clone()]);
    let pod = r.claimed_pod(&ana.id).expect("ana's pod");
    pod_shape(&r, &pod);
    container_env(&r, &pod);

    eprintln!("step 5: the network from inside a user pod");
    network_from_user_pod(&r, &pod).await;

    eprintln!("step 6: admission");
    admission(&r, &pod);

    eprintln!("step 7: a router deleted during a claim");
    router_deleted(&r, &ana).await;
    drop(alive);

    eprintln!("step 8: upgrades move claims to new pods");
    upgrades(&mut r, &ana, first).await;

    eprintln!("step 9: without the network policies");
    without_policies(&r).await;

    eprintln!("step 10: a missing runtime class");
    missing_runtime(&r, &ana, first).await;

    eprintln!("step 11: uninstall and install again");
    uninstall_and_reinstall(&r, &ana, first).await;
}

/// The summaries `cred` recalls, with status 0 when the request did not reach a router
/// (the port-forward is moving to another one).
async fn summaries(r: &Release, cred: &Cred) -> (u16, Vec<String>) {
    let Ok(answer) =
        r.s.request(reqwest::Method::GET, "/v1/memories", cred)
            .send()
            .await
    else {
        return (0, Vec::new());
    };
    let status = answer.status().as_u16();
    let body: Value = answer.json().await.unwrap_or(Value::Null);
    let items = body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|m| m["summary"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    (status, items)
}

/// `mib` MiB as the API server writes the quantity back: in Gi when it is whole.
fn quantity(mib: u64) -> String {
    if mib.is_multiple_of(1024) {
        format!("{}Gi", mib / 1024)
    } else {
        format!("{mib}Mi")
    }
}

fn name(pod: &Value) -> String {
    pod["metadata"]["name"].as_str().unwrap().to_owned()
}

fn helm_test_passes(r: &Release) {
    let out = r.helm(&["test", kind::RELEASE, "--timeout", "5m"]);
    assert!(out.status.success(), "helm test: {}", text(&out));
}

/// Saves `summary` with `cred`. A 503 (no pod could be claimed in time: a new pod on an
/// unfenced cluster takes about ten seconds longer to start) is tried again.
async fn saves(r: &Release, cred: &Cred, summary: &str) {
    let mut last = None;
    for _ in 0..10 {
        let a = r.s.save(cred, None, summary).await;
        if a.status != 503 {
            assert_eq!(a.status, 201, "{}", a.body);
            return;
        }
        last = Some(a);
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    panic!("no save of {summary:?}: {last:?}");
}

/// Waits until recalling with `cred` lists `summary`.
async fn recalls(r: &Release, cred: &Cred, summary: &str) {
    let last = RefCell::new((0, Vec::new()));
    let ok = eventually(Duration::from_secs(120), || async {
        let (status, items) = summaries(r, cred).await;
        let found = status == 200 && items.iter().any(|s| s == summary);
        *last.borrow_mut() = (status, items);
        found
    })
    .await;
    assert!(ok, "no recall of {summary:?}: {:?}", last.borrow());
}

/// Step 2.
async fn pool_pod(r: &Release) {
    let pod = RefCell::new(None);
    let ok = eventually(START, || async {
        *pod.borrow_mut() = r
            .user_pods()
            .into_iter()
            .find(|p| p["status"]["phase"] == "Running" && ready(p));
        pod.borrow().is_some()
    })
    .await;
    assert!(ok, "no pool pod became ready within the start limit");
    let pod = pod.into_inner().unwrap();
    let name = name(&pod);
    let secret = r
        .kind
        .get(&["secret", "-n", &r.users, &name])
        .expect("the pod's launch Secret");
    assert_eq!(secret["immutable"], true, "the launch Secret of {name}");
    let keys: Vec<&String> = secret["data"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["launch_secret"]);
    let owners = secret["metadata"]["ownerReferences"].as_array().unwrap();
    assert_eq!(owners.len(), 1, "owners of the launch Secret of {name}");
    assert_eq!(owners[0]["kind"], "Pod");
    assert_eq!(owners[0]["name"], name.as_str());
    assert_eq!(owners[0]["uid"], pod["metadata"]["uid"]);
    // A pod whose Secret is not there yet waits in CreateContainerConfigError and the
    // kubelet tries again; how often that happens is worth knowing, not a failure.
    let waits = r
        .kind
        .items(&["events", "-n", &r.users])
        .iter()
        .filter(|e| {
            let message = e["message"].as_str().unwrap_or_default();
            message.contains("CreateContainerConfigError")
                || (e["reason"] == "Failed" && message.contains("secret"))
        })
        .count();
    eprintln!("CreateContainerConfigError events so far: {waits}");
}

/// Step 4: every field the launcher sets, as the API stored it.
fn pod_shape(r: &Release, pod: &Value) {
    let name = name(pod);
    let meta = &pod["metadata"];
    let id = name
        .strip_prefix("knoggin-user-")
        .expect("pods are named knoggin-user-<id>");
    assert_eq!(
        meta["labels"],
        json!({
            "app.kubernetes.io/name": "knoggin",
            "app.kubernetes.io/instance": "knoggin",
            "app.kubernetes.io/component": "user",
            "knoggin.dev/container-id": id,
        })
    );
    // The launcher's three; the network plugin adds its own.
    for (key, value) in [
        ("cluster-autoscaler.kubernetes.io/safe-to-evict", "true"),
        ("sidecar.istio.io/inject", "false"),
        ("linkerd.io/inject", "disabled"),
    ] {
        assert_eq!(meta["annotations"][key], value, "annotation {key}");
    }
    let spec = &pod["spec"];
    for (field, want) in [
        ("restartPolicy", json!("Never")),
        ("terminationGracePeriodSeconds", json!(120)),
        ("serviceAccountName", json!("knoggin-user")),
        ("automountServiceAccountToken", json!(false)),
        ("enableServiceLinks", json!(false)),
        ("dnsPolicy", json!("None")),
        ("dnsConfig", json!({ "nameservers": ["127.0.0.1"] })),
        (
            "securityContext",
            json!({
                "runAsNonRoot": true,
                "runAsUser": 65532,
                "runAsGroup": 65532,
                "seccompProfile": { "type": "RuntimeDefault" },
            }),
        ),
    ] {
        assert_eq!(spec[field], want, "spec.{field}");
    }
    for absent in [
        "runtimeClassName",
        "priorityClassName",
        "nodeSelector",
        "imagePullSecrets",
        "hostUsers",
        "hostNetwork",
        "hostPID",
        "hostIPC",
        "initContainers",
        "ephemeralContainers",
        "affinity",
    ] {
        assert!(spec[absent].is_null(), "spec.{absent} is {}", spec[absent]);
    }
    assert!(
        spec["volumes"].as_array().is_none_or(Vec::is_empty),
        "{}",
        spec["volumes"]
    );
    // Only the two timed tolerations that the API server adds to every pod.
    for t in spec["tolerations"].as_array().cloned().unwrap_or_default() {
        assert!(
            t["operator"] == "Exists"
                && t["effect"] == "NoExecute"
                && t["tolerationSeconds"].is_number()
                && (t["key"] == "node.kubernetes.io/not-ready"
                    || t["key"] == "node.kubernetes.io/unreachable"),
            "a toleration the launcher did not set: {t}"
        );
    }
    let containers = spec["containers"].as_array().unwrap();
    assert_eq!(containers.len(), 1);
    let c = &containers[0];
    let memory = quantity(MEMORY);
    for (field, want) in [
        ("name", json!("store")),
        ("image", json!(r.kind.image)),
        ("imagePullPolicy", json!("IfNotPresent")),
        ("args", json!(["serve"])),
        (
            "ports",
            json!([{ "name": "link", "containerPort": 8443, "protocol": "TCP" }]),
        ),
        ("terminationMessagePolicy", json!("File")),
        (
            "resources",
            json!({
                "requests": { "cpu": "100m", "memory": memory },
                "limits": { "cpu": "1", "memory": memory },
            }),
        ),
        (
            "securityContext",
            json!({
                "privileged": false,
                "allowPrivilegeEscalation": false,
                "readOnlyRootFilesystem": true,
                "capabilities": { "drop": ["ALL"] },
            }),
        ),
    ] {
        assert_eq!(c[field], want, "container {field}");
    }
    for absent in [
        "command",
        "envFrom",
        "volumeMounts",
        "livenessProbe",
        "readinessProbe",
        "startupProbe",
    ] {
        assert!(c[absent].is_null(), "container {absent} is {}", c[absent]);
    }
    let env = c["env"].as_array().unwrap();
    let names: BTreeSet<&str> = env.iter().filter_map(|e| e["name"].as_str()).collect();
    assert_eq!(names, own_env_names());
    for e in env {
        if e["name"] == "KNOGGIN_LAUNCH_SECRET" {
            assert_eq!(
                e["valueFrom"],
                json!({ "secretKeyRef": { "name": name, "key": "launch_secret" } })
            );
        } else {
            assert!(e["valueFrom"].is_null() && e["value"].is_string(), "{e}");
        }
    }
    // The router's address is the internal Service's IPv4 address: user pods have no DNS.
    let internal = r
        .kind
        .get(&["service", "-n", &r.ns, "knoggin-internal"])
        .unwrap();
    let url = env
        .iter()
        .find(|e| e["name"] == "KNOGGIN_ROUTER_URL")
        .unwrap()["value"]
        .as_str()
        .unwrap();
    assert_eq!(
        url,
        format!(
            "https://{}:8443",
            internal["spec"]["clusterIP"].as_str().unwrap()
        )
    );
}

/// The environment names the launcher gives a user pod in test mode.
fn own_env_names() -> BTreeSet<&'static str> {
    [
        "KNOGGIN_CONTAINER_ID",
        "KNOGGIN_LAUNCH_SECRET",
        "KNOGGIN_ROUTER_URL",
        "KNOGGIN_ROUTER_CERT_SHA256",
        "KNOGGIN_LOG__LEVEL",
        "KNOGGIN_TEST_MODE",
    ]
    .into()
}

/// Step 4: the environment the container really got, from the node's runtime: the
/// launcher's names and the variables of the `kubernetes` Service that the kubelet adds
/// to every container, nothing else.
fn container_env(r: &Release, pod: &Value) {
    let name = name(pod);
    let id = r
        .kind
        .on_node(&[
            "crictl",
            "ps",
            "-q",
            "--name",
            "^store$",
            "--label",
            &format!("io.kubernetes.pod.name={name}"),
        ])
        .trim()
        .to_owned();
    assert!(!id.is_empty(), "no running container of {name} on the node");
    let inspect: Value =
        serde_json::from_str(&r.kind.on_node(&["crictl", "inspect", &id])).unwrap();
    let names: BTreeSet<String> = inspect["info"]["config"]["envs"]
        .as_array()
        .expect("the runtime's view of the container's environment")
        .iter()
        .filter_map(|e| e["key"].as_str().map(str::to_owned))
        .collect();
    let (own, kubelet): (BTreeSet<String>, BTreeSet<String>) = names
        .into_iter()
        .partition(|n| own_env_names().contains(n.as_str()));
    assert_eq!(own.len(), own_env_names().len(), "{own:?}");
    let service: BTreeSet<String> = [
        "KUBERNETES_SERVICE_HOST",
        "KUBERNETES_SERVICE_PORT",
        "KUBERNETES_SERVICE_PORT_HTTPS",
        "KUBERNETES_PORT",
        "KUBERNETES_PORT_443_TCP",
        "KUBERNETES_PORT_443_TCP_PROTO",
        "KUBERNETES_PORT_443_TCP_PORT",
        "KUBERNETES_PORT_443_TCP_ADDR",
    ]
    .map(str::to_owned)
    .into();
    assert!(
        kubelet.contains("KUBERNETES_SERVICE_HOST") && kubelet.contains("KUBERNETES_SERVICE_PORT"),
        "{kubelet:?}"
    );
    assert!(
        kubelet.is_subset(&service),
        "names neither the launcher nor the kubelet sets: {:?}",
        kubelet.difference(&service).collect::<Vec<_>>()
    );
}

/// Step 5: a busybox ephemeral container in the user pod, added as the cluster admin.
async fn network_from_user_pod(r: &Release, pod: &Value) {
    let name = name(pod);
    // Another user pod: the warm one the pool keeps.
    let other = RefCell::new(None);
    let found = eventually(START, || async {
        *other.borrow_mut() = r
            .user_pods()
            .into_iter()
            .filter(|p| p["metadata"]["name"] != name.as_str())
            .find(|p| p["status"]["phase"] == "Running" && !p["status"]["podIP"].is_null());
        other.borrow().is_some()
    })
    .await;
    assert!(found, "no other user pod");
    let other_ip = other.into_inner().unwrap()["status"]["podIP"]
        .as_str()
        .unwrap()
        .to_owned();
    let router = r
        .router_pods()
        .into_iter()
        .find(|p| p["status"]["phase"] == "Running" && !p["status"]["podIP"].is_null())
        .expect("a running router");
    let router_ip = router["status"]["podIP"].as_str().unwrap().to_owned();
    let api = r
        .kind
        .get(&["service", "-n", "default", "kubernetes"])
        .unwrap()["spec"]["clusterIP"]
        .as_str()
        .unwrap()
        .to_owned();
    let endpoint = r
        .kind
        .get(&["endpoints", "-n", "default", "kubernetes"])
        .unwrap();
    let api_host = endpoint["subsets"][0]["addresses"][0]["ip"]
        .as_str()
        .unwrap()
        .to_owned();
    let api_port = endpoint["subsets"][0]["ports"][0]["port"].to_string();
    let dns = r
        .kind
        .get(&["service", "-n", "kube-system", "kube-dns"])
        .unwrap()["spec"]["clusterIP"]
        .as_str()
        .unwrap()
        .to_owned();
    let node = pod["status"]["hostIP"].as_str().unwrap().to_owned();

    let checks: Vec<(String, String, String)> = vec![
        ("router link".into(), router_ip.clone(), "8443".into()),
        ("router public".into(), router_ip.clone(), "8080".into()),
        ("router metrics".into(), router_ip.clone(), "9091".into()),
        ("other user pod".into(), other_ip, "8443".into()),
        ("cluster API service".into(), api, "443".into()),
        ("cluster API".into(), api_host, api_port),
        ("DNS over TCP".into(), dns.clone(), "53".into()),
        ("kubelet".into(), node, "10250".into()),
        ("metadata".into(), METADATA.into(), "80".into()),
        ("outside".into(), "1.1.1.1".into(), "443".into()),
    ];
    let mut script = String::new();
    for (label, host, port) in &checks {
        script.push_str(&format!(
            "if nc -z -w 2 {host} {port} 2>/dev/null; then echo '{label}: open'; else echo '{label}: closed'; fi\n"
        ));
    }
    script.push_str(&format!(
        "if timeout 5 nslookup kubernetes.default.svc.cluster.local {dns} >/dev/null 2>&1; then echo 'DNS: open'; else echo 'DNS: closed'; fi\n"
    ));
    metadata_listener(r).await;
    let out = probe(r, &name, &script).await;
    r.kind
        .kubectl_ok(&["delete", "pod", "-n", kind::DEPS, "metadata-listener"]);
    r.kind.on_node(&[
        "ip",
        "address",
        "del",
        &format!("{METADATA}/32"),
        "dev",
        "lo",
    ]);
    let expect = |label: &str, state: &str| {
        assert!(
            out.lines().any(|l| l == format!("{label}: {state}")),
            "{label} should be {state} from a user pod:\n{out}"
        );
    };
    expect("router link", "open");
    for (label, _, _) in checks.iter().skip(1) {
        expect(label, "closed");
    }
    expect("DNS", "closed");
}

/// The address clouds serve instance metadata on.
const METADATA: &str = "169.254.169.254";

/// Kind has no metadata service, so a closed metadata address would prove nothing. This
/// puts the address on the node and a listener on its port 80 (a host-network pod in the
/// stand-ins' namespace), and checks that a pod no network policy fences reaches it.
async fn metadata_listener(r: &Release) {
    r.kind.on_node(&[
        "ip",
        "address",
        "replace",
        &format!("{METADATA}/32"),
        "dev",
        "lo",
    ]);
    let listener = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": "metadata-listener", "namespace": kind::DEPS },
        "spec": {
            "hostNetwork": true,
            "restartPolicy": "Never",
            "containers": [{
                "name": "listen",
                "image": pinned_image("busybox"),
                "command": ["httpd", "-f", "-p", format!("{METADATA}:80"), "-h", "/"],
            }],
        },
    });
    r.kind.feed("create", &listener.to_string());
    let out = run_in_deps(
        r,
        "metadata-check",
        &format!(
            "for i in $(seq 60); do if nc -z -w 2 {METADATA} 80; then echo open; exit 0; fi; \
             sleep 1; done; echo closed"
        ),
    )
    .await;
    assert_eq!(
        out.trim(),
        "open",
        "the metadata listener does not answer a pod without network policy"
    );
}

/// Runs `script` in a busybox pod in the stand-ins' namespace, which no network policy
/// selects, and returns its output.
async fn run_in_deps(r: &Release, pod: &str, script: &str) -> String {
    let manifest = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": pod, "namespace": kind::DEPS },
        "spec": {
            "restartPolicy": "Never",
            "containers": [{
                "name": "run",
                "image": pinned_image("busybox"),
                "command": ["sh", "-c", script],
            }],
        },
    });
    r.kind.feed("create", &manifest.to_string());
    let done = eventually(Duration::from_secs(180), || async {
        r.pod(kind::DEPS, pod).is_some_and(|p| {
            p["status"]["phase"] == "Succeeded" || p["status"]["phase"] == "Failed"
        })
    })
    .await;
    assert!(done, "{pod} did not finish");
    let out = r.logs(kind::DEPS, pod, "run", false);
    r.kind.kubectl_ok(&["delete", "pod", "-n", kind::DEPS, pod]);
    out
}

/// Runs `script` in an ephemeral busybox container of `pod`, as the cluster admin, and
/// returns its output.
async fn probe(r: &Release, pod: &str, script: &str) -> String {
    let container = format!("probe-{}", stack::random_hex(3));
    let target = format!("pod/{pod}");
    let busybox = pinned_image("busybox");
    r.kind.kubectl_ok(&[
        "debug",
        "-n",
        &r.users,
        &target,
        "--image",
        &busybox,
        "--profile=restricted",
        "--container",
        &container,
        "--",
        "sh",
        "-c",
        script,
    ]);
    let done = eventually(Duration::from_secs(180), || async {
        r.pod(&r.users, pod).is_some_and(|p| {
            p["status"]["ephemeralContainerStatuses"]
                .as_array()
                .is_some_and(|s| {
                    s.iter().any(|c| {
                        c["name"] == container.as_str() && !c["state"]["terminated"].is_null()
                    })
                })
        })
    })
    .await;
    assert!(done, "the probe in {pod} did not finish");
    r.logs(&r.users, pod, &container, false)
}

/// A user pod as the launcher makes it, named `name`, which the admission policy admits.
fn user_pod(r: &Release, name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name,
            "namespace": r.users,
            "labels": {
                "app.kubernetes.io/name": "knoggin",
                "app.kubernetes.io/instance": "knoggin",
                "app.kubernetes.io/component": "user",
                "knoggin.dev/container-id": "00000000-0000-4000-8000-000000000000",
            },
        },
        "spec": {
            "restartPolicy": "Never",
            "serviceAccountName": "knoggin-user",
            "automountServiceAccountToken": false,
            "enableServiceLinks": false,
            "dnsPolicy": "None",
            "dnsConfig": { "nameservers": ["127.0.0.1"] },
            "securityContext": {
                "runAsNonRoot": true,
                "runAsUser": 65532,
                "runAsGroup": 65532,
                "seccompProfile": { "type": "RuntimeDefault" },
            },
            "containers": [{
                "name": "store",
                "image": r.kind.image,
                "args": ["serve"],
                "env": [
                    { "name": "KNOGGIN_CONTAINER_ID", "value": "00000000-0000-4000-8000-000000000000" },
                    { "name": "KNOGGIN_LAUNCH_SECRET", "valueFrom": { "secretKeyRef": { "name": name, "key": "launch_secret" } } },
                ],
                "resources": {
                    "requests": { "cpu": "100m", "memory": format!("{MEMORY}Mi") },
                    "limits": { "cpu": "1", "memory": format!("{MEMORY}Mi") },
                },
                "securityContext": {
                    "privileged": false,
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": { "drop": ["ALL"] },
                },
            }],
        },
    })
}

/// A server-side dry run that creates `pod`, as the routers (`as_router`) or as the
/// cluster admin: `Ok` when admitted, else the refusal.
fn create(r: &Release, pod: &Value, as_router: bool) -> Result<(), String> {
    let who = format!("--as=system:serviceaccount:{}:knoggin-router", r.ns);
    let mut args = vec!["create", "--dry-run=server", "-o", "name", "-f", "-"];
    if as_router {
        args.push(&who);
    }
    let out = r
        .kind
        .kubectl_with(&r.kind.kubeconfig, &args, Some(&pod.to_string()));
    if out.status.success() {
        Ok(())
    } else {
        Err(text(&out))
    }
}

/// A change to a pod, applied to a copy of the admitted user pod.
type Change = fn(&mut Value);

/// Step 6, and the admitted and refused placements of user pods.
fn admission(r: &Release, live: &Value) {
    let base = user_pod(r, "knoggin-user-admission");
    if let Err(e) = create(r, &base, true) {
        panic!("the launcher's pod shape was refused: {e}");
    }
    let with = |change: Change| {
        let mut pod = base.clone();
        change(&mut pod);
        pod
    };
    // Admitted in both modes: the CPU limit below or at the cap, written three ways, and
    // the node selector and toleration that GKE's gVisor RuntimeClass adds, with no
    // users.nodeSelector of the chart's.
    let admitted: [(&str, Change); 4] = [
        ("CPU limit equal to the cap", |p| {
            p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("1000m");
        }),
        ("CPU limit 250m", |p| {
            p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("250m");
        }),
        ("CPU limit 0.5", |p| {
            p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("0.5");
        }),
        ("the GKE gVisor node selector and toleration", |p| {
            p["spec"]["nodeSelector"] = json!({ "sandbox.gke.io/runtime": "gvisor" });
            p["spec"]["tolerations"] = json!([{
                "key": "sandbox.gke.io/runtime", "operator": "Equal",
                "value": "gvisor", "effect": "NoSchedule",
            }]);
        }),
    ];
    for (label, change) in admitted {
        if let Err(e) = create(r, &with(change), true) {
            panic!("{label}: refused: {e}");
        }
    }

    if r.mode == Mode::Namespace {
        // The chart made nothing outside its namespace.
        for kind in [
            "namespaces",
            "validatingadmissionpolicies",
            "validatingadmissionpolicybindings",
            "clusterroles",
            "clusterrolebindings",
        ] {
            let found = r
                .kind
                .items(&[kind, "-l", "app.kubernetes.io/instance=knoggin"]);
            assert!(found.is_empty(), "the chart made {kind}: {found:?}");
        }
        assert!(r.kind.get(&["namespace", "knoggin-n-users"]).is_none());
        return;
    }

    // Cluster mode: one refused pod per rule, each with the rule's own message.
    let memory_rule = format!(
        "a user pod's memory request equals its limit, which is above 0 and at most {MEMORY}Mi"
    );
    let cpu_rule = "a user pod has a CPU limit above 0 and at most 1000m";
    let refused: Vec<(&str, Change, &str)> = vec![
        (
            "two containers",
            |p| {
                let c = p["spec"]["containers"][0].clone();
                let mut second = c.clone();
                second["name"] = json!("second");
                p["spec"]["containers"] = json!([c, second]);
            },
            "a user pod has exactly one container",
        ),
        (
            "an init container",
            |p| {
                let mut c = p["spec"]["containers"][0].clone();
                c["name"] = json!("init");
                c["env"] = json!([]);
                p["spec"]["initContainers"] = json!([c]);
            },
            "a user pod has no init containers",
        ),
        (
            "a volume",
            |p| {
                p["spec"]["volumes"] = json!([{ "name": "scratch", "emptyDir": {} }]);
            },
            "a user pod has no volumes",
        ),
        (
            "envFrom",
            |p| {
                p["spec"]["containers"][0]["envFrom"] =
                    json!([{ "configMapRef": { "name": "x" } }]);
            },
            "a user pod has no envFrom",
        ),
        (
            "an image by tag",
            |p| {
                let image = p["spec"]["containers"][0]["image"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let repository = image.split('@').next().unwrap().to_owned();
                p["spec"]["containers"][0]["image"] = json!(format!("{repository}:latest"));
            },
            "a user pod runs the release's image, by digest",
        ),
        (
            "another repository",
            |p| {
                let image = p["spec"]["containers"][0]["image"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let digest = image.split('@').nth(1).unwrap().to_owned();
                p["spec"]["containers"][0]["image"] =
                    json!(format!("ghcr.io/other/knoggin@{digest}"));
            },
            "a user pod runs the release's image, by digest",
        ),
        (
            "a non-Knoggin environment name",
            |p| {
                p["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({ "name": "LD_PRELOAD", "value": "/x.so" }));
            },
            "a user pod's environment names are KNOGGIN_ settings",
        ),
        (
            "another pod's Secret",
            |p| {
                p["spec"]["containers"][0]["env"][1]["valueFrom"]["secretKeyRef"]["name"] =
                    json!("knoggin-user-other");
            },
            "a user pod reads only its own launch Secret",
        ),
        (
            "a field reference",
            |p| {
                p["spec"]["containers"][0]["env"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "KNOGGIN_NODE", "valueFrom": { "fieldRef": { "fieldPath": "spec.nodeName" } } }));
            },
            "a user pod reads only its own launch Secret",
        ),
        (
            "another service account",
            |p| {
                p["spec"]["serviceAccountName"] = json!("default");
            },
            "a user pod runs as the user service account",
        ),
        (
            "a service account token",
            |p| {
                p["spec"]["automountServiceAccountToken"] = json!(true);
            },
            // The API server adds the token as a projected volume, refused first.
            "a user pod has no volumes",
        ),
        (
            "cluster DNS",
            |p| {
                p["spec"]["dnsPolicy"] = json!("ClusterFirst");
                p["spec"].as_object_mut().unwrap().remove("dnsConfig");
            },
            "a user pod has no DNS",
        ),
        (
            "restarts",
            |p| {
                p["spec"]["restartPolicy"] = json!("Always");
            },
            "a user pod is never restarted",
        ),
        (
            "another user",
            |p| {
                p["spec"]["securityContext"]["runAsUser"] = json!(1000);
            },
            "a user pod runs as 65532:65532, non-root, with the runtime's default seccomp profile and no \
             other security profile",
        ),
        (
            "the container's own user",
            |p| {
                p["spec"]["containers"][0]["securityContext"]["runAsUser"] = json!(1000);
            },
            "a user pod's container keeps the pod's user, group and profiles",
        ),
        (
            "a writable root",
            |p| {
                p["spec"]["containers"][0]["securityContext"]["readOnlyRootFilesystem"] =
                    json!(false);
            },
            "a user pod's container is unprivileged, cannot gain privileges, has a read-only root, and \
             drops every capability",
        ),
        (
            "a memory request below the limit",
            |p| {
                p["spec"]["containers"][0]["resources"]["requests"]["memory"] = json!("320Mi");
            },
            &memory_rule,
        ),
        (
            "more memory than containers.memoryMib",
            |p| {
                p["spec"]["containers"][0]["resources"]["requests"]["memory"] = json!("2Gi");
                p["spec"]["containers"][0]["resources"]["limits"]["memory"] = json!("2Gi");
            },
            &memory_rule,
        ),
        (
            "CPU limit 2",
            |p| {
                p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("2");
            },
            cpu_rule,
        ),
        (
            "CPU limit 1001m",
            |p| {
                p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("1001m");
            },
            cpu_rule,
        ),
        (
            "no CPU limit",
            |p| {
                p["spec"]["containers"][0]["resources"]["limits"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cpu");
            },
            cpu_rule,
        ),
        (
            "CPU limit 0, which is no limit",
            |p| {
                p["spec"]["containers"][0]["resources"]["requests"]["cpu"] = json!("0");
                p["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("0");
            },
            cpu_rule,
        ),
        (
            "memory 0, which is no limit",
            |p| {
                p["spec"]["containers"][0]["resources"]["requests"]["memory"] = json!("0");
                p["spec"]["containers"][0]["resources"]["limits"]["memory"] = json!("0");
            },
            &memory_rule,
        ),
        (
            "a node name",
            |p| {
                p["spec"]["nodeName"] = json!("somewhere");
            },
            "a user pod names no node, no affinity and no other scheduler",
        ),
        (
            "one node by name",
            |p| {
                p["spec"]["nodeSelector"] = json!({ "kubernetes.io/hostname": "somewhere" });
            },
            "a user pod's node selector picks no single node and no node role",
        ),
        (
            "the control-plane toleration",
            |p| {
                p["spec"]["tolerations"] = json!([{
                    "key": "node-role.kubernetes.io/control-plane", "operator": "Exists", "effect": "NoSchedule",
                }]);
            },
            "a user pod tolerates no control-plane or system taint, and not every taint",
        ),
        (
            "the CriticalAddonsOnly toleration",
            |p| {
                p["spec"]["tolerations"] =
                    json!([{ "key": "CriticalAddonsOnly", "operator": "Exists" }]);
            },
            "a user pod tolerates no control-plane or system taint, and not every taint",
        ),
        (
            "a toleration of every taint",
            |p| {
                p["spec"]["tolerations"] = json!([{ "operator": "Exists" }]);
            },
            "a user pod tolerates no control-plane or system taint, and not every taint",
        ),
        (
            "a toleration outside users.tolerations",
            |p| {
                p["spec"]["tolerations"] = json!([{
                    "key": "dedicated", "operator": "Equal", "value": "gpu", "effect": "NoSchedule",
                }]);
            },
            "a user pod tolerates only users.tolerations, the API server's two timed defaults, and taints \
             its own node selector names",
        ),
    ];
    let refuses = |cases: Vec<(&str, Change, &str)>| {
        for (label, change, message) in cases {
            match create(r, &with(change), true) {
                Ok(()) => panic!("{label}: admitted"),
                Err(e) => assert!(
                    e.contains(message),
                    "{label}: refused for another reason: {e}"
                ),
            }
        }
    };
    refuses(refused);

    // Pod Security (restricted, on the users namespace) refuses the host's namespaces and
    // ports before the policy sees them; with it set to privileged for a moment, the
    // policy must refuse them on its own.
    let enforce = "pod-security.kubernetes.io/enforce";
    let users_ns = r.kind.get(&["namespace", &r.users]).unwrap();
    let level = users_ns["metadata"]["labels"][enforce]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(level, "restricted");
    let label = |value: &str| {
        r.kind.kubectl_ok(&[
            "label",
            "namespace",
            &r.users,
            &format!("{enforce}={value}"),
            "--overwrite",
        ]);
    };
    label("privileged");
    refuses(vec![
        (
            "the host network",
            |p| {
                p["spec"]["hostNetwork"] = json!(true);
            },
            "a user pod shares no host namespace",
        ),
        (
            "the host PID namespace",
            |p| {
                p["spec"]["hostPID"] = json!(true);
            },
            "a user pod shares no host namespace",
        ),
        (
            "the host IPC namespace",
            |p| {
                p["spec"]["hostIPC"] = json!(true);
            },
            "a user pod shares no host namespace",
        ),
        (
            "a host port",
            |p| {
                p["spec"]["containers"][0]["ports"] =
                    json!([{ "containerPort": 8443, "hostPort": 8443 }]);
            },
            "a user pod has no host ports",
        ),
    ]);
    label(&level);

    // A runtime class the cluster has, with the default handler, so that the runtime class
    // check of the API server lets the pod through to the policy (users.runtimeClassName
    // is empty here).
    let runtime = json!({
        "apiVersion": "node.k8s.io/v1",
        "kind": "RuntimeClass",
        "metadata": {
            "name": "knoggin-test-default",
            "labels": { "app.kubernetes.io/instance": "knoggin" },
        },
        "handler": "runc",
    });
    r.kind.feed("create", &runtime.to_string());
    refuses(vec![(
        "a runtime class",
        |p| {
            p["spec"]["runtimeClassName"] = json!("knoggin-test-default");
        },
        "a user pod uses the cluster's default runtime",
    )]);
    r.kind
        .kubectl_ok(&["delete", "runtimeclass", "knoggin-test-default"]);

    refuses(vec![(
        "a system priority class",
        |p| {
            p["spec"]["priorityClassName"] = json!("system-node-critical");
        },
        "a user pod has no system priority class",
    )]);

    // The API server refuses ephemeral containers on a pod's create before any admission
    // policy runs; a cluster admin adds them later through the subresource (step 5).
    refuses(vec![(
        "an ephemeral container",
        |p| {
            p["spec"]["ephemeralContainers"] = json!([{ "name": "debug", "image": "busybox" }]);
        },
        "spec.ephemeralContainers: Forbidden: cannot be set on create",
    )]);
    // Only the routers make user pods, and the routers make nothing else.
    let e = create(r, &base, false).expect_err("a user pod made by someone else");
    assert!(e.contains("only the routers may create user pods"), "{e}");
    let mut other = base.clone();
    other["metadata"]["labels"]["app.kubernetes.io/component"] = json!("other");
    let e = create(r, &other, true).expect_err("another pod made by the routers");
    assert!(e.contains("the routers may create only user pods"), "{e}");
    // Any other pod here: no Secret.
    let mut reader = base.clone();
    reader["metadata"]["labels"] = json!({ "app": "reader" });
    reader["spec"]["serviceAccountName"] = json!("default");
    reader["spec"]["containers"][0]["env"] = json!([]);
    reader["spec"]["volumes"] = json!([{ "name": "s", "secret": { "secretName": "anything" } }]);
    reader["spec"]["containers"][0]["volumeMounts"] = json!([{ "name": "s", "mountPath": "/s" }]);
    let e = create(r, &reader, false).expect_err("a pod that mounts a Secret");
    assert!(
        e.contains("no other pod here may mount a Secret or a service account token"),
        "{e}"
    );
    let mut reader = base.clone();
    reader["metadata"]["labels"] = json!({ "app": "reader" });
    reader["spec"]["serviceAccountName"] = json!("default");
    let e = create(r, &reader, false).expect_err("a pod that reads a Secret in its environment");
    assert!(e.contains("only user pods may read a Secret here"), "{e}");
    // A live user pod's labels and image stay as they are.
    let live = name(live);
    let out = r.kind.kubectl(&[
        "label",
        "--dry-run=server",
        "-n",
        &r.users,
        &format!("pod/{live}"),
        "joined=1",
    ]);
    assert!(!out.status.success(), "a label change was admitted");
    assert!(
        text(&out).contains("a pod's labels do not change"),
        "{}",
        text(&out)
    );
    let busybox = format!("store={}", pinned_image("busybox"));
    let out = r.kind.kubectl(&[
        "set",
        "image",
        "--dry-run=server",
        "-n",
        &r.users,
        &format!("pod/{live}"),
        &busybox,
    ]);
    assert!(!out.status.success(), "an image change was admitted");
    assert!(
        text(&out).contains("a pod's images do not change"),
        "{}",
        text(&out)
    );
}

/// Step 7: the router this test talks to is deleted while ana's pod is claimed.
async fn router_deleted(r: &Release, ana: &User) {
    let first = r.router.target();
    assert!(!first.is_empty());
    let pod = r.claimed_pod(&ana.id).expect("ana's pod is claimed");
    r.kind
        .kubectl_ok(&["delete", "pod", "-n", &r.ns, &first, "--wait=false"]);
    let last = RefCell::new((0, Vec::new()));
    let ok = eventually(Duration::from_secs(180), || async {
        let (status, items) = summaries(r, &ana.token).await;
        let served = status == 200 && !items.is_empty() && r.router.target() != first;
        *last.borrow_mut() = (status, items);
        served
    })
    .await;
    assert!(
        ok,
        "no answer through the other router: {:?}",
        last.borrow()
    );
    assert!(
        r.pod(&r.users, &name(&pod)).is_some(),
        "ana's pod went with the router"
    );
}

/// The image and memory limit of every running user pod.
fn pod_shapes(r: &Release) -> Vec<(String, String)> {
    r.user_pods()
        .iter()
        .filter(|p| {
            p["status"]["phase"] == "Running" && p["metadata"]["deletionTimestamp"].is_null()
        })
        .map(|p| {
            let c = &p["spec"]["containers"][0];
            (
                c["image"].as_str().unwrap_or_default().to_owned(),
                c["resources"]["limits"]["memory"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

/// Waits until every running user pod has `shape`, then recalls ana's memory from a pod
/// of that shape.
async fn moved_to(r: &Release, ana: &User, first: &str, shape: (&str, &str)) {
    let want = (shape.0.to_owned(), shape.1.to_owned());
    let last = RefCell::new(Vec::new());
    let ok = eventually(Duration::from_secs(420), || async {
        *last.borrow_mut() = pod_shapes(r);
        let shapes = last.borrow();
        !shapes.is_empty() && shapes.iter().all(|s| *s == want)
    })
    .await;
    assert!(
        ok,
        "user pods still of another shape: {:?}, want {want:?}",
        last.borrow()
    );
    recalls(r, &ana.token, first).await;
    let pod = r.claimed_pod(&ana.id).expect("ana's pod");
    let c = &pod["spec"]["containers"][0];
    assert_eq!(c["image"], shape.0);
    assert_eq!(c["resources"]["limits"]["memory"], shape.1);
}

/// Step 8.
async fn upgrades(r: &mut Release, ana: &User, first: &str) {
    let second = kind::second_image(&r.kind);
    let (_, digest) = second.split_once('@').unwrap();
    // The later steps keep each change.
    for (changes, memory) in [
        (json!({ "image": { "digest": digest } }), MEMORY),
        (
            json!({ "containers": { "memoryMib": MEMORY_AFTER } }),
            MEMORY_AFTER,
        ),
    ] {
        r.keep(&changes);
        let out = r.upgrade(&json!({}), true);
        assert!(out.status.success(), "helm upgrade: {}", text(&out));
        moved_to(r, ana, first, (&second, &quantity(memory))).await;
    }
}

/// The sum of `knoggin_isolation_warnings_total` over every router, from its metrics port.
fn isolation_warnings(r: &Release) -> f64 {
    r.router_pods()
        .iter()
        .filter(|p| ready(p))
        .map(|p| {
            let path = format!(
                "/api/v1/namespaces/{}/pods/{}:9091/proxy/metrics",
                r.ns,
                name(p)
            );
            let metrics = r.kind.kubectl_ok(&["get", "--raw", &path]);
            metrics
                .lines()
                .filter(|l| l.starts_with("knoggin_isolation_warnings_total"))
                .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
                .sum::<f64>()
        })
        .sum()
}

/// The exit code of the last `helm test` probe.
fn probe_exit_code(r: &Release) -> Option<i64> {
    r.pod(&r.users, "knoggin-isolation")?["status"]["containerStatuses"][0]["state"]["terminated"]
        ["exitCode"]
        .as_i64()
}

/// Step 9.
async fn without_policies(r: &Release) {
    let selector = "app.kubernetes.io/instance=knoggin";
    for ns in BTreeSet::from([r.ns.as_str(), r.users.as_str()]) {
        r.kind
            .kubectl_ok(&["delete", "networkpolicy", "-n", ns, "-l", selector]);
    }
    let before_pods: BTreeSet<String> = r.user_pods().iter().map(name).collect();
    let before = isolation_warnings(r);
    // Ben takes the warm pod, so the pool launches one without the policies; cleo gets
    // that one (or another launched after it).
    let ben = r.s.sign_in("ben").await;
    saves(r, &ben.token, "ben's memory").await;
    let _alive = r.s.keep_alive(vec![ben.token.clone()]);
    let ok = eventually(START, || async {
        r.user_pods().iter().any(|p| {
            !before_pods.contains(&name(p)) && ready(p) && {
                let n = name(p);
                // Not the pod ben claimed.
                r.claimed_pod(&ben.id).is_none_or(|b| name(&b) != n)
            }
        })
    })
    .await;
    assert!(ok, "no new pool pod became ready without the policies");
    let cleo = r.s.sign_in("cleo").await;
    saves(r, &cleo.token, "cleo's memory").await;
    recalls(r, &cleo.token, "cleo's memory").await;
    let pod = r.claimed_pod(&cleo.id).expect("cleo's pod");
    assert!(
        !before_pods.contains(&name(&pod)),
        "cleo was served by a pod launched before the policies went"
    );
    let warned = eventually(Duration::from_secs(60), || async {
        r.router_logs().contains("isolation_not_enforced") && isolation_warnings(r) > before
    })
    .await;
    assert!(
        warned,
        "no isolation warning (metric {before} before, {} now):\n{}",
        isolation_warnings(r),
        tail(&r.router_logs(), 80)
    );
    let out = r.helm(&["test", kind::RELEASE, "--timeout", "5m"]);
    assert!(
        !out.status.success(),
        "helm test passed without the policies"
    );
    assert_eq!(probe_exit_code(r), Some(11), "{}", text(&out));

    let out = r.upgrade(&json!({}), true);
    assert!(out.status.success(), "helm upgrade: {}", text(&out));
    let last = RefCell::new(String::new());
    let ok = eventually(Duration::from_secs(90), || async {
        let out = r.helm(&["test", kind::RELEASE, "--timeout", "5m"]);
        *last.borrow_mut() = text(&out);
        out.status.success()
    })
    .await;
    assert!(
        ok,
        "helm test fails with the policies back: {}",
        last.borrow()
    );
}

/// Step 10.
async fn missing_runtime(r: &Release, ana: &User, first: &str) {
    recalls(r, &ana.token, first).await;
    let _alive = r.s.keep_alive(vec![ana.token.clone()]);
    let old: BTreeSet<String> = r.router_pods().iter().map(name).collect();
    let out = r.upgrade(
        &json!({ "users": { "runtimeClassName": "does-not-exist" } }),
        false,
    );
    assert!(out.status.success(), "helm upgrade: {}", text(&out));
    let message = "containers.runtime = \"does-not-exist\" names a RuntimeClass this cluster \
                   does not have. Install it, or remove the setting to use the cluster's \
                   default runtime.";
    let seen = RefCell::new(String::new());
    let failed = eventually(Duration::from_secs(300), || async {
        r.router_pods()
            .iter()
            .filter(|p| !old.contains(&name(p)))
            .any(|p| {
                let n = name(p);
                *seen.borrow_mut() = format!(
                    "{}{}",
                    r.logs(&r.ns, &n, "router", true),
                    r.logs(&r.ns, &n, "router", false)
                );
                seen.borrow().contains(message)
            })
    })
    .await;
    assert!(
        failed,
        "no new router stopped with the message: {}",
        tail(&seen.borrow(), 40)
    );
    // The old routers keep answering the signed-in user meanwhile.
    for _ in 0..5 {
        let (status, items) = r.s.summaries(&ana.token, None).await;
        assert_eq!(status, 200);
        assert!(items.iter().any(|s| s == first), "{items:?}");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let ready_old = r
        .router_pods()
        .iter()
        .filter(|p| old.contains(&name(p)) && ready(p))
        .count();
    assert_eq!(
        ready_old, 2,
        "an old router stopped during the failed upgrade"
    );
    r.helm_ok(&["rollback", kind::RELEASE, "--wait", "--timeout", "10m"]);
    recalls(r, &ana.token, first).await;
}

/// Whether the routers' status says that launches are stopped, as the admin sees it.
async fn launches_stopped(r: &Release, admin: &User) -> Option<bool> {
    let a =
        r.s.call(
            reqwest::Method::GET,
            "/v1/admin/status",
            &admin.session,
            &[],
            None,
        )
        .await;
    (a.status == 200).then(|| a.json()["pool"]["launchesStopped"] == true)
}

/// `helm uninstall`, then in cluster mode waits until the users namespace is gone.
async fn uninstall(r: &Release) {
    r.helm_ok(&["uninstall", kind::RELEASE, "--wait", "--timeout", "10m"]);
    if r.mode == Mode::Cluster {
        let gone = eventually(Duration::from_secs(300), || async {
            r.kind.get(&["namespace", &r.users]).is_none()
        })
        .await;
        assert!(gone, "the users namespace is still there");
    }
}

/// Step 11.
async fn uninstall_and_reinstall(r: &Release, ana: &User, first: &str) {
    // Ana saves something new, which only her pod holds until it parks, and her pod is
    // still claimed when the uninstall hook starts (her client keeps it from idling).
    let last = "ana's last memory before the uninstall";
    saves(r, &ana.token, last).await;
    recalls(r, &ana.token, last).await;
    let alive = r.s.keep_alive(vec![ana.token.clone()]);
    let pod = r
        .claimed_pod(&ana.id)
        .expect("ana's pod is claimed when the uninstall starts");
    let pod = name(&pod);
    let follow = r.kind.spawn(&[
        "logs", "-f", "--tail=0", "-n", &r.users, &pod, "-c", "store",
    ]);
    uninstall(r).await;
    drop(alive);
    let mut follow = follow;
    let _ = follow.kill();
    let log = String::from_utf8_lossy(&follow.wait_with_output().unwrap().stdout).into_owned();
    assert!(
        log.contains("\"parking\""),
        "ana's pod {pod} did not park during the uninstall:\n{}",
        tail(&log, 40)
    );
    let left = r.user_pods();
    assert!(left.is_empty(), "user pods left: {left:?}");
    let secrets = r.kind.items(&["secrets", "-n", &r.users, "-l", USERS]);
    let names: Vec<_> = secrets
        .iter()
        .map(|s| s["metadata"]["name"].clone())
        .collect();
    assert!(names.is_empty(), "launch Secrets left: {names:?}");

    // The state database outlives the release, and so does the stop the uninstall hook
    // left there: routers that start over it launch nothing.
    r.install_with(&["--no-hooks"]);
    r.wait_ready().await;
    let admin = r.s.sign_in("admin").await;
    assert_eq!(launches_stopped(r, &admin).await, Some(true));
    for _ in 0..15 {
        let pods = r.user_pods();
        assert!(
            pods.is_empty(),
            "a user pod launched while launches are stopped: {pods:?}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    uninstall(r).await;

    // An install runs the hook that lifts the stop, so the new routers launch pods again,
    // and ana's memories come back, the last one too.
    r.install();
    r.wait_ready().await;
    let admin = r.s.sign_in("admin").await;
    assert_eq!(launches_stopped(r, &admin).await, Some(false));
    pool_pod(r).await;
    let token = Cred::Bearer(r.s.token("ana").await);
    recalls(r, &token, last).await;
    recalls(r, &token, first).await;
}
