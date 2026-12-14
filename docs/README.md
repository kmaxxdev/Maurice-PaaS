# Maurice documentation

Guides for running Maurice, versioned with the code. The [README](../README.md) at the
repository root is the short introduction and quick start.

## Guides

| Page | What it covers |
|---|---|
| [Concepts](concepts.md) | host, workspace, environment, project, service; plans and apply; port blocks; the edge |
| [Installation](installation.md) | requirements, building, `host prepare`, `maurice.env`, first login |
| [Install from a release](install-from-release.md) | prebuilt binaries, `install.sh`, upgrades |
| [Releasing](releasing.md) | versioning rule, changelog, tags, the release workflow |
| [Services](services.md) | image and build sources, ports, env, secrets, references, health, command, ulimits |
| [Deploys](deploys.md) | deploy plans, change detection, build inputs, no-op deploys, rebuild, settle rules |
| [Edge](edge.md) | routes, domains, TLS modes, internal routes |
| [Backups](backups.md) | PostgreSQL backups to S3, verify, restore, schedules |
| [Auth](auth.md) | users and roles, sessions and tokens, CLI tiers, audit log |
| [Operations](operations.md) | upgrades, the panel database, disk and images, troubleshooting |
| [CLI reference](cli-reference.md) | every command, generated from `--help` |

## For contributors

- [`notes/development.md`](notes/development.md): layout, toolchain, running locally, conventions.
- [`notes/dev-vm.md`](notes/dev-vm.md): the libvirt VM used to test against real users, and what was verified there.
- [`decisions/`](decisions/): architecture decision records, one file per decision. They are
  history: where the code moved on, the record says so in its status line.
- [`notes/design-compose-triggers-change-detection.md`](notes/design-compose-triggers-change-detection.md):
  design note for compose projects, change detection and deploy triggers, with the slices S1–S14.
- Other notes: [design references](notes/design-references.md) for the panel UI, the
  [migration backlog](notes/backlog-move-projects-to-maurice.md).
- Tasks live on the [project board](https://github.com/users/kmaxxdev/projects/1); the
  long-range plan is in the [wiki](https://github.com/kmaxxdev/Maurice-PaaS/wiki).

This folder also opens as an [Obsidian](https://obsidian.md) vault; keep file names in
kebab-case so links work on GitHub too.
