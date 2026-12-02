# knoggin-server: the foundation contract

The container and broker, the router (lease, pool, reconcile, rollout), and lifecycle, admin
and launchers: what exists and how the pieces fit.

## What exists

| Module | Offers |
| --- | --- |
| `settings` | `RouterSettings` (`trusted_proxies`, `image_digest`, `limits: RouterLimits` (with `stored_bytes_per_user`, `stored_bytes_per_shared_app`), `storage`, `retention`, `containers`, `internal`, `rollout`, `log_level`; `upload_bytes_per_hour()`, `download_bytes_per_hour()`), `StorageSettings`, `RetentionSettings`, `ContainerSettings` (`memory_limit_bytes()`), `InternalSettings` (`secret: InternalSecret`, `cert` PEM, `key: SecretText`), `KeySettings` (`Kms`/`KeyFile`), `LauncherSettings` (`Ecs`/`Docker`/`Kubernetes`), `KubernetesSettings` (`validate()`; items `NodeLabel`, `Toleration` parse from `key=value`, `key=value:Effect`, `key:Effect`), `LauncherServiceSettings`, `RolloutSettings`, `RateSetting`, `SecretText`, `Cidr` (`contains` canonicalizes, `overlaps`), `store_budget(memory_limit_bytes)`, `MODEL_RESERVE_BYTES` |
| `link` | Secrets: `InternalSecret::launch_secret(id)`, `LaunchSecret::{router_token, container_token, hello_proof, check_proof, from_hex, to_hex}`, `Token::{matches, bearer, expose}`, `Nonce`, `CertPin::{of, matches}` (+`FromStr`/`Display`). Certificates: `ServerIdentity::{for_container, from_pem, pin}`, `new_internal_cert(now)` (for `admin internal-cert`). TLS: `server_config`, `pinned_client_config`, `hello_client_config`. Clients: `Peers` (ID to address and pin), `forwarding_client(peers)`, `router_client(pin, local_address)`, `fetch_unpinned(addr, id, request)` (the `hello` call, answer capped at `MAX_ANSWER_BYTES`). Listener: `serve_tls(listener, tls, router, admit, shutdown)` with `PeerAddr` in every request. Calls: `verify_container_call`, `verify_router_call`, `write_container_call`, `write_router_call`. Bodies: `link::api` (`HelloAnswer`, `ClaimRequest`/`ClaimSettings`/`ClaimLimits`, `ParkRequest`, `StatusAnswer`/`StoreReport`/`StoreLock`/`Counters`, `ContainerPhase`, `PROTOCOLS`, `shared_protocol`, `paths`) |
| `storage` | `ObjectStorage`, `ObjectInfo`, `SignedRequest`, `StorageError`; `names` (`snapshot_prefix`, `store_prefix`, `snapshot_key`, `parse_snapshot_key` (strict, for the blob route's raw path), `name_in`, `SELFTEST`); `S3Storage::{connect, from_sdk_config, from_conf, s3_config}`; `MemoryStorage::{start(clock), without_delete, endpoint, bucket, set_fault, insert, get, remove, keys, seen}` (`without_delete` is a handle on the same bucket whose deletes are refused, as a router's key is) with `Fault::{None, Fail, Stall, Gone, Answer(status)}` |
| `launcher` | `Launcher` (`launch`, `describe`, `list`, `stop`), `ContainerSpec`, `LaunchHandle`, `ContainerInfo` (`RunState`, `Ended { reason: EndReason, exit_code }`), `ContainerEnv` (`to_vars`, `from_lookup`, `env_names`), `LogLevel`, `LaunchError`, `BuildInfo::{new, compare, is_newer_than}` (semantic versions) |
| `aws` | `behavior_version()` (dated, `#[allow(deprecated)]`), `sdk_config(region, credentials_file)`. KMS and ECS clients use both |

Outside the crate: `knoggin_http::ctx::headers::{CONTAINER_ID, INTERNAL_STATUS}` and
`ctx::{link_protocol_ok, link_bearer, link_identity, write_link_identity, write_link_bearer}`
(all internal header code lives in `ctx`); `knoggin_core::ops::ModelState` deserializes.

## How the pieces fit

- **Launch secret and tokens.** The router derives `settings.internal.secret.launch_secret(id)`
  and puts it in `ContainerEnv`; `main` reads `ContainerEnv::from_lookup(|k| std::env::var(k).ok())`
  and passes it to the container role. Nobody stores a launch secret.
- **hello.** The router makes a `Nonce`, sends `GET {paths::HELLO}?nonce=<hex>` with
  `fetch_unpinned(address, &id.to_string(), req)` (no `Authorization`, but `Knoggin-Protocol`),
  parses `HelloAnswer`, refuses a different `container_id`, and checks
  `launch.check_proof(&nonce, &reply.cert_der, &answer.proof)`. The pin is
  `CertPin::of(&reply.cert_der)`. Wrap the call in the time limit.
- **Every later call to a container** (forward, `claim`, `park`, `status`): `peers.set(id, Peer
  { address, pin })` from the record just read, then `forwarding_client` on
  `https://<container id>:<port>/...` with `write_router_call(headers, &launch.router_token())`.
  Drop the entry when the record is `gone`. A forwarded request also gets
  `RequestContext::write_internal_headers` (which writes `Knoggin-Protocol`). Read whole answers
  through `http_body_util::Limited` with `MAX_ANSWER_BYTES`.
- **The container's listener**: `ServerIdentity::for_container(id)`, `server_config`, `serve_tls`
  with `admit = |_| Some(())`. Its middleware calls `verify_router_call` (except `hello`), and
  refuses `/internal/*` that carries `Knoggin-User-Id`. A forwarded request for another slot
  than its claim's is refused with `internal` (log kind `wrong_slot`). A parking answer is 503 with
  `Knoggin-Internal-Status: parking` (`paths::PARKING`).
- **The router's internal listener**: `ServerIdentity::from_pem(&s.internal.cert,
  s.internal.key.expose())`, `serve_tls` with an `admit` that applies the per-address bounds
  (8 open, 60 a minute, 5 failed tokens) and, with `one_host`, `user_net_cidr.contains(ip)`; the
  returned guard is held for the connection's life. Handlers read `Extension<PeerAddr>` and call
  `verify_container_call(&secret, &headers)`, then check the lease of the slot the call names
  (state, container, IP).
- **The container's client to the router**: `router_client(env.router_cert_sha256, local)`;
  every call gets `write_container_call(headers, &launch, slot, id)` (`Knoggin-Slot`).
- **Slots.** A container serves one `Slot` (`knoggin_state::record::Slot`): `User(user)`, the
  personal store and every app without a container of its own, or `Store(store)`, one isolated or
  shared app. `StoreRecord::slot()` is the only way to know where a store is served. Leases are
  kept per slot (`lease#user:<id>`, `lease#store:<id>`); the claim, `status` and container
  records carry the slot. The edge puts `knoggin_http::ctx::Serving { slot, owner }` in each
  store request; the forwarder calls `Fleet::acquire(slot, owner, wait)`. A store-slot claim
  counts toward its owner's `containers.max_per_user`.
