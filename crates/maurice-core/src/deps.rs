//! Dependencies between services of one environment (`depends_on`) and jobs.
//!
//! A dependency orders starts; it never ties lifecycles together. The units get
//! `Wants=` + `After=` (see `maurice-quadlet`), not `Requires=`/`BindsTo=`, because
//! systemd stops or restarts a unit when a unit it `Requires=` is explicitly stopped or
//! restarted: a redeploy of `api` would bounce everything that depends on it. During a
//! deploy the panel orders the steps itself ([`deploy_order`]) and waits for each
//! condition ([`readiness`]).
//!
//! Everything here is pure: the planner feeds in what it observed on the host.

use crate::validate::Finding;
use crate::{DependencyCondition, Environment, HEALTH_CMD_NONE, Service, ServiceKind};
use std::collections::{BTreeMap, BTreeSet};

/// Whether a service runs a health check (`Notify=healthy`).
pub fn has_health_check(s: &Service) -> bool {
    !matches!(s.health_cmd.as_deref(), None | Some(HEALTH_CMD_NONE))
}

/// Findings about `depends_on` and the job kind in one environment.
pub fn check_environment(env: &Environment, findings: &mut Vec<Finding>) {
    let by_name: BTreeMap<&str, &Service> = env.services().map(|s| (s.name.as_str(), s)).collect();
    for s in env.services() {
        let target = format!("service:{}", s.name);
        let mut seen = BTreeSet::new();
        for d in &s.depends_on {
            if !seen.insert(d.service.as_str()) {
                findings.push(Finding::error(
                    "depends_on.duplicate",
                    target.clone(),
                    format!("'{}' is listed twice in depends_on", d.service),
                ));
                continue;
            }
            if d.service == s.name {
                findings.push(Finding::error(
                    "depends_on.self",
                    target.clone(),
                    "a service cannot depend on itself",
                ));
                continue;
            }
            let Some(dep) = by_name.get(d.service.as_str()) else {
                findings.push(Finding::error(
                    "depends_on.unknown_service",
                    target.clone(),
                    format!(
                        "depends on '{}', which is not a service in {}",
                        d.service, env.env
                    ),
                ));
                continue;
            };
            match d.condition {
                DependencyCondition::Healthy if !has_health_check(dep) => {
                    findings.push(Finding::error(
                        "depends_on.no_health_check",
                        target.clone(),
                        format!(
                            "waits for '{}' to be healthy, but it has no health check; \
                             give it one or use condition started",
                            d.service
                        ),
                    ))
                }
                DependencyCondition::Completed if dep.kind != ServiceKind::Job => {
                    findings.push(Finding::error(
                        "depends_on.completed_not_job",
                        target.clone(),
                        format!("waits for '{}' to complete, but it is not a job", d.service),
                    ))
                }
                DependencyCondition::Started if dep.kind == ServiceKind::Job => {
                    findings.push(Finding::error(
                        "depends_on.started_job",
                        target.clone(),
                        format!(
                            "'{}' is a job: depend on it with condition completed",
                            d.service
                        ),
                    ))
                }
                _ => {}
            }
        }
        if s.kind == ServiceKind::Job {
            check_job(s, &target, findings);
        }
    }
    for cycle in cycles(env) {
        let path = cycle.join(" → ");
        for name in &cycle[..cycle.len() - 1] {
            findings.push(Finding::error(
                "depends_on.cycle",
                format!("service:{name}"),
                format!("depends_on forms a cycle: {path}"),
            ));
        }
    }
}

/// What a job cannot have: it is not reachable and not health-checked.
fn check_job(s: &Service, target: &str, findings: &mut Vec<Finding>) {
    if !s.routes.is_empty() {
        findings.push(Finding::error(
            "job.route",
            target,
            "a job runs to completion; it cannot be exposed on the edge",
        ));
    }
    if s.ports.iter().any(|p| p.published.is_some()) {
        findings.push(Finding::error(
            "job.published_port",
            target,
            "a job runs to completion; it cannot publish a port",
        ));
    }
    if has_health_check(s) {
        findings.push(Finding::error(
            "job.health_check",
            target,
            "a job is judged by its exit code; remove the health check",
        ));
    }
}

/// Every dependency cycle, each as `a → b → … → a`, found once (starting at its
/// smallest name). Unknown dependencies and self-dependencies (reported on their
/// own) are ignored here.
fn cycles(env: &Environment) -> Vec<Vec<String>> {
    let graph: BTreeMap<&str, Vec<&str>> = env
        .services()
        .map(|s| {
            (
                s.name.as_str(),
                s.depends_on
                    .iter()
                    .map(|d| d.service.as_str())
                    .filter(|d| *d != s.name)
                    .collect(),
            )
        })
        .collect();
    let mut found: Vec<Vec<String>> = Vec::new();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for &start in graph.keys() {
        let mut stack: Vec<&str> = Vec::new();
        visit(start, &graph, &mut stack, &mut done, &mut found);
    }
    found
}

