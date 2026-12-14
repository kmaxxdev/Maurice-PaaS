//! PostgreSQL state store for the panel. Migrations are embedded and run at
//! start. Queries are runtime-checked for now; the compile-time checked
//! variants come once a CI database exists.

pub mod auth;
pub mod backups;
pub mod edge;
pub mod variables;

pub use auth::{AuditRow, SessionRow, TokenRow, UserRow};
pub use backups::{BackupJobRow, BackupPolicyRow, BackupRow, BackupTargetRow, TargetDeletion};
pub use edge::{DomainRow, HostDomain, RouteFull, RouteRow};
use serde::{Deserialize, Serialize};
pub use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use time::OffsetDateTime;
use uuid::Uuid;
pub use variables::VariableRow;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Connect and bring the schema up to date.
pub async fn connect(database_url: &str) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(database_url)
        .await?;
    MIGRATOR.run(&pool).await?;
    tracing::info!("database ready");
    Ok(pool)
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct WorkspaceRow {
    pub id: Uuid,
    pub name: String,
    pub unix_user: String,
    pub uid: i32,
    pub subuid_start: i64,
    pub subuid_len: i32,
    pub home: String,
    pub cpu_slice: Option<String>,
    pub port_block_start: i32,
    pub port_block_size: i32,
    pub created_at: OffsetDateTime,
}

/// One environment of a workspace: `dev`, `staging` or `prod`.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct EnvironmentRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct PlanRow {
    pub id: Uuid,
    /// Nil for plans that create a workspace: the workspace does not exist yet.
    pub workspace_id: Uuid,
    pub changes: serde_json::Value,
    pub findings: serde_json::Value,
    pub destructive: bool,
    pub created_by: String,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub applied_at: Option<OffsetDateTime>,
    pub discarded_at: Option<OffsetDateTime>,
}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

/// First subuid range handed out; 65536 ids per workspace, so a thousand
/// workspaces fit well below the 32-bit uid ceiling.
pub const SUBUID_BASE: i64 = 1_000_000;

