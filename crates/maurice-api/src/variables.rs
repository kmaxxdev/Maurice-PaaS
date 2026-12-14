//! Variables: plain, non-secret named values that templates use as `${NAME}` (issue
//! #42, compose design note §2.3). Workspace-wide or per environment; an environment's
//! own variable overrides the workspace one.
//!
//! Like `secret set`, setting or deleting a variable stores the value at once and
//! finds the services that use it. Unlike a secret, a variable's value is written into
//! units (`Environment=`), so nothing reaches a container until a plan is applied: the
//! response carries one plan per environment that rewrites the units that change,
//! composes the template secrets that use the variable again, and restarts the services
//! that run. Built services whose build args use the variable are listed: their input
//! hash changed, so their next deploy rebuilds them and only them.

use crate::auth::{self, Need, Principal};
use crate::model_map::{env_from_proto, env_to_proto};
use crate::proto::maurice::v1::*;
use crate::services::{
    Loaded, PlanPayload, State, StoredChange, StoredFinding, UnitText, event, internal, invalid,
    load, not_found, parse_uuid, render_units, store_plan, sync_ref_secrets, unit_diff,
    upsert_image,
};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use maurice_core::Env as CoreEnv;
use maurice_core::template;
use maurice_db::VariableRow;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

pub struct VariablesSvc {
    pub state: Arc<State>,
}

/// One service of a [`PlanPayload::RefreshUnits`] plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshService {
    pub service: String,
    /// Units whose text changed; empty when only a composed secret does.
    pub units: Vec<UnitText>,
    /// Restarted after the units and secrets are written, when it was running.
    pub running_unit: Option<String>,
}

/// What changing a variable needs: apply in its environment (workspace-wide ones carry
/// no environment, like shared secrets; their effect still goes through per-environment
/// plans, which apply checks against the environment's policy).
pub(crate) fn need_write(workspace: Uuid, env: Option<CoreEnv>) -> Need {
    Need::apply().env_opt(env).workspace(workspace)
}

