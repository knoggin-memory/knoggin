# Security

Knoggin encrypts everything it keeps, keeps users apart, and treats memory text as data, never as instructions. This page says what it defends, what each part of a deployment can reach, and how to run it safely.

To report a vulnerability, see [SECURITY.md](../SECURITY.md): report privately through GitHub's private vulnerability reporting.

## Who is trusted

- **The operator is trusted.** Whoever runs a deployment holds the master key and can read every store. On a local install that is you.
- **Users are not trusted with each other's data.** That is the main promise of a server: one user's credentials reach only that user's stores.
- **A user's container is not trusted** by the router. It is treated as possibly compromised, and it holds no credentials.
- **Memory text is not trusted** by anything. It is data that some agent once wrote. Knoggin never follows a link in it, runs it, or treats it as an instruction or a credential. It cannot stop an agent from being misled by a memory it reads, and it does not scan saved text for secrets: the memory skill and the tool descriptions tell agents never to save them.
- **On a local install,** other accounts on the machine are kept out.

## What Knoggin does

- **Encryption at rest.** Every snapshot of a store is encrypted with a data key, wrapped by the master key: in the OS keychain or a key file locally, in a key file on one host, in KMS on AWS. Each open of a store makes a new data key, so a key taken from a container opens only what that container wrote. API keys and sessions are stored only as hashes. Emails, names and app names are sealed once more on their own.
- **A sealed state database.** On a server, every record in the state database is sealed with the state key, which is not in the database: the key file on one host, a KMS-wrapped key on AWS. See [Someone who can write the state database](#someone-who-can-write-the-state-database).
- **Isolation.** On a server each user gets a container of their own, with no credentials, no disk and no network but the router. A container can get keys and storage links only for the stores it serves.
- **Narrow credentials.** An API key reaches one store, read-only or read-write, and expires when its maker chose, at most `limits.key_max_days` (365) after it was made. An access token reaches only the address it was issued for, or a narrower one ([Sign-in](sign-in.md#setting-up-a-server)). An agent's sign-in token reaches only memories, never keys, apps, the account or admin pages.
- **Storage caps.** On a server each person may store 256 MiB, and each shared app 256 MiB of its own. Container code cannot pass the cap by much: the router checks every upload against a line a little above it ([Operations](operations.md#storage-per-account)).
- **Snapshots the router cannot delete.** The router proves at every start that its bucket key cannot delete, and refuses to start otherwise (unless `storage.router_may_delete` is set, for buckets whose keys cannot tell writing from deleting). Only the lifecycle task removes snapshots.
- **Forgets.** A forget answers only once a snapshot without the memory is saved, so a crash cannot bring it back. The older snapshots that still hold the memory are removed a day later ([Forgotten memories](#forgotten-memories)).
- **Removal.** Removing a person ends their sessions and stops the keys of their own stores at once. With WorkOS, the router can follow deletions there by itself ([Sign-in](sign-in.md#removing-someone)).
- **The local socket.** Your own programs reach the local daemon through a Unix socket that only your account can open. There is no token file for another program to steal. The daemon opens no TCP port unless `server.bind` asks for one.
- **An older copy of the local data folder** locks the daemon instead of bringing back API keys you revoked ([Local install](local-install.md)).
- **The browser.** The web UI shows every stored string as text, never as HTML, under a strict content security policy. The server refuses cross-site requests.
- **The network fence on Kubernetes.** A user pod may talk only to the routers, on one port: no DNS, no cluster API, no cloud metadata address, no other pod. NetworkPolicy enforces this, so it holds only on a cluster whose network plugin enforces it. A pod that finds the fence open reports it, and the router counts it and logs `isolation_not_enforced`, but keeps running; `helm test` is the full check. The cluster install adds an admission policy that pins the shape of every user pod, in a namespace of its own. The one-namespace install has no admission policy and shares the namespace with the routers' Secrets, so it is fenced less ([Deploy on Kubernetes](deploy-kubernetes.md#two-ways-to-install)). Whoever can read Secrets or run `exec` in those namespaces can read keys (see [Who can read what](deploy-kubernetes.md#who-can-read-what)).
- **Logs.** Logs and metrics never hold memory text, keys, tokens, emails or names.

## What each part can reach

### Someone who can write the state database

Every state-database item is sealed with the state key, which is not in the database: the key file on one host, a KMS-wrapped key on AWS. Someone who can write to the database but holds neither key cannot create an API key, a session or a user, move a record to another person, or change a permission. They can still delete items (sign people out, break accounts) and put back an older copy of an item that the keys once wrote. For example, an API key revoked within its lifetime, or a session that has not reached its own expiry, works again for someone who still holds it. A compromised router holds the keys and is not limited by this. Items that do not open with the state key are counted in `knoggin_state_items_refused_total`.

### A container that is broken into

Someone who breaks into a user's container reaches what that container serves. A normal app is not a wall: it shares its owner's container with the personal store and the owner's other normal apps. An isolated or shared app is a wall: it gets a container of its own, which can get that app's key and no other ([Isolated apps](apps-and-keys.md#isolated-apps)).

Even those do not stop a kernel escape. On default settings a container escape reaches the whole host on one host, and every container on that host on AWS. gVisor on one host ([Deploy on one host](deploy-one-host.md)) and Fargate on AWS ([Deploy on AWS](deploy-aws.md#hosts-or-fargate)) are the fixes; on Kubernetes, name a sandbox RuntimeClass such as gVisor.

A data key taken from a container opens only the snapshots that container wrote: the next open of the store makes a new one. `admin retire-before now` ends every container's keys within minutes ([Operations](operations.md#rotating-keys)).

### A compromised router

A compromised router reads everything: it holds the keys, and every request and answer passes through it. Its bucket key cannot delete, which it proves at every start (unless `storage.router_may_delete` is set), and on one host the router reaches the bundled bucket only through a gate that refuses deletes. It still holds the state key: by writing removal times, or a newest snapshot of its own, into the state database, it can have a store's snapshots removed by the lifecycle task at its next pass, within about 10 minutes. On AWS, `undelete_days` keeps deleted snapshots as old versions out of its reach. On AWS every open of a store is a KMS call with the store's ID in its encryption context, recorded in CloudTrail; together with the stores used through it and those whose containers were running, that lists what it read ([After a router compromise](operations.md#after-a-router-compromise)).

### Forgotten memories

A person who may restore the store can bring back a forgotten memory. This requires a person's credential. The 24 to 25 hour undo window starts when the store commits a full copy without the forgotten memory. After that window, the lifecycle task's next pass removes the older snapshots. On a local install the daemon's minute task removes them.

The day to undo a forget does not hold against someone who has taken over the router: they can have older snapshots removed at the lifecycle task's next pass. On AWS, `undelete_days` keeps deleted snapshots as old versions out of every Knoggin role's reach for that many days, for operators who rank that higher, at the price of a longer forget bound: a forgotten memory then stays that many days more in the bucket ([Deploy on AWS](deploy-aws.md#restore)).

The day is measured by the routers' clocks and carried out by the lifecycle task's. Keep them in sync ([Operations](operations.md#forgets)).

A restore is not a forget. If a restore drops a memory that newer snapshots hold, those snapshots thin out on the normal schedule. To be sure a memory is gone, forget it.

### Kept snapshots

Keeping a snapshot holds it against thinning, nothing more. It does not stop a forget: when the forget's day is over, every older snapshot goes, kept ones included. It does not stop deleting the app or the account. It is not a legal hold: someone who has taken over the router can still have it removed.

### Deleted accounts and apps

A deleted account or app can be brought back for `retention.soft_delete_days` (7 days by default), then it is erased. On AWS a deleted snapshot stays for `undelete_days` more as an old version in the bucket, so the bound is `soft_delete_days` plus `undelete_days`. A bucket's own backups keep objects for as long as they last.

### People who leave

Without the WorkOS event sync, removing a person at the identity provider alone does not stop their API keys: remove them in Knoggin too ([Sign-in](sign-in.md#removing-someone)). A person who has left may still hold the key of a shared app; the key list marks such a key, so rotate it.

### Shared apps

Everyone in a shared app can read everything in it. An app admin can add anyone who has signed in to the server, without asking them, and so learns whether an address has an account here; adds are limited to 30 in any hour per person ([Apps and API keys](apps-and-keys.md#shared-apps)). Taking someone out of an app revokes the keys they made unless the app admin keeps them. Each change of people, roles, keys and snapshots is recorded with the app, and logged as one line (`kind = "audit"`) with IDs only; on an app that is not shared, a change of its keys, name or deletion is logged that way too. An owner hands their app to an app admin without that person's consent. When the owner is removed, the app passes to an eligible admin or editor, or is scheduled for deletion. A server admin can take people out of any app and name an existing member as owner, including during the undo period for an app deleted with its owner. Server admins need a role in the app to read its memories.

### Namespaces

Namespaces sort memories inside one store; they are not a wall. Any key to a store can list, read and export every namespace in it. Namespace names are equal ignoring letter case.

### A local install

Every program that runs as you is you: it can reach every store through the socket, read the key and change the data folder. The rollback anchor does not stop software running as you; it catches an older copy of the data folder put back by mistake. Keep the TCP listener off (`server.bind` unset) unless an agent can only connect by address; to keep an agent away from your other memories, run it under an OS account of its own ([Apps and API keys](apps-and-keys.md#keeping-an-agent-away-from-your-other-memories)).

## What you can do

- Back up the master key, and keep it apart from the data ([Local install](local-install.md)).
- Use full-disk encryption on machines that run Knoggin.
- An agent with a read-write key saves without asking. Give a read-only key to any agent that should not save ([Apps and API keys](apps-and-keys.md)).
- Give an agent you do not fully trust an isolated app on a server, or an OS account of its own on a local install ([Keeping an agent away from your other memories](apps-and-keys.md#keeping-an-agent-away-from-your-other-memories)).
- On a server, set an allow-list and name admins by subject ([Sign-in](sign-in.md)). With WorkOS, turn on the event sync.
- For people who must not share a kernel with each other, run user containers under gVisor or on Fargate.
- Never log request addresses in front of Knoggin: a request line can carry a search text or a one-time code.
