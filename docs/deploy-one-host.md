# Deploy on one host

The one-host stack runs the Knoggin server on a single machine with Docker Compose. It is for trying the server, and for a small group who trust each other and the host. The files are in `deploy/docker/`; its `README.md` is the short version of this guide.

## What runs

| Service | Job |
| --- | --- |
| `proxy` | Caddy: TLS on ports 80 and 443. The only service with published ports |
| `router` | Checks every request's credential and forwards it to the user's container. Holds the keys |
| `launcher` | The only service with the Docker socket. Starts one plain container per active user, on a network of its own |
| `lifecycle` | Every 10 minutes: thins old snapshots and erases deleted data |
| `db` | Postgres, the state database. Every record in it is sealed |
| `backup` | A `pg_dump` at 03:00 UTC every night, to `./backups`, one file per weekday |
| `s3`, `s3-init` | A SeaweedFS bucket, for trials only (profile `local-s3`) |
| `s3-gate` | The router's only road to `s3`: passes reads and create-only uploads, refuses deletes and overwrites (profile `local-s3`) |

A user's container loads that user's stores from the bucket, serves them, and parks after 10 idle minutes. It has no disk, no credentials and no way out but the router.

## Before you start

- Docker Engine 28 or newer with cgroup v2, and OpenSSL.
- A DNS name for the host, with ports 80 and 443 open.
- An OpenID Connect identity provider, with a web application whose redirect address is `https://<your name>/auth/callback`. See [Sign-in](sign-in.md).
- Set the host's core pattern so that no core dump lands on disk:

  ```sh
  sudo sysctl -w kernel.core_pattern='|/bin/false'
  ```

  Put the same line in a file under `/etc/sysctl.d/` so that it survives a reboot.

## Start

From `deploy/docker/`:

1. `cp .env.example .env`. Set `KNOGGIN_IMAGE` to the release image by digest (the release notes give it) and `KNOGGIN_DOMAIN` to your host name.
2. `cp config.example.toml config.toml`. Fill in `[auth]`: the issuer, the web client ID, and who is an admin (`admin_subjects` is safer than `admin_emails`). Set who may use Knoggin with `allowed_emails` or `allowed_email_domains`: the router does not start until one is set, or until you set `open_sign_up = true` to give everyone your provider admits an account. A domain list is only as strict as the domain; a public mail domain is open sign-up by another name. Set `containers.max`: the host's memory less 2 GiB, divided by `containers.memory_mib` (1,536 by default). 4 fits a host with 8 GiB. `limits.stored_bytes_per_user`, `limits.stored_bytes_per_shared_app` (0 turns a cap off), `limits.key_max_days` and `containers.max_per_user` (6; 1 is refused) are in the file with their defaults.
3. `./make-secrets.sh`, once. It writes every secret into `./secrets` (folder mode 0700, files 0444) and asks for the web client secret. **Copy `secrets/master_key` and `secrets/state_key` somewhere away from this host.** Without either, the data cannot be read.
With AuthKit, to remove a person within a minute of their deletion in WorkOS ([Sign-in](sign-in.md)): run `./make-secrets.sh --workos-key` (it asks for the key, hidden), set `KNOGGIN_WORKOS_API_KEY_FILE=./secrets/workos_api_key` in `.env` and `workos_api_key_file = "/run/secrets/workos_api_key"` in `config.toml`. Without them nothing changes.
4. `docker compose up -d`.
5. Check: `docker compose exec router knoggin admin selftest` tests the database, the key and the bucket.

Then open `https://<your name>` and sign in. Agents connect to `https://<your name>/mcp` ([Connecting agents](connect-agents.md)).

## Secrets

Every secret is a file in `./secrets`, mounted read-only into only the services that need it. Nothing secret is in `config.toml` or `.env`. The folder's mode keeps other accounts on the host out.

