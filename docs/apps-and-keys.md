# Apps and API keys

An **app** is a separate store of memories for one agent or one program, with its own API keys. Your **personal store** is the one your own agents use by default. Apps keep stores apart: a key for one app reaches nothing else.

## Apps

Make an app in the web UI (Apps, then New app), or on a local install:

```sh
knoggin apps create research
knoggin apps list
knoggin apps delete research
```

- A name is 1 to 64 characters and unique among your stores, ignoring letter case.
- You can have up to 1,000 apps.
- Deleting an app stops its keys at once. The app can be brought back for `retention.soft_delete_days` (7 days by default), from the web UI; after that it is erased for good. A store brought back returns as of its last snapshot, so writes from the last seconds before the delete may be missing.

## Isolated apps

On a server, an app can run in a container of its own. Give an agent you do not fully trust an isolated app.

- **What it does.** A normal app is served by its owner's own container, together with the personal store and the owner's other normal apps. An isolated app is served by a container of its own, which can get that app's key and no other. Someone who breaks into the container of an isolated app reaches that app only; through a normal app they would reach the owner's personal store and other normal apps too.
- **Turning it on.** Tick "Run in its own container" when you make the app (Apps, then New app), or later in the app's settings. Through the API, send `"isolated": true` with `POST /v1/stores` or `PATCH /v1/stores/{id}`; `false` turns it off. App lists show a small "isolated" label, and every store answer carries `isolated`.
- **Changing it on an app in use** loses no write: the first requests to that app answer `unavailable` with `Retry-After` for a few seconds while it moves, and your own container may restart once.
- **It uses more of the server:** one more container while the app is in use. An owner's isolated and shared apps count toward one limit, by default 5 of them open at once besides the owner's own container ([Operations](operations.md#containers-per-user)). Past it, a request to one more of those apps is refused with 429 `rate_limited`, reason `containers_per_user`, and the web UI says "Too many of your isolated and shared apps are open at once. Try again in a few minutes." The personal store and normal apps are not refused.
- The personal store cannot be isolated. A shared app always has a container of its own, whatever the setting says, and its setting cannot be changed.
- **On a local install** an app cannot be isolated: every store is served by the one daemon. To keep an agent you do not fully trust away from your memories there, run it under another OS account and give it only an app key, which it uses through the key-only socket ([Local install](local-install.md)).

## Shared apps

On a server with sign-in, the owner of an app can share it with other people on the same server. Everyone in it works on the same memories: each person's web UI shows the others' changes as they land, and each memory's `savedBy` says who or which key wrote it.

- **Turning it on.** The owner turns sharing on in the app's overview, or with `PATCH /v1/stores/{id}` and `"shared": true`. A shared app runs in a container of its own and has a storage allowance of its own (256 MiB by default, `limits.stored_bytes_per_shared_app`). Existing keys keep working. One person may own at most 5 shared apps (`limits.shared_apps_per_user`; `0` turns sharing off), a deleted one included until it is erased; past that, turning it on answers 507 `resource_exhausted`, reason `shared_app_limit`. Turning it off needs everyone else out of the app first, and puts the app back under the owner's own allowance. The personal store cannot be shared.
- **Roles.** The owner may do everything, and is the only one who turns sharing on or off and deletes or undeletes the app. An app admin also adds people, changes roles and takes people out (never the owner), makes, rotates and revokes keys, renames the app and manages its snapshots. An editor reads and writes memories. A viewer reads and exports them; their writes are refused with `permission_denied`. Everyone in the app sees its people and its keys. The API names the roles `owner`, `admin`, `editor` and `viewer`, in `role` on every store answer.
- **Adding someone.** An app admin adds a person by the address they sign in with: `POST /v1/stores/{id}/members` with `{ "email", "role" }`. The person must have signed in to this server at least once; otherwise the answer is 404 `not_found`, reason `no_such_user`. When two accounts use the address, it is 409 `conflict`, reason `ambiguous_email`, and a server admin sorts it out. The person is in at once and sees the app in their Apps list, with who added them; Knoggin sends no message. An app holds at most 100 people, a person is in at most 100 shared apps, and one person may try at most 30 adds in any hour, failed ones included.
- **What adding costs.** An app admin can put an app into someone's list without asking them, and learns whether an address has an account on this server. Whoever is added can leave at any time, and an add never gets past the server's allow-list: someone who cannot sign in cannot use the app.
- **Leaving and taking someone out.** `DELETE /v1/stores/{id}/members/{userId}` with your own ID leaves; the keys you made keep working. With someone else's ID an app admin takes them out, and the keys that person made are revoked in the same step, unless `revokeKeys=false` is sent. Either way the person's next request to the app is answered `not_found`, and open event streams and transfers end within a minute. The owner cannot leave. `PATCH /v1/stores/{id}/members/{userId}` with `{ "role" }` changes a role.
- **Keys** belong to the app, not to whoever made them: a key keeps working when its maker leaves, unless it was revoked when they were taken out.
- **Snapshots.** A snapshot someone keeps stays kept when they leave or are taken out. Stop keeping, by the owner or any app admin, stops every person's keep of it, also after sharing was turned off.
- **Changes to this app.** Every change of people, roles, keys, the name, sharing and deletion, every keep, release, delete and undelete of a snapshot, and every restore asked for, undone or cancelled (and whether it brings forgotten memories back) is recorded in the same write as the change: `GET /v1/stores/{id}/changes` for the owner and app admins, oldest first, paged with `limit` and `cursor`. Entries are kept for a year. Reading and writing memories is not recorded there.
- **Containers.** A shared app's container counts toward its owner's limit whoever uses it, so a member who opens it often, or whose agent keeps restarting it, uses up the owner's allowance of container starts. A member then gets 429 `rate_limited`, reason `containers_per_user`, and the web UI says "This app cannot start right now because its owner has too many apps running. Try again in a few minutes."
- **A local install, or a server with sign-in off,** has one user. There every sharing route answers 409 `conflict`, reason `sharing_unavailable`. Give each agent a key instead.

## Storage

Your personal store and your apps share one storage allowance, 256 MiB by default on a server; isolated apps count toward it too. A shared app has an allowance of its own. The Apps page shows how much you use, as "x of y used".

When the allowance is used up, saves and imports answer 507 `resource_exhausted` with reason `quota`: "Storage is full: 256.0 MiB of 256.0 MiB used. Forget memories to make room." Reads and forgets go on, and forgetting makes room. A single store can also fill the memory its container gives it before the allowance is reached; that answer has no reason and says "The store has reached the memory available to it; forget memories to make room." See [Operations](operations.md#storage-per-account) for the settings.

## API keys

A key looks like `knoggin_live_` followed by 43 characters. It is shown **once**, when it is made. Knoggin keeps only a hash of it and its first 8 characters, so that you can tell keys apart.

```sh
knoggin keys create --app research --name laptop-agent             # read and write, 90 days
knoggin keys create --app research --read-only --expires-days 30   # read only, 30 days
knoggin keys list --app research
knoggin keys revoke <key id> --app research
```

Without `--app`, these commands act on your personal store. On a server, make keys in the web UI's API keys page.

- **A key reaches one store**, with the permissions it was made with: read, or read and write, and optionally `snapshots:manage` on top of both. There is no write-only key.
- **Snapshots with a key.** Any key lists its store's snapshots and its last restore (`GET /v1/snapshots`, `GET /v1/restore`). A key that writes may take one (`POST /v1/snapshots`); keys and access tokens hold at most 5 of a store's 20 manual snapshots between them, and a sixth replaces the oldest of theirs, never one a person made. Only a key made with `snapshots:manage` (`"permissions": ["memory:read", "memory:write", "snapshots:manage"]`) renames, keeps, deletes and restores, cancels and undoes a restore (`PATCH` and `DELETE /v1/snapshots/<id>`, `POST` and `DELETE /v1/restore`, `POST /v1/restore/undo`). No key and no access token ever brings forgotten memories back: `undoForgets` is refused for them. An access token lists and takes snapshots of the personal store, nothing more.
- **A read-only key** can recall and list, but never save, change or forget. A recall with it is not recorded either. It is how you stop an agent from saving: an agent with a read-write key saves without asking you.
- **Every key expires.** You choose when, from 1 day up to the server's maximum, 365 days unless the operator changed it; 90 by default. The web UI offers 7, 30, 90, 180 and 365 days, or a date. From 14 days before the end, or from halfway through a key's life when that is later, every answer carries the header `Knoggin-Key-Expires`, and the Python SDK warns once. A key's expiry never changes after it is made.
- **Rotating** a key, in the web UI, makes a new key with the same name and permissions and revokes the old one at once. The new key keeps the old one's lifetime unless you choose another.
- **Revoking** stops a key on its next request. An open event stream, export or import that uses it ends within a minute.
- A key gives access only; it encrypts nothing. Revoking or rotating it never touches your memories.
- **A key belongs to its store.** It acts for whoever the store belongs to now. When a person is removed, the keys of their own stores stop at once and for good, also if an admin later brings their data back ([Sign-in](sign-in.md#removing-someone)).
- A store holds at most 1,000 key records, revoked and expired ones included. Records leave 30 days after a key expired or was revoked, so normal rotation never reaches the limit.

## Using a key

Put the key in the environment variable `KNOGGIN_API_KEY`. Never write it into a config file.

- **With `knoggin mcp`** on a local install: the bridge sends the key, and the agent reaches that key's store instead of your personal one.
- **From another account on the same machine:** `knoggin mcp --socket <path>` reaches the local install's key-only socket with the key ([below](#keeping-an-agent-away-from-your-other-memories)).
- **By address:** send `Authorization: Bearer <key>` to `https://<your server>/mcp`. A local install has an address only with `server.bind` set, such as `127.0.0.1:7690`; then it is `http://127.0.0.1:7690/mcp`. Agents that can only run a command use `knoggin mcp --url <address>/mcp`, which reads `KNOGGIN_API_KEY` and refuses to send it over plain `http` to anything but a loopback address.
- **The Python SDK** reads `KNOGGIN_API_KEY` too ([Python SDK](python-sdk.md)).

A key cannot reach the account, other apps, other keys or admin pages. Only a signed-in browser, or on a local install your own account, can manage those.

## Keeping an agent away from your other memories

On a local install, give an agent one app and nothing else by running it under an OS account of its own, with that app's key, through the key-only socket ([Local install](local-install.md)).

1. Make the app and a key:

   ```sh
   knoggin apps create research-agent
   knoggin keys create --app research-agent
   ```

2. Once, with admin rights, make the agent's account and the socket's folder:

   ```sh
   # macOS: a random password that nobody keeps, and no place on the login window
   sudo sysadminctl -addUser knoggin-agent -password "$(openssl rand -base64 24)"
   sudo dscl . create /Users/knoggin-agent IsHidden 1
   sudo mkdir -p "/Library/Application Support/Knoggin/$USER"
   sudo chown "$USER" "/Library/Application Support/Knoggin/$USER"
   sudo chmod 755 "/Library/Application Support/Knoggin/$USER"
   # Linux
   sudo useradd --create-home knoggin-agent
   sudo install -d -m 755 /var/lib/knoggin
   sudo install -d -o "$USER" -m 755 "/var/lib/knoggin/$USER"
   ```

3. Set `server.key_socket` to `key.sock` in that folder, such as `/var/lib/knoggin/<you>/key.sock`, and restart Knoggin (`knoggin stop`, then `knoggin start`). Knoggin makes `~/.knoggin` and its data folder readable by you alone, but keeps the mode of one you made yourself: if you made either by hand, run `chmod 700` on it.

4. Run the agent as `knoggin-agent`, with the key in `KNOGGIN_API_KEY`, and have it start `knoggin mcp --socket <that path>`, or use the Python SDK with `socket_path=` ([Python SDK](python-sdk.md)). Install the `knoggin` program where that account can run it, such as `/usr/local/bin`.

What this gives you:

- The agent's account cannot open your own socket and cannot read your data folder, your key file or your keychain. It cannot put anything into the socket's folder. Its key reaches the one app and no control route: not your personal store, your other apps, your keys or your account.
- An app key used over your own socket keeps your own agents' memories apart, but it is not a wall between programs of one account: every program that runs as you is you, and can read your files.
- On a server, an app can be marked isolated to get a container of its own ([Operations](operations.md)). On a local install the wall is the OS account.
- An agent in a container or a virtual machine needs the socket's folder mounted into it, or the TCP listener (`server.bind`) with the risk described in [Local install](local-install.md).

## Where keys can be made

- **Local install:** only by you, on your machine: the command line, or the web UI opened with `knoggin open`. A browser that signed in through a tunnel cannot make, rotate or revoke keys.
- **Server:** in the web UI, while signed in. An agent's sign-in token cannot make keys.

See also [Connecting agents](connect-agents.md) and [Security](security.md).
