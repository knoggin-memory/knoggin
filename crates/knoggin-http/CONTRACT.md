# knoggin-http: the store layer contract

For anyone working on `mcp`, `edge` (with the control routes) or `local`: what exists and
how to use it.

## Modules

| Module | Offers |
| --- | --- |
| `ctx` | `RequestContext`, `CredentialRef`, `CredentialKind`, `Permissions`; `headers::*` (every header name, lower case); `RequestContext::{write_internal_headers, from_internal_headers, write_context, require_read, require_write}`; `namespace_header(&HeaderMap)` (the checked `Knoggin-Namespace`); `PROTOCOL_VERSION` |
| `error` | `Code` (the 17 codes, `status()`, `as_str()`), `LockReason`, `ApiError` (constructors per code, `with_field/with_reason/with_retry_after/with_request_id`, `from_join(&JoinError)`, `from_bare_status`, `From<EngineError>`), `fill_request_id(Response, Uuid)` |
| `trace` | `MakeRequestUuidV7` (for `SetRequestIdLayer` on `Knoggin-Request-Id`), `request_id(&Request)`, `route(&Request)`, `request_span(&Request)`, `observe` (middleware: span, one log line, `knoggin_requests_total` / `knoggin_request_seconds`) |
| `panic` | `log_location(&PanicHookInfo)` (the hook body; `main` installs it), `location_line` |
| `settings` | `StoreLimits` (`limits.body_bytes`, `request_timeout_ms`, `store_concurrency`), `DEFAULT_BODY_BYTES`, `IMPORT_LINE_BYTES` |
| `host` | `StoreHost`, `HostConfig`, `SnapshotTiming`, `StoreBackend` + `OpenedStore` (a new data key per open, a `chain` of `SnapshotSource` in path order with keys from their headers, `rebase`, `quota_limit`, `restore: Option<RestoreRef>`), `header_key`, `SealedSnapshot` (with `prev` and `room: Option<RoomCommit>`), `BackendError` (`OverQuota`, `RebaseRequired`), `Reserved`, `Room`, `RoomCommit`, `RoomLock`, `ROOM_CHUNK`, `LocalBackend`, `Embedder`, `Providers`, `EmbedWaits`, `Reply<T>`, `request_hash`, `StoreStatus`/`StoreState`, `HostReport`, `HostCounters` |
| `store_api` | `store_layer(Arc<StoreHost>) -> Router`, `export_file_name(name, date)`; `store_api::ui` (the `/v1/ui/*` read models: `wire` holds the answer types, `shape` the shaping over `&Store`, `tests` the TypeScript export) |
| `mcp` | `McpConfig` (`source_url`, in `HostConfig::mcp`). `/mcp` and `/mcp/plugin` are mounted by `store_layer` itself |
| `testing` | `TestHost` (host over a `LocalBackend` in a folder you own, fake model, one user and personal store, `ctx`, `ctx_for`, `new_store`, `make_ready`), `fake_config`, `fake_model_state`; `testing::issuer` (the test issuer, below) |

## Building a host

```rust
let (model_tx, model_rx) = watch::channel(model_state);          // the binary's model loop sends here
let providers = Arc::new(OnceCell::new());                         // filled with Providers { query, document } once loaded
let embedder = Embedder::new(model_rx, providers.clone(), EmbedWaits::default());
let host = StoreHost::new(config, backend, embedder);              // inside a Tokio runtime
let router = store_layer(host.clone());
```

