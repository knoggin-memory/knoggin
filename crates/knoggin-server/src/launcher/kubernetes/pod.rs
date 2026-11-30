// SPDX-License-Identifier: AGPL-3.0-only
//! The pod and its launch Secret as the launcher sends them, how a pod the API lists maps to
//! a container's facts, and how the trial pod's echo is compared.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};

use knoggin_core::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    CONTAINER_NAME, GRACE_SECONDS, ID_LABEL, Inner, LaunchSpec, NAME_PREFIX, PORT, SECRET_KEY, USER,
};
use crate::launcher::{
    ContainerInfo, ContainerSpec, EndReason, Ended, LaunchHandle, RunState, env_names,
};

impl Inner {
    /// The labels of a user pod and its Secret.
    pub(super) fn labels(&self, id: Uuid) -> Value {
        json!({
            "app.kubernetes.io/name": "knoggin",
            "app.kubernetes.io/instance": self.settings.instance,
            "app.kubernetes.io/component": "user",
            ID_LABEL: id.hyphenated().to_string(),
        })
    }

    /// The pod for `spec`, started as `launch`.
    pub(super) fn pod(&self, spec: &ContainerSpec, launch: &LaunchSpec) -> Value {
        let s = &self.settings;
        let name = pod_name(spec.container_id);
        let mut env: Vec<Value> = spec
            .env
            .to_vars()
            .iter()
            .map(|(n, v)| {
                if *n == env_names::LAUNCH_SECRET {
                    json!({"name": n, "valueFrom": {"secretKeyRef": {"name": name, "key": SECRET_KEY}}})
                } else {
                    json!({"name": n, "value": v.as_str()})
                }
            })
            .collect();
        if self.test_mode {
            env.push(json!({"name": "KNOGGIN_TEST_MODE", "value": "1"}));
        }
        let cpu = |m: u32| format!("{m}m");
        let memory = format!("{}Mi", launch.memory_mib);
        let mut pod = json!({
            "restartPolicy": "Never",
            "terminationGracePeriodSeconds": GRACE_SECONDS,
            "serviceAccountName": s.service_account,
            "automountServiceAccountToken": false,
            "enableServiceLinks": false,
            "dnsPolicy": "None",
            "dnsConfig": {"nameservers": ["127.0.0.1"]},
            "securityContext": {
                "runAsNonRoot": true,
                "runAsUser": USER,
                "runAsGroup": USER,
                "seccompProfile": {"type": "RuntimeDefault"},
            },
            "containers": [{
                "name": CONTAINER_NAME,
                "image": launch.image,
                "imagePullPolicy": "IfNotPresent",
                "args": ["serve"],
                "env": env,
                "ports": [{"name": "link", "containerPort": PORT, "protocol": "TCP"}],
                "terminationMessagePolicy": "File",
                "resources": {
                    "requests": {"cpu": cpu(launch.cpu_request_millis), "memory": memory},
                    "limits": {"cpu": cpu(launch.cpu_limit_millis), "memory": memory},
                },
                "securityContext": {
                    "privileged": false,
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": {"drop": ["ALL"]},
                },
            }],
        });
        if let Some(fields) = pod.as_object_mut() {
            let mut put = |key: &str, value: Value| fields.insert(key.to_owned(), value);
            if !launch.runtime_class.is_empty() {
                put("runtimeClassName", json!(launch.runtime_class));
            }
            if let Some(class) = s.priority_class.as_ref().filter(|c| !c.is_empty()) {
                put("priorityClassName", json!(class));
            }
            if !s.node_selector.is_empty() {
                let labels: Map<String, Value> = s
                    .node_selector
                    .iter()
                    .map(|l| (l.key.clone(), json!(l.value)))
                    .collect();
                put("nodeSelector", Value::Object(labels));
            }
            if !s.tolerations.is_empty() {
                let tolerations = s.tolerations.iter().map(|t| match &t.value {
                    Some(value) => json!({"key": t.key, "operator": "Equal", "value": value, "effect": t.effect}),
                    None => json!({"key": t.key, "operator": "Exists", "effect": t.effect}),
                });
                put("tolerations", tolerations.collect());
            }
            if !s.image_pull_secrets.is_empty() {
                let secrets = s.image_pull_secrets.iter().map(|n| json!({"name": n}));
                put("imagePullSecrets", secrets.collect());
            }
            if !s.host_users {
                put("hostUsers", json!(false));
            }
        }
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name,
                "labels": self.labels(spec.container_id),
                "annotations": {
                    // A pod with no controller otherwise blocks a node's scale-down.
                    "cluster-autoscaler.kubernetes.io/safe-to-evict": "true",
                    // A mesh proxy breaks the pinned link and the broker's address check.
                    "sidecar.istio.io/inject": "false",
                    "linkerd.io/inject": "disabled",
                },
            },
            "spec": pod,
        })
    }

    /// The launch Secret of `spec`'s pod: immutable, owned by the pod `uid`, one key.
    pub(super) fn secret(&self, spec: &ContainerSpec, uid: &str) -> Value {
        let name = pod_name(spec.container_id);
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": name,
                "labels": self.labels(spec.container_id),
                "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": name, "uid": uid}],
            },
            "type": "Opaque",
            "immutable": true,
            "stringData": {SECRET_KEY: spec.env.launch_secret.to_hex().as_str()},
        })
    }
}