fn visit<'a>(
    node: &'a str,
    graph: &BTreeMap<&'a str, Vec<&'a str>>,
    stack: &mut Vec<&'a str>,
    done: &mut BTreeSet<&'a str>,
    found: &mut Vec<Vec<String>>,
) {
    if let Some(pos) = stack.iter().position(|n| *n == node) {
        let mut cycle: Vec<&str> = stack[pos..].to_vec();
        // Rotate so the smallest name leads: one report per cycle.
        let min = cycle
            .iter()
            .enumerate()
            .min_by_key(|(_, n)| **n)
            .map(|(i, _)| i)
            .unwrap_or(0);
        cycle.rotate_left(min);
        let mut c: Vec<String> = cycle.iter().map(|s| s.to_string()).collect();
        c.push(c[0].clone());
        if !found.contains(&c) {
            found.push(c);
        }
        return;
    }
    if done.contains(node) || !graph.contains_key(node) {
        return;
    }
    stack.push(node);
    for next in &graph[node] {
        visit(next, graph, stack, done, found);
    }
    stack.pop();
    done.insert(node);
}

/// The services a deploy of `roots` touches, in start order: every transitive
/// dependency before its dependents, ties broken by name. Roots are included.
/// `Err` names a service on a cycle (the validator reports it in full).
pub fn deploy_order(env: &Environment, roots: &[&str]) -> Result<Vec<String>, String> {
    let by_name: BTreeMap<&str, &Service> = env.services().map(|s| (s.name.as_str(), s)).collect();
    // Closure of the roots over depends_on.
    let mut wanted: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<&str> = roots.to_vec();
    while let Some(n) = todo.pop() {
        if !wanted.insert(n) {
            continue;
        }
        if let Some(s) = by_name.get(n) {
            todo.extend(
                s.depends_on
                    .iter()
                    .map(|d| d.service.as_str())
                    .filter(|d| by_name.contains_key(d)),
            );
        }
    }
    // Kahn's algorithm over the closure; a BTreeSet keeps ties in name order.
    let deps_of = |n: &str| -> Vec<&str> {
        by_name
            .get(n)
            .map(|s| {
                s.depends_on
                    .iter()
                    .map(|d| d.service.as_str())
                    .filter(|d| wanted.contains(d))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut remaining: BTreeMap<&str, BTreeSet<&str>> = wanted
        .iter()
        .map(|n| (*n, deps_of(n).into_iter().collect()))
        .collect();
    let mut order = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let Some(next) = remaining
            .iter()
            .find(|(_, d)| d.is_empty())
            .map(|(n, _)| *n)
        else {
            let stuck = remaining.keys().next().copied().unwrap_or_default();
            return Err(stuck.to_string());
        };
        remaining.remove(next);
        for d in remaining.values_mut() {
            d.remove(next);
        }
        order.push(next.to_string());
    }
    Ok(order)
}

/// What the planner saw of a dependency on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed<'a> {
    /// systemd ActiveState of the unit.
    pub active_state: &'a str,
    /// systemd SubState (`running`, `exited`, …).
    pub sub_state: &'a str,
    /// Podman health of the container: `healthy`, `unhealthy`, `starting`.
    pub health: Option<&'a str>,
}

/// Whether a dependency's condition holds right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Not yet, but on its way (starting, health check not passed yet): worth waiting.
    Pending(String),
    /// Will not become ready by waiting: it has to be deployed (or fixed) first.
    NotReady(String),
}

/// `started` and `healthy` from the unit state; `completed` (jobs) is decided by
/// [`job_decision`], because it depends on the job's definition, not on its state.
pub fn readiness(cond: DependencyCondition, o: &Observed<'_>) -> Readiness {
    let settling = matches!(o.active_state, "activating" | "reloading");
    match (cond, o.active_state) {
        (_, s) if settling => Readiness::Pending(format!("it is {s}")),
        (DependencyCondition::Started, "active") => Readiness::Ready,
        (DependencyCondition::Healthy, "active") => match o.health {
            Some("healthy") => Readiness::Ready,
            Some("starting") | None => {
                Readiness::Pending("its health check has not passed yet".into())
            }
            Some(h) => Readiness::NotReady(format!("its health check reports {h}")),
        },
        (DependencyCondition::Completed, _) => {
            Readiness::NotReady("a job's completion is decided by its last run".into())
        }
        (_, s) => Readiness::NotReady(format!("it is {s} ({})", o.sub_state)),
    }
}

/// Whether a job has to run before a dependent with `condition: completed` starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobDecision {
    /// Its last run succeeded with exactly this definition and image.
    UpToDate,
    Run(String),
}

