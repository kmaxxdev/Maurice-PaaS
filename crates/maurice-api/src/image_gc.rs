//! Old images of built services. Every build adds an image (`…:in-<input hash>`) to the
//! workspace user's store, and nothing used to remove one, so the disk filled up with
//! every deploy. After a successful deploy of a built service, the images of that
//! service that no deployment keeps for rollback are untagged, then dangling images
//! are pruned.
//!
//! Kept: per service of the workspace, the images of its newest healthy deployments,
//! the current one and `keep_previous` before it (images are shared by the
//! environments of a workspace, so every service counts, not only the deployed one),
//! and any image an installed unit names. `podman image prune` without `--all` only
//! removes dangling images and never cache layers a kept image still needs, so builds
//! of the current inputs keep their layer cache.

use crate::services::{Loaded, State};
use maurice_core::Env as CoreEnv;
use std::collections::HashSet;

/// Previous images kept per service for rollback, besides the current one.
pub const DEFAULT_KEEP_PREVIOUS: u32 = 2;

/// Images retention keeps, from each service's healthy deployment images (newest
/// first) and the images installed units name.
pub(crate) fn kept_images(
    histories: &[Vec<String>],
    keep_previous: usize,
    in_units: &HashSet<String>,
) -> HashSet<String> {
    let mut keep: HashSet<String> = in_units.clone();
    for h in histories {
        keep.extend(h.iter().take(keep_previous + 1).cloned());
    }
    keep
}

/// Which of a service's images go.
pub(crate) fn removable_images(candidates: &[String], keep: &HashSet<String>) -> Vec<String> {
    candidates
        .iter()
        .filter(|c| !keep.contains(*c))
        .cloned()
        .collect()
}

/// Repositories that hold images of a built service: the current naming
/// (`localhost/<ws>/<project>/<svc>`) and the one before change detection
/// (`localhost/<ws>/<env>/<svc>`).
pub(crate) fn service_repositories(
    ws: &str,
    project: &str,
    env: CoreEnv,
    service: &str,
) -> Vec<String> {
    let mut repos = vec![crate::build_plan::build_image_name(ws, project, service)];
    let legacy = format!("localhost/{ws}/{env}/{service}");
    if !repos.contains(&legacy) {
        repos.push(legacy);
    }
    repos
}

/// `Image=` of a container unit.
fn unit_image(unit: &str) -> Option<&str> {
    unit.lines()
        .find_map(|l| l.trim().strip_prefix("Image="))
        .map(str::trim)
}

/// What a collection did.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub removed: Vec<String>,
    pub pruned: usize,
}

impl std::fmt::Display for Collected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.removed.is_empty() {
            write!(f, "no old images")?;
        } else {
            write!(f, "removed {}", self.removed.join(", "))?;
        }
        write!(f, "; {} dangling images pruned", self.pruned)
    }
}

/// Remove the images of `service_id` that retention does not keep, then prune
/// dangling images of the workspace user.
pub(crate) async fn collect(
    state: &State,
    loaded: &Loaded,
    service_id: uuid::Uuid,
) -> anyhow::Result<Collected> {
    let svc = loaded
        .services
        .iter()
        .find(|s| s.service.id == service_id)
        .ok_or_else(|| anyhow::anyhow!("service vanished"))?;
    let env = CoreEnv::parse(&svc.environment)
        .ok_or_else(|| anyhow::anyhow!("unknown environment '{}'", svc.environment))?;
    let keep_previous = state.image_keep as usize;
    let mut histories = Vec::new();
    let mut in_units = HashSet::new();
    for s in &loaded.services {
        histories.push(
            state
                .store
                .recent_deployment_images(s.service.id, keep_previous as i64 + 1)
                .await?,
        );
        let Some(e) = CoreEnv::parse(&s.environment) else {
            continue;
        };
        let file = format!(
            "{}.container",
            maurice_quadlet::unit_stem(e, &s.service.name)
        );
        // A unit that cannot be read could name any image: keep everything.
        if let Some(text) = state.agent.read_unit(&loaded.user, &file).await?
            && let Some(image) = unit_image(&text)
        {
            in_units.insert(image.to_string());
        }
    }
    let keep = kept_images(&histories, keep_previous, &in_units);
    let mut out = Collected::default();
    for repo in service_repositories(&loaded.ws.name, &svc.project.name, env, &svc.service.name) {
        let candidates = state.agent.list_images(&loaded.user, &repo).await?;
        for image in removable_images(&candidates, &keep) {
            match state.agent.remove_image(&loaded.user, &image).await {
                Ok(()) => out.removed.push(image),
                // In use by a container after all (podman refuses): it stays.
                Err(e) => tracing::warn!(error = %e, image, "old image not removed"),
            }
        }
    }
    out.pruned = state.agent.prune_images(&loaded.user).await?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn current_and_previous_images_are_kept() {
        let api = v(&[
            "localhost/acme/shop/api:in-4",
            "localhost/acme/shop/api:in-3",
            "localhost/acme/shop/api:in-2",
            "localhost/acme/shop/api:in-1",
        ]);
        // The prod deployment of the same service still runs an older image.
        let prod_api = v(&["localhost/acme/shop/api:in-1"]);
        let units: HashSet<String> = ["localhost/acme/dev/api:a732268fc93d".to_string()].into();
        let keep = kept_images(&[api.clone(), prod_api], 2, &units);
        let mut candidates = api.clone();
        candidates.push("localhost/acme/shop/api:in-0".into());
        candidates.push("localhost/acme/dev/api:a732268fc93d".into());
        assert_eq!(
            removable_images(&candidates, &keep),
            ["localhost/acme/shop/api:in-0"],
            "in-4 is current, in-3 and in-2 are for rollback, in-1 runs in prod, the sha tag is installed"
        );
        // Keeping no previous image keeps only what runs.
        let keep = kept_images(std::slice::from_ref(&api), 0, &HashSet::new());
        assert_eq!(
            removable_images(&api, &keep),
            v(&[
                "localhost/acme/shop/api:in-3",
                "localhost/acme/shop/api:in-2",
                "localhost/acme/shop/api:in-1"
            ])
        );
    }

    #[test]
    fn repositories_cover_both_namings() {
        assert_eq!(
            service_repositories("acme", "shop", CoreEnv::Dev, "api"),
            v(&["localhost/acme/shop/api", "localhost/acme/dev/api"])
        );
        assert_eq!(
            service_repositories("acme", "dev", CoreEnv::Dev, "api"),
            v(&["localhost/acme/dev/api"])
        );
        assert_eq!(
            unit_image("[Container]\nContainerName=x\nImage=localhost/a/b/c:in-1\n"),
            Some("localhost/a/b/c:in-1")
        );
    }
}