/// `knoggin-user-<container uuid>`.
pub(super) fn pod_name(id: Uuid) -> String {
    format!("{NAME_PREFIX}{}", id.hyphenated())
}

/// The first field that matters which the cluster changed in the echo of the trial pod.
/// Fields that were not sent (default tolerations, a priority, a CPU value a cluster
/// rewrites) are not compared, except that the container may neither override a security
/// setting sent for the whole pod nor add a capability.
pub(super) fn changed(sent: &Value, got: &Value, memory_mib: u64) -> Option<String> {
    let present = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
    let (sent_pod, got_pod) = (&sent["spec"], &got["spec"]);
    if got_pod["containers"].as_array().map_or(0, Vec::len) != 1 {
        return Some("containers".into());
    }
    if present(&got_pod["initContainers"]) {
        return Some("initContainers".into());
    }
    if present(&got_pod["volumes"]) {
        return Some("volumes".into());
    }
    let (sent_c, got_c) = (&sent_pod["containers"][0], &got_pod["containers"][0]);
    if got_c["env"] != sent_c["env"] {
        return Some("env".into());
    }
    if present(&got_c["envFrom"]) {
        return Some("envFrom".into());
    }
    if got_c["image"] != sent_c["image"] {
        return Some("image".into());
    }
    for key in [
        "runtimeClassName",
        "dnsPolicy",
        "automountServiceAccountToken",
    ] {
        if got_pod[key] != sent_pod[key] {
            return Some(key.into());
        }
    }
    let (sent_pod_sc, got_sc) = (&sent_pod["securityContext"], &got_c["securityContext"]);
    let at = "containers[0].securityContext";
    let security = drift("securityContext", sent_pod_sc, &got_pod["securityContext"])
        .or_else(|| drift(at, &sent_c["securityContext"], got_sc))
        // The container's own value wins over the pod's, so the pod's must hold there too.
        .or_else(|| {
            sent_pod_sc.as_object()?.iter().find_map(|(k, v)| {
                let own = &got_sc[k.as_str()];
                if own.is_null() {
                    None
                } else {
                    drift(&format!("{at}.{k}"), v, own)
                }
            })
        })
        .or_else(|| {
            present(&got_sc["capabilities"]["add"]).then(|| format!("{at}.capabilities.add"))
        });
    if security.is_some() {
        return security;
    }
    for which in ["requests", "limits"] {
        if memory_bytes(&got_c["resources"][which]["memory"]) != Some(memory_mib << 20) {
            return Some(format!("resources.{which}.memory"));
        }
    }
    None
}

/// The first field under `sent` that `got` gives another value; extra fields are ignored.
fn drift(at: &str, sent: &Value, got: &Value) -> Option<String> {
    match sent {
        Value::Object(fields) => fields
            .iter()
            .find_map(|(k, v)| drift(&format!("{at}.{k}"), v, &got[k.as_str()])),
        _ => (sent != got).then(|| at.to_owned()),
    }
}

