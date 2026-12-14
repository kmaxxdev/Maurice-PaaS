# Concepts

Maurice runs containers on one Linux host with rootless Podman, Quadlet and systemd. The
panel (`maurice serve`) keeps the desired state in PostgreSQL, turns it into unit files and
applies them through a small root agent. Everything below is a word you will meet in the CLI,
the web UI and the rest of these docs.

## The hierarchy

```
host
└── workspace           system user ws-<name>, own subuid range, home, port block
    ├── environment     dev, staging, prod: own Podman network, services, secrets
    │   └── service     one container unit (.container), optional volumes
    └── project         a git repository (+ branch, deploy key) that built services come from
```

**Host.** One server prepared with `maurice host prepare` ([installation](installation.md)).
It runs the panel, the panel's own PostgreSQL, the host edge (Caddy on 80/443) and every
workspace user.

**Workspace.** A system user `ws-<name>` with its own subuid/subgid range, a home under
`/srv/ws/<name>`, `systemd --user` kept alive by linger, and rootless Podman. Workspaces cannot
see each other's containers, networks, secrets or files. Deleting a workspace removes the user,
its home, its containers, images and volumes and its subuid entry.

**Environment.** A workspace holds one or more of `dev`, `staging` and `prod`, chosen at
creation (`--env`, default dev and prod) and extensible later (`workspace add-env`). Each
environment has its own Podman network (`<workspace>-<env>`), its own services and its own
secrets; units are named `<env>-<service>`. Services resolve each other by name inside their
environment only. Policy follows the environment: in `staging` and `prod` only an administrator
behind a human credential may apply ([auth](auth.md)). See ADR-012.

**Project.** A named git repository (URL, branch or tag, optional deploy-key secret) inside a
workspace. Services built from a Dockerfile belong to a project; image services belong to the
`default` project. All environments share the project's repository and default ref; a deploy
can pick another ref or commit.

**Service.** One container: an image (`imageRef`) or a Dockerfile in the project's repository
(`dockerfilePath`), with ports, environment, health check, command, ulimits and, for built
services, build context, arguments, target and inputs. The `kind` decides behaviour:
`stateless` services restart freely, `stateful` services get a data volume, are stopped
gently and can be backed up. See [services](services.md).

## Plans and apply

Every change is first a **plan**: a stored list of the exact changes (unit diffs, files,
host operations) plus validator findings. Nothing touches the host until the plan is applied.

```
marik service upsert shop -f web.json --env dev   # prints plan 01H…, with the unit diff
marik plan apply 01H…                             # writes units, reloads, streams progress
marik plan discard 01H…                           # or throws it away
```

- Errors in the findings block the apply; warnings do not.
- Plans that delete data or users are **destructive**: `marik` refuses them, `maurice` needs
  `--confirm` ([CLI tiers](auth.md#cli-tiers)).
- A plan is applied against the state it was made from. If the host drifted meanwhile (for
  example a no-op deploy whose service stopped), apply fails with "make a new plan".
- A few actions are not plans because they are reversible and immediate: `service restart`,
  `service stop`, `service exec`, `backup run` and `backup verify`.

## Units on disk are the runtime

The panel writes plain Quadlet files into `~/.config/containers/systemd/` of the workspace user
and lets systemd run them. They can be read (`marik service unit <svc>`), diffed and started
with `systemctl --user` without the panel. If the panel stops, running services keep running
and come back after a reboot.

A service `web` in `prod` of workspace `shop` becomes:

| Thing | Name |
|---|---|
| unit file | `prod-web.container` → systemd unit `prod-web.service` |
| network | `shop-prod.network`, DNS alias `web` |
| container | `prod-web-<image version>` (the image tag; `in-<hash>` for built images) |
| volume of a stateful service | `prod-web-data.volume` |
| secret delivered to it | podman secret `prod-<name>` or `ws-<name>` |

## Port blocks

Each workspace gets a contiguous block of host ports at creation (100, 500 or 1000; default
500), carved from the host range `MAURICE_PORT_RANGE` (default `20000-39999`). Every host port
the workspace binds lies inside its block: workspace edge listeners for routes, internal
routes and directly published ports. A port outside the block is refused, so workspaces cannot
collide. `marik workspace ports <ws>` shows the block, what is bound in it and the next free
port.

## The edge

Traffic from outside reaches containers through two tiers of Caddy (ADR-009):

```
internet ──▶ host edge (rootful Caddy, 80/443, TLS)
                 │  domain → 127.0.0.1:<block port>
                 ▼
             workspace edge (rootless Caddy, one per workspace, on every env network)
                 │  block port → <container>:<port>
                 ▼
             container
```

A **route** exposes one container port of a service on a port of the workspace block. A
public route can carry **domains**, which the host edge serves with TLS. An internal route
binds to the host's internal address (`10.200.0.1` by default) so other workspaces can reach
it. Nothing is reachable from outside until you expose it. See [edge](edge.md).

## Secrets and references

Secret values are encrypted in the panel database with the master key and pushed to the
workspace user's `podman secret` store; units, plans, logs and the API only ever carry names.
An environment variable can be a literal, a secret, or a **reference** such as
`{{postgres.url}}` that the panel resolves from another service of the same environment. A
reference that carries a password is composed at apply time into a podman secret of its own.
See [services](services.md#environment-secrets-and-references).

## Deployments

A deploy plan starts (or restarts) a service from its units. For a built service it first
resolves the ref to a commit, hashes the service's inputs and builds only if no image for
those inputs exists. A service whose units, image and health are unchanged is left alone. The
deploy waits until systemd and the health check settle and records a deployment. See
[deploys](deploys.md).
