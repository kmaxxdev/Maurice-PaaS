//! Deploys of built services (issue #41): pin the commit when the plan is made, compute
//! the input hash from the project mirror, and decide between "unchanged", "reuse" and
//! "build" (see [`maurice_core::build_input`]). Apply then builds exactly that commit, or
//! runs the image that already exists for the same inputs.

use crate::services::{State, StoredBuild, StoredChange, StoredFinding};
use maurice_agent::{GitRepo, UserRef};
use maurice_core::build_input::{self, BuildDecision, BuildInputs, InputError, LastBuild};
use maurice_core::template::BuildValues;
use maurice_db::DeploymentRow;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Image name (without tag) of a built service. It names the project, not the
/// environment, so every environment of the workspace shares images with equal inputs.
pub(crate) fn build_image_name(ws_name: &str, project: &str, service: &str) -> String {
    format!("localhost/{ws_name}/{project}/{service}")
}

/// Whether `image` is one Maurice built for `service` in this workspace, under the
/// current naming (`localhost/<ws>/<project>/<svc>:in-…`) or the one before change
/// detection (`localhost/<ws>/<env>/<svc>:<sha>`).
pub(crate) fn is_built_image_of(image: &str, ws_name: &str, service: &str) -> bool {
    let Some((name, _tag)) = image.rsplit_once(':') else {
        return false;
    };
    name.strip_prefix(&format!("localhost/{ws_name}/"))
        .and_then(|rest| rest.rsplit_once('/'))
        .is_some_and(|(middle, svc)| svc == service && !middle.is_empty() && !middle.contains('/'))
}

/// Decrypted deploy key of a project, from its workspace secret.
pub(crate) async fn deploy_key(
    state: &State,
    workspace_id: Uuid,
    secret_name: Option<&str>,
) -> anyhow::Result<Option<Vec<u8>>> {
    match secret_name {
        Some(name) if !name.is_empty() => {
            let row = state
                .store
                .latest_secret(workspace_id, None, name)
                .await?
                .ok_or_else(|| anyhow::anyhow!("deploy key secret '{name}' not found"))?;
            Ok(Some(state.master_key.open(&row.encrypted_value)?))
        }
        _ => Ok(None),
    }
}

/// What the deploy plan needs to know about one built service.
pub(crate) struct BuildRequest<'a> {
    pub service: &'a str,
    pub project: &'a str,
    pub ws_name: &'a str,
    pub repo: &'a str,
    pub key_secret_name: Option<String>,
    /// Ref or commit to deploy, as asked.
    pub rev: &'a str,
    pub dockerfile: &'a str,
    pub context: &'a str,
    /// Build args with templates resolved for the given commit values (see
    /// [`maurice_core::template::resolve_build_args`]).
    pub args: &'a (dyn Fn(BuildValues<'_>) -> BTreeMap<String, String> + Sync),
    pub inputs: &'a [String],
    pub target: Option<&'a str>,
    pub force: bool,
    /// Scratch name for the exported tree.
    pub checkout: &'a str,
}

/// The planned build: the plan's lines and what apply needs.
pub(crate) struct PlannedBuild {
    pub changes: Vec<StoredChange>,
    pub stored: StoredBuild,
    pub image_ref: String,
}

