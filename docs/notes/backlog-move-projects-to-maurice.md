# Backlog: move the production projects from Coolify to Maurice

Recorded 2026-12-13. Decision that day: the server move (old `shared-fra` to a new host) is done
on Coolify, because it has to finish in an hour or two and Coolify restores from its own database
backup plus `APP_KEY`. Moving to Maurice is the next step, done calmly on the new host, with
Coolify removed at the end.

## Goal

Every project below runs on Maurice (rootless Podman, Quadlet), Coolify is uninstalled.

| Project | Repo folder | Notes |
|---|---|---|
| Pump & Grab | `oil-rig-pump` | first: smallest, service description already in `deploy/maurice/README.md`, ran on the dev VM on 2026-11-03 |
| NiceWin | `nicewin-monorepo` | Postgres, Dragonfly, Garage (S3) |
| Oil Voyage | `oil-voyage` | Postgres, Dragonfly, RabbitMQ; Rust + NestJS + Go services |
| Money Button | `buy-button` | Postgres with roles (`deploy/postgres-init/roles.sh`), Dragonfly |
| Affiliate App | `affiliate-forms` | no git remote yet |
| Indexer Hub | `indexer-hub` | TON only; see the open points |

## What Maurice needs first

- **Backups as a Maurice feature.** Scheduled `pg_dump` per stateful service to our S3, with a
  restore command and a check that the dump is complete (row counts per table against the live
  database, the way the 2026-12-12 manual backup was verified).
- **TLS on a real public domain.** `TlsMode::Auto` exists in the model; the only real deployment
  so far ran with TLS off on `sslip.io`. Verify issue and renewal on one production domain.
- **Stateful services with a fixed data folder.** Postgres and Dragonfly per project live apart
  from the application services and are never restarted by an application deploy.
- **Deploy trigger.** No push webhooks today; the owner has his own idea for this (not Coolify-style
  webhooks). Write it down before building.

## How to do the move

- One service description per project, in the format of `oil-rig-pump/deploy/maurice/README.md`
  (services, Dockerfile paths, ports, health checks, build args, env with secrets marked).
  Plan: one agent per project writes it from the project's compose files, an orchestrating
  session reviews; about half an hour per project.
- Move one project at a time: restore its Postgres dump into the Maurice workspace, deploy,
  switch the domain, keep the Coolify copy stopped but intact until the project has run clean.
- Maurice can sit next to Coolify on the same host (panel on `127.0.0.1:7700`, rootless Podman
  does not touch Docker), so there is no second server move.

## Open points

- **Indexer Hub**: its panel mounts `/var/run/docker.sock` and its ports bind to the host address
  `10.0.5.1`. Under a rootless workspace it needs the workspace's Podman socket and an address of
  its own (or Maurice's internal network); a separate half-hour task.
- **Affiliate App** has no remote; Maurice builds from a git repository, so either add a remote or
  use a local bare clone as Pump & Grab did on the VM.
- Ordering of the remaining four after Pump & Grab: not decided.
