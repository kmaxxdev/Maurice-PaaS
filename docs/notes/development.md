# Development

User-facing behaviour is documented in the guides ([index](../README.md)); this note is about
working on the code.

## Layout

```
crates/maurice           the binary: CLI tiers, `serve`, `render`, `host …` (main.rs, ctl.rs, backup_cmd.rs, resolve.rs)
crates/maurice-core      domain model, validator, references, build inputs, backups (pure, no I/O)
crates/maurice-quadlet   model → Quadlet unit text, edge configs, backup timers
crates/maurice-agent     the privileged surface: HostAgent (root, via systemd-run -M) and DryRunAgent
crates/maurice-api       ConnectRPC services (generated from proto/ at build time), plans, deploys, edge, backups
crates/maurice-db        PostgreSQL store and embedded migrations
proto/maurice/v1         the API schema (source of truth for Rust and TypeScript)
packages/ui              @maurice/ui, the component kit (tokens.css + components)
packages/web             @maurice/web, the Solid SPA
scripts/dev-vm.sh        libvirt VM for testing the agent against real users (see dev-vm.md)
scripts/vm-run.sh        build, copy into the VM and run `maurice …` there as root
scripts/cli-reference.sh regenerate docs/cli-reference.md from --help
```

## Toolchain

Rust stable (see `rust-toolchain.toml`), `buf` and `protoc` (mise: `mise use -g buf protoc`),
Node LTS with pnpm.

```
cargo build --workspace            # also compiles proto/ into maurice-api
cargo test --workspace
cargo clippy --workspace
pnpm install
pnpm proto                         # regenerate packages/web/src/gen from proto/ (local protoc-gen-es)
pnpm typecheck
scripts/cli-reference.sh           # after changing CLI help texts
```

## Web UI

`pnpm build` writes `packages/web/dist`, which the binary embeds. In debug builds rust-embed
reads the folder at runtime, so `pnpm build` and a panel restart are enough; release builds
compile the files in. Routes: `/login`, `/settings`, `/`, `/ws/:id`, `/ws/:wsId/svc/:id`;
Connect RPCs live under `/maurice.v1.*`. `pnpm dev` serves the SPA on 5173 and proxies RPCs to
7700. Reach the VM panel with `ssh -L 7700:127.0.0.1:7700 dev@<vm>`.

## Running the panel locally

The panel needs PostgreSQL and a master key. Without root, use the dry-run agent, which
records host operations instead of performing them, simulates a repository tree for build
deploys and reports started units as running:

```
docker run -d --name maurice-pg -e POSTGRES_PASSWORD=dev -e POSTGRES_USER=maurice -e POSTGRES_DB=maurice -p 127.0.0.1:5432:5432 docker.io/library/postgres:16
export MAURICE_MASTER_KEY=$(openssl rand -hex 32)
cargo run -- serve --dry-run --database-url postgres://maurice:dev@127.0.0.1:5432/maurice
cargo run -- render examples/shop.json    # print the units a workspace definition would produce
```

Every RPC needs a signed-in user, and the first user is created only by `host prepare`, which
needs root on a real host. Against a local database there is no command to create one yet;
use the dev VM for anything past `render` (see `dev-vm.md`).

Client commands talk to `--server` (default `http://127.0.0.1:7700`). For the tiers locally:
`ln -s maurice target/debug/marik`.

## Migrations

`crates/maurice-db/migrations/NNNN_*.sql`, embedded with `sqlx::migrate!` and run when the
panel connects; `build.rs` makes cargo notice new files. From `0002` on migrations are
additive and never edited after they reached a host. Numbers are taken in merge order; two
branches that both add one renumber on merge.

## Conventions worth knowing

- Units are deterministic text: the same model renders the same bytes. Env vars and ports are
  rendered in a canonical order; deploys compare rendered units with the installed files to
  decide "up to date". Keep new rendering deterministic and covered by a test.
- Defaults (health checks, data directories) are computed at render time from the stored
  definition; the service row stores only what the operator set.
- Secret values never appear in units, plans, logs, the audit log or API responses. Values
  composed from secrets (`ref-*` credential references) become podman secrets at apply time.
- The agent runs fixed programs with argument lists, never a shell, and validates unit,
  secret and volume names it is given.
- Every state change goes through a plan or is an audited, reversible action.

## Dev VM

`scripts/vm-run.sh host prepare`, then start the panel as a transient unit and use the same
commands over SSH; details and the history of what was verified there are in `dev-vm.md`.
