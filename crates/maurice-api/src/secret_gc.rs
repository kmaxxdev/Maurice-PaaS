//! Podman secrets that nothing uses any more.
//!
//! Maurice pushes four kinds of podman secrets for a workspace user: workspace
//! secrets (`<env>-<name>`, `ws-<name>`), composed references
//! (`ref-<env>-<service>-<field>`, see [`maurice_core::refs`]), composed template
//! values (`tpl-<env>-<service>-<key>`, see [`maurice_core::template`]) and backup
//! target credentials (`mrk-backup-<target>-…`). The composed ones (`ref-`, `tpl-`)
//! are collected here. Each is removed when what it belongs to
//! goes away, but never while an installed unit still names it: the units on disk are
//! read every time, so a unit that is ahead of or behind the database keeps its
//! secrets.

use crate::services::{Loaded, State};
use maurice_core::Env as CoreEnv;
use std::collections::HashSet;

/// Secret names a container unit references (`Secret=<name>,type=env,…`).
pub(crate) fn unit_secret_names(unit: &str) -> impl Iterator<Item = &str> {
    unit.lines()
        .filter_map(|l| l.trim().strip_prefix("Secret="))
        .filter_map(|v| v.split(',').next())
        .map(str::trim)
        .filter(|n| !n.is_empty())
}

