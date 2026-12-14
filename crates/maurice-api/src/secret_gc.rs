//! Podman secrets that nothing uses any more.
//!
//! Maurice pushes three kinds of podman secrets for a workspace user: workspace
//! secrets (`<env>-<name>`, `ws-<name>`), composed references
//! (`ref-<env>-<service>-<field>`, see [`maurice_core::refs`]) and backup target
//! credentials (`mrk-backup-<target>-…`). Each is removed when what it belongs to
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

/// Reference secrets the model needs: one per credential-bearing reference of any
/// service. Conservative: every `{{service.field}}` value counts, resolvable or not.
pub(crate) fn needed_ref_secrets(core: &maurice_core::Workspace) -> HashSet<String> {
    let mut needed = HashSet::new();
    for env in &core.environments {
        for svc in env.services() {
            for e in &svc.env {
                if let maurice_core::EnvValue::Ref(r) = &e.value
                    && let Some((target, field)) = maurice_core::validate::parse_ref(r)
                {
                    needed.insert(maurice_core::refs::ref_secret_name(env.env, target, field));
                }
            }
        }
    }
    needed
}

/// Which of the user's `existing` secrets are reference secrets that neither the model
/// nor an installed unit uses.
pub(crate) fn removable_ref_secrets(
    existing: &[String],
    needed: &HashSet<String>,
    in_units: &HashSet<String>,
) -> Vec<String> {
    let is_ref = |n: &str| {
        CoreEnv::ALL
            .iter()
            .any(|e| n.starts_with(&format!("ref-{e}-")))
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

/// Remove the reference secrets of a workspace that nothing uses any more, after a
/// service changed or went away. Returns the names removed.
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
}