`HostConfig::local(model)` is the daemon's configuration; a container sets `timing:
SnapshotTiming::SERVER`, `memory_budget: Some((limit - 928 MiB) * 0.4)`, `idle_close:
Some(idleSeconds)`, `embed_allowance: Some(30 min)`, `web_url`, and `limits` from the claim.
Fill the `OnceCell` before sending `ModelStatus::Ready`.

Lifecycle: `close(store)` (save, then drop; stays open if the save fails), `drop_store(store)`
(deleted: no save), `save_all()` (returns the failures), `save_all_retrying()` (independently
retries saves of stores that are already open, within the caller's shutdown deadline),
`shutdown()` (stop tasks, refuse requests), `lease_lost()` (a watch the container waits on),
`end_event_streams()` (ends every event stream at once and answers new ones 204; call it
first on a stop and when a park starts, before waiting for requests in flight).
Status: `store_status(store)` (also retries a stale lock in the background), `report()` (the
container's `status` answer: open stores, opening, locks), `counters`, `model_state()`.

## The operations (for `mcp`)

Every memory operation is a method of `StoreHost` that takes `&RequestContext` and the
request value of `knoggin_core::ops`, and does the host's part: permissions, the default
namespace (body, else `ctx.default_namespace`, else `default`; never a check-only namespace),
the request hash and idempotency, the duplicate check's vector, the query vector, access
recording (only with `memory:write`), the budget and the upload block.

- Writes take `key: Option<String>` and return `Reply<T>`: `Fresh(T)` or `Replayed(bytes)`.
  `reply.into_json()` gives the same bytes for both, so a tool result over MCP and a REST body
  match. Dry runs are never recorded. Names: `store_memory`, `store_memories`,
  `supersede_memory`, `reinforce_memory`, `forget_memory`, `forget_memories`, `move_memories`,
  `create_namespace`, `update_namespace_policy`, `delete_namespace`.
- `forget_memory`, `forget_memories` and `delete_namespace` answer only once a saved snapshot
  holds what they removed, a replayed answer too (the store task saves at once). A failed save,
  or none within 20 seconds, answers 503 `unavailable`, reason `not_saved`, `Retry-After` the
  store's back-off; the change stays and the store keeps trying. A dry run answers at once. A
  forget that removed nothing answers at once too, unless an earlier forget is not saved yet:
  then it waits for that save, so a forget sent again without its key never answers before the
  first one is saved.
- Reads: `get_memory`, `find_similar`, `list_memories`, `list_namespaces`, `list_tags`,
  `namespace_stats`, `recall` (returns `RecallResponse`), `context` (returns the whole
  `Context` with `model` and `webUrl`).
- `export(ctx) -> ExportStream` (a `Stream` of JSON Lines frames), `import(ctx, OnConflict, Body)`.
- Set `ctx.client` to the MCP client's name; it becomes the memory's `client`.

Errors are `ApiError`; on MCP map `code` to the tool error. Path IDs (`id`, `name`) are fields
of the request types: set them before calling (`req.id = ...`).

## The router (for `edge`)

- `store_layer(host)` holds every REST store route, `/v1/ui/*` included.
  It has no fallback, so merge it into the edge router and set the edge's fallback (404 as
  `not_found`) there. It applies its own body limits (256 KiB, `body_bytes` on the batch, none
  on the import), the request timeout (export and import exempt), `trace::observe`, error
  normalization (bare 405, 413, 504 become `ApiError`s with the request ID) and
  `Cache-Control: no-store`. Do not wrap it in `trace::observe` again.
- Put a `RequestContext` in the request extensions before it runs. Without one a route answers
  `internal`. The request ID in error bodies comes from `ctx.request_id`.
- The store layer never reads a client header except `Idempotency-Key`; check and strip
  `Knoggin-*` client headers in the edge. `Knoggin-Namespace` goes into
  `ctx.default_namespace` through `ctx::namespace_header`.
- `GET /v1/export`: the store layer accepts the `store` parameter and ignores it. The edge
  resolves it into `ctx.store_id`, applies the credential rule, the per-user cap of 2 exports
  and 2 imports, and sets `Content-Disposition` with `store_api::export_file_name`.
- Missing credential, another user's store, `rate_limited`, `store_deleting` for a deleted
  account, `Knoggin-Store` and the browser checks are the edge's.
- A container rebuilds the context with `RequestContext::from_internal_headers` in a small
  middleware in front of `store_layer`; the router writes them with `write_internal_headers`.

## Local install (for `local`)

`LocalBackend::new(data_dir, key_provider, Stores, retention_days, clock)`. Snapshot files live
in `<data_dir>/stores/<store id>/`. Full copies use `.kgs`. Change files use `.kgc` and include
the previous file's name. Both kinds share the same sequence numbers. The host uses the
backend's chain policy to choose a save. A save at close writes changes before compacting if
the backend can accept them. A restore starts a new chain with a full copy.

Call `flush_records()` once a minute and at shutdown to write each store's latest save and
its figures. Saves that hold a new forget, start an extendable chain or replace a sibling
after a lost reply write the record before returning. Every such write (`flush_records`,
`flush_store(id)`, the save that writes at once) ends with `StoreRecord::drop_spent_marks`,
as a server commit does. Call `thin_all(now_ms)` at start and every minute. It thins every
store folder by its record's forget rules, so a
purge that fell due while nobody opened the store still happens. `OpenedStore::forget_epoch`
is the record's forget counter; the host raises the loaded store's counter to it at every open
(one more on a restore).

A local open applies the broker's restore rules to the record's waiting restore
(`StoreRecord::restore_to_load`): it ends one whose day or wait is over (`expired`), one a
later forget overtook (`forgot_meanwhile`) or whose path is gone (`snapshot_missing`), else it
loads the target and answers `OpenedStore::restore` (`RestoreRef { id, from }`); it never loads
what a restore cleared without its commit wrote, and thinning keeps the target, the marks and
those names apart as on a server. The host carries the `RestoreRef` in every save until one
goes through (`SealedSnapshot::restored`). A restore's save writes the record at once
(`StoreRecord::restore_commit_check`, then `finish_restore`); one the record no longer waits
for is refused as `BackendError::Deleted`, and the host drops the store.

The store call's verbs on one store: `StoreHost::save(id)` and `close(id)` (the newest
snapshot that open committed; both wait for a load in flight first), `open(id)` (`store_locked` when it cannot be opened;
`lock_of(id)` says why; `clear_lock(id)` first, for a restore). Nothing else in the host
pauses. `StoreHost::save_error(id, error)` turns a failed `save`/`close` into the answer the
caller gives: the storage allowance (507 `quota` with the account's figures), the upload
budget (429 `rate_limited`), a lock or a deleted store as such, anything else `unavailable`.
`has_unsaved(id)` says whether an open store has changes no snapshot holds.

Snapshot routes (`edge::snapshots`): each process sets its `SnapshotPlace` once with
`EdgeState::set_snapshot_place` (the daemon `local::LocalPlace`, the router
`router::place::RouterPlace`); until then the routes answer `not_found` after the store check.
A restore's end is counted in `knoggin_restores_total{result}` (`edge::snapshots::counted_restore`
and `counted_drop`), by the local backend here and by the broker on a server; a cancel is
counted by the snapshot routes, also one a failed close ends after an open began loading it.
The store status carries `restore` always: the store's last restore, or `null`.
After a restore's close the route opens the store in the background (`open_for_restore`): a
failed open is tried again every 2 s while that restore still waits, and one still waiting 3
hours after it was asked for (past a server's 2-hour park limit) is withdrawn
(`withdraw_restore`), as a failed close's is: the last restore before it is the store's last
restore again. So is one whose open is refused for the storage allowance or the upload budget
(`edge::snapshots::save_refused`: the save of a close sent again after a park failed). Each
such end counts as `failed` in `knoggin_restores_total`. It keeps no reason: `GET …/restore` then
answers the restore before it (another `id`) or 404, so a client that watches a restore it
started compares the `id` (`knoggin restore` does, and says the restore was dropped).
A failed read or write of the record in that loop is tried again; the loop ends only with the
restore's wait or with the store, and then calls `SnapshotPlace::restore_ended(store)`, as a
cancel does after its close: on a server it takes back a park a close with no answer asked for,
so a park that then fails leaves nothing that stops the container (a no-op by default). One task
of a process drives a restore (`Inner::driving`). `edge::snapshots::drive_waiting_restores(edge)` drives, the same way, every
restore still waiting `RESTORE_REDRIVE_MS` (5 minutes) after it was asked for that no task of this
process drives (its router may have stopped), except one an operator asked for (`Actor::Operator`,
left to the store's next open); the reconcile leader runs it every 5 minutes. It knows no restore
before the one it drives, so it gives up only 3 hours and 5 minutes after it began driving one
(a restore left waiting through a long outage is still opened), and 5 minutes after a refused
save: the route's own loop, which knows the restore before, ends it first if it runs.

`LocalBackend::set_quota(limit)` sets `limits.stored_bytes_per_user` (`None`, the default, is no
cap). With a limit, `open` answers `quota_limit`, `reserve` grants up to the limit over every
store of the user (open stores by their figures in memory, the others by their records), and
each save keeps reserved at most `RoomLock::keep`. There is no hard line locally.
`flush_records` also writes `snapshot_bytes`.

## Storage room (for `RouterBackend`)

A store opened with `quota_limit` reserves room before it accepts a client write
(`StoreBackend::reserve`, in chunks of `ROOM_CHUNK`); a write with none left is 507
`resource_exhausted`, reason `quota` (`ApiError::quota`). A backend's `save` takes
`SealedSnapshot::room`'s lock (`RoomCommit::lock`) right before its commit call, sends
`RoomLock::keep()` as what to keep reserved, and calls `RoomLock::committed()` once the commit
went through. `BackendError::OverQuota` from a save blocks client writes, not forgets, until a
save goes through.

## The MCP endpoint (for `edge` and the binary)

`store_layer(host)` serves `POST`/`DELETE`/`GET` on `/mcp` and `/mcp/plugin` under the body
limit `limits.body_bytes` and the request timeout, behind the same `RequestContext`. The edge
checks the credential and the origin first; a missing or bad credential is its HTTP 401, not a
JSON-RPC error. Set `HostConfig::mcp.source_url` from the setting `source_url` and
`HostConfig::web_url` from `server.public_url` (`None` on a local install without one): both
go into the server instructions. Sessions of the older revisions live in the store layer's
memory, bound to the store, the API key and the endpoint. `StoreHost::clients(store)` gives
the MCP client names an open store has seen (at most 32, with when), for `/v1/ui/system`.

## The web UI

- `host::live`: each open store's `EventLog` (the last 1,000 events and a broadcast channel
  of 1,024). Host writes add their events inside the write (`Op` closures get a
  `&mut Vec<UiEvent>`), so a replayed idempotent write makes none. `StoreHost::subscribe`
  gives a stream's receiver without opening the store; the channel closes with the store,
  and the stream also ends on `end_event_streams()`.
- `GET /v1/ui/events` is exempt from the request timeout; the edge counts it against the
  per-user cap of 10 (`Cap::Events`) and re-checks its credential every 60 seconds, as an
  export.
- `edge::ui` serves `ui/dist` (rust-embed, `allow_missing`) from the edge's fallback for a
  `GET`/`HEAD` off the API's paths, and from `local::locked_router`. A UI answer carries an
  `edge::ui::CacheControl` extension that `edge::finish` keeps.
- The UI's TypeScript types: `cargo nextest run -p knoggin-http --run-ignored only -E
  'test(export_ui_types)'` writes `ui/src/lib/api/types/`; a normal test fails when it is
  stale.

## Where to add things

- `src/mcp/` (module `mcp` in `lib.rs`): converts tool arguments into `ops` types and calls the
  host methods above.
- `src/edge/`, `src/local/`: own modules; `edge_layer(edge, store_layer(host), mode_routes)`.
- Store-status route: `host.store_status(id)` plus `host.model_state()`.

## The edge layer (`edge`, `local`)

- `EdgeState::new(EdgeConfig, EdgeParts)`: the settings (`EdgeConfig::local(own_url, version)`
  for the daemon's defaults; `own_url` is `None` while the fixed listener is off) and the state database, field keys, clock, and on the daemon the
  store host and `LocalSessions`. The edge holds no key provider. The one `local` user must
  exist first: `local::ensure_local_user(users, now)`.
- `edge_layer(edge, store_layer(host), local::mode_routes(LocalState { .. }))` is the daemon's
  whole API. Every request must carry an `edge::Arrival` extension: the listeners in
  `edge::listen` (`serve_tcp(listener, router, arrival, ListenConfig, shutdown)`,
  `serve_unix(..)`, and `serve_unix_open(listener, router, Arrival::KeySocket, ..)` for the
  key-only socket, which refuses no peer) tag it; a test inserts it by hand.
- Control and mode handlers read `Extension<edge::Caller>`; store routes get the
  `RequestContext`. A route that names a store by `{id}` gets it with
  `EdgeState::store_access(caller, id, least)`, which answers the record and the caller's
  `edge::access::StoreRole`, `not_found` without one, `permission_denied` below `least`; it
  has a row in `edge::access::ROLES`, whose last column lets a server admin with no role
  (or a lower one) in the store through as an app admin on that route (the snapshot routes;
  `Caller::server_admin_route`, set by the control check from the matched route;
  `EdgeState::access_as` also says whether the caller has no role there: an operator). A
  route with no store ID acts on the
  store the credential selects and is listed in `edge::access::SELECTED` (the store layer's;
  the router forwards exactly these) or `edge::access::SELECTED_HERE` (the edge's own snapshot
  routes, behind the store routes' check, which also puts the `Caller` in the request). Tests walk the real routes with `testing::{route_patterns, path_of,
  allowed_methods}`. `Credential` has `Oauth` (an access token) and `Cookie` (a browser
  session from web sign-in) beside the local ones.
- Sign-in: set `EdgeConfig::auth_mode = Oauth`, `public_url`, `test_mode` and
  `oauth: Some(OauthConfig { .. })`, then call `edge.discover().await` (and again while it
  answers `DiscoveryError::Unreachable`). The daemon does this in a background task and
  serves at once; the router's other errors stop its start.
  `edge::oauth` checks tokens and caches the signing keys; `edge::signin` serves
  `/auth/login`, `/auth/callback`, `POST /auth/logout` (also the local web session's
  logout) and the protected-resource metadata. The router's start-up guards are
  `edge::guard::{router_settings, router_users, check_public_url}`.
- The test issuer: `testing::issuer::TestIssuer::start(test_mode)` (or `serve`), with
  `url`, `claims`, `mint`, `mint_with`, `rotate_keys`, `remove_key`, `kids`, `secrets`,
  `token_requests` and `require_basic`;
  its client secret is `TEST_SECRET`.
- `local`: `prepare_run_dir`, `bind_socket`, `bind_key_socket(path, home)` and
  `check_key_socket_folders(path, owner)` (the daemon's and the client's folder checks),
  `bind_loopback(port)` (127.0.0.1 and [::1]),
  `web_label` + `web_authority` (the web listener's origin), `LocalSessions`, `erase_step`
  (now and hourly), `locked_router(reason, version, docs_url)`.
- `edge::metrics_router(PrometheusHandle)` serves `/metrics` for `metrics.bind`; the binary
  installs the recorder and its 5-second upkeep task.
- `docs/openapi.json` is refreshed with
  `cargo nextest run -p knoggin-http --run-ignored only -E 'test(write_openapi)'`.