/// The bytes of a memory quantity as the API writes it back (`1536Mi`, `1Gi`, `2147483648`);
/// `None` for any other form.
fn memory_bytes(quantity: &Value) -> Option<u64> {
    let text = quantity.as_str()?;
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = text.split_at(digits);
    let unit: u64 = match suffix {
        "" => 1,
        "Ki" => 1 << 10,
        "Mi" => 1 << 20,
        "Gi" => 1 << 30,
        "Ti" => 1 << 40,
        "k" => 1_000,
        "M" => 1_000_000,
        "G" => 1_000_000_000,
        "T" => 1_000_000_000_000,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// The facts of one pod; `None` when it is not known whether it runs (phase `Unknown`, or
/// `Ready` turned `False` while it ran, as when its node is lost).
pub(super) fn info(pod: &Pod) -> Option<ContainerInfo> {
    let status = &pod.status;
    let store = status
        .container_statuses
        .iter()
        .find(|c| c.name == CONTAINER_NAME);
    let running = store.and_then(|c| c.state.running.as_ref());
    let terminated = store.and_then(|c| c.state.terminated.as_ref());
    let deleting = pod.metadata.deletion_timestamp.is_some();
    let not_ready = status
        .conditions
        .iter()
        .any(|c| c.kind == "Ready" && c.status == "False");
    let state = if pod.ended() {
        RunState::Ended
    } else {
        match status.phase.as_str() {
            "Pending" => RunState::Pending,
            // Its node was lost, even while it was being deleted: with no readiness probe, a
            // pod that parks stays ready until its container exits.
            "Running" if not_ready => return None,
            // This includes a pod being deleted while it parks.
            "Running" if running.is_some() => RunState::Running,
            "Running" => RunState::Pending,
            _ => return None,
        }
    };
    let ended = (state == RunState::Ended).then(|| Ended {
        reason: if terminated.and_then(|t| t.reason.as_deref()) == Some("OOMKilled") {
            EndReason::Memory
        } else if deleting
            || matches!(
                status.reason.as_deref(),
                Some("Evicted" | "DeadlineExceeded")
            )
        {
            EndReason::Stopped
        } else {
            EndReason::Exited
        },
        exit_code: terminated.and_then(|t| t.exit_code),
    });
    Some(ContainerInfo {
        handle: LaunchHandle(pod.metadata.name.clone()),
        container_id: pod
            .metadata
            .labels
            .get(ID_LABEL)
            .and_then(|v| Uuid::parse_str(v).ok()),
        state,
        address: status
            .pod_ips
            .iter()
            .find_map(|p| p.ip.parse::<Ipv4Addr>().ok())
            .map(|ip| SocketAddrV4::new(ip, PORT)),
        host: pod.spec.node_name.clone(),
        draining: status
            .conditions
            .iter()
            .any(|c| c.kind == "DisruptionTarget" && c.status == "True"),
        started_at: running
            .and_then(|r| r.started_at.as_deref())
            .or_else(|| terminated.and_then(|t| t.started_at.as_deref()))
            .and_then(|t| Timestamp::parse_rfc3339(t).ok()),
        ended,
    })
}

// The few fields of the API's answers the launcher reads; everything else is ignored.

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct PodList {
    pub(super) metadata: ListMeta,
    pub(super) items: Vec<Pod>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ListMeta {
    #[serde(rename = "continue")]
    pub(super) next: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Pod {
    pub(super) metadata: Meta,
    spec: PodSpec,
    status: PodStatus,
}

impl Pod {
    /// The phase is `Succeeded` or `Failed`, or the container has ended.
    fn ended(&self) -> bool {
        matches!(self.status.phase.as_str(), "Succeeded" | "Failed")
            || self.store().is_some_and(|c| c.state.terminated.is_some())
    }

    fn store(&self) -> Option<&ContainerStatus> {
        self.status
            .container_statuses
            .iter()
            .find(|c| c.name == CONTAINER_NAME)
    }

    /// For an ended pod: when its container finished, else when the pod was made.
    pub(super) fn ended_at(&self) -> Option<Timestamp> {
        if !self.ended() {
            return None;
        }
        self.store()
            .and_then(|c| c.state.terminated.as_ref())
            .and_then(|t| t.finished_at.as_deref())
            .or(self.metadata.creation_timestamp.as_deref())
            .and_then(|t| Timestamp::parse_rfc3339(t).ok())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Meta {
    pub(super) name: String,
    pub(super) uid: Option<String>,
    labels: BTreeMap<String, String>,
    deletion_timestamp: Option<String>,
    creation_timestamp: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PodSpec {
    node_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PodStatus {
    phase: String,
    reason: Option<String>,
    #[serde(rename = "podIPs")]
    pod_ips: Vec<PodIp>,
    conditions: Vec<Condition>,
    container_statuses: Vec<ContainerStatus>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PodIp {
    ip: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Condition {
    #[serde(rename = "type")]
    kind: String,
    status: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ContainerStatus {
    name: String,
    state: ContainerState,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ContainerState {
    running: Option<Running>,
    terminated: Option<Terminated>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Running {
    started_at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Terminated {
    exit_code: Option<i64>,
    reason: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Node {
    spec: NodeSpec,
}

impl Node {
    /// Cordoned, or marked for removal by the cluster autoscaler or Karpenter.
    pub(super) fn draining(&self) -> bool {
        self.spec.unschedulable
            || self.spec.taints.iter().any(|t| {
                matches!(
                    t.key.as_str(),
                    "ToBeDeletedByClusterAutoscaler" | "karpenter.sh/disrupted"
                )
            })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NodeSpec {
    unschedulable: bool,
    taints: Vec<Taint>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Taint {
    key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_quantities_as_the_api_writes_them() {
        for (text, bytes) in [
            ("1536Mi", Some(1536 << 20)),
            ("1Gi", Some(1 << 30)),
            ("2147483648", Some(2_147_483_648)),
            ("1G", Some(1_000_000_000)),
            ("1.5Gi", None),
            ("1536mi", None),
            ("", None),
        ] {
            assert_eq!(memory_bytes(&json!(text)), bytes, "{text}");
        }
        assert_eq!(memory_bytes(&json!(1536)), None);
    }
}