fn error(code: &str, target: String, message: String) -> StoredFinding {
    StoredFinding {
        severity: "error".into(),
        code: code.into(),
        message,
        target,
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// The plan line for a decision.
pub(crate) fn decision_change(
    d: &BuildDecision,
    req: &BuildRequest<'_>,
    sha: &str,
    image_ref: &str,
    changed_files: Option<usize>,
) -> StoredChange {
    let (kind, target) = match d {
        BuildDecision::Unchanged { since } => (
            "unchanged",
            format!(
                "{}: inputs unchanged since {} → {image_ref}",
                req.service,
                since.as_deref().map(short).unwrap_or("the last deployment")
            ),
        ),
        BuildDecision::Reuse => (
            "reuse_image",
            format!(
                "{}: reused {} for {}@{} → {image_ref}",
                req.service,
                image_ref
                    .rsplit_once(':')
                    .map(|(_, t)| t)
                    .unwrap_or(image_ref),
                req.rev,
                short(sha)
            ),
        ),
        BuildDecision::Build { forced } => (
            "build_image",
            format!(
                "{}@{} ({}) → {image_ref}{}",
                req.repo,
                req.rev,
                short(sha),
                if *forced {
                    " (forced: --no-cache --pull=always)".to_string()
                } else {
                    match changed_files {
                        Some(n) => format!(" (inputs changed: {n} files)"),
                        None => String::new(),
                    }
                }
            ),
        ),
    };
    StoredChange {
        kind: kind.into(),
        target,
        diff: String::new(),
        destructive: false,
    }
}

/// Fetch the mirror, pin the commit, hash the inputs and decide. Problems with the
/// repository or the inputs come back as a finding, so the plan shows them.
pub(crate) async fn plan_build(
    state: &State,
    workspace_id: Uuid,
    user: &UserRef,
    service_id: Uuid,
    req: &BuildRequest<'_>,
) -> Result<PlannedBuild, StoredFinding> {
    let target = format!("service:{}", req.service);
    let ssh_key = deploy_key(state, workspace_id, req.key_secret_name.as_deref())
        .await
        .map_err(|e| error("deploy.key", target.clone(), e.to_string()))?;
    let git = GitRepo {
        mirror: req.project.to_string(),
        url: req.repo.to_string(),
        ssh_key,
    };
    let agent = &state.agent;
    agent.git_fetch(user, &git).await.map_err(|e| {
        error(
            "deploy.git_fetch_failed",
            format!("project:{}", req.project),
            format!("fetching {}: {e}", req.repo),
        )
    })?;
    let sha = agent.git_resolve(user, &git, req.rev).await.map_err(|e| {
        error(
            "deploy.unknown_ref",
            format!("project:{}", req.project),
            e.to_string(),
        )
    })?;
    let mut tree = agent
        .git_ls_tree(user, &git, &sha)
        .await
        .map_err(|e| error("deploy.git_failed", target.clone(), e.to_string()))?;
    // `SOURCE_COMMIT` follows from the hashed inputs, so it enters the hash as written.
    let hashed_args = (req.args)(BuildValues {
        git_sha: Some(&sha),
        source_commit: None,
    });
    let inputs = BuildInputs {
        dockerfile: req.dockerfile,
        context: req.context,
        target: req.target,
        patterns: req.inputs,
        args: &hashed_args,
    };
    if agent.simulated() && tree.is_empty() {
        // `serve --dry-run` reads no repository; stand in a tree that has the inputs.
        tree = build_input::synthetic_tree(&inputs);
    }
    let ih = build_input::input_hash(&tree, &inputs).map_err(|e| {
        let code = match e {
            InputError::DockerfileMissing(_) => "build.dockerfile_missing",
            InputError::MatchesNothing(_) => "build.input_matches_nothing",
            InputError::InvalidPattern(..) => "build.input_invalid",
        };
        error(code, target.clone(), format!("at {}: {e}", short(&sha)))
    })?;
    let image = build_image_name(req.ws_name, req.project, req.service);
    let image_ref = format!("{image}:{}", ih.tag());
    let pathspecs = ih.pathspecs();
    let input_commit = agent
        .git_last_commit(user, &git, &sha, &pathspecs)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| sha.clone());
    let exists = agent.image_exists(user, &image_ref).await.unwrap_or(false);
    let last = state
        .store
        .latest_healthy_deployment(service_id)
        .await
        .map_err(|e| error("deploy.store", target.clone(), e.to_string()))?;
    let decision = build_input::decide(
        last.as_ref().and_then(last_build),
        &ih.hash,
        exists,
        req.force,
    );
    // "inputs changed: N files" when the previous deployment's commit is known.
    let changed = match (&decision, last.as_ref().and_then(|d| d.git_sha.as_deref())) {
        (BuildDecision::Build { forced: false }, Some(prev)) if prev != sha => agent
            .git_diff_names(user, &git, prev, &sha, &pathspecs)
            .await
            .ok()
            .map(|v| v.len()),
        _ => None,
    };
    let changes = vec![decision_change(&decision, req, &sha, &image_ref, changed)];
    let stored = StoredBuild {
        repo: req.repo.to_string(),
        git_ref: req.rev.to_string(),
        key_secret_name: req.key_secret_name.clone(),
        dockerfile: req.dockerfile.to_string(),
        context: req.context.to_string(),
        args: (req.args)(BuildValues {
            git_sha: Some(&sha),
            source_commit: Some(&input_commit),
        })
        .into_iter()
        .collect(),
        image,
        checkout: req.checkout.to_string(),
        mirror: req.project.to_string(),
        commit: sha,
        target: req.target.map(str::to_string),
        image_ref: image_ref.clone(),
        force: req.force,
        input_hash: Some(ih.hash.clone()),
        inputs: Some(ih.summary()),
        input_commit: Some(input_commit),
    };
    Ok(PlannedBuild {
        changes,
        stored,
        image_ref,
    })
}

fn last_build(d: &DeploymentRow) -> Option<LastBuild<'_>> {
    Some(LastBuild {
        input_hash: d.input_hash.as_deref()?,
        input_commit: d.input_commit.as_deref(),
    })
}

/// What apply did for a built service, for the deployment record.
pub(crate) struct BuiltImage {
    pub image_ref: String,
    pub commit: String,
    pub reused: bool,
}