| File | Used by | What it is |
| --- | --- | --- |
| `workos_api_key` | router | Optional: the WorkOS API key (see Start) |
| `master_key` | router | Wraps every snapshot's data key |
| `state_key` | router, lifecycle | Seals and authenticates every record in Postgres: a row changed without it does not open |
| `postgres_url`, `postgres_url_lifecycle`, `postgres_url_backup`, `postgres_superuser_password` | router, lifecycle, backup, db | Database logins. The lifecycle login can only read and delete; the backup login can only read |
| `s3_credentials`, `s3_credentials_lifecycle` | router, lifecycle | Bucket keys |
| `internal_secret`, `internal_cert.pem`, `internal_key.pem` | router | The link between the router and the containers |
| `launcher_token` | router, launcher | The launcher's shared token |
| `web_client_secret` | router | The identity provider's web client secret |

## Your own bucket

The bundled SeaweedFS is for trials: its internal interfaces have no sign-in, so it sits on a network of its own, `bucket`, which only the lifecycle task and `s3-gate` join. The router reaches the bundled bucket only through that gate, which refuses deletes and overwrites (`s3-gate.Caddyfile`), so the router's self-test finds that its key cannot delete. Only the lifecycle task deletes snapshots. The bundled bucket keeps current objects only. Older snapshots become eligible for deletion after the [undo window](operations.md#forgets). For real use:

1. Point `[storage]` in `config.toml` at your S3-compatible bucket (`bucket`, `region`, `endpoint_url`, `force_path_style`).
2. Remove the `KNOGGIN_STORAGE__ENDPOINT_URL` line from the router in `compose.yaml`, so that the router uses that bucket and not the gate.
3. Give the router a key that can read, list and create objects but not delete them, in `secrets/s3_credentials`. Give the lifecycle task a key that can also delete, in `secrets/s3_credentials_lifecycle`. The router refuses to start with a key that can delete.
4. Bucket versioning and bucket-side backups can retain copies of forgotten memories or erased stores after the lifecycle task deletes the current objects.

   Knoggin thins snapshots by their restore paths. Leave current objects under `stores/` free of age-based expiration rules so a change file can still reach its full copy.
5. Drop `local-s3` from `COMPOSE_PROFILES` in `.env`.
6. Run `docker compose exec router knoggin admin selftest`. The router also runs it at every start and refuses a bucket that fails.

## Upgrade

```sh
docker compose pull && docker compose up -d
```

