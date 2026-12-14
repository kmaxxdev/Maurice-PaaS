-- A service made by restoring a backup into a scratch copy (ADR-013) remembers the
-- backup it came from. Such a service is disposable: deleting it removes its volumes
-- too. Plain uuid, no foreign key: the backup row may be forgotten before the copy.
alter table services add column restored_from uuid;