/// Composed secrets the model needs: one per credential-bearing reference of any
/// service and one per template value that is delivered as a secret. Conservative:
/// every `{{service.field}}` value counts, resolvable or not, and so does a template
/// that does not resolve right now; only a template that resolves to plain text (an
/// `Environment=` line) needs no secret.
pub(crate) fn needed_ref_secrets(core: &maurice_core::Workspace) -> HashSet<String> {
    let mut needed = HashSet::new();
    for env in &core.environments {
        for svc in env.services() {
            for e in &svc.env {
                match &e.value {
                    maurice_core::EnvValue::Ref(r) => {
                        if let Some((target, field)) = maurice_core::validate::parse_ref(r) {
                            needed.insert(maurice_core::refs::ref_secret_name(
                                env.env, target, field,
                            ));
                        }
                    }
                    maurice_core::EnvValue::Template(t) => {
                        let plain = matches!(
                            maurice_core::template::resolve_for_unit(
                                core, env.env, &svc.name, &e.key, t
                            ),
                            Ok(maurice_core::refs::RefValue::Plain(_))
                        );
                        if !plain {
                            needed.insert(maurice_core::template::template_secret_name(
                                env.env, &svc.name, &e.key,
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    needed
}

/// Which of the user's `existing` secrets are composed (`ref-`, `tpl-`) secrets that
/// neither the model nor an installed unit uses.
pub(crate) fn removable_ref_secrets(
    existing: &[String],
    needed: &HashSet<String>,
    in_units: &HashSet<String>,
) -> Vec<String> {
    let is_ref = |n: &str| {
        CoreEnv::ALL
            .iter()
            .any(|e| n.starts_with(&format!("ref-{e}-")) || n.starts_with(&format!("tpl-{e}-")))
    };
    existing
        .iter()
        .filter(|n| is_ref(n) && !needed.contains(*n) && !in_units.contains(*n))
        .cloned()
        .collect()
}

/// Every secret name an installed unit of the workspace references: the container
/// units of all its services and the workspace edge. A unit that cannot be read is an
/// error, so nothing is removed on a partial view.
pub(crate) async fn secrets_in_units(
    state: &State,
    loaded: &Loaded,
) -> anyhow::Result<HashSet<String>> {
    let mut files: Vec<String> = loaded
        .services
        .iter()
        .filter_map(|s| {
            let env = CoreEnv::parse(&s.environment)?;
            Some(format!(
                "{}.container",
                maurice_quadlet::unit_stem(env, &s.service.name)
            ))
        })
        .collect();
    files.push("edge.container".into());
    let mut names = HashSet::new();
    for f in files {
        if let Some(text) = state.agent.read_unit(&loaded.user, &f).await? {
            names.extend(unit_secret_names(&text).map(str::to_string));
        }
    }
    Ok(names)
}

/// Remove the composed secrets (`ref-`, `tpl-`) of a workspace that nothing uses any
/// more, after a service changed or went away or a variable changed. If any installed
/// unit cannot be read, nothing is removed. Returns the names removed.
pub(crate) async fn prune_ref_secrets(
    state: &State,
    loaded: &Loaded,
) -> anyhow::Result<Vec<String>> {
    let existing = state.agent.list_secrets(&loaded.user).await?;
    let needed = needed_ref_secrets(&loaded.core());
    let in_units = secrets_in_units(state, loaded).await?;
    let removable = removable_ref_secrets(&existing, &needed, &in_units);
    for name in &removable {
        state.agent.remove_secret(&loaded.user, name).await?;
    }
    Ok(removable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_secrets_are_read_from_secret_lines() {
        let unit = "[Container]\nImage=x\nSecret=ref-dev-postgres-url,type=env,target=DATABASE_URL\n\
                    Environment=A=b\nSecret=dev-pg_admin,type=env,target=POSTGRES_PASSWORD\n";
        let names: Vec<&str> = unit_secret_names(unit).collect();
        assert_eq!(names, ["ref-dev-postgres-url", "dev-pg_admin"]);
    }

    #[test]
    fn only_unused_reference_secrets_are_removed() {
        let existing: Vec<String> = [
            "ref-dev-postgres-url",      // still needed by the model
            "ref-dev-postgres-password", // no longer needed, but a unit still names it
            "ref-dev-redis-url",         // nobody uses it: removed
            "ref-prod-redis-url",        // nobody uses it: removed
            "dev-pg_admin",              // a workspace secret: never touched here
            "ws-deploy_key",
            "mrk-backup-main-secret",
            "refined-thing", // not a reference secret
        ]
        .map(String::from)
        .to_vec();
        let needed: HashSet<String> = ["ref-dev-postgres-url".to_string()].into();
        let in_units: HashSet<String> = ["ref-dev-postgres-password".to_string()].into();
        let mut gone = removable_ref_secrets(&existing, &needed, &in_units);
        gone.sort();
        assert_eq!(gone, ["ref-dev-redis-url", "ref-prod-redis-url"]);
        // With nothing installed and nothing needed, still only reference secrets.
        let gone = removable_ref_secrets(&existing, &HashSet::new(), &HashSet::new());
        assert_eq!(gone.len(), 4);
        assert!(gone.iter().all(|n| n.starts_with("ref-")));
    }

    #[test]
    fn template_secrets_follow_the_same_rule() {
        let existing: Vec<String> = [
            "tpl-dev-api-DATABASE_URL", // still needed by the model
            "tpl-dev-api-OLD_DSN",      // template gone, but the installed unit names it
            "tpl-dev-web-DSN",          // nobody uses it: removed
            "tpl-qa-x-Y",               // not an environment Maurice knows: left alone
            "dev-pg_password",          // a workspace secret: never touched here
        ]
        .map(String::from)
        .to_vec();
        let needed: HashSet<String> = ["tpl-dev-api-DATABASE_URL".to_string()].into();
        let in_units: HashSet<String> = ["tpl-dev-api-OLD_DSN".to_string()].into();
        assert_eq!(
            removable_ref_secrets(&existing, &needed, &in_units),
            ["tpl-dev-web-DSN"]
        );
    }

    #[test]
    fn a_sensitive_template_needs_its_secret_and_a_plain_one_does_not() {
        use maurice_core::*;
        let svc = |name: &str, env: Vec<EnvVar>| Service {
            name: name.into(),
            kind: ServiceKind::Stateless,
            source: Source::Image {
                reference: "docker.io/library/alpine:3".into(),
            },
            ports: vec![],
            env,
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
        let mut bindings = Bindings::default();
        bindings
            .secrets
            .insert("pg_password".into(), "dev-pg_password".into());
        bindings
            .variables
            .insert("HOST".into(), "db.internal".into());
        let ws = Workspace {
            name: "acme".into(),
            unix_user: "mrk-acme".into(),
            uid: 2001,
            subuid_start: 200000,
            subuid_len: 65536,
            home: "/home/mrk-acme".into(),
            cpu_slice: None,
            port_block: PortBlock {
                start: 20000,
                size: 500,
            },
            environments: vec![Environment {
                env: Env::Dev,
                projects: vec![Project {
                    name: "p".into(),
                    git_repo: None,
                    services: vec![svc(
                        "api",
                        vec![
                            EnvVar {
                                key: "DATABASE_URL".into(),
                                value: EnvValue::Template(
                                    "postgres://app:${pg_password}@${HOST}/db".into(),
                                ),
                            },
                            EnvVar {
                                key: "PUBLIC".into(),
                                value: EnvValue::Template("https://${HOST}".into()),
                            },
                        ],
                    )],
                }],
                bindings,
            }],
        };
        let needed = needed_ref_secrets(&ws);
        assert!(needed.contains("tpl-dev-api-DATABASE_URL"), "{needed:?}");
        assert!(!needed.contains("tpl-dev-api-PUBLIC"), "{needed:?}");
    }
}
