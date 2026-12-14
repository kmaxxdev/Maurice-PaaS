# Operations

## Upgrading the panel

There is no packaged upgrade yet. On the host:

```
sudo install -m 0755 maurice /usr/local/bin/maurice     # the new build
sudo maurice host prepare                              # idempotent; adds host settings new versions need
sudo systemctl restart maurice
```

Database migrations run when the panel connects. Running services are not touched by a panel
restart: they are systemd units of the workspace users. Units written by an older version stay
as they are until the next apply or deploy of that service, which re-renders them; the plan
shows the diff.

Migrations from `0002` on are additive. `0001` was last edited in place on 2026-11-03, so a
panel database created before that (the October Alpha) cannot be upgraded; recreate it
(`podman volume rm maurice-postgres-data` with the panel and its database stopped) and the
workspaces.

## Panel database

The panel's own PostgreSQL runs as `maurice-postgres.service` (volume
`maurice-postgres-data`). There is no scheduled backup of it yet. A manual dump:

```
sudo podman exec maurice-postgres pg_dump -U maurice -Fc maurice > maurice-$(date +%F).dump
```

Keep `/etc/maurice/maurice.env` with it: without `MAURICE_MASTER_KEY` the secrets in the dump
cannot be decrypted. Moving an installation to another server is planned (#38).

## Disk and images

- **Journal**: capped by `host prepare` (4 GB, 10 % of the disk kept free, one month).
- **Built images**: after each successful deploy of a built service, images of that service no
  deployment keeps are untagged and dangling images pruned ([deploys](deploys.md#clean-up-after-a-deploy)).
  `MAURICE_IMAGE_KEEP` (default 2) sets how many previous images stay for redeploying old commits.
  The layer cache and base images are kept on purpose; to reclaim them, run
  `podman system prune` as the workspace user yourself.
- **Pulled images** of image services are not collected.
- **Podman secrets**: reference secrets (`ref-*`) nobody uses and backup credentials of deleted
  targets are removed automatically; `maurice secret delete` removes a panel secret.
- **Volumes**: never removed by a deploy. `service delete --purge-volumes` removes the units
  (data stays); deleting a restored scratch copy removes its volumes and data; deleting a
  workspace with `--purge` removes everything of the workspace.

To look at a workspace as its user:

```
sudo machinectl shell ws-shop@ /bin/bash      # or: sudo systemd-run -M ws-shop@ --user -t podman ps
systemctl --user list-units 'prod-*'
podman ps; podman images; podman system df
```

## Troubleshooting

Collected from problems met on the development VM.

| Symptom | Cause and fix |
|---|---|
| Stopping a container fails with `rootless netns: kill network process: permission denied`, the unit goes `failed` | Ubuntu 26.04's AppArmor profile for pasta. `host prepare` adds `signal (receive) peer=podman,` to `/etc/apparmor.d/local/usr.bin.pasta`; run it again. |
| A build fails on `FROM caddy:2-alpine` (short name) | The host has no unqualified-search registry. Run `host prepare` again; it writes `/etc/containers/registries.conf.d/50-maurice.conf`. |
| A container with `Ulimit=memlock=-1:-1` (Dragonfly) does not start, or `service exec` says `setrlimit RLIMIT_MEMLOCK: Operation not permitted` | The workspace user's manager lacks `LimitMEMLOCK=infinity`. Workspaces created before this was added have no `/etc/systemd/system/user@<uid>.service.d/50-maurice-limits.conf`; write it (`[Service]` / `LimitMEMLOCK=infinity`), `systemctl daemon-reload`, then restart `user@<uid>.service`, which restarts every container of that workspace. |
| PostgreSQL logs `FATAL: role "postgres" does not exist` every few seconds | A health check from an older version. Defaults are now computed at render time; re-apply the service (an upsert or deploy re-renders the unit). |
| A unit stays `activating` until its start timeout | The health check never passes. Check it with `marik service exec <svc> -- sh -c '<the check>'`. Health commands that start or end with a double quote are wrapped so Quadlet does not strip the quote. |
| A Dockerfile `HEALTHCHECK` is ignored | Images built by older versions were OCI images, which have no health check. Rebuild (`--rebuild`); builds now use `--format docker`. |
| A deploy fails with "stayed down" or "crash loop" | Without a health check the unit must stay active for 10 s; three automatic restarts fail it. `marik service logs <svc>` shows why. |
| A deploy plan says "up to date, nothing to do" | Units, image and health are unchanged. Use `marik service restart`, or `--rebuild` to build again. |
| Apply says "make a new plan" | The service changed state between plan and apply. Plan again. |
| A deploy plan has `build.input_matches_nothing` | An input glob matches no file at the commit. Fix the pattern; a typo would otherwise mean "never changes". |
| The disk fills with images | Versions before the image clean-up kept every build. Deploy each built service once, or remove old `localhost/<ws>/…` images by hand. |
| The route answers with an error right after a deploy that renamed a container | The edge reloads with the new container name on the next deploy or route change; see [edge](edge.md#things-to-know) and #56. |
| `systemd-run -M` fails with `Transport endpoint is not connected` | The user manager was not up yet after linger. The agent starts `user@<uid>.service` and waits; if you script against a workspace user by hand, do the same. |

Logs of the panel itself: `journalctl -u maurice`. Logs of the edges: `journalctl -u maurice-edge`
and `marik service logs` does not cover the workspace edge; use
`sudo systemd-run -M ws-<name>@ --user -t journalctl --user -u edge`.
