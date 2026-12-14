//! Backups (ADR-013): targets, runs, verification, restores, schedules.
//!
//! A run dumps a stateful PostgreSQL service with `pg_dump` inside an exported
//! snapshot, counts every table's rows in that same snapshot, streams the dump through
//! the panel (hashing it) into rclone in a helper container, and writes a manifest
//! next to the dump. A verify restores the dump into a scratch container of the same
//! image and compares row counts. Restores are plans. Schedules are systemd user
//! timers that ask the panel to run the backup over a local socket.

pub(crate) mod engine;
pub mod trigger;

use crate::auth::{self, Need, Principal};
use crate::model_map::{self, env_to_proto};
use crate::proto::maurice::v1::*;
use crate::services::{
    Loaded, PlanPayload, State, StoredChange, core_env, internal, invalid, load, not_found,
    parse_uuid, store_plan, unit_diff,
};
use connectrpc::{
    ConnectError, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
use engine::{Psql, S3, STREAM_MAX};
use maurice_agent::{Agent, SCRATCH_PREFIX, ScratchSpec, UserRef};
use maurice_core::Env as CoreEnv;
use maurice_core::backup::{
    Comparison, DumpInfo, EngineInfo, MANIFEST_FORMAT, Manifest, Retention, TableCount,
};
use maurice_db::{BackupJobRow, BackupPolicyRow, BackupRow, BackupTargetRow, WorkspaceRow};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

/// The only kind so far; Redis snapshots and volume tarballs come as further kinds.
pub const KIND_POSTGRES: &str = "postgres";

/// One operation at a time per service: two dumps (or a dump and a restore) of the
/// same database never overlap.
#[derive(Default, Clone)]
pub struct Locks(Arc<Mutex<HashSet<Uuid>>>);

pub(crate) struct LockGuard {
    set: Arc<Mutex<HashSet<Uuid>>>,
    id: Uuid,
}

impl Locks {
    pub(crate) fn try_lock(&self, id: Uuid) -> anyhow::Result<LockGuard> {
        let mut set = self.0.lock().expect("backup locks");
        anyhow::ensure!(
            set.insert(id),
            "a backup or restore of this service is already running"
        );
        Ok(LockGuard {
            set: self.0.clone(),
            id,
        })
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        self.set.lock().expect("backup locks").remove(&self.id);
    }
}

// ---------------------------------------------------------------------------
// Authorization: what each call needs (pure, tested below)
// ---------------------------------------------------------------------------

/// A target decides where a workspace's data goes: administrators only.
pub fn need_set_target(ws: Uuid) -> Need {
    Need::apply().admin().workspace(ws)
}

/// Taking or verifying a backup changes nothing in the service: apply scope in the
/// workspace, in any environment (bots may back up prod).
pub fn need_run(ws: Uuid) -> Need {
    Need::apply().workspace(ws)
}

/// A schedule writes units into the environment, like any other change there.
pub fn need_schedule(ws: Uuid, env: CoreEnv) -> Need {
    Need::apply().env(env).workspace(ws)
}

/// Deleting a backup removes data a restore could need: apply in the backup's
/// environment, like any destructive change there (in prod and staging an
/// administrator behind a human token).
pub fn need_delete_backup(ws: Uuid, env: Option<CoreEnv>) -> Need {
    Need::apply().env_opt(env).workspace(ws)
}

/// Planning a restore; applying it needs [`need_apply_restore`].
pub fn need_plan_restore(ws: Uuid, env: CoreEnv) -> Need {
    Need::plan().env(env).workspace(ws)
}

/// Applying a restore plan: the same bar as any apply in that environment (in prod and
/// staging an administrator behind a human token).
pub fn need_apply_restore(env: Option<CoreEnv>) -> Need {
    Need::apply().env_opt(env)
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn ts<F: From<buffa_types::Timestamp>>(t: OffsetDateTime) -> F {
    buffa_types::Timestamp {
        seconds: t.unix_timestamp(),
        nanos: 0,
        ..Default::default()
    }
    .into()
}

fn ts_opt<F: From<buffa_types::Timestamp> + Default>(t: Option<OffsetDateTime>) -> F {
    t.map(ts).unwrap_or_default()
}

/// `20261214T100000Z`
fn stamp(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// `2026-12-14T10:00:00Z`
fn rfc3339(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn short(id: Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

fn precondition(msg: impl Into<String>) -> ConnectError {
    ConnectError::new(ErrorCode::FailedPrecondition, msg)
}

/// Human size: `12.3 MiB`.
pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// An audit row for work the panel does on its own (timers).
async fn audit_system(
    state: &State,
    principal: &str,
    action: &str,
    target: &str,
    ok: bool,
    detail: String,
) {
    let row = maurice_db::AuditRow {
        id: Uuid::now_v7(),
        at: OffsetDateTime::now_utc(),
        user_id: None,
        principal: principal.into(),
        action: action.into(),
        target: target.into(),
        tier: "timer".into(),
        outcome: if ok { "ok" } else { "failed" }.into(),
        detail,
    };
    if let Err(e) = state.store.insert_audit(&row).await {
        tracing::error!(error = %e, action, "audit row not written");
    }
}

// ---------------------------------------------------------------------------
// Subjects and targets
// ---------------------------------------------------------------------------

/// A service that can be backed up, with the names it is addressed by on the host.
pub(crate) struct Subject {
    pub ws: WorkspaceRow,
    pub user: UserRef,
    pub full: maurice_db::ServiceFull,
    pub env: CoreEnv,
    /// `prod-postgres`
    pub stem: String,
    /// `shop-prod`
    pub network: String,
    /// Image the service runs now.
    pub image: String,
}

impl Subject {
    fn id(&self) -> Uuid {
        self.full.service.id
    }
    fn name(&self) -> &str {
        &self.full.service.name
    }
    fn path(&self) -> String {
        format!("{}/{}/{}", self.ws.name, self.env, self.name())
    }
}

pub(crate) async fn subject(
    state: &State,
    service_id: Uuid,
) -> Result<(Subject, Loaded), ConnectError> {
    let Some(full) = state
        .store
        .get_service(service_id)
        .await
        .map_err(internal)?
    else {
        return Err(not_found("service", &service_id.to_string()));
    };
    let loaded = load(state, full.project.workspace_id).await?;
    let env = core_env(&full.environment)?;
    let core = loaded.core();
    let core_svc = core
        .environment(env)
        .and_then(|e| e.services().find(|s| s.name == full.service.name))
        .ok_or_else(|| internal("service missing from model"))?;
    if full.service.kind != "stateful"
        || maurice_core::refs::engine_of(core_svc) != maurice_core::refs::Engine::Postgres
    {
        return Err(precondition(format!(
            "{}/{}: only stateful PostgreSQL services can be backed up so far",
            env, full.service.name
        )));
    }
    let image = match state
        .store
        .latest_deployment(full.service.id)
        .await
        .map_err(internal)?
    {
        Some(d) => d.image_digest,
        None => full.service.image_ref.clone().unwrap_or_default(),
    };
    let stem = maurice_quadlet::unit_stem(env, &full.service.name);
    let network = core.network_name(env);
    let user = loaded.user.clone();
    Ok((
        Subject {
            ws: loaded.ws.clone(),
            user,
            full,
            env,
            stem,
            network,
            image,
        },
        loaded,
    ))
}

/// The target a call means: the named one, the service's schedule target, or the
/// workspace's only target.
async fn resolve_target(
    state: &State,
    workspace_id: Uuid,
    service_id: Option<Uuid>,
    name: &str,
) -> Result<BackupTargetRow, ConnectError> {
    let targets = state
        .store
        .list_backup_targets(workspace_id)
        .await
        .map_err(internal)?;
    if !name.is_empty() {
        return targets
            .into_iter()
            .find(|t| t.name == name)
            .ok_or_else(|| not_found("backup target", name));
    }
    if let Some(sid) = service_id
        && let Some(p) = state.store.get_backup_policy(sid).await.map_err(internal)?
        && let Some(t) = targets.iter().find(|t| t.id == p.target_id)
    {
        return Ok(t.clone());
    }
    match targets.len() {
        1 => Ok(targets.into_iter().next().expect("one target")),
        0 => Err(precondition(
            "this workspace has no backup target; add one with `marik backup target set`",
        )),
        _ => Err(invalid(
            "this workspace has several backup targets; say which",
        )),
    }
}

/// The target as rclone sees it, with its credentials freshly pushed to podman as
/// secrets of the workspace user (so a rotated key takes effect on the next run).
async fn s3_for(
    state: &State,
    user: &UserRef,
    target: &BackupTargetRow,
    network: &str,
) -> anyhow::Result<S3> {
    let (id_name, secret_name) = engine::credential_secret_names(&target.name);
    let key_id = state.master_key.open(&target.access_key_enc)?;
    let secret = state.master_key.open(&target.secret_key_enc)?;
    state.agent.set_secret(user, &id_name, &key_id).await?;
    state.agent.set_secret(user, &secret_name, &secret).await?;
    Ok(S3 {
        endpoint: target.endpoint.clone(),
        bucket: target.bucket.clone(),
        region: target.region.clone(),
        key_id_secret: id_name,
        secret_key_secret: secret_name,
        network: network.to_string(),
    })
}

/// List the target's bucket (prefix) with its credentials before it is saved, from
/// each environment network of the workspace until one reaches the endpoint (an
/// endpoint may be a service name that resolves in one environment only). The
/// credential secrets pushed for the check are removed again when it fails; every
/// later use pushes them anew from the stored target.
async fn check_target(
    state: &State,
    loaded: &Loaded,
    target: &BackupTargetRow,
) -> Result<(), String> {
    let core = loaded.core();
    let mut problem = None;
    for env in &loaded.environments {
        let Some(env) = CoreEnv::parse(&env.name) else {
            continue;
        };
        let network = core.network_name(env);
        let r = async {
            let s3 = s3_for(state, &loaded.user, target, &network).await?;
            s3.check(&*state.agent, &loaded.user, &target.prefix).await
        }
        .await;
        match r {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(p @ engine::TargetProblem::Unreachable(_))) => problem = Some(p),
            Ok(Err(p)) => {
                problem = Some(p);
                break;
            }
            Err(e) => {
                problem = Some(engine::TargetProblem::Other(e.to_string()));
                break;
            }
        }
    }
    let (id_name, secret_name) = engine::credential_secret_names(&target.name);
    for name in [id_name, secret_name] {
        if let Err(e) = state.agent.remove_secret(&loaded.user, &name).await {
            tracing::warn!(error = %e, secret = name, "removing the credentials of a failed target check");
        }
    }
    let Some(problem) = problem else {
        return Err("the workspace has no environment to check the target from".into());
    };
    Err(format!(
        "{}; nothing was saved (pass --no-check to save it anyway)",
        problem.message(&target.endpoint, &target.bucket)
    ))
}

async fn workspace_user(
    state: &State,
    workspace_id: Uuid,
) -> anyhow::Result<(WorkspaceRow, UserRef)> {
    let ws = state
        .store
        .get_workspace(workspace_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("workspace vanished"))?;
    let user = UserRef {
        name: ws.unix_user.clone(),
        uid: ws.uid as u32,
    };
    Ok((ws, user))
}

async fn target_of(state: &State, row: &BackupRow) -> anyhow::Result<BackupTargetRow> {
    let id = row
        .target_id
        .ok_or_else(|| anyhow::anyhow!("the backup's target was deleted"))?;
    state
        .store
        .get_backup_target(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the backup's target was deleted"))
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

async fn job_start(state: &State, backup_id: Uuid, op: &str, by: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    state
        .store
        .insert_backup_job(&BackupJobRow {
            id,
            backup_id,
            op: op.into(),
            status: "running".into(),
            detail: serde_json::json!({}),
            error: None,
            created_by: by.into(),
            started_at: OffsetDateTime::now_utc(),
            finished_at: None,
        })
        .await?;
    Ok(id)
}

async fn job_finish<T>(state: &State, job: Uuid, r: &anyhow::Result<T>, detail: serde_json::Value) {
    let (status, error) = match r {
        Ok(_) => ("succeeded", None),
        Err(e) => ("failed", Some(format!("{e:#}"))),
    };
    if let Err(e) = state
        .store
        .finish_backup_job(job, status, &detail, error.as_deref())
        .await
    {
        tracing::error!(error = %e, "backup job not recorded");
    }
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

/// Record a new backup as running; the work is [`execute_backup`].
pub(crate) async fn start_backup(
    state: &State,
    subj: &Subject,
    target: &BackupTargetRow,
    trigger: &str,
    created_by: &str,
) -> anyhow::Result<BackupRow> {
    let id = Uuid::now_v7();
    let now = OffsetDateTime::now_utc();
    let key = maurice_core::backup::object_key(
        &target.prefix,
        &subj.ws.name,
        subj.env.as_str(),
        subj.name(),
        &stamp(now),
        &id.to_string(),
    );
    let row = BackupRow {
        id,
        workspace_id: subj.ws.id,
        service_id: Some(subj.id()),
        service_name: subj.name().to_string(),
        environment: subj.env.to_string(),
        target_id: Some(target.id),
        kind: KIND_POSTGRES.into(),
        trigger: trigger.into(),
        status: "running".into(),
        manifest_key: maurice_core::backup::manifest_key(&key),
        object_key: key,
        size_bytes: None,
        sha256: None,
        manifest: None,
        error: None,
        verify_status: "none".into(),
        verify_detail: None,
        verified_at: None,
        created_by: created_by.into(),
        started_at: now,
        finished_at: None,
        deleted_at: None,
    };
    state.store.insert_backup(&row).await?;
    Ok(row)
}

/// Take the dump, upload it and its manifest, and record the outcome on the row.
pub(crate) async fn execute_backup(
    state: &State,
    subj: &Subject,
    target: &BackupTargetRow,
    row: &BackupRow,
) -> anyhow::Result<Manifest> {
    let job = job_start(state, row.id, "backup", &row.created_by).await?;
    let r = dump_to_s3(state, subj, target, row).await;
    match &r {
        Ok(m) => {
            let manifest = serde_json::to_value(m)?;
            state
                .store
                .finish_backup(
                    row.id,
                    "succeeded",
                    Some(m.dump.size as i64),
                    Some(&m.dump.sha256),
                    Some(&manifest),
                    None,
                )
                .await?;
            job_finish(
                state,
                job,
                &r,
                serde_json::json!({
                    "size": m.dump.size,
                    "sha256": m.dump.sha256,
                    "tables": m.tables.len(),
                    "rows": m.total_rows(),
                    "object_key": row.object_key,
                }),
            )
            .await;
            tracing::info!(backup = %row.id, service = %subj.path(), size = m.dump.size, "backup succeeded");
        }
        Err(e) => {
            let msg = format!("{e:#}");
            tracing::warn!(backup = %row.id, service = %subj.path(), error = %msg, "backup failed");
            state
                .store
                .finish_backup(row.id, "failed", None, None, None, Some(&msg))
                .await?;
            job_finish(state, job, &r, serde_json::json!({})).await;
            // A partial object is worth nothing; remove what may have been written.
            if let Ok(s3) = s3_for(state, &subj.user, target, &subj.network).await {
                let _ = s3.delete(&*state.agent, &subj.user, &row.object_key).await;
                let _ = s3
                    .delete(&*state.agent, &subj.user, &row.manifest_key)
                    .await;
            }
        }
    }
    r
}

/// The pipeline: a psql session exports a snapshot and keeps its transaction open;
/// `pg_dump --snapshot` streams through the panel into `rclone rcat` while the same
/// session counts every table in that snapshot.
async fn dump_to_s3(
    state: &State,
    subj: &Subject,
    target: &BackupTargetRow,
    row: &BackupRow,
) -> anyhow::Result<Manifest> {
    let agent: &dyn Agent = &*state.agent;
    let s3 = s3_for(state, &subj.user, target, &subj.network).await?;
    let mut psql = Psql::open(agent, &subj.user, &subj.stem, None).await?;
    psql.run("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;")
        .await?;
    let snapshot = psql.value("SELECT pg_export_snapshot();").await?;
    anyhow::ensure!(
        !snapshot.is_empty() && snapshot.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "unexpected snapshot id '{snapshot}'"
    );
    let server_version = psql.value("SHOW server_version;").await?;
    let database = psql.value("SELECT current_database();").await?;

    let dump = agent
        .spawn_in_service(
            &subj.user,
            &subj.stem,
            &engine::pg_dump_command(&snapshot),
            STREAM_MAX,
        )
        .await?;
    let upload = match s3.upload(agent, &subj.user, &row.object_key).await {
        Ok(u) => u,
        Err(e) => {
            drop(dump);
            return Err(e);
        }
    };
    let up_stdin = upload
        .stdin
        .ok_or_else(|| anyhow::anyhow!("upload started without stdin"))?;
    let (pumped, counts) = tokio::join!(
        engine::pump(dump.stdout, up_stdin),
        psql.run(engine::COUNT_SQL)
    );
    let dump_exit = dump.exit.await?;
    let up_exit = upload.exit.await?;
    // The snapshot may go now; the dump has it.
    let _ = psql.run("COMMIT;").await;
    let _ = psql.close().await;
    anyhow::ensure!(
        dump_exit.success(),
        "pg_dump failed: {}",
        engine::last_line(&dump_exit.stderr)
    );
    anyhow::ensure!(
        up_exit.success(),
        "upload failed: {}",
        engine::last_line(&up_exit.stderr)
    );
    let pumped = pumped.map_err(|e| anyhow::anyhow!("streaming the dump: {e}"))?;
    let tables = engine::parse_counts(&counts?)?;
    anyhow::ensure!(pumped.size > 0, "pg_dump produced no output");
    // What the store holds must be what went through the pipe.
    let stored = s3.size(agent, &subj.user, &row.object_key).await?;
    anyhow::ensure!(
        stored == pumped.size,
        "the stored object has {stored} bytes, {} were sent",
        pumped.size
    );
    let mut tables = tables;
    tables.sort();
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        kind: KIND_POSTGRES.into(),
        backup_id: row.id.to_string(),
        workspace: subj.ws.name.clone(),
        environment: subj.env.to_string(),
        service: subj.name().to_string(),
        image: subj.image.clone(),
        created_at: rfc3339(row.started_at),
        consistency: "snapshot".into(),
        engine: EngineInfo {
            server_version,
            database,
            snapshot,
        },
        dump: DumpInfo {
            key: row.object_key.clone(),
            format: "pg_dump-custom".into(),
            size: pumped.size,
            sha256: pumped.sha256,
        },
        tables,
    };
    let text = serde_json::to_vec_pretty(&manifest)?;
    s3.put_bytes(agent, &subj.user, &row.manifest_key, &text)
        .await?;
    Ok(manifest)
}

/// Run a backup to the end, holding the service's lock: for timers and safety backups.
pub(crate) async fn backup_now(
    state: &State,
    subj: &Subject,
    target: &BackupTargetRow,
    trigger: &str,
    created_by: &str,
) -> anyhow::Result<(BackupRow, Manifest)> {
    let row = start_backup(state, subj, target, trigger, created_by).await?;
    let m = execute_backup(state, subj, target, &row).await?;
    // The row as recorded now (status, checksum), not as it was started.
    let row = state
        .store
        .get_backup(row.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("backup row vanished"))?;
    Ok((row, m))
}

// ---------------------------------------------------------------------------
// Verify
// ---------------------------------------------------------------------------

/// How a verification ended; stored as the backup's `verify_detail`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub passed: bool,
    pub summary: String,
    pub sha256_matches: bool,
    pub size_matches: bool,
    /// The manifest in the bucket names the checksum the panel recorded.
    pub manifest_matches_record: bool,
    pub comparison: Comparison,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl VerifyOutcome {
    fn failed(error: String) -> Self {
        Self {
            passed: false,
            summary: format!("failed: {error}"),
            sha256_matches: false,
            size_matches: false,
            manifest_matches_record: false,
            comparison: Comparison::default(),
            error: Some(error),
        }
    }
}

/// Judge a restore: checksums, sizes and every table's count.
pub fn judge(
    manifest: &Manifest,
    recorded_sha256: Option<&str>,
    restored_size: u64,
    restored_sha256: &str,
    actual: &[TableCount],
) -> VerifyOutcome {
    let comparison = maurice_core::backup::compare_counts(&manifest.tables, actual);
    let sha256_matches = restored_sha256 == manifest.dump.sha256;
    let size_matches = restored_size == manifest.dump.size;
    let manifest_matches_record = recorded_sha256 == Some(manifest.dump.sha256.as_str());
    let passed = sha256_matches && size_matches && manifest_matches_record && comparison.passed();
    let mut notes = Vec::new();
    if !sha256_matches {
        notes.push("checksum of the dump differs from the manifest".to_string());
    }
    if !size_matches {
        notes.push(format!(
            "dump has {restored_size} bytes, the manifest says {}",
            manifest.dump.size
        ));
    }
    if !manifest_matches_record {
        notes.push("the manifest in the bucket does not match the panel's record".to_string());
    }
    notes.push(comparison.summary());
    VerifyOutcome {
        passed,
        summary: format!(
            "{}: {}",
            if passed { "passed" } else { "failed" },
            notes.join("; ")
        ),
        sha256_matches,
        size_matches,
        manifest_matches_record,
        comparison,
        error: None,
    }
}

/// Restore a backup into a scratch container of the image the dump came from and
/// compare. The scratch container is removed whatever happens.
pub(crate) async fn execute_verify(
    state: &State,
    row: &BackupRow,
    created_by: &str,
) -> anyhow::Result<VerifyOutcome> {
    state
        .store
        .set_backup_verify(row.id, "running", None)
        .await?;
    let job = job_start(state, row.id, "verify", created_by).await?;
    let outcome = match verify_inner(state, row).await {
        Ok(o) => o,
        Err(e) => VerifyOutcome::failed(format!("{e:#}")),
    };
    let detail = serde_json::to_value(&outcome)?;
    state
        .store
        .set_backup_verify(
            row.id,
            if outcome.passed { "passed" } else { "failed" },
            Some(&detail),
        )
        .await?;
    let r: anyhow::Result<()> = if outcome.passed {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", outcome.summary))
    };
    job_finish(state, job, &r, detail).await;
    tracing::info!(backup = %row.id, passed = outcome.passed, summary = %outcome.summary, "verify finished");
    Ok(outcome)
}

async fn verify_inner(state: &State, row: &BackupRow) -> anyhow::Result<VerifyOutcome> {
    anyhow::ensure!(row.status == "succeeded", "backup did not succeed");
    anyhow::ensure!(row.deleted_at.is_none(), "backup was deleted");
    let agent: &dyn Agent = &*state.agent;
    let (ws, user) = workspace_user(state, row.workspace_id).await?;
    let target = target_of(state, row).await?;
    let network = format!("{}-{}", ws.name, row.environment);
    let s3 = s3_for(state, &user, &target, &network).await?;
    let bytes = s3.get_bytes(agent, &user, &row.manifest_key).await?;
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow::anyhow!("manifest is not readable: {e}"))?;
    anyhow::ensure!(
        manifest.format <= MANIFEST_FORMAT,
        "manifest format {} is newer than this panel",
        manifest.format
    );
    let name = format!("{SCRATCH_PREFIX}v-{}", short(row.id));
    agent
        .start_scratch(
            &user,
            &ScratchSpec {
                name: name.clone(),
                image: manifest.image.clone(),
                env: vec![
                    // No network and nothing to protect: the server lives for the check.
                    ("POSTGRES_HOST_AUTH_METHOD".into(), "trust".into()),
                    ("POSTGRES_DB".into(), "verify".into()),
                ],
            },
        )
        .await?;
    let r = async {
        wait_ready(agent, &user, &name, Duration::from_secs(180)).await?;
        let pumped =
            restore_stream(agent, &user, &s3, &row.object_key, &name, "verify", true).await?;
        let mut psql = Psql::open(agent, &user, &name, Some("verify")).await?;
        let lines = psql.run(engine::COUNT_SQL).await?;
        let _ = psql.close().await;
        let actual = engine::parse_counts(&lines)?;
        Ok::<_, anyhow::Error>(judge(
            &manifest,
            row.sha256.as_deref(),
            pumped.size,
            &pumped.sha256,
            &actual,
        ))
    }
    .await;
    if let Err(e) = agent.remove_scratch(&user, &name).await {
        tracing::warn!(error = %e, %name, "scratch container not removed");
    }
    r
}

/// Wait until a PostgreSQL container accepts TCP connections. The image's init phase
/// runs a temporary server on the Unix socket only, so a socket check passes too early.
async fn wait_ready(
    agent: &dyn Agent,
    user: &UserRef,
    stem: &str,
    max: Duration,
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let cmd: Vec<String> = ["pg_isready", "-q", "-h", "127.0.0.1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut last = String::from("not started");
    while started.elapsed() < max {
        match agent
            .exec_in_service(user, stem, &cmd, b"", Duration::from_secs(10))
            .await
        {
            Ok(o) if o.exit_code == 0 => return Ok(()),
            Ok(o) => last = format!("pg_isready exit {}", o.exit_code),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    anyhow::bail!(
        "{stem} did not accept connections within {}s ({last})",
        max.as_secs()
    )
}

/// Stream an object from the bucket into `pg_restore` inside a container.
async fn restore_stream(
    agent: &dyn Agent,
    user: &UserRef,
    s3: &S3,
    key: &str,
    stem: &str,
    database: &str,
    portable: bool,
) -> anyhow::Result<engine::Pumped> {
    let restore = agent
        .spawn_in_service(
            user,
            stem,
            &engine::pg_restore_command(database, portable),
            STREAM_MAX,
        )
        .await?;
    let download = s3.download(agent, user, key).await?;
    let stdin = restore
        .stdin
        .ok_or_else(|| anyhow::anyhow!("pg_restore started without stdin"))?;
    let pumped = engine::pump(download.stdout, stdin).await;
    let restore_exit = restore.exit.await?;
    let download_exit = download.exit.await?;
    anyhow::ensure!(
        restore_exit.success(),
        "pg_restore failed: {}",
        engine::last_line(&restore_exit.stderr)
    );
    anyhow::ensure!(
        download_exit.success(),
        "download failed: {}",
        engine::last_line(&download_exit.stderr)
    );
    pumped.map_err(|e| anyhow::anyhow!("streaming the dump: {e}"))
}

// ---------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------

/// Delete what the policy no longer keeps, among this service's good backups on this
/// target. Backups that failed verification are left for an operator to look at.
async fn apply_retention(
    state: &State,
    subj: &Subject,
    s3: &S3,
    target_id: Uuid,
    r: Retention,
    by: &str,
) -> anyhow::Result<Vec<Uuid>> {
    if r.keeps_everything() {
        return Ok(vec![]);
    }
    let rows: Vec<BackupRow> = state
        .store
        .list_backups(subj.id(), false, 100_000)
        .await?
        .into_iter()
        .filter(|b| {
            b.status == "succeeded" && b.target_id == Some(target_id) && b.verify_status != "failed"
        })
        .collect();
    let taken: Vec<i64> = rows.iter().map(|b| b.started_at.unix_timestamp()).collect();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut deleted = Vec::new();
    for i in maurice_core::backup::expired(&taken, r, now) {
        let b = &rows[i];
        let job = job_start(state, b.id, "delete", by).await?;
        let res = async {
            s3.delete(&*state.agent, &subj.user, &b.object_key).await?;
            // A missing manifest must not keep the dump's row alive.
            if let Err(e) = s3.delete(&*state.agent, &subj.user, &b.manifest_key).await {
                tracing::warn!(error = %e, backup = %b.id, "manifest not deleted");
            }
            state.store.mark_backup_deleted(b.id).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        job_finish(state, job, &res, serde_json::json!({"reason": "retention"})).await;
        if res.is_ok() {
            deleted.push(b.id);
        }
    }
    Ok(deleted)
}

/// A scheduled run, as the timer asks for it: backup, verify (if the policy says so),
/// then retention, only when everything before succeeded.
pub(crate) async fn scheduled_run(
    state: &State,
    uid: u32,
    service_id: Uuid,
) -> anyhow::Result<String> {
    let ws = state
        .store
        .get_workspace_by_uid(uid as i32)
        .await?
        .ok_or_else(|| anyhow::anyhow!("uid {uid} is not a workspace user"))?;
    let (subj, _) = subject(state, service_id)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message.clone().unwrap_or_default()))?;
    // A workspace user may only trigger its own services.
    anyhow::ensure!(
        subj.ws.id == ws.id,
        "service {service_id} does not belong to workspace {}",
        ws.name
    );
    let policy = state
        .store
        .get_backup_policy(service_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("{} has no backup schedule", subj.path()))?;
    let target = state
        .store
        .get_backup_target(policy.target_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the schedule's target is gone"))?;
    let by = format!("timer:{}", ws.unix_user);
    let _lock = state.backup_locks.try_lock(service_id)?;
    let r = async {
        let (row, m) = backup_now(state, &subj, &target, "schedule", &by).await?;
        let mut summary = format!(
            "backup {} of {}: {}, {} tables, {} rows",
            row.id,
            subj.path(),
            human_size(m.dump.size),
            m.tables.len(),
            m.total_rows()
        );
        if policy.verify {
            let v = execute_verify(state, &row, &by).await?;
            anyhow::ensure!(
                v.passed,
                "{summary}; verification {}; retention skipped",
                v.summary
            );
            summary.push_str(&format!("; verified ({})", v.comparison.summary()));
        }
        let s3 = s3_for(state, &subj.user, &target, &subj.network).await?;
        let retention = Retention {
            keep_last: policy.keep_last.max(0) as u32,
            keep_daily_days: policy.keep_daily_days.max(0) as u32,
        };
        let deleted = apply_retention(state, &subj, &s3, target.id, retention, &by).await?;
        if !deleted.is_empty() {
            summary.push_str(&format!("; retention deleted {}", deleted.len()));
        }
        Ok::<_, anyhow::Error>(summary)
    }
    .await;
    audit_system(
        state,
        &by,
        "backup.scheduled",
        &subj.path(),
        r.is_ok(),
        match &r {
            Ok(s) => s.clone(),
            Err(e) => format!("{e:#}"),
        },
    )
    .await;
    r
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

/// Stop and remove a service's backup timer units, if any (schedule off, service deleted).
pub(crate) async fn remove_schedule_units(
    state: &State,
    user: &UserRef,
    unit_stem: &str,
) -> anyhow::Result<bool> {
    let stem = format!("maurice-backup-{unit_stem}");
    let timer = format!("{stem}.timer");
    let present = state
        .agent
        .read_user_systemd_unit(user, &timer)
        .await?
        .is_some();
    if !present {
        return Ok(false);
    }
    let _ = state.agent.disable_timer(user, &timer).await;
    for f in [timer, format!("{stem}.service")] {
        match state.agent.remove_user_systemd_unit(user, &f).await {
            Ok(()) | Err(maurice_agent::AgentError::NoSuchUnit(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    state.agent.daemon_reload(user).await?;
    Ok(true)
}

fn schedule_to_proto(
    subj: &Subject,
    policy: Option<&BackupPolicyRow>,
    target: Option<&str>,
) -> BackupSchedule {
    let stem = maurice_quadlet::backup_unit_stem(subj.env, subj.name());
    match policy {
        Some(p) => BackupSchedule {
            service_id: subj.id().to_string(),
            enabled: true,
            target: target.unwrap_or_default().to_string(),
            on_calendar: p.on_calendar.clone(),
            keep_last: p.keep_last.max(0) as u32,
            keep_daily_days: p.keep_daily_days.max(0) as u32,
            verify: p.verify,
            timer_unit: format!("{stem}.timer"),
            ..Default::default()
        },
        None => BackupSchedule {
            service_id: subj.id().to_string(),
            enabled: false,
            ..Default::default()
        },
    }
}

// ---------------------------------------------------------------------------
// Restore plans
// ---------------------------------------------------------------------------

/// What a restore plan does when applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BackupOp {
    /// Create a new service from the source's definition and restore into it.
    RestoreScratch {
        backup_id: Uuid,
        environment_id: Uuid,
        project_id: Uuid,
        project_name: String,
        service: Box<maurice_db::ServiceRow>,
        ports: Vec<maurice_db::PortRow>,
        env: Vec<maurice_db::EnvVarRow>,
        units: Vec<crate::services::UnitText>,
        unit: String,
        image: String,
        /// The source's declared volumes, renamed for the copy (0009).
        #[serde(default)]
        volumes: Vec<maurice_db::VolumeRow>,
    },
    /// Replace the service's database with the backup's.
    RestoreInPlace {
        backup_id: Uuid,
        service_id: Uuid,
        safety_backup: bool,
        /// Units of services that reference this one; stopped around the swap.
        dependents: Vec<String>,
    },
}

/// Services of the same environment that use this one and lose their connections
/// during an in-place restore: env values that reference it (`{{postgres.url}}`),
/// directly, inside a template or through the variables a template uses, and services
/// that declare `depends_on` it. Jobs are left out: they are not running, and starting
/// one again would run it again.
pub(crate) fn dependents_of(loaded: &Loaded, env: CoreEnv, service: &str) -> Vec<String> {
    let core = loaded.core();
    let Some(e) = core.environment(env) else {
        return vec![];
    };
    dependents_in(e, service)
        .into_iter()
        .map(|s| format!("{}.service", maurice_quadlet::unit_stem(env, &s)))
        .collect()
}

fn dependents_in(e: &maurice_core::Environment, service: &str) -> Vec<String> {
    let names_it =
        |r: &String| maurice_core::validate::parse_ref(r).is_some_and(|(t, _)| t == service);
    let mut out: Vec<String> = e
        .services()
        .filter(|s| s.name != service && s.kind != maurice_core::ServiceKind::Job)
        .filter(|s| {
            s.depends_on.iter().any(|d| d.service == service)
                || s.env.iter().any(|v| match &v.value {
                    maurice_core::EnvValue::Ref(r) => names_it(r),
                    maurice_core::EnvValue::Template(t) => {
                        maurice_core::template::refs_reached(&e.bindings, t)
                            .iter()
                            .any(names_it)
                    }
                    _ => false,
                })
        })
        .map(|s| s.name.clone())
        .collect();
    out.sort();
    out
}

fn backup_line(b: &BackupRow) -> String {
    let m: Option<Manifest> = b
        .manifest
        .clone()
        .and_then(|v| serde_json::from_value(v).ok());
    format!(
        "backup {} of {} (taken {}, {}, {} tables, {} rows, verify {})",
        b.id,
        b.service_name,
        rfc3339(b.started_at),
        human_size(b.size_bytes.unwrap_or(0).max(0) as u64),
        m.as_ref().map(|m| m.tables.len()).unwrap_or(0),
        m.as_ref().map(|m| m.total_rows()).unwrap_or(0),
        b.verify_status
    )
}

async fn plan_scratch(
    state: &State,
    p: &Principal,
    row: &BackupRow,
    subj: &Subject,
    loaded: &Loaded,
    requested: &str,
) -> Result<Plan, ConnectError> {
    let name = if requested.is_empty() {
        let base: String = subj.name().chars().take(50).collect();
        format!("{}-r{}", base.trim_end_matches('-'), short(row.id))
    } else {
        requested.to_string()
    };
    if !maurice_core::validate::is_dns_label(&name) {
        return Err(invalid(format!("'{name}' is not a valid service name")));
    }
    let environment_id = subj.full.service.environment_id;
    if loaded
        .services
        .iter()
        .any(|s| s.service.name == name && s.service.environment_id == environment_id)
    {
        return Err(invalid(format!(
            "{}/{name} already exists; pass another name",
            subj.env
        )));
    }
    if subj.full.service.source_kind != "image" {
        return Err(precondition(
            "only services from an image can be restored into a scratch copy",
        ));
    }
    let new_id = Uuid::now_v7();
    let mut service = subj.full.service.clone();
    service.id = new_id;
    service.name = name.clone();
    service.created_at = OffsetDateTime::now_utc();
    // Marks the copy as disposable: deleting it removes its volumes too.
    service.restored_from = Some(row.id);
    // Pin the image the source runs now (what the dump came from, usually).
    service.image_ref = Some(subj.image.clone());
    let ports: Vec<maurice_db::PortRow> = subj
        .full
        .ports
        .iter()
        .map(|pr| maurice_db::PortRow {
            id: Uuid::now_v7(),
            service_id: new_id,
            container_port: pr.container_port,
            // Never published: a scratch copy is for inspection inside the workspace.
            published: false,
            host_ip: None,
            host_port: None,
        })
        .collect();
    let env: Vec<maurice_db::EnvVarRow> = subj
        .full
        .env
        .iter()
        .map(|e| maurice_db::EnvVarRow {
            id: Uuid::now_v7(),
            service_id: new_id,
            ..e.clone()
        })
        .collect();
    // Same mounts as the source (fresh volumes of the copy's own name), no dependencies.
    let volumes: Vec<maurice_db::VolumeRow> = subj
        .full
        .volumes
        .iter()
        .map(|v| maurice_db::VolumeRow {
            id: Uuid::now_v7(),
            service_id: new_id,
            ..v.clone()
        })
        .collect();
    let new_full = maurice_db::ServiceFull {
        service: service.clone(),
        project: subj.full.project.clone(),
        environment: subj.env.to_string(),
        ports: ports.clone(),
        env: env.clone(),
        routes: vec![],
        depends_on: vec![],
        volumes: volumes.clone(),
    };
    let core_svc = model_map::service_to_core(&new_full, &loaded.secret_podman_name());
    let mut core = loaded.core();
    if let Some(e) = core.environments.iter_mut().find(|e| e.env == subj.env)
        && let Some(pr) = e
            .projects
            .iter_mut()
            .find(|pr| pr.name == subj.full.project.name)
    {
        pr.services.push(core_svc.clone());
    }
    let image = subj.image.clone();
    let version = maurice_quadlet::image_version(&image);
    let units = crate::services::render_units(&core, subj.env, &core_svc, &image, &version, false)?;
    let stem = maurice_quadlet::unit_stem(subj.env, &name);
    let unit = format!("{stem}.service");
    let mut changes: Vec<StoredChange> = units
        .iter()
        .map(|u| StoredChange {
            kind: "write_unit".into(),
            target: format!("{}/{}", subj.ws.unix_user, u.file_name),
            diff: unit_diff(None, &u.content),
            destructive: false,
        })
        .collect();
    changes.push(StoredChange {
        kind: "start_unit".into(),
        target: format!("{unit} ← {image}"),
        diff: String::new(),
        destructive: false,
    });
    changes.push(StoredChange {
        kind: "restore".into(),
        target: format!(
            "{} → {}/{name} (new service, not published)",
            backup_line(row),
            subj.env
        ),
        diff: String::new(),
        destructive: false,
    });
    let payload = PlanPayload::Backup {
        workspace_id: subj.ws.id,
        environment: subj.env.to_string(),
        op: BackupOp::RestoreScratch {
            backup_id: row.id,
            environment_id,
            project_id: subj.full.project.id,
            project_name: subj.full.project.name.clone(),
            service: Box::new(service),
            ports,
            env,
            units,
            unit,
            image,
            volumes,
        },
    };
    store_plan(state, p, subj.ws.id, payload, changes, vec![]).await
}

async fn plan_in_place(
    state: &State,
    p: &Principal,
    row: &BackupRow,
    subj: &Subject,
    loaded: &Loaded,
    skip_safety: bool,
) -> Result<Plan, ConnectError> {
    let dependents = dependents_of(loaded, subj.env, subj.name());
    let mut running = Vec::new();
    for u in &dependents {
        let active = state
            .agent
            .unit_status(&subj.user, u)
            .await
            .map(|s| s.active_state == "active")
            .unwrap_or(false);
        if active {
            running.push(u.clone());
        }
    }
    if row.target_id.is_none() {
        return Err(precondition("the backup's target was deleted"));
    }
    let mut changes = Vec::new();
    if !skip_safety {
        changes.push(StoredChange {
            kind: "backup".into(),
            target: format!(
                "safety backup of {} first (the restore stops if it fails)",
                subj.path()
            ),
            diff: String::new(),
            destructive: false,
        });
    }
    changes.push(StoredChange {
        kind: "restore".into(),
        target: format!(
            "{} into a side database of {} (the live database is untouched until the swap)",
            backup_line(row),
            subj.path()
        ),
        diff: String::new(),
        destructive: false,
    });
    for u in &running {
        changes.push(StoredChange {
            kind: "stop_unit".into(),
            target: format!("{u} (references {})", subj.name()),
            diff: String::new(),
            destructive: false,
        });
    }
    changes.push(StoredChange {
        kind: "restore".into(),
        target: format!(
            "replace the database of {} with the restored copy; its current contents are {}",
            subj.path(),
            if skip_safety {
                "kept aside as <db>__pre_<id> (no safety backup)"
            } else {
                "dropped after the swap (the safety backup holds them)"
            }
        ),
        diff: String::new(),
        destructive: true,
    });
    for u in &running {
        changes.push(StoredChange {
            kind: "start_unit".into(),
            target: u.clone(),
            diff: String::new(),
            destructive: false,
        });
    }
    let payload = PlanPayload::Backup {
        workspace_id: subj.ws.id,
        environment: subj.env.to_string(),
        op: BackupOp::RestoreInPlace {
            backup_id: row.id,
            service_id: subj.id(),
            safety_backup: !skip_safety,
            dependents,
        },
    };
    store_plan(state, p, subj.ws.id, payload, changes, vec![]).await
}

fn ev(i: usize, status: apply_event::Status, detail: impl Into<String>) -> ApplyEvent {
    ApplyEvent {
        change_index: i as u32,
        status: status.into(),
        detail: detail.into(),
        ..Default::default()
    }
}

/// Apply a restore plan (called from plan apply).
pub(crate) async fn execute_op(
    state: &State,
    plan_id: Uuid,
    workspace_id: Uuid,
    environment: &str,
    op: BackupOp,
    events: &mut Vec<ApplyEvent>,
    by: &str,
) -> anyhow::Result<()> {
    match op {
        BackupOp::RestoreScratch {
            backup_id,
            environment_id,
            project_id,
            project_name,
            service,
            ports,
            env,
            units,
            unit,
            image,
            volumes,
        } => {
            let row = state
                .store
                .get_backup(backup_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("backup vanished"))?;
            anyhow::ensure!(
                row.status == "succeeded" && row.deleted_at.is_none(),
                "backup {backup_id} is not restorable"
            );
            let new_id = service.id;
            let name = service.name.clone();
            Box::pin(crate::services::execute(
                state,
                plan_id,
                by,
                PlanPayload::UpsertService {
                    workspace_id,
                    environment_id,
                    environment: environment.to_string(),
                    project_id,
                    project_name,
                    service,
                    ports,
                    env,
                    units,
                    running_unit: None,
                    depends_on: vec![],
                    volumes: Some(volumes),
                },
                events,
            ))
            .await?;
            Box::pin(crate::services::execute(
                state,
                plan_id,
                by,
                PlanPayload::DeployService {
                    workspace_id,
                    environment: environment.to_string(),
                    service_id: new_id,
                    unit,
                    image,
                    build: None,
                    noop: false,
                    dependencies: vec![],
                },
                events,
            ))
            .await?;
            let job = job_start(state, backup_id, "restore_scratch", by).await?;
            let r = async {
                let (ws, user) = workspace_user(state, workspace_id).await?;
                let env_kind = CoreEnv::parse(environment)
                    .ok_or_else(|| anyhow::anyhow!("unknown environment"))?;
                let stem = maurice_quadlet::unit_stem(env_kind, &name);
                let agent: &dyn Agent = &*state.agent;
                events.push(ev(
                    0,
                    apply_event::Status::STATUS_STARTED,
                    format!("restoring into {environment}/{name}"),
                ));
                wait_ready(agent, &user, &stem, Duration::from_secs(180)).await?;
                let db = database_of(agent, &user, &stem).await?;
                let target = target_of(state, &row).await?;
                let s3 =
                    s3_for(state, &user, &target, &format!("{}-{environment}", ws.name)).await?;
                let pumped =
                    restore_stream(agent, &user, &s3, &row.object_key, &stem, &db, true).await?;
                anyhow::ensure!(
                    Some(pumped.sha256.as_str()) == row.sha256.as_deref(),
                    "the downloaded dump does not match the recorded checksum"
                );
                events.push(ev(
                    0,
                    apply_event::Status::STATUS_DONE,
                    format!(
                        "restored {} into {environment}/{name} database {db}",
                        human_size(pumped.size)
                    ),
                ));
                Ok::<_, anyhow::Error>(serde_json::json!({
                    "service_id": new_id, "service": name, "database": db
                }))
            }
            .await;
            let detail = r
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| serde_json::json!({}));
            job_finish(state, job, &r, detail).await;
            r.map(drop)
        }
        BackupOp::RestoreInPlace {
            backup_id,
            service_id,
            safety_backup,
            dependents,
        } => {
            let row = state
                .store
                .get_backup(backup_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("backup vanished"))?;
            anyhow::ensure!(
                row.status == "succeeded" && row.deleted_at.is_none(),
                "backup {backup_id} is not restorable"
            );
            let (subj, _) = subject(state, service_id)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.message.clone().unwrap_or_default()))?;
            let _lock = state.backup_locks.try_lock(service_id)?;
            let job = job_start(state, backup_id, "restore_in_place", by).await?;
            let r =
                restore_in_place(state, &subj, &row, safety_backup, &dependents, events, by).await;
            let detail = r
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| serde_json::json!({}));
            job_finish(state, job, &r, detail).await;
            r.map(drop)
        }
    }
}

/// The database name a PostgreSQL service uses, read from its container.
async fn database_of(agent: &dyn Agent, user: &UserRef, stem: &str) -> anyhow::Result<String> {
    let o = agent
        .exec_in_service(
            user,
            stem,
            &engine::database_name_command(),
            b"",
            Duration::from_secs(30),
        )
        .await?;
    anyhow::ensure!(o.exit_code == 0, "could not read the database name");
    let db = String::from_utf8(o.stdout)?.trim().to_string();
    anyhow::ensure!(!db.is_empty(), "the service names no database");
    Ok(db)
}

async fn restore_in_place(
    state: &State,
    subj: &Subject,
    row: &BackupRow,
    safety_backup: bool,
    dependents: &[String],
    events: &mut Vec<ApplyEvent>,
    by: &str,
) -> anyhow::Result<serde_json::Value> {
    use apply_event::Status::{STATUS_DONE as DONE, STATUS_STARTED as STARTED};
    let agent: &dyn Agent = &*state.agent;
    let target = target_of(state, row).await?;
    let mut i = 0;
    let mut safety_id = None;
    if safety_backup {
        events.push(ev(i, STARTED, format!("safety backup of {}", subj.path())));
        let (b, m) = backup_now(state, subj, &target, "safety", by)
            .await
            .map_err(|e| anyhow::anyhow!("safety backup failed, nothing was restored: {e:#}"))?;
        events.push(ev(
            i,
            DONE,
            format!(
                "safety backup {} ({}, {} rows)",
                b.id,
                human_size(m.dump.size),
                m.total_rows()
            ),
        ));
        safety_id = Some(b.id);
        i += 1;
    }
    let db = database_of(agent, &subj.user, &subj.stem).await?;
    let id8 = short(row.id);
    let side = maurice_core::backup::side_database(&db, &format!("__restore_{id8}"));
    let aside = maurice_core::backup::side_database(&db, &format!("__pre_{id8}"));
    let (qdb, qside, qaside) = (
        maurice_core::backup::quote_ident(&db),
        maurice_core::backup::quote_ident(&side),
        maurice_core::backup::quote_ident(&aside),
    );
    let ldb = maurice_core::backup::quote_literal(&db);
    // Administer from another database; `postgres` itself may be the one restored.
    let maintenance = if db == "postgres" {
        "template1"
    } else {
        "postgres"
    };
    let mut admin = Psql::open(agent, &subj.user, &subj.stem, Some(maintenance)).await?;
    let props = admin
        .run(&format!(
            "SELECT pg_encoding_to_char(encoding) || '|' || datcollate || '|' || datctype FROM pg_database WHERE datname = {ldb};"
        ))
        .await?;
    let props = props
        .first()
        .ok_or_else(|| anyhow::anyhow!("database {db} not found"))?
        .clone();
    let mut parts = props.splitn(3, '|');
    let (enc, collate, ctype) = (
        parts.next().unwrap_or("UTF8").to_string(),
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let lit = maurice_core::backup::quote_literal;
    let locale = if collate.is_empty() {
        String::new()
    } else {
        format!(" LC_COLLATE {} LC_CTYPE {}", lit(&collate), lit(&ctype))
    };
    admin
        .run(&format!(
            "DROP DATABASE IF EXISTS {qside}; CREATE DATABASE {qside} TEMPLATE template0 ENCODING {}{locale};",
            lit(&enc)
        ))
        .await?;
    events.push(ev(
        i,
        STARTED,
        format!("restoring {} into side database {side}", row.id),
    ));
    let s3 = s3_for(state, &subj.user, &target, &subj.network).await?;
    let restored = restore_stream(
        agent,
        &subj.user,
        &s3,
        &row.object_key,
        &subj.stem,
        &side,
        false,
    )
    .await;
    let restored = match restored {
        Ok(p) if Some(p.sha256.as_str()) == row.sha256.as_deref() => p,
        other => {
            let _ = admin
                .run(&format!("DROP DATABASE IF EXISTS {qside};"))
                .await;
            let _ = admin.close().await;
            return Err(match other {
                Ok(_) => anyhow::anyhow!(
                    "the downloaded dump does not match the recorded checksum; nothing was replaced"
                ),
                Err(e) => anyhow::anyhow!("{e:#}; nothing was replaced"),
            });
        }
    };
    events.push(ev(
        i,
        DONE,
        format!("restored {} into {side}", human_size(restored.size)),
    ));
    i += 1;

    // Stop what references the service, then swap the databases.
    let mut stopped = Vec::new();
    for u in dependents {
        let active = agent
            .unit_status(&subj.user, u)
            .await
            .map(|s| s.active_state == "active")
            .unwrap_or(false);
        if active {
            events.push(ev(i, STARTED, format!("stopping {u}")));
            agent.stop_unit(&subj.user, u).await?;
            events.push(ev(i, DONE, format!("{u} stopped")));
            stopped.push(u.clone());
        }
    }
    events.push(ev(
        i,
        STARTED,
        format!("swapping {db} for the restored copy"),
    ));
    let swap = async {
        admin
            .run(&format!(
                "ALTER DATABASE {qdb} WITH ALLOW_CONNECTIONS false; SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = {ldb} AND pid <> pg_backend_pid();"
            ))
            .await?;
        let started = std::time::Instant::now();
        loop {
            let n = admin
                .value(&format!(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = {ldb} AND pid <> pg_backend_pid();"
                ))
                .await?;
            if n == "0" {
                break;
            }
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(30),
                "{n} sessions on {db} did not end"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        admin
            .run(&format!(
                "ALTER DATABASE {qdb} RENAME TO {qaside}; ALTER DATABASE {qside} RENAME TO {qdb};"
            ))
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = swap {
        // Put the live database back in service and leave the copy for inspection.
        let _ = admin
            .run(&format!(
                "ALTER DATABASE {qdb} WITH ALLOW_CONNECTIONS true;"
            ))
            .await;
        let _ = admin.close().await;
        for u in &stopped {
            let _ = agent.start_unit(&subj.user, u).await;
        }
        return Err(anyhow::anyhow!(
            "swap failed, the live database is unchanged: {e:#}"
        ));
    }
    let kept_aside = if safety_id.is_some() {
        admin.run(&format!("DROP DATABASE {qaside};")).await?;
        None
    } else {
        admin
            .run(&format!(
                "ALTER DATABASE {qaside} WITH ALLOW_CONNECTIONS true;"
            ))
            .await?;
        Some(aside.clone())
    };
    let _ = admin.close().await;
    events.push(ev(
        i,
        DONE,
        match &kept_aside {
            Some(a) => format!("{db} replaced; the previous contents are kept as {a}"),
            None => format!("{db} replaced; the previous contents were dropped"),
        },
    ));
    i += 1;
    for u in &stopped {
        events.push(ev(i, STARTED, format!("starting {u}")));
        agent.start_unit(&subj.user, u).await?;
        events.push(ev(i, DONE, format!("{u} started")));
    }
    Ok(serde_json::json!({
        "database": db,
        "safety_backup": safety_id,
        "kept_aside": kept_aside,
        "restarted": stopped,
        "size": restored.size,
    }))
}

// ---------------------------------------------------------------------------
// Proto
// ---------------------------------------------------------------------------

fn status_to_proto(s: &str) -> BackupStatus {
    match s {
        "running" => BackupStatus::BACKUP_STATUS_RUNNING,
        "succeeded" => BackupStatus::BACKUP_STATUS_SUCCEEDED,
        "failed" => BackupStatus::BACKUP_STATUS_FAILED,
        _ => BackupStatus::BACKUP_STATUS_UNSPECIFIED,
    }
}

fn verify_to_proto(s: &str) -> VerifyStatus {
    match s {
        "none" => VerifyStatus::VERIFY_STATUS_NONE,
        "running" => VerifyStatus::VERIFY_STATUS_RUNNING,
        "passed" => VerifyStatus::VERIFY_STATUS_PASSED,
        "failed" => VerifyStatus::VERIFY_STATUS_FAILED,
        _ => VerifyStatus::VERIFY_STATUS_UNSPECIFIED,
    }
}

pub(crate) fn backup_to_proto(b: &BackupRow, target: &str) -> Backup {
    let m: Option<Manifest> = b
        .manifest
        .clone()
        .and_then(|v| serde_json::from_value(v).ok());
    let verify_summary = b
        .verify_detail
        .as_ref()
        .and_then(|d| d["summary"].as_str().or(d["error"].as_str()))
        .unwrap_or_default()
        .to_string();
    Backup {
        id: b.id.to_string(),
        workspace_id: b.workspace_id.to_string(),
        service_id: b.service_id.map(|s| s.to_string()).unwrap_or_default(),
        service: b.service_name.clone(),
        environment: env_to_proto(&b.environment).into(),
        target: target.to_string(),
        kind: b.kind.clone(),
        trigger: b.trigger.clone(),
        status: status_to_proto(&b.status).into(),
        object_key: b.object_key.clone(),
        manifest_key: b.manifest_key.clone(),
        size_bytes: b.size_bytes.unwrap_or(0).max(0) as u64,
        sha256: b.sha256.clone().unwrap_or_default(),
        tables: m
            .map(|m| {
                m.tables
                    .into_iter()
                    .map(|t| TableRows {
                        schema: t.schema,
                        table: t.table,
                        rows: t.rows,
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        error: b.error.clone().unwrap_or_default(),
        verify_status: verify_to_proto(&b.verify_status).into(),
        verify_summary,
        verified_at: ts_opt(b.verified_at),
        created_by: b.created_by.clone(),
        started_at: ts(b.started_at),
        finished_at: ts_opt(b.finished_at),
        deleted: b.deleted_at.is_some(),
        ..Default::default()
    }
}

fn target_to_proto(t: &BackupTargetRow) -> BackupTarget {
    BackupTarget {
        id: t.id.to_string(),
        workspace_id: t.workspace_id.to_string(),
        name: t.name.clone(),
        endpoint: t.endpoint.clone(),
        bucket: t.bucket.clone(),
        prefix: t.prefix.clone(),
        region: t.region.clone(),
        updated_at: ts(t.updated_at),
        ..Default::default()
    }
}

async fn target_name(state: &State, id: Option<Uuid>) -> String {
    match id {
        Some(id) => state
            .store
            .get_backup_target(id)
            .await
            .ok()
            .flatten()
            .map(|t| t.name)
            .unwrap_or_default(),
        None => String::new(),
    }
}

async fn backup_and_workspace(state: &State, id: &str) -> Result<BackupRow, ConnectError> {
    let bid = parse_uuid(id, "backup")?;
    state
        .store
        .get_backup(bid)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found("backup", id))
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub struct BackupsSvc {
    pub state: Arc<State>,
}

#[allow(refining_impl_trait)]
impl Backups for BackupsSvc {
    async fn list_targets(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListBackupTargetsRequest>,
    ) -> ServiceResult<ListBackupTargetsResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let rows = self
            .state
            .store
            .list_backup_targets(wid)
            .await
            .map_err(internal)?;
        Response::ok(ListBackupTargetsResponse {
            targets: rows.iter().map(target_to_proto).collect(),
            ..Default::default()
        })
    }

    async fn set_target(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, SetBackupTargetRequest>,
    ) -> ServiceResult<BackupTarget> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let p = self.state.require(&ctx, need_set_target(wid)).await?;
        let loaded = load(&self.state, wid).await?;
        maurice_core::backup::validate_target(&maurice_core::backup::TargetFields {
            name: req.name,
            endpoint: req.endpoint,
            bucket: req.bucket,
            prefix: req.prefix,
            region: req.region,
        })
        .map_err(invalid)?;
        if req.access_key_id.is_empty() || req.secret_access_key.is_empty() {
            return Err(invalid("access key id and secret access key are required"));
        }
        if req.access_key_id.contains(['\n', '\0']) || req.secret_access_key.contains(['\n', '\0'])
        {
            return Err(invalid("credentials must be single-line text"));
        }
        let row = BackupTargetRow {
            id: Uuid::now_v7(),
            workspace_id: wid,
            name: req.name.to_string(),
            kind: "s3".into(),
            endpoint: req.endpoint.to_string(),
            bucket: req.bucket.to_string(),
            prefix: req.prefix.to_string(),
            region: req.region.to_string(),
            access_key_enc: self
                .state
                .master_key
                .seal(req.access_key_id.as_bytes())
                .map_err(internal)?,
            secret_key_enc: self
                .state
                .master_key
                .seal(req.secret_access_key.as_bytes())
                .map_err(internal)?,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };
        if !req.skip_check {
            check_target(&self.state, &loaded, &row)
                .await
                .map_err(precondition)?;
        }
        let row = self
            .state
            .store
            .upsert_backup_target(&row)
            .await
            .map_err(internal)?;
        auth::audit(
            &self.state,
            Some(&p),
            "backup.target.set",
            format!("{}/{}", loaded.ws.name, row.name),
            "ok",
            format!(
                "{} bucket {} prefix '{}'",
                row.endpoint, row.bucket, row.prefix
            ),
        )
        .await;
        Response::ok(target_to_proto(&row))
    }

    async fn delete_target(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, DeleteBackupTargetRequest>,
    ) -> ServiceResult<DeleteBackupTargetResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        let p = self.state.require(&ctx, need_set_target(wid)).await?;
        let loaded = load(&self.state, wid).await?;
        if req.name.is_empty() {
            return Err(invalid("name the target to delete"));
        }
        let target = resolve_target(&self.state, wid, None, req.name).await?;
        let path = format!("{}/{}", loaded.ws.name, target.name);
        match self
            .state
            .store
            .delete_backup_target(target.id)
            .await
            .map_err(internal)?
        {
            maurice_db::TargetDeletion::NotFound => Err(not_found("backup target", req.name)),
            maurice_db::TargetDeletion::InUse(services) => {
                let names: Vec<String> = services
                    .iter()
                    .map(|id| {
                        loaded
                            .services
                            .iter()
                            .find(|s| s.service.id == *id)
                            .map(|s| format!("{}/{}", s.environment, s.service.name))
                            .unwrap_or_else(|| id.to_string())
                    })
                    .collect();
                Err(precondition(format!(
                    "target {} is used by the backup schedule of {}; move or turn off the schedule first",
                    target.name,
                    names.join(", ")
                )))
            }
            maurice_db::TargetDeletion::Deleted { detached } => {
                // Its credentials were pushed as podman secrets on every use; no unit
                // names them (only helper runs do).
                let (id_name, secret_name) = engine::credential_secret_names(&target.name);
                for name in [id_name, secret_name] {
                    if let Err(e) = self.state.agent.remove_secret(&loaded.user, &name).await {
                        tracing::warn!(error = %e, secret = name, "credentials of a deleted target left behind");
                    }
                }
                auth::audit(
                    &self.state,
                    Some(&p),
                    "backup.target.delete",
                    path,
                    "ok",
                    format!(
                        "{} bucket {}; {detached} kept backups detached",
                        target.endpoint, target.bucket
                    ),
                )
                .await;
                Response::ok(DeleteBackupTargetResponse {
                    backups_detached: detached,
                    ..Default::default()
                })
            }
        }
    }

    async fn list(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListBackupsRequest>,
    ) -> ServiceResult<ListBackupsResponse> {
        let sid = parse_uuid(req.service_id, "service")?;
        let Some(full) = self.state.store.get_service(sid).await.map_err(internal)? else {
            return Err(not_found("service", req.service_id));
        };
        self.state
            .require(&ctx, Need::read().workspace(full.project.workspace_id))
            .await?;
        let limit = if req.limit == 0 {
            50
        } else {
            req.limit.min(1000)
        };
        let rows = self
            .state
            .store
            .list_backups(sid, req.include_deleted, i64::from(limit))
            .await
            .map_err(internal)?;
        let targets = self
            .state
            .store
            .list_backup_targets(full.project.workspace_id)
            .await
            .map_err(internal)?;
        let name = |id: Option<Uuid>| {
            targets
                .iter()
                .find(|t| Some(t.id) == id)
                .map(|t| t.name.clone())
                .unwrap_or_default()
        };
        Response::ok(ListBackupsResponse {
            backups: rows
                .iter()
                .map(|b| backup_to_proto(b, &name(b.target_id)))
                .collect(),
            ..Default::default()
        })
    }

    async fn get(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetBackupRequest>,
    ) -> ServiceResult<Backup> {
        let row = backup_and_workspace(&self.state, req.id).await?;
        self.state
            .require(&ctx, Need::read().workspace(row.workspace_id))
            .await?;
        let t = target_name(&self.state, row.target_id).await;
        Response::ok(backup_to_proto(&row, &t))
    }

    async fn get_schedule(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetBackupScheduleRequest>,
    ) -> ServiceResult<BackupSchedule> {
        let sid = parse_uuid(req.service_id, "service")?;
        let (subj, _) = subject(&self.state, sid).await?;
        self.state
            .require(&ctx, Need::read().workspace(subj.ws.id))
            .await?;
        let policy = self
            .state
            .store
            .get_backup_policy(sid)
            .await
            .map_err(internal)?;
        let t = target_name(&self.state, policy.as_ref().map(|p| p.target_id)).await;
        Response::ok(schedule_to_proto(&subj, policy.as_ref(), Some(&t)))
    }

    async fn run(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, RunBackupRequest>,
    ) -> ServiceResult<Backup> {
        let sid = parse_uuid(req.service_id, "service")?;
        let (subj, _) = subject(&self.state, sid).await?;
        let p = self.state.require(&ctx, need_run(subj.ws.id)).await?;
        let target = resolve_target(&self.state, subj.ws.id, Some(sid), req.target).await?;
        let lock = self
            .state
            .backup_locks
            .try_lock(sid)
            .map_err(|e| precondition(e.to_string()))?;
        let row = start_backup(&self.state, &subj, &target, "manual", &p.name())
            .await
            .map_err(internal)?;
        auth::audit(
            &self.state,
            Some(&p),
            "backup.run",
            subj.path(),
            "ok",
            format!("backup {} to {} started", row.id, target.name),
        )
        .await;
        let state = self.state.clone();
        let started = row.clone();
        let tname = target.name.clone();
        tokio::spawn(async move {
            let _lock = lock;
            let _ = execute_backup(&state, &subj, &target, &started).await;
        });
        Response::ok(backup_to_proto(&row, &tname))
    }

    async fn verify(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, VerifyBackupRequest>,
    ) -> ServiceResult<Backup> {
        let row = backup_and_workspace(&self.state, req.id).await?;
        let p = self.state.require(&ctx, need_run(row.workspace_id)).await?;
        if row.status != "succeeded" || row.deleted_at.is_some() {
            return Err(precondition(
                "only a successful, not deleted backup can be verified",
            ));
        }
        if row.verify_status == "running" {
            return Err(precondition(
                "a verification of this backup is already running",
            ));
        }
        let ws_name = self
            .state
            .store
            .get_workspace(row.workspace_id)
            .await
            .map_err(internal)?
            .map(|w| w.name)
            .unwrap_or_default();
        auth::audit(
            &self.state,
            Some(&p),
            "backup.verify",
            format!("{ws_name}/{}/{}", row.environment, row.service_name),
            "ok",
            format!("verify of backup {} started", row.id),
        )
        .await;
        self.state
            .store
            .set_backup_verify(row.id, "running", None)
            .await
            .map_err(internal)?;
        let state = self.state.clone();
        let by = p.name();
        let r2 = row.clone();
        tokio::spawn(async move {
            if let Err(e) = execute_verify(&state, &r2, &by).await {
                tracing::error!(error = %e, backup = %r2.id, "verify not recorded");
            }
        });
        let mut shown = row;
        shown.verify_status = "running".into();
        let t = target_name(&self.state, shown.target_id).await;
        Response::ok(backup_to_proto(&shown, &t))
    }

    async fn delete(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, DeleteBackupRequest>,
    ) -> ServiceResult<DeleteBackupResponse> {
        let row = backup_and_workspace(&self.state, req.id).await?;
        let env = CoreEnv::parse(&row.environment);
        let p = self
            .state
            .require(&ctx, need_delete_backup(row.workspace_id, env))
            .await?;
        if row.status == "running" {
            return Err(precondition("the backup is still running"));
        }
        let jobs = self
            .state
            .store
            .list_backup_jobs(row.id)
            .await
            .map_err(internal)?;
        if row.verify_status == "running" || jobs.iter().any(|j| j.status == "running") {
            return Err(precondition(
                "a job on this backup (verify, restore) is running; wait for it",
            ));
        }
        // No backup or restore of the service may start meanwhile.
        let _lock = match row.service_id {
            Some(sid) => Some(
                self.state
                    .backup_locks
                    .try_lock(sid)
                    .map_err(|e| precondition(e.to_string()))?,
            ),
            None => None,
        };
        let (ws, user) = workspace_user(&self.state, row.workspace_id)
            .await
            .map_err(internal)?;
        let path = format!("{}/{}/{}", ws.name, row.environment, row.service_name);
        let forget = req.forget;
        let mut objects_removed = false;
        if row.deleted_at.is_none() {
            let removal = async {
                let target = target_of(&self.state, &row).await?;
                let network = format!("{}-{}", ws.name, row.environment);
                let s3 = s3_for(&self.state, &user, &target, &network).await?;
                let agent: &dyn Agent = &*self.state.agent;
                let dump = s3.delete(agent, &user, &row.object_key).await;
                let manifest = s3.delete(agent, &user, &row.manifest_key).await;
                match (row.status.as_str(), dump, manifest) {
                    (_, Ok(()), m) => {
                        if let Err(e) = m {
                            tracing::warn!(error = %e, backup = %row.id, "manifest not deleted");
                        }
                        Ok(true)
                    }
                    // A failed backup may have left no dump at all: nothing to remove.
                    ("failed", Err(e), _) => {
                        tracing::info!(error = %e, backup = %row.id, "failed backup had no dump to delete");
                        Ok(false)
                    }
                    (_, Err(e), _) => Err(e),
                }
            }
            .await;
            match removal {
                Ok(removed) => objects_removed = removed,
                Err(e) if forget => {
                    tracing::warn!(error = %e, backup = %row.id, "objects not removed; forgetting the row anyway");
                }
                Err(e) => {
                    auth::audit(
                        &self.state,
                        Some(&p),
                        "backup.delete",
                        path,
                        "failed",
                        format!("backup {}: {e:#}", row.id),
                    )
                    .await;
                    return Err(precondition(format!(
                        "objects of backup {} were not removed: {e:#}; pass forget to remove the row anyway",
                        row.id
                    )));
                }
            }
        }
        self.state
            .store
            .delete_backup(row.id)
            .await
            .map_err(internal)?;
        auth::audit(
            &self.state,
            Some(&p),
            "backup.delete",
            path,
            "ok",
            format!(
                "backup {} ({}, {}): {}",
                row.id,
                row.trigger,
                stamp(row.started_at),
                if objects_removed {
                    "objects and row removed"
                } else if row.deleted_at.is_some() {
                    "row removed (objects were already gone)"
                } else if row.status == "failed" && !forget {
                    "row removed (the failed backup left no dump)"
                } else {
                    "row removed; objects left in the bucket"
                }
            ),
        )
        .await;
        Response::ok(DeleteBackupResponse {
            objects_removed,
            ..Default::default()
        })
    }

    async fn plan_restore(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, PlanRestoreRequest>,
    ) -> ServiceResult<Plan> {
        let row = backup_and_workspace(&self.state, req.backup_id).await?;
        if row.status != "succeeded" || row.deleted_at.is_some() {
            return Err(precondition(
                "only a successful, not deleted backup can be restored",
            ));
        }
        let Some(sid) = row.service_id else {
            return Err(precondition(
                "the backed-up service was deleted; restore needs it",
            ));
        };
        let (subj, loaded) = subject(&self.state, sid).await?;
        let p = self
            .state
            .require(&ctx, need_plan_restore(subj.ws.id, subj.env))
            .await?;
        use plan_restore_request::Mode;
        let plan = match req.mode.as_known() {
            Some(Mode::MODE_SCRATCH) => {
                plan_scratch(&self.state, &p, &row, &subj, &loaded, req.scratch_name).await?
            }
            Some(Mode::MODE_IN_PLACE) => {
                plan_in_place(
                    &self.state,
                    &p,
                    &row,
                    &subj,
                    &loaded,
                    req.skip_safety_backup,
                )
                .await?
            }
            _ => return Err(invalid("mode must be MODE_SCRATCH or MODE_IN_PLACE")),
        };
        Response::ok(plan)
    }

    async fn set_schedule(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, SetBackupScheduleRequest>,
    ) -> ServiceResult<BackupSchedule> {
        let sid = parse_uuid(req.service_id, "service")?;
        let (subj, _) = subject(&self.state, sid).await?;
        let p = self
            .state
            .require(&ctx, need_schedule(subj.ws.id, subj.env))
            .await?;
        if req.disable {
            let removed = remove_schedule_units(&self.state, &subj.user, &subj.stem)
                .await
                .map_err(internal)?;
            self.state
                .store
                .delete_backup_policy(sid)
                .await
                .map_err(internal)?;
            auth::audit(
                &self.state,
                Some(&p),
                "backup.schedule",
                subj.path(),
                "ok",
                if removed { "off; timer removed" } else { "off" },
            )
            .await;
            return Response::ok(schedule_to_proto(&subj, None, None));
        }
        let on_calendar = maurice_core::backup::on_calendar(req.every).map_err(invalid)?;
        let target = resolve_target(&self.state, subj.ws.id, Some(sid), req.target).await?;
        let policy = BackupPolicyRow {
            service_id: sid,
            target_id: target.id,
            on_calendar: on_calendar.clone(),
            keep_last: i32::try_from(req.keep_last).map_err(|_| invalid("keep_last too large"))?,
            keep_daily_days: i32::try_from(req.keep_daily_days)
                .map_err(|_| invalid("keep_daily_days too large"))?,
            verify: req.verify,
            updated_at: OffsetDateTime::now_utc(),
        };
        let id = sid.to_string();
        let units = maurice_quadlet::render_backup_timer(&maurice_quadlet::BackupTimerInput {
            workspace: &subj.ws.name,
            env: subj.env,
            service: subj.name(),
            service_id: &id,
            on_calendar: &on_calendar,
            maurice_bin: &self.state.maurice_bin,
        });
        let r = async {
            for u in &units {
                self.state
                    .agent
                    .write_user_systemd_unit(&subj.user, &u.file_name, &u.content)
                    .await?;
            }
            self.state.agent.daemon_reload(&subj.user).await?;
            self.state
                .agent
                .enable_timer(&subj.user, &units[0].file_name)
                .await?;
            self.state.store.upsert_backup_policy(&policy).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        auth::audit(
            &self.state,
            Some(&p),
            "backup.schedule",
            subj.path(),
            if r.is_ok() { "ok" } else { "failed" },
            match &r {
                Ok(()) => format!(
                    "{on_calendar} to {} keep_last {} keep_daily {} verify {}",
                    target.name, policy.keep_last, policy.keep_daily_days, policy.verify
                ),
                Err(e) => format!("{e:#}"),
            },
        )
        .await;
        r.map_err(internal)?;
        Response::ok(schedule_to_proto(&subj, Some(&policy), Some(&target.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Role, Scope, Via, authorize};

    fn principal(role: Role, human: bool, ws: Vec<Uuid>) -> Principal {
        Principal {
            user_id: Uuid::nil(),
            login: "t".into(),
            role,
            scope: Scope::Apply,
            workspace_ids: ws,
            human,
            via: Via::Session { hash: vec![] },
            tier: String::new(),
        }
    }

    #[test]
    fn who_may_do_what() {
        let ws = Uuid::now_v7();
        let operator = principal(Role::Operator, true, vec![]);
        let admin_bot = principal(Role::Admin, false, vec![]);
        let admin = principal(Role::Admin, true, vec![]);
        let viewer = principal(Role::Viewer, true, vec![]);
        // Targets: administrators only.
        assert!(authorize(&operator, &need_set_target(ws)).is_err());
        assert!(authorize(&admin_bot, &need_set_target(ws)).is_ok());
        // Running and verifying is non-destructive: operators and bots, any environment.
        assert!(authorize(&operator, &need_run(ws)).is_ok());
        assert!(authorize(&admin_bot, &need_run(ws)).is_ok());
        assert!(authorize(&viewer, &need_run(ws)).is_err());
        // Schedules follow the environment's apply rule.
        assert!(authorize(&operator, &need_schedule(ws, CoreEnv::Dev)).is_ok());
        assert!(authorize(&operator, &need_schedule(ws, CoreEnv::Prod)).is_err());
        // Restores: anyone with plan scope may plan; applying in prod needs an
        // administrator behind a human token.
        assert!(authorize(&operator, &need_plan_restore(ws, CoreEnv::Prod)).is_ok());
        assert!(authorize(&operator, &need_delete_backup(ws, Some(CoreEnv::Dev))).is_ok());
        assert!(authorize(&operator, &need_delete_backup(ws, Some(CoreEnv::Prod))).is_err());
        assert!(authorize(&operator, &need_apply_restore(Some(CoreEnv::Prod))).is_err());
        assert!(authorize(&admin_bot, &need_apply_restore(Some(CoreEnv::Prod))).is_err());
        assert!(authorize(&admin, &need_apply_restore(Some(CoreEnv::Prod))).is_ok());
        assert!(authorize(&operator, &need_apply_restore(Some(CoreEnv::Dev))).is_ok());
        // Token workspace limits hold for every call.
        let scoped = principal(Role::Admin, true, vec![Uuid::now_v7()]);
        assert!(authorize(&scoped, &need_run(ws)).is_err());
    }

    fn manifest(tables: Vec<TableCount>) -> Manifest {
        Manifest {
            format: MANIFEST_FORMAT,
            kind: KIND_POSTGRES.into(),
            backup_id: "b".into(),
            workspace: "shop".into(),
            environment: "dev".into(),
            service: "postgres".into(),
            image: "docker.io/library/postgres:18-alpine".into(),
            created_at: "2026-12-14T10:00:00Z".into(),
            consistency: "snapshot".into(),
            engine: EngineInfo {
                server_version: "18.1".into(),
                database: "app".into(),
                snapshot: "00000003-00000002-1".into(),
            },
            dump: DumpInfo {
                key: "k".into(),
                format: "pg_dump-custom".into(),
                size: 100,
                sha256: "aa".into(),
            },
            tables,
        }
    }

    fn t(name: &str, rows: u64) -> TableCount {
        TableCount {
            schema: "public".into(),
            table: name.into(),
            rows,
        }
    }

    #[test]
    fn verification_needs_checksum_size_record_and_counts() {
        let m = manifest(vec![t("a", 1), t("b", 2)]);
        let ok = judge(&m, Some("aa"), 100, "aa", &[t("a", 1), t("b", 2)]);
        assert!(ok.passed, "{}", ok.summary);
        assert!(ok.summary.starts_with("passed: 2 of 2 tables match"));
        let bad_rows = judge(&m, Some("aa"), 100, "aa", &[t("a", 1), t("b", 3)]);
        assert!(!bad_rows.passed);
        assert!(
            bad_rows.summary.contains("public.b: 3 != 2"),
            "{}",
            bad_rows.summary
        );
        let bad_sum = judge(&m, Some("aa"), 100, "bb", &[t("a", 1), t("b", 2)]);
        assert!(!bad_sum.passed && !bad_sum.sha256_matches);
        let tampered = judge(&m, Some("cc"), 100, "aa", &[t("a", 1), t("b", 2)]);
        assert!(!tampered.passed && !tampered.manifest_matches_record);
        let short_dump = judge(&m, Some("aa"), 99, "aa", &[t("a", 1), t("b", 2)]);
        assert!(!short_dump.passed && !short_dump.size_matches);
    }

    #[test]
    fn manifest_json_round_trips() {
        let m = manifest(vec![t("a", 1)]);
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["consistency"], "snapshot");
        assert_eq!(v["dump"]["format"], "pg_dump-custom");
        let back: Manifest = serde_json::from_value(v).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn locks_are_per_service_and_released() {
        let locks = Locks::default();
        let a = Uuid::now_v7();
        let g = locks.try_lock(a).unwrap();
        assert!(locks.try_lock(a).is_err());
        assert!(locks.try_lock(Uuid::now_v7()).is_ok());
        drop(g);
        assert!(locks.try_lock(a).is_ok());
    }

    #[test]
    fn stamps_and_sizes() {
        let t = OffsetDateTime::from_unix_timestamp(1_797_242_400).unwrap();
        assert_eq!(stamp(t), "20261214T100000Z");
        assert_eq!(rfc3339(t), "2026-12-14T10:00:00Z");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MiB");
    }

    #[test]
    fn dependents_follow_templates_variables_and_depends_on() {
        use maurice_core::*;
        let svc = |name: &str, kind: ServiceKind, env: Vec<(&str, EnvValue)>| Service {
            name: name.into(),
            kind,
            source: Source::Image {
                reference: "docker.io/library/alpine:3".into(),
            },
            ports: vec![],
            env: env
                .into_iter()
                .map(|(k, v)| EnvVar {
                    key: k.into(),
                    value: v,
                })
                .collect(),
            volumes: vec![],
            resources: Resources::default(),
            isolated: false,
            health_cmd: None,
            health: HealthTiming::default(),
            command: vec![],
            ulimits: vec![],
            routes: vec![],
            depends_on: vec![],
            hardening: Hardening::default(),
        };
        let mut waits = svc("waits", ServiceKind::Stateless, vec![]);
        waits.depends_on = vec![Dependency {
            service: "postgres".into(),
            condition: DependencyCondition::Healthy,
        }];
        let mut bindings = Bindings::default();
        bindings
            .variables
            .insert("DB_HOST".into(), "{{postgres.host}}".into());
        let e = Environment {
            env: Env::Dev,
            projects: vec![Project {
                name: "p".into(),
                git_repo: None,
                services: vec![
                    svc("postgres", ServiceKind::Stateful, vec![]),
                    svc(
                        "direct",
                        ServiceKind::Stateless,
                        vec![("U", EnvValue::Ref("{{postgres.url}}".into()))],
                    ),
                    svc(
                        "tpl",
                        ServiceKind::Stateless,
                        vec![("U", EnvValue::Template("x={{postgres.host}}".into()))],
                    ),
                    svc(
                        "via_var",
                        ServiceKind::Stateless,
                        vec![("U", EnvValue::Template("postgres://${DB_HOST}/app".into()))],
                    ),
                    svc(
                        "migrate",
                        ServiceKind::Job,
                        vec![("U", EnvValue::Template("${DB_HOST}".into()))],
                    ),
                    svc(
                        "other",
                        ServiceKind::Stateless,
                        vec![("U", EnvValue::Template("{{redis.url}}".into()))],
                    ),
                    waits,
                ],
            }],
            bindings,
        };
        assert_eq!(
            dependents_in(&e, "postgres"),
            ["direct", "tpl", "via_var", "waits"]
        );
    }
}
