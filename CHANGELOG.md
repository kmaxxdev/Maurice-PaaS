# Changelog

All notable changes to Maurice are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[semantic versioning](https://semver.org/) with a `0.MINOR.PATCH` scheme until a release
has proven stable in production: a merge to `main` that adds a feature bumps MINOR, a merge
with only fixes, clean-ups or docs bumps PATCH. See [`docs/releasing.md`](docs/releasing.md).

Each entry says what was checked on a real Podman host (the Ubuntu 26.04 development VM)
and what is implemented and covered by tests only.

## [Unreleased]

## [0.3.0] - 2026-12-14

First public release, published as a GitHub pre-release with prebuilt Linux binaries and an
installer. Not production-ready yet: expect schema and API changes between 0.x releases.

### Added

- **Release artifacts.** Static Linux binaries (`maurice-<version>-linux-<arch>.tar.gz`),
  `SHA256SUMS` and `install.sh`, built by a GitHub Actions workflow on every `v*` tag; a CI
  workflow runs formatting, clippy, tests and the web build on every push and pull request.
  See [`docs/install-from-release.md`](docs/install-from-release.md).
- **Per-service runtime options**: health command, interval, timeout, retries and start
  period (`none` turns the image's check off), command override, ulimits. Default health
  checks for PostgreSQL (as the service's own role) and Redis-compatible stores (requires a
  `PONG` reply, authenticates from the container's environment).
- **Credential references** `{{svc.url}}`, `{{svc.user}}`, `{{svc.password}}`,
  `{{svc.database}}`: connection URLs built from the provider's `POSTGRES_*` or Redis
  password variables, delivered as podman secrets and never stored or shown.
- **Variables and template env values** (`marik var set|list|delete`): plain values per
  workspace or environment, used as `${NAME}` with `:-`, `-`, `:?`, `?` and `$$`, mixed with
  `{{svc.field}}`, `{{svc.domain}}` and `{{svc.public_url}}`. A variable change returns a plan
  per environment for the services that use it. Build arguments take templates too
  (secrets are refused there); `${SOURCE_COMMIT}` and `${MAURICE_GIT_SHA}` are built in.
- **Service dependencies, jobs, volumes and hardening**: `depends_on` with
  `started` / `healthy` / `completed` (rendered as `Wants=` + `After=`, never `Requires=`),
  one-shot jobs (re-run when their unit changes or they never succeeded), several named
  volumes per service (host paths refused, a dropped volume is never deleted), and runtime
  hardening (read-only root, tmpfs, capabilities, no-new-privileges, shm size, init, stop
  timeout, user/group). All editable in the service form.
- **Change detection for built services**: one git mirror per project, a deploy pins the
  commit when it is planned, hashes the service's build inputs (globs, Dockerfile, ignore
  file, resolved build args, target) and builds only when no image for that hash exists.
  `marik service deploy --rebuild` forces a clean build.
- **No-op deploys**: a deploy whose rendered units match the installed ones on a running,
  healthy service changes nothing and keeps the container's uptime.
- **PostgreSQL backups to S3-compatible storage** (ADR-013): `pg_dump` from one snapshot
  with per-table row counts and a manifest, verify by restoring into a scratch container,
  restore as a plan (scratch copy or in place with a safety backup), schedules as systemd
  user timers with retention, target check before saving, deletion of targets and backups.
- `marik service exec <svc> -- <cmd>` for one-off commands inside a running container
  (audited, secrets in the command line masked best-effort).
- Names wherever the CLI takes an id: `<service>`, `<ws>/<service>`, `<env>/<service>` or
  `<ws>/<env>/<service>`; ambiguous names list the candidates.
- `maurice secret delete`, refused while a service, deploy key, template or installed unit
  still uses the secret.
- Moving a service to another project with `--project`.

### Changed

- Short image names resolve to Docker Hub: `host prepare` writes
  `/etc/containers/registries.conf.d/50-maurice.conf`; service images are stored fully
  qualified. Re-run `sudo maurice host prepare` on an existing host to get it.
- Images are built in Docker format so a Dockerfile `HEALTHCHECK` survives.
- Container names follow the image version (`in-<input hash>` for built images) instead of
  the commit; routes follow the name in the installed unit.
- Deploys judge the outcome by the state systemd settles in: with a health check two
  active readings, without one 10 s of stability; three automatic restarts fail the deploy
  as a crash loop.
- Stateful services stop cleanly on a failing health check (`HealthOnFailure=stop`,
  50 s stop timeout, `Restart=always`) instead of being killed.
- Default health checks are computed when the unit is rendered, so improved defaults reach
  existing services on their next apply (migration clears stored old defaults).
- `marik service logs` prints one line per entry with a local timestamp; `--raw` keeps the
  old format.
- Old images of built services are removed after a deploy (the current one and the previous
  `MAURICE_IMAGE_KEEP`, default 2, are kept); unused composed podman secrets are removed;
  deleting a restored scratch copy removes its volumes.
- A domain change may pass through two domains (or none) with a warning instead of being
  refused when a template reads the service's address; services using the address are
  re-planned when it changes.

### Fixed

- Health commands that start or end with a double quote lost the quote in Quadlet.
- Changing the definition of a deployed built service rendered a placeholder image and took
  the service down.
- A definition-only upsert restarted the service anyway; `--project` on an existing
  service was ignored; a service move was not saved.
- `service exec` failed on containers with a raised memlock limit.
- The first `secret set` of a name logged a failed `podman secret rm`.
- A newly added migration was not embedded until another change rebuilt `maurice-db`.
- A job's second deploy, or a deploy whose dependency job must re-run, did nothing.
- A secret used only through a template could be deleted under a running service; restores
  did not stop services that reach the database through templates.
- Mirrors cloned in full from servers without filter support kept partial-clone settings.

### Verification

Rolled onto the development VM (Ubuntu 26.04, Podman 5.7) while it ran real multi-service
projects; most fixes above were found there. The release tarball was installed with
`install.sh` on a fresh Ubuntu 26.04 VM: `host prepare`, sign-in, a workspace, an image
service and a service built from a git repository, both behind routes answering through the
host edge (plain HTTP), a reboot, and an upgrade over the running panel. The aarch64 build
and the release workflow itself have not run yet. TLS certificates from a public CA and
backups against a real bucket were not part of that check.

## [0.2.0] - 2026-11-03

MVP wave 1: environments, port blocks, authentication and the two-tier edge. Not published as
a binary release; tagged retroactively.

### Added

- **Environments inside a workspace** (ADR-012): `dev`, `staging`, `prod` or any set chosen at
  creation, extendable later (`marik workspace add-env`). Each has its own Podman network,
  services and secrets; units are named `<env>-<service>`; secrets are shared by the
  workspace or scoped to one environment.
- **Port blocks** (ADR-012): every workspace gets a contiguous block of 100, 500 or 1000 host
  ports from `MAURICE_PORT_RANGE` (default `20000-39999`); every published port must fall
  inside it, so workspaces cannot collide. `marik workspace ports` shows the block.
- **Authentication** (ADR-011): local accounts with argon2id hashes, browser sessions, scoped
  API tokens, roles (`viewer`, `operator`, `admin`) and an audit log. Apply in `prod` and
  `staging` needs an administrator behind a human token. `host prepare` creates `admin` and
  prints its password once; `maurice host password-reset` recovers access. CLI `login`,
  `logout`, `whoami`; web login and settings pages.
- **Two-tier edge** (ADR-009): a rootful host Caddy on 80/443 terminates TLS and maps domains
  to workspace edges; a rootless Caddy per workspace on every environment network publishes
  the port block and proxies routes by container name. `marik route expose|unexpose|
  add-domain|remove-domain|list|status`, internal routes on `10.200.0.1`.
- Build arguments and a build context for services built from a Dockerfile.
- Architecture decisions ADR-009 to ADR-012.

### Changed

- The data volume of `postgres:18` and newer images is mounted at `/var/lib/postgresql`.
- Container versions come from image tags instead of a fixed label.
- The TypeScript client is generated with a local `protoc-gen-es`, so `pnpm proto` works
  offline.

### Verification

Implemented with unit tests; the commits of this wave record no host verification of their
own. These features were used on the development VM in the weeks that followed, and the
fixes in 0.3.0 that were found there cover them.

## [0.1.0] - 2026-10-23

Alpha: panel, agent and CLI in one binary driving rootless Podman through Quadlet. Not
published as a binary release; tagged retroactively.

### Added

- One binary with three safety tiers chosen by the name it is invoked by (ADR-007): `marik`
  refuses destructive plans, `maurice` asks for confirmation, `maurice-odysseus-stella`
  needs an explicit guard.
- **Host agent**: workspaces as system users with their own subuid range, linger and
  `systemd --user`; unit files, podman secrets; `maurice host prepare|selftest|status`.
  `host prepare` installs the panel's PostgreSQL as a system Quadlet unit, the AppArmor fix
  for stopping rootless containers on Ubuntu 26.04, journald limits and `maurice.service`.
- **Plans and apply** stored in PostgreSQL: every change shows its unit diff first;
  destructive plans need confirmation.
- **Services** from an image or from a Dockerfile in a git repository (deploy keys
  supported), rendered to Quadlet units; stateful services get a volume, every service a DNS
  name in its workspace network; references such as `{{postgres.url}}`.
- **Secrets** encrypted at rest with a per-panel master key and delivered through
  `podman secret`.
- Deploys that wait for the health check; restart, stop, journal logs with follow, live CPU,
  memory and network stats.
- **Web UI** embedded in the binary: workspaces, service board, service page with unit,
  logs, charts and an editable definition, plan dialog with diffs, secrets, projects.
- Host ports published on `127.0.0.1` by default and checked across workspaces.

### Verification

Verified end to end on the development VM (Ubuntu 26.04.1, Podman 5.7): the agent selftest,
workspace create and delete leaving no user, home or subuid entry, services with secrets and
references, builds from a git repository, and a reboot after which deployed services and user
managers came back on their own.

[Unreleased]: https://github.com/kmaxxdev/Maurice-PaaS/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/kmaxxdev/Maurice-PaaS/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/kmaxxdev/Maurice-PaaS/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/kmaxxdev/Maurice-PaaS/releases/tag/v0.1.0
