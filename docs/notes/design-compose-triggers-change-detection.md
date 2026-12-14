# Design spike: compose projects, change detection and deploy triggers

- **Date:** 2026-12-14
- **Issues:** #42 (compose spike), #41 (change detection), #40 (triggers); related #26 (webhooks), #25 (registry, deploy by digest), #37 (promotion), #39 (named networks)
- **Status:** draft for the owner's review. Once the open questions are answered, the result becomes ADR-013 (compose projects) and ADR-014 (change detection and triggers).
- **Progress (2026-12-14):** S1–S3 are in `main` (merge `6c01180`). S5–S7 (variables and templates, dependencies and jobs, volumes and hardening) are being integrated on `feat/compose-groundwork`. S4 and S8–S14 are open, one issue each on the board. ADR-013 went to PostgreSQL backups, so the records this note turns into will take the next free numbers.

Built against the code at `f593511` (`feat/service-runtime-options`) and the compose files of
`affiliate-forms`, `oil-rig-pump`, `oil-voyage`, `buy-button` and `nicewin-monorepo`.

---

## 0. What exists today and matters here

- A **service** (`maurice-core::Service`) has a source: `Image { reference }` or `Build { dockerfile, context, args }`, plus ports, env (`Literal | Ref | Secret`), health, command, ulimits, routes. Volumes exist in the model but not in the API: a stateful service gets one `data` volume by convention (`model_map.rs`).
- A **project** is per workspace and holds `git_repo`, `git_ref`, `git_key_secret`. All environments share the one `git_ref`.
- **Build** (`maurice-agent/src/host.rs::build_image`): `rm -rf` the checkout, `git clone --depth 1 --branch <ref>`, `podman build --pull=newer -t localhost/<ws>/<env>/<svc>:<sha12> --build-arg … -f … <ctx>`. Each service is a separate clone. The ref is resolved **at apply time**: the plan stores the branch name, not a commit.
- **Deployments** table: `image_digest`, `git_sha`, `status`. Nothing about inputs.
- **Refs** are whole-value only (`parse_ref` strips `{{` and `}}` around the whole string). `host` resolves to the in-network service name, never to a public domain.
- **Units** are deterministic text ("same input, same bytes"). Dependencies between services are not rendered. Prod units carry `AutoUpdate=registry` for every service, built ones included.
- **Policy**: dev auto-applies webhooks; staging and prod accept apply only from a human principal (ADR-011, ADR-012).

---

## 1. Inventory: compose features his projects actually use

Status legend: **✓** expressible today · **+** after a small addition (named) · **✗** no Quadlet or Maurice equivalent (what to do instead).

