-- Health check timing, command override and ulimits per service. All nullable or
-- defaulted so existing rows keep rendering the same units.
alter table services
    add column health_interval     text,
    add column health_timeout      text,
    add column health_retries      integer check (health_retries is null or health_retries > 0),
    add column health_start_period text,
    add column command             jsonb not null default '[]'::jsonb,
    add column ulimits             jsonb not null default '[]'::jsonb;
