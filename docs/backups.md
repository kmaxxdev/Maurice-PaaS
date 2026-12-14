# Backups and restore

Maurice backs up **stateful PostgreSQL services** to any S3-compatible bucket (AWS S3,
Cloudflare R2, Garage, MinIO), checks each backup by restoring it, restores into a scratch
copy or in place, and runs schedules with retention. The design is ADR-013.

Status: implemented and exercised on the dev VM. Not yet run against AWS S3 or Cloudflare R2,
and the Backups section of the web UI has not been tried end to end. Other engines
(Dragonfly/Redis, volumes, ClickHouse) and a host-level target are not built.

## Targets

A target is a bucket (and optional prefix) a workspace backs up to. Credentials come from
`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` or from two lines on stdin, never from flags.

```
export AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=…
marik backup target set shop main --endpoint https://s3.eu-central-1.amazonaws.com \
  --bucket my-backups --prefix maurice [--region eu-central-1]
marik backup target set shop r2 --endpoint https://<account>.r2.cloudflarestorage.com \
  --bucket my-backups --region auto
marik backup target list shop
marik backup target delete shop main          # administrators; refused while a schedule uses it
```

`target set` first lists the bucket (or prefix) with the given credentials, from the
workspace's environment networks, and saves nothing when the bucket does not exist, the
credentials are refused or the endpoint is unreachable. It never creates a bucket.
`--no-check` skips the check. Targets need an administrator with apply scope.

Credentials are sealed with the master key and pushed per operation as podman secrets
`mrk-backup-<target>-*` of the workspace user; deleting the target removes them.

## Running a backup

```
marik backup run shop/prod/postgres [--target main] [--no-wait]
marik backup list shop/prod/postgres [--all]
marik backup get <backup-id>                   # per-table row counts
```

How it works: a `psql` session in the service's container opens a repeatable-read snapshot;
`pg_dump --format=custom --snapshot=…` streams through the panel (which hashes and counts the
bytes) into `rclone rcat` in a helper container (`docker.io/rclone/rclone`, pinned) on the
environment network. Nothing is written to the host's disk. While the dump streams, the same
session counts the rows of every table inside the snapshot, so the counts describe exactly the
dumped state. A manifest (`<key>.manifest.json`) with the image, server version, size, SHA-256
and counts is written next to the dump:

```
<prefix>/<workspace>/<env>/<service>/<UTC stamp>-<id8>.dump
<prefix>/<workspace>/<env>/<service>/<UTC stamp>-<id8>.dump.manifest.json
```

Only the service's own database (`POSTGRES_DB`) is dumped; roles and other databases of the
cluster are not.

## Verifying

```
marik backup verify <backup-id> [--no-wait]
```

Starts a scratch container of the manifest's image as the workspace user (no network),
restores the dump with `pg_restore --single-transaction --exit-on-error`, runs the same count
query and compares. It passes only if the restore succeeds, size and checksum match the
manifest, the manifest matches what the panel recorded, and every table's count matches. The
scratch container is removed whatever happens.

## Restoring

Restores are plans.

```
marik backup restore <backup-id> --into-scratch [--name pg-check]
marik plan apply <plan-id>
maurice service delete shop/prod/postgres-r1a2b3c4d && maurice plan apply <id> --confirm
```

**Into a scratch service** creates a new service next to the original (same image, env and
credentials, a new volume, no published ports, default name `<service>-r<id8>`), deploys it and
restores the dump into it. Deleting the copy removes its volumes and data.

```
maurice backup restore <backup-id> --in-place [--skip-safety-backup]
maurice plan apply <plan-id> --confirm
```

**In place** is destructive and needs the same authorization as any apply in that environment
(prod and staging: an administrator behind a human credential). Steps: a safety backup (the
restore stops if it fails); `pg_restore` into a side database `<db>__restore_<id8>` while the
service keeps running; services that reference this one are stopped; connections to the live
database are terminated; the live database is renamed aside and the restored one takes its
name; dependents start again. With a safety backup the old database is dropped; with
`--skip-safety-backup` it is kept as `<db>__pre_<id8>`. A failure before the swap leaves the
live database untouched.

Database-level settings (`ALTER DATABASE … SET`, grants on the database) are not carried by
the dump and are lost by an in-place restore.

## Schedules and retention

```
marik backup schedule shop/prod/postgres --every daily@03:30 --keep 7 [--keep-daily 30] [--target main] [--no-verify]
marik backup schedule shop/prod/postgres          # show
marik backup schedule shop/prod/postgres --off    # remove the schedule; backups stay
```

`--every` takes `hourly`, `daily`, `weekly`, `daily@HH:MM`, `<N>m`, `<N>h` or a systemd
`OnCalendar` expression. A schedule is a pair of user units
`~/.config/systemd/user/maurice-backup-<env>-<service>.{timer,service}` of the workspace user
(`Persistent=true`, visible in `systemctl --user list-timers`). The service runs
`maurice backup fire <service-id>`, which asks the panel over `/run/maurice/backup.sock`; the
panel checks the caller's uid. Scheduled backups are verified unless `--no-verify`.

Retention runs only after a successful (and, unless `--no-verify`, verified) backup. It keeps
the newest `--keep` backups and the newest of each of the last `--keep-daily` days, never the
newest one, and leaves backups that failed verification for an operator.

## Deleting backups

```
marik backup delete <backup-id>          # dump and manifest from the bucket, then the row
marik backup delete <backup-id> --forget # remove the row even if the objects cannot be removed
```

Apply in the backup's environment is required. Deleting a workspace removes its backup rows
but leaves the objects in the bucket.

## Permissions

| Action | Needs |
|---|---|
| targets | administrator, apply scope |
| run, verify | apply scope in the workspace, any environment |
| schedule, delete | apply in the service's environment |
| restore plan / apply | plan / apply in the service's environment |

Every call is audited; timer runs as `timer:<unix user>`.

## Not built yet

Dragonfly/Redis snapshots, volume tarballs and other engines; a host-level default target;
point-in-time recovery; client-side encryption; `pg_dumpall --globals-only`; scratch restores
of services built from a Dockerfile; backups of the panel's own database (see
[operations](operations.md#panel-database)).
