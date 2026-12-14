# Development

## Layout

```
crates/maurice           the binary: CLI tiers, `serve`, `render`
crates/maurice-core      domain model and validator (no I/O)
crates/maurice-quadlet   model → Quadlet unit text
crates/maurice-agent     the privileged surface as a trait; DryRunAgent for now
crates/maurice-api       ConnectRPC services, generated from proto/ at build time
crates/maurice-db        PostgreSQL pool and embedded migrations
proto/maurice/v1         the API schema (source of truth for Rust and TypeScript)
packages/ui              @maurice/ui, the component kit (tokens.css + components)
packages/web             @maurice/web, the Solid SPA
scripts/dev-vm.sh        libvirt VM for testing the agent against real users
```

## Toolchain

Rust stable (see `rust-toolchain.toml`), `buf` and `protoc` (mise: `mise use -g buf protoc`), Node LTS with pnpm.

```
cargo build --workspace            # also compiles proto/ into maurice-api
cargo test --workspace
pnpm install
pnpm proto                         # regenerate packages/web/src/gen from proto/
pnpm typecheck
```

## Web UI

`pnpm build` writes `packages/web/dist`, which the binary embeds (also in debug builds). After a
UI change: `pnpm build && cargo build`, then restart `maurice serve`; the panel is at the listen
address, Connect RPCs under `/maurice.v1.*`. Routes: `/`, `/ws/:id`, `/ws/:wsId/svc/:id`.
Reach the VM panel from the host with `ssh -L 7700:127.0.0.1:7700 dev@<vm>` and open
http://127.0.0.1:7700/.

## Run

The panel needs PostgreSQL. On a prepared host (`sudo maurice host prepare` installs it as a
system Quadlet unit and writes `/etc/maurice/maurice.env`) just run `sudo maurice serve`.
Locally, point it at any PostgreSQL and use the dry-run agent:

```
podman run -d --name maurice-pg -e POSTGRES_PASSWORD=dev -e POSTGRES_USER=maurice -e POSTGRES_DB=maurice -p 127.0.0.1:5432:5432 docker.io/library/postgres:16
cargo run -- serve --dry-run --database-url postgres://maurice:dev@127.0.0.1:5432/maurice
pnpm dev                                  # SPA on 5173, proxies /maurice.v1.* to 7700
cargo run -- render examples/shop.json    # print the units a workspace would produce
```

Client commands talk to the panel (`--server`, default `http://127.0.0.1:7700`). Every call needs
a signed-in user (ADR-011): `host prepare` creates `admin` and prints its password once;
`maurice host password-reset <login>` prints a new one.

```
marik login -u admin                      # asks for the password (or MAURICE_PASSWORD); stores a token
marik whoami  /  marik logout             # token lives in ~/.config/maurice/token or MAURICE_TOKEN
marik workspace create shop               # returns a plan; environments dev and prod, 500 host ports
marik workspace create shop --env dev --env staging --env prod --block-size 1000
marik workspace ports <ws>                # the block, what is bound in it, next free port
marik plan apply <plan-id>                # creates the user and the environment networks through the agent
marik workspace add-env <ws> staging      # plan adding an environment later
marik workspace list
maurice workspace delete <id> --purge     # destructive plan
maurice plan apply <plan-id> --confirm    # marik refuses this one
```

Every argument that names a workspace, service or project takes the id or the name. A service is
`<service>`, `<workspace>/<service>`, `<env>/<service>` or `<workspace>/<env>/<service>`; the CLI
says which candidates match when a name is ambiguous (`marik service logs shop/prod/web`).

Services and secrets:

```
printf 's3cret' | marik secret set <ws> pg_admin --env dev   # encrypted in PostgreSQL, pushed to podman as dev-pg_admin
printf 'key…'   | marik secret set <ws> deploy_key           # no --env: shared by the workspace (deploy keys)
maurice secret delete <ws> pg_admin --env dev                # all versions and the podman secret; refused while in use
marik var set <ws> API_HOST api.example.com [--env prod]   # plain value; prints a plan per environment that uses it
marik var list <ws>  /  marik var delete <ws> API_HOST     # delete is refused while a template needs it
# env value {"key":"API_URL","template":"https://${API_HOST}/v1"}; build args take the same syntax
# (secrets refused there); ${X:-default}, ${X:?message}, $$ = literal $; {{svc.public_url}} / {{svc.domain}}
marik service upsert <ws> -f examples/postgres-service.json --env dev   # plan shows the unit diff
marik service list <ws> [--env prod]
marik plan apply <plan-id>                               # writes units, reloads
marik service deploy <svc-id>  &&  marik plan apply <plan-id>  # starts, waits for healthy
marik service restart <svc-id>                           # restart now, no plan (e.g. after a secret change)
marik service unit <svc-id>  /  marik service logs <svc-id> [--follow] [--raw]  /  marik service stats <svc-id>
maurice service delete <svc-id>  &&  maurice plan apply <plan-id> --confirm
marik service exec <svc> [--timeout 120] [--stdin] -- pnpm admin:create   # one-off command in the running container
```

