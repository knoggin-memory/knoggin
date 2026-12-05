# Local install

A local install is one program, the daemon, on your own machine, for you alone. Everything it keeps is encrypted on disk. This guide covers its files, the master key and its backup, what the encryption protects, export and import, snapshots and restore, and what to do when Knoggin says your data is locked.

## The files

Everything lives under `~/.knoggin/`, or under `KNOGGIN_HOME` when that is set.

| Path | What it is |
| --- | --- |
| `bin/knoggin`, `lib/` | The program and its ONNX Runtime library |
| `config.toml` | Settings, if you made the file. It holds no secret |
| `data/key-source.json` | Which master-key source is in use |
| `data/state/` | The local state database: apps, API-key hashes. Encrypted |
| `data/stores/<store id>/` | Snapshots of each store. Encrypted |
| `models/` | The embedding model. Not secret |
| `logs/daemon.log` | The daemon's log. It never holds memory text |
| `run/` | The lock file and the Unix socket `daemon.sock` |

The daemon refuses to start if another account can write to the home folder, the `run` or `data` folders, or the key file's folder.

**Snapshots after a forget.** The daemon reports success once it saves a snapshot without the forgotten memories. When the existing chain can take a change file, the daemon can save that file first. It schedules the full-copy attempt for 30 seconds after the latest saved forget or 10 minutes after the first waiting forget, whichever comes first. Closing the store or reaching a storage or chain limit can bring that attempt forward. After a restart, the daemon's startup and minute passes try to finish pending copies. Failed saves can delay completion.

The full copy starts the undo window. Older files, including kept snapshots, become eligible for removal at the end of the UTC hour containing the 24-hour mark after that save. The daemon removes them on a successful maintenance pass. **Snapshots** can show a waiting copy or a cleanup delay and shows the scheduled removal time once the full copy is ready.

**How agents reach it.** Your own programs talk to the daemon over the Unix socket `run/daemon.sock`, which only your account can open. That is the credential: `knoggin mcp`, the command line and the Python SDK need no key, and on this machine no address is needed. By default the daemon opens no TCP port for agents. For agents that can only connect by address, set `server.bind`; there every request needs an API key (see [Apps and API keys](apps-and-keys.md)). While Knoggin is stopped, another account on this machine can take that port and receive the keys sent to it, so use `knoggin mcp` where you can; the daemon logs a warning at start while the port is on. An agent that runs as another account on this machine, and a tunnel, use the key-only socket below. The web UI runs on a loopback port of its own that changes on every start.

**Settings** go in `~/.knoggin/config.toml` or in environment variables (`KNOGGIN_` plus the key path, with `__` between levels, such as `KNOGGIN_SERVER__BIND`). `knoggin config check` prints the effective settings. The ones most people touch:

| Setting | Default | Meaning |
| --- | --- | --- |
| `server.bind` | not set: off | A loopback address and port, such as `127.0.0.1:7690`, for agents that can only connect by address. With `127.0.0.1` the same port on `[::1]` is taken too; a port in use stops the start |
| `server.key_socket` | not set: off | The absolute path of the key-only socket (below) |
| `local.master_key` | `auto` | `auto`, `keychain` or `key_file`. Read on the first run only |
| `local.master_key_file` | `~/.config/knoggin/master.key` (with `KNOGGIN_HOME`: `<home>/master.key`) | The key file, when that source is used |
| `retention.days` | 7 | Days of daily snapshots kept, and how long a manual snapshot stays. Forgets follow their own removal schedule |
| `limits.kept_snapshots_per_store` | 10 | Kept snapshots per store. `0` refuses new keeps; snapshots kept already stay kept |
| `retention.soft_delete_days` | 7 | Days in which a deleted app or account can be undone |
| `log.level` | `info` | `error`, `warn`, `info`, `debug` or `trace` |

