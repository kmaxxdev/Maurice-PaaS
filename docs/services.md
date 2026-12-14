# Services

A service is one container in one environment of a workspace. You describe it as proto JSON
(the API's `Service` message, see `proto/maurice/v1/services.proto` and `examples/*.json`) or
in the web form, and `service upsert` turns it into a plan with the unit diff.

```
marik service upsert shop -f web.json --env dev     # new service: --env is required
marik plan apply <plan-id>                          # writes the units; a running service restarts only if its unit changed
marik service deploy shop/dev/web && marik plan apply <plan-id>
```

Upsert replaces the whole definition. CLI flags (`--health-cmd`, `--command`, `--ulimit`,
`--input`, `--build-target`, …) override the matching fields of the file. Arguments that name a
service accept the id or a path: `web`, `shop/web`, `dev/web` or `shop/dev/web`; when a name is
ambiguous the CLI lists the candidates.

## Kinds

| `kind` | Behaviour |
|---|---|
| `SERVICE_KIND_STATELESS` | `Restart=on-failure`; a failing health check kills the container (`HealthOnFailure=kill`) and systemd restarts it |
| `SERVICE_KIND_STATEFUL` | gets a data volume when it declares none; a failing health check stops it with its stop signal and up to 50 s for a clean shutdown (`HealthOnFailure=stop`, `StopTimeout=50`, `Restart=always`); can be backed up ([backups](backups.md)) |

The default data volume is `<env>-<service>-data`, mounted at the image's data directory:
`/var/lib/postgresql/data` for PostgreSQL up to 17, `/var/lib/postgresql` for 18 and newer,
`/var/lib/clickhouse`, `/var/lib/rabbitmq`, and `/data` for Redis-compatible stores, MinIO and
anything else.

## Source: image or build

**Image.** `"imageRef": "postgres:18-alpine"`. Short names are qualified on upsert
(`docker.io/library/postgres:18-alpine`) and resolve to Docker Hub on the host
([installation](installation.md)).

**Build.** `"dockerfilePath": "deploy/api.Dockerfile"`, relative to the root of the service's
project repository. Set the repository first:

```
marik project set shop api --repo https://github.com/example/api.git --ref main
printf '%s' "$(cat deploy_key)" | marik secret set shop api_deploy_key    # private repos
marik project set shop api --repo git@github.com:example/api.git --key-secret api_deploy_key
marik service upsert shop -f api.json --env dev --project api
```

Build fields:

| Field | Meaning |
|---|---|
| `buildContext` | context directory from the repository root; empty = the Dockerfile's directory |
| `buildArgs` | map passed as `--build-arg`; may use `${SOURCE_COMMIT}` (the last commit that touched the inputs) and `${MAURICE_GIT_SHA}` (the deployed commit) |
| `buildTarget` / `--build-target` | Dockerfile stage (`--target`); empty = the last stage |
| `buildInputs` / `--input` | globs from the repository root the image depends on; empty = the whole build context. See [change detection](deploys.md#change-detection) |

Images are built as the workspace user with `podman build --format docker` (so a Dockerfile
`HEALTHCHECK` survives) and tagged `localhost/<workspace>/<project>/<service>:in-<hash>`.
Environments of one workspace share these images.

A service moves to another project with `--project <name>` on upsert; that changes no unit,
volume or data.

## Ports

```json
"ports": [
  { "containerPort": 5432 },
  { "containerPort": 80, "published": true, "hostIp": "127.0.0.1", "hostPort": 20080 }
]
```

A port without `published` is reachable only inside the environment network, by service name.
A published port binds `hostIp:hostPort` (default `127.0.0.1`); the host port must lie in the
workspace's port block. For HTTP prefer a route on the edge ([edge](edge.md)); direct
publishing is the escape hatch for raw TCP. The first port is the one references use.

## Environment, secrets and references

Each `env` entry has a `key` and one of:

| Value | Example | In the unit |
|---|---|---|
| `literal` | `{"key": "APP_ENV", "literal": "dev"}` | `Environment=APP_ENV=dev` |
| `secretName` | `{"key": "POSTGRES_PASSWORD", "secretName": "pg_admin"}` | `Secret=dev-pg_admin,type=env,target=POSTGRES_PASSWORD` |
| `ref` | `{"key": "DATABASE_URL", "ref": "{{postgres.url}}"}` | a literal, or a composed secret when it carries a credential |

In the web form the same lines read `KEY=value`, `KEY=secret:name` and `KEY={{postgres.url}}`.

**Secrets** are set from stdin and never shown again:

```
printf 's3cret' | marik secret set shop pg_admin --env dev   # podman secret dev-pg_admin
printf 'key…'   | marik secret set shop deploy_key            # shared by the workspace: ws-deploy_key
marik secret list shop
maurice secret delete shop pg_admin --env dev                 # every version and the podman secret
```

A secret name in a service resolves to the environment's secret first and the shared one
second. Setting a new value creates a new version; running services keep the old value until
they restart (`marik service restart`). `secret delete` needs the `maurice` tier and is refused
while a service, a deploy key or an installed unit still uses the secret.

**References** read another service of the same environment: `{{<service>.<field>}}`, with
the field one of `host`, `port`, `url`, `user`, `password`, `database`.

| Provider | `url` | Credentials from |
|---|---|---|
| PostgreSQL (image name contains postgres, postgis, pgvector, timescale, or a stateful service with `POSTGRES_*`) | `postgres://user:password@host:port/database` | `POSTGRES_USER` (default `postgres`), `POSTGRES_PASSWORD`, `POSTGRES_DB` (default the user) |
| Redis-compatible (dragonfly, valkey, redis, keydb) | `redis://…` | `REDIS_PASSWORD`, `VALKEY_PASSWORD` or `DFLY_requirepass` |
| anything else | `http://<name>:<first port>` | — |

`host` is the service name on the environment network and `port` its first container port.
A value that carries a credential (a password, or a user or database kept in a secret) is
composed at apply time and delivered as the podman secret `ref-<env>-<service>-<field>`; the
unit, the plan and the database only see that name. Such secrets are removed once no service
uses the reference and no installed unit names it. References to other workspaces are not
supported yet.

## Health checks

| Field / flag | Default |
|---|---|
| `healthCmd` / `--health-cmd` | empty = a default for known images, `none` = disable the image's own check |
| `healthInterval` / `--health-interval` | `10s` |
| `healthTimeout` / `--health-timeout` | Podman's `30s` |
| `healthRetries` / `--health-retries` | Podman's 3 |
| `healthStartPeriod` / `--health-start-period` | `15s` |

Defaults are computed when the unit is rendered, so improved defaults reach existing services
on their next apply:

- PostgreSQL images: `pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}"` when
  the service sets `POSTGRES_USER` (literal or secret, read from the container's environment at
  check time), else `pg_isready -U postgres`.
- Redis-compatible images: `[ "$(redis-cli ping)" = PONG ]`, authenticated through
  `REDISCLI_AUTH` from the container's password variable when one is set.

With a health command the unit uses `Notify=healthy`: systemd considers the service started
only when the check passes, and the deploy waits for that. A Dockerfile `HEALTHCHECK` applies
when the service sets none.

## Command and ulimits

`command` replaces the image's command (`Exec=`), one argument per entry; on the CLI
`--command 'dragonfly --cache_mode=true'` takes shell words, an empty string keeps the image's
command. `ulimits` are `name=soft[:hard]`, `-1` for unlimited, e.g. `memlock=-1:-1` for
Dragonfly. Workspace users get `LimitMEMLOCK=infinity` on their user manager so rootless
containers can raise memlock; workspaces created before this was added need it written (#51)
(see [operations](operations.md#troubleshooting)).

## CPU and memory

`cpu` (fractional cores) and `memory` (bytes) render `CPUQuota=` and `MemoryMax=` on the unit.
They are set in the JSON or the web form; there are no CLI flags, and they have not been
checked under load on a host. Per-workspace slices and cpusets are planned (#33).

## Looking at a running service

```
marik service list shop [--env prod]
marik service get shop/prod/web              # the stored definition as JSON
marik service unit shop/prod/web             # the .container file on disk
marik service logs shop/prod/web [--tail 200] [-f] [--raw]
marik service stats shop/prod/web [--count 0]
marik service exec shop/prod/web [--timeout 300] [--stdin] -- pnpm admin:create
```

`logs` prints one line per journal entry with a local timestamp; `--raw` keeps the epoch and
the journald priority. `exec` runs a program (no shell, no terminal) in the running container
as the workspace user and exits with its status; it needs apply scope in the service's
environment and is written to the audit log with values that look like credentials masked.
Pass secrets through the container's environment, not on the command line.

## Restart, stop, delete

```
marik service restart shop/prod/web          # immediate, no plan
marik service stop shop/prod/web
maurice service delete shop/prod/web [--purge-volumes] && maurice plan apply <id> --confirm
```

`--purge-volumes` removes the `.volume` units; the data stays on disk. A scratch copy restored
from a backup is the exception: deleting it always removes its volumes and data.

## Compose groundwork (being integrated)

> Everything in this section is on the branch `feat/compose-groundwork` (slices S5–S7 of the
> [design note](notes/design-compose-triggers-change-detection.md)) and lands in `main` after
> it has been verified on a host. Names and details may still change.

### Variables and template values

**Variables** are plain, non-secret values, workspace-wide or per environment. An
environment's own variable overrides the workspace one of the same name. A value may itself
hold `${OTHER}` and `{{service.field}}`.

```
marik var set shop API_HOST api.dev.example.com --env dev
marik var set shop DATABASE_URL '{{postgres.url}}' --env dev
marik var list shop
marik var delete shop API_HOST --env dev        # refused while a template needs it
```

`var set` stores the value at once and prints one plan per environment for the services that
use it (apply them to rewrite the units and restart) plus the built services whose next deploy
rebuilds because a build arg changed.

A **template** env value mixes text with variables, secrets, built-ins and references:

```json
{ "key": "API_PUBLIC_URL", "template": "https://${API_HOST}/v1" }
{ "key": "DATABASE_URL",   "template": "postgres://app:${PG_APP_PASSWORD}@{{postgres.host}}:5432/app" }
```

In the web form: `KEY=template:https://${API_HOST}/v1`.

- Syntax: `${NAME}`, `${NAME:-default}` / `${NAME-default}`, `${NAME:?message}` /
  `${NAME?message}`, `$$` for a literal `$`; only the braced form, so a stray `$` stays text.
- `${NAME}` resolves to an environment variable, then a workspace variable, then a secret
  (environment, then shared), then a built-in (`MAURICE_ENV`, `MAURICE_WORKSPACE`,
  `MAURICE_PROJECT`, `MAURICE_SERVICE`), then the default. A name that is both a variable and a
  secret is an error.
- A value that touches a secret or a credential-bearing reference is composed at apply time
  into the podman secret `tpl-<env>-<service>-<key>`; otherwise it is a plain `Environment=`
  line.
- Build args take the same syntax plus `${SOURCE_COMMIT}` and `${MAURICE_GIT_SHA}`; secrets
  and credentials are refused there (they would end up in the image), as in `command` and the
  health check. Resolved build args feed the input hash, so a variable change rebuilds only
  the services that use it.

### Public address references

`{{web.domain}}` is the one public domain of `web`'s route and `{{web.public_url}}` the matching
`https://…` URL (`http://` with TLS off). The service must have exactly one public domain;
exposing, unexposing or changing a domain re-plans the services that read it. While a domain is
being replaced (two domains for a moment, or none), the edge plan warns and leaves those
services as they are until the address resolves again.

### Dependencies and jobs

```json
"dependsOn": [
  { "service": "postgres", "condition": "DEPENDENCY_CONDITION_HEALTHY" },
  { "service": "migrate",  "condition": "DEPENDENCY_CONDITION_COMPLETED" }
]
```

CLI: `--depends-on postgres:healthy --depends-on migrate:completed` (repeat; replaces the
file's list). Conditions: `started` (default), `healthy` (the dependency must have a health
check), `completed` (the dependency must be a job).

- Rendered as `Wants=` + `After=` on the dependency's unit (a job only `After=`), never
  `Requires=`, so redeploying a dependency does not restart its dependents. At boot systemd
  orders the start; with `Notify=healthy`, `After=` waits for the health check.
- A deploy checks each dependency first: one that is down or unhealthy is a plan finding; one
  that is up is waited for at apply.
- The validator refuses unknown services, cycles, `healthy` without a health check and
  `completed` on a non-job.

A **job** (`"kind": "SERVICE_KIND_JOB"`) runs to completion: a migration, a seed. It is a
`.container` unit with `Type=oneshot` and `RemainAfterExit=yes` and no `[Install]`, so it never
starts at boot. Exit 0 records a successful deployment; a failure fails the deploy with the
job's last log lines. A deploy of a service behind `completed` re-runs the job when it never
succeeded or its definition changed since its last successful run; deploying the job itself
always runs it. Jobs are never restarted around an in-place restore.

### Named volumes

```json
"volumes": [
  { "name": "data",   "target": "/var/lib/garage/data" },
  { "name": "config", "target": "/etc/garage", "readOnly": true }
]
```

CLI: `--volume data:/var/lib/garage/data --volume config:/etc/garage:ro` (repeat; replaces the
file's list). Each is a Podman volume `<env>-<service>-<name>`; host paths are refused. A
stateful service without volumes keeps its conventional `data` volume, same name and path as
before. Leaving a volume out of the definition stops mounting it (a plan finding); the volume
and its data stay. An empty list on an existing service keeps its volumes.

### Hardening

```json
"hardening": {
  "readOnly": true, "tmpfs": ["/tmp"], "capDrop": ["all"], "capAdd": ["NET_BIND_SERVICE"],
  "noNewPrivileges": true, "shmSize": "256m", "init": true,
  "stopGracePeriod": "30s", "user": "1000:1000"
}
```

Each field maps to one Quadlet key: `ReadOnly=`, `Tmpfs=`, `DropCapability=`, `AddCapability=`,
`NoNewPrivileges=`, `ShmSize=`, `RunInit=`, `StopTimeout=` (default 50 s for stateful services,
Podman's 10 s otherwise), `User=`/`Group=`. Unset fields render nothing, so existing services
keep byte-identical units.
