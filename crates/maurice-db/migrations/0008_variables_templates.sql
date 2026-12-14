-- Variables and template env values (compose design note §2.3, issue #42). Additive:
-- existing env rows keep their kinds and render the same units.

-- Plain, non-secret named values. environment_id null = workspace-wide; an
-- environment's own variable overrides the workspace one of the same name.
create table variables (
    id             uuid primary key,
    workspace_id   uuid not null references workspaces(id) on delete cascade,
    environment_id uuid references environments(id) on delete cascade,
    name           text not null check (name ~ '^[A-Za-z_][A-Za-z0-9_]*$'),
    value          text not null,
    created_at     timestamptz not null default now(),
    updated_at     timestamptz not null default now(),
    unique nulls not distinct (workspace_id, environment_id, name)
);

-- An env value may be a template: text with ${NAME} and {{service.field}}.
alter table env_vars drop constraint env_vars_value_kind_check;
alter table env_vars add constraint env_vars_value_kind_check
    check (value_kind in ('literal', 'ref', 'secret', 'template'));
