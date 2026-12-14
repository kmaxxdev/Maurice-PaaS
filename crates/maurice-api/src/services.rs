//! Handlers. State is PostgreSQL; side effects on the host go through the
//! agent. A plan is stored with a typed payload (`PlanPayload`) that `apply`
//! executes step by step while streaming events.

use crate::auth::{self, Need, Principal};
use crate::crypto::MasterKey;
use crate::model_map;
use crate::model_map::{env_from_proto, env_to_proto, podman_secret_name};
use crate::proto::maurice::v1::*;
use connectrpc::{
    ConnectError, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures::StreamExt;
use maurice_agent::{Agent, NewUser, UserRef};
use maurice_core::Env as CoreEnv;
use maurice_db::{DeploymentRow, EnvironmentRow, PlanRow, Store, WorkspaceRow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub struct State {
    pub agent: Arc<dyn Agent>,
    pub store: Store,
    pub master_key: MasterKey,
    /// Where workspace homes live.
    pub home_root: String,
    /// Host ports workspace blocks are carved from, inclusive.
    pub port_range: (u16, u16),
    /// Address internal routes are reachable on from other workspaces (ADR-009).
    pub internal_addr: Option<std::net::IpAddr>,
    /// Contact for ACME certificates on the host edge.
    pub acme_email: Option<String>,
    /// Where the host edge config lives.
    pub host_edge_dir: String,
    /// The maurice binary, as backup timer units call it.
    pub maurice_bin: String,
    /// One backup operation at a time per service.
    pub backup_locks: crate::backups::Locks,
    /// Previous images of a built service kept for rollback (see `image_gc`).
    pub image_keep: u32,
}

impl State {
    pub fn new(agent: Arc<dyn Agent>, store: Store, master_key: MasterKey) -> Self {
        Self {
            agent,
            store,
            master_key,
            home_root: "/srv/ws".into(),
            port_range: (20000, 39999),
            internal_addr: None,
            acme_email: None,
            host_edge_dir: "/etc/maurice/edge".into(),
            maurice_bin: "/usr/local/bin/maurice".into(),
            backup_locks: Default::default(),
            image_keep: crate::image_gc::DEFAULT_KEEP_PREVIOUS,
        }
    }
}

impl State {
    /// Resolve the caller and check what the handler needs.
    pub async fn require(
        &self,
        ctx: &RequestContext,
        need: Need,
    ) -> Result<Principal, ConnectError> {
        let p = auth::resolve(self, ctx).await?;
        auth::authorize(&p, &need)?;
        Ok(p)
    }
}

/// Parse a `start-end` port range, both inclusive.
pub fn parse_port_range(s: &str) -> anyhow::Result<(u16, u16)> {
    let (a, b) = s
        .trim()
        .split_once('-')
        .ok_or_else(|| anyhow::anyhow!("port range must look like 20000-39999"))?;
    let (a, b): (u16, u16) = (a.trim().parse()?, b.trim().parse()?);
    anyhow::ensure!(
        a >= 1024 && b > a && (b - a + 1) >= 100,
        "port range must start at 1024 or above and hold at least 100 ports"
    );
    Ok((a, b))
}

/// What a plan does when applied. Stored as JSON in `plans.changes` next to the
/// human-readable `PlannedChange` list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanPayload {
    CreateWorkspace {
        name: String,
        /// Environments to create with the workspace, by name.
        environments: Vec<String>,
        unix_user: String,
        home: String,
        subuid_start: i64,
        subuid_len: i32,
        port_block_start: i32,
        port_block_size: i32,
    },
    /// Add an environment and its network to an existing workspace.
    AddEnvironment {
        workspace_id: Uuid,
        environment: String,
    },
    DeleteWorkspace {
        workspace_id: Uuid,
        unix_user: String,
        uid: i32,
        purge: bool,
    },
    /// Write rows and units; does not start anything.
    UpsertService {
        workspace_id: Uuid,
        environment_id: Uuid,
        environment: String,
        project_id: Uuid,
        project_name: String,
        // Boxed: the row dwarfs the other variants; serde reads it the same.
        service: Box<maurice_db::ServiceRow>,
        ports: Vec<maurice_db::PortRow>,
        env: Vec<maurice_db::EnvVarRow>,
        units: Vec<UnitText>,
        /// Unit of this service to restart if it is already running.
        running_unit: Option<String>,
        /// `depends_on` (0009; plans made before it carry none).
        #[serde(default)]
        depends_on: Vec<maurice_db::ServiceDepRow>,
        /// Declared volumes; `None` keeps the stored ones.
        #[serde(default)]
        volumes: Option<Vec<maurice_db::VolumeRow>>,
    },
    /// Start or restart from the current units; for build sources, clone and build first.
    DeployService {
        workspace_id: Uuid,
        environment: String,
        service_id: Uuid,
        unit: String,
        image: String,
        // Boxed like `UpsertService::service`; serde reads it the same.
        build: Option<Box<StoredBuild>>,
        /// The plan found the service up to date: apply checks that it still is and
        /// changes nothing. Plans stored before this field always deploy.
        #[serde(default)]
        noop: bool,
        /// Jobs to run and dependencies to wait for before the service starts.
        #[serde(default)]
        dependencies: Vec<crate::deploy_deps::DependencyStep>,
    },
    DeleteService {
        workspace_id: Uuid,
        environment: String,
        service_id: Uuid,
        unit: String,
        unit_files: Vec<String>,
        purge_volumes: bool,
        /// Podman volumes removed with their data (restored copies only).
        #[serde(default)]
        volumes: Vec<String>,
    },
    /// Expose, unexpose, add or remove a domain; both edges follow.
    EdgeChange {
        workspace_id: Uuid,
        environment: String,
        op: crate::edge::EdgeOp,
        /// Services whose `{{svc.domain}}` / `{{svc.public_url}}` values change with
        /// it, re-rendered as for a variable change. Plans stored before this field
        /// refresh nothing.
        #[serde(default)]
        refresh: Vec<crate::variables::RefreshService>,
    },
    /// Restore a backup into a scratch service or in place (ADR-013).
    Backup {
        workspace_id: Uuid,
        environment: String,
        op: crate::backups::BackupOp,
    },
    /// Rewrite the units of services a changed variable reaches, compose their template
    /// secrets again and restart the ones that run. Rows stay as they are.
    RefreshUnits {
        workspace_id: Uuid,
        environment: String,
        services: Vec<crate::variables::RefreshService>,
    },
}

/// Build inputs stored in the plan; the deploy key is looked up at apply time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredBuild {
    pub repo: String,
    /// Ref or commit the deploy asked for, as shown in the plan.
    pub git_ref: String,
    pub key_secret_name: Option<String>,
    pub dockerfile: String,
    pub context: String,
    /// Build args as passed to the build, built-ins substituted.
    #[serde(default)]
    pub args: Vec<(String, String)>,
    /// Image name without tag.
    pub image: String,
    /// Scratch checkout name, unique per environment and service.
    pub checkout: String,
    // Change detection; plans stored before it lack these and resolve `git_ref` at apply.
    /// Project mirror name.
    #[serde(default)]
    pub mirror: String,
    /// Commit pinned when the plan was made.
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub target: Option<String>,
    /// `<image>:in-<hash>`.
    #[serde(default)]
    pub image_ref: String,
    /// Build even if the image exists, without cache.
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub input_hash: Option<String>,
    #[serde(default)]
    pub inputs: Option<serde_json::Value>,
    #[serde(default)]
    pub input_commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitText {
    pub file_name: String,
    pub content: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredChanges {
    payload: PlanPayload,
    changes: Vec<StoredChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredChange {
    pub(crate) kind: String,
    pub(crate) target: String,
    pub(crate) diff: String,
    pub(crate) destructive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredFinding {
    pub(crate) severity: String,
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) target: String,
}

impl From<&maurice_core::Finding> for StoredFinding {
    fn from(f: &maurice_core::Finding) -> Self {
        Self {
            severity: match f.severity {
                maurice_core::Severity::Error => "error",
                maurice_core::Severity::Warning => "warning",
                maurice_core::Severity::Info => "info",
            }
            .into(),
            code: f.code.into(),
            message: f.message.clone(),
            target: f.target.clone(),
        }
    }
}

pub(crate) fn internal(e: impl std::fmt::Display) -> ConnectError {
    tracing::error!(error = %e, "internal");
    ConnectError::new(ErrorCode::Internal, e.to_string())
}

pub(crate) fn invalid(msg: impl Into<String>) -> ConnectError {
    ConnectError::new(ErrorCode::InvalidArgument, msg)
}

pub(crate) fn not_found(what: &str, id: &str) -> ConnectError {
    ConnectError::new(ErrorCode::NotFound, format!("{what} {id} not found"))
}

pub(crate) fn parse_uuid(s: &str, what: &str) -> Result<Uuid, ConnectError> {
    Uuid::parse_str(s).map_err(|_| invalid(format!("{what} id must be a uuid")))
}

fn env_required(e: buffa::EnumValue<Env>) -> Result<&'static str, ConnectError> {
    env_from_proto(e).ok_or_else(|| invalid("environment must be ENV_DEV, ENV_STAGING or ENV_PROD"))
}

pub(crate) fn core_env(name: &str) -> Result<CoreEnv, ConnectError> {
    CoreEnv::parse(name).ok_or_else(|| internal(format!("unknown environment '{name}'")))
}

fn workspace_to_proto(w: &WorkspaceRow, environments: &[EnvironmentRow]) -> Workspace {
    Workspace {
        id: w.id.to_string(),
        name: w.name.clone(),
        unix_user: w.unix_user.clone(),
        uid: w.uid as u32,
        subuid_start: w.subuid_start as u32,
        subuid_len: w.subuid_len as u32,
        home: w.home.clone(),
        environments: environments
            .iter()
            .map(|e| env_to_proto(&e.name).into())
            .collect(),
        cpu_slice: w.cpu_slice.clone().unwrap_or_default(),
        port_block_start: w.port_block_start as u32,
        port_block_size: w.port_block_size as u32,
        ..Default::default()
    }
}

fn change_kind(kind: &str) -> planned_change::Kind {
    match kind {
        "create_user" => planned_change::Kind::KIND_CREATE_USER,
        "delete_user" => planned_change::Kind::KIND_DELETE_USER,
        "write_unit" => planned_change::Kind::KIND_WRITE_UNIT,
        "remove_unit" => planned_change::Kind::KIND_REMOVE_UNIT,
        "start_unit" => planned_change::Kind::KIND_START_UNIT,
        "stop_unit" => planned_change::Kind::KIND_STOP_UNIT,
        "restart_unit" => planned_change::Kind::KIND_RESTART_UNIT,
        "publish_port" => planned_change::Kind::KIND_PUBLISH_PORT,
        "unpublish_port" => planned_change::Kind::KIND_UNPUBLISH_PORT,
        "set_secret" => planned_change::Kind::KIND_SET_SECRET,
        "build_image" => planned_change::Kind::KIND_BUILD_IMAGE,
        "move_service" => planned_change::Kind::KIND_MOVE_SERVICE,
        "backup" => planned_change::Kind::KIND_BACKUP,
        "restore" => planned_change::Kind::KIND_RESTORE,
        "unchanged" => planned_change::Kind::KIND_UNCHANGED,
        "reuse_image" => planned_change::Kind::KIND_REUSE_IMAGE,
        _ => planned_change::Kind::KIND_UNSPECIFIED,
    }
}

fn severity(s: &str) -> Severity {
    match s {
        "error" => Severity::SEVERITY_ERROR,
        "warning" => Severity::SEVERITY_WARNING,
        "info" => Severity::SEVERITY_INFO,
        _ => Severity::SEVERITY_UNSPECIFIED,
    }
}

fn plan_to_proto(p: &PlanRow) -> Result<Plan, ConnectError> {
    let stored: StoredChanges = serde_json::from_value(p.changes.clone()).map_err(internal)?;
    let findings: Vec<StoredFinding> =
        serde_json::from_value(p.findings.clone()).map_err(internal)?;
    Ok(Plan {
        id: p.id.to_string(),
        workspace_id: if p.workspace_id.is_nil() {
            String::new()
        } else {
            p.workspace_id.to_string()
        },
        changes: stored
            .changes
            .iter()
            .map(|c| PlannedChange {
                kind: change_kind(&c.kind).into(),
                target: c.target.clone(),
                diff: c.diff.clone(),
                destructive: c.destructive,
                ..Default::default()
            })
            .collect(),
        findings: findings
            .iter()
            .map(|f| Finding {
                severity: severity(&f.severity).into(),
                code: f.code.clone(),
                message: f.message.clone(),
                target: f.target.clone(),
                ..Default::default()
            })
            .collect(),
        destructive: p.destructive,
        created_by: p.created_by.clone(),
        ..Default::default()
    })
}

pub(crate) async fn store_plan(
    state: &State,
    created_by: &Principal,
    workspace_id: Uuid,
    payload: PlanPayload,
    changes: Vec<StoredChange>,
    findings: Vec<StoredFinding>,
) -> Result<Plan, ConnectError> {
    let destructive = changes.iter().any(|c| c.destructive);
    let now = OffsetDateTime::now_utc();
    let row = PlanRow {
        id: Uuid::now_v7(),
        workspace_id,
        changes: serde_json::to_value(StoredChanges { payload, changes }).map_err(internal)?,
        findings: serde_json::to_value(findings).map_err(internal)?,
        destructive,
        created_by: created_by.name(),
        created_at: now,
        expires_at: now + Duration::hours(1),
        applied_at: None,
        discarded_at: None,
    };
    state.store.insert_plan(&row).await.map_err(internal)?;
    plan_to_proto(&row)
}

/// Line-based diff for unit files: enough to show what changes on disk.
pub(crate) fn unit_diff(old: Option<&str>, new: &str) -> String {
    let Some(old) = old else {
        return new
            .lines()
            .map(|l| format!("+{l}"))
            .collect::<Vec<_>>()
            .join("\n");
    };
    if old == new {
        return String::new();
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut out = Vec::new();
    for l in &old_lines {
        if !new_lines.contains(l) {
            out.push(format!("-{l}"));
        }
    }
    for l in &new_lines {
        if !old_lines.contains(l) {
            out.push(format!("+{l}"));
        }
    }
    if out.is_empty() {
        // The same lines in another order (or repeated): still a different file.
        return "~ same lines, different order".into();
    }
    out.join("\n")
}

/// A secret as the handlers see it: its scope (environment name, `None` = shared) and name.
#[derive(Debug, Clone)]
struct SecretRef {
    environment: Option<String>,
    name: String,
}

/// Everything the handlers need about one workspace, loaded in one go.
pub(crate) struct Loaded {
    pub(crate) ws: WorkspaceRow,
    pub(crate) user: UserRef,
    pub(crate) environments: Vec<EnvironmentRow>,
    pub(crate) projects: Vec<maurice_db::ProjectRow>,
    pub(crate) services: Vec<maurice_db::ServiceFull>,
    /// Every secret id referenced anywhere → scope and name.
    secret_refs: HashMap<Uuid, SecretRef>,
    /// Latest version of each secret by (environment id, name); `None` = shared.
    secret_ids: HashMap<(Option<Uuid>, String), Uuid>,
    /// Variables for templates, workspace-wide and per environment.
    pub(crate) variables: Vec<maurice_db::VariableRow>,
}

impl Loaded {
    pub(crate) fn environment(&self, name: &str) -> Option<&EnvironmentRow> {
        self.environments.iter().find(|e| e.name == name)
    }
    pub(crate) fn environment_name(&self, id: Uuid) -> Option<&str> {
        self.environments
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.name.as_str())
    }
    /// Plain secret name, for display.
    fn secret_name(&self) -> impl Fn(Uuid) -> Option<String> + '_ {
        move |id| self.secret_refs.get(&id).map(|r| r.name.clone())
    }
    /// Podman secret name, for units.
    pub(crate) fn secret_podman_name(&self) -> impl Fn(Uuid) -> Option<String> + '_ {
        move |id| {
            self.secret_refs
                .get(&id)
                .map(|r| podman_secret_name(r.environment.as_deref(), &r.name))
        }
    }
    /// Resolve a secret name from inside an environment: that environment first, then shared.
    fn secret_id(&self, environment_id: Uuid, name: &str) -> Option<Uuid> {
        self.secret_ids
            .get(&(Some(environment_id), name.to_string()))
            .or_else(|| self.secret_ids.get(&(None, name.to_string())))
            .copied()
    }
    /// Whether a secret and a variable of this name would both be visible in some
    /// environment (a shared one is visible in all): templates could not tell them apart.
    pub(crate) fn name_clash(&self, environment_id: Option<Uuid>, name: &str) -> Option<&str> {
        let overlaps =
            |e: Option<Uuid>| e.is_none() || environment_id.is_none() || e == environment_id;
        if self
            .secret_ids
            .keys()
            .any(|(e, n)| n == name && overlaps(*e))
        {
            Some("secret")
        } else if self
            .variables
            .iter()
            .any(|v| v.name == name && overlaps(v.environment_id))
        {
            Some("variable")
        } else {
            None
        }
    }
    fn shared_secret_id(&self, name: &str) -> Option<Uuid> {
        self.secret_ids.get(&(None, name.to_string())).copied()
    }
    pub(crate) fn core(&self) -> maurice_core::Workspace {
        self.core_with_variables(&self.variables)
    }
    /// Give a model built from other service rows this workspace's variables and
    /// secrets, so its templates resolve as they will.
    pub(crate) fn bind(&self, core: &mut maurice_core::Workspace) {
        let secrets: Vec<(Option<Uuid>, String)> = self.secret_ids.keys().cloned().collect();
        model_map::apply_bindings(core, &self.environments, &self.variables, &secrets);
    }
    /// The model as it would be with these variables instead of the stored ones.
    pub(crate) fn core_with_variables(
        &self,
        variables: &[maurice_db::VariableRow],
    ) -> maurice_core::Workspace {
        let mut core = model_map::workspace_to_core(
            &self.ws,
            &self.environments,
            &self.projects,
            &self.services,
            &self.secret_podman_name(),
        );
        let secrets: Vec<(Option<Uuid>, String)> = self.secret_ids.keys().cloned().collect();
        model_map::apply_bindings(&mut core, &self.environments, variables, &secrets);
        core
    }
}

