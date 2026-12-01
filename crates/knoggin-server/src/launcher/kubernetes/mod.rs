// SPDX-License-Identifier: AGPL-3.0-only
//! `KubernetesLauncher`: one bare pod per user container, created straight through the
//! cluster's API by a small client of its own (no controller, no watch).
//!
//! The pod's shape is fixed here: one container `store`, user 65532, a read-only root, every
//! capability dropped, no volumes, no service account token, no DNS, no restarts. Its
//! launch secret sits in a Secret named like the pod, created after the pod and owned by it,
//! so the garbage collector removes it with the pod and the router needs only to create
//! Secrets. The build's spec is a small JSON document ([`LaunchSpec`]) that names the image
//! by digest, the size and the runtime class; a router checks it against its own settings
//! before it starts anything. Placement (node selector, tolerations, priority, pull secrets,
//! user namespaces) always comes from the running router's settings. No user identifier
//! goes into a name, label or annotation.

use std::collections::HashMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use knoggin_state::Clock;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ContainerEnv, ContainerInfo, ContainerSpec, LaunchError, LaunchHandle, Launcher};
use crate::settings::{CPU_MILLIS, KubernetesSettings};

mod client;
mod pod;
mod warnings;

pub use client::ApiServer;
use client::Kube;
use pod::{Node, Pod, PodList, changed, info, pod_name};
pub use warnings::report_start_warnings;

/// The pod's one container.
pub const CONTAINER_NAME: &str = "store";
/// The port a user container listens on.
pub const PORT: u16 = 8443;
/// The label that carries the Knoggin container ID.
pub const ID_LABEL: &str = "knoggin.dev/container-id";
/// The range of `memory_mib` in a launch spec. The pod's limit holds the model too, so the
/// least leaves a store budget above the model's reserve.
pub const MEMORY_MIB: RangeInclusive<u64> = 1024..=65_536;
/// A pod's name is this and the container's UUID; it is also the launch handle.
const NAME_PREFIX: &str = "knoggin-user-";
/// The one key of a pod's launch Secret.
const SECRET_KEY: &str = "launch_secret";
/// The user and group the image runs as.
const USER: u32 = 65_532;
/// Seconds a stopped pod has to park and exit.
const GRACE_SECONDS: u64 = 120;
/// Pods per page of a listing.
const PAGE: &str = "500";
/// An ended pod is deleted this long after its container finished.
const KEEP_ENDED_MS: i64 = 10 * 60 * 1000;
/// The least time between two tidy-ups by one router.
const TIDY_EVERY_MS: i64 = 30_000;
/// How long a node's draining mark is kept.
const NODE_CACHE_MS: i64 = 30_000;

/// What a build's spec says to start on Kubernetes. Its text is canonical JSON (the fields
/// in this order, no spaces), so the same settings always give the same spec, and a change
/// of image, size or runtime rolls the pool through the usual rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchSpec {
    /// The form's version, 1.
    pub v: u32,
    /// `<repository>@sha256:<64 hex digits>`.
    pub image: String,
    /// The memory request and limit.
    pub memory_mib: u64,
    /// The CPU reserved, in thousandths.
    pub cpu_request_millis: u32,
    /// The CPU cap, in thousandths.
    pub cpu_limit_millis: u32,
    /// The RuntimeClass; empty for the cluster's default runtime.
    pub runtime_class: String,
}

impl LaunchSpec {
    /// The launch spec of a router's own settings.
    pub fn new(settings: &KubernetesSettings, memory_mib: u64, runtime_class: &str) -> Self {
        Self {
            v: 1,
            image: settings.image.clone(),
            memory_mib,
            cpu_request_millis: settings.cpu_request_millis,
            cpu_limit_millis: settings.cpu_limit_millis,
            runtime_class: runtime_class.to_owned(),
        }
    }