| Compose feature | Seen in | Status | Mapping |
|---|---|---|---|
| `services.*.image` | all | ✓ | `Source::Image` |
| `build.context`, `build.dockerfile` | all | ✓ | `Source::Build { dockerfile, context }` |
| `build.args` (literal) | affiliate-forms, oil-rig-pump, oil-voyage | ✓ | `build_args` |
| `build.args` with `${VAR}` (`VITE_API_URL: https://${API_HOST}`) | affiliate-forms, oil-rig-pump | + | **variables** (see §2.3); resolved to a literal before the build. A secret in a build arg is refused (it ends up in the image history) |
| `build.target` | oil-rig-pump (`api`), oil-voyage (`migrate`, `api`) | + | new field `build_target` → `podman build --target` |
| `image:` and `build:` together (`pumpgrab/api:${IMAGE_TAG:-prod}`) | oil-rig-pump, oil-voyage | ✓ (ignored) | Maurice names its images; info finding |
| `container_name` | all dev infra files | ✓ (ignored) | Maurice names containers `<env>-<svc>-<version>`; info finding |
| `restart: unless-stopped` | all | ✓ | fixed `Restart=on-failure` |
| `restart: "no"` + one-shot service (`migrate`) | oil-voyage | + | new kind `job`: run to completion as a deploy step, no `[Install]` (see §2.6) |
| `logging: json-file` options | all prod files | ✓ (ignored) | journald with limits; info finding |
| `expose: ["26030"]` | all prod files | ✓ | `Port { container_port, published: None }` |
| `ports: "127.0.0.1:26010:5432"`, `"23010:5432"`, `"${POSTGRES_PORT:-24010}:5432"` | dev infra files, nicewin | ✓ (changed meaning) | container port kept, **not published**. Host ports outside the workspace block are refused (ADR-012). Reaching it means a route (HTTP) or a publish inside the block, set in the panel. Warning finding |
| `ports: "80:80"`, `"443:443/udp"` on a Caddy service | oil-voyage | ✗ | replaced by the two-tier edge (ADR-009). The translator drops a service whose only job is the proxy only when the owner marks it with `x-maurice: { skip: true }`; otherwise it is an error finding |
| `environment:` map, literal values | all | ✓ | `EnvValue::Literal` |
| `environment:` list form (`- S3_HOST=${S3_HOST}`) | nicewin cdn | ✓ | parser concern only |
| `${VAR}`, `${VAR:-default}`, `${VAR-default}`, `${VAR:?msg}`, `${VAR?msg}` | all prod files | + | interpolation against **variables + secrets + refs** of the environment (§2.3) |
| value that embeds a secret (`postgresql://${POSTGRES_USER}:${POSTGRES_PASSWORD}@postgres/…`) | oil-voyage, nicewin | + | new `EnvValue::Template(String)`: text with embedded `{{…}}`. Composed at apply time into a podman secret like today's credential refs (`refs.rs` already has `Piece::Text`/`Piece::Secret`) |
| `$$` escape (`pg_isready -U $${POSTGRES_USER}`, `$$HEALTH_PATH`) | oil-voyage, oil-rig-pump | ✓ | becomes `$`; `escape_exec` already doubles `$` for systemd |
| `healthcheck.test` `CMD-SHELL` / `CMD`, `interval`, `timeout`, `retries`, `start_period` | all | ✓ | `health_cmd` + `HealthTiming`. `CMD` arrays are rendered as a JSON array string. **Check on the VM** that `HealthCmd=["a","b"]` runs in exec form under Podman 5 |
| `command:` list, with `${VAR}` in args (`--maxmemory=${DRAGONFLY_MAXMEMORY:-2gb}`) | dragonfly everywhere | ✓ / + | `command`; interpolated with plain variables only (a secret in `Exec=` would be written to disk: error) |
| `ulimits: memlock: -1` | dragonfly everywhere | ✓ | `ulimits: ["memlock=-1:-1"]` (plus the user manager's `LimitMEMLOCK`, already written by `host prepare`) |
| `volumes:` named (`postgres:/var/lib/postgresql`) | all infra files | + | **volumes in the API** (table `volumes`); stable name `<env>-<svc>-<name>.volume`, so a sync never renames one |
| top-level `volumes: x: { name: … }` | all infra files | ✓ (ignored) | Maurice names volumes; info finding |
| bind mount of a repo file (`./Caddyfile:/etc/caddy/Caddyfile:ro`, `./packages/garage/garage.toml:…:ro`) | oil-voyage, nicewin | ✗ (v1) | nothing is checked out at runtime. v1: error finding "bake it into the image". Later: "repo files" exported at the deployed commit to `~/.local/share/maurice/files/<env>/<svc>/` and bind-mounted read-only (their blobs count as inputs) |
| `networks: [default, infra]` + `infra: { external: true, name: … }` | all prod files | ✓ (collapsed) | every service of an environment is already on one network where the databases also live. Info finding |
| several networks with `internal: true` (`core`, `vault`, `edge`) | oil-voyage | ✗ (v1) | segmentation is lost: warning finding. #39 (named networks) can bring it back; Quadlet `.network` supports `Internal=true` and `Network=` may repeat |
| `depends_on` short form and `condition: service_healthy / service_started / service_completed_successfully` | affiliate-forms, oil-voyage, buy-button, nicewin | + | table `service_deps`: deploy order in plans plus `Wants=`/`After=` in the unit (§2.6). Not `Requires=`: that would restart dependents on every redeploy of the dependency |
| `labels: traefik.*` | all prod files | ✓ (ignored) | the edge replaces Traefik |
| `security_opt: [no-new-privileges:true]`, `read_only`, `cap_drop: [ALL]`, `tmpfs`, `shm_size`, `init: true` | oil-voyage | + | "hardening" fields → Quadlet `NoNewPrivileges=`, `ReadOnly=`, `DropCapability=`, `Tmpfs=`, `ShmSize=`, `RunInit=` (all exist as Quadlet keys; there is no `Init=`) |
| YAML anchors, aliases, `<<:` merge with a list (`<<: [*common, *public]`), scalar anchors in `x-*` (`x-db-url: &db-url postgresql://…`) | all prod files | ✓ (parser) | handled by the translator. **Check** that the chosen YAML crate applies `<<` with a sequence of aliases. `serde_yaml` is archived, so pick its successor deliberately |
| top-level `name:` | oil-rig-pump, oil-voyage, buy-button | ✓ (ignored) | the project name is Maurice's |
| several compose files per project (`docker-compose.yaml` infra + `docker-compose.services.yaml` / `docker-compose.prod.yaml`) | affiliate-forms, oil-rig-pump | + | `compose_files` per environment, merged in order like `docker compose -f a -f b` |
| Coolify's `SOURCE_COMMIT` build arg | affiliate-forms, oil-rig-pump | + | a built-in variable, see §3.4 (it must not defeat change detection) |
| **Not used anywhere:** `profiles`, `env_file`, `extends`, `include`, top-level `secrets`/`configs`, `deploy:`, `network_mode`, `extra_hosts`, `entrypoint`, `user`, `working_dir` | — | — | error finding "unsupported" in v1; add on demand |

The pattern in his files: **prod compose files hold only the application services**. Postgres and Dragonfly live in a separate file (or none), and the app stack gets `DATABASE_URL`/`DRAGONFLY_URL` from the environment. That suits Maurice: databases stay panel-native, and a compose sync never touches them by construction.

---

## 2. Compose model

### 2.1 Variant A: one-time import

`marik compose import <workspace> --project affiliate-forms --env dev -f docker-compose.yaml -f docker-compose.services.yaml`
reads the files (from a path or from the repo at a commit), translates them into `PlanUpsertServiceRequest`s, and prints the findings table. After that, the compose file means nothing to Maurice.

- **Sync vs full**: both are project-level deploy actions over Maurice services (§2.5). The compose file plays no part.
- **Secrets and per-env values**: on import, every `${VAR}` is either resolved from the given variables or turned into a required variable/secret. Afterwards they are ordinary per-environment env vars and secrets.
- **Interpolation**: once, at import.
- **Databases on sync**: untouched unless their own definition changed (it can only change through the panel).
- **What breaks**: two sources of truth from day one. The repo's compose keeps changing (new env var, new service, new build arg) and nobody carries it over, so the next deploy runs with a stale definition. Each environment has to be imported separately and kept in step by hand. This is today's `deploy/maurice/README.md` situation, automated once.

### 2.2 Variant B: compose file in the repo is the source of truth, translated on every deploy

The project, per environment, points at compose files in its repo. On every deploy (manual, trigger, sync or full), Maurice:

1. resolves the ref to a commit **at plan time**;
2. reads the compose files at that commit from the project mirror (`git show <sha>:<path>`, no checkout);
3. merges, interpolates against the environment's variables and secrets, and translates into a desired `Vec<Service>` plus findings;
4. diffs the desired set against the services in the environment that belong to this project: create / update / unchanged / remove;
5. for each created or updated service, computes the input hash (§3) and decides build vs reuse;
6. emits **one plan** for the project and environment.

**Field ownership.** Compose owns: source (image/build/args/target/inputs), command, env (keys and the shape of each value), health, ulimits, depends_on, hardening, volumes (mount points). Maurice owns, per environment: variables and secret values, routes and domains, published ports, resources (cpu, memory), `kind` override, isolation. In a linked project the panel refuses to edit a compose-owned field ("edit the compose file") and shows where it came from (`docker-compose.services.yaml:57`).

- **Sync vs full**: §2.5. Sync is the natural default here, because a definition diff per service already falls out of step 4.
- **Secrets and per-env values**: never in the compose file. The file says `JWT_SECRET: ${JWT_SECRET:?}`. The environment has a secret `JWT_SECRET`, and the translator turns the entry into `EnvValue::Secret("prod-JWT_SECRET")`. Plain per-env values (`API_HOST`) are **variables** (§2.3). One compose file serves dev, staging and prod; only the variables and secrets differ. A per-environment overlay file (`docker-compose.prod.yaml`) is allowed for structural differences.
- **Interpolation**: on every deploy, at plan time, so the plan shows resolved plain values and the names of secrets.
- **Databases on sync**: stateful services are best kept out of the linked compose (as his prod files already do). If the compose does contain one, a sync applies its changes only through a separate plan that always needs a human, even in dev, with the backup step from ADR-010. A sync never deletes a volume. A service that disappears from the compose is a destructive change (`destructive: true`), so `marik` refuses it and triggers never auto-apply it.
- **What breaks**: a rename in compose reads as delete + create. Detect it: a "removed X, added Y with the same build" pair becomes a warning that suggests `x-maurice: { renamed_from: X }`. Compose files written for Coolify carry noise (Traefik labels, external networks, a Caddy service), which becomes info findings, or errors for the Caddy-with-80/443 case. A typo in a variable name breaks a deploy, but at plan time with a finding, not at runtime.

### 2.3 Variables and interpolation (needed by A and B)

New per-environment **variables**: plain, non-secret values (`API_HOST=api.example.com`), workspace-wide or env-scoped, like secrets (`secrets.environment_id` nullable). A variable value may itself be a ref (`{{postgres.url}}`), which is how a Coolify-style `DATABASE_URL: ${DATABASE_URL:?}` works unchanged.

`${NAME}` resolves in this order (first hit wins):

1. env-scoped variable → 2. workspace variable → 3. env-scoped secret → 4. workspace secret → 5. built-ins (`MAURICE_ENV`, `MAURICE_PROJECT`, `SOURCE_COMMIT`, §3.4) → 6. the compose default (`:-`, `-`) → 7. `:?`/`?` → error finding with the compose message; plain `${X}` unresolved → empty string plus a warning (compose behaviour).

A name that exists both as a variable and as a secret is an error. What a resolved value becomes depends on where it lands:

| Where `${X}` lands | X is a variable | X is a secret | X is a variable holding a ref |
|---|---|---|---|
| env value, whole (`K: ${X}`) | `Literal` | `Secret(name)` | `Ref` (credential refs → podman secret, as today) |
| env value, embedded (`https://${X}/v1`) | `Literal` | `Template` → podman secret | `Template` |
| build arg | literal | **error** (use a build secret) | literal only if it resolves to plain text |
| command, health_cmd, image | literal | **error** (would be written to disk) | literal only if plain |

Interpolation follows the compose spec: `$VAR`, `${VAR}`, `:-`, `-`, `:?`, `?`, nesting, `$$`. Keys are not interpolated. About 150 lines plus tests. Fixtures: **synthetic** files modelled on his, not verbatim copies. The Maurice repo is public, and his files carry domains and operational notes.

### 2.4 Variant C: run compose itself inside the workspace

`docker-compose` (or `podman-compose`) against a per-user `podman.socket` in the workspace, `up -d --build`, with the edge pointing at compose-managed containers.

- **Sync vs full**: compose recreates only containers whose config hash changed (sync, for free), but `up --build` rebuilds every image that has a `build:` section (cache permitting). Full = `up -d --build --force-recreate`.
- **Secrets / per-env**: an `--env-file` per environment written to disk in the workspace home, so secret values sit in a plain file, which breaks "secrets never written to units or disk".
- **Interpolation**: compose's own, exact.
- **Databases on sync**: untouched unless their config changed; `down` would be dangerous.
- **What breaks**: everything Maurice is for. No Quadlet units ("files on disk are the truth" is gone), no plan with a unit diff, no health-gated blue-green (ADR-010), no per-service logs/stats labels, a Docker-API socket per workspace (the very `docker.sock` pain from the README), a third-party Python tool (`podman-compose`) or Docker's binary on the host. Change detection would still have to be ours.

### 2.5 Sync and full redeploy (project-level actions, for A and B)

A **project deploy** takes `(project, environment, commit, services in scope, mode, force_rebuild)`. Per service in scope it compares the target with the latest healthy deployment:

| Definition hash | Input hash | Sync does | Full does |
|---|---|---|---|
| same | same | nothing: "unchanged since `<sha>`" | recreate the container (blue-green for stateless) |
| changed | same | rewrite the unit, recreate (no build) | same |
| any | changed | build, or reuse the image if `in-<hash>` already exists; recreate | same |
| new service | — | create | create |
| gone from compose (B) | — | destructive "remove" change; never auto-applied | same |

- **Definition hash** = sha256 of the rendered `.container` unit with the `Image=`, `ContainerName=` and `maurice.version` lines blanked, plus the versions of every secret the unit references (so a rotated password restarts its dependents, as the README promises). The renderer is deterministic, so this is free.
- **force_rebuild** ignores existing `in-<hash>` images and passes `--no-cache`.
- **Order** within a plan: jobs and `depends_on` targets first, waiting for `healthy`/`completed`. Independent builds run in parallel (default 2 at a time per workspace).
- **Stateful services** in scope: in full mode they restart in place after the backup step, and their changes go into a second plan that always needs a human.

### 2.6 Unit fragments for the additions

`depends_on: { af-api: { condition: service_healthy } }` on `af-bot`:

```ini
# prod-af-bot.container
[Unit]
Description=af-bot in affiliate-app/prod (stateless)
Wants=prod-af-api.service
After=prod-af-api.service
```

Because `prod-af-api` has `Notify=healthy`, `After=` makes a cold start (boot) wait for its health. During a deploy the panel orders the steps itself. `Requires=` is deliberately not used: it propagates restarts, so a sync of `af-api` would bounce `af-bot`.

Hardening (`<<: *hardened` in oil-voyage):

```ini
[Container]
ReadOnly=true
Tmpfs=/tmp
DropCapability=all
NoNewPrivileges=true
RunInit=true
ShmSize=256m
```

A job (`migrate`, `restart: "no"`, `service_completed_successfully`) is run by the agent as a deploy step. It also gets a `.container` with no `[Install]` so it can be re-run by hand:

```ini
# prod-migrate.container
[Container]
Image=localhost/oil-voyage/oil-voyage/migrate:in-5e0c91d2a4b7f3e1
Network=oil-voyage-prod.network
Secret=ref-prod-postgres-url,type=env,target=DATABASE_URL
[Service]
Type=oneshot
Restart=no
```

**Check on the VM**: that Quadlet accepts `Type=oneshot` in `[Service]` of a `.container` and that `systemctl --user start --wait`-style waiting reports the exit code. Fallback: the agent runs `podman run --rm` with the same arguments.

### 2.7 Recommendation

**Variant B, built in two steps, with A as the first step.** The translator (compose → `Vec<Service>` + findings) is the same code for both. Ship it first as `marik compose import` (A). That is useful immediately: it replaces hand translations like `deploy/maurice/README.md` and tests the translator against his five repos. Then add the link (`compose_files` per environment + sync on every deploy), which turns A into B.

Why B: his compose files are where his services are actually defined and where they change. Every other variant leaves Maurice with a stale copy. B keeps Maurice's per-service control (units, plans, health-gated blue-green, per-env secrets) and costs one translation per deploy, which is cheap: it reads files from the git mirror, no build involved. C is rejected: it gives up the units, plans and secret handling Maurice exists for.

What it costs (slices in §5): variables + template values, volumes in the API, `service_deps`, `build_target`, a job kind, hardening fields, the translator, a per-environment project link (`compose_files`, `git_ref`), the project-level deploy RPC and the ownership guard in the panel. About 9 agent-sized slices for compose, sharing the git mirror and input hash with change detection.

---

## 3. Change detection

### 3.1 How a service's inputs are determined (options)

| Option | Works for his repos? | Notes |
|---|---|---|
| **Build context minus `.dockerignore`** | **No.** affiliate-forms: context `.`, `COPY . .`, `.dockerignore` excludes only `node_modules`, `dist`, `.env`, `.git`. Every commit (even `CONTEXT.md`) changes every service's context | This is the hermetically "correct" answer (the image really contains every file), so it's useful as a "strict" mode, not as the default. Podman reads `.containerignore` or `.dockerignore` from the context directory only (`.containerignore` wins), so Maurice must look in the same place. Dockerignore matching is Go `filepath.Match` + `**`, not gitignore |
| **Explicit globs per service** | Yes | Simple, predictable; a wrong glob means a stale deploy. Mitigated by validation (below) |
| **Derived from workspace tooling** (pnpm `workspace:` deps, `cargo metadata` path deps, `go list -deps` / `go.work`) | Yes, best accuracy | pnpm: api → `@affiliate-forms/database` → `services/api`, `packages/database`, plus root files. Needs parsing manifests at plan time; per-language code |
| **Dockerfile `COPY` sources** | Yes for oil-rig-pump (hub copies `hub/src`, `hub/public`, `hub/*.json` + lockfiles), no for affiliate-forms (`COPY . .`) | Exact where the Dockerfile is specific; falls back to globs on `COPY . .` |
| **Content hash of the resolved build context** | Same as the first row | — |

**Measured on affiliate-forms** (last 14 first-parent commits, 5 built services = 70 potential builds): with explicit inputs (service dir + workspace deps + its Dockerfile + `deploy/start.sh`/`Caddyfile` + root `package.json`/`pnpm-workspace.yaml`), **27 of 70** builds would run. `prices` would have rebuilt once in 14 commits; one commit (`106c34d`, backlog notes) rebuilds nothing. Context hashing would run all 70. Adding `pnpm-lock.yaml` as an input of every service adds the 2 commits that touched it.

### 3.2 What git gives for free (checked locally on a bare clone of affiliate-forms)

- `git diff --name-only A..B -- <paths>` works in a bare repository. Plain paths and `':(glob)services/api/**'`, `':(exclude)**/*.md'` pathspecs work. A pathspec that matches nothing **returns nothing with exit code 0**, so a typo in an input glob silently means "never changes". Maurice must check that every pattern matches at least one file at the target commit.
- `git rev-parse <sha>:services/api` gives the **tree id** of a directory. That is a content hash of the whole subtree, without reading a blob.
- **Shallow clones break diffs**: with `--depth 1` (today's build path), `git diff <old>..HEAD` fails with `Invalid revision range` until the old commit is fetched (`git fetch --depth 1 origin <sha>` did work against a local server).
- **A partial clone with `--filter=blob:none`** holds all commits and trees but no blobs (319 objects vs 976 for affiliate-forms). `diff --name-only`, `rev-parse <sha>:<dir>` and `ls-tree -r` worked **without fetching any blob**. `git archive <sha> <paths>` then fetched only the blobs it needed. If the server does not support filters, git prints `warning: filtering not recognized by server, ignoring` and does a full clone, so this degrades safely. (GitHub and GitLab support partial clone; `file://` needs `uploadpack.allowFilter`.)

So **change detection does not need diffs at all**: compare input hashes computed from tree and blob ids at each commit. Diffs are only for showing "which files changed".

### 3.3 The input hash

Computed at plan time from the project mirror, one `git ls-tree -r <sha>` per commit (no blobs), patterns matched in Rust with `globset`:

```text
input_hash = sha256(canonical_json({
  "v": 1,                                   // bump when Maurice changes how it builds
  "dockerfile": ["deploy/node.Dockerfile", "<blob id>"],
  "context": ".",
  "ignore": "<blob id of <context>/.containerignore or .dockerignore, or null>",
  "target": null,
  "inputs": [["services/api/**", [["services/api/src/main.ts", "<blob>"], ...]], ...],
  "args": {"SERVICE": "api", "PORT": "26030"},        // resolved, plain only
  "build_secrets": {"NPM_TOKEN": 3},                  // secret name -> version, never the value
  "base_images": {}                                   // v2: FROM ref -> digest
}))
```

The Dockerfile and the ignore file are always inputs. A service with no declared inputs falls back to "the whole context after the ignore file" (safe, slow). Every pattern must match something (finding `build.input_matches_nothing`, error).

**Non-repo inputs:**

- **Build args**: resolved values are in the hash. Changing `VITE_API_URL` rebuilds `app` and `dashboard` only.
- **Build-time secrets** (`podman build --secret id=…`): name and version in the hash, never the value. A rotation rebuilds.
- **Base images**: v1 keeps them out of the hash, because resolving every `FROM` at plan time costs a registry round-trip per base. The build keeps `--pull=newer` (pull when the registry digest differs), and the digests actually used are recorded per deployment (`podman image inspect` of the `FROM` images). A **"refresh bases"** action (manual, later on a schedule) runs a full rebuild of the selected services. v2: resolve `FROM` digests at plan time (after `ARG` substitution, e.g. `${NODE_IMAGE}`) and put them in the hash.

### 3.4 `SOURCE_COMMIT` and other per-commit values

`SOURCE_COMMIT: ${SOURCE_COMMIT:-}` (affiliate-forms, oil-rig-pump) would change every build's hash on every commit. Maurice provides two built-ins:

- `SOURCE_COMMIT` = the **input commit**: the newest commit at or before the target that touched this service's inputs (`git log -1 --format=%H <sha> -- <inputs>`, which works on the blob-less mirror). It is stable while the inputs are, so cache busting keeps working and change detection is not defeated. It is computed after the hash, from the same inputs, so it does not feed back into it.
- `MAURICE_GIT_SHA` = the target commit. Using it in a build arg gives a warning: "every commit rebuilds this service".

### 3.5 What is stored per deployment

`deployments` gains:

| Column | Example | Why |
|---|---|---|
| `input_hash` | `3f2a…` (64 hex) | the comparison key |
| `inputs` jsonb | `{"patterns": [...], "matched": 412, "dockerfile": "<blob>"}` | explain a decision; the full file list is recomputable from git |
| `input_commit` | `0fa3f73…` | "unchanged since 0fa3f73" |
| `definition_hash` | `9b1c…` | sync decision for unit-only changes |
| `image_ref` | `localhost/affiliate-app/affiliate-forms/af-api:in-3f2a91c07d55e6b4` | reuse |
| `base_digests` jsonb | `{"node:24-alpine": "sha256:…"}` | "refresh bases" and audit |
| `build_reused` bool | `true` | the plan said "reused" and it was |
| `project_deploy_id` uuid | — | groups one project deploy (and its trigger delivery) |
| `mode` | `sync` / `full` / `single` | history |

`image_digest` stays (deploy by digest, #25). `git_sha` stays as the target commit.

### 3.6 Image tags, the local cache and the registry

- **Tag by input hash**: `localhost/<ws>/<project>/<service>:in-<first 16 hex>`. Before building, `podman image exists <tag>` (the agent's new op). A hit means no build. That covers revert-to-previous, dev → prod with identical args, and two branches with the same tree for that service. The environment is **removed from the image name** (today `localhost/<ws>/<env>/<svc>`) so environments of one workspace share images. Different build args per environment give different hashes anyway.
- **Layer cache**: `podman build` caches intermediate layers by default (`--layers` defaults to true), per workspace user's storage. `RUN --mount=type=cache` (affiliate-forms' pnpm store) works rootless, as the README notes. Maurice must not wipe this cache: no blanket `podman image prune -a`. GC keeps the images of the last 5 deployments per service and environment and leaves intermediate layers younger than 7 days.
- **`--cache-from` / `--cache-to`** take a *repository* and are ignored unless `--layers` is set. They only matter once there is a registry (#25): `--layers --cache-to <zot>/<ws>/cache --cache-from <zot>/<ws>/cache` keeps the cache across local GC and host moves (#38). Not needed in v1.
- **With zot (#25)**: push `in-<hash>`; "exists" becomes a manifest HEAD on zot; units deploy by digest; promotion (#37) copies the digest. That only works because the tag is content-addressed, not per environment.
- **Reproducibility caveat**: with `COPY . .`, an image reused for a later commit contains the *older* copies of files outside the declared inputs (README, other apps' sources). That is the trade-off of explicit inputs. The plan shows "N files outside inputs changed" as info, and **strict mode** (`inputs: ["**"]`) is one click away.

### 3.7 Escape hatches

- `force_rebuild` on any deploy: ignore the existing tag, `--no-cache`, `--pull=always`.
- Per-service `inputs: ["**"]` (strict).
- "Rebuild" checkbox per service on the deploy page.
- `marik service deploy <svc> --rebuild`.

### 3.8 Recommendation

**v1**: explicit input globs per service, in `x-maurice.inputs` of the compose service (linked projects) or a panel field (others). Missing = whole context. Input hash over git object ids from a blob-less mirror, plus resolved build args and build-secret versions. Tag `in-<hash>`, reuse by `podman image exists`. Store the deployment columns above. `SOURCE_COMMIT` = input commit. The whole `pnpm-lock.yaml` / `Cargo.lock` / `go.sum` counts as an input when listed.

**v2**: "suggest inputs" from pnpm/cargo/go workspace graphs and Dockerfile `COPY` sources, shown as a diff the owner accepts into the globs (no hidden magic). Lockfile slicing: hash only the importer's closure in `pnpm-lock.yaml`, or the package's entries in `Cargo.lock`. Base image digests in the hash. zot cache.

---

## 4. Triggers

### 4.1 One entry point, many sources

Every way of starting a deploy produces the same internal request:

```rust
struct DeployRequest {
    project_id: Uuid,
    environment: Env,
    commit: String,            // full sha, resolved before planning
    services: ServiceSet,      // All | Names(Vec<String>)
    mode: Mode,                // Sync | Full
    force_rebuild: bool,
    origin: Origin,            // Manual{user} | Webhook{delivery_id} | Rule{trigger_id} | Api{token_id} | …
}
```

Webhooks (#26), trigger rules (#40), the manual page, the CLI, and whatever the owner's own idea turns out to be are all just producers of `DeployRequest`. A queue per `(project, environment)` runs one at a time. A newer request for the same pair **supersedes** a queued one that has not started (its plan is discarded with reason "superseded by <delivery>"). A running one finishes.

### 4.2 Endpoint and delivery log (#26)

- One endpoint per project: `POST /hooks/git/<hook_id>`. `hook_id` is 128 random bits (not the project name), with a per-project secret.
- Provider detected by headers. GitHub: `X-GitHub-Event` + HMAC `X-Hub-Signature-256`. Gitea: `X-Gitea-Signature` HMAC. GitLab: `X-Gitlab-Token` compared in constant time. Signature checked **before** parsing JSON; body capped at 1 MiB; delivery ids (`X-GitHub-Delivery`, `X-Gitlab-Event-UUID`) unique, so replays are ignored.
- Only `/hooks/*` needs to be reachable from the git host. The host edge can route a `hooks.<domain>` to the panel for that prefix only, while the UI stays private.
- **Delivery log**: every request is stored, matched or not: provider, event, ref, before/after sha, signature ok, the rules that matched, the plans created, outcome, and an error text. "Redeliver" re-runs the matching on a stored delivery.

### 4.3 Rule model (#40)

```text
trigger
  project            affiliate-forms
  position           ordered; all matching rules fire (one plan per environment)
  event              push | tag
  ref_pattern        "main", "release/*", "v*"   (* stays within one path segment, ** crosses /)
  environment        dev | staging | prod
  services           ["*"] | ["af-api", "af-bot"]
  paths              optional extra filter, e.g. ["services/api/**"]: the push must touch one of them
  mode               sync | full
  apply              auto | plan          (auto is only possible in dev: ADR-011/012)
  enabled            bool
```

- Patterns are written against the short name (`main`, `v1.2.0`); `event` decides between `refs/heads/` and `refs/tags/`.
- `paths` reuses change detection: it filters on `git diff --name-only before..after -- <paths>` from the mirror. That is only a gate. Which services are actually rebuilt is still decided by input hashes, so `paths` is rarely needed. It is there for "deploy only when deploy/ or services/ changed".
- A webhook principal is non-human (`trigger:<id>`). Dev rules with `apply: auto` apply right away. Staging/prod rules always stop at a plan that waits for a human (Telegram notification, #31, later).
- Per-environment refs: a rule decides which commit goes where, which retires the single `projects.git_ref` for automated deploys. Manual deploys pick a ref or commit, with the environment's default ref from the project link (§5, S4).

Example for affiliate-forms:

| # | event | ref | env | services | mode | apply |
|---|---|---|---|---|---|---|
| 1 | push | `main` | dev | `*` | sync | auto |
| 2 | tag | `v*` | prod | `*` | sync | plan |

### 4.4 Manual redeploy page

Per project, a tab per environment:

| ☐ | Service | Running | Deployed from | Target (`main` @ `a732268`) | State |
|---|---|---|---|---|---|
| ☐ | af-api | healthy | `994d74a` | inputs changed: 38 files (`services/api/src/…`, `packages/database/prisma/…`) | **changed** |
| ☐ | af-bot | healthy | `4666d22` | — | unchanged since `4666d22` |
| ☐ | af-prices | healthy | `4666d22` | — | unchanged since `4666d22` |
| ☐ | af-app | healthy | `994d74a` | inputs changed: 29 files | **changed** |
| — | postgres | healthy | image `postgres:18-alpine` | not part of the compose | panel-managed |

Actions: **Sync** (all, or the selected rows), **Full redeploy** (all or selected), **Rebuild** checkbox (force), a ref or commit field, **Preview** (= create the plan and show it, nothing runs). Below: the latest deliveries with their outcome and links to plans.

### 4.5 The owner's own trigger idea: open question

He said he has his own idea that is not Coolify-style webhooks and did not spell it out. **Not designed here.** Because everything goes through `DeployRequest` (§4.1), whatever it is plugs in as one more producer. Three guesses he can confirm or reject:

1. **Git push to Maurice itself** (Dokku/Heroku style): Maurice hosts a bare repo per project (`git push maurice main`), and the push is the trigger. This fits that `oil-rig-pump` has no remote and affiliate-forms' GitLab is unreachable from the VM, so today a session refreshes bare clones by hand.
2. **CI calls Maurice after tests pass**: a GitLab CI job runs `marik deploy --project affiliate-forms --env dev --commit $CI_COMMIT_SHA` with a scoped non-human token. Maurice deploys only commits that went green, and the rules live in `.gitlab-ci.yml`.
3. **Maurice polls**: `git ls-remote` every N seconds per project (or watches a local repo path), no inbound endpoint at all. That works behind NAT or a VPN-only GitLab.

---

## 5. Slicing

Ordered. Each slice is sized for one agent and lands as its own branch and merge.

| # | Slice | Depends on | DB | Proto | Issue |
|---|---|---|---|---|---|
| S1 | **Project git mirror**: per-project bare partial clone `~/.cache/maurice/git/<project>.git` (`--filter=blob:none`), agent ops `git_fetch`, `git_resolve(ref)→sha`, `git_ls_tree(sha)`, `git_diff_names(a,b,paths)`, `git_show(sha,path)`, `git_export(sha,dest)` (`git archive`). Builds export from the mirror at a **pinned sha** instead of `rm -rf` + `clone --depth 1` per service; `PlanDeploy` resolves the ref at plan time and stores the sha in the plan | — | — | `PlanDeployRequest.version` documented as "commit or ref, resolved at plan time" | #41 |
| S2 | **Input hash + reuse**: `Source::Build { inputs, target }`, input hash in `maurice-core` (pure, fed by `ls-tree` output), tag `in-<hash>`, `podman image exists` skip, image name without env, plan line "unchanged since `<sha>`" / "reused `in-…`", `SOURCE_COMMIT`/`MAURICE_GIT_SHA` built-ins, pattern validation | S1 | `services.build_inputs jsonb default '[]'`, `services.build_target text`; `deployments.input_hash, inputs, input_commit, image_ref, build_reused, base_digests` | `Service.build_inputs = 22`, `Service.build_target = 23`; `PlannedChange.Kind.KIND_UNCHANGED = 12`, `KIND_REUSE_IMAGE = 13` | #41 |
| S3 | **Force rebuild**: `--no-cache --pull=always`, ignore the existing tag; CLI `--rebuild` | S2 | — | `PlanDeployRequest.force_rebuild = 3` | #41 |
| S4 | **Project deploy (sync/full)**: definition hash, per-service decision table §2.5, one plan for many services, ordering stateful → others (deps arrive in S6), parallel builds (2), per-(project, env) queue with superseding; **project ↔ environment link** with a default ref per environment | S2 | `project_environments (project_id, environment_id, git_ref, compose_files text[], unique(project_id, environment_id))`; `project_deploys (id, project_id, environment_id, commit_sha, mode, force, origin jsonb, plan_id, created_at)`; `deployments.definition_hash, project_deploy_id, mode` | new `Deploys` service: `PlanProjectDeploy(project_id, environment, ref, services[], mode, force_rebuild) → Plan`, `GetProjectState(project_id, environment) → ProjectState { repeated ServiceDeployState }` | #42 / #41 |
| S5 | **Variables + template values**: env/workspace variables, `EnvValue::Template`, resolution order §2.3; panel and CLI `marik var set` | — | `variables (id, workspace_id, environment_id null, name, value, unique nulls not distinct (workspace_id, environment_id, name))`; `env_vars.value_kind` gains `'template'` | `Variables` service (List/Set/Delete); `EnvVar.template = 5` | #42 |
| S6 | **depends_on + jobs**: `service_deps`, `Wants=`/`After=` rendering, plan ordering with health/completion waits; kind `job` run as a deploy step (VM check of `Type=oneshot`) | S4 | `service_deps (service_id, depends_on_id, condition check in ('started','healthy','completed'))`; `services.kind` check adds `'job'` | `Service.depends_on = 24` (`repeated Dependency { name, condition }`); `ServiceKind.SERVICE_KIND_JOB = 3` | #42 |
| S7 | **Volumes in the API + hardening fields**: named volumes per service (replaces the stateful `data` convention, migrating it), `read_only`, `tmpfs`, `cap_drop`, `no_new_privileges`, `shm_size`, `init` | — | `volumes (id, service_id, name, target, read_only)`; `services.hardening jsonb default '{}'` | `Service.volumes = 25`, `Service.hardening = 26` | #42 |
| S8 | **Compose translator** in `maurice-core` (pure): parse, merge files, anchors/merge keys, interpolation, translate, findings with file:line. Synthetic fixtures modelled on the five repos. `marik compose import` (variant A) as its first user | S5, S6, S7 (fields to translate into) | — | `Compose.PlanImport(workspace_id, project, environment, files[] or {ref, paths[]}, variables) → Plan` | #42 |
| S9 | **Linked compose projects** (variant B): `project_environments.compose_files`, translate on every project deploy, create/update/remove diff, field ownership guard in API and UI, `x-maurice` (`inputs`, `skip`, `renamed_from`, `kind`) | S4, S8 | `projects.definition_source text check in ('panel','compose') default 'panel'`; `services.origin jsonb` (file and line) | `Project.definition_source = 7`; `Service.origin = 27` (read-only) | #42 |
| S10 | **Webhook receiver + delivery log**: endpoint, provider verification, replay protection, `DeployRequest` producer with a default rule "configured ref → dev, all, sync" | S4 | `git_hooks (project_id pk, hook_id text unique, secret_id uuid)`; `deliveries (id, project_id, received_at, provider, event, ref, before_sha, after_sha, signature_ok, matched jsonb, plan_ids uuid[], outcome, error, delivery_key text unique)` | `Hooks.Get/Rotate(project_id)`, `Hooks.ListDeliveries`, `Hooks.Redeliver` | #26 |
| S11 | **Trigger rules**: table, matching (`globset` on refs), `paths` gate, auto-apply in dev via a non-human principal | S10 | `triggers (id, project_id, environment_id, position, event, ref_pattern, services text[], paths text[], mode, apply, enabled)` | `Triggers.List/Upsert/Delete` | #40 |
| S12 | **Deploy page in the UI**: per-env state table, multi-select sync/full/rebuild, preview, deliveries list | S4 (S10, S11 for the deliveries part) | — | uses S4/S10 RPCs | #40 |
| S13 | **zot + deploy by digest**: push `in-<hash>`, existence by manifest HEAD, `--cache-to/--cache-from`, units by digest, **no `AutoUpdate=registry` for built images** | S2 | `deployments.image_digest` filled with the real digest | — | #25 |
| S14 | **Suggested inputs** (pnpm/cargo/go graphs, Dockerfile `COPY`), lockfile slicing, base digests in the hash, "refresh bases" | S2 | — | `Services.SuggestInputs(service_id) → { repeated string inputs, string reason }` | #41 (later) |

S1 → S2 → S4 is the critical path. S5 and S7 can run in parallel with S1–S4. S8 waits for S5–S7. S10 needs S4. S13 is independent after S2.

---

## 6. Example: affiliate-forms in the recommended model

**Project** `affiliate-forms` in workspace `affiliate-app`, `definition_source: compose`, repo GitLab over ssh with a deploy key.

| Environment | `git_ref` default | `compose_files` |
|---|---|---|
| dev | `main` | `docker-compose.services.yaml` |
| prod | `main` (deploys via rule 2: tags `v*`) | `docker-compose.prod.yaml` |

**Panel-native services** in each environment (imported once from `docker-compose.yaml` with `marik compose import`, then managed in the panel): `postgres` (stateful, volume `/var/lib/postgresql`, `POSTGRES_PASSWORD` secret), `dragonfly` (stateful, command, `memlock=-1:-1`).

**Additions to the compose file** (ignored by Docker and Coolify, because `x-` fields are allowed inside services):

```yaml
  af-api:
    <<: [*common, *public]
    build: { context: ., dockerfile: deploy/node.Dockerfile, args: { SERVICE: api, PORT: "26030" } }
    x-maurice:
      inputs: [services/api/**, packages/database/**, deploy/node.Dockerfile, deploy/start.sh,
               package.json, pnpm-workspace.yaml, pnpm-lock.yaml]
  af-prices:
    x-maurice:
      inputs: [services/prices/**, deploy/node.Dockerfile, deploy/start.sh,
               package.json, pnpm-workspace.yaml, pnpm-lock.yaml]
  af-app:
    x-maurice:
      inputs: [app/**, deploy/web.Dockerfile, deploy/Caddyfile,
               package.json, pnpm-workspace.yaml, pnpm-lock.yaml]
```

**Variables (dev)**: `DATABASE_URL = {{postgres.url}}`, `DRAGONFLY_URL = {{dragonfly.url}}`, `API_HOST = api.dev.example.com`, `APP_HOST`, `ADMIN_HOST`, `BOT_HOST`, `TELEGRAM_BOT_USERNAME`, `NODE_ENV`-style overrides only where compose literals must differ per environment. (Compose literals like `NODE_ENV: production` are compose-owned; a dev override needs the literal turned into `${NODE_ENV:-production}` in the file. That's one open question below.)
**Secrets (dev)**: `JWT_SECRET`, `ADMIN_JWT_SECRET`, `INTERNAL_API_SECRET`, `TELEGRAM_BOT_TOKEN`, `TELEGRAM_WEBHOOK_SECRET`.
**Routes (dev, Maurice-owned)**: `af-api:26030` → `api.dev.example.com`; `af-bot:26070` → `bot.dev.example.com`.

**Translation of `af-api`** (excerpt):

| Compose | Maurice |
|---|---|
| `build` + args + `x-maurice.inputs` | `Build { dockerfile: deploy/node.Dockerfile, context: ".", args: {SERVICE: api, PORT: "26030"}, inputs: [...] }` |
| `expose: ["26030"]` | `ports: [{ container_port: 26030 }]` |
| `healthcheck` (CMD-SHELL, 15s/4s/90s/5) | `health_cmd: "wget -qO- http://127.0.0.1:26030/health >/dev/null \|\| exit 1"`, interval 15s, timeout 4s, start 90s, retries 5 |
| `DATABASE_URL: ${DATABASE_URL:?…}` | `Ref("{{postgres.url}}")` → podman secret `ref-dev-postgres-url` |
| `API_PUBLIC_URL: https://${API_HOST:?…}` | `Literal("https://api.dev.example.com")` |
| `JWT_SECRET: ${JWT_SECRET:?…}` | `Secret("dev-JWT_SECRET")` |
| `MAIL_FROM: ${MAIL_FROM:-no-reply@example.com}` | `Literal("no-reply@example.com")` |
| `networks: [default, infra]`, `labels`, `logging`, `restart` | info findings, nothing rendered |

`af-bot`: `depends_on: af-api (healthy)` → `service_deps` row; unit gets `Wants=/After=dev-af-api.service`.

**A push of `a732268` to `main`** (rule 1) produces:

```text
plan 01a2… affiliate-app/dev · sync · affiliate-forms main 994d74a → a732268 · trigger #1 · delivery 7c1e…
  af-api     build in-3f2a91c07d55e6b4 (inputs changed: 38 files)   → blue-green, wait healthy
  af-bot     unchanged since 4666d22
  af-prices  unchanged since 4666d22
  af-app     build in-91d0e2a47c3b8f15 (inputs changed: 29 files)   → blue-green
  postgres, dragonfly   not in compose: untouched
findings: info compose.network_collapsed (infra) · info compose.labels_ignored ×4
auto-applied (dev, rule 1)
```

---

## 7. Open questions for the owner (each with the default used if he says "ok")

1. **Your own trigger idea**: which of §4.5 is it: git push to Maurice, CI calling Maurice after tests, polling, or something else? *Default: build the webhook receiver (S10) only. Your idea becomes another producer of the same `DeployRequest`.*
2. **Compose as source of truth**: link the compose file and re-read it on every deploy (B), or only import it once (A)? *Default: B, delivered as A first.*
3. **Databases**: keep Postgres/Dragonfly as panel-managed services outside the linked compose, as your prod files already do? *Default: yes. If a linked compose does contain a stateful service, its changes always go into a separate plan that needs a human.*
4. **"Full redeploy"**: recreate every container but rebuild only what changed, with "Rebuild" as a separate checkbox? Or always rebuild everything? *Default: recreate all, rebuild only changed. "Rebuild" forces `--no-cache`.*
5. **Where input globs live**: in the compose file (`x-maurice.inputs`, versioned with the code) or in the panel? *Default: compose for linked projects, panel field otherwise. No globs = whole build context (safe, slow).*
6. **Lockfiles**: count the whole `pnpm-lock.yaml` as an input of every Node service in v1 (a dependency bump rebuilds everything)? *Default: yes. Lockfile slicing comes in v2.*
7. **Base image updates**: rebuild only through a manual "refresh bases" action, not on every deploy? *Default: yes, digests recorded per deployment. Weekly schedule later.*
8. **`SOURCE_COMMIT`**: set it to the last commit that touched the service's inputs (stable) rather than the pushed commit? *Default: yes. `MAURICE_GIT_SHA` exists for the other meaning, with a warning.*
9. **Host ports in compose** (`127.0.0.1:26010:5432`, `23010:5432`): ignore them and expose through routes or block publishes set in the panel? *Default: yes, as a warning finding.*
10. **Per-environment literals** (`NODE_ENV: production` in compose, `development` in dev): change such literals in the compose to `${NODE_ENV:-production}`, or allow a panel override of a compose-owned env key? *Default: change the compose file. Panel overrides of compose-owned fields are refused, so the file stays the truth.*
11. **Repo files bind-mounted** (`./Caddyfile`, `garage.toml`): refuse in v1 and bake them into images? *Default: refuse with a finding. "Repo files" mounts come later.*
12. **Several networks / `internal: true`** (oil-voyage): flatten into the environment network with a warning until #39? *Default: yes.*
13. **Service names**: keep compose names (`af-api`) as Maurice names, since inter-service URLs use them? *Default: yes. `x-maurice.aliases` later if you want short names too.*
14. **Webhook endpoint scope**: one per project, or one per workspace? *Default: per project.*
15. **Superseding**: a newer push to the same environment discards a queued deploy that has not started? *Default: yes. A running deploy always finishes.*
16. **Prod flow**: tags `v*` → a prod plan that waits for you, or prod only through promotion of the dev digest (#37)? *Default: tag rule creates the plan. Once #37 lands, the plan reuses the dev image whenever the input hash matches.*

---

## 8. Conflicts with the current code found during the spike

1. **The ref is resolved at apply time**: plans store `git_ref` (a branch) and `build_image` clones it at apply. A plan can't say "unchanged", and the commit can move between plan and apply. S1 resolves and pins the sha at plan time.
2. **Fresh shallow clone per service per deploy** (`rm -rf` + `clone --depth 1 --branch`): one network clone per service, no history for diffs, and `--branch` cannot take a commit sha. S1 replaces it with one partial mirror per project + `git archive`.
3. **Image tag = commit sha, image name includes the environment** (`localhost/<ws>/<env>/<svc>:<sha12>`): identical inputs are rebuilt on every commit and in every environment, and promotion (#37) would rebuild. S2 changes it to `localhost/<ws>/<project>/<svc>:in-<hash>`.
4. **One `git_ref` per project, shared by every environment** (`projects.git_ref`): dev-on-`main`/prod-on-tags is impossible. S4 adds `project_environments.git_ref`; trigger rules pick commits.
5. **`AutoUpdate=registry` on every prod unit, built images included**: Quadlet requires a fully qualified reference and pulls from it. For `localhost/…` there is nothing to pull today, and once zot exists (#25) a moving tag would be updated behind Maurice's plans and input hashes. Built (and digest-pinned) services should not carry it (S13).
6. **Refs are whole-value only, and `host` is the in-network name**: compose values like `https://${API_HOST}/api/v1` and the `{{app.host}}`-means-public-domain assumption in oil-rig-pump's README don't fit. S5 adds templates; a `{{svc.domain}}` / `{{svc.public_url}}` field (first public domain of a route) is a small follow-up worth adding with it.
7. **Volumes are not in the API**: a stateful service gets exactly one `data` volume by convention; compose services with two named volumes (garage) or none can't be expressed. S7.
8. **Build args are plain `map<string,string>`**: no variables, no refs, no secret check. Every per-environment front-end build arg has to be typed per environment today. S5 + the build-arg rule in §2.3.
9. **No dependency model, and `Requires=` would be wrong**: there is no `depends_on` today, and the obvious Quadlet mapping (`Requires=`) would make a sync of one service restart its dependents. S6 uses `Wants=` + `After=` and ordering in the plan.
10. **`deployments.image_digest` is `not null`** but builds produce tags, not digests, until #25. The column's contents should be checked when S2 adds `image_ref`.
11. **ADR-010's `<service>@.container` template instances** are not what the renderer emits today (one `<env>-<svc>.container` with a versioned `ContainerName=`). The `After=` targets in §2.6 assume today's stem. If template instances arrive, dependencies must name the stable stem or be enforced by the panel only.