- **The holder rule.** The broker opens a store only for a container of its slot (else 404
  `not_found`), and writes `StoreRecord.holder` (slot and generation) at open. Only the holder
  saves (snapshots, commit, blob route). An open while another lease that may hold unsaved
  writes is the holder asks it to park (`moved`) and answers 503.
- **Signed links.** `ObjectStorage::presign_put_new` / `presign_get` with
  `Duration::from_secs(s.storage.link_ttl_seconds)` and `now`. The container sends a
  `SignedRequest` exactly as given (method, URL, every header). `names::file_key(store, file)` builds either a full copy or a change key. Open returns the full copy and each linked change, plus one read key per generation. The holder can refresh the same path without making a new write key.
- **Memory budget.** `settings::store_budget(memory_limit_bytes)` on both sides; the broker's
  `sizeBytes` bound is twice `store_budget(containers.memory_limit_bytes())`. A container
  budgets on the smaller of its claim's `memory_limit_bytes` and its own cgroup limit.

## The router side

**The role, for `main`** (`knoggin router`): build the pieces, bind the listeners, then

```rust
let code: i32 = router::run_router(RouterStart {
    edge,                      // EdgeConfig from server.*, auth.*, limits.* (per_address/per_user filled from settings)
    settings,                  // RouterSettings
    one_host: launcher.kind == "docker",
    relay,                     // blob links through the router: Some("https://router:8443") on one host (the launcher
                               // replaces it per network), Some(router::pods_router_url(internal.router_url)) on
                               // Kubernetes, None on ECS
    build: BuildInfo::new(env!("CARGO_PKG_VERSION")),
    spec,                      // launcher.ecs.task_definition, KubernetesLauncher::own_spec(), or "" on one host
    db,                        // already connected (60 s of tries) and, on Postgres, migrated
    keys, storage, launcher, clock,
    listeners: Listeners { public, internal, metrics },  // router::reserve(addr) each: bound by main, listening only after every other start-up step
    metrics: Some(edge::metrics_router(handle)),
    before_rollout: Some(Box::pin(async { self_test().await?; attach().await })), // after discovery, before the rollout record;
                               // on Kubernetes the trial pod (KubernetesLauncher::dry_run) in place of attach
    backends: Backends { state_db, key_provider, launcher },
    timing: Timing::default(),
    namespace,                 // launcher.kubernetes.namespace on Kubernetes, None for docker and ecs
}, shutdown_signal).await;
```

