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

## API keys

A key looks like `knoggin_live_` followed by 43 characters. It is shown **once**, when it is made. Knoggin keeps only a hash of it and its first 8 characters, so that you can tell keys apart.

```sh
knoggin keys create --app research --name laptop-agent             # read and write, 90 days
knoggin keys create --app research --read-only --expires-days 30   # read only, 30 days
knoggin keys list --app research
knoggin keys revoke <key id> --app research
```

Without `--app`, these commands act on your personal store. On a server, make keys in the web UI's API keys page.

- **A key reaches one store**, with the permissions it was made with: read, or read and write. There is no write-only key.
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
- **From another account on the same machine:** `knoggin mcp --socket <path>` reaches the local install's key-only socket with the key ([Local install](local-install.md)).
- **By address:** send `Authorization: Bearer <key>` to `https://<your server>/mcp`. A local install has an address only with `server.bind` set, such as `127.0.0.1:7690`; then it is `http://127.0.0.1:7690/mcp`. Agents that can only run a command use `knoggin mcp --url <address>/mcp`, which reads `KNOGGIN_API_KEY` and refuses to send it over plain `http` to anything but a loopback address.
- **The Python SDK** reads `KNOGGIN_API_KEY` too ([Python SDK](python-sdk.md)).

A key cannot reach the account, other apps, other keys or admin pages. Only a signed-in browser, or on a local install your own account, can manage those.

## Where keys can be made

- **Local install:** only by you, on your machine: the command line, or the web UI opened with `knoggin open`. A browser that signed in through a tunnel cannot make, rotate or revoke keys.
- **Server:** in the web UI, while signed in. An agent's sign-in token cannot make keys.

See also [Connecting agents](connect-agents.md) and [Security](security.md).