    /// Reads `text` and returns it only if a router with this image repository and runtime
    /// class may start it: version 1, an image of `repository` by digest, sizes in range and
    /// the same runtime class. So a write to the state database cannot make a router run
    /// another image or leave the sandbox.
    pub fn parse(text: &str, repository: &str, runtime_class: &str) -> Option<Self> {
        let spec: Self = serde_json::from_str(text).ok()?;
        (spec.v == 1
            && image_repository(&spec.image) == Some(repository)
            && MEMORY_MIB.contains(&spec.memory_mib)
            && CPU_MILLIS.contains(&spec.cpu_request_millis)
            && CPU_MILLIS.contains(&spec.cpu_limit_millis)
            && spec.cpu_request_millis <= spec.cpu_limit_millis
            && spec.runtime_class == runtime_class)
            .then_some(spec)
    }
}

impl fmt::Display for LaunchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A struct of strings and numbers always serializes.
        f.write_str(&serde_json::to_string(self).map_err(|_| fmt::Error)?)
    }
}

/// The repository of `<repository>@sha256:<64 lower-case hex digits>`; `None` for any other
/// form, such as a tag.
pub fn image_repository(image: &str) -> Option<&str> {
    let (repository, digest) = image.split_once("@sha256:")?;
    (!repository.is_empty()
        && repository
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'@')
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(repository)
}

/// `containers.runtime` as a RuntimeClass name: empty (the cluster's default runtime) or a
/// DNS label.
pub fn check_runtime_class(runtime: &str) -> Result<(), String> {
    if runtime.is_empty() || dns_label(runtime) {
        return Ok(());
    }
    Err(format!(
        "containers.runtime: {runtime:?} is not a RuntimeClass name (a DNS label: up to 63 of \
         a-z, 0-9 and '-', starting and ending with a letter or digit)"
    ))
}

/// Why the router must not start, from the trial pod at start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DryRunError {
    /// The API server did not answer, or not yet; another try may work.
    #[error("the cluster API cannot be reached")]
    Unavailable,
    /// The cluster refused or rewrote the pod; the text says what to change.
    #[error("{0}")]
    Refused(String),
}

/// The launcher on Kubernetes.
#[derive(Clone)]
pub struct KubernetesLauncher(Arc<Inner>);

struct Inner {
    kube: Kube,
    settings: KubernetesSettings,
    /// The repository of `settings.image`.
    repository: String,
    /// This router's own launch spec.
    own: LaunchSpec,
    /// Adds `KNOGGIN_TEST_MODE=1` to every pod.
    test_mode: bool,
    clock: Clock,
    /// When the last tidy-up started, in milliseconds.
    last_tidy: AtomicI64,
    /// Per node: when it was read and whether it was draining.
    nodes: Mutex<HashMap<String, (i64, bool)>>,
    /// A refused node read was logged.
    node_refusal_logged: AtomicBool,
}

impl fmt::Debug for KubernetesLauncher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KubernetesLauncher")
            .field("namespace", &self.0.settings.namespace)
            .field("own", &self.0.own)
            .finish_non_exhaustive()
    }
}

impl KubernetesLauncher {
    /// A launcher for `launcher.kubernetes.*`, with `containers.memory_mib` and
    /// `containers.runtime` for its own launch spec. `test_mode` is passed on to every pod.
    pub fn new(
        api: ApiServer,
        settings: KubernetesSettings,
        memory_mib: u64,
        runtime: &str,
        test_mode: bool,
        clock: Clock,
    ) -> Result<Self, String> {
        settings.validate()?;
        check_runtime_class(runtime)?;
        let repository = image_repository(&settings.image)
            .unwrap_or_default()
            .to_owned();
        let own = LaunchSpec::new(&settings, memory_mib, runtime);
        if LaunchSpec::parse(&own.to_string(), &repository, runtime).is_none() {
            return Err(format!(
                "containers.memory_mib must be between {} and {} on Kubernetes: a user pod's \
                 limit holds the model's {} MiB too, and {} MiB is the least that leaves its \
                 memories a working budget",
                MEMORY_MIB.start(),
                MEMORY_MIB.end(),
                crate::settings::MODEL_RESERVE_BYTES / (1024 * 1024),
                MEMORY_MIB.start()
            ));
        }
        Ok(Self(Arc::new(Inner {
            kube: Kube::new(api)?,
            settings,
            repository,
            own,
            test_mode,
            clock,
            last_tidy: AtomicI64::new(i64::MIN),
            nodes: Mutex::new(HashMap::new()),
            node_refusal_logged: AtomicBool::new(false),
        })))
    }

