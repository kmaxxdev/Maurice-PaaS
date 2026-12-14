//! Dependencies of a deploy (`depends_on`) and jobs.
//!
//! A deploy of one service checks every service it transitively depends on, in start
//! order ([`maurice_core::deps::deploy_order`]):
//!
//! - a dependency on `started` / `healthy` that is down or unhealthy is an error
//!   finding at plan time ("deploy it first"), so the deploy does not run into an
//!   obscure timeout; one that is up (or still settling) becomes a wait step that
//!   apply re-checks right before the service starts;
//! - a job behind `completed` runs first when it never succeeded, its last run failed,
//!   or its unit (definition or image) changed since that run; otherwise the plan says
//!   it is up to date. A job built from source re-runs with the image of its last
//!   successful deployment; rebuilding it is a deploy of the job itself.
//!
//! A job's own deploy runs it once to completion ([`finish_job`]): exit 0 is a
//! successful deployment, anything else fails the deploy with its last log lines.

use crate::services::{Loaded, State, StoredChange, StoredFinding, render_units};
use maurice_agent::UserRef;
use maurice_core::deps::{JobDecision, Observed, Readiness, deploy_order, job_decision, readiness};
use maurice_core::{DependencyCondition, Env as CoreEnv, ServiceKind};
use maurice_db::DeploymentRow;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

/// A step a deploy runs before it starts its own service.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum DependencyStep {
    /// Write a job's unit for `image` and run it to completion.
    RunJob {
        service_id: Uuid,
        name: String,
        unit: String,
        image: String,
        version: String,
        git_sha: Option<String>,
    },
    /// Wait until a dependency is started or healthy.
    Wait {
        name: String,
        unit: String,
        stem: String,
        condition: DependencyCondition,
        timeout_secs: u64,
    },
}

/// What [`plan`] adds to a deploy plan.
#[derive(Debug, Default)]
pub(crate) struct DepPlan {
    pub steps: Vec<DependencyStep>,
    pub changes: Vec<StoredChange>,
    pub findings: Vec<StoredFinding>,
}

