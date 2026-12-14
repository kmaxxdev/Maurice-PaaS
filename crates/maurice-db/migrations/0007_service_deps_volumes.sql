-- Service model additions for compose stacks (issue #42, slices S6 and S7): jobs,
-- dependencies, named volumes and hardening. Existing rows need nothing: a stateful
-- service without volume rows keeps mounting its conventional `data` volume (same
-- Podman volume, same path), and an empty hardening object renders nothing.

-- A job runs to completion as a deploy step.
alter table services drop constraint services_kind_check;
alter table services add constraint services_kind_check
    check (kind in ('stateless', 'stateful', 'job'));

-- Runtime restrictions (read-only root, tmpfs, capabilities, init, stop grace period,
-- user), as the API sends them.
alter table services add column hardening jsonb not null default '{}'::jsonb;

-- `depends_on`: within one environment (checked by the panel). Deleting a dependency
-- drops the edge; the delete plan warns about its dependents first.
create table service_deps (
    service_id     uuid not null references services(id) on delete cascade,
    depends_on_id  uuid not null references services(id) on delete cascade,
    condition      text not null check (condition in ('started', 'healthy', 'completed')),
    position       integer not null default 0,
    primary key (service_id, depends_on_id),
    check (service_id <> depends_on_id)
);
create index service_deps_depends_on on service_deps (depends_on_id);

-- Named volumes of a service; the Podman volume is `<env>-<service>-<name>`. Removing a
-- row only unmounts the volume: the volume and its data stay until purged.
create table volumes (
    id          uuid primary key,
    service_id  uuid not null references services(id) on delete cascade,
    name        text not null check (name ~ '^[a-z0-9][a-z0-9_-]{0,39}$'),
    target      text not null check (target like '/%'),
    read_only   boolean not null default false,
    position    integer not null default 0,
    unique (service_id, name),
    unique (service_id, target)
);