    /// The launch spec of this router's settings: the build's spec it records.
    pub fn own_spec(&self) -> String {
        self.0.own.to_string()
    }

    /// Creates, with `dryRun=All`, the pod this router would launch with `env` under a new
    /// container ID and no Secret: admission runs in full and nothing is stored. The router
    /// refuses to start when the cluster refuses the pod or changes a field that matters.
    /// A full namespace only warns, so a restart works while it is full.
    pub async fn dry_run(&self, env: &ContainerEnv) -> Result<(), DryRunError> {
        let inner = &self.0;
        let ns = &inner.settings.namespace;
        let id = Uuid::now_v7();
        let spec = ContainerSpec {
            container_id: id,
            spec: String::new(),
            env: ContainerEnv {
                container_id: id,
                ..env.clone()
            },
        };
        let sent = inner.pod(&spec, &inner.own);
        let (status, body) = inner
            .kube
            .call(
                Method::POST,
                &inner.path("pods"),
                &[("dryRun", "All")],
                Some(&sent),
            )
            .await
            .map_err(|_| DryRunError::Unavailable)?;
        if !ok(status) {
            let message = message(&body);
            if status == 403 && message.contains("exceeded quota") {
                tracing::warn!(
                    kind = "kubernetes",
                    namespace = %ns,
                    "the users namespace is full; the trial user pod could not be checked"
                );
                return Ok(());
            }
            if matches!(status, 401 | 429) || status >= 500 {
                return Err(DryRunError::Unavailable);
            }
            let mut text =
                format!("the cluster refused a trial user pod in namespace {ns}: {message}");
            let runtime = &inner.own.runtime_class;
            if !runtime.is_empty()
                && message.contains("RuntimeClass")
                && message.contains("not found")
            {
                text.push_str(&format!(
                    "\ncontainers.runtime = \"{runtime}\" names a RuntimeClass this cluster does \
                     not have. Install it, or remove the setting to use the cluster's default \
                     runtime."
                ));
            }
            return Err(DryRunError::Refused(text));
        }
        let got: Value = serde_json::from_slice(&body).map_err(|_| DryRunError::Unavailable)?;
        match changed(&sent, &got, inner.own.memory_mib) {
            Some(field) => Err(DryRunError::Refused(format!(
                "the cluster changed the trial user pod in namespace {ns} ({field}). Something \
                 rewrites pods there, for example a sidecar injector. Exclude that namespace \
                 from it."
            ))),
            None => Ok(()),
        }
    }

    /// Deletes, in a task of its own, every ended pod whose container finished more than
    /// 10 minutes ago; at most once every 30 seconds. Deletes are idempotent, so it does not
    /// matter which router runs them.
    fn tidy(&self, pods: &[Pod]) {
        let inner = &self.0;
        let now = (inner.clock)();
        let last = inner.last_tidy.load(Ordering::Relaxed);
        if now.saturating_sub(last) < TIDY_EVERY_MS
            || inner
                .last_tidy
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let due: Vec<String> = pods
            .iter()
            .filter(|p| {
                p.ended_at()
                    .is_some_and(|t| now.saturating_sub(t.millis()) > KEEP_ENDED_MS)
            })
            .map(|p| p.metadata.name.clone())
            .collect();
        if due.is_empty() {
            return;
        }
        let inner = inner.clone();
        tokio::spawn(async move {
            for name in due {
                match inner.remove_pod(&name).await {
                    Ok(()) | Err(LaunchError::NotFound) => {}
                    Err(e) => {
                        tracing::warn!(kind = "kubernetes", pod = %name, error = %e, "an ended user pod could not be deleted")
                    }
                }
            }
        });
    }
}

impl Inner {
    /// `/api/v1/namespaces/<namespace>/<rest>`.
    fn path(&self, rest: &str) -> String {
        format!("/api/v1/namespaces/{}/{rest}", self.settings.namespace)
    }

    /// A refused call as a `LaunchError`; the API's message goes to the log only.
    fn refused(&self, what: &str, status: u16, body: &[u8]) -> LaunchError {
        let message = message(body);
        tracing::warn!(kind = "kubernetes", status, api_message = %message, "the cluster refused to {what}");
        refusal(status, &message)
    }

