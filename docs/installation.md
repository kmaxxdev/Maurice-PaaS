# Installation and `host prepare`

## Requirements

| | |
|---|---|
| Host OS | Ubuntu 26.04 LTS (the only host Maurice has run on: Podman 5.7, crun 1.21, AppArmor). Fedora Server and Debian 13 are intended secondary targets and are untested. |
| Packages | `podman crun netavark aardvark-dns systemd-container uidmap passt git` (the dev VM also installs `slirp4netns apparmor-utils rsync`) |
| Access | root on the host; outbound network to registries, git hosts and your S3 endpoint |
| Ports | 80 and 443 free for the host edge; `127.0.0.1:5432` free for the panel database; `127.0.0.1:7700` for the panel |
| Build machine | Rust stable, Node LTS with pnpm, `buf` and `protoc` only if you change `proto/` |

There are no release binaries yet. Build on a machine with the same glibc as the host (for
example another Ubuntu 26.04 box) or on the host itself.

## Build and install

```
pnpm install && pnpm build                 # the web UI; release builds embed packages/web/dist
cargo build --release -p maurice
sudo install -m 0755 target/release/maurice /usr/local/bin/maurice
sudo ln -sf maurice /usr/local/bin/marik
sudo ln -sf maurice /usr/local/bin/maurice-odysseus-stella
```

The three names are the same binary; the name selects the safety tier
([CLI tiers](auth.md#cli-tiers)). A binary built without `pnpm build` still works from the CLI;
the web UI then answers with a hint to build it.

## `maurice host prepare`

Run it as root. It is idempotent: run it again after an upgrade to pick up new host settings.

```
sudo maurice host prepare
sudo systemctl enable --now maurice
```

What it does, in order:

| Step | Result |
|---|---|
| `/srv/ws` | base directory for workspace homes |
| AppArmor | on Ubuntu, lets pasta receive signals from podman (`/etc/apparmor.d/local/usr.bin.pasta`), otherwise stopping any rootless container fails with `rootless netns: kill network process: permission denied` |
| Panel PostgreSQL | system Quadlet unit `maurice-postgres.service` (`postgres:16`, volume `maurice-postgres-data`, `127.0.0.1:5432`), password in a root podman secret |
| `/etc/maurice/maurice.env` | mode 0600: `DATABASE_URL`, `MAURICE_PG_PASSWORD`, `MAURICE_MASTER_KEY`, `MAURICE_PORT_RANGE=20000-39999`, `MAURICE_INTERNAL_ADDR=10.200.0.1` |
| First administrator | login `admin` with a random password printed once (only when the panel has no users) |
| Internal address | `maurice-internal-net.service` puts `10.200.0.1/32` on a dummy interface `maurice0`; internal routes bind there |
| Host edge | `maurice-edge.service`: rootful Caddy on 80/443, config in `/etc/maurice/edge/host.json` |
| journald | `/etc/systemd/journald.conf.d/50-maurice.conf`: 4 GB cap, 10 % kept free, one month retention, rate limit per service |
| Short image names | `/etc/containers/registries.conf.d/50-maurice.conf`: `docker.io` as the only unqualified-search registry, `short-name-mode = "permissive"` |
| Panel unit | `/etc/systemd/system/maurice.service` running `maurice serve` with the env file |

**Keep a copy of `/etc/maurice/maurice.env`.** Losing `MAURICE_MASTER_KEY` makes every stored
secret value unreadable.

### Settings in `maurice.env`

`maurice serve` reads these from its environment or from `/etc/maurice/maurice.env`:

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | written by `host prepare` | panel database |
| `MAURICE_MASTER_KEY` | written by `host prepare` | seals secrets and backup credentials |
| `MAURICE_LISTEN` | `127.0.0.1:7700` | panel address; keep it on loopback |
| `MAURICE_PORT_RANGE` | `20000-39999` | host ports workspace blocks are carved from |
| `MAURICE_INTERNAL_ADDR` | `10.200.0.1` | address internal routes bind to |
| `MAURICE_ACME_EMAIL` | none | contact address for ACME certificates on the host edge; read when the host edge config is first written and by the panel |
| `MAURICE_IMAGE_KEEP` | `2` | previous images of a built service kept after a deploy ([operations](operations.md#disk-and-images)) |
| `MAURICE_BIN` | the running binary | path the backup timers call (`maurice backup fire`) |

## First login

```
marik login -u admin            # asks for the password (or reads MAURICE_PASSWORD)
marik whoami
```

`login` stores a token in `~/.config/maurice/token` (or `$XDG_CONFIG_HOME/maurice/token`);
`MAURICE_TOKEN` overrides it. Create other users in the web UI (Settings → Users). There is no
"change my password" screen or command yet: `host prepare` asks you to change the printed
password, but the only ways today are the `Auth.UpdateUser` API call (administrators) or
`sudo maurice host password-reset <login>`, which prints a new random password and ends that
user's sessions.

## Reaching the web UI

The panel listens on loopback only. Use an SSH tunnel:

```
ssh -L 7700:127.0.0.1:7700 you@host      # then open http://127.0.0.1:7700/
```

Putting the panel itself behind the host edge with a domain is not built yet.

## Checking a host

`sudo maurice host selftest` runs a full cycle on a throwaway workspace: creates a user, stores
a podman secret, writes rendered units, starts PostgreSQL and waits for healthy, restarts and
stops it, then deletes the user with purge and checks that no user, home or subuid entry is
left. `--keep` leaves everything for inspection.