/// A job re-runs when it never succeeded, when its last run failed, or when its unit
/// (definition and image) differs from the one that ran. The installed unit is the one
/// written for the last run, so comparing the freshly rendered unit with it covers
/// every change to the job, including a new image (`Image=`). The container name and
/// the version label are left out of the comparison: they only name the run.
pub fn job_decision(
    last_run_succeeded: Option<bool>,
    rendered: &str,
    installed: Option<&str>,
) -> JobDecision {
    match (last_run_succeeded, installed) {
        (None, _) => JobDecision::Run("it has never run".into()),
        (Some(false), _) => JobDecision::Run("its last run failed".into()),
        (Some(true), None) => JobDecision::Run("its unit is not installed".into()),
        (Some(true), Some(u)) if definition(u) != definition(rendered) => {
            JobDecision::Run("its definition or image changed since its last run".into())
        }
        (Some(true), Some(_)) => JobDecision::UpToDate,
    }
}

/// A unit without the lines that only name a run.
fn definition(unit: &str) -> Vec<&str> {
    unit.lines()
        .filter(|l| !l.starts_with("ContainerName=") && !l.starts_with("Label=maurice.version="))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    fn svc(name: &str, kind: ServiceKind) -> Service {
        Service {
            name: name.into(),
            kind,
            source: Source::Image {
                reference: "docker.io/library/alpine:3".into(),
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
            hardening: Hardening::default(),
        }
    }

    fn dep(s: &mut Service, on: &str, condition: DependencyCondition) {
        s.depends_on.push(Dependency {
            service: on.into(),
            condition,
        });
    }

    fn env(services: Vec<Service>) -> Environment {
        Environment {
            env: Env::Dev,
            projects: vec![Project {
                name: "p".into(),
                git_repo: None,
                services,
            }],
            bindings: Default::default(),
        }
    }

    fn codes(e: &Environment) -> Vec<(&'static str, String)> {
        let mut f = Vec::new();
        check_environment(e, &mut f);
        f.into_iter().map(|f| (f.code, f.target)).collect()
    }

    #[test]
    fn valid_graph_has_no_findings() {
        let mut db = svc("db", ServiceKind::Stateful);
        db.health_cmd = Some("pg_isready".into());
        let mut migrate = svc("migrate", ServiceKind::Job);
        dep(&mut migrate, "db", DependencyCondition::Healthy);
        let mut api = svc("api", ServiceKind::Stateless);
        dep(&mut api, "db", DependencyCondition::Healthy);
        dep(&mut api, "migrate", DependencyCondition::Completed);
        let mut bot = svc("bot", ServiceKind::Stateless);
        dep(&mut bot, "api", DependencyCondition::Started);
        assert!(codes(&env(vec![db, migrate, api, bot])).is_empty());
    }

    #[test]
    fn unknown_self_duplicate_and_conditions() {
        let db = svc("db", ServiceKind::Stateful); // no health check
        let web = svc("web", ServiceKind::Stateless);
        let job = svc("seed", ServiceKind::Job);
        let mut api = svc("api", ServiceKind::Stateless);
        dep(&mut api, "nope", DependencyCondition::Started);
        dep(&mut api, "api", DependencyCondition::Started);
        dep(&mut api, "db", DependencyCondition::Healthy);
        dep(&mut api, "db", DependencyCondition::Started);
        dep(&mut api, "web", DependencyCondition::Completed);
        dep(&mut api, "seed", DependencyCondition::Started);
        let got: Vec<&str> = codes(&env(vec![db, web, job, api]))
            .into_iter()
            .map(|(c, t)| {
                assert_eq!(t, "service:api");
                c
            })
            .collect();
        assert_eq!(
            got,
            [
                "depends_on.unknown_service",
                "depends_on.self",
                "depends_on.no_health_check",
                "depends_on.duplicate",
                "depends_on.completed_not_job",
                "depends_on.started_job",
            ]
        );
    }

    #[test]
    fn cycles_are_reported_on_every_member_once() {
        let mut a = svc("a", ServiceKind::Stateless);
        let mut b = svc("b", ServiceKind::Stateless);
        let mut c = svc("c", ServiceKind::Stateless);
        let d = svc("d", ServiceKind::Stateless);
        dep(&mut a, "b", DependencyCondition::Started);
        dep(&mut b, "c", DependencyCondition::Started);
        dep(&mut c, "a", DependencyCondition::Started);
        dep(&mut c, "d", DependencyCondition::Started);
        let e = env(vec![c, a, b, d]);
        let mut f = Vec::new();
        check_environment(&e, &mut f);
        let targets: Vec<&str> = f.iter().map(|f| f.target.as_str()).collect();
        assert_eq!(targets, ["service:a", "service:b", "service:c"]);
        assert!(f.iter().all(|f| f.code == "depends_on.cycle"));
        assert_eq!(f[0].message, "depends_on forms a cycle: a → b → c → a");
        assert!(deploy_order(&e, &["a"]).is_err());
        // Outside the cycle the order still works.
        assert_eq!(deploy_order(&e, &["d"]).unwrap(), ["d"]);
    }

    #[test]
    fn jobs_cannot_be_reached_or_health_checked() {
        let mut job = svc("migrate", ServiceKind::Job);
        job.health_cmd = Some("true".into());
        job.ports.push(Port {
            container_port: 80,
            published: Some(Published {
                host_ip: std::net::Ipv4Addr::LOCALHOST.into(),
                host_port: 20080,
            }),
        });
        job.routes.push(Route {
            container_port: 80,
            block_port: 20081,
            visibility: Visibility::Internal,
            domains: vec![],
        });
        let got: Vec<&str> = codes(&env(vec![job])).into_iter().map(|c| c.0).collect();
        assert_eq!(got, ["job.route", "job.published_port", "job.health_check"]);
        // `none` is no health check.
        let mut job = svc("migrate", ServiceKind::Job);
        job.health_cmd = Some(HEALTH_CMD_NONE.into());
        assert!(codes(&env(vec![job])).is_empty());
    }

    #[test]
    fn deploy_order_puts_dependencies_first() {
        let mut db = svc("db", ServiceKind::Stateful);
        db.health_cmd = Some("pg_isready".into());
        let cache = svc("cache", ServiceKind::Stateful);
        let mut migrate = svc("migrate", ServiceKind::Job);
        dep(&mut migrate, "db", DependencyCondition::Healthy);
        let mut api = svc("api", ServiceKind::Stateless);
        dep(&mut api, "migrate", DependencyCondition::Completed);
        dep(&mut api, "cache", DependencyCondition::Started);
        dep(&mut api, "db", DependencyCondition::Healthy);
        let mut bot = svc("bot", ServiceKind::Stateless);
        dep(&mut bot, "api", DependencyCondition::Started);
        let unrelated = svc("docs", ServiceKind::Stateless);
        let e = env(vec![bot, api, migrate, cache, db, unrelated]);
        assert_eq!(
            deploy_order(&e, &["bot"]).unwrap(),
            ["cache", "db", "migrate", "api", "bot"]
        );
        assert_eq!(
            deploy_order(&e, &["api", "docs"]).unwrap(),
            ["cache", "db", "docs", "migrate", "api"]
        );
        assert_eq!(deploy_order(&e, &["db"]).unwrap(), ["db"]);
    }

    #[test]
    fn readiness_from_unit_state() {
        let o = |a, s, h| Observed {
            active_state: a,
            sub_state: s,
            health: h,
        };
        use DependencyCondition::*;
        assert_eq!(
            readiness(Started, &o("active", "running", None)),
            Readiness::Ready
        );
        assert!(matches!(
            readiness(Started, &o("activating", "start", None)),
            Readiness::Pending(_)
        ));
        assert!(matches!(
            readiness(Started, &o("inactive", "dead", None)),
            Readiness::NotReady(_)
        ));
        assert_eq!(
            readiness(Healthy, &o("active", "running", Some("healthy"))),
            Readiness::Ready
        );
        assert!(matches!(
            readiness(Healthy, &o("active", "running", Some("starting"))),
            Readiness::Pending(_)
        ));
        assert!(matches!(
            readiness(Healthy, &o("active", "running", Some("unhealthy"))),
            Readiness::NotReady(_)
        ));
        assert!(matches!(
            readiness(Healthy, &o("failed", "failed", None)),
            Readiness::NotReady(r) if r == "it is failed (failed)"
        ));
    }

    #[test]
    fn job_runs_when_new_failed_or_changed() {
        assert_eq!(
            job_decision(None, "u", None),
            JobDecision::Run("it has never run".into())
        );
        assert!(matches!(
            job_decision(Some(false), "u", Some("u")),
            JobDecision::Run(_)
        ));
        assert!(matches!(
            job_decision(Some(true), "u", None),
            JobDecision::Run(_)
        ));
        assert!(matches!(
            job_decision(Some(true), "Image=b\n", Some("Image=a\n")),
            JobDecision::Run(_)
        ));
        assert_eq!(
            job_decision(Some(true), "Image=a\n", Some("Image=a\n")),
            JobDecision::UpToDate
        );
        // Only the run's name differs: same definition.
        assert_eq!(
            job_decision(
                Some(true),
                "ContainerName=dev-migrate-3\nImage=a\nLabel=maurice.version=3\n",
                Some(
                    "ContainerName=dev-migrate-a732268fc93d\nImage=a\nLabel=maurice.version=a732268fc93d\n"
                ),
            ),
            JobDecision::UpToDate
        );
    }
}
