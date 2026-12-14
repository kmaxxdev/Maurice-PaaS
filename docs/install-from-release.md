# Install from a release

Maurice ships as one static Linux binary, `maurice`, plus the `marik` symlink (the same binary
in the safe tier, which refuses destructive plans). It runs on the host itself, not in a
container: it creates system users, writes systemd units and drives rootless Podman.

Releases: https://github.com/kmaxxdev/Maurice-PaaS/releases. Every `0.x` release is a
pre-release; expect changes between versions.

## Requirements

- Linux on x86_64 or aarch64 with systemd. Checked on **Ubuntu 26.04 LTS** (the primary host);
  other distributions with Podman 5 should work but are not checked yet.
- **Podman 5** with crun, netavark, aardvark-dns, passt (pasta) and uidmap; `systemd-container`
  (for `systemd-run --machine`); `git` for services built from a repository.
- Ports 80 and 443 free: `host prepare` puts the host edge (Caddy) there.
- Root (sudo) for installing and preparing the host.

On Ubuntu 26.04:

```
sudo apt update
sudo apt install -y podman crun netavark aardvark-dns passt uidmap systemd-container git
```

Install Podman **before** `maurice host prepare`; without it, prepare stops early.

## Install

```
VERSION=0.3.0
curl -fsSLO https://github.com/kmaxxdev/Maurice-PaaS/releases/download/v$VERSION/install.sh
sudo sh install.sh --version $VERSION
```

`install.sh` detects the architecture, downloads `maurice-<version>-linux-<arch>.tar.gz` and
`SHA256SUMS` from the release, checks the archive's SHA-256, checks that the binary runs and
reports the expected version, and installs `maurice` and `marik` into `/usr/local/bin`. It
never prepares the host or starts anything. Options:

| Option | Meaning |
|---|---|
| `--version X.Y.Z` | Release to install. Default: the highest published release (pre-releases included). |
| `--prefix DIR` | Install into `DIR/bin` instead of `/usr/local/bin`. |
| `--tarball FILE` | Offline: install a downloaded archive; checked against `SHA256SUMS` next to it or `--sums FILE`. |
| `--no-verify` | Offline only: skip the checksum (not recommended). |

By hand, without the installer:

```
curl -fsSLO https://github.com/kmaxxdev/Maurice-PaaS/releases/download/v$VERSION/maurice-$VERSION-linux-x86_64.tar.gz
curl -fsSLO https://github.com/kmaxxdev/Maurice-PaaS/releases/download/v$VERSION/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf maurice-$VERSION-linux-x86_64.tar.gz
sudo install -m 0755 maurice-$VERSION-linux-x86_64/maurice /usr/local/bin/maurice
sudo ln -sf maurice /usr/local/bin/marik
```

## Prepare the host and start the panel

```
sudo maurice host prepare
sudo systemctl enable --now maurice
```

`host prepare` is idempotent and safe to re-run. It:

- installs the panel's PostgreSQL as a system Quadlet unit (`maurice-postgres.service`, on
  `127.0.0.1:5432`) and writes `/etc/maurice/maurice.env` (database URL, secrets master key,
  port range; root-only);
- creates the first user `admin` and **prints its password once**. Copy it then; if it is
  lost, `sudo maurice host password-reset admin` prints a new one;
- installs the host edge (`maurice-edge.service`, rootful Caddy on 80/443) and the internal
  address `10.200.0.1` on `maurice0`;
- on Ubuntu, lets the pasta AppArmor profile accept signals from Podman (otherwise stopping
  rootless containers fails); sets journald limits; makes short image names resolve to
  Docker Hub;
- writes `/etc/systemd/system/maurice.service` pointing at the binary it was run from. It does
  not start it: that is the `systemctl enable --now maurice` above.

The panel listens on `127.0.0.1:7700` only. Sign in from the host:

```
marik login -u admin          # asks for the password; stores a token in ~/.config/maurice/token
marik whoami
```

Open the web UI from your own machine through SSH:

```
ssh -L 7700:127.0.0.1:7700 <user>@<server>
# then open http://127.0.0.1:7700/ and sign in as admin
```

## First steps

```
marik workspace create demo                         # prints a plan
marik plan apply <plan-id>                          # creates user ws-demo, networks demo-dev and demo-prod
cat > web.json <<'EOF'
{"name":"web","kind":"SERVICE_KIND_STATELESS","imageRef":"docker.io/library/nginx:1.27-alpine","ports":[{"containerPort":80}]}
EOF
marik service upsert demo -f web.json --env dev     # plan, then: marik plan apply <plan-id>
marik service deploy demo/dev/web                   # plan, then: marik plan apply <plan-id>
marik route expose demo/dev/web --port 80 --domain web.example.com   # then: marik plan apply <plan-id>
```

With the default `--tls auto` and DNS for `web.example.com` pointing at the server, the host
edge (Caddy) obtains a certificate from a public CA. To try a route without DNS or TLS, expose it with `--tls off` and call
`curl -H 'Host: web.example.com' http://127.0.0.1/`. A service built from a Dockerfile needs a
project with a repository first: `marik project set demo default --repo <url> --ref main`.

## Upgrade

Run the installer again with the new version, then restart the panel:

```
sudo sh install.sh --version <new version>
sudo systemctl restart maurice
sudo maurice host prepare        # recommended: picks up host settings a release adds
```

The installer keeps the previous binary as `/usr/local/bin/maurice.prev` and replaces the
file by renaming over it, so the running panel keeps working until the restart. Database
migrations run when the panel starts. Running workspaces and their containers are not
restarted by a panel restart. Read the release notes (`CHANGELOG.md`) before upgrading.

Going back: `sudo mv /usr/local/bin/maurice.prev /usr/local/bin/maurice && sudo systemctl
restart maurice`, but only while the older version understands the database schema (it does
not when the newer one added a migration).

If `maurice.service` runs a binary at another path than the one just installed (for example
an earlier manual install), the installer says so; run `sudo /usr/local/bin/maurice host
prepare` to point the unit at the new path.

## Troubleshooting

- `host prepare` ends with `Error: No such file or directory (os error 2)`: a command it needs
  is missing, usually `podman`. Install the packages above and run it again.
- `systemctl status maurice` / `journalctl -u maurice` show the panel's log.
- The other safety tier, `maurice-odysseus-stella` (forced, scripted recovery; ADR-007), is the
  same binary: `sudo ln -s maurice /usr/local/bin/maurice-odysseus-stella` if you need it.