Set the new image digest in `.env` first. On stop the router parks user containers. Requests can see `unavailable` while the router restarts, and the next request starts a container of the new build. This server continues to save full snapshots for forgets. For separate database preparation and runtime identities, see [Startup with prepared state](operations.md#startup-with-prepared-state). Do not skip a release whose notes say it changes the internal protocol.

## Backups

- **Snapshots** in the bucket are encrypted. The lifecycle task keeps the newest one, then one per 10 minutes for an hour, one per hour for a day, and one per day for `retention.days` (7) days. A forget gives older snapshots their own removal schedule. See [Forgets](operations.md#forgets).
- **The database** is dumped every night to `./backups/knoggin-<weekday>.sql`. A dump shows only record keys (IDs and hashes), version numbers and expiry times; every document in it is sealed. Keep the folder private all the same, and copy it off the host.
- **The keys:** keep copies of `secrets/master_key` and `secrets/state_key` away from the host. A dump without the state key, or a snapshot without the master key, is unreadable.

**Restoring the database** from a dump, with the router and the lifecycle task stopped:

```sh
docker compose stop router lifecycle
docker compose rm -sf db
docker volume rm <project>_db-data          # the project is the folder name unless you set one
docker compose up -d db
docker compose exec -T db psql -v ON_ERROR_STOP=1 -U postgres -d knoggin < backups/knoggin-<weekday>.sql
docker compose up -d
```

A restored database brings back what was true when the dump was made: API keys revoked since then work again, ended sessions come back, and users removed since then return. Revoke those keys and remove those users again. To restore one store from an older snapshot, see [Operations](operations.md).

## Rotating the keys

Rotation replaces the master key, the state key and the field key, and seals every record of the database again. It needs every container gone and the router and the lifecycle task stopped:

```sh
docker compose exec router knoggin admin retire-before now   # repeat until it says 0 leases are active
docker compose stop router lifecycle
docker compose run --rm --user "$(id -u):$(id -g)" -v ./secrets:/rotate \
  -e KNOGGIN_KEYS__MASTER_KEY_FILE=/rotate/master_key \
  -e KNOGGIN_STATE__POSTGRES_DOC_KEY_FILE=/rotate/state_key router admin rotate-master-key
docker compose start router lifecycle
```

It adds a new master key to `secrets/master_key` (the old ones stay, because older snapshots name them), replaces the key in `secrets/state_key`, and seals every record under the new keys. Everyone signs in again; API keys keep working. Copy both files away from the host again. If the command stops part-way, the router refuses to start and says so; run the command again and it finishes. If `secrets/state_key` cannot be written at the end, the command lists the state keys left in it as `removableStateKeys`: remove them from the file once it has finished, which is required when you rotated because a key leaked. [Operations](operations.md#rotating-keys) says what a rotation does not change.

## Sandbox user containers with gVisor (optional)

By default user containers run on Docker's default runtime, so they share the host's kernel: a container that breaks out through a kernel flaw reaches the host and the other containers on it. [gVisor](https://gvisor.dev) puts a kernel of its own, running in user space, between each user container and the host, so a breakout must first get through gVisor. The router, the database and the other services keep Docker's default runtime.

1. Install gVisor on the host ([install guide](https://gvisor.dev/docs/user_guide/install/)), then register it with Docker: `sudo runsc install && sudo systemctl restart docker`.
2. In `config.toml`, under `[containers]`, set `runtime = "runsc"`.
3. `docker compose up -d --force-recreate launcher router`.
4. Check a user container: `docker inspect --format '{{.HostConfig.Runtime}}' <a user container>` prints `runsc`.

If Docker does not have the runtime the setting names, the launcher does not start and its log names the runtimes Docker has; the router then does not start either. Remove the setting to go back to Docker's default.

What it costs: every system call of a user container goes through gVisor, so work that calls the kernel often (embedding, writing snapshots, network traffic) is slower, and each container uses some more memory. gVisor needs a Linux host: Docker Desktop and OrbStack cannot run it.

Measured in one run on a GitHub-hosted ubuntu-24.04 x86 runner, embedding 1,500 memories in one user container (`memory_mib` 1,536): on Docker's default runtime 1.388 memories per second (0.72 s each), on gVisor 1.249 per second (0.80 s each), about 10% fewer. A container set up like a user container, limited to 64 MiB, that reads 256 MiB into one buffer ended with exit code 137 and `OOMKilled` true under both runtimes.

## Networks, metrics and logs

- The six networks take their ranges from `KNOGGIN_NET_PREFIX` (default `10.200`). A second stack on the same host needs another prefix.
- Only the proxy is a trusted proxy. To scrape the router's metrics (port 9091), give the scraper a fixed address in the lower half of the `edge` network and add it to `KNOGGIN_SERVER__TRUSTED_PROXIES` in `compose.yaml`. That address is then trusted like the proxy.
- **Nothing in front of Knoggin may log request addresses.** A request line can carry a search text, a tag or a one-time code. The bundled Caddy logs none. A proxy or tunnel of your own must not either.
- `docker compose logs router` shows the router's log. Logs never hold memory text, keys or tokens.

## The source offer

Knoggin is licensed under the AGPL, which gives the users of a network service the right to its source. Every deployment links to it: the setting `source_url` (default `https://github.com/knoggin-memory/knoggin`) appears in the web UI, in the session route and at the end of the MCP server instructions. **If you deploy a changed version, set `source_url` to where your changed source is**, in `config.toml`.

## Next

Day-to-day work is in [Operations](operations.md).