impl Store {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn list_workspaces(&self) -> anyhow::Result<Vec<WorkspaceRow>> {
        Ok(
            sqlx::query_as::<_, WorkspaceRow>("select * from workspaces order by name")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn get_workspace(&self, id: Uuid) -> anyhow::Result<Option<WorkspaceRow>> {
        Ok(
            sqlx::query_as::<_, WorkspaceRow>("select * from workspaces where id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn get_workspace_by_name(&self, name: &str) -> anyhow::Result<Option<WorkspaceRow>> {
        Ok(
            sqlx::query_as::<_, WorkspaceRow>("select * from workspaces where name = $1")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn insert_workspace(&self, w: &WorkspaceRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into workspaces (id, name, unix_user, uid, subuid_start, subuid_len, home, cpu_slice, port_block_start, port_block_size, created_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(w.id)
        .bind(&w.name)
        .bind(&w.unix_user)
        .bind(w.uid)
        .bind(w.subuid_start)
        .bind(w.subuid_len)
        .bind(&w.home)
        .bind(&w.cpu_slice)
        .bind(w.port_block_start)
        .bind(w.port_block_size)
        .bind(w.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Port blocks held by existing workspaces as `(start, size)`.
    pub async fn list_port_blocks(&self) -> anyhow::Result<Vec<(i32, i32)>> {
        Ok(sqlx::query_as::<_, (i32, i32)>(
            "select port_block_start, port_block_size from workspaces order by port_block_start",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    // --- environments ---

    pub async fn list_environments(
        &self,
        workspace_id: Uuid,
    ) -> anyhow::Result<Vec<EnvironmentRow>> {
        Ok(sqlx::query_as::<_, EnvironmentRow>(
            "select * from environments where workspace_id = $1
             order by case name when 'dev' then 0 when 'staging' then 1 else 2 end",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn get_environment(
        &self,
        workspace_id: Uuid,
        name: &str,
    ) -> anyhow::Result<Option<EnvironmentRow>> {
        Ok(sqlx::query_as::<_, EnvironmentRow>(
            "select * from environments where workspace_id = $1 and name = $2",
        )
        .bind(workspace_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn insert_environment(&self, e: &EnvironmentRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into environments (id, workspace_id, name, created_at) values ($1, $2, $3, $4)",
        )
        .bind(e.id)
        .bind(e.workspace_id)
        .bind(&e.name)
        .bind(e.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_workspace(&self, id: Uuid) -> anyhow::Result<bool> {
        let r = sqlx::query("delete from workspaces where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Next free subuid range start: ranges are allocated by the panel and never reused
    /// while a workspace holds them.
    pub async fn next_subuid_start(&self, len: i64) -> anyhow::Result<i64> {
        let max: Option<i64> =
            sqlx::query_scalar("select max(subuid_start + subuid_len) from workspaces")
                .fetch_one(&self.pool)
                .await?;
        let _ = len; // every workspace gets the same length today; kept for variable ranges later
        Ok(max.map(|m| m.max(SUBUID_BASE)).unwrap_or(SUBUID_BASE))
    }

    pub async fn insert_plan(&self, p: &PlanRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into plans (id, workspace_id, changes, findings, destructive, created_by, created_at, expires_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(p.id)
        .bind(p.workspace_id)
        .bind(&p.changes)
        .bind(&p.findings)
        .bind(p.destructive)
        .bind(&p.created_by)
        .bind(p.created_at)
        .bind(p.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_plan(&self, id: Uuid) -> anyhow::Result<Option<PlanRow>> {
        Ok(
            sqlx::query_as::<_, PlanRow>("select * from plans where id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn mark_plan_applied(&self, id: Uuid) -> anyhow::Result<()> {
        sqlx::query("update plans set applied_at = now() where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_plan_discarded(&self, id: Uuid) -> anyhow::Result<bool> {
        let r = sqlx::query("update plans set discarded_at = now() where id = $1 and applied_at is null and discarded_at is null")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }
}

// ---------------------------------------------------------------------------
// Projects, services and their parts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct ProjectRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub name: String,
    pub git_repo: Option<String>,
    pub git_ref: String,
    pub git_key_secret_id: Option<Uuid>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct ServiceRow {
    pub id: Uuid,
    pub environment_id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    pub kind: String,
    pub source_kind: String,
    pub image_ref: Option<String>,
    pub dockerfile: Option<String>,
    pub build_context: Option<String>,
    /// `{"KEY": "value"}` for build sources.
    pub build_args: serde_json::Value,
    pub cpu: Option<f32>,
    pub memory_bytes: Option<i64>,
    pub isolated: bool,
    pub health_cmd: Option<String>,
    // Defaults let plans stored before migration 0003 still deserialize.
    #[serde(default)]
    pub health_interval: Option<String>,
    #[serde(default)]
    pub health_timeout: Option<String>,
    #[serde(default)]
    pub health_retries: Option<i32>,
    #[serde(default)]
    pub health_start_period: Option<String>,
    /// `["arg", …]` replacing the image's command.
    #[serde(default = "empty_array")]
    pub command: serde_json::Value,
    /// `["memlock=-1:-1", …]`.
    #[serde(default = "empty_array")]
    pub ulimits: serde_json::Value,
    /// `["services/api/**", …]`: input patterns of a build source; empty = the context.
    #[serde(default = "empty_array")]
    pub build_inputs: serde_json::Value,
    /// Dockerfile stage to build.
    #[serde(default)]
    pub build_target: Option<String>,
    pub created_at: OffsetDateTime,
    /// Backup a scratch copy was restored from (0007); such a service is disposable.
    #[serde(default)]
    pub restored_from: Option<Uuid>,
    /// `maurice_core::Hardening` as JSON; `{}` = none (0009).
    #[serde(default = "empty_object")]
    pub hardening: serde_json::Value,
}

fn empty_array() -> serde_json::Value {
    serde_json::Value::Array(vec![])
}

fn empty_object() -> serde_json::Value {
    serde_json::Value::Object(Default::default())
}

/// A `depends_on` entry with the name of the service it points at.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct ServiceDepRow {
    pub service_id: Uuid,
    pub depends_on_id: Uuid,
    /// Name of the dependency, joined in when read.
    pub depends_on: String,
    /// `started`, `healthy` or `completed`.
    pub condition: String,
}

/// A named volume of a service.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow, Serialize, Deserialize)]
pub struct VolumeRow {
    pub id: Uuid,
    pub service_id: Uuid,
    pub name: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct PortRow {
    pub id: Uuid,
    pub service_id: Uuid,
    pub container_port: i32,
    pub published: bool,
    pub host_ip: Option<String>,
    pub host_port: Option<i32>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct EnvVarRow {
    pub id: Uuid,
    pub service_id: Uuid,
    pub key: String,
    pub value_kind: String,
    pub value: Option<String>,
    pub secret_id: Option<Uuid>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct SecretRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    /// None = shared by the whole workspace.
    pub environment_id: Option<Uuid>,
    pub service_id: Option<Uuid>,
    pub name: String,
    pub encrypted_value: Vec<u8>,
    pub version: i32,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct DeploymentRow {
    pub id: Uuid,
    pub service_id: Uuid,
    pub plan_id: Uuid,
    pub image_digest: String,
    pub git_sha: Option<String>,
    pub status: String,
    pub started_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
    // Change detection (0006); `None` for image sources and older deployments.
    #[serde(default)]
    pub input_hash: Option<String>,
    #[serde(default)]
    pub inputs: Option<serde_json::Value>,
    #[serde(default)]
    pub input_commit: Option<String>,
    #[serde(default)]
    pub image_ref: Option<String>,
    #[serde(default)]
    pub build_reused: Option<bool>,
    #[serde(default)]
    pub base_digests: Option<serde_json::Value>,
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct PublishedPort {
    pub host_ip: Option<String>,
    pub host_port: Option<i32>,
    pub workspace: String,
    pub environment: String,
    pub service: String,
}

/// A service with its ports and env, as the API and the renderer want it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceFull {
    pub service: ServiceRow,
    pub project: ProjectRow,
    /// Name of the environment the service runs in.
    pub environment: String,
    pub ports: Vec<PortRow>,
    pub env: Vec<EnvVarRow>,
    /// Edge routes of this service with their domains.
    pub routes: Vec<(RouteRow, Vec<DomainRow>)>,
    /// `depends_on`, in declared order (0009).
    #[serde(default)]
    pub depends_on: Vec<ServiceDepRow>,
    /// Declared volumes, in declared order; a stateful service without any mounts the
    /// conventional `data` volume (0009).
    #[serde(default)]
    pub volumes: Vec<VolumeRow>,
}

impl Store {
    pub async fn list_projects(&self, workspace_id: Uuid) -> anyhow::Result<Vec<ProjectRow>> {
        Ok(sqlx::query_as::<_, ProjectRow>(
            "select * from projects where workspace_id = $1 order by name",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn ensure_project(
        &self,
        workspace_id: Uuid,
        name: &str,
    ) -> anyhow::Result<ProjectRow> {
        if let Some(p) = sqlx::query_as::<_, ProjectRow>(
            "select * from projects where workspace_id = $1 and name = $2",
        )
        .bind(workspace_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        {
            return Ok(p);
        }
        let row = ProjectRow {
            id: Uuid::now_v7(),
            workspace_id,
            name: name.into(),
            git_repo: None,
            git_ref: "main".into(),
            git_key_secret_id: None,
        };
        sqlx::query("insert into projects (id, workspace_id, name) values ($1, $2, $3)")
            .bind(row.id)
            .bind(row.workspace_id)
            .bind(&row.name)
            .execute(&self.pool)
            .await?;
        Ok(row)
    }

    /// Create or update a project's repository settings.
    pub async fn upsert_project(
        &self,
        workspace_id: Uuid,
        name: &str,
        git_repo: Option<&str>,
        git_ref: &str,
        git_key_secret_id: Option<Uuid>,
    ) -> anyhow::Result<ProjectRow> {
        let existing = self.ensure_project(workspace_id, name).await?;
        sqlx::query(
            "update projects set git_repo = $2, git_ref = $3, git_key_secret_id = $4 where id = $1",
        )
        .bind(existing.id)
        .bind(git_repo)
        .bind(git_ref)
        .bind(git_key_secret_id)
        .execute(&self.pool)
        .await?;
        Ok(ProjectRow {
            git_repo: git_repo.map(Into::into),
            git_ref: git_ref.into(),
            git_key_secret_id,
            ..existing
        })
    }

    pub async fn list_services(&self, workspace_id: Uuid) -> anyhow::Result<Vec<ServiceFull>> {
        let services = sqlx::query_as::<_, ServiceRow>(
            "select s.* from services s join projects p on p.id = s.project_id where p.workspace_id = $1 order by s.name",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(services.len());
        for s in services {
            out.push(self.hydrate(s).await?);
        }
        Ok(out)
    }

    pub async fn get_service(&self, id: Uuid) -> anyhow::Result<Option<ServiceFull>> {
        let Some(s) = sqlx::query_as::<_, ServiceRow>("select * from services where id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(self.hydrate(s).await?))
    }

    pub async fn get_service_by_name(
        &self,
        environment_id: Uuid,
        name: &str,
    ) -> anyhow::Result<Option<ServiceFull>> {
        let row = sqlx::query_as::<_, ServiceRow>(
            "select * from services where environment_id = $1 and name = $2",
        )
        .bind(environment_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(s) => Ok(Some(self.hydrate(s).await?)),
            None => Ok(None),
        }
    }

    async fn hydrate(&self, s: ServiceRow) -> anyhow::Result<ServiceFull> {
        let project = sqlx::query_as::<_, ProjectRow>("select * from projects where id = $1")
            .bind(s.project_id)
            .fetch_one(&self.pool)
            .await?;
        let environment: String = sqlx::query_scalar("select name from environments where id = $1")
            .bind(s.environment_id)
            .fetch_one(&self.pool)
            .await?;
        let ports = sqlx::query_as::<_, PortRow>(
            "select * from ports where service_id = $1 order by container_port",
        )
        .bind(s.id)
        .fetch_all(&self.pool)
        .await?;
        let env = sqlx::query_as::<_, EnvVarRow>(
            "select * from env_vars where service_id = $1 order by key",
        )
        .bind(s.id)
        .fetch_all(&self.pool)
        .await?;
        let route_rows = sqlx::query_as::<_, RouteRow>(
            "select * from routes where service_id = $1 order by block_port",
        )
        .bind(s.id)
        .fetch_all(&self.pool)
        .await?;
        let mut routes = Vec::with_capacity(route_rows.len());
        for r in route_rows {
            let domains = sqlx::query_as::<_, DomainRow>(
                "select * from domains where route_id = $1 order by name",
            )
            .bind(r.id)
            .fetch_all(&self.pool)
            .await?;
            routes.push((r, domains));
        }
        let depends_on = sqlx::query_as::<_, ServiceDepRow>(
            "select d.service_id, d.depends_on_id, t.name as depends_on, d.condition
             from service_deps d join services t on t.id = d.depends_on_id
             where d.service_id = $1 order by d.position, t.name",
        )
        .bind(s.id)
        .fetch_all(&self.pool)
        .await?;
        let volumes = sqlx::query_as::<_, VolumeRow>(
            "select id, service_id, name, target, read_only from volumes
             where service_id = $1 order by position, name",
        )
        .bind(s.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(ServiceFull {
            service: s,
            project,
            environment,
            ports,
            env,
            routes,
            depends_on,
            volumes,
        })
    }

    /// Replace a service's `depends_on` and, when given, its volumes. `None` keeps the
    /// volume rows as they are (plans made before 0009 carry none). Runs in the
    /// caller's transaction.
    async fn replace_deps_and_volumes(
        tx: &mut sqlx::PgConnection,
        service_id: Uuid,
        deps: &[ServiceDepRow],
        volumes: Option<&[VolumeRow]>,
    ) -> anyhow::Result<()> {
        sqlx::query("delete from service_deps where service_id = $1")
            .bind(service_id)
            .execute(&mut *tx)
            .await?;
        for (i, d) in deps.iter().enumerate() {
            sqlx::query(
                "insert into service_deps (service_id, depends_on_id, condition, position) values ($1, $2, $3, $4)",
            )
            .bind(service_id)
            .bind(d.depends_on_id)
            .bind(&d.condition)
            .bind(i as i32)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(volumes) = volumes {
            sqlx::query("delete from volumes where service_id = $1")
                .bind(service_id)
                .execute(&mut *tx)
                .await?;
            for (i, v) in volumes.iter().enumerate() {
                sqlx::query(
                    "insert into volumes (id, service_id, name, target, read_only, position) values ($1, $2, $3, $4, $5, $6)",
                )
                .bind(v.id)
                .bind(service_id)
                .bind(&v.name)
                .bind(&v.target)
                .bind(v.read_only)
                .bind(i as i32)
                .execute(&mut *tx)
                .await?;
            }
        }
        Ok(())
    }

    /// Replace a service definition (rows for service, ports, env, dependencies and,
    /// when given, volumes) in one transaction.
    pub async fn upsert_service(
        &self,
        s: &ServiceRow,
        ports: &[PortRow],
        env: &[EnvVarRow],
        deps: &[ServiceDepRow],
        volumes: Option<&[VolumeRow]>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "insert into services (id, environment_id, project_id, name, kind, source_kind, image_ref, dockerfile, build_context, build_args, cpu, memory_bytes, isolated, health_cmd,
               health_interval, health_timeout, health_retries, health_start_period, command, ulimits, created_at, build_inputs, build_target, restored_from, hardening)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25)
             on conflict (id) do update set project_id = excluded.project_id, kind = excluded.kind, source_kind = excluded.source_kind, image_ref = excluded.image_ref,
               dockerfile = excluded.dockerfile, build_context = excluded.build_context, build_args = excluded.build_args, cpu = excluded.cpu, memory_bytes = excluded.memory_bytes,
               isolated = excluded.isolated, health_cmd = excluded.health_cmd, health_interval = excluded.health_interval,
               health_timeout = excluded.health_timeout, health_retries = excluded.health_retries,
               health_start_period = excluded.health_start_period, command = excluded.command, ulimits = excluded.ulimits,
               build_inputs = excluded.build_inputs, build_target = excluded.build_target, hardening = excluded.hardening",
            // `restored_from` is set once, when the scratch copy is created; an upsert
            // of the copy later keeps it.
        )
        .bind(s.id)
        .bind(s.environment_id)
        .bind(s.project_id)
        .bind(&s.name)
        .bind(&s.kind)
        .bind(&s.source_kind)
        .bind(&s.image_ref)
        .bind(&s.dockerfile)
        .bind(&s.build_context)
        .bind(&s.build_args)
        .bind(s.cpu)
        .bind(s.memory_bytes)
        .bind(s.isolated)
        .bind(&s.health_cmd)
        .bind(&s.health_interval)
        .bind(&s.health_timeout)
        .bind(s.health_retries)
        .bind(&s.health_start_period)
        .bind(&s.command)
        .bind(&s.ulimits)
        .bind(s.created_at)
        .bind(&s.build_inputs)
        .bind(&s.build_target)
        .bind(s.restored_from)
        .bind(&s.hardening)
        .execute(&mut *tx)
        .await?;
        sqlx::query("delete from ports where service_id = $1")
            .bind(s.id)
            .execute(&mut *tx)
            .await?;
        for p in ports {
            sqlx::query("insert into ports (id, service_id, container_port, published, host_ip, host_port) values ($1, $2, $3, $4, $5, $6)")
                .bind(p.id)
                .bind(s.id)
                .bind(p.container_port)
                .bind(p.published)
                .bind(&p.host_ip)
                .bind(p.host_port)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("delete from env_vars where service_id = $1")
            .bind(s.id)
            .execute(&mut *tx)
            .await?;
        for e in env {
            sqlx::query("insert into env_vars (id, service_id, key, value_kind, value, secret_id) values ($1, $2, $3, $4, $5, $6)")
                .bind(e.id)
                .bind(s.id)
                .bind(&e.key)
                .bind(&e.value_kind)
                .bind(&e.value)
                .bind(e.secret_id)
                .execute(&mut *tx)
                .await?;
        }
        Self::replace_deps_and_volumes(&mut tx, s.id, deps, volumes).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every published host binding on the host with the workspace and service that owns it.
    pub async fn list_published_ports(&self) -> anyhow::Result<Vec<PublishedPort>> {
        Ok(sqlx::query_as::<_, PublishedPort>(
            "select p.host_ip, p.host_port, w.name as workspace, e.name as environment, s.name as service
             from ports p join services s on s.id = p.service_id join environments e on e.id = s.environment_id
             join workspaces w on w.id = e.workspace_id where p.published",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn delete_service(&self, id: Uuid) -> anyhow::Result<bool> {
        let r = sqlx::query("delete from services where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    // --- secrets ---

    /// Latest version of every secret in the workspace, shared and per environment.
    pub async fn list_secrets(&self, workspace_id: Uuid) -> anyhow::Result<Vec<SecretRow>> {
        Ok(sqlx::query_as::<_, SecretRow>(
            "select distinct on (environment_id, name) * from secrets where workspace_id = $1
             order by environment_id nulls first, name, version desc",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn get_secret(&self, id: Uuid) -> anyhow::Result<Option<SecretRow>> {
        Ok(
            sqlx::query_as::<_, SecretRow>("select * from secrets where id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Latest version of a secret in one scope: an environment, or the workspace when `None`.
    pub async fn latest_secret(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
    ) -> anyhow::Result<Option<SecretRow>> {
        Ok(sqlx::query_as::<_, SecretRow>(
            "select * from secrets where workspace_id = $1 and environment_id is not distinct from $2 and name = $3
             order by version desc limit 1",
        )
        .bind(workspace_id)
        .bind(environment_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Ids of every version of a secret in one scope.
    pub async fn secret_version_ids(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
    ) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "select id from secrets where workspace_id = $1 and environment_id is not distinct from $2 and name = $3",
        )
        .bind(workspace_id)
        .bind(environment_id)
        .bind(name)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Delete every version of a secret in one scope; returns how many there were.
    pub async fn delete_secret(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
    ) -> anyhow::Result<u64> {
        let r = sqlx::query(
            "delete from secrets where workspace_id = $1 and environment_id is not distinct from $2 and name = $3",
        )
        .bind(workspace_id)
        .bind(environment_id)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected())
    }

    /// Store a new version of a secret; returns the row.
    pub async fn insert_secret_version(
        &self,
        workspace_id: Uuid,
        environment_id: Option<Uuid>,
        name: &str,
        encrypted_value: &[u8],
    ) -> anyhow::Result<SecretRow> {
        let version = self
            .latest_secret(workspace_id, environment_id, name)
            .await?
            .map(|s| s.version + 1)
            .unwrap_or(1);
        let row = SecretRow {
            id: Uuid::now_v7(),
            workspace_id,
            environment_id,
            service_id: None,
            name: name.into(),
            encrypted_value: encrypted_value.to_vec(),
            version,
            created_at: OffsetDateTime::now_utc(),
        };
        sqlx::query("insert into secrets (id, workspace_id, environment_id, service_id, name, encrypted_value, version, created_at) values ($1, $2, $3, $4, $5, $6, $7, $8)")
            .bind(row.id)
            .bind(row.workspace_id)
            .bind(row.environment_id)
            .bind(row.service_id)
            .bind(&row.name)
            .bind(&row.encrypted_value)
            .bind(row.version)
            .bind(row.created_at)
            .execute(&self.pool)
            .await?;
        Ok(row)
    }

    // --- deployments ---

    pub async fn insert_deployment(&self, d: &DeploymentRow) -> anyhow::Result<()> {
        sqlx::query(
            "insert into deployments (id, service_id, plan_id, image_digest, git_sha, status, started_at, finished_at,
               input_hash, inputs, input_commit, image_ref, build_reused, base_digests)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
            .bind(d.id)
            .bind(d.service_id)
            .bind(d.plan_id)
            .bind(&d.image_digest)
            .bind(&d.git_sha)
            .bind(&d.status)
            .bind(d.started_at)
            .bind(d.finished_at)
            .bind(&d.input_hash)
            .bind(&d.inputs)
            .bind(&d.input_commit)
            .bind(&d.image_ref)
            .bind(d.build_reused)
            .bind(&d.base_digests)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Latest healthy deployment of a service: what "unchanged since" compares with.
    pub async fn latest_healthy_deployment(
        &self,
        service_id: Uuid,
    ) -> anyhow::Result<Option<DeploymentRow>> {
        Ok(sqlx::query_as::<_, DeploymentRow>(
            "select * from deployments where service_id = $1 and status = 'healthy' order by started_at desc limit 1",
        )
        .bind(service_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Images of a service's healthy deployments, newest first, each once.
    pub async fn recent_deployment_images(
        &self,
        service_id: Uuid,
        limit: i64,
    ) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "select image_digest from deployments where service_id = $1 and status = 'healthy'
             group by image_digest order by max(started_at) desc limit $2",
        )
        .bind(service_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn latest_deployment(
        &self,
        service_id: Uuid,
    ) -> anyhow::Result<Option<DeploymentRow>> {
        Ok(sqlx::query_as::<_, DeploymentRow>(
            "select * from deployments where service_id = $1 order by started_at desc limit 1",
        )
        .bind(service_id)
        .fetch_optional(&self.pool)
        .await?)
    }
}

/// First free port block of `size` inside `range` (inclusive bounds), given the
/// blocks already held. Blocks start at a multiple of their size, so a 500-block
/// reads as 21000-21499 and never straddles another block.
pub fn next_port_block(held: &[(i32, i32)], range: (i32, i32), size: i32) -> Option<i32> {
    let mut held: Vec<(i32, i32)> = held.to_vec();
    held.sort_unstable();
    let align = |p: i32| ((p + size - 1) / size) * size;
    let mut candidate = align(range.0);
    for (start, len) in held {
        if candidate + size <= start {
            break;
        }
        if candidate < start + len {
            candidate = align(start + len);
        }
    }
    (candidate + size - 1 <= range.1).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::next_port_block;

    #[test]
    fn blocks_are_aligned_and_do_not_overlap() {
        let range = (20000, 39999);
        assert_eq!(next_port_block(&[], range, 500), Some(20000));
        assert_eq!(next_port_block(&[(20000, 500)], range, 500), Some(20500));
        // A 1000-block after two 500-blocks starts at the next multiple of 1000.
        assert_eq!(
            next_port_block(&[(20000, 500), (20500, 500)], range, 1000),
            Some(21000)
        );
        // Gaps are reused: the 100-block fits before the 1000-block.
        assert_eq!(
            next_port_block(&[(20000, 500), (21000, 1000)], range, 100),
            Some(20500)
        );
        // An unaligned held block still pushes the candidate past it.
        assert_eq!(next_port_block(&[(20100, 100)], range, 500), Some(20500));
    }

    #[test]
    fn exhausted_range_yields_none() {
        assert_eq!(next_port_block(&[(20000, 500)], (20000, 20499), 100), None);
        assert_eq!(next_port_block(&[], (20000, 20099), 500), None);
    }
}