Edge (ADR-009): `host prepare` installs the host edge (`maurice-edge.service`, rootful Caddy on 80/443,
config in `/etc/maurice/edge/host.json`) and the internal address `10.200.0.1` on `maurice0`.
A workspace gets its own edge (`edge.container`, rootless Caddy on every environment network,
publishing the port block) when its first route is exposed:

```
marik route expose <svc-id> --port 80 --domain shop.example.com [--tls auto|internal|off]
marik route expose <svc-id> --port 8080 --internal       # other workspaces reach it on 10.200.0.1:<block port>
marik route list <ws>  /  marik route status <ws>
marik route add-domain <route-id> www.shop.example.com  /  marik route remove-domain <domain-id>
marik route unexpose <route-id>
```

The panel writes `~/edge/edge.json` for the workspace edge and reloads it through
`podman exec edge caddy reload`; the host edge is reloaded the same way as root. Redeploys
reload the workspace edge so routes follow the new container name. Ports a service publishes
directly are carved out of the edge's ranges.

Backups (ADR-013), stateful PostgreSQL services to any S3-compatible bucket. Credentials come from
`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` or two lines on stdin, never from flags:

```
marik backup target set <ws> main --endpoint https://s3.eu-central-1.amazonaws.com --bucket my-backups --prefix maurice [--region auto] [--no-check]
marik backup target list <ws>
marik backup target delete <ws> main                   # admin; refused while a schedule uses it
marik backup run <svc> [--target main] [--no-wait]     # pg_dump in a snapshot → panel (sha256) → rclone rcat; manifest next to it
marik backup list <svc> [--all]  /  marik backup get <backup-id>   # per-table row counts from the dump's snapshot
marik backup verify <backup-id>                        # restore into a scratch container, compare counts with the manifest
marik backup delete <backup-id> [--forget]             # objects from the bucket, then the row; apply in its env (prod: admin)
marik backup restore <backup-id> --into-scratch [--name x]     # plan: new service <svc>-r<id8> with the restored database
maurice service delete <svc>-r<id8>                    # a restored copy is disposable: its volumes and their data go too
marik backup restore <backup-id> --in-place [--skip-safety-backup]   # destructive plan: safety backup, side db, swap
marik backup schedule <svc> --every daily@03:30 --keep 7 [--keep-daily 30] [--no-verify]  /  --off  /  (no flag: show)
```