pub(crate) async fn load(state: &State, workspace_id: Uuid) -> Result<Loaded, ConnectError> {
    let Some(ws) = state
        .store
        .get_workspace(workspace_id)
        .await
        .map_err(internal)?
    else {
        return Err(not_found("workspace", &workspace_id.to_string()));
    };
    let environments = state
        .store
        .list_environments(ws.id)
        .await
        .map_err(internal)?;
    let projects = state.store.list_projects(ws.id).await.map_err(internal)?;
    let services = state.store.list_services(ws.id).await.map_err(internal)?;
    let secrets = state.store.list_secrets(ws.id).await.map_err(internal)?;
    let variables = state.store.list_variables(ws.id).await.map_err(internal)?;
    let env_name = |id: Option<Uuid>| {
        id.and_then(|id| environments.iter().find(|e| e.id == id))
            .map(|e| e.name.clone())
    };
    let mut secret_refs = HashMap::new();
    let mut secret_ids = HashMap::new();
    for s in &secrets {
        secret_refs.insert(
            s.id,
            SecretRef {
                environment: env_name(s.environment_id),
                name: s.name.clone(),
            },
        );
        secret_ids.insert((s.environment_id, s.name.clone()), s.id);
    }
    // Env rows may point at older versions of a secret; map those ids too.
    for svc in &services {
        for e in &svc.env {
            if let Some(sid) = e.secret_id
                && !secret_refs.contains_key(&sid)
                && let Some(row) = state.store.get_secret(sid).await.map_err(internal)?
            {
                secret_refs.insert(
                    sid,
                    SecretRef {
                        environment: env_name(row.environment_id),
                        name: row.name,
                    },
                );
            }
        }
    }
    let user = UserRef {
        name: ws.unix_user.clone(),
        uid: ws.uid as u32,
    };
    Ok(Loaded {
        ws,
        user,
        environments,
        projects,
        services,
        secret_refs,
        secret_ids,
        variables,
    })
}

/// Render every unit of a service against the full workspace model.
pub(crate) fn render_units(
    ws: &maurice_core::Workspace,
    env: CoreEnv,
    svc: &maurice_core::Service,
    image: &str,
    version: &str,
    enabled: bool,
) -> Result<Vec<UnitText>, ConnectError> {
    let mut units = Vec::new();
    for v in maurice_quadlet::render_volumes(env, svc) {
        units.push(UnitText {
            file_name: v.file_name,
            content: v.content,
        });
    }
    let unit = maurice_quadlet::render_container(&maurice_quadlet::RenderInput {
        workspace: ws,
        env,
        service: svc,
        image,
        version,
        resolve_ref: &|r| resolve_ref(ws, env, r),
        enabled,
    })
    .map_err(|e| invalid(e.to_string()))?;
    units.push(UnitText {
        file_name: unit.file_name,
        content: unit.content,
    });
    Ok(units)
}

/// Whether a service's unit carries a health check (`Notify=healthy`).
pub(crate) fn health_checked(svc: &maurice_core::Service) -> bool {
    !matches!(
        svc.health_cmd.as_deref(),
        None | Some(maurice_core::HEALTH_CMD_NONE)
    )
}

/// Whether a changed unit of `svc` waits for the next run instead of being written
/// now: an installed job's container unit is the one its last run used, which is how a
/// deploy tells that the job's definition changed since (see
/// [`maurice_core::deps::job_decision`]). A job that was never installed gets its unit
/// at once; it has not run, so it runs on its next deploy either way.
pub(crate) fn job_unit_held_back(
    svc: &maurice_core::Service,
    file_name: &str,
    installed: bool,
) -> bool {
    svc.kind == maurice_core::ServiceKind::Job && installed && file_name.ends_with(".container")
}

/// Why a deploy of `svc` runs even when its unit is unchanged and up (see
/// [`crate::deploy_plan::Observed::must_run`]).
pub(crate) fn must_run(
    svc: &maurice_core::Service,
    steps: &[crate::deploy_deps::DependencyStep],
) -> Option<&'static str> {
    if svc.kind == maurice_core::ServiceKind::Job {
        Some("it is a job: every deploy runs it")
    } else if steps
        .iter()
        .any(|s| matches!(s, crate::deploy_deps::DependencyStep::RunJob { .. }))
    {
        Some("job steps run first")
    } else {
        None
    }
}

/// A service on the host, next to the units a deploy would install.
pub(crate) struct HostView {
    /// Rendered units that differ from the installed files: (file name, diff).
    pub differing: Vec<(String, String)>,
    pub status: maurice_agent::UnitStatus,
    /// Podman's health status, read only for a running unit with a health check.
    pub health: Option<String>,
}

impl HostView {
    pub fn observed<'a>(
        &'a self,
        health_checked: bool,
        image_rebuilt: bool,
        must_run: Option<&'a str>,
    ) -> crate::deploy_plan::Observed<'a> {
        crate::deploy_plan::Observed {
            units_identical: self.differing.is_empty(),
            active_state: &self.status.active_state,
            health_checked,
            health: self.health.as_deref(),
            image_rebuilt,
            must_run,
        }
    }
}

pub(crate) async fn observe_host(
    state: &State,
    user: &UserRef,
    units: &[UnitText],
    unit: &str,
    stem: &str,
    health_checked: bool,
) -> anyhow::Result<HostView> {
    let mut differing = Vec::new();
    for u in units {
        let on_disk = state.agent.read_unit(user, &u.file_name).await?;
        if on_disk.as_deref() != Some(u.content.as_str()) {
            differing.push((
                u.file_name.clone(),
                unit_diff(on_disk.as_deref(), &u.content),
            ));
        }
    }
    let status = state
        .agent
        .unit_status(user, unit)
        .await
        .unwrap_or_else(|_| maurice_agent::UnitStatus {
            unit: unit.to_string(),
            active_state: "unknown".into(),
            sub_state: "unknown".into(),
            since_unix: None,
            n_restarts: None,
        });
    let health = if health_checked && status.active_state == "active" {
        state
            .agent
            .container_health(user, stem)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    Ok(HostView {
        differing,
        status,
        health,
    })
}

/// The plan lines of a deploy's runtime decision.
fn deploy_changes(
    d: &crate::deploy_plan::Decision,
    host: &HostView,
    ws: &WorkspaceRow,
    t: &Target,
    image: &str,
    is_job: bool,
) -> Vec<StoredChange> {
    use crate::deploy_plan::Runtime;
    let job = if is_job {
        " (job: runs to completion)"
    } else {
        ""
    };
    let line = |kind: &str, target: String, diff: String| StoredChange {
        kind: kind.into(),
        target,
        diff,
        destructive: false,
    };
    let mut out = Vec::new();
    if d.write_units {
        for (file, diff) in &host.differing {
            out.push(line(
                "write_unit",
                format!("{}/{file}", ws.unix_user),
                diff.clone(),
            ));
        }
    }
    match &d.runtime {
        Runtime::UpToDate => out.push(line(
            "unchanged",
            format!(
                "{}/{}: up to date, nothing to do ({} runs {image}; restart it anyway with `marik service restart {}/{}/{}`)",
                t.env,
                t.full.service.name,
                t.unit,
                ws.name,
                t.env,
                t.full.service.name
            ),
            String::new(),
        )),
        Runtime::Start(why) => out.push(line(
            "start_unit",
            format!("{}{job} ← {image} ({why})", t.unit),
            String::new(),
        )),
        Runtime::Restart(why) => out.push(line(
            "restart_unit",
            format!("{}{job} ← {image} ({why})", t.unit),
            String::new(),
        )),
    }
    out
}

/// A reference inside one environment, as written into a unit: plain text, or the name
/// of the podman secret that carries a credential-bearing value (see
/// [`maurice_core::refs`] and [`sync_ref_secrets`]).
fn resolve_ref(
    ws: &maurice_core::Workspace,
    env: CoreEnv,
    r: &str,
) -> Option<maurice_core::refs::RefValue> {
    maurice_core::refs::resolve_for_unit(ws, env, r)
}

/// Create or replace the podman secrets behind the credential-bearing references of
/// the given services (`ref-<env>-<service>-<field>`). The values are composed here,
/// from the decrypted workspace secrets, and go to podman on stdin: they are never
/// stored, rendered into a unit or shown in a plan. Returns the secret names written.
pub(crate) async fn sync_ref_secrets(
    state: &State,
    loaded: &Loaded,
    targets: &[(CoreEnv, String)],
) -> anyhow::Result<Vec<String>> {
    let core = loaded.core();
    let mut written = Vec::new();
    // Podman name → plaintext, read lazily.
    let mut cache: HashMap<String, Option<String>> = HashMap::new();
    for (env, svc_name) in targets {
        let Some(svc) = core
            .environment(*env)
            .and_then(|e| e.services().find(|s| &s.name == svc_name))
        else {
            continue;
        };
        for e in &svc.env {
            // A sensitive template is composed the same way, into a secret of its own.
            let (r, resolved, name) = match &e.value {
                maurice_core::EnvValue::Ref(r) => {
                    let Some(resolved) = maurice_core::refs::resolve(&core, *env, r) else {
                        continue;
                    };
                    let Some((target, field)) = maurice_core::validate::parse_ref(r) else {
                        continue;
                    };
                    (
                        r,
                        resolved,
                        maurice_core::refs::ref_secret_name(*env, target, field),
                    )
                }
                maurice_core::EnvValue::Template(t) => {
                    use maurice_core::template;
                    let cx = template::Context::env_value(&core, *env, svc_name);
                    let Ok(resolved) = template::resolve(&cx, t) else {
                        continue;
                    };
                    (
                        t,
                        resolved,
                        template::template_secret_name(*env, svc_name, &e.key),
                    )
                }
                _ => continue,
            };
            if resolved.plain().is_some() {
                continue;
            }
            if written.contains(&name) {
                continue;
            }
            for podman in resolved.secret_names() {
                if !cache.contains_key(podman) {
                    let v = read_secret_by_podman_name(state, loaded, podman).await?;
                    cache.insert(podman.to_string(), v);
                }
            }
            let value = resolved
                .compose(&|n| cache.get(n).cloned().flatten())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{env}/{svc_name} env {}: a secret behind {r} is not set",
                        e.key
                    )
                })?;
            maurice_agent::host::validate_secret_name(&name)
                .map_err(|_| anyhow::anyhow!("{r}: secret name {name} is too long"))?;
            state
                .agent
                .set_secret(&loaded.user, &name, value.as_bytes())
                .await?;
            written.push(name);
        }
    }
    Ok(written)
}

/// Latest value of the workspace secret that podman knows as `podman_name`.
async fn read_secret_by_podman_name(
    state: &State,
    loaded: &Loaded,
    podman_name: &str,
) -> anyhow::Result<Option<String>> {
    let env_name = |id: Option<Uuid>| id.and_then(|id| loaded.environment_name(id));
    let Some(id) = loaded
        .secret_ids
        .iter()
        .find(|((env_id, name), _)| podman_secret_name(env_name(*env_id), name) == podman_name)
        .map(|(_, id)| *id)
    else {
        return Ok(None);
    };
    let Some(row) = state.store.get_secret(id).await? else {
        return Ok(None);
    };
    let plain = state.master_key.open(&row.encrypted_value)?;
    Ok(Some(String::from_utf8(plain).map_err(|_| {
        anyhow::anyhow!("secret {podman_name} is not UTF-8 text")
    })?))
}

