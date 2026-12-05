# Deploy on Kubernetes

Knoggin runs on a Kubernetes cluster from a Helm chart. This page says what the chart makes, what the cluster must give, and what the settings and admin commands do. The chart, its values and its install steps are in its own repository: [knoggin-memory/helm-charts](https://github.com/knoggin-memory/helm-charts). Follow its README to install, then run `helm test`. Before you install, verify the signed chart and its build attestation with the commands in the [chart's Verify section](https://github.com/knoggin-memory/helm-charts/blob/main/charts/knoggin/README.md#verify). The image the chart names is signed by the Knoggin repository, and the same README gives that command.

## What you get

- The routers, as a Deployment behind a Service. They hold the public API and the sign-in.
- A lifecycle CronJob (every 10 minutes by default) that tidies the state and the bucket.
- One pod per user container. A router starts it when a user needs one, and it ends after it parks. It has no service account rights, no disk and no network except the routers.

The state database, the key and the bucket are outside the chart: Postgres or DynamoDB, a key file or a key service, and an S3-compatible or Google Cloud Storage bucket.

## Two ways to install

| | Cluster install (default) | One-namespace install |
| --- | --- | --- |
| Who installs | A cluster admin | Anyone with the built-in `admin` role in one namespace |
| Where user pods run | A separate users namespace the chart creates | The release namespace |
| Cluster-wide objects | The users namespace, an admission policy and its binding | None |
| Pod Security | The chart labels the users namespace `restricted` | Whoever owns the namespace sets the labels (the chart README gives the command) |
| Admission policy | Pins the shape of every user pod | None. The router builds the same pod shape and checks it when it starts |
| Pod quota | The users namespace caps pods at `containers.max` plus 3 | None. `containers.max` in the router is the bound |
| Network rules | Deny everything in the users namespace, then allow user pods and routers to meet on port 8443 | The same rules for user pods and routers, chosen by label. No deny for the rest of the namespace, because other workloads may live there |
| Node reads | Optional | Not available |
| Uninstall | Parks every user, then Helm deletes the users namespace | Parks every user, then deletes every user pod |

Use the one-namespace install when you are given one namespace and cannot create cluster-wide objects. It is as fenced as one namespace allows, and less than the cluster install. It gives up:

- Launch secrets and the router's own Secret live in one namespace. Anyone who can create pods or read Secrets there can read every key.
- No admission policy. A pod made by someone else with a user pod's labels gets the user pod's network rules, and a pod with the router's labels counts as a router for those rules.
- No pod quota as a backstop.
- Pod Security holds only if the namespace owner sets the labels.

## What the cluster must give

- **A network plugin that enforces NetworkPolicy.** Calico, Cilium, GKE Dataplane V2, or the EKS plugin with network policy turned on (strict mode is recommended). Flannel alone does not enforce it.
- **No service-mesh injection** in the namespace where user pods run, and no address masquerading between user pods and routers.
- **Kubernetes 1.33 or newer**, and IPv4 pod addresses.
- **Node settings Knoggin cannot set per pod:** a process limit (`podPidsLimit`), swap off or `NoSwap`, and log rotation.
- **Encryption of Secrets at rest** in the cluster. Launch secrets and the router's Secret are Kubernetes Secrets.

## Sandbox

User pods use the cluster's default runtime unless you name a RuntimeClass. Set `users.runtimeClassName` in the chart to `gvisor` or a Kata class for a stronger wall. The router refuses to start if the class does not exist.

## The isolation warning

Each user container checks its own network when it starts. It tries to connect to the cluster API and to the cloud metadata address `169.254.169.254`, and it checks whether its memory limit allows swap. Each check that fails is a warning:

| Warning (`check`) | Meaning |
| --- | --- |
| `cluster_api_reachable` | A user container can reach the cluster API. NetworkPolicy is not enforced in the namespace |
| `metadata_reachable` | A user container can reach the cloud metadata address. NetworkPolicy is not enforced in the namespace |
| `swap_enabled` | A user container may swap. Memory requests equal limits, so the kubelet should not allow it; check the node's swap settings |

A pod may be open for a moment while its policies land, so the container tries again once a second, for up to 10 seconds, while an address is reachable. On a cluster that enforces policy this costs about a second. On one that does not, each pod start takes about 10 seconds longer.

For each warning the router adds one to the counter `knoggin_isolation_warnings_total{check="<name>"}` and logs a `warn` line with kind `isolation_not_enforced`, at most once every 10 minutes per check. The container logs one line of its own as well.

Knoggin keeps running. The warnings refuse nothing and do not stop a launch. `helm test` is the full check: it runs a probe pod under the same network rules and fails when one is not enforced. Run it after every install and upgrade. A good alert is any increase of `knoggin_isolation_warnings_total`.

## Who can read what

- **`get secrets` or `pods/exec` in the users namespace** exposes the launch secrets of the pods there, so a person with either can act as a running user container.
- **The same rights in the release namespace** expose the state key, the internal certificate and, with `keys.provider = "key_file"`, the master key. With `keys.provider = "kms"` the master key stays in KMS, but whoever can run code as the router can have KMS unwrap any store's key.
- In a one-namespace install the two namespaces are the same one.

Give these rights to the operators who may read every memory, and to nobody else. [Security](security.md) says who is trusted.

## Settings

The chart sets these for you from its values. Set one by hand in the router's config file (`/etc/knoggin/config.toml`, or the path in `KNOGGIN_CONFIG`; the chart mounts its ConfigMap there), or as `KNOGGIN_<SECTION>__<KEY>` (for example `KNOGGIN_LAUNCHER__KUBERNETES__NAMESPACE`). A setting the chart has no value for goes in `router.extraEnv` and `lifecycle.extraEnv`.

| Setting | Default | Notes |
| --- | --- | --- |
| `launcher.kind` | | `"kubernetes"` runs user containers as pods |
| `launcher.kubernetes.namespace` | required | Where user pods run |
| `launcher.kubernetes.instance` | `knoggin` | The instance label. Two installs can share a namespace if their instances differ |
| `launcher.kubernetes.image` | required | `<repository>@sha256:<64 hex digits>` |
| `launcher.kubernetes.service_account` | `knoggin-user` | The account user pods run as. It has no rights |
| `launcher.kubernetes.cpu_request_millis` | 100 | 10 to 16000 |
| `launcher.kubernetes.cpu_limit_millis` | 1000 | 10 to 16000, at least the request |
| `launcher.kubernetes.priority_class` | unset | A PriorityClass name |
| `launcher.kubernetes.node_selector` | `[]` | Items `key=value` |
| `launcher.kubernetes.tolerations` | `[]` | Items `key=value:Effect` or `key:Effect`. `Effect` is `NoSchedule`, `NoExecute` or `PreferNoSchedule` |
| `launcher.kubernetes.image_pull_secrets` | `[]` | Secret names in the users namespace |
| `launcher.kubernetes.host_users` | `true` | `false` runs pods in user namespaces. Needs Kubernetes 1.33 and a runtime that supports them |
| `launcher.kubernetes.read_nodes` | `false` | Lets the router read nodes. Needs a cluster-wide right |
| `containers.runtime` | empty | A RuntimeClass name (a DNS label). Empty means the cluster's default runtime |
| `limits.stored_bytes_per_user` | 268435456 | The most one person stores, 256 MiB. `0` turns the cap off; 1 to 1,048,575 is refused. Through `router.extraEnv` as `KNOGGIN_LIMITS__STORED_BYTES_PER_USER` ([Operations](operations.md#storage-per-account)) |
| `limits.stored_bytes_per_shared_app` | 268435456 | The same for each shared app, `KNOGGIN_LIMITS__STORED_BYTES_PER_SHARED_APP` |
| `limits.shared_apps_per_user` | 5 | Shared apps one person may own. `0` turns sharing off. `KNOGGIN_LIMITS__SHARED_APPS_PER_USER` ([Apps and keys](apps-and-keys.md#shared-apps)) |
| `limits.kept_snapshots_per_store` | 10 | Kept snapshots per store. `0` refuses new keeps; snapshots kept already stay kept. `KNOGGIN_LIMITS__KEPT_SNAPSHOTS_PER_STORE` |
| `containers.start_seconds` | 120 | 30 to 1800. How long a container may take from launch to ready. The chart sets 300, because a new node may have to join and the image be pulled. Holds on every launcher |
| `internal.router_url` | required | `https://<internal Service>.<namespace>.svc:8443`. How user pods reach the routers |

`containers.user_net_cidr` is ignored on Kubernetes. `containers.memory_mib` becomes both the memory request and the limit of a user pod, so it holds the model as well as the memories: 1,024 to 65,536 on Kubernetes. A router refuses any other value at start.

**Sign-in.** Say who may use Knoggin with `auth.allowedEmails` or `auth.allowedEmailDomains` in the chart. With both empty the routers do not start: `sign-in is on but nobody may use it: set auth.allowed_emails or auth.allowed_email_domains, or set auth.open_sign_up = true to give everyone your identity provider admits an account`. To give everyone your identity provider admits an account, set `auth.openSignUp: true` and leave both lists empty, since a list and open sign-up cannot both be set ([Sign-in](sign-in.md)).

**Refused when the config loads:**

- `launcher.kubernetes.namespace must be set`
- `launcher.kubernetes.image must be <repository>@sha256:<64 hex digits>`
- `launcher.kubernetes.cpu_limit_millis must be at least cpu_request_millis`
- `launcher.kubernetes.tolerations: "<item>" is not key=value:Effect or key:Effect`
- `launcher.kubernetes.node_selector: "<item>" is not key=value`
- `launcher.kubernetes.cpu_request_millis must be between 10 and 16000`
- `launcher.kubernetes.cpu_limit_millis must be between 10 and 16000`
- `containers.runtime: "<x>" is not a RuntimeClass name (a DNS label: up to 63 of a-z, 0-9 and '-', starting and ending with a letter or digit)`
- `internal.router_url must be set with launcher.kind = "kubernetes"`

**Refused when a router starts.** The router must run in a pod: outside a cluster it stops with `launcher.kind = "kubernetes" needs to run inside a cluster (KUBERNETES_SERVICE_HOST is not set)` (or `KUBERNETES_SERVICE_PORT`). The router resolves the host of `internal.router_url` once and gives user pods that IPv4 address, because they have no DNS. It then asks the cluster to check one trial user pod without storing it, so every rule that would apply to a real pod applies.

- The host resolves to anything but one IPv4 address: `internal.router_url: <host> must resolve to exactly one IPv4 address (found <n>). Use a ClusterIP Service, not a headless one.`
- The cluster refuses the trial pod: `the cluster refused a trial user pod in namespace <ns>: <message>`. This catches a missing namespace or RuntimeClass, a Pod Security level the pod does not meet, and an admission policy that says no. For a missing RuntimeClass the message adds that `containers.runtime` names one the cluster does not have. A full pod quota only logs a warning, so a router can restart while the namespace is full.
- The cluster changes the trial pod: `the cluster changed the trial user pod in namespace <ns> (<field>). Something rewrites pods there, for example a sidecar injector. Exclude that namespace from it.` This catches mesh and secret injectors.

## Upgrades, admin commands, uninstall

**Upgrade** with `helm upgrade`. Routers roll one at a time. A user's pod never changes build in place: it parks, and the next request gets a pod of the new build ([Operations](operations.md#upgrades-and-rollout)). Run `helm test` afterwards.

Ordinary forgets continue to save full snapshots during and after the roll. Deferred hosted forgets and explicit full-copy requests stay off. If you provision separate state preparation and runtime identities, use [initialized-only startup](operations.md#startup-with-prepared-state) with compatible builds and prepared state.

**Admin commands** run in a router pod. The image has no shell, so `exec` runs the program itself:

```sh
kubectl -n <namespace> exec deploy/<name>-router -- knoggin admin <command>
```

`<name>` is the release name, or `<release>-knoggin` when the release name does not contain `knoggin`. The chart names the lifecycle CronJob `<name>-lifecycle` the same way.

[Operations](operations.md#admin-commands) lists them. Two matter for Kubernetes:

- `admin retire-before now --wait 300` parks the containers started before now and waits up to 300 seconds until none runs. It exits 1 if some still do.
- `admin retire-before now --wait 300 --stop-all` is for Kubernetes only. It first stops launches, so no router starts a user pod. After the wait it stops every user pod (each parks and saves first) and waits up to 150 seconds until none is left. Launches stay stopped until `admin retire-before clear`.

**Uninstall.** The chart runs `admin retire-before now --wait 300 --stop-all` before Helm deletes the routers, so every user parks and saves and every user pod is gone first. Stop client traffic first (remove the Ingress or route): a request that arrives during the uninstall can lose what it writes after that step has run. Do not pass `--no-hooks`. The stop stays in the kept state database, so a later install would launch nothing. The chart clears it on install. Without the chart, run `admin retire-before clear`.

**Commands that need the routers stopped,** such as key rotation. Some also need the lifecycle CronJob stopped, and key rotation is one of them ([Operations](operations.md#rotating-keys)):

1. Park everyone: `kubectl -n <namespace> exec deploy/<name>-router -- knoggin admin retire-before now --wait 300`.
2. Suspend the lifecycle CronJob with `helm upgrade <release> <chart> --reuse-values --set lifecycle.suspend=true`, and wait for a lifecycle pass that is already running to end. A value, unlike `kubectl patch`, is not undone by a GitOps tool.
3. Run `helm upgrade <release> <chart> --reuse-values --set router.replicas=0` and wait for the router pods to stop.
4. For a stock release, run `helm upgrade <release> <chart> --reuse-values --set-json 'admin.args=["admin","<command>"]'`. The chart runs `knoggin <args>` as a Job with the routers' config and Secret. If you separated state preparation from a restricted runtime identity, run the rotation in your authorized privileged offline Job with the deployment's state configuration and key files.
5. Wait for the Job and read its log. If a rotation stops part-way, resume it offline.
6. After success, restore the router replica count (for example, `helm upgrade <release> <chart> --reuse-values --set router.replicas=2 --set-json 'admin.args=[]'`). Then resume the CronJob with `--set lifecycle.suspend=false`.

Under Argo CD or Flux, commit the change, sync, then revert it. The stock chart's Job mounts the Secret read-only. When the key files are read-only, use the two rotation steps `--prepare` and `--prepared`. Two Secrets hold keys: the router's Secret (the master key and the state key) and the lifecycle Secret (`state_key`). Put the new master key file into the router's Secret and the new state key into both Secrets before `--prepared` runs. After it has finished, remove the replaced state keys it lists from both ([Operations](operations.md#rotating-keys)). A lifecycle job that keeps the old state key cannot open the state database.

## Sizing

One user pod reserves 100m CPU (it may burst to 1 CPU) and `containers.memory_mib` of memory (1,536 MiB by default). Count pods as in [Operations](operations.md#sizing): size for up to 6 per heavy user. Set `containers.max` to what the nodes can hold.

Every snapshot crosses the routers, in and out. Size the routers' network and bucket path for it. On EKS, add an S3 gateway endpoint.

## See also

- [Security](security.md), [Operations](operations.md)
- [Deploy on one host](deploy-one-host.md), [Deploy on AWS](deploy-aws.md)