fn variable_to_proto(v: &VariableRow, environment: Option<&str>) -> Variable {
    Variable {
        id: v.id.to_string(),
        workspace_id: v.workspace_id.to_string(),
        environment: environment
            .map(env_to_proto)
            .unwrap_or(Env::ENV_UNSPECIFIED)
            .into(),
        name: v.name.clone(),
        value: v.value.clone(),
        updated_at: buffa_types::Timestamp {
            seconds: v.updated_at.unix_timestamp(),
            nanos: 0,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

/// A variable value: a valid template on one line.
pub(crate) fn check_value(value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err("a variable value must be one line without control characters".into());
    }
    if value.len() > 8192 {
        return Err("a variable value is limited to 8192 bytes".into());
    }
    template::parse(value)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Template errors the change would introduce; findings that exist anyway are someone
/// else's to fix and do not block it.
pub(crate) fn new_template_errors(
    before: &maurice_core::Workspace,
    after: &maurice_core::Workspace,
) -> Vec<maurice_core::Finding> {
    let is_template = |f: &maurice_core::Finding| {
        f.severity == maurice_core::Severity::Error
            && (f.code.starts_with("template.") || f.code == "env.public_address")
    };
    let old: Vec<maurice_core::Finding> = maurice_core::validate_workspace(before)
        .into_iter()
        .filter(is_template)
        .collect();
    maurice_core::validate_workspace(after)
        .into_iter()
        .filter(|f| is_template(f) && !old.contains(f))
        .collect()
}

/// Services whose resolved values may differ between the two models because of `name`,
/// per environment: `(env, service, usage)`. Only environments whose bindings changed.
pub(crate) fn dependents(
    before: &maurice_core::Workspace,
    after: &maurice_core::Workspace,
    name: &str,
) -> Vec<(CoreEnv, String, template::Usage)> {
    let mut out = Vec::new();
    for e in &after.environments {
        let Some(old) = before.environment(e.env) else {
            continue;
        };
        if old.bindings == e.bindings {
            continue;
        }
        for svc in e.services() {
            let a = template::usage(&old.bindings, svc, name);
            let b = template::usage(&e.bindings, svc, name);
            let u = template::Usage {
                env: a.env || b.env,
                build: a.build || b.build,
            };
            if u.env || u.build {
                out.push((e.env, svc.name.clone(), u));
            }
        }
    }
    out
}

impl VariablesSvc {
    /// Store the change and plan what follows; `value` `None` deletes.
    async fn change(
        &self,
        ctx: &RequestContext,
        workspace_id: &str,
        environment: buffa::EnumValue<Env>,
        name: &str,
        value: Option<&str>,
    ) -> Result<VariableChange, ConnectError> {
        let wid = parse_uuid(workspace_id, "workspace")?;
        let env_name = env_from_proto(environment);
        let env_kind = env_name.and_then(CoreEnv::parse);
        let p = self.state.require(ctx, need_write(wid, env_kind)).await?;
        let loaded = load(&self.state, wid).await?;
        if !template::is_variable_name(name) {
            return Err(invalid("variable names must match [A-Za-z_][A-Za-z0-9_]*"));
        }
        if let Some(v) = value {
            check_value(v).map_err(|e| invalid(format!("variable {name}: {e}")))?;
        }
        let environment_id = match env_name {
            Some(n) => Some(
                loaded
                    .environment(n)
                    .ok_or_else(|| {
                        invalid(format!(
                            "workspace '{}' has no {n} environment",
                            loaded.ws.name
                        ))
                    })?
                    .id,
            ),
            None => None,
        };
        if value.is_some() && loaded.name_clash(environment_id, name) == Some("secret") {
            return Err(invalid(format!(
                "'{name}' is already a secret; templates could not tell the two apart"
            )));
        }
        let scope = env_name.unwrap_or("shared");
        let exists = loaded
            .variables
            .iter()
            .any(|v| v.environment_id == environment_id && v.name == name);
        if value.is_none() && !exists {
            return Err(not_found(
                "variable",
                &format!("{}/{scope}/{name}", loaded.ws.name),
            ));
        }

        // The model before and after, to refuse a change that breaks a template and to
        // find the services it reaches.
        let mut vars: Vec<VariableRow> = loaded
            .variables
            .iter()
            .filter(|v| !(v.environment_id == environment_id && v.name == name))
            .cloned()
            .collect();
        if let Some(v) = value {
            let now = time::OffsetDateTime::now_utc();
            vars.push(VariableRow {
                id: Uuid::nil(),
                workspace_id: wid,
                environment_id,
                name: name.to_string(),
                value: v.to_string(),
                created_at: now,
                updated_at: now,
            });
        }
        let before = loaded.core();
        let after = loaded.core_with_variables(&vars);
        let broken = new_template_errors(&before, &after);
        if !broken.is_empty() {
            return Err(invalid(format!(
                "{} {name} would break: {}",
                if value.is_some() {
                    "setting"
                } else {
                    "deleting"
                },
                broken
                    .iter()
                    .map(|f| f.message.clone())
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }

        let row = match value {
            Some(v) => Some(
                self.state
                    .store
                    .set_variable(wid, environment_id, name, v)
                    .await
                    .map_err(internal)?,
            ),
            None => {
                self.state
                    .store
                    .delete_variable(wid, environment_id, name)
                    .await
                    .map_err(internal)?;
                None
            }
        };
        let deps = dependents(&before, &after, name);
        let (plans, rebuild) =
            plan_dependents(&self.state, &p, &loaded, &after, &deps, name).await?;
        auth::audit(
            &self.state,
            Some(&p),
            if value.is_some() {
                "variable.set"
            } else {
                "variable.delete"
            },
            format!("{}/{scope}/{name}", loaded.ws.name),
            "ok",
            format!(
                "{} plan(s), {} service(s) to rebuild",
                plans.len(),
                rebuild.len()
            ),
        )
        .await;
        Ok(VariableChange {
            variable: row.map(|r| variable_to_proto(&r, env_name)).into(),
            plans,
            rebuild,
            ..Default::default()
        })
    }
}

/// One plan per environment for the services whose units or composed secrets change.
async fn plan_dependents(
    state: &State,
    p: &Principal,
    loaded: &Loaded,
    core: &maurice_core::Workspace,
    deps: &[(CoreEnv, String, template::Usage)],
    name: &str,
) -> Result<(Vec<Plan>, Vec<String>), ConnectError> {
    let mut plans = Vec::new();
    let mut rebuild = Vec::new();
    for env in CoreEnv::ALL {
        let in_env: Vec<(String, template::Usage)> = deps
            .iter()
            .filter(|(e, _, _)| *e == env)
            .map(|(_, s, u)| (s.clone(), *u))
            .collect();
        if in_env.is_empty() {
            continue;
        }
        let r = plan_refresh(state, loaded, core, env, &in_env, name, &|b, t| {
            template::names_used(b, t).contains(name)
        })
        .await?;
        rebuild.extend(r.rebuild);
        if r.services.is_empty() {
            continue;
        }
        let payload = PlanPayload::RefreshUnits {
            workspace_id: loaded.ws.id,
            environment: env.to_string(),
            services: r.services,
        };
        plans.push(store_plan(state, p, loaded.ws.id, payload, r.changes, r.findings).await?);
    }
    Ok((plans, rebuild))
}

/// What re-rendering some services of one environment against a changed model needs.
#[derive(Debug, Default)]
pub(crate) struct EnvRefresh {
    pub changes: Vec<StoredChange>,
    pub findings: Vec<StoredFinding>,
    pub services: Vec<RefreshService>,
    /// `<env>/<service>` of built services whose build args changed with it.
    pub rebuild: Vec<String>,
}

/// Re-render `targets` of `env` against `core` (the model after the change) and
/// compare with the host: the units that differ, the composed secrets of templates
/// `touches` says are affected, and a restart of each one that runs. `cause` names the
/// change in messages (a variable, a reference). A job is not restarted: that would
/// run it again; its next deploy runs it with the new values.
pub(crate) async fn plan_refresh(
    state: &State,
    loaded: &Loaded,
    core: &maurice_core::Workspace,
    env: CoreEnv,
    targets: &[(String, template::Usage)],
    cause: &str,
    touches: &(dyn Fn(&maurice_core::Bindings, &str) -> bool + Sync),
) -> Result<EnvRefresh, ConnectError> {
    let mut out = EnvRefresh::default();
    let Some(environment) = core.environment(env) else {
        return Ok(out);
    };
    let all_findings = maurice_core::validate_workspace(core);
    for (svc_name, usage) in targets {
        let Some(svc) = environment.services().find(|s| &s.name == svc_name) else {
            continue;
        };
        let Some(full) = loaded
            .services
            .iter()
            .find(|s| s.environment == env.as_str() && &s.service.name == svc_name)
        else {
            continue;
        };
        out.findings.extend(
            all_findings
                .iter()
                .filter(|f| {
                    f.target == format!("service:{svc_name}")
                        || f.target.starts_with(&format!("env:{svc_name}/"))
                })
                .map(StoredFinding::from),
        );
        if usage.build {
            out.rebuild.push(format!("{env}/{svc_name}"));
            out.findings.push(StoredFinding {
                severity: "info".into(),
                code: "variable.rebuild".into(),
                message: format!(
                    "build args of {env}/{svc_name} use {cause}: its next deploy rebuilds it \
                     (`marik service deploy {svc_name}`)"
                ),
                target: format!("service:{svc_name}"),
            });
        }
        if !usage.env {
            continue;
        }
        let stem = maurice_quadlet::unit_stem(env, svc_name);
        let unit = format!("{stem}.service");
        let last = state
            .store
            .latest_deployment(full.service.id)
            .await
            .map_err(internal)?;
        let running = state
            .agent
            .unit_status(&loaded.user, &unit)
            .await
            .map(|s| s.active_state == "active")
            .unwrap_or(false);
        let (image, version) = upsert_image(svc, &core.name, &full.project.name, last.as_ref());
        let units = match render_units(core, env, svc, &image, &version, running || last.is_some())
        {
            Ok(u) => u,
            Err(e) => {
                out.findings.push(StoredFinding {
                    severity: "error".into(),
                    code: "template.render".into(),
                    message: e.message.clone().unwrap_or_default(),
                    target: format!("service:{svc_name}"),
                });
                continue;
            }
        };
        let mut changed_units = Vec::new();
        for u in units {
            let on_disk = state
                .agent
                .read_unit(&loaded.user, &u.file_name)
                .await
                .map_err(internal)?;
            let diff = unit_diff(on_disk.as_deref(), &u.content);
            if diff.is_empty() {
                continue;
            }
            if crate::services::job_unit_held_back(svc, &u.file_name, on_disk.is_some()) {
                out.changes.push(StoredChange {
                    kind: "unchanged".into(),
                    target: format!(
                        "{}/{} (job: the new unit is written when it next runs)",
                        loaded.ws.unix_user, u.file_name
                    ),
                    diff,
                    destructive: false,
                });
                continue;
            }
            out.changes.push(StoredChange {
                kind: "write_unit".into(),
                target: format!("{}/{}", loaded.ws.unix_user, u.file_name),
                diff,
                destructive: false,
            });
            changed_units.push(u);
        }
        // Values that carry a secret are composed at apply time; the plan names the
        // podman secret only.
        let mut composed = false;
        for e in &svc.env {
            let maurice_core::EnvValue::Template(t) = &e.value else {
                continue;
            };
            if !touches(&environment.bindings, t) {
                continue;
            }
            if let Ok(maurice_core::refs::RefValue::Secret(secret)) =
                template::resolve_for_unit(core, env, svc_name, &e.key, t)
            {
                composed = true;
                out.changes.push(StoredChange {
                    kind: "set_secret".into(),
                    target: format!("{secret} ({svc_name} env {}, composed at apply)", e.key),
                    diff: String::new(),
                    destructive: false,
                });
            }
        }
        if changed_units.is_empty() && !composed {
            continue;
        }
        let is_job = svc.kind == maurice_core::ServiceKind::Job;
        let restart = (running && !is_job).then(|| unit.clone());
        if let Some(u) = &restart {
            out.changes.push(StoredChange {
                kind: "restart_unit".into(),
                target: u.clone(),
                diff: String::new(),
                destructive: false,
            });
        } else if is_job {
            out.changes.push(StoredChange {
                kind: "unchanged".into(),
                target: format!("{unit}: a job is not run here; its next deploy runs it"),
                diff: String::new(),
                destructive: false,
            });
        }
        out.services.push(RefreshService {
            service: svc_name.clone(),
            units: changed_units,
            running_unit: restart,
        });
    }
    Ok(out)
}

/// Apply side of [`PlanPayload::RefreshUnits`].
pub(crate) async fn execute_refresh(
    state: &State,
    workspace_id: Uuid,
    environment: &str,
    services: Vec<RefreshService>,
    events: &mut Vec<ApplyEvent>,
) -> anyhow::Result<()> {
    use apply_event::Status::{STATUS_DONE as DONE, STATUS_STARTED as STARTED};
    let env = CoreEnv::parse(environment)
        .ok_or_else(|| anyhow::anyhow!("unknown environment '{environment}'"))?;
    let loaded = load(state, workspace_id)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let mut i = 0;
    for s in &services {
        for u in &s.units {
            i += 1;
            events.push(event(i, STARTED, format!("writing {}", u.file_name)));
            state
                .agent
                .write_unit(&loaded.user, &u.file_name, &u.content)
                .await?;
            events.push(event(i, DONE, u.file_name.clone()));
        }
    }
    state.agent.daemon_reload(&loaded.user).await?;
    // Composed from the values as they are now, before anything restarts.
    let targets: Vec<(CoreEnv, String)> =
        services.iter().map(|s| (env, s.service.clone())).collect();
    let names = sync_ref_secrets(state, &loaded, &targets).await?;
    if !names.is_empty() {
        events.push(event(
            0,
            DONE,
            format!("composed secrets: {}", names.join(", ")),
        ));
    }
    for unit in services.iter().filter_map(|s| s.running_unit.as_ref()) {
        i += 1;
        events.push(event(i, STARTED, format!("restarting {unit}")));
        state.agent.restart_unit(&loaded.user, unit).await?;
        events.push(event(i, DONE, format!("{unit} restarted")));
    }
    Ok(())
}

#[allow(refining_impl_trait)]
impl Variables for VariablesSvc {
    async fn list(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListVariablesRequest>,
    ) -> ServiceResult<ListVariablesResponse> {
        let wid = parse_uuid(req.workspace_id, "workspace")?;
        self.state
            .require(&ctx, Need::read().workspace(wid))
            .await?;
        let loaded = load(&self.state, wid).await?;
        Response::ok(ListVariablesResponse {
            variables: loaded
                .variables
                .iter()
                .map(|v| {
                    variable_to_proto(
                        v,
                        v.environment_id.and_then(|id| loaded.environment_name(id)),
                    )
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn set(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, SetVariableRequest>,
    ) -> ServiceResult<VariableChange> {
        Response::ok(
            self.change(
                &ctx,
                req.workspace_id,
                req.environment,
                req.name,
                Some(req.value),
            )
            .await?,
        )
    }

    async fn delete(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, DeleteVariableRequest>,
    ) -> ServiceResult<VariableChange> {
        Response::ok(
            self.change(&ctx, req.workspace_id, req.environment, req.name, None)
                .await?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Role, Scope, Via, authorize};
    use maurice_core::{EnvValue, EnvVar, Workspace};

    fn principal(role: Role, scope: Scope, ws: Vec<Uuid>) -> Principal {
        Principal {
            user_id: Uuid::nil(),
            login: "t".into(),
            role,
            scope,
            workspace_ids: ws,
            human: true,
            via: Via::Session { hash: vec![] },
            tier: String::new(),
        }
    }

    #[test]
    fn who_may_change_a_variable() {
        let ws = Uuid::now_v7();
        let viewer = principal(Role::Viewer, Scope::Apply, vec![]);
        assert!(
            authorize(&viewer, &Need::read().workspace(ws)).is_ok(),
            "viewers list"
        );
        assert!(authorize(&viewer, &need_write(ws, Some(CoreEnv::Dev))).is_err());
        let operator = principal(Role::Operator, Scope::Apply, vec![]);
        assert!(authorize(&operator, &need_write(ws, Some(CoreEnv::Dev))).is_ok());
        assert!(authorize(&operator, &need_write(ws, Some(CoreEnv::Prod))).is_err());
        let planner = principal(Role::Admin, Scope::Plan, vec![]);
        assert!(authorize(&planner, &need_write(ws, None)).is_err());
        let elsewhere = principal(Role::Admin, Scope::Apply, vec![Uuid::now_v7()]);
        assert!(authorize(&elsewhere, &need_write(ws, None)).is_err());
        let admin = principal(Role::Admin, Scope::Apply, vec![ws]);
        assert!(authorize(&admin, &need_write(ws, Some(CoreEnv::Prod))).is_ok());
    }

    #[test]
    fn values() {
        assert!(check_value("https://${API_HOST}/v1").is_ok());
        assert!(check_value("{{pg.host}}").is_ok());
        assert!(check_value("a\nb").is_err());
        assert!(check_value("${broken").is_err());
    }

    fn model(vars: &[(&str, &str)]) -> Workspace {
        let mut web = maurice_core::Service {
            name: "web".into(),
            kind: maurice_core::ServiceKind::Stateless,
            source: maurice_core::Source::Build {
                dockerfile: "Dockerfile".into(),
                context: ".".into(),
                args: [(
                    "VITE_API_URL".to_string(),
                    "https://${API_HOST}".to_string(),
                )]
                .into(),
                inputs: vec![],
                target: None,
            },
            ports: vec![],
            env: vec![],
            volumes: vec![],
            resources: Default::default(),
            isolated: false,
            health_cmd: None,
            health: Default::default(),
            command: vec![],
            ulimits: vec![],
            routes: vec![],
            depends_on: vec![],
            hardening: Default::default(),
        };
        let mut api = web.clone();
        api.name = "api".into();
        api.source = maurice_core::Source::Image {
            reference: "ghcr.io/example/api:1".into(),
        };
        api.env = vec![EnvVar {
            key: "CORS_ORIGIN".into(),
            value: EnvValue::Template("https://${APP_HOST:-localhost}".into()),
        }];
        let worker = {
            let mut w = api.clone();
            w.name = "worker".into();
            w.env = vec![];
            w
        };
        web.env = vec![];
        Workspace {
            name: "shop".into(),
            unix_user: "ws-shop".into(),
            uid: 1,
            subuid_start: 1,
            subuid_len: 1,
            home: "/srv/ws/shop".into(),
            cpu_slice: None,
            port_block: maurice_core::PortBlock {
                start: 20000,
                size: 100,
            },
            environments: vec![maurice_core::Environment {
                env: CoreEnv::Dev,
                projects: vec![maurice_core::Project {
                    name: "p".into(),
                    git_repo: None,
                    services: vec![web, api, worker],
                }],
                bindings: maurice_core::Bindings {
                    variables: vars
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    secrets: Default::default(),
                },
            }],
        }
    }

    #[test]
    fn dependents_are_the_services_that_use_the_name() {
        let before = model(&[("API_HOST", "a.example.test"), ("APP_HOST", "x")]);
        let after = model(&[("API_HOST", "b.example.test"), ("APP_HOST", "x")]);
        let d = dependents(&before, &after, "API_HOST");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].1, "web");
        assert_eq!(
            d[0].2,
            template::Usage {
                env: false,
                build: true
            }
        );
        // Deleting APP_HOST falls back to the default: only the api changes.
        let after = model(&[("API_HOST", "a.example.test")]);
        let d = dependents(&before, &after, "APP_HOST");
        assert_eq!(d.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), ["api"]);
        assert!(new_template_errors(&before, &after).is_empty());
        // Nothing changes when the value is the same.
        assert!(dependents(&before, &before, "API_HOST").is_empty());
    }

    #[test]
    fn a_change_that_breaks_a_template_is_found() {
        let before = model(&[("API_HOST", "a.example.test")]);
        let after = model(&[]);
        let errs = new_template_errors(&before, &after);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].code, "template.unresolved");
        assert!(errs[0].message.contains("web build arg VITE_API_URL"));
        // An error that was there before does not block another change.
        assert!(new_template_errors(&after, &after).is_empty());
    }
}