/// Image a service runs: its reference, or a placeholder tag for build sources that
/// the first deploy replaces with the built image.
fn image_of(svc: &maurice_core::Service, ws_name: &str, project: &str) -> String {
    match &svc.source {
        maurice_core::Source::Image { reference } => reference.clone(),
        maurice_core::Source::Build { .. } => {
            format!(
                "{}:pending",
                crate::build_plan::build_image_name(ws_name, project, &svc.name)
            )
        }
    }
}

/// Image and version label an upsert renders. A built service that has been
/// deployed keeps the image of its last deployment: the placeholder tag would point
/// the unit (and the edge, which routes by container name) at an image that does not
/// exist, so changing e.g. a health check would take the service down until the next
/// deploy rebuilt it. The next deploy builds and switches the image as before. Images
/// tagged before change detection (`localhost/<ws>/<env>/<svc>:<sha>`) count as well.
pub(crate) fn upsert_image(
    svc: &maurice_core::Service,
    ws_name: &str,
    project: &str,
    last: Option<&DeploymentRow>,
) -> (String, String) {
    if let (maurice_core::Source::Build { .. }, Some(d)) = (&svc.source, last)
        && crate::build_plan::is_built_image_of(&d.image_digest, ws_name, &svc.name)
    {
        let version = maurice_quadlet::image_version(&d.image_digest);
        return (d.image_digest.clone(), version);
    }
    let image = image_of(svc, ws_name, project);
    let version = maurice_quadlet::image_version(&image);
    (image, version)
}

/// Workspace without its services: enough to render network units.
fn core_workspace_shell(ws: &WorkspaceRow) -> maurice_core::Workspace {
    maurice_core::Workspace {
        name: ws.name.clone(),
        unix_user: ws.unix_user.clone(),
        uid: ws.uid as u32,
        subuid_start: ws.subuid_start as u32,
        subuid_len: ws.subuid_len as u32,
        home: ws.home.clone(),
        cpu_slice: ws.cpu_slice.clone(),
        port_block: model_map::port_block_of(ws),
        environments: vec![],
    }
}

/// Parse and de-duplicate requested environments; empty means dev and prod.
fn requested_environments(envs: &[buffa::EnumValue<Env>]) -> Result<Vec<CoreEnv>, ConnectError> {
    if envs.is_empty() {
        return Ok(vec![CoreEnv::Dev, CoreEnv::Prod]);
    }
    let mut out: Vec<CoreEnv> = Vec::new();
    for e in envs {
        let name = env_required(*e)?;
        let env = core_env(name)?;
        if !out.contains(&env) {
            out.push(env);
        }
    }
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// Workspaces
// ---------------------------------------------------------------------------

pub struct WorkspacesSvc {
    pub state: Arc<State>,
}

#[allow(refining_impl_trait)]
impl Workspaces for WorkspacesSvc {
    async fn list(
        &self,
        ctx: RequestContext,
        _req: ServiceRequest<'_, ListWorkspacesRequest>,
    ) -> ServiceResult<ListWorkspacesResponse> {
        let p = self.state.require(&ctx, Need::read()).await?;
        let rows = self.state.store.list_workspaces().await.map_err(internal)?;
        let mut out = Vec::with_capacity(rows.len());
        for w in rows.iter().filter(|w| p.can_see(w.id)) {
            let envs = self
                .state
                .store
                .list_environments(w.id)
                .await
                .map_err(internal)?;
            out.push(workspace_to_proto(w, &envs));
        }
        Response::ok(ListWorkspacesResponse {
            workspaces: out,
            ..Default::default()
        })
    }

    async fn get(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetWorkspaceRequest>,
    ) -> ServiceResult<Workspace> {
        let id = parse_uuid(req.id, "workspace")?;
        self.state.require(&ctx, Need::read().workspace(id)).await?;
        match self.state.store.get_workspace(id).await.map_err(internal)? {
            Some(w) => {
                let envs = self
                    .state
                    .store
                    .list_environments(w.id)
                    .await
                    .map_err(internal)?;
                Response::ok(workspace_to_proto(&w, &envs))
            }
            None => Err(not_found("workspace", req.id)),
        }
    }

    async fn get_ports(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetPortsRequest>,
    ) -> ServiceResult<WorkspacePorts> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let block = model_map::port_block_of(&loaded.ws);
        let mut used: Vec<UsedPort> = Vec::new();
        for s in &loaded.services {
            for p in s.ports.iter().filter(|p| p.published) {
                used.push(UsedPort {
                    host_ip: p.host_ip.clone().unwrap_or_default(),
                    host_port: p.host_port.unwrap_or(0) as u32,
                    environment: env_to_proto(&s.environment).into(),
                    service: s.service.name.clone(),
                    ..Default::default()
                });
            }
            for (r, _) in &s.routes {
                used.push(UsedPort {
                    host_ip: "127.0.0.1".into(),
                    host_port: r.block_port as u32,
                    environment: env_to_proto(&s.environment).into(),
                    service: format!("{} (edge route)", s.service.name),
                    ..Default::default()
                });
            }
        }
        used.push(UsedPort {
            host_ip: "127.0.0.1".into(),
            host_port: block.edge_port() as u32,
            service: "workspace edge".into(),
            ..Default::default()
        });
        used.sort_by_key(|u| u.host_port);
        let taken: std::collections::HashSet<u32> = used.iter().map(|u| u.host_port).collect();
        let next_free = block
            .usable()
            .map(u32::from)
            .find(|p| !taken.contains(p))
            .unwrap_or(0);
        Response::ok(WorkspacePorts {
            block_start: block.start as u32,
            block_size: block.size as u32,
            used,
            next_free,
            ..Default::default()
        })
    }

    async fn plan_add_environment(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanAddEnvironmentRequest>,
    ) -> ServiceResult<Plan> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let p = self
            .state
            .require(&ctx, Need::plan().admin().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let name = env_required(req.environment)?;
        let env = core_env(name)?;
        let mut findings = Vec::new();
        if loaded.environment(name).is_some() {
            findings.push(StoredFinding {
                severity: "error".into(),
                code: "environment.exists".into(),
                message: format!(
                    "workspace '{}' already has a {name} environment",
                    loaded.ws.name
                ),
                target: format!("environment:{name}"),
            });
        }
        let net = maurice_quadlet::render_network(&core_workspace_shell(&loaded.ws), env);
        let changes = vec![StoredChange {
            kind: "write_unit".into(),
            target: format!("{}/{}", loaded.ws.unix_user, net.file_name),
            diff: unit_diff(None, &net.content),
            destructive: false,
        }];
        let payload = PlanPayload::AddEnvironment {
            workspace_id: wid,
            environment: name.into(),
        };
        Response::ok(store_plan(&self.state, &p, wid, payload, changes, findings).await?)
    }

    async fn plan_create(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanCreateWorkspaceRequest>,
    ) -> ServiceResult<Plan> {
        let p = self.state.require(&ctx, Need::plan().admin()).await?;
        let name = req.name.to_string();
        let environments = requested_environments(&req.environments)?;
        let mut findings = Vec::new();
        if !maurice_core::validate::is_dns_label(&name) || name.len() > 28 {
            findings.push(StoredFinding {
                severity: "error".into(),
                code: "workspace.invalid_name".into(),
                message:
                    "workspace name must be lowercase letters, digits and dashes, at most 28 chars"
                        .into(),
                target: format!("workspace:{name}"),
            });
        }
        if self
            .state
            .store
            .get_workspace_by_name(&name)
            .await
            .map_err(internal)?
            .is_some()
        {
            findings.push(StoredFinding {
                severity: "error".into(),
                code: "workspace.exists".into(),
                message: format!("workspace '{name}' already exists"),
                target: format!("workspace:{name}"),
            });
        }
        let subuid_len = 65536;
        let subuid_start = self
            .state
            .store
            .next_subuid_start(subuid_len as i64)
            .await
            .map_err(internal)?;
        let unix_user = format!("ws-{name}");
        let home = format!("{}/{name}", self.state.home_root);
        // Port block: the requested size from the host range, first free aligned slot.
        let block_size = if req.port_block_size == 0 {
            maurice_core::PortBlock::DEFAULT_SIZE
        } else {
            u16::try_from(req.port_block_size)
                .ok()
                .filter(|s| maurice_core::PortBlock::SIZES.contains(s))
                .ok_or_else(|| invalid("port_block_size must be 100, 500 or 1000"))?
        };
        let held = self
            .state
            .store
            .list_port_blocks()
            .await
            .map_err(internal)?;
        let (range_start, range_end) = self.state.port_range;
        let block_start = maurice_db::next_port_block(
            &held,
            (range_start as i32, range_end as i32),
            block_size as i32,
        );
        if block_start.is_none() {
            findings.push(StoredFinding {
                severity: "error".into(),
                code: "ports.exhausted".into(),
                message: format!(
                    "no free block of {block_size} ports left in {range_start}-{range_end}; free a workspace or widen MAURICE_PORT_RANGE"
                ),
                target: format!("workspace:{name}"),
            });
        }
        let port_block = maurice_core::PortBlock {
            start: block_start.unwrap_or(0) as u16,
            size: block_size,
        };
        let mut changes = vec![StoredChange {
            kind: "create_user".into(),
            target: format!(
                "{unix_user} (uid auto, subuid {subuid_start}+{subuid_len}, ports {port_block}, home {home})"
            ),
            diff: String::new(),
            destructive: false,
        }];
        let shell = maurice_core::Workspace {
            name: name.clone(),
            unix_user: unix_user.clone(),
            uid: 0,
            subuid_start: subuid_start as u32,
            subuid_len: subuid_len as u32,
            home: home.clone(),
            cpu_slice: None,
            port_block,
            environments: vec![],
        };
        for env in &environments {
            let net = maurice_quadlet::render_network(&shell, *env);
            changes.push(StoredChange {
                kind: "write_unit".into(),
                target: format!("{unix_user}/{}", net.file_name),
                diff: unit_diff(None, &net.content),
                destructive: false,
            });
        }
        let payload = PlanPayload::CreateWorkspace {
            name,
            environments: environments.iter().map(|e| e.to_string()).collect(),
            unix_user,
            home,
            subuid_start,
            subuid_len,
            port_block_start: port_block.start as i32,
            port_block_size: port_block.size as i32,
        };
        Response::ok(store_plan(&self.state, &p, Uuid::nil(), payload, changes, findings).await?)
    }

    async fn plan_delete(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanDeleteWorkspaceRequest>,
    ) -> ServiceResult<Plan> {
        let id = parse_uuid(req.id, "workspace")?;
        let p = self
            .state
            .require(&ctx, Need::plan().admin().workspace(id))
            .await?;
        let Some(w) = self.state.store.get_workspace(id).await.map_err(internal)? else {
            return Err(not_found("workspace", req.id));
        };
        let changes = vec![StoredChange {
            kind: "delete_user".into(),
            target: format!(
                "{}{}",
                w.unix_user,
                if req.purge {
                    " (purge home, containers, volumes)"
                } else {
                    ""
                }
            ),
            diff: String::new(),
            destructive: true,
        }];
        let payload = PlanPayload::DeleteWorkspace {
            workspace_id: w.id,
            unix_user: w.unix_user.clone(),
            uid: w.uid,
            purge: req.purge,
        };
        Response::ok(store_plan(&self.state, &p, w.id, payload, changes, vec![]).await?)
    }
}

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

pub struct ServicesSvc {
    pub state: Arc<State>,
}

/// A service row with the names the handlers address it by on the host.
struct Target {
    full: maurice_db::ServiceFull,
    env: CoreEnv,
    /// `prod-web`
    stem: String,
    /// `prod-web.service`
    unit: String,
}

impl ServicesSvc {
    async fn service_and_workspace(&self, id: &str) -> Result<(Target, Loaded), ConnectError> {
        let sid = parse_uuid(id, "service")?;
        let Some(full) = self.state.store.get_service(sid).await.map_err(internal)? else {
            return Err(not_found("service", id));
        };
        let loaded = load(&self.state, full.project.workspace_id).await?;
        let env = core_env(&full.environment)?;
        let stem = maurice_quadlet::unit_stem(env, &full.service.name);
        let unit = format!("{stem}.service");
        Ok((
            Target {
                full,
                env,
                stem,
                unit,
            },
            loaded,
        ))
    }
}

