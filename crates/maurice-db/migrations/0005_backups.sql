-- Backups (ADR-013). A target is an S3-compatible bucket of one workspace; its
-- credentials are sealed with the master key like every other secret.
create table backup_targets (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces(id) on delete cascade,
    name            text not null check (name ~ '^[a-z0-9][a-z0-9-]{0,30}$'),
    -- Only S3 today; another storage kind gets a new value here.
    kind            text not null default 's3' check (kind in ('s3')),
    endpoint        text not null,
    bucket          text not null,
    prefix          text not null default '',
    region          text not null default '',
    access_key_enc  bytea not null,
    secret_key_enc  bytea not null,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now(),
    unique (workspace_id, name)
);

-- Schedule and retention of one service. The timer units on disk follow this row.
create table backup_policies (
    service_id       uuid primary key references services(id) on delete cascade,
    target_id        uuid not null references backup_targets(id) on delete restrict,
    -- systemd OnCalendar= expression.
    on_calendar      text not null,
    keep_last        integer not null default 7 check (keep_last >= 0),
    keep_daily_days  integer not null default 0 check (keep_daily_days >= 0),
    -- Restore every scheduled backup into a scratch container before retention runs.
    verify           boolean not null default true,
    updated_at       timestamptz not null default now()
);

-- One backup: the dump object, its manifest and what is known about both. Rows of
-- a deleted service keep its names; the objects stay in the bucket.
create table backups (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces(id) on delete cascade,
    service_id      uuid references services(id) on delete set null,
    service_name    text not null,
    environment     text not null,
    target_id       uuid references backup_targets(id) on delete set null,
    -- What was backed up and how; the manifest's shape follows the kind. Further
    -- kinds (a Redis snapshot, a volume tarball) add a value here, not columns.
    kind            text not null check (kind in ('postgres')),
    trigger         text not null check (trigger in ('manual', 'schedule', 'safety')),
    status          text not null check (status in ('running', 'succeeded', 'failed')),
    object_key      text not null,
    manifest_key    text not null,
    size_bytes      bigint,
    sha256          text,
    manifest        jsonb,
    error           text,
    verify_status   text not null default 'none' check (verify_status in ('none', 'running', 'passed', 'failed')),
    verify_detail   jsonb,
    verified_at     timestamptz,
    created_by      text not null,
    started_at      timestamptz not null default now(),
    finished_at     timestamptz,
    -- Set when retention (or an operator) removed the objects from the bucket.
    deleted_at      timestamptz
);
create index backups_by_service on backups (service_id, started_at desc);

-- Every operation on a backup and how it ended: the run itself, verifications,
-- restores, deletions.
create table backup_jobs (
    id          uuid primary key,
    backup_id   uuid not null references backups(id) on delete cascade,
    op          text not null check (op in ('backup', 'verify', 'restore_scratch', 'restore_in_place', 'delete')),
    status      text not null check (status in ('running', 'succeeded', 'failed')),
    detail      jsonb not null default '{}'::jsonb,
    error       text,
    created_by  text not null,
    started_at  timestamptz not null default now(),
    finished_at timestamptz
);
create index backup_jobs_by_backup on backup_jobs (backup_id, started_at desc);