    /// Deletes a pod with time to park.
    async fn remove_pod(&self, name: &str) -> Result<(), LaunchError> {
        let (status, body) = self
            .kube
            .call(
                Method::DELETE,
                &self.path(&format!("pods/{name}")),
                &[],
                Some(&json!({"gracePeriodSeconds": GRACE_SECONDS})),
            )
            .await?;
        match status {
            200..=299 => Ok(()),
            404 => Err(LaunchError::NotFound),
            _ => Err(self.refused("delete a user pod", status, &body)),
        }
    }

    /// Every user pod of this instance, page by page.
    async fn pods(&self) -> Result<Vec<Pod>, LaunchError> {
        let selector = format!(
            "app.kubernetes.io/name=knoggin,app.kubernetes.io/instance={},app.kubernetes.io/component=user",
            self.settings.instance
        );
        let mut pods = Vec::new();
        let mut next = String::new();
        loop {
            let mut query = vec![("labelSelector", selector.as_str()), ("limit", PAGE)];
            if !next.is_empty() {
                query.push(("continue", next.as_str()));
            }
            let (status, body) = self
                .kube
                .call(Method::GET, &self.path("pods"), &query, None)
                .await?;
            if !ok(status) {
                return Err(self.refused("list user pods", status, &body));
            }
            let page: PodList =
                serde_json::from_slice(&body).map_err(|_| LaunchError::Unavailable)?;
            pods.extend(page.items);
            match page.metadata.next {
                Some(token) if !token.is_empty() => next = token,
                _ => return Ok(pods),
            }
        }
    }

    /// The facts of these pods, with their nodes' draining marks when nodes may be read.
    async fn infos(&self, pods: &[Pod]) -> Vec<ContainerInfo> {
        let mut infos: Vec<ContainerInfo> = pods.iter().filter_map(info).collect();
        if self.settings.read_nodes {
            for i in &mut infos {
                if let Some(node) = i.host.clone()
                    && !i.draining
                {
                    i.draining = self.node_draining(&node).await;
                }
            }
        }
        infos
    }

    /// Whether `node` is cordoned or marked for removal, cached 30 seconds. A refused read
    /// is logged once and counts as not draining.
    async fn node_draining(&self, node: &str) -> bool {
        let now = (self.clock)();
        let cached = crate::lock(&self.nodes).get(node).copied();
        if let Some((at, draining)) = cached
            && now.saturating_sub(at) < NODE_CACHE_MS
        {
            return draining;
        }
        let draining = match self
            .kube
            .call(Method::GET, &format!("/api/v1/nodes/{node}"), &[], None)
            .await
        {
            Ok((status, body)) if ok(status) => {
                serde_json::from_slice::<Node>(&body).is_ok_and(|n| n.draining())
            }
            Ok((403, _)) => {
                if !self.node_refusal_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        kind = "kubernetes",
                        "the router may not read nodes, so it cannot see a drain coming; turn \
                         launcher.kubernetes.read_nodes off or give it the right"
                    );
                }
                false
            }
            _ => false,
        };
        let mut nodes = crate::lock(&self.nodes);
        nodes.retain(|_, (at, _)| now.saturating_sub(*at) < NODE_CACHE_MS);
        nodes.insert(node.to_owned(), (now, draining));
        draining
    }
}

#[async_trait]
impl Launcher for KubernetesLauncher {
    async fn launch(&self, spec: &ContainerSpec) -> Result<LaunchHandle, LaunchError> {
        let inner = &self.0;
        let launch = LaunchSpec::parse(&spec.spec, &inner.repository, &inner.own.runtime_class)
            .ok_or(LaunchError::Refused(
                "the launch spec is not this launcher's",
            ))?;
        let name = pod_name(spec.container_id);
        let (status, body) = inner
            .kube
            .call(
                Method::POST,
                &inner.path("pods"),
                &[],
                Some(&inner.pod(spec, &launch)),
            )
            .await?;
        if !ok(status) {
            return Err(inner.refused("create a user pod", status, &body));
        }
        let uid = serde_json::from_slice::<Pod>(&body)
            .ok()
            .and_then(|p| p.metadata.uid)
            .filter(|u| !u.is_empty());
        // The Secret comes second so that it can name its owner.
        let failed = match uid {
            None => Some(LaunchError::Unavailable),
            Some(uid) => match inner
                .kube
                .call(
                    Method::POST,
                    &inner.path("secrets"),
                    &[],
                    Some(&inner.secret(spec, &uid)),
                )
                .await
            {
                Ok((status, _)) if ok(status) => None,
                Ok((status, body)) => Some(inner.refused("create a launch Secret", status, &body)),
                Err(e) => Some(e),
            },
        };
        if let Some(e) = failed {
            let _ = inner.remove_pod(&name).await;
            return Err(e);
        }
        Ok(LaunchHandle(name))
    }

