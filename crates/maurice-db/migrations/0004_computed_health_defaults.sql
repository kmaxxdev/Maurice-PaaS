-- Default health commands are computed when a unit is rendered; earlier versions
-- stored them in the row, so improved defaults never reached existing services.
-- Clear the values those versions wrote (an operator who typed one of them gets the
-- current default, which does the same job).
update services
set health_cmd = null
where health_cmd in (
    'pg_isready -U postgres',
    'pg_isready -U $POSTGRES_USER',
    'pg_isready -U $POSTGRES_USER -d $POSTGRES_DB',
    'pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}"',
    'redis-cli ping'
);