**The key-only socket.** An agent that runs as another account on this machine, so that it cannot read your files, reaches Knoggin with an API key through a Unix socket that any account may connect to. Connecting is not access: every request there needs an API key or a sign-in token, and a key reaches its own store only. A tunnel can forward to it as well ([Sign-in](sign-in.md#a-local-install-with-sign-in)). An admin makes its folder once, outside your home folder, owned by you and writable by you alone:

```sh
# macOS
sudo mkdir -p "/Library/Application Support/Knoggin/$USER"
sudo chown "$USER" "/Library/Application Support/Knoggin/$USER"
sudo chmod 755 "/Library/Application Support/Knoggin/$USER"
# Linux
sudo install -d -m 755 /var/lib/knoggin
sudo install -d -o "$USER" -m 755 "/var/lib/knoggin/$USER"
```

Then set `server.key_socket = "/Library/Application Support/Knoggin/<you>/key.sock"` (on Linux `/var/lib/knoggin/<you>/key.sock`) and restart Knoggin. At start the daemon refuses the path unless every folder from `/` down to the socket's own belongs to root or to you and no other account can write to it (a sticky folder that everyone can write, such as `/tmp`, is refused too), the socket's folder is yours, and the path lies outside `run/`. It replaces an old socket of yours that nothing answers on, refuses anything else in the way, and gives the socket mode 0666.

The other account runs `knoggin mcp --socket <path>` with the key in `KNOGGIN_API_KEY`, or the Python SDK with `socket_path=` ([Python SDK](python-sdk.md)). Neither needs a config file or a data folder in that account. Before sending anything each checks every folder on the path the same way, that the file is a socket owned by the owner of its folder, and that the process behind it runs as that owner. The whole recipe, with the agent's account: [Keeping an agent away from your other memories](apps-and-keys.md#keeping-an-agent-away-from-your-other-memories).

A `.knoggin.toml` file with one line, `namespace = "<name>"`, in a project folder or above it, makes `knoggin mcp` use that namespace by default for agents started there.

## The master key

Each time a store opens it gets a new data key. Every snapshot written while it is open is encrypted with that key, and the snapshot's header keeps the key, wrapped by the master key. On the first run Knoggin makes the master key and keeps it:

- on macOS, in your login keychain;
- on Linux with a desktop session, in the Secret Service (`secret-tool`);
- otherwise, or with `local.master_key = "key_file"`, in a key file with mode 0600.

`knoggin status` shows which source is in use.

**Back it up.** Losing every copy of the master key loses your memories. With the daemon stopped:

```sh
knoggin stop
knoggin key export --out ~/knoggin-master-key.json
knoggin start
```

The file has mode 0600. Anyone with this file and your data folder can read your memories, so keep it apart from the data: in a password manager, or on a drive you keep offline.

**Restore it** on a new machine, or after the keychain item was lost: copy the data folder back, then run `knoggin key import <file>` with the daemon stopped. The import also takes that data folder as the newest this machine has seen (below).

**An older copy of the data folder.** Beside the master key, Knoggin keeps the sequence of the newest state file this machine has written: in a second keychain item, or in a file `state-anchor-<8 hex characters>` next to the key file. If the data folder is replaced by an older copy, or its newest state file is deleted, the daemon locks with `state_rolled_back` instead of bringing back API keys you revoked and apps you deleted. This holds while the key file's folder is outside what you copy or restore, and like the key itself it does not stand against software that runs as you.

**Rotate it** with `knoggin key rotate`, with the daemon stopped. It makes a new master key, which wraps every data key from then on, and replaces the state file's own key and the field key that seals names and emails. Every record is sealed again and you sign in again; API keys keep working. The old master key stays in the set, so older snapshots still open, and `knoggin state use-previous` still opens the state file from before. Every time a store opens it gets a new data key, so a data key that leaked reads only the snapshots of that one open. Rotation does not make older snapshots unreadable to a master key that leaked: they stay wrapped under it until retention removes them, and the newest files of a store you have not written since stay until it is next written. The state file is written once, at the end, so a rotation that stops leaves it as it was; run the command again.

## What local encryption covers

- **Key in the keychain:** a stolen disk, a copied backup, a synced folder.
- **Key in a key file on the same disk:** a copied or synced data folder, but not a stolen disk. That holds only while the key file is outside what you copy or sync. With `KNOGGIN_HOME` set, the default key file is inside that home, so sync only the `data` folder, or set `local.master_key_file` to a path outside the synced folder.
- **Neither** protects against software that runs as you: it can read the keychain while it is unlocked, or the key file. Use full-disk encryption as well.
- **Core dumps on Linux.** Knoggin turns off its own core dumps, but a Linux system that pipes core dumps to a program, as systemd-coredump does, can still keep a memory image of a crash, readable by root. To stop that, set the core pattern so that no core dump lands on disk:

  ```sh
  sudo sysctl -w kernel.core_pattern='|/bin/false'
  ```

  Put the same line in a file under `/etc/sysctl.d/` so that it survives a reboot. This turns off core dumps for every program on the machine.

## Export and import

An export file holds a whole store in plain JSON Lines: text, labels, decay state, namespaces and links. It is **not encrypted**, so treat it like the memories themselves.

```sh
knoggin export --out personal.jsonl              # your personal store
knoggin export --app research --out research.jsonl
knoggin import personal.jsonl                    # into your personal store
knoggin import research.jsonl --app research
```

The export file is created with mode 0600, and `export` refuses a path that already exists. `import` skips memories that are already there, so running it twice changes nothing; `--on-conflict error` reports them instead. Vectors are not exported: they are computed again after an import, and `knoggin reembed` waits until that is done. The same file moves a store between a local install and a server.

The web UI's Settings page downloads the same export.

## Snapshots and restore

Knoggin saves a snapshot of a store a few seconds after every change. As they age they thin out: one per 10 minutes for the last hour, one per hour for a day, and one per day for `retention.days`. The newest always stays.

```sh
knoggin snapshots list                       # newest first; --app <name> for an app
knoggin snapshots now --name "Before the cleanup" --note "why" [--keep] [--full]
knoggin snapshots keep <id>                  # until you release it
knoggin snapshots release <id>
knoggin snapshots rename <id> --name <text> --note <text>   # an empty name is the default again
knoggin snapshots delete <id>                # removed in 24 hours
knoggin snapshots undelete <id>
```

`snapshots now` saves the store at once if it changed and marks its newest snapshot **manual**. If nothing changed, the command uses the newest snapshot. On a local install, add `--full` to save a standalone copy when the store has changes or its latest snapshot depends on earlier files. A manual snapshot stays for `retention.days`. A store holds at most 20 manual snapshots that nobody keeps, and forces a save at most once a minute.

**Keep** holds a snapshot until you release it. Kept snapshots count toward `limits.stored_bytes_per_user` when that cap is set. The forget's removal schedule applies to older snapshots, including keeps. Released, a snapshot that nothing else holds is removed 24 hours later, and can be kept again until then. **Delete** removes a snapshot 24 hours later; `undelete` takes that back. The newest snapshot, the one a restore is loading, and a kept one cannot be deleted. Deleting removes a restore point; it does not remove a memory. To remove a memory, forget it.

```sh
knoggin restore <id>                 # the snapshot with that ID
knoggin restore --at "2026-11-26 09:12"   # the newest at or before then; RFC 3339 works too
knoggin restore --ago 2h             # m, h or d
knoggin restore --undo               # undo the last restore
knoggin restore --cancel             # a restore that is not finished
```

`restore` shows the snapshot it goes back to and asks first; `--yes` does not ask, `--dry-run` only shows, and `--json` needs `--yes`. It waits until the store is restored, then says how to undo it. Each takes `--app <name>`. The store closes, loads the snapshot and saves it as its newest: changes made after that point leave the live store. They stay in a **before restore** snapshot for `retention.days` (the 3 newest are held), and `knoggin restore --undo` brings them back. Agents using the store wait a few seconds meanwhile. Keys, apps and their names do not change. A store is restored at most once in 5 minutes and 6 times an hour; an undo does not wait the 5 minutes.

**Forgets.** A snapshot from before a forget can still hold the memory while the full copy is pending and during the undo window. Add `--undo-forgets` to restore it and bring those memories back. Only a person can do that. Full copies saved in the same UTC hour share a scheduled removal time. A memory dropped by a restore follows normal snapshot retention and stays in the before-restore snapshot for `retention.days`. Use `knoggin restore --undo` to bring it back so you can forget it.

**All my stores.** In Snapshots, switch to **All my stores** and choose **Snapshot now** to make a set. The snapshots are saved within the seconds the pass takes. An ordinary set expires after `retention.days`. Keeping the set holds the points it could keep until you release it. The set lists which stores could not be kept. `knoggin snapshots keep <set id> --all` reports those stores and exits with a nonzero status when a keep is refused. Removing a set releases its own keeps, so any separate keeps stay.

```sh
knoggin snapshots now --all --name "Before cleanup" [--full]
knoggin snapshots list --all
knoggin restore <set id> --all --dry-run
knoggin restore --at "2026-11-26 09:12" --all --yes
knoggin restore --undo --all
```

With `--full`, the set records the standalone copy selected for each store it captures. The preview shows the point each store can go back to. Each store restores separately to its own point. A closed store may wait until its next open. Undo cancels restores still waiting and returns restored stores to the snapshots they left, as long as they have had no later restore.

**When a restore does not go through**, the store opens from its newest snapshot, unchanged, and `restore` says why. The reason, as the API gives it:

| Reason | What happened |
|---|---|
| `snapshot_unreadable` | The snapshot could not be read |
| `snapshot_missing` | It no longer exists |
| `out_of_memory` | It is too large for this machine |
| `format_too_new` | A newer version of Knoggin made it |
| `key_unavailable` | The key that protects it could not be opened |
| `forgot_meanwhile` | A memory was forgotten after you asked, and restoring would bring it back |
| `unknown` | Any other cause: the snapshot could not be used |

A restore whose snapshot was removed first is dropped. So is one whose store still cannot be opened 3 hours after you asked: it never took effect, and the restore you made before it stays the last one, so you can still undo it. Such a drop keeps no reason; `restore` says the restore was dropped before it began.

## When your data is locked

The daemon never starts empty beside data it cannot read. Instead it starts **locked**: `knoggin status` exits with code 4, `knoggin open` prints why, and every agent's call answers `store_locked` with a reason. Nothing is written while locked. When you unlock the keychain or put a file back, the daemon notices within a minute; no restart is needed.

| Reason | What happened | What to do |
| --- | --- | --- |
| `master_key_missing` | The master key cannot be read: the keychain is locked, the key file is gone, or the data came from another machine | Unlock the keychain, or put the key file back. Or run `knoggin stop`, then `knoggin key import <backup>` |
| `state_unreadable` | The newest state file is damaged | Run `knoggin stop`, then `knoggin state use-previous`. It shows what the previous file holds and asks first. Keys revoked and apps made after that file may be undone |
| `state_missing` | Snapshots exist but no state file | Recover each store from its snapshots (below) into a fresh install |
| `state_rolled_back` | The state file is older than the newest one this machine has seen: an older copy of the data folder was put back, its newest state file was deleted, or its state and store folders were deleted so that a new, empty state file was made. Or the record of the newest is missing | If you restored a backup or started afresh on purpose, run `knoggin stop`, then `knoggin state accept-restore`. It shows when the state file was written and asks first. API keys revoked, apps deleted and sessions ended after that time come back. If you did not, put the newest data folder back |
| `snapshot_unreadable` (one store only) | A store's newest snapshot is missing or damaged | `knoggin snapshots list` (with `--app <name>` for an app), then `knoggin restore <id>` with an older one |

**Recovering a store from its snapshots without the daemon.** Each folder under `data/stores/` holds that store's snapshots, the newest with the highest name. You need only the master key:

```sh
knoggin admin snapshot inspect ~/.knoggin/data/stores/<store id>/<name>.kgs
knoggin admin snapshot export ~/.knoggin/data/stores/<store id>/<name>.kgs --out store.jsonl
knoggin import store.jsonl                       # into a fresh install, or --app <name>
```

`inspect` reads only the header and needs no key. `export` decrypts with your local master key. Try the newest snapshot first and older ones if it fails.

## Uninstall

`uvx knoggin init --uninstall` removes the agent entries it added and offers to remove the program. It never removes your data. To remove the data too, stop the daemon and delete `~/.knoggin/data`; to remove the key, delete the keychain item named `knoggin` or the key file.

## See also

- [Getting started](getting-started.md)
- [Operations](operations.md): health, logs and metrics
- [Security](security.md)
