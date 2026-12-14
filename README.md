<div align="center">

<img src="brand/logo/maurice-paas.png" alt="Maurice PaaS" width="260">

# Maurice PaaS

**A self-hosted deployment panel for one server, built on rootless Podman, Quadlet and systemd.**

[![Release](https://img.shields.io/github/v/release/kmaxxdev/Maurice-PaaS?include_prereleases&sort=semver)](https://github.com/kmaxxdev/Maurice-PaaS/releases)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![Status](https://img.shields.io/badge/status-pre--release-orange.svg)](#status)
[![Board](https://img.shields.io/badge/tasks-project%20board-8A2BE2.svg)](https://github.com/users/kmaxxdev/projects/1)
[![Docs](https://img.shields.io/badge/docs-guides-informational.svg)](docs/README.md)

</div>

Maurice (friends call it *Marik*) deploys containers on a single server the way Coolify does,
but every project runs as its own Unix user with rootless Podman, and every service is a plain
Quadlet unit that systemd runs. The panel plans each change, shows the unit diff, and applies it
through a small root agent. If the panel stops, the services keep running.

It is meant for one team that runs several projects (databases, application services, the odd
heavy daemon) on one powerful machine and wants isolation between them, closed ports by
default, and changes it can read before they happen.

## Status

Pre-release. A real seven-service project (PostgreSQL, Dragonfly and several built services)
has been deployed from scratch on the development VM entirely through `marik`. Production use
is not recommended yet: TLS on a public domain, backups against a cloud S3 provider and
deploy keys over SSH have not been verified on a host. What works, with how well it is
proven, is listed [below](#features); progress is on the
[task board](https://github.com/users/kmaxxdev/projects/1).

## The model

```
host ── workspace ─┬─ environment (dev / staging / prod) ── service ── unit, container, volumes
                   └─ project (git repository) ── built services come from here
```

- A **workspace** is a system user `ws-<name>` with its own subuid range, home, rootless Podman
  and `systemd --user`, and a contiguous **port block** (default 500 host ports). Nothing a
  workspace binds can collide with another workspace.
- An **environment** has its own Podman network, services and secrets. Apply in `staging` and
  `prod` needs an administrator behind a human credential.
- A **service** comes from an image or a Dockerfile in a project's repository and becomes
  `<env>-<service>.container`.
- Every change is a **plan** first: the exact unit diff and the validator's findings. Nothing
  touches the host until you apply it; destructive plans need the `maurice` tier and `--confirm`.
- The **edge** has two tiers: a rootful Caddy on 80/443 for domains and TLS, and a rootless
  Caddy per workspace that maps ports of the workspace block to containers. Nothing is
  reachable from outside until you expose it.

More in [concepts](docs/concepts.md).

## Install

Prebuilt static binaries for Linux x86_64 and aarch64 are on the
[releases page](https://github.com/kmaxxdev/Maurice-PaaS/releases). On a host with Podman 5:

```
curl -fsSLO https://github.com/kmaxxdev/Maurice-PaaS/releases/download/v0.3.0/install.sh
sudo sh install.sh --version 0.3.0      # checks SHA-256, installs maurice and marik into /usr/local/bin
sudo maurice host prepare               # prints the admin password once
sudo systemctl enable --now maurice     # panel on 127.0.0.1:7700
marik login -u admin
```

Requirements, upgrades and the first deploy: [docs/install-from-release.md](docs/install-from-release.md).
Changes per version: [CHANGELOG.md](CHANGELOG.md).

## Quick start

On an Ubuntu 26.04 host with Podman 5 ([requirements](docs/installation.md#requirements)),
after building the binary and the web UI:

```sh
sudo install -m 0755 target/release/maurice /usr/local/bin/maurice
sudo ln -sf maurice /usr/local/bin/marik
sudo maurice host prepare               # panel PostgreSQL, master key, host edge, journald, first admin
sudo systemctl enable --now maurice     # panel on 127.0.0.1:7700

marik login -u admin                    # password printed by host prepare
marik workspace create shop --env dev --env prod
marik plan apply <plan-id>              # every plan command prints the id and the apply line
```

A database from an image, its password as a secret:

```sh
printf 'change-me' | marik secret set shop pg_password --env dev
cat > postgres.json <<'EOF'
{ "name": "postgres", "kind": "SERVICE_KIND_STATEFUL", "imageRef": "postgres:18-alpine",
  "ports": [{ "containerPort": 5432 }],
  "env": [{ "key": "POSTGRES_PASSWORD", "secretName": "pg_password" }] }
EOF
marik service upsert shop -f postgres.json --env dev && marik plan apply <plan-id>
marik service deploy shop/dev/postgres && marik plan apply <plan-id>   # waits until healthy
```

A service built from a Dockerfile in a git repository, with a reference to the database:

```sh
marik project set shop default --repo https://github.com/kmaxxdev/Maurice-PaaS.git --ref main
cat > hello.json <<'EOF'
{ "name": "hello", "kind": "SERVICE_KIND_STATELESS",
  "dockerfilePath": "examples/hello-app/Dockerfile", "buildInputs": ["examples/hello-app/**"],
  "ports": [{ "containerPort": 80 }],
  "env": [{ "key": "DATABASE_URL", "ref": "{{postgres.url}}" }] }
EOF
marik service upsert shop -f hello.json --env dev && marik plan apply <plan-id>
marik service deploy shop/dev/hello && marik plan apply <plan-id>      # builds, then starts
```

Expose it, on a port of the workspace block or on a domain with TLS:

```sh
marik route expose shop/dev/hello --port 80 && marik plan apply <plan-id>
marik route list shop                   # route id and block port; curl http://127.0.0.1:<block port>/
marik route add-domain <route-id> hello.example.com --tls auto && marik plan apply <plan-id>
```

Back up the database to any S3-compatible bucket and check the backup by restoring it:

```sh
export AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=…
marik backup target set shop main --endpoint https://s3.eu-central-1.amazonaws.com --bucket my-backups
marik backup run shop/dev/postgres
marik backup verify <backup-id>
marik backup schedule shop/dev/postgres --every daily@03:30 --keep 7
```

Logs, stats, a shell-less one-off command: `marik service logs shop/dev/hello -f`,
`marik service stats …`, `marik service exec shop/dev/postgres -- psql -U postgres -c 'select 1'`.
The web UI at `http://127.0.0.1:7700/` (through `ssh -L 7700:127.0.0.1:7700 host`) does the
same. All commands: [CLI reference](docs/cli-reference.md).

## Features

**Verified on a host** means it ran on the Ubuntu 26.04 development VM; **not verified** means
implemented and covered by tests but never exercised on a host.

| Area | What there is | Status |
|---|---|---|
| Workspaces | system user per workspace, subuid range, linger; environments dev / staging / prod; port blocks; clean delete; services come back after a reboot | verified on a host |
| Services | image or Dockerfile in git; build context, args, target; ports; env literals, secrets and `{{svc.url}}`-style references with credentials delivered as podman secrets; health checks with computed defaults; command; ulimits | verified on a host |
| Deploys | plan with unit diff; commit pinned at plan time; per-project git mirror; rebuild only when inputs change, image reuse by content hash; `--rebuild`; settle rules for health and crash loops; stateful services stopped gently | verified on a host (repositories over `file://`; HTTPS and SSH remotes not since the git mirror) |
| Deploys | "up to date, nothing to do" for unchanged services; clean-up of old images, unused secrets and restored copies' volumes | verified on a host |
| Deploys | deploy keys over SSH with the git mirror; CPU and memory limits | not verified |
| Edge | public routes, domains with `--tls off` and `--tls internal`, internal routes for other workspaces | verified on a host |
| Edge | `--tls auto` (ACME) on a public domain | not verified |
| Backups | PostgreSQL to S3-compatible storage, row counts from the dump's snapshot, manifest, verify by restore, restore to a scratch copy or in place, schedules with retention | verified on the dev VM; not against AWS S3 or R2; web section not tried |
| Auth | users with roles, sessions, scoped tokens (human / bot), audit log, CLI tiers | verified on a host |
| Operate | logs with follow, live stats, `service exec`, names instead of ids in the CLI, journald limits, short image names | verified on a host |
| Web UI | workspaces, services, plans, logs, stats, routes, backups, settings | functional, no visual pass |

Newest, merged on 2026-12-14 and verified on a host once, during integration: variables and template env
values (`marik var`, `https://${API_HOST}/v1`), `{{svc.domain}}` and `{{svc.public_url}}`,
`depends_on`, job services, named volumes, hardening options. See
[services](docs/services.md#compose-groundwork).

## Not there yet

- Compose import and compose files linked to a project; deploying a whole project in one plan
- Deploy on git push: webhooks, trigger rules, a deploy page
- A registry and deploy by digest; promotion between environments
- Blue-green and canary deploys (today a deploy restarts in place)
- Moving an installation to another server (export / import)
- Telemetry, charts and notifications (Telegram)
- Resource slices, cpusets and drift detection; a service catalogue; database users and rotation
- Backups of anything but PostgreSQL; a host-wide backup target; backups of the panel database
- Changing your own password from the UI or CLI

Each has an issue on the [board](https://github.com/users/kmaxxdev/projects/1).

## Requirements

Ubuntu 26.04 LTS with Podman 5.7, crun, netavark, aardvark-dns, `systemd-container`, `uidmap`,
`passt` and git; root on the host; ports 80 and 443 free. Fedora and Debian 13 are intended
targets but untested. Building needs Rust stable and Node LTS with pnpm.

## Documentation

- [Guides](docs/README.md): concepts, installation, services, deploys, edge, backups, auth,
  operations, CLI reference.
- [Architecture decisions](docs/decisions/) and the
  [compose / change detection design note](docs/notes/design-compose-triggers-change-detection.md).
- [Development](docs/notes/development.md): layout, toolchain, running locally.
- [Wiki](https://github.com/kmaxxdev/Maurice-PaaS/wiki): the long-range plan, roadmap and prior art.

## License

[Apache 2.0](LICENSE). Maurice stands on the shoulders of
[Coolify](https://github.com/coollabsio/coolify),
[Rookery](https://github.com/rookerylabs/rookery), Podman, Caddy and systemd.
