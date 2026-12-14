//! Backup targets, per-service policies, backups and the jobs run on them (ADR-013).

use crate::Store;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct BackupTargetRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub name: String,
    pub kind: String,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    /// Sealed with the master key; never serialized into a plan or a response.
    #[serde(skip)]
    pub access_key_enc: Vec<u8>,
    #[serde(skip)]
    pub secret_key_enc: Vec<u8>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct BackupPolicyRow {
    pub service_id: Uuid,
    pub target_id: Uuid,
    pub on_calendar: String,
    pub keep_last: i32,
    pub keep_daily_days: i32,
    pub verify: bool,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct BackupRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub service_id: Option<Uuid>,
    pub service_name: String,
    pub environment: String,
    pub target_id: Option<Uuid>,
    pub kind: String,
    pub trigger: String,
    pub status: String,
    pub object_key: String,
    pub manifest_key: String,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    pub manifest: Option<serde_json::Value>,
    pub error: Option<String>,
    pub verify_status: String,
    pub verify_detail: Option<serde_json::Value>,
    pub verified_at: Option<OffsetDateTime>,
    pub created_by: String,
    pub started_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
    pub deleted_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct BackupJobRow {
    pub id: Uuid,
    pub backup_id: Uuid,
    pub op: String,
    pub status: String,
    pub detail: serde_json::Value,
    pub error: Option<String>,
    pub created_by: String,
    pub started_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

/// What [`Store::delete_backup_target`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetDeletion {
    NotFound,
    /// Schedules (by service id) still use the target; nothing was deleted.
    InUse(Vec<Uuid>),
    /// Deleted; this many kept backups now have no target.
    Deleted {
        detached: u64,
    },
}

impl Store {
    // --- targets ---

    pub async fn list_backup_targets(
        &self,
        workspace_id: Uuid,
    ) -> anyhow::Result<Vec<BackupTargetRow>> {
        Ok(sqlx::query_as::<_, BackupTargetRow>(
            "select * from backup_targets where workspace_id = $1 order by name",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn get_backup_target(&self, id: Uuid) -> anyhow::Result<Option<BackupTargetRow>> {
        Ok(
            sqlx::query_as::<_, BackupTargetRow>("select * from backup_targets where id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Create a target or replace every field of the one with this name.
    pub async fn upsert_backup_target(
        &self,
        t: &BackupTargetRow,
    ) -> anyhow::Result<BackupTargetRow> {
        Ok(sqlx::query_as::<_, BackupTargetRow>(
            "insert into backup_targets (id, workspace_id, name, kind, endpoint, bucket, prefix, region, access_key_enc, secret_key_enc)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             on conflict (workspace_id, name) do update set
               kind = excluded.kind, endpoint = excluded.endpoint, bucket = excluded.bucket,
               prefix = excluded.prefix, region = excluded.region,
               access_key_enc = excluded.access_key_enc, secret_key_enc = excluded.secret_key_enc,
               updated_at = now()
             returning *",
        )
        .bind(t.id)
        .bind(t.workspace_id)
        .bind(&t.name)
        .bind(&t.kind)
        .bind(&t.endpoint)
        .bind(&t.bucket)
        .bind(&t.prefix)
        .bind(&t.region)
        .bind(&t.access_key_enc)
        .bind(&t.secret_key_enc)
        .fetch_one(&self.pool)
        .await?)
    }

    // --- policies ---

    pub async fn get_backup_policy(
        &self,
        service_id: Uuid,
    ) -> anyhow::Result<Option<BackupPolicyRow>> {
        Ok(sqlx::query_as::<_, BackupPolicyRow>(
            "select * from backup_policies where service_id = $1",
        )
        .bind(service_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn upsert_backup_policy(&self, p: &BackupPolicyRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into backup_policies (service_id, target_id, on_calendar, keep_last, keep_daily_days, verify)
             values ($1, $2, $3, $4, $5, $6)
             on conflict (service_id) do update set
               target_id = excluded.target_id, on_calendar = excluded.on_calendar,
               keep_last = excluded.keep_last, keep_daily_days = excluded.keep_daily_days,
               verify = excluded.verify, updated_at = now()",
        )
        .bind(p.service_id)
        .bind(p.target_id)
        .bind(&p.on_calendar)
        .bind(p.keep_last)
        .bind(p.keep_daily_days)
        .bind(p.verify)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_backup_policy(&self, service_id: Uuid) -> anyhow::Result<bool> {
        Ok(
            sqlx::query("delete from backup_policies where service_id = $1")
                .bind(service_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    /// Delete a target unless a schedule uses it (the policy's foreign key is
    /// `restrict`). Backups taken to it keep their rows with no target. Returns the
    /// policies that use it when it is still in use, else how many backups lost it.
    pub async fn delete_backup_target(&self, id: Uuid) -> anyhow::Result<TargetDeletion> {
        let mut tx = self.pool.begin().await?;
        let users: Vec<(Uuid,)> = sqlx::query_as(
            "select service_id from backup_policies where target_id = $1 for update",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if !users.is_empty() {
            return Ok(TargetDeletion::InUse(
                users.into_iter().map(|r| r.0).collect(),
            ));
        }
        let (detached,): (i64,) = sqlx::query_as(
            "select count(*) from backups where target_id = $1 and deleted_at is null and status = 'succeeded'",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let detached = detached as u64;
        let gone = sqlx::query("delete from backup_targets where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(if gone == 0 {
            TargetDeletion::NotFound
        } else {
            TargetDeletion::Deleted { detached }
        })
    }

    // --- backups ---

    pub async fn insert_backup(&self, b: &BackupRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into backups (id, workspace_id, service_id, service_name, environment, target_id, kind, trigger, status,
                                  object_key, manifest_key, created_by, started_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(b.id)
        .bind(b.workspace_id)
        .bind(b.service_id)
        .bind(&b.service_name)
        .bind(&b.environment)
        .bind(b.target_id)
        .bind(&b.kind)
        .bind(&b.trigger)
        .bind(&b.status)
        .bind(&b.object_key)
        .bind(&b.manifest_key)
        .bind(&b.created_by)
        .bind(b.started_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn finish_backup(
        &self,
        id: Uuid,
        status: &str,
        size_bytes: Option<i64>,
        sha256: Option<&str>,
        manifest: Option<&serde_json::Value>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "update backups set status = $2, size_bytes = $3, sha256 = $4, manifest = $5, error = $6, finished_at = now()
             where id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(size_bytes)
        .bind(sha256)
        .bind(manifest)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_backup_verify(
        &self,
        id: Uuid,
        status: &str,
        detail: Option<&serde_json::Value>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "update backups set verify_status = $2, verify_detail = coalesce($3, verify_detail),
                    verified_at = case when $2 in ('passed', 'failed') then now() else verified_at end
             where id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn mark_backup_deleted(&self, id: Uuid) -> anyhow::Result<()> {
        sqlx::query("update backups set deleted_at = now() where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Remove a backup's row and its jobs (the objects are the caller's business).
    pub async fn delete_backup(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(sqlx::query("delete from backups where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    pub async fn get_backup(&self, id: Uuid) -> anyhow::Result<Option<BackupRow>> {
        Ok(
            sqlx::query_as::<_, BackupRow>("select * from backups where id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Backups of a service, newest first; deleted ones only when asked for.
    pub async fn list_backups(
        &self,
        service_id: Uuid,
        include_deleted: bool,
        limit: i64,
    ) -> anyhow::Result<Vec<BackupRow>> {
        Ok(sqlx::query_as::<_, BackupRow>(
            "select * from backups where service_id = $1 and ($2 or deleted_at is null)
             order by started_at desc limit $3",
        )
        .bind(service_id)
        .bind(include_deleted)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Rows left `running` by a panel that stopped mid-operation.
    pub async fn fail_interrupted_backups(&self) -> anyhow::Result<u64> {
        let a = sqlx::query(
            "update backups set status = 'failed', error = 'interrupted: the panel stopped during the backup', finished_at = now()
             where status = 'running'",
        )
        .execute(&self.pool)
        .await?
        .rows_affected();
        sqlx::query("update backups set verify_status = 'failed', verified_at = now(), verify_detail = '{\"error\": \"interrupted: the panel stopped during the verification\"}'::jsonb where verify_status = 'running'")
            .execute(&self.pool)
            .await?;
        sqlx::query("update backup_jobs set status = 'failed', error = 'interrupted', finished_at = now() where status = 'running'")
            .execute(&self.pool)
            .await?;
        Ok(a)
    }

    // --- jobs ---

    pub async fn insert_backup_job(&self, j: &BackupJobRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into backup_jobs (id, backup_id, op, status, detail, error, created_by, started_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(j.id)
        .bind(j.backup_id)
        .bind(&j.op)
        .bind(&j.status)
        .bind(&j.detail)
        .bind(&j.error)
        .bind(&j.created_by)
        .bind(j.started_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn finish_backup_job(
        &self,
        id: Uuid,
        status: &str,
        detail: &serde_json::Value,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "update backup_jobs set status = $2, detail = $3, error = $4, finished_at = now() where id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(detail)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_backup_jobs(&self, backup_id: Uuid) -> anyhow::Result<Vec<BackupJobRow>> {
        Ok(sqlx::query_as::<_, BackupJobRow>(
            "select * from backup_jobs where backup_id = $1 order by started_at desc",
        )
        .bind(backup_id)
        .fetch_all(&self.pool)
        .await?)
    }

    // --- lookups for the timer trigger ---

    pub async fn get_workspace_by_uid(
        &self,
        uid: i32,
    ) -> anyhow::Result<Option<crate::WorkspaceRow>> {
        Ok(
            sqlx::query_as::<_, crate::WorkspaceRow>("select * from workspaces where uid = $1")
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?,
        )
    }
}