fn stronger(a: DependencyCondition, b: DependencyCondition) -> DependencyCondition {
    use DependencyCondition::*;
    let rank = |c| match c {
        Started => 0,
        Healthy => 1,
        Completed => 2,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// The version label a deployment ran under, as the deploy renders it: the container
/// is named after the image, whatever commit built it (see `image_version`).
fn deployed_version(image: &str) -> String {
    maurice_quadlet::image_version(image)
}

fn error(code: &str, target: String, message: String) -> StoredFinding {
    StoredFinding {
        severity: "error".into(),
        code: code.into(),
        message,
        target,
    }
}

fn line(kind: &str, target: String) -> StoredChange {
    StoredChange {
        kind: kind.into(),
        target,
        diff: String::new(),
        destructive: false,
    }
}

/// Plan the dependency steps of a deploy of `service` in `env`.
pub(crate) async fn plan(
    state: &State,
    loaded: &Loaded,
    core: &maurice_core::Workspace,
    env: CoreEnv,
    service: &str,
) -> DepPlan {
    let mut out = DepPlan::default();
    let Some(environment) = core.environment(env) else {
        return out;
    };
    let order = match deploy_order(environment, &[service]) {
        Ok(o) => o,
        Err(on) => {
            out.findings.push(error(
                "deploy.dependency_cycle",
                format!("service:{service}"),
                format!("'{on}' is on a depends_on cycle; fix the cycle first"),
            ));
            return out;
        }
    };
    // The strongest condition anything in this deploy asks of each dependency.
    let mut demand: HashMap<&str, DependencyCondition> = HashMap::new();
    for name in &order {
        let Some(s) = environment.services().find(|s| &s.name == name) else {
            continue;
        };
        for d in &s.depends_on {
            demand
                .entry(d.service.as_str())
                .and_modify(|c| *c = stronger(*c, d.condition))
                .or_insert(d.condition);
        }
    }
    for name in order.iter().filter(|n| n.as_str() != service) {
        let (Some(dep), Some(row)) = (
            environment.services().find(|s| &s.name == name),
            loaded
                .services
                .iter()
                .find(|s| &s.service.name == name && s.environment == env.as_str()),
        ) else {
            continue;
        };
        let condition = demand
            .get(name.as_str())
            .copied()
            .unwrap_or(DependencyCondition::Started);
        let stem = maurice_quadlet::unit_stem(env, name);
        let unit = format!("{stem}.service");
        let target = format!("service:{service}");
        if dep.kind == ServiceKind::Job {
            let last = state
                .store
                .latest_deployment(row.service.id)
                .await
                .ok()
                .flatten();
            let (image, version, git_sha) = match &dep.source {
                maurice_core::Source::Image { reference } => (
                    reference.clone(),
                    maurice_quadlet::image_version(reference),
                    None,
                ),
                maurice_core::Source::Build { .. } => {
                    match state
                        .store
                        .latest_healthy_deployment(row.service.id)
                        .await
                        .ok()
                        .flatten()
                    {
                        Some(d) => (
                            d.image_digest.clone(),
                            deployed_version(&d.image_digest),
                            d.git_sha.clone(),
                        ),
                        None => {
                            out.findings.push(error(
                                "deploy.job_not_built",
                                target,
                                format!(
                                    "'{service}' waits for job '{name}', which has never run \
                                     successfully and has no image yet; deploy it first \
                                     (`marik service deploy {name}`)"
                                ),
                            ));
                            continue;
                        }
                    }
                }
            };
            let rendered = match render_units(core, env, dep, &image, &version, false) {
                Ok(u) => u
                    .into_iter()
                    .find(|u| u.file_name.ends_with(".container"))
                    .map(|u| u.content)
                    .unwrap_or_default(),
                Err(e) => {
                    out.findings.push(error(
                        "deploy.job_not_renderable",
                        target,
                        format!("job '{name}': {e}"),
                    ));
                    continue;
                }
            };
            let installed = state
                .agent
                .read_unit(&loaded.user, &format!("{stem}.container"))
                .await
                .ok()
                .flatten();
            let last_ok = last.as_ref().map(|d| d.status == "healthy");
            match job_decision(last_ok, &rendered, installed.as_deref()) {
                JobDecision::UpToDate => out.changes.push(line(
                    "unchanged",
                    format!("{unit}: job up to date (its last run of this definition succeeded)"),
                )),
                JobDecision::Run(why) => {
                    out.changes.push(line(
                        "start_unit",
                        format!("{unit} (job runs first: {why}) ← {image}"),
                    ));
                    out.steps.push(DependencyStep::RunJob {
                        service_id: row.service.id,
                        name: name.clone(),
                        unit,
                        image,
                        version,
                        git_sha,
                    });
                }
            }
            continue;
        }
        let st = state.agent.unit_status(&loaded.user, &unit).await;
        let (active, sub) = match &st {
            Ok(s) => (s.active_state.clone(), s.sub_state.clone()),
            Err(_) => ("inactive".to_string(), "unknown".to_string()),
        };
        let health = if condition == DependencyCondition::Healthy && active == "active" {
            state
                .agent
                .container_health(&loaded.user, &stem)
                .await
                .unwrap_or_default()
        } else {
            None
        };
        let r = readiness(
            condition,
            &Observed {
                active_state: &active,
                sub_state: &sub,
                health: health.as_deref(),
            },
        );
        match r {
            Readiness::NotReady(why) => out.findings.push(error(
                "deploy.dependency_not_ready",
                target,
                format!(
                    "'{service}' waits for '{name}' to be {}, but {why}; deploy '{name}' first \
                     (`marik service deploy {name}`)",
                    condition.as_str()
                ),
            )),
            Readiness::Ready | Readiness::Pending(_) => {
                let timeout_secs = if maurice_core::deps::has_health_check(dep) {
                    dep.health.worst_case_secs() + 30
                } else {
                    60
                };
                out.changes.push(line(
                    "unchanged",
                    format!(
                        "{unit}: waits until {} ({})",
                        condition.as_str(),
                        match r {
                            Readiness::Ready => "it is now".to_string(),
                            Readiness::Pending(why) => why,
                            Readiness::NotReady(_) => unreachable!(),
                        }
                    ),
                ));
                out.steps.push(DependencyStep::Wait {
                    name: name.clone(),
                    unit,
                    stem,
                    condition,
                    timeout_secs,
                });
            }
        }
    }
    out
}

fn event(i: usize, done: bool, detail: impl Into<String>) -> crate::proto::maurice::v1::ApplyEvent {
    use crate::proto::maurice::v1::apply_event::Status;
    crate::proto::maurice::v1::ApplyEvent {
        change_index: i as u32,
        status: if done {
            Status::STATUS_DONE
        } else {
            Status::STATUS_STARTED
        }
        .into(),
        detail: detail.into(),
        ..Default::default()
    }
}

/// Run the dependency steps of a deploy, in order. The first failure stops the deploy
/// before its own service starts.
pub(crate) async fn run_steps(
    state: &State,
    plan_id: Uuid,
    workspace_id: Uuid,
    user: &UserRef,
    steps: &[DependencyStep],
    events: &mut Vec<crate::proto::maurice::v1::ApplyEvent>,
    idx: usize,
) -> anyhow::Result<()> {
    for step in steps {
        match step {
            DependencyStep::Wait {
                name,
                unit,
                stem,
                condition,
                timeout_secs,
            } => {
                events.push(event(
                    idx,
                    false,
                    format!("waiting for {name} to be {}", condition.as_str()),
                ));
                let r = crate::settle::wait_ready(
                    &*state.agent,
                    user,
                    unit,
                    stem,
                    *condition,
                    Duration::from_secs(*timeout_secs),
                    Duration::from_secs(1),
                )
                .await?;
                if let Err(why) = r {
                    anyhow::bail!("dependency {name} is not {}: {why}", condition.as_str());
                }
                events.push(event(
                    idx,
                    true,
                    format!("{name} is {}", condition.as_str()),
                ));
            }
            DependencyStep::RunJob {
                service_id,
                name,
                unit,
                image,
                version,
                git_sha,
            } => {
                let loaded = crate::services::load(state, workspace_id)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                let core = loaded.core();
                let row = loaded
                    .services
                    .iter()
                    .find(|s| s.service.id == *service_id)
                    .ok_or_else(|| anyhow::anyhow!("job {name} vanished"))?;
                let env = CoreEnv::parse(&row.environment)
                    .ok_or_else(|| anyhow::anyhow!("unknown environment '{}'", row.environment))?;
                let svc = core
                    .environment(env)
                    .and_then(|e| e.services().find(|s| &s.name == name))
                    .ok_or_else(|| anyhow::anyhow!("job {name} vanished"))?;
                let units = render_units(&core, env, svc, image, version, false)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                crate::services::sync_ref_secrets(state, &loaded, &[(env, name.clone())]).await?;
                for u in &units {
                    state
                        .agent
                        .write_unit(user, &u.file_name, &u.content)
                        .await?;
                }
                state.agent.daemon_reload(user).await?;
                finish_job(
                    state,
                    user,
                    unit,
                    DeploymentRow {
                        id: Uuid::now_v7(),
                        service_id: *service_id,
                        plan_id,
                        image_digest: image.clone(),
                        git_sha: git_sha.clone(),
                        status: "starting".into(),
                        started_at: OffsetDateTime::now_utc(),
                        finished_at: None,
                        input_hash: None,
                        inputs: None,
                        input_commit: None,
                        image_ref: Some(image.clone()),
                        build_reused: None,
                        base_digests: None,
                    },
                    events,
                    idx,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// Run a job unit to completion and record the run as a deployment: `healthy` when it
/// exited 0 (what reuse and the next "up to date" decision look for), `failed`
/// otherwise, in which case the deploy fails with the job's last log lines.
pub(crate) async fn finish_job(
    state: &State,
    user: &UserRef,
    unit: &str,
    mut row: DeploymentRow,
    events: &mut Vec<crate::proto::maurice::v1::ApplyEvent>,
    idx: usize,
) -> anyhow::Result<()> {
    events.push(event(idx, false, format!("running job {unit}")));
    row.started_at = OffsetDateTime::now_utc();
    let outcome = crate::settle::run_job(
        &*state.agent,
        user,
        unit,
        Duration::from_secs(u64::from(maurice_quadlet::JOB_TIMEOUT_SECS) + 60),
        Duration::from_secs(1),
    )
    .await;
    let ok = outcome.as_ref().is_ok_and(|o| o.succeeded);
    row.status = if ok { "healthy" } else { "failed" }.into();
    row.finished_at = Some(OffsetDateTime::now_utc());
    let dep_id = row.id;
    state.store.insert_deployment(&row).await?;
    let outcome = outcome?;
    if !ok {
        let tail = state
            .agent
            .read_journal(user, unit, JOB_LOG_LINES, None, None)
            .await
            .map(|lines| {
                lines
                    .into_iter()
                    .map(|l| l.message)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        anyhow::bail!(
            "job {unit} failed ({}){}",
            outcome.reason.as_deref().unwrap_or("non-zero exit"),
            if tail.is_empty() {
                String::new()
            } else {
                format!("; last log lines:\n{tail}")
            }
        );
    }
    events.push(event(
        idx,
        true,
        format!("deployment {dep_id}: job {unit} completed"),
    ));
    Ok(())
}

/// Log lines a failed job's error carries.
const JOB_LOG_LINES: u32 = 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strongest_condition_wins() {
        use DependencyCondition::*;
        assert_eq!(stronger(Started, Healthy), Healthy);
        assert_eq!(stronger(Healthy, Started), Healthy);
        assert_eq!(stronger(Healthy, Completed), Completed);
    }

    #[test]
    fn steps_survive_the_plan_store() {
        let steps = vec![
            DependencyStep::Wait {
                name: "db".into(),
                unit: "dev-db.service".into(),
                stem: "dev-db".into(),
                condition: DependencyCondition::Healthy,
                timeout_secs: 90,
            },
            DependencyStep::RunJob {
                service_id: Uuid::nil(),
                name: "migrate".into(),
                unit: "dev-migrate.service".into(),
                image: "docker.io/library/alpine:3".into(),
                version: "3".into(),
                git_sha: None,
            },
        ];
        let v = serde_json::to_value(&steps).unwrap();
        assert_eq!(v[0]["step"], "wait");
        assert_eq!(v[0]["condition"], "healthy");
        let back: Vec<DependencyStep> = serde_json::from_value(v).unwrap();
        assert!(matches!(&back[1], DependencyStep::RunJob { name, .. } if name == "migrate"));
    }

    #[test]
    fn version_follows_the_deployment() {
        // A built job keeps the name its image gives it, not the commit's.
        assert_eq!(
            deployed_version("localhost/x/y/api:in-5be0c4d1e8a27f93"),
            "in-5be0c4d1e8a27f93"
        );
        assert_eq!(deployed_version("docker.io/library/alpine:3"), "3");
    }
}