`target set` first lists the bucket (prefix) with the given credentials through the same rclone
helper, from the workspace's environment networks, and saves nothing when the bucket does not
exist, the credentials are refused or the endpoint is unreachable; it never creates a bucket.
`--no-check` saves without the check. A schedule writes `~/.config/systemd/user/maurice-backup-<env>-<svc>.{timer,service}` for the workspace
user; the service runs `maurice backup fire <service-id>`, which asks the panel over
`/run/maurice/backup.sock` (the panel checks the caller's uid). Retention runs after a successful
and, unless `--no-verify`, verified backup. Uploads go through the pinned `docker.io/rclone/rclone`
image as the workspace user, on the service's environment network.

Roles: `viewer` reads, `operator` plans everywhere and applies in `dev`, `admin` does everything
including users, tokens and environments. Apply in `prod` and `staging` needs an admin behind a
human token; tokens for bots are created with "human" off. Every state change writes an audit row
(Settings page or `Auth.ListAudit`). The CLI sends its tier (`marik`, `maurice`, …) in the
`Maurice-Tier` header so the audit log shows how a change was made.

Old images of built services are collected after every successful deploy of one: the images of
that service which no deployment keeps (per service of the workspace, the current image and the
previous `MAURICE_IMAGE_KEEP`, default 2, plus anything an installed unit names) are untagged, then
`podman image prune` removes dangling images. It runs without `--all` and `--build-cache`, so
base images and the layer cache that kept images need stay.

Short image names resolve to Docker Hub: `host prepare` writes
`/etc/containers/registries.conf.d/50-maurice.conf` (`unqualified-search-registries = ["docker.io"]`,
`short-name-mode = "permissive"`), read by every workspace user, so `FROM caddy:2-alpine` builds
without a per-user alias file. Re-run `host prepare` on an existing host to get it. A service's
`imageRef` is stored qualified the same way (`postgres:18-alpine` → `docker.io/library/postgres:18-alpine`).

Service definitions are proto JSON (`examples/*.json`): `imageRef`, `ports[]`, `env[]` with
`literal`, `ref` (`{{postgres.url}}`) or `secretName`. Runtime options: `healthCmd` (empty = the
default for postgres / redis-like images, `none` = off; the PostgreSQL default is
`pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}"` when the service sets
`POSTGRES_USER` (literal or secret, read from the container's env at check time), else
`pg_isready -U postgres`; for Redis-compatible images it is `[ "$(redis-cli ping)" = PONG ]`,
authenticating with `REDISCLI_AUTH="$REDIS_PASSWORD"` (or `VALKEY_PASSWORD`, `DFLY_requirepass`)
from the container's env when the service sets one; defaults are computed when the unit is rendered, the service row
stores only what the operator set, so improved defaults reach existing services on their next
apply), `healthInterval`, `healthTimeout`,
`healthRetries`, `healthStartPeriod` (Podman durations), `command[]` (`Exec=`, one argument per
entry) and `ulimits[]` (`memlock=-1:-1`). `marik service upsert` overrides them with
`--health-cmd`, `--health-interval`, `--health-timeout`, `--health-retries`,
`--health-start-period`, `--command '<shell words>'` and repeated `--ulimit`. References take
`host`, `port`, `url`, `user`, `password`, `database`; for PostgreSQL the credentials come from
the provider's `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB`, for Redis-compatible stores
from `REDIS_PASSWORD`, `VALKEY_PASSWORD` or `DFLY_requirepass`. A value that carries a credential
is composed at apply time and delivered as the podman secret `ref-<env>-<service>-<field>`; the
unit, the plan and the database only ever see that name. Such a secret is removed once no service
has the reference any more and no installed unit names it; deleting a backup target removes its
`mrk-backup-<target>-*` credential secrets. A deploy renders the units for the image it would run and compares them with the
installed files: identical units of a running, healthy service mean "up to date, nothing to do"
(no unit is written, nothing restarts, no deployment row is added); identical units of a stopped
or unhealthy service are only started or restarted. The container name is
`<env>-<service>-<image version>`, the version being the image tag (`in-<input hash>` for built
images), so it changes with the image and not with every commit. A deploy clears a failed unit, then
judges the outcome by the state systemd settles in, bounded by the health check timing: with a
health check (`Notify=healthy`) two active readings are enough; without one the unit must stay
active for 10 s with no automatic restart (`NRestarts`); down for 5 s or three automatic restarts
fail it. When the check turns unhealthy, stateless containers are killed (`HealthOnFailure=kill`,
systemd restarts them); stateful ones are stopped with their stop signal and up to 50 s for a clean
shutdown (`HealthOnFailure=stop`, `StopTimeout=50`, `Restart=always`), so a flaky check does not
SIGKILL a database into crash recovery. Workspace users get `LimitMEMLOCK=infinity` on their user manager
(`/etc/systemd/system/user@<uid>.service.d/50-maurice-limits.conf`) so rootless containers can
raise memlock. A service lives in one environment of its
workspace (ADR-012): units are named `<env>-<service>.container`, the network is `<ws>-<env>`,
references resolve inside the same environment, and a secret name resolves to the environment's
secret first and a shared one second. Every published host port must lie inside the workspace's
port block, carved from `MAURICE_PORT_RANGE` (default `20000-39999`, written by `host prepare`).
Pre-1.0 the single migration may be edited in place; reset a dev database when it changes
(`podman volume rm maurice-postgres-data` in the VM).

In the VM: `scripts/vm-run.sh host prepare`, then start the panel as a transient unit and use the
same commands over SSH (see `docs/notes/dev-vm.md`).

Try the API without the UI:

```
curl -s -X POST http://127.0.0.1:7700/maurice.v1.Workspaces/List -H 'content-type: application/json' -d '{}'
```

## Tiers

`marik`, `maurice` and `maurice-odysseus-stella` are the same binary; the tier comes from the name it is invoked by (ADR-007). For local use: `ln -s target/debug/maurice target/debug/marik`.