/// Apply side: run the image that exists for these inputs, or build it from the pinned
/// commit. `progress` gets `(started, line)` before and after the slow part.
pub(crate) async fn run_build(
    state: &State,
    workspace_id: Uuid,
    user: &UserRef,
    b: &StoredBuild,
    progress: &mut Vec<(bool, String)>,
) -> anyhow::Result<BuiltImage> {
    let git = GitRepo {
        // Plans made before change detection carry no mirror name.
        mirror: if b.mirror.is_empty() {
            b.checkout.clone()
        } else {
            b.mirror.clone()
        },
        url: b.repo.clone(),
        ssh_key: deploy_key(state, workspace_id, b.key_secret_name.as_deref()).await?,
    };
    let commit = if b.commit.is_empty() {
        // An older plan: resolve its ref now, as builds used to.
        state.agent.git_fetch(user, &git).await?;
        state.agent.git_resolve(user, &git, &b.git_ref).await?
    } else {
        b.commit.clone()
    };
    let image_ref = if b.image_ref.is_empty() {
        format!("{}:{}", b.image, short(&commit))
    } else {
        b.image_ref.clone()
    };
    // An image for the same inputs is the same build; only a forced rebuild ignores it.
    let reused = !b.force
        && !b.image_ref.is_empty()
        && state
            .agent
            .image_exists(user, &image_ref)
            .await
            .unwrap_or(false);
    if reused {
        progress.push((true, format!("{image_ref} exists, not building")));
        progress.push((false, format!("reused {image_ref}")));
    } else {
        progress.push((
            true,
            format!(
                "building {image_ref} from {}@{}{}",
                b.repo,
                short(&commit),
                if b.force { " without cache" } else { "" }
            ),
        ));
        let result = state
            .agent
            .build_image(
                user,
                &maurice_agent::BuildSpec {
                    repo: git,
                    commit: commit.clone(),
                    dockerfile: b.dockerfile.clone(),
                    context: b.context.clone(),
                    args: b.args.clone(),
                    target: b.target.clone(),
                    image_ref: image_ref.clone(),
                    checkout: b.checkout.clone(),
                    force: b.force,
                },
            )
            .await?;
        progress.push((
            false,
            format!("built {} from {}", result.image_ref, short(&commit)),
        ));
    }
    Ok(BuiltImage {
        image_ref,
        commit,
        reused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Args = dyn Fn(BuildValues<'_>) -> BTreeMap<String, String> + Sync;

    fn req(args: &Args) -> BuildRequest<'_> {
        BuildRequest {
            service: "api",
            project: "shop",
            ws_name: "acme",
            repo: "file:///srv/shop.git",
            key_secret_name: None,
            rev: "main",
            dockerfile: "docker/app.Dockerfile",
            context: ".",
            args,
            inputs: &[],
            target: None,
            force: false,
            checkout: "dev-api",
        }
    }

    #[test]
    fn image_names() {
        assert_eq!(
            build_image_name("acme", "shop", "api"),
            "localhost/acme/shop/api"
        );
        assert!(is_built_image_of(
            "localhost/acme/shop/api:in-0123456789abcdef",
            "acme",
            "api"
        ));
        assert!(is_built_image_of(
            "localhost/acme/dev/api:a732268fc93d",
            "acme",
            "api"
        ));
        assert!(!is_built_image_of(
            "localhost/acme/shop/web:in-0123",
            "acme",
            "api"
        ));
        assert!(!is_built_image_of(
            "localhost/other/shop/api:in-0123",
            "acme",
            "api"
        ));
        assert!(!is_built_image_of("localhost/acme/api:x", "acme", "api"));
        assert!(!is_built_image_of("docker.io/library/api:1", "acme", "api"));
    }

    #[test]
    fn plan_lines() {
        let args = |_: BuildValues<'_>| BTreeMap::new();
        let r = req(&args);
        let sha = "a732268fc93d0123456789abcdef0123456789ab";
        let img = "localhost/acme/shop/api:in-5be0c4d1e8a27f93";
        let c = decision_change(
            &BuildDecision::Unchanged {
                since: Some("1c9e4b7aaaabbbbccccddddeeeeffff000011112".into()),
            },
            &r,
            sha,
            img,
            None,
        );
        assert_eq!(c.kind, "unchanged");
        assert_eq!(
            c.target,
            format!("api: inputs unchanged since 1c9e4b7aaaab → {img}")
        );
        let c = decision_change(&BuildDecision::Reuse, &r, sha, img, None);
        assert_eq!(c.kind, "reuse_image");
        assert!(
            c.target
                .contains("reused in-5be0c4d1e8a27f93 for main@a732268fc93d"),
            "{}",
            c.target
        );
        let c = decision_change(
            &BuildDecision::Build { forced: false },
            &r,
            sha,
            img,
            Some(38),
        );
        assert_eq!(c.kind, "build_image");
        assert!(
            c.target.ends_with("(inputs changed: 38 files)"),
            "{}",
            c.target
        );
        assert!(c.target.contains("main (a732268fc93d)"));
        let c = decision_change(
            &BuildDecision::Build { forced: true },
            &r,
            sha,
            img,
            Some(38),
        );
        assert!(
            c.target.ends_with("(forced: --no-cache --pull=always)"),
            "{}",
            c.target
        );
    }
}