#[allow(refining_impl_trait)]
impl Services for ServicesSvc {
    async fn get_status(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetStatusRequest>,
    ) -> ServiceResult<ServiceStatus> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        self.state
            .require(&ctx, Need::read().workspace(loaded.ws.id))
            .await?;
        let st = self
            .state
            .agent
            .unit_status(&loaded.user, &t.unit)
            .await
            .map_err(internal)?;
        let dep = self
            .state
            .store
            .latest_deployment(t.full.service.id)
            .await
            .map_err(internal)?;
        // Only worth a podman call when something runs; a failing read is not fatal.
        let health = if st.active_state == "active" || st.active_state == "activating" {
            self.state
                .agent
                .container_health(&loaded.user, &t.stem)
                .await
                .unwrap_or_else(|e| {
                    tracing::debug!(error = %e, "container health");
                    None
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        Response::ok(ServiceStatus {
            health,
            service_id: t.full.service.id.to_string(),
            active_state: st.active_state,
            sub_state: st.sub_state,
            since: match st.since_unix {
                Some(t) => buffa_types::Timestamp {
                    seconds: t as i64,
                    nanos: 0,
                    ..Default::default()
                }
                .into(),
                None => buffa::MessageField::none(),
            },
            deployment_id: dep.as_ref().map(|d| d.id.to_string()).unwrap_or_default(),
            image: dep.map(|d| d.image_digest).unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn list(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListServicesRequest>,
    ) -> ServiceResult<ListServicesResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let name = loaded.secret_name();
        let only = env_from_proto(req.environment);
        Response::ok(ListServicesResponse {
            services: loaded
                .services
                .iter()
                .filter(|s| only.is_none_or(|e| s.environment == e))
                .map(|s| model_map::service_to_proto(s, &name))
                .collect(),
            ..Default::default()
        })
    }

    async fn get(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetServiceRequest>,
    ) -> ServiceResult<Service> {
        let (t, loaded) = self.service_and_workspace(req.id).await?;
        self.state
            .require(&ctx, Need::read().workspace(loaded.ws.id))
            .await?;
        Response::ok(model_map::service_to_proto(&t.full, &loaded.secret_name()))
    }

    async fn get_unit(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetUnitRequest>,
    ) -> ServiceResult<UnitFile> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        self.state
            .require(&ctx, Need::read().workspace(loaded.ws.id))
            .await?;
        let file_name = format!("{}.container", t.stem);
        let content = self
            .state
            .agent
            .read_unit(&loaded.user, &file_name)
            .await
            .map_err(internal)?
            .unwrap_or_default();
        let deployment_id = self
            .state
            .store
            .latest_deployment(t.full.service.id)
            .await
            .map_err(internal)?
            .map(|d| d.id.to_string())
            .unwrap_or_default();
        Response::ok(UnitFile {
            path: format!("{}/.config/containers/systemd/{file_name}", loaded.ws.home),
            content,
            deployment_id,
            ..Default::default()
        })
    }

    async fn logs(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, LogsRequest>,
    ) -> ServiceResult<ServiceStream<LogLine>> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        self.state
            .require(&ctx, Need::read().workspace(loaded.ws.id))
            .await?;
        let unit = t.unit;
        let tail = if req.tail == 0 { 200 } else { req.tail };
        let since = Some(loaded.ws.created_at.unix_timestamp() as u64);
        let agent = self.state.agent.clone();
        let user = loaded.user.clone();
        let follow = req.follow;
        let first = agent
            .read_journal(&user, &unit, tail, since, None)
            .await
            .map_err(internal)?;
        let to_line = {
            let unit = unit.clone();
            move |l: maurice_agent::JournalLine| LogLine {
                time: buffa_types::Timestamp {
                    seconds: (l.realtime_usec / 1_000_000) as i64,
                    nanos: ((l.realtime_usec % 1_000_000) * 1000) as i32,
                    ..Default::default()
                }
                .into(),
                unit: unit.clone(),
                message: l.message,
                priority: l.priority as u32,
                ..Default::default()
            }
        };
        let last_cursor = first.last().map(|l| l.cursor.clone());
        let initial: Vec<LogLine> = first.into_iter().map(&to_line).collect();
        if !follow {
            return Response::stream_ok(futures::stream::iter(initial.into_iter().map(Ok)));
        }
        // Follow: poll the journal after the last cursor until the client goes away
        // (dropping the stream stops the loop).
        let polled = futures::stream::unfold(
            (last_cursor, agent, user, unit, to_line),
            |(cursor, agent, user, unit, to_line)| async move {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                let lines = match agent
                    .read_journal(&user, &unit, 500, None, cursor.as_deref())
                    .await
                {
                    Ok(l) => l,
                    Err(e) => {
                        return Some((
                            vec![Err(ConnectError::new(ErrorCode::Internal, e.to_string()))],
                            (cursor, agent, user, unit, to_line),
                        ));
                    }
                };
                let next = lines.last().map(|l| l.cursor.clone()).or(cursor);
                let out: Vec<Result<LogLine, ConnectError>> =
                    lines.into_iter().map(|l| Ok(to_line(l))).collect();
                Some((out, (next, agent, user, unit, to_line)))
            },
        )
        .flat_map(futures::stream::iter);
        Response::stream_ok(futures::stream::iter(initial.into_iter().map(Ok)).chain(polled))
    }

    async fn stats(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, StatsRequest>,
    ) -> ServiceResult<ServiceStream<StatsSample>> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        self.state
            .require(&ctx, Need::read().workspace(loaded.ws.id))
            .await?;
        let agent = self.state.agent.clone();
        let user = loaded.user.clone();
        let name = t.stem;
        // One sample every two seconds until the client disconnects.
        // CPU is derived from consecutive cpu_time samples: podman's one-shot percentage is
        // averaged since the container started and would draw a flat line.
        let stream = futures::stream::unfold(
            (agent, user, name, true, None::<(f64, std::time::Instant)>),
            |(agent, user, name, first, prev)| async move {
                if !first {
                    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
                }
                let now = std::time::Instant::now();
                let mut next_prev = None;
                let sample = match agent.container_stats(&user, &name).await {
                    Ok(Some(st)) => {
                        let cores = match prev {
                            Some((t0, i0)) if now > i0 && st.cpu_time_secs >= t0 => {
                                (st.cpu_time_secs - t0) / (now - i0).as_secs_f64()
                            }
                            _ => st.cpu_percent / 100.0,
                        };
                        next_prev = Some((st.cpu_time_secs, now));
                        Ok(StatsSample {
                            time: buffa_types::Timestamp {
                                seconds: OffsetDateTime::now_utc().unix_timestamp(),
                                nanos: 0,
                                ..Default::default()
                            }
                            .into(),
                            cpu_cores: cores,
                            memory_bytes: st.mem_bytes,
                            net_rx_bytes: st.net_rx_bytes,
                            net_tx_bytes: st.net_tx_bytes,
                            ..Default::default()
                        })
                    }
                    // Not running: an empty sample keeps the stream alive so the UI can show "stopped".
                    Ok(None) => Ok(StatsSample {
                        time: buffa_types::Timestamp {
                            seconds: OffsetDateTime::now_utc().unix_timestamp(),
                            nanos: 0,
                            ..Default::default()
                        }
                        .into(),
                        ..Default::default()
                    }),
                    Err(e) => Err(ConnectError::new(ErrorCode::Internal, e.to_string())),
                };
                Some((sample, (agent, user, name, false, next_prev)))
            },
        );
        Response::stream_ok(stream)
    }

    async fn plan_upsert(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanUpsertServiceRequest>,
    ) -> ServiceResult<Plan> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let p = self
            .state
            .require(&ctx, Need::plan().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let owned: PlanUpsertServiceRequest = req.to_owned_message();
        let Some(svc) = owned.service.into_option() else {
            return Err(invalid("service is required"));
        };
        // Empty: keep an existing service's project, `default` for a new one.
        let requested_project = (!req.project.is_empty()).then(|| req.project.to_string());
        if requested_project
            .as_deref()
            .is_some_and(|p| !maurice_core::validate::is_dns_label(p))
        {
            return Err(invalid("project must be a DNS label"));
        }
        // Environment: the request, the definition, or the one an existing service of
        // this name lives in when that is unambiguous.
        let env_name = match env_from_proto(req.environment).or(env_from_proto(svc.environment)) {
            Some(e) => e.to_string(),
            None => {
                let mut homes: Vec<&str> = loaded
                    .services
                    .iter()
                    .filter(|s| s.service.name == svc.name)
                    .map(|s| s.environment.as_str())
                    .collect();
                homes.dedup();
                match homes.as_slice() {
                    [one] => one.to_string(),
                    [] => return Err(invalid("environment is required for a new service")),
                    _ => {
                        return Err(invalid(format!(
                            "service '{}' exists in several environments; say which one",
                            svc.name
                        )));
                    }
                }
            }
        };
        let env = core_env(&env_name)?;
        auth::authorize(&p, &Need::plan().env(env).workspace(wid))?;
        let Some(env_row) = loaded.environment(&env_name) else {
            return Err(invalid(format!(
                "workspace '{}' has no {env_name} environment; add it first",
                loaded.ws.name
            )));
        };
        let environment_id = env_row.id;
        // An existing service with this name in this environment keeps its id so the
        // upsert replaces it.
        let existing = loaded
            .services
            .iter()
            .find(|s| s.service.name == svc.name && s.service.environment_id == environment_id);
        let service_id = existing.map(|s| s.service.id).unwrap_or_else(Uuid::now_v7);
        let project_name = requested_project
            .clone()
            .or_else(|| existing.map(|s| s.project.name.clone()))
            .unwrap_or_else(|| "default".to_string());
        // A different project for an existing service moves it there (units, volumes and
        // data stay: they are named after the environment and the service).
        let moved_from = existing
            .filter(|s| s.project.name != project_name)
            .map(|s| s.project.name.clone());
        let project_id = match existing {
            Some(s) if moved_from.is_none() => s.project.id,
            _ => loaded
                .projects
                .iter()
                .find(|p| p.name == project_name)
                .map(|p| p.id)
                .unwrap_or_else(Uuid::now_v7),
        };
        let secret_ids = |n: &str| loaded.secret_id(environment_id, n);
        let (mut row, ports, env_vars) = model_map::service_from_proto(
            &svc,
            service_id,
            environment_id,
            project_id,
            &secret_ids,
        )
        .map_err(|e| invalid(e.to_string()))?;
        if let Some(e) = existing {
            row.created_at = e.service.created_at;
        }
        // Dependencies resolve within the environment; unknown names stay in the model
        // below so the validator reports them.
        let same_env_id = |n: &str| {
            loaded
                .services
                .iter()
                .find(|s| s.service.name == n && s.service.environment_id == environment_id)
                .map(|s| s.service.id)
        };
        let depends_on = model_map::deps_from_proto(&svc, service_id, &same_env_id)
            .map_err(|e| invalid(e.to_string()))?;
        // No volumes in the request keeps an existing service's volumes, so a client that
        // does not know about them cannot unmount a database's data by omission.
        let volumes = match model_map::volumes_from_proto(&svc, service_id)
            .map_err(|e| invalid(e.to_string()))?
        {
            v if v.is_empty() && existing.is_some() => None,
            v => Some(v),
        };
        // Store only what the operator set: the default for well-known images is
        // computed at render time. A value equal to a default that older versions
        // stored (a client may round-trip it) counts as unset.
        if row
            .health_cmd
            .as_deref()
            .is_some_and(maurice_core::refs::is_legacy_default_health_cmd)
        {
            row.health_cmd = None;
        }

        // Validate the workspace as it would be after the change.
        let mut core = loaded.core();
        let new_full = maurice_db::ServiceFull {
            service: row.clone(),
            project: maurice_db::ProjectRow {
                id: project_id,
                workspace_id: wid,
                name: project_name.clone(),
                git_repo: None,
                git_ref: "main".into(),
                git_key_secret_id: None,
            },
            environment: env_name.clone(),
            ports: ports.clone(),
            env: env_vars.clone(),
            routes: existing.map(|e| e.routes.clone()).unwrap_or_default(),
            depends_on: depends_on.clone(),
            volumes: match (&volumes, existing) {
                (Some(v), _) => v.clone(),
                (None, Some(e)) => e.volumes.clone(),
                (None, None) => vec![],
            },
        };
        let mut core_svc = model_map::service_to_core(&new_full, &loaded.secret_podman_name());
        core_svc.depends_on = model_map::deps_to_core(&svc);
        let core_env_model = match core.environments.iter_mut().find(|e| e.env == env) {
            Some(e) => e,
            None => {
                core.environments.push(maurice_core::Environment {
                    env,
                    bindings: Default::default(),
                    projects: vec![],
                });
                core.environments.last_mut().expect("just pushed")
            }
        };
        for p in &mut core_env_model.projects {
            p.services.retain(|s| s.name != core_svc.name);
        }
        match core_env_model
            .projects
            .iter_mut()
            .find(|p| p.name == project_name)
        {
            Some(p) => p.services.push(core_svc.clone()),
            None => core_env_model.projects.push(maurice_core::Project {
                name: project_name.clone(),
                git_repo: None,
                services: vec![core_svc.clone()],
            }),
        }
        // Only findings about this service (or host ports) block its plan; problems of
        // other services are theirs to fix and must not wedge the whole workspace.
        let svc_tag = format!(":{}", row.name);
        let who = format!("'{env}/{}'", row.name);
        let findings: Vec<StoredFinding> = maurice_core::validate_workspace(&core)
            .iter()
            .filter(|f| {
                f.target == format!("service:{}", row.name)
                    || f.target.starts_with(&format!("env:{}/", row.name))
                    || f.target.starts_with(&format!("port:{}/", row.name))
                    || f.code == "port.conflict"
                    || (f.code.starts_with("port.") && f.message.contains(&who))
                    || f.target.ends_with(&svc_tag)
            })
            .map(StoredFinding::from)
            .collect();

        // Host ports are global: refuse bindings already published by another service anywhere.
        let mut findings = findings;
        // A volume left out is unmounted, never deleted.
        if let Some(e) = existing {
            let old = model_map::service_to_core(e, &loaded.secret_podman_name());
            findings.extend(
                maurice_core::hardening::volume_changes(
                    env,
                    &row.name,
                    &old.volumes,
                    &core_svc.volumes,
                )
                .iter()
                .map(StoredFinding::from),
            );
        }
        for pr in self
            .state
            .store
            .list_published_ports()
            .await
            .map_err(internal)?
        {
            // Conflicts inside this workspace are the validator's findings above.
            if pr.workspace == loaded.ws.name {
                continue;
            }
            for mine in ports.iter().filter(|p| p.published) {
                if mine.host_ip == pr.host_ip && mine.host_port == pr.host_port {
                    let bind = format!(
                        "{}:{}",
                        pr.host_ip.clone().unwrap_or_default(),
                        pr.host_port.unwrap_or(0)
                    );
                    findings.push(StoredFinding {
                        severity: "error".into(),
                        code: "port.conflict".into(),
                        message: format!(
                            "{bind} is already published by {}/{}/{}",
                            pr.workspace, pr.environment, pr.service
                        ),
                        target: format!("port:{bind}"),
                    });
                }
            }
        }

        // Render and diff against disk.
        let stem = maurice_quadlet::unit_stem(env, &row.name);
        let unit = format!("{stem}.service");
        let last_deployment = match existing {
            Some(e) => self
                .state
                .store
                .latest_deployment(e.service.id)
                .await
                .map_err(internal)?,
            None => None,
        };
        let (image, version) = upsert_image(
            &core_svc,
            &core.name,
            &project_name,
            last_deployment.as_ref(),
        );
        let deployed = match existing {
            Some(_) => {
                let active = self
                    .state
                    .agent
                    .unit_status(&loaded.user, &unit)
                    .await
                    .map(|s| s.active_state == "active")
                    .unwrap_or(false);
                active || last_deployment.is_some()
            }
            None => false,
        };
        // With validation errors the plan cannot be applied anyway; an unresolved
        // reference is then reported as a finding, not as a request error.
        let mut units = match render_units(&core, env, &core_svc, &image, &version, deployed) {
            Ok(units) => units,
            Err(_) if findings.iter().any(|f| f.severity == "error") => vec![],
            Err(e) => return Err(e),
        };
        let mut changes = Vec::new();
        let mut held_back = Vec::new();
        for u in &units {
            let on_disk = self
                .state
                .agent
                .read_unit(&loaded.user, &u.file_name)
                .await
                .map_err(internal)?;
            let diff = unit_diff(on_disk.as_deref(), &u.content);
            if diff.is_empty() {
                continue;
            }
            if job_unit_held_back(&core_svc, &u.file_name, on_disk.is_some()) {
                changes.push(StoredChange {
                    kind: "unchanged".into(),
                    target: format!(
                        "{}/{} (job: the new unit is written when it next runs, on `marik service deploy {}`)",
                        loaded.ws.unix_user, u.file_name, row.name
                    ),
                    diff,
                    destructive: false,
                });
                held_back.push(u.file_name.clone());
                continue;
            }
            changes.push(StoredChange {
                kind: "write_unit".into(),
                target: format!("{}/{}", loaded.ws.unix_user, u.file_name),
                diff,
                destructive: false,
            });
        }
        units.retain(|u| !held_back.contains(&u.file_name));
        if let Some(from) = &moved_from {
            changes.push(StoredChange {
                kind: "move_service".into(),
                target: format!("{}: project {from} → {project_name}", row.name),
                diff: String::new(),
                destructive: false,
            });
        }
        // A job is not restarted by a definition change: it runs on its next deploy.
        let running = existing.is_some()
            && core_svc.kind != maurice_core::ServiceKind::Job
            && self
                .state
                .agent
                .unit_status(&loaded.user, &unit)
                .await
                .map(|s| s.active_state == "active")
                .unwrap_or(false);
        if running && changes.iter().any(|c| c.kind == "write_unit") {
            changes.push(StoredChange {
                kind: "restart_unit".into(),
                target: unit.clone(),
                diff: String::new(),
                destructive: false,
            });
        }
        if changes.is_empty() {
            changes.push(StoredChange {
                kind: "write_unit".into(),
                target: format!("{} (definition only, units unchanged)", row.name),
                diff: String::new(),
                destructive: false,
            });
        }
        let payload = PlanPayload::UpsertService {
            workspace_id: wid,
            environment_id,
            environment: env_name,
            project_id,
            project_name,
            service: Box::new(row),
            ports,
            env: env_vars,
            units,
            // Restart only what the plan shows: a definition-only change (or a move to
            // another project) leaves the running container alone.
            running_unit: changes
                .iter()
                .any(|c| c.kind == "restart_unit")
                .then_some(unit),
            depends_on,
            volumes,
        };
        Response::ok(store_plan(&self.state, &p, wid, payload, changes, findings).await?)
    }

    async fn plan_deploy(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanDeployRequest>,
    ) -> ServiceResult<Plan> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        let p = self
            .state
            .require(&ctx, Need::plan().env(t.env).workspace(loaded.ws.id))
            .await?;
        let full = &t.full;
        let core = loaded.core();
        let core_svc = core
            .environment(t.env)
            .and_then(|e| e.services().find(|s| s.name == full.service.name))
            .ok_or_else(|| internal("service missing from model"))?;
        let mut findings: Vec<StoredFinding> = maurice_core::validate_workspace(&core)
            .iter()
            .map(StoredFinding::from)
            .collect();
        let unit = t.unit.clone();
        let mut changes = Vec::new();
        let mut build = None;
        // False when the image cannot be known (no repository, inputs that do not
        // hash): the plan then shows the finding and nothing it could not do.
        let mut image_known = true;
        let image = match &core_svc.source {
            maurice_core::Source::Image { reference } => reference.clone(),
            maurice_core::Source::Build {
                dockerfile,
                context,
                args,
                inputs,
                target,
            } => {
                let mut image = crate::build_plan::build_image_name(
                    &core.name,
                    &full.project.name,
                    &core_svc.name,
                );
                match full.project.git_repo.as_deref().filter(|r| !r.is_empty()) {
                    None => {
                        image_known = false;
                        findings.push(StoredFinding {
                            severity: "error".into(),
                            code: "deploy.no_repository".into(),
                            message: format!(
                                "project '{}' has no git repository; set one with `marik project set`",
                                full.project.name
                            ),
                            target: format!("project:{}", full.project.name),
                        })
                    }
                    Some(repo) => {
                        let key_secret_name = full
                            .project
                            .git_key_secret_id
                            .map(|id| loaded.secret_name()(id).unwrap_or_default());
                        // The commit is pinned now, so apply builds what the plan shows.
                        let rev = if req.version.trim().is_empty() {
                            full.project.git_ref.clone()
                        } else {
                            req.version.trim().to_string()
                        };
                        // Errors resolving a template are findings of the validator above.
                        let resolve_args = |v: maurice_core::template::BuildValues<'_>| {
                            maurice_core::template::resolve_build_args(&core, t.env, core_svc, v)
                                .unwrap_or_else(|_| args.clone())
                        };
                        let planned = crate::build_plan::plan_build(
                            &self.state,
                            loaded.ws.id,
                            &loaded.user,
                            full.service.id,
                            &crate::build_plan::BuildRequest {
                                service: &core_svc.name,
                                project: &full.project.name,
                                ws_name: &core.name,
                                repo,
                                key_secret_name,
                                rev: &rev,
                                dockerfile,
                                context,
                                args: &resolve_args,
                                inputs,
                                target: target.as_deref(),
                                force: req.force_rebuild,
                                checkout: &t.stem,
                            },
                        )
                        .await;
                        match planned {
                            Err(f) => {
                                image_known = false;
                                findings.push(f);
                            }
                            Ok(pb) => {
                                changes.extend(pb.changes);
                                image = pb.image_ref;
                                build = Some(Box::new(pb.stored));
                            }
                        }
                    }
                }
                image
            }
        };
        // Dependencies first: jobs to run, conditions to wait for (see `deploy_deps`).
        // They come before the runtime decision, so its lines follow theirs.
        let deps =
            crate::deploy_deps::plan(&self.state, &loaded, &core, t.env, &core_svc.name).await;
        changes.extend(deps.changes);
        findings.extend(deps.findings);
        let mut noop = false;
        let mut runtime_lines = None;
        if image_known {
            // Render what the deploy would install and compare it with the host.
            match render_units(
                &core,
                t.env,
                core_svc,
                &image,
                &maurice_quadlet::image_version(&image),
                true,
            ) {
                Err(e) => findings.push(StoredFinding {
                    severity: "error".into(),
                    code: "deploy.render_failed".into(),
                    message: e.message.unwrap_or_else(|| "rendering failed".into()),
                    target: format!("service:{}", core_svc.name),
                }),
                Ok(units) => {
                    let host = observe_host(
                        &self.state,
                        &loaded.user,
                        &units,
                        &unit,
                        &t.stem,
                        health_checked(core_svc),
                    )
                    .await
                    .map_err(internal)?;
                    let decision = crate::deploy_plan::decide(&host.observed(
                        health_checked(core_svc),
                        build.as_ref().is_some_and(|b| b.force),
                        must_run(core_svc, &deps.steps),
                    ));
                    noop = decision.is_noop();
                    runtime_lines = Some(deploy_changes(
                        &decision,
                        &host,
                        &loaded.ws,
                        &t,
                        &image,
                        core_svc.kind == maurice_core::ServiceKind::Job,
                    ));
                }
            }
        }
        let changes = crate::deploy_plan::plan_lines(changes, runtime_lines);
        let payload = PlanPayload::DeployService {
            workspace_id: loaded.ws.id,
            environment: t.env.to_string(),
            service_id: full.service.id,
            unit,
            image,
            build,
            noop,
            dependencies: deps.steps,
        };
        Response::ok(store_plan(&self.state, &p, loaded.ws.id, payload, changes, findings).await?)
    }

    async fn plan_env_change(
        &self,
        ctx: RequestContext,
        _req: ServiceRequest<'_, PlanEnvChangeRequest>,
    ) -> ServiceResult<Plan> {
        self.state.require(&ctx, Need::plan()).await?;
        Err(ConnectError::new(
            ErrorCode::Unimplemented,
            "use PlanUpsert with the full definition for now",
        ))
    }

    async fn plan_publish_port(
        &self,
        ctx: RequestContext,
        _req: ServiceRequest<'_, PlanPublishPortRequest>,
    ) -> ServiceResult<Plan> {
        self.state.require(&ctx, Need::plan()).await?;
        Err(ConnectError::new(
            ErrorCode::Unimplemented,
            "use PlanUpsert with the full definition for now",
        ))
    }

    async fn plan_delete(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanDeleteServiceRequest>,
    ) -> ServiceResult<Plan> {
        let (t, loaded) = self.service_and_workspace(req.id).await?;
        let p = self
            .state
            .require(&ctx, Need::plan().env(t.env).workspace(loaded.ws.id))
            .await?;
        let full = &t.full;
        let core = loaded.core();
        let core_svc = core
            .environment(t.env)
            .and_then(|e| e.services().find(|s| s.name == full.service.name))
            .ok_or_else(|| internal("service missing from model"))?;
        let unit = t.unit.clone();
        let mut unit_files = vec![format!("{}.container", t.stem)];
        let mut changes = vec![
            StoredChange {
                kind: "stop_unit".into(),
                target: unit.clone(),
                diff: String::new(),
                destructive: false,
            },
            StoredChange {
                kind: "remove_unit".into(),
                target: format!("{}/{}.container", loaded.ws.unix_user, t.stem),
                diff: String::new(),
                destructive: true,
            },
        ];
        let policy = volume_policy(req.purge_volumes, full.service.restored_from);
        let mut volumes = Vec::new();
        if policy != VolumePolicy::Keep {
            for v in maurice_quadlet::render_volumes(t.env, core_svc) {
                let data = if policy == VolumePolicy::UnitsAndData {
                    "podman volume and its data removed too: a restored copy is disposable"
                } else {
                    "volume data stays on disk"
                };
                changes.push(StoredChange {
                    kind: "remove_unit".into(),
                    target: format!("{}/{} ({data})", loaded.ws.unix_user, v.file_name),
                    diff: String::new(),
                    destructive: true,
                });
                if policy == VolumePolicy::UnitsAndData
                    && let Some(name) = v.file_name.strip_suffix(".volume")
                {
                    volumes.push(name.to_string());
                }
                unit_files.push(v.file_name);
            }
        }
        // Dependents lose the dependency (their `depends_on` entry goes with it).
        let dependents: Vec<String> = core
            .environment(t.env)
            .map(|e| {
                e.services()
                    .filter(|s| s.depends_on.iter().any(|d| d.service == full.service.name))
                    .map(|s| s.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let findings: Vec<StoredFinding> = if dependents.is_empty() {
            vec![]
        } else {
            vec![StoredFinding {
                severity: "warning".into(),
                code: "delete.has_dependents".into(),
                message: format!(
                    "{} depend{} on '{}'; their depends_on entry is dropped with it",
                    dependents.join(", "),
                    if dependents.len() == 1 { "s" } else { "" },
                    full.service.name
                ),
                target: format!("service:{}", full.service.name),
            }]
        };
        let payload = PlanPayload::DeleteService {
            workspace_id: loaded.ws.id,
            environment: t.env.to_string(),
            service_id: full.service.id,
            unit,
            unit_files,
            purge_volumes: policy != VolumePolicy::Keep,
            volumes,
        };
        Response::ok(store_plan(&self.state, &p, loaded.ws.id, payload, changes, findings).await?)
    }

    async fn restart(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, RestartRequest>,
    ) -> ServiceResult<Empty> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        let p = self
            .state
            .require(&ctx, Need::apply().env(t.env).workspace(loaded.ws.id))
            .await?;
        let target = format!("{}/{}", loaded.ws.name, t.stem);
        let r = self.state.agent.restart_unit(&loaded.user, &t.unit).await;
        auth::audit(
            &self.state,
            Some(&p),
            "service.restart",
            &target,
            if r.is_ok() { "ok" } else { "failed" },
            r.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
        )
        .await;
        r.map_err(internal)?;
        Response::ok(Empty::default())
    }

    async fn stop(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, StopRequest>,
    ) -> ServiceResult<Empty> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        let p = self
            .state
            .require(&ctx, Need::apply().env(t.env).workspace(loaded.ws.id))
            .await?;
        let target = format!("{}/{}", loaded.ws.name, t.stem);
        let r = self.state.agent.stop_unit(&loaded.user, &t.unit).await;
        auth::audit(
            &self.state,
            Some(&p),
            "service.stop",
            &target,
            if r.is_ok() { "ok" } else { "failed" },
            r.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
        )
        .await;
        r.map_err(internal)?;
        Response::ok(Empty::default())
    }

    async fn exec(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ExecRequest>,
    ) -> ServiceResult<ExecResponse> {
        let (t, loaded) = self.service_and_workspace(req.service_id).await?;
        // A command can change anything the service can: the same bar as applying a
        // deploy in that environment (admin behind a human token in staging and prod).
        let p = self
            .state
            .require(&ctx, Need::apply().env(t.env).workspace(loaded.ws.id))
            .await?;
        let owned: ExecRequest = req.to_owned_message();
        maurice_agent::validate_exec_command(&owned.command).map_err(|e| invalid(e.to_string()))?;
        let secs = crate::exec::timeout_secs(owned.timeout_secs);
        let target = format!("{}/{}", loaded.ws.name, t.stem);
        let line = crate::exec::audit_command_line(&owned.command);
        let r = self
            .state
            .agent
            .exec_in_service(
                &loaded.user,
                &t.stem,
                &owned.command,
                &owned.stdin,
                std::time::Duration::from_secs(u64::from(secs)),
            )
            .await;
        let (outcome, detail) = match &r {
            Ok(o) if o.timed_out => ("failed", format!("timed out after {secs}s: {line}")),
            Ok(o) => (
                if o.exit_code == 0 { "ok" } else { "failed" },
                format!("exit {}: {line}", o.exit_code),
            ),
            Err(e) => ("failed", format!("{e}: {line}")),
        };
        auth::audit(
            &self.state,
            Some(&p),
            "service.exec",
            &target,
            outcome,
            detail,
        )
        .await;
        let o = r.map_err(|e| match e {
            maurice_agent::AgentError::Refused(m) => {
                ConnectError::new(ErrorCode::FailedPrecondition, m)
            }
            e => internal(e),
        })?;
        Response::ok(ExecResponse {
            exit_code: o.exit_code,
            stdout: o.stdout,
            stderr: o.stderr,
            timed_out: o.timed_out,
            truncated: o.truncated,
            ..Default::default()
        })
    }
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

pub struct ProjectsSvc {
    pub state: Arc<State>,
}

fn project_to_proto(
    p: &maurice_db::ProjectRow,
    secret_name: &dyn Fn(Uuid) -> Option<String>,
) -> Project {
    Project {
        id: p.id.to_string(),
        workspace_id: p.workspace_id.to_string(),
        name: p.name.clone(),
        git_repo: p.git_repo.clone().unwrap_or_default(),
        git_ref: p.git_ref.clone(),
        git_key_secret: p
            .git_key_secret_id
            .and_then(secret_name)
            .unwrap_or_default(),
        ..Default::default()
    }
}

#[allow(refining_impl_trait)]
impl Projects for ProjectsSvc {
    async fn list(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListProjectsRequest>,
    ) -> ServiceResult<ListProjectsResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let name = loaded.secret_name();
        Response::ok(ListProjectsResponse {
            projects: loaded
                .projects
                .iter()
                .map(|p| project_to_proto(p, &name))
                .collect(),
            ..Default::default()
        })
    }

    async fn upsert(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, UpsertProjectRequest>,
    ) -> ServiceResult<Project> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let p = self
            .state
            .require(&ctx, Need::apply().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        if !maurice_core::validate::is_dns_label(req.name) {
            return Err(invalid("project name must be a DNS label"));
        }
        let git_repo = (!req.git_repo.is_empty()).then(|| req.git_repo.to_string());
        if let Some(r) = &git_repo
            && (r.starts_with('-') || r.chars().any(char::is_whitespace))
        {
            return Err(invalid("git repository url is not valid"));
        }
        let git_ref = if req.git_ref.is_empty() {
            "main"
        } else {
            req.git_ref
        };
        let key_id = if req.git_key_secret.is_empty() {
            None
        } else {
            Some(loaded.shared_secret_id(req.git_key_secret).ok_or_else(|| {
                invalid(format!(
                    "shared secret '{}' does not exist in this workspace (deploy keys are workspace-wide)",
                    req.git_key_secret
                ))
            })?)
        };
        let row = self
            .state
            .store
            .upsert_project(wid, req.name, git_repo.as_deref(), git_ref, key_id)
            .await
            .map_err(internal)?;
        auth::audit(
            &self.state,
            Some(&p),
            "project.set",
            format!("{}/{}", loaded.ws.name, req.name),
            "ok",
            git_repo.clone().unwrap_or_default(),
        )
        .await;
        Response::ok(project_to_proto(&row, &loaded.secret_name()))
    }
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

pub struct SecretsSvc {
    pub state: Arc<State>,
}

fn secret_to_proto(s: &maurice_db::SecretRow, environment: Option<&str>) -> SecretInfo {
    SecretInfo {
        id: s.id.to_string(),
        workspace_id: s.workspace_id.to_string(),
        name: s.name.clone(),
        environment: environment
            .map(env_to_proto)
            .unwrap_or(Env::ENV_UNSPECIFIED)
            .into(),
        version: s.version as u32,
        created_at: buffa_types::Timestamp {
            seconds: s.created_at.unix_timestamp(),
            nanos: 0,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

#[allow(refining_impl_trait)]
impl Secrets for SecretsSvc {
    async fn list(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListSecretsRequest>,
    ) -> ServiceResult<ListSecretsResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let rows = self.state.store.list_secrets(wid).await.map_err(internal)?;
        Response::ok(ListSecretsResponse {
            secrets: rows
                .iter()
                .map(|s| {
                    secret_to_proto(
                        s,
                        s.environment_id.and_then(|id| loaded.environment_name(id)),
                    )
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn set(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, SetSecretRequest>,
    ) -> ServiceResult<SecretInfo> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let env_kind = env_from_proto(req.environment).and_then(CoreEnv::parse);
        let p = self
            .state
            .require(&ctx, Need::apply().env_opt(env_kind).workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        maurice_agent::host::validate_secret_name(req.name).map_err(|e| invalid(e.to_string()))?;
        if req.value.is_empty() {
            return Err(invalid("secret value must not be empty"));
        }
        let environment = env_from_proto(req.environment);
        let environment_id = match environment {
            Some(name) => Some(
                loaded
                    .environment(name)
                    .ok_or_else(|| {
                        invalid(format!(
                            "workspace '{}' has no {name} environment",
                            loaded.ws.name
                        ))
                    })?
                    .id,
            ),
            None => None,
        };
        if loaded.name_clash(environment_id, req.name) == Some("variable") {
            return Err(invalid(format!(
                "'{}' is already a variable; templates could not tell the two apart",
                req.name
            )));
        }
        let sealed = self.state.master_key.seal(req.value).map_err(internal)?;
        // Push to the host first: if podman refuses, nothing is recorded.
        self.state
            .agent
            .set_secret(
                &loaded.user,
                &podman_secret_name(environment, req.name),
                req.value,
            )
            .await
            .map_err(internal)?;
        let row = self
            .state
            .store
            .insert_secret_version(wid, environment_id, req.name, &sealed)
            .await
            .map_err(internal)?;
        // References composed from this secret (`{{postgres.url}}`) follow the new value;
        // like the secret itself, containers see it on their next restart.
        if let Ok(loaded) = load(&self.state, wid).await {
            let targets: Vec<(CoreEnv, String)> = loaded
                .services
                .iter()
                .filter_map(|s| Some((CoreEnv::parse(&s.environment)?, s.service.name.clone())))
                .collect();
            if let Err(e) = sync_ref_secrets(&self.state, &loaded, &targets).await {
                tracing::warn!(error = %e, "refreshing reference secrets");
            }
        }
        auth::audit(
            &self.state,
            Some(&p),
            "secret.set",
            format!(
                "{}/{}/{}",
                loaded.ws.name,
                environment.unwrap_or("shared"),
                req.name
            ),
            "ok",
            format!("version {}", row.version),
        )
        .await;
        Response::ok(secret_to_proto(&row, environment))
    }

    async fn delete(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, DeleteSecretRequest>,
    ) -> ServiceResult<DeleteSecretResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let env_kind = env_from_proto(req.environment).and_then(CoreEnv::parse);
        let p = self
            .state
            .require(&ctx, Need::apply().env_opt(env_kind).workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        let environment = env_from_proto(req.environment);
        let environment_id = match environment {
            Some(name) => Some(
                loaded
                    .environment(name)
                    .ok_or_else(|| {
                        invalid(format!(
                            "workspace '{}' has no {name} environment",
                            loaded.ws.name
                        ))
                    })?
                    .id,
            ),
            None => None,
        };
        let scope = environment.unwrap_or("shared");
        let ids = self
            .state
            .store
            .secret_version_ids(wid, environment_id, req.name)
            .await
            .map_err(internal)?;
        if ids.is_empty() {
            return Err(not_found("secret", &format!("{scope}/{}", req.name)));
        }
        let podman = podman_secret_name(environment, req.name);
        let mut users = secret_users(&loaded, &ids);
        users.extend(template_secret_users(&loaded.core(), req.name, &podman));
        if !users.is_empty() {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                format!(
                    "secret {scope}/{} is still used by {}; remove those references first",
                    req.name,
                    users.join(", ")
                ),
            ));
        }
        let in_units = crate::secret_gc::secrets_in_units(&self.state, &loaded)
            .await
            .map_err(internal)?;
        if in_units.contains(&podman) {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                format!(
                    "podman secret {podman} is still named by an installed unit; apply the service changes first"
                ),
            ));
        }
        let deleted = self
            .state
            .store
            .delete_secret(wid, environment_id, req.name)
            .await
            .map_err(internal)?;
        let removed = self.state.agent.remove_secret(&loaded.user, &podman).await;
        auth::audit(
            &self.state,
            Some(&p),
            "secret.delete",
            format!("{}/{scope}/{}", loaded.ws.name, req.name),
            if removed.is_ok() { "ok" } else { "failed" },
            match &removed {
                Ok(()) => format!("{deleted} versions; podman secret {podman} removed"),
                Err(e) => format!("{deleted} versions; podman secret {podman} not removed: {e}"),
            },
        )
        .await;
        removed.map_err(|e| {
            internal(format!(
                "deleted from Maurice, but podman secret {podman} was not removed: {e}"
            ))
        })?;
        Response::ok(DeleteSecretResponse {
            versions_deleted: deleted as u32,
            podman_secret: podman,
            ..Default::default()
        })
    }
}

/// Services whose templates use secret `name` as `${name}` where it is bound to
/// `podman` (so a shadowed shared secret is not counted): in env values, in build args
/// (refused there, yet still a use), and through variables whose values name it.
pub(crate) fn template_secret_users(
    core: &maurice_core::Workspace,
    name: &str,
    podman: &str,
) -> Vec<String> {
    let mut users = Vec::new();
    for e in &core.environments {
        if e.bindings.secrets.get(name).map(String::as_str) != Some(podman) {
            continue;
        }
        for svc in e.services() {
            let u = maurice_core::template::usage(&e.bindings, svc, name);
            let via: Vec<&str> = e
                .bindings
                .variables
                .iter()
                .filter(|(v, value)| {
                    let reaches = maurice_core::template::names_used(&e.bindings, value);
                    let used = maurice_core::template::usage(&e.bindings, svc, v);
                    reaches.contains(name) && (used.env || used.build)
                })
                .map(|(v, _)| v.as_str())
                .collect();
            let place = match (u.env, u.build) {
                (true, true) => "env and build-arg templates",
                (true, false) => "env templates",
                (false, true) => "build-arg templates",
                (false, false) => continue,
            };
            users.push(if via.is_empty() {
                format!("service {}/{} ({place})", e.env, svc.name)
            } else {
                format!(
                    "service {}/{} ({place}, through variable {})",
                    e.env,
                    svc.name,
                    via.join(", ")
                )
            });
        }
    }
    users
}

/// Services and projects that use any of these secret versions, for display.
fn secret_users(loaded: &Loaded, ids: &[Uuid]) -> Vec<String> {
    let mut users: Vec<String> = loaded
        .services
        .iter()
        .filter(|s| {
            s.env
                .iter()
                .any(|e| e.secret_id.is_some_and(|id| ids.contains(&id)))
        })
        .map(|s| format!("service {}/{}", s.environment, s.service.name))
        .collect();
    users.extend(
        loaded
            .projects
            .iter()
            .filter(|p| p.git_key_secret_id.is_some_and(|id| ids.contains(&id)))
            .map(|p| format!("project {} (deploy key)", p.name)),
    );
    users
}

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

pub struct PlansSvc {
    pub state: Arc<State>,
}

pub(crate) fn event(
    i: usize,
    status: apply_event::Status,
    detail: impl Into<String>,
) -> ApplyEvent {
    ApplyEvent {
        change_index: i as u32,
        status: status.into(),
        detail: detail.into(),
        ..Default::default()
    }
}

/// What deleting a service does with its named volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VolumePolicy {
    /// Units and data stay (the default for ordinary services).
    Keep,
    /// `--purge-volumes`: the `.volume` units go, the data stays on disk.
    UnitsOnly,
    /// A scratch copy restored from a backup is disposable: units and podman volumes go.
    UnitsAndData,
}

pub(crate) fn volume_policy(purge_requested: bool, restored_from: Option<Uuid>) -> VolumePolicy {
    match (restored_from, purge_requested) {
        (Some(_), _) => VolumePolicy::UnitsAndData,
        (None, true) => VolumePolicy::UnitsOnly,
        (None, false) => VolumePolicy::Keep,
    }
}

/// Remove composed secrets (`ref-`, `tpl-`) nothing uses any more; a failure only costs a leftover
/// secret, so it is logged and does not fail the apply.
async fn prune_ref_secrets_logged(state: &State, workspace_id: Uuid, events: &mut Vec<ApplyEvent>) {
    let r = match load(state, workspace_id).await {
        Ok(loaded) => crate::secret_gc::prune_ref_secrets(state, &loaded).await,
        Err(e) => Err(anyhow::anyhow!(e.to_string())),
    };
    match r {
        Ok(gone) if !gone.is_empty() => events.push(event(
            0,
            apply_event::Status::STATUS_DONE,
            format!("unused composed secrets removed: {}", gone.join(", ")),
        )),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "removing unused reference secrets"),
    }
}

/// Apply a plan's payload; `by` names the caller for records kept outside the audit
/// log (backup jobs).
pub(crate) async fn execute(
    state: &State,
    plan_id: Uuid,
    by: &str,
    payload: PlanPayload,
    events: &mut Vec<ApplyEvent>,
) -> anyhow::Result<()> {
    use apply_event::Status::{STATUS_DONE as DONE, STATUS_STARTED as STARTED};
    match payload {
        PlanPayload::CreateWorkspace {
            name,
            environments,
            unix_user,
            home,
            subuid_start,
            subuid_len,
            port_block_start,
            port_block_size,
        } => {
            events.push(event(0, STARTED, format!("creating {unix_user}")));
            let user = state
                .agent
                .create_user(&NewUser {
                    name: unix_user.clone(),
                    home: home.clone(),
                    subuid_start: subuid_start as u32,
                    subuid_len: subuid_len as u32,
                })
                .await?;
            let wrow = WorkspaceRow {
                id: Uuid::now_v7(),
                name,
                unix_user,
                uid: user.uid as i32,
                subuid_start,
                subuid_len,
                home,
                cpu_slice: None,
                port_block_start,
                port_block_size,
                created_at: OffsetDateTime::now_utc(),
            };
            state.store.insert_workspace(&wrow).await?;
            events.push(event(
                0,
                DONE,
                format!("workspace {} uid {}", wrow.id, user.uid),
            ));
            let shell = core_workspace_shell(&wrow);
            for (i, name) in environments.iter().enumerate() {
                let env = CoreEnv::parse(name)
                    .ok_or_else(|| anyhow::anyhow!("unknown environment '{name}'"))?;
                let net = maurice_quadlet::render_network(&shell, env);
                events.push(event(i + 1, STARTED, format!("writing {}", net.file_name)));
                state
                    .store
                    .insert_environment(&EnvironmentRow {
                        id: Uuid::now_v7(),
                        workspace_id: wrow.id,
                        name: name.clone(),
                        created_at: OffsetDateTime::now_utc(),
                    })
                    .await?;
                state
                    .agent
                    .write_unit(&user, &net.file_name, &net.content)
                    .await?;
                events.push(event(i + 1, DONE, format!("{name} environment ready")));
            }
            state.agent.daemon_reload(&user).await?;
        }
        PlanPayload::AddEnvironment {
            workspace_id,
            environment,
        } => {
            let ws = state
                .store
                .get_workspace(workspace_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("workspace vanished"))?;
            let user = UserRef {
                name: ws.unix_user.clone(),
                uid: ws.uid as u32,
            };
            let env = CoreEnv::parse(&environment)
                .ok_or_else(|| anyhow::anyhow!("unknown environment '{environment}'"))?;
            let net = maurice_quadlet::render_network(&core_workspace_shell(&ws), env);
            events.push(event(0, STARTED, format!("writing {}", net.file_name)));
            state
                .store
                .insert_environment(&EnvironmentRow {
                    id: Uuid::now_v7(),
                    workspace_id: ws.id,
                    name: environment.clone(),
                    created_at: OffsetDateTime::now_utc(),
                })
                .await?;
            state
                .agent
                .write_unit(&user, &net.file_name, &net.content)
                .await?;
            state.agent.daemon_reload(&user).await?;
            let r = crate::edge::sync_workspace_edge(state, ws.id).await?;
            events.push(event(
                0,
                DONE,
                format!("{environment} environment ready; {r}"),
            ));
        }
        PlanPayload::DeleteWorkspace {
            workspace_id,
            unix_user,
            uid,
            purge,
        } => {
            events.push(event(0, STARTED, format!("deleting {unix_user}")));
            // Idempotent: a retry after a partial failure must still clean the database.
            match state
                .agent
                .delete_user(
                    &UserRef {
                        name: unix_user.clone(),
                        uid: uid as u32,
                    },
                    purge,
                )
                .await
            {
                Ok(()) => {}
                Err(maurice_agent::AgentError::NoSuchUser(_)) => {
                    events.push(event(
                        0,
                        STARTED,
                        format!("{unix_user} already absent on the host"),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
            state.store.delete_workspace(workspace_id).await?;
            let r = crate::edge::sync_host_edge(state).await?;
            events.push(event(0, DONE, format!("{unix_user} removed; {r}")));
        }
        PlanPayload::UpsertService {
            workspace_id,
            environment_id,
            environment,
            project_id,
            project_name,
            service,
            ports,
            env,
            units,
            running_unit,
            depends_on,
            volumes,
        } => {
            let ws = state
                .store
                .get_workspace(workspace_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("workspace vanished"))?;
            let user = UserRef {
                name: ws.unix_user.clone(),
                uid: ws.uid as u32,
            };
            let project = match state
                .store
                .list_projects(workspace_id)
                .await?
                .into_iter()
                .find(|p| p.id == project_id)
            {
                Some(p) => p,
                None => {
                    state
                        .store
                        .ensure_project(workspace_id, &project_name)
                        .await?
                }
            };
            let mut service = *service;
            service.project_id = project.id;
            service.environment_id = environment_id;
            events.push(event(
                0,
                STARTED,
                format!("saving {environment}/{}", service.name),
            ));
            state
                .store
                .upsert_service(&service, &ports, &env, &depends_on, volumes.as_deref())
                .await?;
            // The network unit is shared by the environment; writing it is idempotent.
            let env_kind = CoreEnv::parse(&environment)
                .ok_or_else(|| anyhow::anyhow!("unknown environment '{environment}'"))?;
            let net = maurice_quadlet::render_network(&core_workspace_shell(&ws), env_kind);
            state
                .agent
                .write_unit(&user, &net.file_name, &net.content)
                .await?;
            for (i, u) in units.iter().enumerate() {
                events.push(event(i + 1, STARTED, format!("writing {}", u.file_name)));
                state
                    .agent
                    .write_unit(&user, &u.file_name, &u.content)
                    .await?;
                events.push(event(i + 1, DONE, u.file_name.clone()));
            }
            state.agent.daemon_reload(&user).await?;
            // Credential-bearing references live in podman secrets of their own; they
            // must exist before the container (re)starts.
            {
                let loaded = load(state, workspace_id)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                let names =
                    sync_ref_secrets(state, &loaded, &[(env_kind, service.name.clone())]).await?;
                if !names.is_empty() {
                    events.push(event(
                        0,
                        STARTED,
                        format!("reference secrets: {}", names.join(", ")),
                    ));
                }
            }
            if let Some(unit) = running_unit {
                let i = units.len() + 1;
                events.push(event(i, STARTED, format!("restarting {unit}")));
                state.agent.restart_unit(&user, &unit).await?;
                events.push(event(i, DONE, format!("{unit} restarted")));
            }
            // A reference this service no longer has may leave its secret unused.
            prune_ref_secrets_logged(state, workspace_id, events).await;
            // Directly published ports are carved out of the edge's ranges, so a
            // change here may need the edge unit rewritten.
            if state
                .agent
                .read_unit(&user, "edge.container")
                .await?
                .is_some()
            {
                let i = units.len() + 2;
                events.push(event(i, STARTED, "workspace edge"));
                let r = crate::edge::sync_workspace_edge(state, workspace_id).await?;
                events.push(event(i, DONE, r));
            }
            events.push(event(0, DONE, format!("service {} saved", service.id)));
        }
        PlanPayload::DeployService {
            workspace_id,
            environment: _,
            service_id,
            unit,
            image,
            build,
            noop,
            dependencies,
        } => {
            let ws = state
                .store
                .get_workspace(workspace_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("workspace vanished"))?;
            let user = UserRef {
                name: ws.unix_user.clone(),
                uid: ws.uid as u32,
            };
            if noop {
                // Nothing to do, as the plan said, provided that is still true. No
                // deployment row: none was started, and the current one stays current.
                let loaded = load(state, workspace_id)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                let core = loaded.core();
                let row = loaded
                    .services
                    .iter()
                    .find(|s| s.service.id == service_id)
                    .ok_or_else(|| anyhow::anyhow!("service vanished"))?;
                let env = CoreEnv::parse(&row.environment)
                    .ok_or_else(|| anyhow::anyhow!("unknown environment '{}'", row.environment))?;
                let svc = core
                    .environment(env)
                    .and_then(|e| e.services().find(|s| s.name == row.service.name))
                    .ok_or_else(|| anyhow::anyhow!("service vanished"))?;
                let units = render_units(
                    &core,
                    env,
                    svc,
                    &image,
                    &maurice_quadlet::image_version(&image),
                    true,
                )
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                let stem = maurice_quadlet::unit_stem(env, &svc.name);
                let host =
                    observe_host(state, &user, &units, &unit, &stem, health_checked(svc)).await?;
                let d = crate::deploy_plan::decide(&host.observed(
                    health_checked(svc),
                    false,
                    must_run(svc, &dependencies),
                ));
                anyhow::ensure!(
                    d.is_noop(),
                    "{unit} changed since this plan was made ({}); make a new plan",
                    match &d.runtime {
                        _ if d.write_units => "its unit differs".to_string(),
                        crate::deploy_plan::Runtime::Start(why)
                        | crate::deploy_plan::Runtime::Restart(why) => why.clone(),
                        crate::deploy_plan::Runtime::UpToDate => String::new(),
                    }
                );
                events.push(event(
                    0,
                    DONE,
                    format!("{unit} is up to date, nothing to do; it keeps running {image}"),
                ));
                return Ok(());
            }
            let mut image = image;
            let mut git_sha = None;
            let mut built = None;
            let mut idx = 0;
            if let Some(b) = &build {
                let mut lines = Vec::new();
                let r =
                    crate::build_plan::run_build(state, workspace_id, &user, b, &mut lines).await;
                for (started, line) in lines {
                    events.push(event(idx, if started { STARTED } else { DONE }, line));
                }
                let r = r?;
                image = r.image_ref.clone();
                git_sha = Some(r.commit.clone());
                built = Some(r);
                idx += 1;
            }
            // Re-render the container unit with the image to run and mark it enabled, so it
            // comes back after a reboot. Units of never-deployed services carry no [Install].
            let settle;
            let is_job;
            {
                let loaded = load(state, workspace_id)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                let core = loaded.core();
                let row = loaded
                    .services
                    .iter()
                    .find(|s| s.service.id == service_id)
                    .ok_or_else(|| anyhow::anyhow!("service vanished"))?;
                let env = CoreEnv::parse(&row.environment)
                    .ok_or_else(|| anyhow::anyhow!("unknown environment '{}'", row.environment))?;
                let svc = core
                    .environment(env)
                    .and_then(|e| e.services().find(|s| s.name == row.service.name))
                    .ok_or_else(|| anyhow::anyhow!("service vanished"))?;
                // The container is named after the image (see `image_version`).
                let version = maurice_quadlet::image_version(&image);
                let units = render_units(&core, env, svc, &image, &version, true)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                is_job = svc.kind == maurice_core::ServiceKind::Job;
                settle = crate::settle::SettleConfig::for_health(match svc.health_cmd.as_deref() {
                    None | Some(maurice_core::HEALTH_CMD_NONE) => None,
                    Some(_) => Some(svc.health.worst_case_secs()),
                });
                let names = sync_ref_secrets(state, &loaded, &[(env, svc.name.clone())]).await?;
                if !names.is_empty() {
                    events.push(event(
                        idx,
                        STARTED,
                        format!("reference secrets: {}", names.join(", ")),
                    ));
                }
                // Only what differs is written; a unit that is already right stays
                // untouched (a start-only deploy writes nothing).
                let mut written = 0;
                for u in &units {
                    let on_disk = state.agent.read_unit(&user, &u.file_name).await?;
                    if on_disk.as_deref() == Some(u.content.as_str()) {
                        continue;
                    }
                    events.push(event(idx, STARTED, format!("writing {}", u.file_name)));
                    state
                        .agent
                        .write_unit(&user, &u.file_name, &u.content)
                        .await?;
                    events.push(event(idx, DONE, u.file_name.clone()));
                    written += 1;
                }
                if written > 0 {
                    state.agent.daemon_reload(&user).await?;
                    idx += 1;
                }
            }
            // The edge carves directly published ports out of its ranges; make sure it
            // has let go of this service's ports before the service binds them.
            if state
                .agent
                .read_unit(&user, "edge.container")
                .await?
                .is_some()
            {
                events.push(event(idx, STARTED, "workspace edge"));
                let r = crate::edge::sync_workspace_edge(state, workspace_id).await?;
                events.push(event(idx, DONE, r));
                idx += 1;
            }
            if !dependencies.is_empty() {
                crate::deploy_deps::run_steps(
                    state,
                    plan_id,
                    workspace_id,
                    &user,
                    &dependencies,
                    events,
                    idx,
                )
                .await?;
                idx += 1;
            }
            if is_job {
                return crate::deploy_deps::finish_job(
                    state,
                    &user,
                    &unit,
                    DeploymentRow {
                        id: Uuid::now_v7(),
                        service_id,
                        plan_id,
                        image_digest: image.clone(),
                        git_sha,
                        status: "starting".into(),
                        started_at: OffsetDateTime::now_utc(),
                        finished_at: None,
                        input_hash: build.as_ref().and_then(|b| b.input_hash.clone()),
                        inputs: build.as_ref().and_then(|b| b.inputs.clone()),
                        input_commit: build.as_ref().and_then(|b| b.input_commit.clone()),
                        image_ref: Some(image.clone()),
                        build_reused: built.as_ref().map(|b| b.reused),
                        base_digests: None,
                    },
                    events,
                    idx,
                )
                .await;
            }
            let dep_id = Uuid::now_v7();
            let started = OffsetDateTime::now_utc();
            events.push(event(
                idx,
                STARTED,
                format!("starting {unit} ({})", settle.waits_for()),
            ));
            // Judge the deployment by the state systemd settles in, not by the start job
            // alone: a unit that was failed or auto-restarting can fail its job and come
            // up moments later (see `settle`).
            let outcome =
                crate::settle::start_and_settle(&*state.agent, &user, &unit, settle).await;
            let ok = outcome.as_ref().is_ok_and(|o| o.healthy);
            state
                .store
                .insert_deployment(&DeploymentRow {
                    id: dep_id,
                    service_id,
                    plan_id,
                    image_digest: image.clone(),
                    git_sha,
                    status: if ok { "healthy" } else { "failed" }.into(),
                    started_at: started,
                    finished_at: Some(OffsetDateTime::now_utc()),
                    input_hash: build.as_ref().and_then(|b| b.input_hash.clone()),
                    inputs: build.as_ref().and_then(|b| b.inputs.clone()),
                    input_commit: build.as_ref().and_then(|b| b.input_commit.clone()),
                    image_ref: Some(image.clone()),
                    build_reused: built.as_ref().map(|b| b.reused),
                    base_digests: None,
                })
                .await?;
            let outcome = outcome?;
            let after = &outcome.status;
            if let Some(err) = &outcome.job_error {
                events.push(event(
                    idx,
                    STARTED,
                    format!(
                        "{} job failed ({err}); judged by the settled state",
                        if outcome.restarted {
                            "restart"
                        } else {
                            "start"
                        }
                    ),
                ));
            }
            anyhow::ensure!(
                ok,
                "{unit} is {} ({}): {}{}",
                after.active_state,
                after.sub_state,
                outcome.reason.as_deref().unwrap_or("not healthy"),
                outcome
                    .job_error
                    .as_deref()
                    .map(|e| format!("; {e}"))
                    .unwrap_or_default()
            );
            events.push(event(
                idx,
                DONE,
                format!(
                    "deployment {dep_id}: {unit} {} ({})",
                    after.active_state, after.sub_state
                ),
            ));
            // Routes point at the container by name, which carries the version.
            let has_routes = state
                .store
                .get_service(service_id)
                .await?
                .is_some_and(|s| !s.routes.is_empty());
            if has_routes {
                events.push(event(idx + 1, STARTED, "workspace edge"));
                let r = crate::edge::sync_workspace_edge(state, workspace_id).await?;
                events.push(event(idx + 1, DONE, r));
            }
            // Images no deployment keeps for rollback; a failure only leaves them.
            if build.is_some() {
                let r = match load(state, workspace_id).await {
                    Ok(loaded) => crate::image_gc::collect(state, &loaded, service_id).await,
                    Err(e) => Err(anyhow::anyhow!(e.to_string())),
                };
                match r {
                    Ok(c) => events.push(event(idx + 1, DONE, format!("images: {c}"))),
                    Err(e) => tracing::warn!(error = %e, "collecting old images"),
                }
            }
        }
        PlanPayload::EdgeChange {
            workspace_id,
            environment,
            op,
            refresh,
        } => {
            crate::edge::execute_edge(state, workspace_id, op, events).await?;
            if !refresh.is_empty() {
                // The new address is stored now; the services using it follow.
                crate::variables::execute_refresh(
                    state,
                    workspace_id,
                    &environment,
                    refresh,
                    events,
                )
                .await?;
                prune_ref_secrets_logged(state, workspace_id, events).await;
            }
        }
        PlanPayload::Backup {
            workspace_id,
            environment,
            op,
        } => {
            crate::backups::execute_op(state, plan_id, workspace_id, &environment, op, events, by)
                .await?;
        }
        PlanPayload::RefreshUnits {
            workspace_id,
            environment,
            services,
        } => {
            crate::variables::execute_refresh(state, workspace_id, &environment, services, events)
                .await?;
            // A template that no longer carries a secret leaves its `tpl-` secret unused.
            prune_ref_secrets_logged(state, workspace_id, events).await;
        }
        PlanPayload::DeleteService {
            workspace_id,
            environment: _,
            service_id,
            unit,
            unit_files,
            purge_volumes: _,
            volumes,
        } => {
            let ws = state
                .store
                .get_workspace(workspace_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("workspace vanished"))?;
            let user = UserRef {
                name: ws.unix_user.clone(),
                uid: ws.uid as u32,
            };
            events.push(event(0, STARTED, format!("stopping {unit}")));
            let _ = state.agent.stop_unit(&user, &unit).await;
            events.push(event(0, DONE, format!("{unit} stopped")));
            for (i, f) in unit_files.iter().enumerate() {
                events.push(event(i + 1, STARTED, format!("removing {f}")));
                match state.agent.remove_unit(&user, f).await {
                    Ok(()) | Err(maurice_agent::AgentError::NoSuchUnit(_)) => {}
                    Err(e) => return Err(e.into()),
                }
                events.push(event(i + 1, DONE, f.clone()));
            }
            state.agent.daemon_reload(&user).await?;
            for v in &volumes {
                let i = unit_files.len() + 1;
                events.push(event(i, STARTED, format!("removing volume {v}")));
                state.agent.remove_volume(&user, v).await?;
                events.push(event(i, DONE, format!("volume {v} removed")));
            }
            // A schedule of the deleted service would only fire into an error.
            if let Some(stem) = unit.strip_suffix(".service")
                && let Err(e) = crate::backups::remove_schedule_units(state, &user, stem).await
            {
                tracing::warn!(error = %e, "backup timer of a deleted service not removed");
            }
            let had_routes = state
                .store
                .get_service(service_id)
                .await?
                .is_some_and(|s| !s.routes.is_empty());
            state.store.delete_service(service_id).await?;
            prune_ref_secrets_logged(state, workspace_id, events).await;
            if had_routes {
                let i = unit_files.len() + 1;
                events.push(event(i, STARTED, "edges"));
                let a = crate::edge::sync_workspace_edge(state, workspace_id).await?;
                let b = crate::edge::sync_host_edge(state).await?;
                events.push(event(i, DONE, format!("{a}; {b}")));
            }
        }
    }
    Ok(())
}

#[allow(refining_impl_trait)]
impl Plans for PlansSvc {
    async fn get(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetPlanRequest>,
    ) -> ServiceResult<Plan> {
        let id = parse_uuid(req.id, "plan")?;
        let caller = self.state.require(&ctx, Need::read()).await?;
        match self.state.store.get_plan(id).await.map_err(internal)? {
            Some(p) => {
                if !p.workspace_id.is_nil() {
                    auth::authorize(&caller, &Need::read().workspace(p.workspace_id))?;
                }
                Response::ok(plan_to_proto(&p)?)
            }
            None => Err(not_found("plan", req.id)),
        }
    }

    async fn apply(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ApplyPlanRequest>,
    ) -> ServiceResult<ServiceStream<ApplyEvent>> {
        let id = parse_uuid(req.plan_id, "plan")?;
        let caller = self.state.require(&ctx, Need::apply()).await?;
        let Some(row) = self.state.store.get_plan(id).await.map_err(internal)? else {
            return Err(not_found("plan", req.plan_id));
        };
        if row.applied_at.is_some() {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                "plan was already applied",
            ));
        }
        if row.discarded_at.is_some() {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                "plan was discarded",
            ));
        }
        if row.expires_at < OffsetDateTime::now_utc() {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                "plan has expired; create it again",
            ));
        }
        let findings: Vec<StoredFinding> =
            serde_json::from_value(row.findings.clone()).map_err(internal)?;
        if findings.iter().any(|f| f.severity == "error") {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                "plan has validation errors",
            ));
        }
        if row.destructive && !req.confirmed {
            return Err(ConnectError::new(
                ErrorCode::FailedPrecondition,
                "plan is destructive; set confirmed=true to apply",
            ));
        }
        let stored: StoredChanges =
            serde_json::from_value(row.changes.clone()).map_err(internal)?;
        // What applying this plan needs follows from what it does.
        let need = match &stored.payload {
            PlanPayload::CreateWorkspace { .. }
            | PlanPayload::DeleteWorkspace { .. }
            | PlanPayload::AddEnvironment { .. } => Need::apply().admin(),
            PlanPayload::UpsertService { environment, .. }
            | PlanPayload::DeployService { environment, .. }
            | PlanPayload::DeleteService { environment, .. }
            | PlanPayload::EdgeChange { environment, .. }
            | PlanPayload::RefreshUnits { environment, .. } => {
                Need::apply().env_opt(CoreEnv::parse(environment))
            }
            PlanPayload::Backup { environment, .. } => {
                crate::backups::need_apply_restore(CoreEnv::parse(environment))
            }
        };
        let need = if row.workspace_id.is_nil() {
            need
        } else {
            need.workspace(row.workspace_id)
        };
        if let Err(e) = auth::authorize(&caller, &need) {
            auth::audit(
                &self.state,
                Some(&caller),
                "plan.apply",
                row.id.to_string(),
                "denied",
                e.to_string(),
            )
            .await;
            return Err(e);
        }
        let summary = stored
            .changes
            .iter()
            .map(|c| format!("{} {}", c.kind, c.target))
            .collect::<Vec<_>>()
            .join("; ");

        // Alpha executes synchronously and streams the recorded events; a live
        // channel replaces this once applies take more than a few seconds.
        let mut events = Vec::new();
        match execute(
            &self.state,
            row.id,
            &caller.name(),
            stored.payload,
            &mut events,
        )
        .await
        {
            Ok(()) => {
                self.state
                    .store
                    .mark_plan_applied(row.id)
                    .await
                    .map_err(internal)?;
                auth::audit(
                    &self.state,
                    Some(&caller),
                    "plan.apply",
                    row.id.to_string(),
                    "ok",
                    summary,
                )
                .await;
            }
            Err(e) => {
                tracing::error!(plan = %row.id, error = %e, "apply failed");
                auth::audit(
                    &self.state,
                    Some(&caller),
                    "plan.apply",
                    row.id.to_string(),
                    "failed",
                    format!("{summary} :: {e}"),
                )
                .await;
                events.push(event(0, apply_event::Status::STATUS_FAILED, e.to_string()));
            }
        }
        Response::stream_ok(futures::stream::iter(events.into_iter().map(Ok)))
    }

    async fn discard(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, DiscardPlanRequest>,
    ) -> ServiceResult<Empty> {
        let id = parse_uuid(req.id, "plan")?;
        self.state.require(&ctx, Need::plan()).await?;
        if self
            .state
            .store
            .mark_plan_discarded(id)
            .await
            .map_err(internal)?
        {
            Response::ok(Empty::default())
        } else {
            Err(not_found("plan", req.id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{VolumePolicy, upsert_image, volume_policy};
    use maurice_core::{HealthTiming, Resources, Service, ServiceKind, Source};
    use maurice_db::DeploymentRow;
    use time::OffsetDateTime;
    use uuid::Uuid;

    fn built(name: &str) -> Service {
        Service {
            name: name.into(),
            kind: ServiceKind::Stateless,
            source: Source::Build {
                dockerfile: "Dockerfile".into(),
                context: ".".into(),
                args: Default::default(),
                inputs: vec![],
                target: None,
            },
            ports: vec![],
            env: vec![],
            volumes: vec![],
            resources: Resources::default(),
            isolated: false,
            health_cmd: None,
            health: HealthTiming::default(),
            command: vec![],
            ulimits: vec![],
            routes: vec![],
            depends_on: vec![],
            hardening: maurice_core::Hardening::default(),
        }
    }

    fn deployment(image: &str, sha: Option<&str>) -> DeploymentRow {
        DeploymentRow {
            id: Uuid::nil(),
            service_id: Uuid::nil(),
            plan_id: Uuid::nil(),
            image_digest: image.into(),
            git_sha: sha.map(Into::into),
            status: "healthy".into(),
            started_at: OffsetDateTime::UNIX_EPOCH,
            finished_at: None,
            input_hash: None,
            inputs: None,
            input_commit: None,
            image_ref: None,
            build_reused: None,
            base_digests: None,
        }
    }

    #[test]
    fn restored_copies_lose_their_volumes_ordinary_services_keep_them() {
        let backup = Some(Uuid::now_v7());
        assert_eq!(volume_policy(false, backup), VolumePolicy::UnitsAndData);
        assert_eq!(volume_policy(true, backup), VolumePolicy::UnitsAndData);
        assert_eq!(volume_policy(true, None), VolumePolicy::UnitsOnly);
        assert_eq!(volume_policy(false, None), VolumePolicy::Keep);
    }

    #[test]
    fn upsert_of_a_deployed_built_service_keeps_its_image() {
        let svc = built("api");
        let (image, version) = upsert_image(&svc, "shop", "web", None);
        assert_eq!(image, "localhost/shop/web/api:pending");
        assert_eq!(version, "pending");

        // A deployment from before change detection (environment in the name, sha tag)
        // keeps running: the upsert must not point the unit at a missing image.
        let d = deployment(
            "localhost/shop/dev/api:a732268fc93d",
            Some("a732268fc93d0123456789abcdef0123456789ab"),
        );
        let (image, version) = upsert_image(&svc, "shop", "web", Some(&d));
        assert_eq!(image, "localhost/shop/dev/api:a732268fc93d");
        assert_eq!(version, "a732268fc93d");

        // The current naming: project in the name, input hash tag.
        let d = deployment(
            "localhost/shop/web/api:in-5be0c4d1e8a27f93",
            Some("a732268fc93d0123456789abcdef0123456789ab"),
        );
        let (image, version) = upsert_image(&svc, "shop", "web", Some(&d));
        assert_eq!(image, "localhost/shop/web/api:in-5be0c4d1e8a27f93");
        // The container is named after the image, not the commit that was deployed.
        assert_eq!(version, "in-5be0c4d1e8a27f93");

        // A deployment of another image (renamed service) does not count.
        let other = deployment("localhost/shop/dev/web:a732268fc93d", None);
        let (image, _) = upsert_image(&svc, "shop", "web", Some(&other));
        assert_eq!(image, "localhost/shop/web/api:pending");
    }

    #[test]
    fn plans_stored_before_dependencies_still_load() {
        let old = serde_json::json!({
            "kind": "deploy_service",
            "workspace_id": Uuid::nil(),
            "environment": "dev",
            "service_id": Uuid::nil(),
            "unit": "dev-api.service",
            "image": "docker.io/library/nginx:1",
            "build": null
        });
        match serde_json::from_value::<super::PlanPayload>(old).unwrap() {
            super::PlanPayload::DeployService { dependencies, .. } => {
                assert!(dependencies.is_empty())
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn plans_stored_before_change_detection_still_load() {
        let old = serde_json::json!({
            "repo": "git@example.invalid:shop.git",
            "git_ref": "main",
            "key_secret_name": null,
            "dockerfile": "Dockerfile",
            "context": ".",
            "args": [],
            "image": "localhost/shop/dev/api",
            "checkout": "dev-api"
        });
        let b: super::StoredBuild = serde_json::from_value(old).unwrap();
        assert!(b.commit.is_empty() && b.image_ref.is_empty() && !b.force);
    }

    /// A dev environment with these services and bindings, for template checks.
    fn ws_with(
        services: Vec<Service>,
        variables: &[(&str, &str)],
        secrets: &[(&str, &str)],
    ) -> maurice_core::Workspace {
        let mut bindings = maurice_core::Bindings::default();
        for (k, v) in variables {
            bindings.variables.insert(k.to_string(), v.to_string());
        }
        for (k, v) in secrets {
            bindings.secrets.insert(k.to_string(), v.to_string());
        }
        maurice_core::Workspace {
            name: "acme".into(),
            unix_user: "mrk-acme".into(),
            uid: 2001,
            subuid_start: 200000,
            subuid_len: 65536,
            home: "/home/mrk-acme".into(),
            cpu_slice: None,
            port_block: maurice_core::PortBlock {
                start: 20000,
                size: 500,
            },
            environments: vec![maurice_core::Environment {
                env: maurice_core::Env::Dev,
                projects: vec![maurice_core::Project {
                    name: "p".into(),
                    git_repo: None,
                    services,
                }],
                bindings,
            }],
        }
    }

    #[test]
    fn secrets_used_by_templates_are_found() {
        use maurice_core::{EnvValue, EnvVar};
        let mut api = built("api");
        api.source = Source::Image {
            reference: "docker.io/library/alpine:3".into(),
        };
        api.env = vec![EnvVar {
            key: "DATABASE_URL".into(),
            value: EnvValue::Template("postgres://app:${pg_password}@db/app".into()),
        }];
        let mut worker = api.clone();
        worker.name = "worker".into();
        worker.env = vec![EnvVar {
            key: "DSN".into(),
            value: EnvValue::Template("${DSN_BASE}/jobs".into()),
        }];
        let mut web = built("web");
        if let Source::Build { args, .. } = &mut web.source {
            args.insert("TOKEN".into(), "${api_token}".into());
        }
        let idle = built("idle");
        let ws = ws_with(
            vec![api, worker, web, idle],
            &[("DSN_BASE", "postgres://app:${pg_password}@db")],
            &[
                ("pg_password", "dev-pg_password"),
                ("api_token", "ws-api_token"),
            ],
        );
        let users = super::template_secret_users(&ws, "pg_password", "dev-pg_password");
        assert_eq!(
            users,
            [
                "service dev/api (env templates)",
                "service dev/worker (env templates, through variable DSN_BASE)"
            ]
        );
        assert_eq!(
            super::template_secret_users(&ws, "api_token", "ws-api_token"),
            ["service dev/web (build-arg templates)"]
        );
        // A shared secret that the environment's own one shadows is not in use.
        assert!(super::template_secret_users(&ws, "pg_password", "ws-pg_password").is_empty());
        assert!(super::template_secret_users(&ws, "unused", "dev-unused").is_empty());
    }

    #[test]
    fn only_an_installed_jobs_container_unit_waits_for_its_run() {
        let mut job = built("migrate");
        job.kind = ServiceKind::Job;
        assert!(super::job_unit_held_back(
            &job,
            "dev-migrate.container",
            true
        ));
        // Never installed: written at once, it runs on its first deploy anyway.
        assert!(!super::job_unit_held_back(
            &job,
            "dev-migrate.container",
            false
        ));
        assert!(!super::job_unit_held_back(
            &job,
            "dev-migrate-cache.volume",
            true
        ));
        let web = built("web");
        assert!(!super::job_unit_held_back(&web, "dev-web.container", true));
    }
}
