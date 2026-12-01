# Security

## Reporting a vulnerability

Report it privately through GitHub's private vulnerability reporting on this repository: **Security → Report a vulnerability** at <https://github.com/knoggin-memory/knoggin/security>. Do not open a public issue.

- You get a first answer within 7 days.
- Fixes are released as a new version and described in the changelog.
- There is no bounty.

## What counts

[docs/security.md](docs/security.md) says what Knoggin defends and what each part of a deployment can reach. In short:

- The operator holds the master key and can read every store, and so can someone who takes over the router: it holds the keys, and every request passes through it.
- Someone who can write the state database but holds no key cannot forge or move its items. They can delete them, and put back an older copy of one.
- A broken-into user container reaches the stores it serves. A person's personal store and normal apps share one container; an isolated or shared app has one of its own. A kernel escape reaches the host unless user containers run under gVisor or on Fargate.
- A forgotten memory can be brought back for a day by a person who may restore the store.
- On a local install, every program that runs as you can do what you can.

Something that reaches past this, or past what that page says, is a vulnerability; report it as above.
