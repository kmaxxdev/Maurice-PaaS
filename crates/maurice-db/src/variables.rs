//! Plain, non-secret variables for `${NAME}` in templates (issue #42).

use crate::Store;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct VariableRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    /// None = workspace-wide.
    pub environment_id: Option<Uuid>,
    pub name: String,
    pub value: String,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl Store {
    /// Every variable of a workspace, workspace-wide ones first.
    pub async fn list_variables(&self, workspace_id: Uuid) -> anyhow::Result<Vec<VariableRow>> {
        Ok(sqlx::query_as::<_, VariableRow>(
            "select * from variables where workspace_id = $1
             order by environment_id nulls first, name",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Create or replace a variable in one scope; returns the row.
    pub async fn set_variable(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
        value: &str,
    ) -> anyhow::Result<VariableRow> {
        Ok(sqlx::query_as::<_, VariableRow>(
            "insert into variables (id, workspace_id, environment_id, name, value)
             values ($1, $2, $3, $4, $5)
             on conflict (workspace_id, environment_id, name)
             do update set value = excluded.value, updated_at = now()
             returning *",
        )
        .bind(Uuid::now_v7())
        .bind(workspace_id)
        .bind(environment_id)
        .bind(name)
        .bind(value)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Delete a variable in one scope; whether it existed.
    pub async fn delete_variable(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
    ) -> anyhow::Result<bool> {
        let r = sqlx::query(
            "delete from variables where workspace_id = $1
             and environment_id is not distinct from $2 and name = $3",
        )
        .bind(workspace_id)
        .bind(environment_id)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }
}
