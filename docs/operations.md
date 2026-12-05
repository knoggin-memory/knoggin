# Operations

Day-to-day work on a Knoggin server: health, metrics, logs, admin commands, upgrades, restores, key rotation, and recovering a store when the state database is lost. For a local install, `knoggin status` and [Local install](local-install.md) cover the same ground.

## Health

- `GET /healthz` answers when the process is up.
- `GET /readyz` answers when it is ready to serve. The load balancer and the Compose health check call it. `knoggin healthcheck --url http://127.0.0.1:8080/readyz` does the same from a script and exits 0 or 1.
- `knoggin admin selftest` checks the state database (one read), the key provider (wraps and unwraps a test key) and the bucket (six checks: create-only uploads, signed links, listing, and that the router's key cannot delete). The router runs the bucket checks at every start and refuses to start if one fails. Only the lifecycle task deletes snapshots; `storage.router_may_delete = true` lets the router start with a key that can delete, for providers whose keys cannot separate writing from deleting, and logs a warning at every start.

The web UI's **Server status** page, for admins, shows the build, the containers, the snapshot list of any store, and the rollout.

Alert when the lifecycle task has not logged `a lifecycle pass ended` for an hour. It runs every 10 minutes, and it is the only thing that removes snapshots: while it is down, older snapshots keep forgotten memories past their day.

## Metrics

`GET /metrics` serves Prometheus text on `metrics.bind` (`0.0.0.0:9091` on a server; off on a local install). It needs no credential, so never publish that port. On one host only trusted proxy addresses reach it ([Deploy on one host](deploy-one-host.md)).

| Metric | Watch for |
| --- | --- |
| `knoggin_requests_total`, `knoggin_request_seconds` | Errors and latency, by route |
| `knoggin_rate_limited_total` | Clients hitting limits, by `kind` |
| `knoggin_containers` | Containers by `state` |
| `knoggin_claims_total`, `knoggin_claim_seconds` | Claims by `outcome`. Failed claims after an upgrade point at a bad build. `user_cap` and `user_churn` are claims refused by `containers.max_per_user` (below) |
| `knoggin_container_ends_total` | Containers ending, by `reason`; `memory` means a container ran out of memory |
| `knoggin_isolation_warnings_total` | On Kubernetes, by `check`: a user container found the network not fenced, or may swap. Alert on any increase ([Deploy on Kubernetes](deploy-kubernetes.md#the-isolation-warning)) |
| `knoggin_rollout_stalled` | 1 when no container of a new build becomes ready |
| `knoggin_container_snapshot_failures_total`, `knoggin_upload_budget_refused_total` | Snapshots that could not be saved |
| `knoggin_container_embed_queue_depth`, `knoggin_container_open_stores` | Load on the containers |
| `knoggin_reconcile_seconds`, `knoggin_hosts_draining` | The router's own loop |
| `knoggin_restores_total` | Restores that ended, by `result`: `done`, `failed`, `expired`, `cancelled`. A restore dropped because its store could not be saved or opened for it, after it was answered, counts as `failed`. A cancel counts when it comes through the web app or the API; `knoggin admin restore --cancel` runs in its own process and is not counted |
| `knoggin_state_items_refused_total` | Records in the state database that do not open with the state key. Any at all means a record was changed outside Knoggin |
| `knoggin_provider_events_lag_seconds` | With the WorkOS event sync on: how old the last event the router handled was, set at every pass. It grows while nobody is deleted at WorkOS, and when the router cannot read the events; the logs then say `provider_events_failed` |

`knoggin_forget_cleanup_overdue` and `knoggin_full_copy_jobs_total` are for hosted background maintenance, which is off in this release. The reconcile loop can expose a zero gauge. Use the snapshot-failure and upload-budget counters above to monitor hosted forget saves.

Route labels are route patterns, never real paths, so no ID reaches a metric.

## Containers per user

A user's own container serves their personal store and every app of theirs. An isolated or shared app gets a container of its own, which can reach only that app's key, and counts toward its owner's limit.

`containers.max_per_user` (6) is the most containers one user may have at once, their own included, so at most 5 isolated or shared apps of one owner run at a time. One user can therefore hold 6 times `containers.memory_mib`; size the host or `max_hosts` for that. `0` turns the limit off; the smallest limit is 2 (a user's own container and one app), so 1 is refused at start.

When an owner's apps would pass it, a request to one more app is refused with 429 `rate_limited`, reason `containers_per_user`, and `Retry-After: 30`. The personal store and normal apps are never refused by it. An app container is counted again each time it is claimed: more than `max(6, 3 × (max_per_user − 1))` claims for one owner's apps in 10 minutes are refused the same way with `Retry-After: 60`. The limit is checked by each router from the container records, so two routers that claim at the same moment can each pass it by one.

## Storage per account

Each person may store at most `limits.stored_bytes_per_user` (256 MiB), and each shared app at most `limits.stored_bytes_per_shared_app` (256 MiB) of its own. `0` turns either off; values from 1 byte to just under 1 MiB are refused at start. A local install has no cap unless `limits.stored_bytes_per_user` is set.

- **What counts.** The newest snapshot of each store, the room a store holds reserved while it is being written, and kept snapshots. A person's account is their personal store and every app of theirs that is not shared, isolated apps included; a shared app is counted alone. A deleted store counts until it is erased.
- **How much that is.** 256 MiB holds about 50,000 memories of the measured shape. One person stores at most `stored_bytes_per_user + shared_apps_per_user × stored_bytes_per_shared_app`: 256 MiB of their own plus up to 5 shared apps of 256 MiB each (`limits.shared_apps_per_user`), so at most 1.5 GiB.
- **Two ways to be full.** On default settings one store stops near 140 MiB of snapshot, because the container's memory budget (243 MiB of estimate) is reached first. A person who fills one store sees the memory message, "The store has reached the memory available to it; forget memories to make room" (507 `resource_exhausted`, no reason). The cap is reached across several stores, or by one store in containers of 2,048 MiB, and answers "Storage is full: 256.0 MiB of 256.0 MiB used. Forget memories to make room." (507 `resource_exhausted`, reason `quota`). Both refuse writes and imports only: reads, forgets and embeddings go on, and a forget makes room for the next write.
- **Changing it.** Lowering a cap below an account's usage refuses its writes at once; saves that do not grow a store still go through. A restore is never refused; if it leaves an account over its cap, writes are refused until forgets bring it under.
- **Container code cannot pass it.** A container must reserve room with the router before it accepts a write, and the router checks every upload against a line a little above the cap (the cap plus a quarter, at least 64 MiB more), so even a container that has been broken into keeps an account's live data under that line.
- **The bucket holds more than the cap.** The cap counts the files needed to open the latest state and the files held by keeps. Files shared by several keeps count once toward the keeps. The bucket also keeps older snapshots for thinning's windows, the undo point of each forget for a day, and whatever a broken-into container uploads within the hourly upload budget. On one host with a small disk, lower `limits.upload_bytes_per_hour`.

The web UI shows "x of y used" on the Apps page and on a shared app's row; `GET /v1/session` carries the caller's `quota`, and each shared app in `GET /v1/stores` its own. On a local install with a cap, that figure can trail the room a store has just reserved by up to a minute.

## Key lifetime

`limits.key_max_days` (365) is the longest lifetime a person may give an API key, from 1 to 3,650 days. New and rotated keys get 90 days by default, or the maximum when it is lower. Lowering it later does not shorten keys that exist.

## Logs

The server logs JSON lines to standard output: `docker compose logs router` on one host, the log groups `/<name>/router`, `/<name>/user` and `/<name>/lifecycle` in CloudWatch on AWS (kept 30 days). A local install logs to `~/.knoggin/logs/daemon.log`. Set the level with `log.level` (`info` by default).

Logs never hold memory text, keys, tokens, emails or names: only IDs, route and tool names, codes, counts, sizes and durations. Keep it so in front of Knoggin: no proxy, load balancer or tunnel may log request addresses.

## Admin commands

Admin commands run where the router runs, with its config, and act on the state database, the bucket and the key directly. When a running router must act, for example to park a container, they leave a request that the router carries out within 30 seconds.

- **One host:** `docker compose exec router knoggin admin <command>`.
- **AWS:** a one-off task with the router's task definition ([Deploy on AWS](deploy-aws.md#admin-commands)).
- **Kubernetes:** `kubectl -n <namespace> exec deploy/<name>-router -- knoggin admin <command>` (`<name>` is the release name, or `<release>-knoggin`; [Deploy on Kubernetes](deploy-kubernetes.md#upgrades-admin-commands-uninstall)).

| Command | What it does |
| --- | --- |
| `admin selftest` | Checks the database, the key and the bucket |
| `admin snapshots --store <id>` | Lists a store's snapshots with the path of each in the bucket, how it is stored (`storage`, `prev`), why it is retained (`retainedBecause`), when it is removed (`removeAt`, `removeBecause`) and whether it is from before a forget (`holdsForgotten`) |
| `admin full-copy [--store <id>]` | Unavailable on the hosted server in this release. The command exits 1. On a local install use `knoggin snapshots now --full` or `knoggin snapshots now --all --full` |
| `admin restore --store <id> --snapshot <generation>-<sequence>` | Restores a store from a snapshot; `--at <time>` picks the newest at or before a time (RFC 3339, or `YYYY-MM-DD HH:MM` in UTC). `--undo <restore id>` undoes the store's last restore. `--undo-forgets` confirms that forgotten memories come back. `--cancel` takes a restore back |
| `admin retire-before now` | Parks the containers started before now, a few at a time. Also an RFC 3339 time, or `clear` |
| `admin retire-before clear` | Removes the time, and lets the routers launch user containers again after `--stop-all` (for example after a failed uninstall). Before any router has started against the state database it has nothing to clear: it says so, writes nothing and exits 0 |
| `admin retire-before now --wait 300` | Then waits up to 300 seconds (at most 3600) until none of those containers runs; exits 1 if some still do |
| `admin retire-before now --wait 300 --stop-all` | Kubernetes only: the chart's uninstall step. Before the wait it stops launches: no router starts a user container, so the pool stays empty and a request that needs a new container gets `unavailable` (`Retry-After: 30`), while running containers still park and save. After the wait it stops every user pod (each parks and saves first) and waits up to 150 seconds until none is left; exits 1 if the wait failed or pods remain. Launches stay stopped until `admin retire-before clear`; `GET /v1/admin/status` shows `pool.launchesStopped: true` meanwhile |
| `admin rotate-master-key` | Replaces the master key, the state key and the field key, and seals every record again; everyone signs in again (below). `--prepare` and `--prepared` split it in two where the key files are read-only |
| `admin internal-cert --out-dir <dir>` | Makes the routers' shared internal certificate and key |
| `admin users remove --subject <subject>` | Removes a person, as the Users page does: their sessions end and the keys of their own stores stop, for good. `--email <address>` removes every account whose verified email that is, ignoring letter case. Exits 0 when the person is removed or was already, 1 when nobody matches |
| `admin snapshot inspect <file>`, `admin snapshot export <file> --out <file>` | Reads a downloaded snapshot (below) |

After an uninstall the stop stays in the kept state database. The chart clears it when it installs again; without the chart, run `knoggin admin retire-before clear` before or after reinstalling.

Store IDs are in the web UI's Users and Server status pages. `--json` prints any command's output as JSON.

## Sizing

Count containers, not users: one for each active user, one more for each active isolated app, and one more for each active shared app. Size for up to 6 per heavy user. A container parks after 10 idle minutes.

| | AWS on EC2 hosts (`user_compute = "ec2"`, default) | AWS on Fargate (`user_compute = "fargate"`) |
| --- | --- | --- |
| Memory per container | 1,536 MiB | 2,048 MiB recommended |
| CPU per container | A share of the host; bursts to the host | 0.5 vCPU by default, a hard cap |
| `containers.max` | `max_hosts` times the containers per host | `max_containers` |
| Memory for a container's open stores, `(memory - 928 MiB) × 0.4` | 243 MiB | 448 MiB at 2,048 MiB |
| Containers per heavy user | Up to 6: 9 GiB of container memory | Up to 6: 12 GiB at 2,048 MiB |
| Storage per user | 256 MiB (`limits.stored_bytes_per_user`) for the personal store and every app they own that is not shared; a shared app has 256 MiB of its own (`limits.stored_bytes_per_shared_app`) | The same |
| Bucket per store | About 38 automatic restore points for a store that is written all the time (the newest, one per 10 minutes for an hour, one per hour for a day, one per day for `retention.days`). Points on one chain share snapshot files, plus each forget's undo point for a day, a waiting restore's target, the snapshots newest before the last three restores, and up to eight restore copies set apart; a store that is not written keeps only its newest. With `undelete_days` set, deleted snapshots stay that many days more as old versions | The same |

One host has no compute rows of its own: its user containers take `containers.memory_mib` (1,536 MiB by default) each, and `containers.max` bounds how many run.

[Deploy on AWS](deploy-aws.md#hosts-or-fargate) explains the choice and the host sizes.

## Upgrades and rollout

A user's container never changes build in place. It parks, and the user's next request gets a container of the new build.

- **One host:** set the new digest in `.env`, then `docker compose pull && docker compose up -d`. Containers park and requests can see `unavailable` while the router restarts.
- **AWS:** copy the new image into ECR, set `image` and apply the module. Routers roll one at a time. New claims switch to the new build as soon as one of its containers is ready. Containers of the old build park when idle, and at the latest after `containers.max_lifetime_hours` (24).
- **Kubernetes:** run `helm upgrade` with the new chart, then `helm test`. Routers roll one at a time, and containers of the old build park as on AWS ([Deploy on Kubernetes](deploy-kubernetes.md#upgrades-admin-commands-uninstall)).

During a rollout on AWS, watch `knoggin_claims_total` with a failed `outcome`. A build that starts but fails its first claim takes every new claim until you roll back, and `knoggin_rollout_stalled` stays 0 because its containers do become ready. To roll back, apply the previous digest. To move everyone to a new build sooner, run `admin retire-before now`.

Do not skip a release whose notes say it changes the internal protocol.

During a rolling upgrade, old and new routers continue to serve ordinary snapshots, forgets and restores. Use the worker image and launch settings for each router's build. Deferred hosted forgets, their background jobs and explicit full-copy requests stay off after the roll as well. This applies to one-host and Kubernetes servers and to direct AWS and Google deployments. The local daemon supports [deferred forgets and manual full copies](local-install.md#snapshots-and-restore).

### Startup with prepared state

The default router initializes state. For a new deployment that separates preparation from runtime, first start a default router with the privileged preparation identity, the configured keys and the usual bucket, sign-in and launcher settings. It migrates the PostgreSQL database or creates the wrapped state key in an empty DynamoDB table, then initializes the schema record and field key. Wait for readiness and stop that router before handing off to the runtime identity.

On builds that support initialized-only startup, set the option for your backend under `[state]`.

| Backend | TOML setting | Environment override |
| --- | --- | --- |
| PostgreSQL | `postgres_migrate = false` | `KNOGGIN_STATE__POSTGRES_MIGRATE=false` |
| DynamoDB | `dynamodb_initialize = false` | `KNOGGIN_STATE__DYNAMODB_INITIALIZE=false` |

Use the prepared database and keys with the router, lifecycle task and ordinary admin commands. The router checks existing state before startup and on `/readyz`. Missing or unreadable metadata, a newer schema or unfinished key rotation prevents strict startup. The runtime still needs its ordinary state and bucket access. For rotation, stop the router and lifecycle task and use the privileged [offline command](#rotating-keys).

## Forgets

A hosted forget that removes memories reports success after a standalone snapshot without those memories commits. This applies to a single memory, a batch, or the memories in a deleted namespace. Ordinary saves can still write incremental snapshots. The hosted router schedules no follow-up full copy or hourly recovery job for a forget. On a [local install](local-install.md#snapshots-and-restore), a forget can save a change file first, and the daemon writes the full copy separately.

If the forget cannot be saved, it can answer `unavailable` with reason `not_saved` and `Retry-After`. Retry with the same idempotency key. When the hourly upload allowance is used up, writes and forgets can answer `rate_limited`.

The full copy starts the undo window. Older snapshots, including kept ones, become eligible for removal at the end of the UTC hour containing the 24-hour mark after that commit. Check the scheduled removal in **Snapshots** or `knoggin admin snapshots`. The lifecycle task removes eligible objects on a successful pass. Bucket versioning and backups can retain copies after that deletion. Deleting an app and memories fading over time follow their own schedules.

Keep the clocks of the routers and the lifecycle task in sync, for example with NTP. A router sets the removal time by its clock, and the lifecycle task carries it out by its own: a lifecycle clock that runs ahead removes the snapshots earlier by as much, and shortens the day to undo a forget; one that runs behind keeps them longer.

## Restoring a store

People restore their own stores from the web UI and the API (`POST /v1/stores/<id>/restore`, or `POST /v1/restore` with a key made with `snapshots:manage`), and a server admin may do so on any store: the router saves and closes that one store in its container, then opens it again, and the open loads the snapshot. Nothing else in the container pauses; when the container does not answer in 10 seconds it is asked to park, and the open waits for that. When the container is already parking, the open waits for its park. If that park fails and the container serves again, the store is closed there; a save refused for the storage allowance or the upload budget drops the restore, which never took effect, and the container goes on serving with its changes. A restore that ends or is cancelled while the container parks takes back the park it asked for, so a park that fails does not get the container stopped later. A restore that still waits 5 minutes after it was asked for is also opened by the router that runs the reconcile loop, so a router that stops, even for hours, does not leave it waiting. One whose store still cannot be opened 3 hours after it was asked for is dropped the same way: it never took effect, and the store's last restore stays as it was and can still be undone. When the router that took it had stopped, the reconcile loop's router drops it only 3 hours and 5 minutes after it began opening it, or 5 minutes after a save before it was refused, and the store then shows no last restore. A restore asked for with `admin restore` is left to the store's next open, as step 2 below says. Each such drop counts in `knoggin_restores_total` as `failed`. The restore route answers 202 with the restore's `id`, and `GET /v1/stores/<id>/restore` then shows the store's last restore. A restore dropped after that answer keeps no reason and leaves the last restore as it was, so a client that watches it compares the `id`: another restore, or 404, means it was dropped and nothing changed. `knoggin restore` says so. A store is restored at most once in 5 minutes and 6 times an hour; an undo of its last restore skips the 5 minutes. The operator's command below is not held to that rate and works while the routers are down.

1. Find the store's ID, and pick a snapshot from `admin snapshots --store <id>` or the Server status page. Names look like `0000000003-0000000007`. The list shows every snapshot object in the bucket, also uploads that were never committed: a container uploads a snapshot, then commits it, and the store records only its newest committed name. When two snapshots are marked `newest`, the higher one was never committed: its container stopped before the commit, or was broken into and uploaded it. An older snapshot can also be such an upload. Restore one only when you know where it came from. The store's next open loads the higher of the two, and it then becomes the store's newest; if you do not trust it, restore the lower one before the store is opened again.
2. `admin restore --store <id> --snapshot <name>`. The container that serves the store is asked to park; the command waits up to 150 seconds. If it times out, the restore happens at the container's next park.
3. At the next open the store loads that snapshot and saves it again as the newest. Until then, writes to it answer `unavailable`.

A restore takes effect when the store is next opened. Only one waits at a time; `--cancel` takes it back and leaves every scheduled removal in place. A waiting restore is dropped, and the store opens from its newest snapshot, when its snapshot was removed first, when it waited longer than `retention.days`, or when a forget was accepted after it was asked for, even with `--undo-forgets`; ask for it again then. A restore that is cancelled or dropped after a container has already loaded it never takes effect, and neither does one whose first save lands only after the snapshot it restores has fallen behind a forget's day: that container's save of the restored copy is refused, and the store opens again from its newest saved snapshot, never from that copy. The copy is kept apart and counts as the snapshot it was restored from: `admin snapshots` shows it as holding forgotten memories when that snapshot does, restoring it needs `--undo-forgets` within the day, and it is removed together with that snapshot, at the next lifecycle pass if that day is already over. A copy whose container stopped before its save landed is set apart when the store is next opened. A store keeps the copies of at most eight such restores apart: when a ninth is set apart, the oldest copy is removed at the lifecycle task's next pass, and `admin restore` refuses it from then on, with or without `--undo-forgets`. It holds what the snapshot its restore named holds, so restore that snapshot instead.

**Undoing a forget.** A snapshot from before a forget (`holdsForgotten`) brings the forgotten memories back, so the command refuses it without `--undo-forgets`. A restore completed within the undo window calls off the removal that forget scheduled. An undo covers the forgets accepted before it was asked for. If a forget is accepted after that, the undo is dropped before it takes effect and nothing comes back. Ask for it again and the new restore undoes that forget too. Once the window ends, the ordinary restore refuses the older point even if the lifecycle task has yet to remove the file. A later restore to a snapshot from the time the memory was forgotten counts as a new forget. Snapshots made while the memory was back follow the new removal schedule, including kept ones. Only a person can undo a forget.

A restore itself deletes nothing, so you can undo it: `admin restore --store <id> --undo <restore id>` (the ID of the store's last restore) restores what the store held before it, unless that brings a forget back into force. That is the snapshot the store was opened from or last saved, also an upload a stopped container never committed and the next open loaded. It is kept for `retention.days` after the restore (`retainedBecause` `before_restore`), for the three most recent restores of a store. If the chosen snapshot cannot be read (`snapshot_unreadable`), is too large for the container (`out_of_memory`), is from a newer build (`format_too_new`) or its master key is gone (`key_unavailable`), the restore fails with that reason and the store opens from its newest snapshot; pick another.

## Snapshots and restores across stores

**All my stores** covers your personal store and your private apps. Shared apps have links to their own Snapshots screens. An administrator can open a user's scope from **Users** or choose **Whole server** to include shared apps.

A set saves each store within the seconds the pass takes. Before restoring a set or a time, review the preview's actual point for each store and confirm within an hour. The run skips any store whose pick changed after the preview. Closed stores normally wait until they next open. If the router stops during the restore or its undo, use **Resume** in **Restores**. A confirmed run can resume with the same plan after the preview's confirmation window closes.

The hosted routers in this release refuse `full: true` for both a single store and a scope with HTTP 400 `invalid_argument`, field `full`, and the message “Hosted full copy is unavailable in this release.” During a roll, an older router can reject the field when it parses the request. Ordinary snapshot capture remains available.

If the router is down, use `knoggin admin snapshots --user <id>` or `--all` to inspect the stored points and see which stores were skipped. `knoggin admin restore --user <id> --at <time>` and `knoggin admin restore --all --at <time>` schedule a restore for each eligible store. Use `--undo <restore id>` in place of `--at` to cancel waiting restores and undo completed ones that have had no later restore. The requests take effect when the stores next open. A scope restore that brings forgotten memories back needs to open the store immediately. The offline command reports those stores individually and directs you to the running server's Snapshots screen.

## Bring a deleted snapshot back from bucket versions

Only on AWS with `undelete_days` above 0 ([Deploy on AWS](deploy-aws.md#restore)), and only for about that many days after the delete. Use operator credentials: the bucket policy keeps both Knoggin roles away from old versions.

1. **Find the delete markers** for every file on the snapshot’s path. `knoggin admin snapshots` shows the full copy followed by its changes while the point is listed. To find removed files, run `aws s3api list-object-versions --bucket <bucket> --prefix stores/<store id>/snap/`. Each absent file has a `DeleteMarkers` entry with `IsLatest: true`. A change file’s name identifies its predecessor.
2. **Remove each marker, full copy first:** `aws s3api delete-object --bucket <bucket> --key <key> --version-id <the marker's VersionId>`. That file becomes the current object again.
3. **Restore the store** from it, as in [Restoring a store](#restoring-a-store). A path recorded in state as definitively refused stays ineligible after bucket recovery. The operator's inventory lists those points with `removeBecause: commit_refused`. The lifecycle task keeps a snapshot that a restore waits on, so do this right away. If the snapshot was removed because it was older than a forget, add both flags: `admin restore --store <id> --snapshot <name> --below-floor --undo-forgets`. They move the store’s removal line down to the full copy on that snapshot’s path, so the lifecycle task keeps it, and the forgotten memories come back with it. The old line comes back a day later either way: the restored store keeps the memories, and if the restore is cancelled or dropped instead, that snapshot is removed again then. For a store that was erased, there is no store to restore: read the snapshot as in [Recovering a store from the bucket](#recovering-a-store-from-the-bucket).

## Rotating keys

After a leak of the master key, the state key or a database dump with them, rotate every key: `admin rotate-master-key` on a server, `knoggin key rotate` on a local install. One command does all of this, and no step can be left out:

- **The master key** gets a new current key in a key file (one host, local). The old keys stay in the set, because older snapshots name them. On AWS, KMS rotates its own key material every year, and every store gets a new data key at its next open.
- **The key that seals the state database's records** is replaced: the state key file on one host, the `state-key` item on AWS, the state file's own key on a local install.
- **The field key**, which seals names and emails and names the sign-in index, is replaced.
- **Every record** is sealed again under the new keys, every session ends and every container is retired. Everyone signs in again.

What it needs: on a server, no running containers and the routers and the lifecycle task stopped. First run `admin retire-before now` and wait until it reports 0 active leases, then stop them. The command refuses while a lease is active. On a local install, the daemon stopped. The outage lasts as long as the walk over the database: seconds for a small server.

What stays true afterwards:

- Snapshots written before the rotation stay readable to whoever holds the old master key until they expire: automatic snapshots within `retention.days` (7), and the newest snapshot of a store that has not been written since, on a server as on a local install, until it is next written. Old local state files keep their old key, and `knoggin state use-previous` still opens them.
- API keys keep working: they are not sealed with the field key.
- A rotation cannot take back what a leaked key already read.

**The state keys it replaced.** At the end, the rotation removes the state keys it replaced from the state key file (one host). Where it cannot write the file, it lists the keys left in it as `removableStateKeys` (the ID `local:<id>` is the entry `<id>` of the file's `keys`). Once the rotation has finished, remove them from the file. This is required when you rotate because a key leaked: a replaced key left in the file can be accepted again during a later rotation by whoever can write the database and puts back old copies of the records that say which state key it is under. On AWS the `state-key` item keeps no replaced key. Keep the old keys of the master key file: snapshots written before the rotation name them.

**If it stops part-way,** the router, the lifecycle task and the other admin commands refuse to start, with a message that names the command. Run it again: it finishes the rotation with the keys the stopped run made, and nothing is lost. It then reports the state key and the field key as `replaced by an earlier run`; if no rotation was started before, run it once more to replace them. A local install's state file changes only once, at the end, so a stopped `knoggin key rotate` leaves it as it was.

**If the schema record is missing,** the rotation refuses: `the schema record is missing: restore it from a backup before rotating`. The record says which state key the database is under, so without it no key can be trusted to open the other records. Restore it from a backup of the database, then rotate.

**Key files on a read-only mount** (a Kubernetes Secret), where the command cannot add a key:

1. Where the key files can be written, run `knoggin admin rotate-master-key --prepare` with the same `keys.master_key_file` and `state.postgres_doc_key_file`. It touches no database and removes no key: it adds a new current key to each file. Running it again before `--prepared` only adds another key. Keep a copy of the files from before.
2. Put the new files in place, stop the routers and the lifecycle task, and run `knoggin admin rotate-master-key --prepared`. It uses the files as they are, and refuses unless each holds its new key (a master key that wraps nothing yet, a state key the database does not open under yet) or a rotation is unfinished. On AWS, where the state key is in the table, it replaces that one itself.
3. Once it has finished, remove the state keys it lists as `removableStateKeys` from the state key file, where it can be written, and put the file in place again. This is required when you rotate because a key leaked (above).

An interrupted `--prepared` is finished by running `--prepared` again, also after another `--prepare` in between: the database records which state keys the stopped run sealed records under, and the next run reads with them. Do not remove a state key from the file while a rotation is unfinished: the command then refuses, names the state key file and asks for the keys the database is under or that run used.

Until step 3, the state key file holds the old state keys beside the new one; the routers read only the new one. `--prepare` never removes a key.

**API keys:** users rotate their own in the web UI ([Apps and API keys](apps-and-keys.md)).

**After a container compromise,** run `admin retire-before now`. It ends every container's keys within minutes: every open of a store makes a new data key, so the containers that follow write under keys the old ones never had. Without it, a container's keys end at its next park, at the latest after `containers.max_lifetime_hours` (24).

## After a router compromise

A compromised router reads every store it opens, and every request and answer that passes through it. Rotate every key ([Rotating keys](#rotating-keys)), replace the router's image and credentials, and find out what it read. Count as read:

- every store used through the router in the window of the compromise, and every store whose container ran during it: the router can send any request, an export too, to a container that is already running, without a new key. Containers run up to `containers.max_lifetime_hours` (24), so take every store opened in that many hours before the window as well;
- on AWS, every store named in the router's KMS calls in the window. Each open of a store makes its new data key with a `GenerateDataKey` call, and reads its newest snapshot's key with a `Decrypt` call, both by the router's task role (`<name>-router-` followed by a generated suffix; the role `<name>-router-exec-…` only starts the task) and both with the store's ID in their encryption context (`knoggin:store`), recorded in CloudTrail. List both kinds of event for that role, for example in CloudTrail's event history or with CloudTrail Lake; each event's `requestParameters.encryptionContext` names a store.

On one host and on Kubernetes with a key file, nothing records an unwrap: treat every store as read.

## Recovering a store from the bucket

If the state database is lost and cannot be restored, every store can still be read from its snapshots with the master key alone.

1. **Find the newest snapshot** of the store: the object with the highest name under `stores/<store id>/snap/` in the bucket.
2. **Download it** with the bucket's own tools, for example `aws s3 cp s3://<bucket>/stores/<store id>/snap/<name>.kgs .`
3. **Look at it:** `knoggin admin snapshot inspect <name>.kgs` prints its header and needs no key.
4. **Export it:** `knoggin admin snapshot export <name>.kgs --out store.jsonl`. This unwraps the snapshot's key with the configured key provider, so it needs the master key:
   - **One host:** run it in a one-off container of the router, with the download in a mounted folder:

     ```sh
     docker compose run --rm --user "$(id -u):$(id -g)" -v ./recover:/recover \
       router admin snapshot export /recover/<name>.kgs --out /recover/store.jsonl
     ```

   - **AWS:** only the router's task role may use the KMS key. Run the export where that role applies, or have a key administrator add your role to the key policy for the time of the recovery and take it out afterwards.
5. **Import it** into a store of a working deployment, with the SDK's `import_`, or `knoggin import` on a local install. The file is plain text: delete it when you are done.

If the newest snapshot cannot be read, try the one before it.

## See also

- [Deploy on one host](deploy-one-host.md), [Deploy on AWS](deploy-aws.md), [Deploy on Kubernetes](deploy-kubernetes.md)
- [Security](security.md)