    async fn describe(&self, handles: &[LaunchHandle]) -> Result<Vec<ContainerInfo>, LaunchError> {
        let inner = &self.0;
        let wanted: Vec<&str> = handles
            .iter()
            .map(|h| h.0.as_str())
            .filter(|h| is_pod_name(h))
            .collect();
        let pods = match wanted.as_slice() {
            [] => return Ok(Vec::new()),
            [one] => {
                let (status, body) = inner
                    .kube
                    .call(Method::GET, &inner.path(&format!("pods/{one}")), &[], None)
                    .await?;
                match status {
                    200..=299 => {
                        vec![serde_json::from_slice(&body).map_err(|_| LaunchError::Unavailable)?]
                    }
                    404 => Vec::new(),
                    _ => return Err(inner.refused("read a user pod", status, &body)),
                }
            }
            _ => inner
                .pods()
                .await?
                .into_iter()
                .filter(|p| wanted.contains(&p.metadata.name.as_str()))
                .collect(),
        };
        Ok(inner.infos(&pods).await)
    }

    async fn list(&self) -> Result<Vec<ContainerInfo>, LaunchError> {
        let pods = self.0.pods().await?;
        // In a task of its own: `list` is on the request path.
        self.tidy(&pods);
        Ok(self.0.infos(&pods).await)
    }

    async fn stop(&self, handle: &LaunchHandle, _reason: &str) -> Result<(), LaunchError> {
        if !is_pod_name(&handle.0) {
            return Err(LaunchError::NotFound);
        }
        self.0.remove_pod(&handle.0).await
    }
}

/// Whether `name` is exactly a pod name this launcher makes, so it is safe in a path.
fn is_pod_name(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX)
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| pod_name(id) == name)
}

/// Up to 63 of `a-z`, `0-9` and `-`, starting and ending with a letter or digit.
fn dns_label(name: &str) -> bool {
    name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn ok(status: u16) -> bool {
    (200..300).contains(&status)
}

/// What a refused call means. The API's own message is never part of it.
fn refusal(status: u16, message: &str) -> LaunchError {
    match status {
        403 if message.contains("exceeded quota") => {
            LaunchError::Refused("the users namespace is full")
        }
        403 => LaunchError::Refused("the router may not create pods there"),
        404 => LaunchError::Refused("the users namespace does not exist"),
        400 | 409 | 422 => LaunchError::Refused("the cluster refused the pod"),
        _ => LaunchError::Unavailable,
    }
}

/// The `message` of an API `Status` answer, for the log.
fn message(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Status {
        #[serde(default)]
        message: String,
    }
    serde_json::from_slice::<Status>(body)
        .map(|s| s.message)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_pod_names_are_handles() {
        let id = Uuid::now_v7();
        assert!(is_pod_name(&pod_name(id)));
        for bad in [
            format!("knoggin-user-{}", id.simple()),
            format!("knoggin-user-{}", id.hyphenated()).to_uppercase(),
            format!("knoggin-user-{}/x", id.hyphenated()),
            "knoggin-user-".into(),
            id.hyphenated().to_string(),
        ] {
            assert!(!is_pod_name(&bad), "{bad}");
        }
    }

    #[test]
    fn runtime_class_names_are_dns_labels() {
        for good in ["gvisor", "kata-qemu", "a", "x1"] {
            assert!(dns_label(good), "{good}");
        }
        for bad in ["-a", "a-", "Gvisor", "a.b", "a_b", &"a".repeat(64)] {
            assert!(!dns_label(bad), "{bad}");
        }
    }
}