`run_router` runs the start-up steps it owns, in order (config guards with the one-host checks, schema,
field key, the mode-`none` users check and the local user, discovery (60 s), the rollout record, listen), then
serves the public API, the broker on the internal listener and the reconcile loop until `stop`,
and returns 1 when a step refuses, 0 after a stop (on one host it first parks its containers and
keeps the internal listener open up to 110 s). **The container role** is `container::serve(addr,
ServeConfig, stop) -> ServeEnd` on `container::runtime()`; `main` exits with `end.exit_code`.

| Module | Offers |
| --- | --- |
| `lease` | `Fleet::new(FleetConfig, db, field_keys, launcher, storage, clock)`; `acquire(slot, owner, wait)`, `mark_gone(id, Option<StopReason>, Caller)`, `finish_parked(id)`, `request_park(slot, reason)`, `ask_park(slot, reason)` (false when the request could not be recorded; a `close` with no answer then fails `unavailable` instead of `Parking`), `withdraw_restore_park(slot, generation)`, `status`, `park`, `limits()` (the internal listener's `PeerLimits`), `shutdown().await` (ends and joins its tasks) |
| `pool` | `Fleet::launch(BuildSpec)` (record `starting` first, the rest as an owned task; `false`, launching nothing, while the rollout record's `launches_stopped` is set, and a claim that needs a launch is then refused with `unavailable`, `Retry-After: 30`); with `FleetConfig.namespace` set, a checked `hello`'s warnings go to `launcher::kubernetes::report_start_warnings` and the container is ready all the same |
| `reconcile` | `run(fleet, events, restores, stop)` (with `restores`, the router's `EdgeState`, the leader runs `drive_waiting_restores` after a pass every 5 minutes), `Fleet::take_leadership`, `Fleet::pass(&mut Reconciler)` |
| `provider_events` | `ProviderEvents::new(settings, issuer, test_mode, db, field_keys, clock)`, `pass()`: with `settings.provider_events` the router builds it and the reconcile leader runs it after each pass |
| `rollout` | `at_start(meta, own, allow_downgrade)` |
| `router` | `run_router`, `RouterStart`, `Backends`, `guards`, `broker(fleet, keys, settings, relay)`, `internal_admit`, `pods_router_url(url)` (the one IPv4 address of `internal.router_url` for pods), `public_router`, `guarded`, `client_address`, `run(RouterRole, Listeners, stop)`, `reserve(addr)` (a bound socket that listens only in `run`); `router::forward::{forwarder, STORE_ROUTES, Timing}` (`Timing` also holds `discovery` 60 s and `shutdown_wait` 110 s); `router::status::{mode_routes, StatusInfo}` |
| `testing` | `FakeLauncher::new(Runner, clock)` with `forget`, `drain`, `kill`, `unreachable`, `refuse`, `fail_stop`, `fixed_address`, `stop_grace`, `set_runner`; `serve_runner(build, test_mode, ServeTimings)` (the real role); `stub_runner(build, test_mode, StubControl)` (`Behaviour::{BigStatus, DripStatus}`, `hang_park`); `FlakyDb::new(db)` (`fail` a partition prefix's writes, count `queries`) |

- **One set of per-address bounds**: the broker's `PeerLimits`, held by the fleet
  (`fleet.limits()`), is the internal listener's `admit` (`router::internal_admit`, with the
  one-host `user_net_cidr` check first), takes the broker's failed tokens, and is cleared when an
  address passes to a new container.
- **The broker** is built by `router::broker` over the fleet; its `parked` runs
  `Fleet::finish_parked` (the records "Mark gone" writes once the container has ended, then a stop).
- **The fake launcher** runs each container on a Tokio runtime of its own thread, so `kill` ends
  it with every task it spawned. A `Runner` gets the environment, a listener bound to the
  container's `127.0.0.x` (127.0.0.1 off Linux) and the stop; it returns the exit code, and
  `describe`/`list` report `endReason` and `exitCode`.
- **The fleet tests** (`tests/fleet_*.rs`, helpers in `tests/fleet_support`) start routers with
  `run_router` on loopback and real containers through `serve_runner`.

## Container and broker

**Run a container in process** (fleet tests' fake launcher, and `main` for `knoggin serve`):

```rust
let end: ServeEnd = container::serve_on(listener, ServeConfig {
    env,                       // ContainerEnv: id, launch secret, router URL, router pin, log level
    build: BuildInfo::new("0.1.0"),
    test_mode: true,
    local_address: None,       // Some(127.0.0.x) in the fleet tests on Linux
    model: ServeModel::fake(), // or ServeModel::new(identity, state_rx, providers) in main
    timings: ServeTimings::default(),
    checks: StartChecks::default(), // main: StartChecks::kubernetes(..) when KUBERNETES_SERVICE_HOST is set
    memory_max: None,          // main: container::memory_max(text of /sys/fs/cgroup/memory.max)
}, stop_signal).await;         // `serve(addr, ..)` binds first; main uses `container::runtime()`
// end.exit_code: 0 after a park or an unclaimed stop, 1 after lease loss or failure.
// end.reason: EndReason::{Parked, Stopped, LeaseLost, Failed}.
```

The role answers `hello` (needs `Knoggin-Protocol`; a nonce is answered once; 503 until the
model is ready and the start checks are done, whose warnings it then lists), `claim`
(409 `conflict` on a second one), `park` (202), `status` and the store call (`POST
/internal/v1/store`, `link::api::StoreCall { storeId, verb: save | close | open | compact }`,
answering `StoreCallAnswer { state: open | closed | locked, committed, reason }`; it touches
that one store only, and `compact` opens it; its `open` first clears the lock the host
remembers for that store, so a restore of a store locked as `snapshot_unreadable` or
`out_of_memory` loads its target) behind the router token, and any
other path as a forwarded store request (`RequestContext::write_internal_headers` plus
`write_router_call`). While parking it answers 503 with `Knoggin-Internal-Status: parking`.

On a process stop, ready stores save and retry independently while admitted maintenance
settles. The role takes a final pass for stores that finished loading and reports `parked`
only after maintenance and saves settle. Draining, saving and reporting share a 110-second
deadline. An ordinary park resumes service when maintenance outlasts its drain wait.

**Mount the broker** on the router's internal listener (the router does this in
`router::broker` and `router::run`):

```rust
let peers = PeerLimits::new(clock.clone());          // keep it: the listener's admit uses it too
let router = broker::broker_router(BrokerConfig {
    secret, leases, meta, stores, keys, storage, clock,
    link_ttl: Duration::from_secs(s.storage.link_ttl_seconds),
    memory_limit_bytes: s.containers.memory_limit_bytes(),
    upload_bytes_per_hour: s.upload_bytes_per_hour(),
    download_bytes_per_hour: s.download_bytes_per_hour(),
    retention_days: s.retention.days, // a restore that waited longer is dropped at open
    stored_bytes_per_user: s.limits.stored_bytes_per_user,             // None: no cap
    stored_bytes_per_shared_app: s.limits.stored_bytes_per_shared_app, // None: no cap
    one_host,                 // bool, the relay: links are blob-route paths each container sends to its router
    peers: peers.clone(),
    on_parked,                // Arc<dyn Fn(ContainerCaller) -> BoxFuture<Result<(), BrokerError>>>
    ask_park,                 // Arc<dyn Fn(Slot, ParkReason) -> BoxFuture<()>>: Fleet::ask_park
})?;
serve_tls(listener, tls, router, move |peer| {
    // one host: also refuse peers outside containers.user_net_cidr
    peers.admit(peer)
}, shutdown).await;
```

- `on_parked` writes the records "Mark gone" writes once that container has ended, plus a stop; the
  broker has already checked the caller's token, lease (`claiming` or `warm`, names it) and IP.
- `ask_park` records a park request on the slot's lease and sends `park` to its container at once
  (`moved` for a store that changes slot, `lifetime` for a generation that must rise).
- `PeerLimits::clear(ip)` when a new container is recorded at an address.
- The broker's bodies are `broker::api` (`OpenAnswer`, `UploadLink`, `CommitRequest`, ...);
  errors are `{"error":{"code","message","reason"?}}` with `BrokerCode` (`lease_lost` = 409).
- A marked commit-time quota refusal excludes the exact uploaded change and paths that use
  it from open and restore selection across writer changes. Lifecycle can thin those paths.
- Every commit carries `forgetEpoch`: `StoreRecord::note_forget` schedules the purge of older
  snapshots. `open` checks a waiting restore with `StoreRecord::restore_to_load` and drops one
  that may not happen (log kind `restore_dropped`; `StoreRecord::drop_restore` with reason
  `expired` for a day or a wait that is over or no ID, `forgot_meanwhile` with or without
  `undo_forgets`, `snapshot_missing` for a target not listed); else it answers `restore: {id,
  from}`. A commit completes a restore only when its `restored: {id, from}` names the record's
  unfinished restore (`StoreRecord::restore_commit_check`): another one is 409 `conflict`,
  reason `restore_changed`, which `RouterBackend` answers by dropping the store unsaved; a
  restore whose target fell below the floor by then, or after which a forget was committed,
  is dropped (`expired`, `forgot_meanwhile`) and answered the same. The restore's own commit
  runs `StoreRecord::finish_restore` in the same record update: what the store held until then
  is marked before-restore for `retention.days` and is the restore's `before` (the recorded
  newest, or the highest listed name above it, below the restore's `opened_after` and not
  abandoned: an upload a stopped container never committed, which the open before the
  restore loaded; one bucket listing per restore commit), and the undo rule applies. A
  container whose restore target cannot be used (`snapshot_unreadable`, `out_of_memory`,
  `format_too_new`) reports it on `restore-failed` (`POST
  /internal/v1/stores/{id}/restore-failed`, `RestoreFailedRequest { id, reason }`, holder only):
  `StoreRecord::fail_restore` ends that restore if it is still unfinished, and the next open
  hands out the newest. `open` does the same, as `key_unavailable`, for a restore target whose
  master key is gone, and answers `unavailable`. The broker counts `knoggin_restores_total`
  by `result` (`done`, `failed`, `expired`). Every commit ends with `StoreRecord::drop_spent_marks`. A
  `forgetEpoch` more than 1,000,000,000 above the record's is `invalid_argument`. `open`
  answers the record's `forgetEpoch`. Every open calls
  `StoreRecord::note_open(first new name, loads restore)`: the open that loads a restore notes
  where its uploads begin (`Restore.opened_after`), and a restore cleared without its commit
  (`StoreRecord::expire_restore` or `fail_restore` at that drop or that refused commit,
  `cancel_restore` at `--cancel`) becomes
  an `AbandonedRange` that the store's next open closes at its own first name. `open` never
  loads a name in one (`StoreRecord::abandoned`); thinning removes them when the forgets their
  target held fall due (`StoreRecord::abandoned_names`), and `admin snapshots` and `admin
  restore` count them as that target (`counts_as`, `holds_forgotten`, `remove_at`). Past 8
  ranges the oldest is evicted: thinning removes its names at once, `admin restore` refuses
  them (`StoreRecord::evicted`), a waiting restore of one is dropped as `expired`, and the
  first open whose listing shows none of them, more than the upload-link lifetime and a minute
  after the eviction by the router's clock (an upload signed before it may land until then),
  drops it (`StoreRecord::drop_evicted`), after it has set apart the uploads of a restore it
  drops, so they count as that restore's target. An eviction at `--cancel` carries no time
  from the operator's machine: the next open stamps it (`AbandonedRange::evicted_ms`).
- The storage allowance: each store record's counted size is `snapshot_bytes +
  reserved_bytes`; an account (`StoreRecord::account`: a shared app its own, else its owner's
  stores that are not shared) uses the sum with `kept_bytes` (`Stores::used`). `open` sets
  `snapshot_bytes` to the loaded snapshot's listed size (under a cap, the newest committed
  snapshot's if that is larger, since a later open may still load it) and `reserved_bytes` to
  0, and answers `quotaLimitBytes`; an open that raises the counted size (no restore loaded)
  is checked against `hard_line(limit)` after the record write, and over it the store keeps
  the counted size it had and the open is refused 507 `resource_exhausted`, reason `quota`; `room` (`{"bytes"}`, at most 64 MiB; holder only) adds, reads the account
  and gives back what passes the limit; `snapshots` checks a link larger than the counted size
  (no restore waiting) against `hard_line(limit)` and refuses it 507 `resource_exhausted`,
  reason `quota`; `commit` reads the object's size from the bucket (a commit whose object is
  missing is `invalid_argument` under a cap; one larger than the counted size of the record
  it writes is checked like a link; a waiting restore spares only that restore's own commit,
  and only up to `max(counted, target's listed size) + ROOM_CHUNK`),
  sets `snapshot_bytes` to it and keeps `min(keepBytes, counted - size)` reserved (0
  without a cap). The hourly upload and download budgets are kept per account.

## Router and container modules

| Module | Holds |
| --- | --- |
| `container` | `knoggin serve` role (takes `ContainerEnv`, `BuildInfo`, `test_mode`, listen address, optional local address); the middleware; `hello`/`claim`/`park`/`status` handlers with `link::api`; `RouterBackend` (a `StoreBackend` over the broker); the park sequence |
| `broker` | the internal listener's routes (`open`, `room`, `snapshots`, `commit`, `restore-failed`, `parked`, the one-host blob route) with their bodies, limits and per-address counts; the blob route checks the raw path with `names::parse_snapshot_key` and rebuilds the query from the signed parameters (`MemoryStorage` uses S3's names, `x-id` included) |
| `router` | `knoggin router` wiring (edge layer, forwarder, filter, internal listener, start-up order, peer checks with `Cidr`); `router::place::RouterPlace::new(fleet)`, the edge's `SnapshotPlace` on a server (the bucket listing; `unsaved` from the container's `status`; the store call through `Fleet::store_call`; a `close` also goes to the old holder's slot while a slot change has left that lease warm under the holder's generation; a `close` answered `Parking` asks for no park and is done once the park ends; an `open` first sends `close` to those slots again, every 250 ms while the container parks, up to 150 s, so that a container whose park failed and that serves again closes the store itself and a save it refuses for the storage allowance or the upload budget comes back as that refusal; a `close` the container answers itself, whatever it answers (closed, locked or any refusal), takes back a standing `Restore` park request (`Fleet::withdraw_restore_park`), and so does `restore_ended` on every slot the store may be open in; a `save` answered `Parking` waits up to 20 s for the park); `router::status::mode_routes(edge, fleet, users, StatusInfo)` (the store status, with the store's last restore as `restore`, `null` when it has none, and without the restore's file times when the bucket listing fails; and the admin status) |
| `lease` | lease state machine, claim, Mark gone, wait loop; `Fleet::store_call(slot, owner, store, verb)` (to the slot's warm container within `StoreVerb::limit`, 10 s or 150 s; none there: `save`/`close` answer `closed`, `open`/`compact` claim one as a system job, at most `SYSTEM_JOBS` (4) across the deployment, not refused by the owner's app-container bounds but charged to the owner, so what the container serves afterwards counts; a `close` with no answer asks the park, and a `save`/`close` answered by a parking container is also `StoreCallFailed::Parking`; a `save`/`close` whose save the container refused for the storage allowance (507, reason `quota`) or the upload budget (429 with `Retry-After`) is `Refused` with that code, reason and message; any other failed save or a lost lease is `Refused` `unavailable`) |
| `pool` | launching (`Launcher::launch`, `describe`, `hello`), pool size |
| `reconcile` | leader lock and the 30-second loop, rollout (`BuildInfo::compare`) |
| `testing` | a `Launcher` that runs the container role in process on `127.0.0.x` |

## Lifecycle, admin and launchers

| Module | Offers |
| --- | --- |
| `lifecycle` | `Lifecycle { db, postgres, storage, retention }::run_once(now) -> LifecycleReport` (thinning with `snapshot::thin` by `ThinRules` built from each store's record, read again with `ThinTarget::read_again` right before its delete; `knoggin_state::erase`, old `selftest/` objects, `PostgresDb::delete_expired`); `run(lifecycle, every, clock, stop)`. The only caller of `ObjectStorage::delete` besides the bucket self-test's one call that proves the router cannot; a unit test scans `src/` for any other |
| `admin` | `Admin::new(db, fields, storage, clock)` with `restore(store, name, RestoreFlags { undo_forgets, below_floor }, wait) -> RestoreOutcome::{Parked, Waiting}` (the checks of `restore_checks(record, &RestoreAsk, now)`, which is `StoreRecord::begin_restore` by `Actor::Operator`, not held to the store's restore rate, in the record update that writes it, with the entry of a shared app's changes as a server admin's), `undo_restore(store, restore id, flags, wait) -> (snapshot, RestoreOutcome)` (a restore to the `before` of the store's last restore if it is done and that ID, named as its undo), `pick_at(store, time, retention_days)` (the newest snapshot `thin` keeps at or before the time, by the bucket's time), `cancel_restore` (parks, leaves purges, notes `restore_cancelled` in a shared app's changes), `retire_before(RetireBefore::{Now, At, Clear}) -> active leases` (`Clear` also clears `launches_stopped`), `stop_launches()` (sets the rollout record's `launches_stopped`), `wait_retired(before, wait) -> older containers still running` (a look every `RETIRE_POLL`, 2 s; a failed read is tried again until the deadline), `retire_and_stop(at, wait, pods: Option<&dyn Launcher>) -> Retired { active, running, stopped }` (the command in its order: with `pods`, `stop_launches` first, then the time, the wait when `at` is a time, and `stop_all` whatever the wait found), `snapshots(store, retention_days)`; `stop_all(&dyn Launcher, wait) -> StopAll { stopped, left: Option<usize> }` (graceful stops of every listed user container, looking every 2 s until none is listed, for up to `wait`, `STOP_ALL_WAIT` = 150 s; `left` is `None` when the launcher could not be reached at the last look); `parse_snapshot` (pads), `snapshot_list` (`admin snapshots`' body: each point with its `path`, `storage` and `prev` besides its labels), `rotate_master_key(item_key: &dyn ItemKey, master: MasterKey::{File(path), Service(provider)}, prepared, clock, retention_days) -> Rotated { kek_id, walk, removable_state_keys, finished_earlier, older_snapshots_readable_until }` (refuses with `CONTAINERS_RUN` while a lease is active, with `NOT_PREPARED` when `prepared` finds a key file without its new key), `ItemKey { open(keys, reseal), replace(keys), finish(keys) -> IDs of the keys still there besides the current one, in_file() }` (the binary has one for the Postgres state key set file and one for the DynamoDB state key record), `prepare_rotation(master_key_file, state_key_file) -> Prepared { master_kek_id, state_key_id }` (no database; adds a current key, removes none), `cannot_write(path, error)` (names `--prepare` and `--prepared`), `replace_key_set(path, set)` (0444), `finish_key_set(path, set) -> removable IDs` (keeps only the current key where the file can be written), `bucket_selftest(storage, http, now, router_may_delete) -> Result<(), BucketFailure { step: BucketStep, reason }>` (step 6, `no_delete`, fails when the router's key can delete), `selftest(db, keys, storage, http, now, router_may_delete) -> SelftestReport` |
| `launcher::docker` | `DockerLauncher::new(url, token)` implements `Launcher`; `attach()` outside the trait |
| `launcher_service` | `LauncherService::start(docker, own_container, ServiceConfig)`, `router()`, `tidy(now)`; `run(LauncherServiceSettings, test_mode, docker, own, stop)` |
| `launcher::kubernetes` | `KubernetesLauncher::new(ApiServer, KubernetesSettings, memory_mib, runtime, test_mode, clock)` implements `Launcher` (one bare pod per container, its launch Secret created after it and owned by it; `list` deletes ended pods 10 minutes after they finish, at most every 30 s, in a task of its own); `own_spec()` is the router's build spec (`LaunchSpec`, canonical JSON; `LaunchSpec::parse(text, repository, runtime_class)` refuses another image, size or runtime); `dry_run(env)` creates the router's pod with `dryRun=All` -> `DryRunError::{Unavailable, Refused(text)}`; `ApiServer::in_cluster(host, port)`, or a URL, CA and token file for a stub |
| `storage::Weakness` | `MemoryStorage::weaken(Some(Overwrites | Unsigned | NoExpiry | StaleListing | RouterMayDelete))`: each bucket check can be seen to fail |

The binary (`crates/knoggin/src/server.rs`) checks every setting of a role before it connects,
then runs `router::run_router` with `before_rollout` = `bucket_selftest` and then
`DockerLauncher::attach` (60 s of tries), `container::serve` on `container::runtime()`,
`lifecycle::run` and `launcher_service::run`. `knoggin_state::thin_targets(db)` lists the stores
to thin without the field key.

Settings for `knoggin_http::edge` (public URL, auth, per-credential limits) stay in `EdgeConfig`;
the per-address and per-user rates are read from `RouterLimits` by `run_router` into the edge.

## AWS

| Module | Offers |
| --- | --- |
| `kms` | `KmsKeyProvider::new(&SdkConfig, key_arn)` implements `KeyProvider` (`GenerateDataKey`/`Decrypt` with the context `knoggin:store` and `knoggin:generation`); `with_timeouts(builder)` + `from_conf` for a test client |
| `launcher::ecs` | `EcsLauncher::new(&SdkConfig, EcsSettings)` implements `Launcher` (`RunTask`, `DescribeTasks` with tags, `ListTasks` running and stopped, `DescribeContainerInstances` for draining, `StopTask`); `with_timeouts` + `from_conf` for a test client |
| `aws` | `SdkConfig` re-exported, so the binary names it without `aws-config` |

`DynamoDb` lives in `knoggin-state` (`DynamoDb::open(aws_sdk_dynamodb::config::Builder::from(&sdk), table, clock, &keys, create)`: it unwraps the state key record, and with `create`, on a table without data, makes it).
The binary builds all three from `aws::sdk_config(None, None)` (the default chain; no endpoint
setting). Stack tests: `knoggin-state/tests/stack_aws_state.rs`, `tests/stack_aws_kms.rs`,
`tests/stack_aws_launcher.rs`, and the binary's `knoggin/tests/stack_aws_admin.rs`, all on the
pinned moto image.
