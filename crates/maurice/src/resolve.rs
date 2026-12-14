//! Names for CLI arguments. Every argument that identifies a workspace, service or
//! project takes the id or the name; this module turns a name into the id (or, for
//! projects, an id into the name the API takes) so the commands only ever see what
//! the API expects.
//!
//! Services are named `<service>`, `<workspace>/<service>`, `<env>/<service>` or
//! `<workspace>/<env>/<service>`; the shortest form that is unambiguous works.

use crate::tier::Tier;
use maurice_api::proto::maurice::v1::*;

/// A value the API can take as an id as it is.
pub fn is_id(s: &str) -> bool {
    uuid::Uuid::parse_str(s.trim()).is_ok()
}

const ENVS: [&str; 3] = ["dev", "staging", "prod"];

/// One service as the resolver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEntry {
    pub id: String,
    pub workspace: String,
    pub env: String,
    pub name: String,
}

impl ServiceEntry {
    fn path(&self) -> String {
        format!("{}/{}/{}", self.workspace, self.env, self.name)
    }
}

/// The id of the workspace called `arg`, from `(id, name)` pairs.
pub fn pick_workspace(arg: &str, workspaces: &[(String, String)]) -> anyhow::Result<String> {
    let hits: Vec<&(String, String)> = workspaces.iter().filter(|(_, n)| n == arg).collect();
    match hits.as_slice() {
        [(id, _)] => Ok(id.clone()),
        [] => anyhow::bail!("no workspace named '{arg}' (or you cannot see it)"),
        many => anyhow::bail!(
            "'{arg}' names {} workspaces; use the id: {}",
            many.len(),
            many.iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `[workspace/][env/]service`, split into the scope and the service name.
pub fn split_service_spec(arg: &str) -> anyhow::Result<(Vec<&str>, &str)> {
    let parts: Vec<&str> = arg.split('/').collect();
    if parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        anyhow::bail!(
            "'{arg}' is not a service: use an id, <service>, <workspace>/<service>, \
             <env>/<service> or <workspace>/<env>/<service>"
        );
    }
    let (name, scope) = parts.split_last().expect("split yields at least one part");
    Ok((scope.to_vec(), name))
}

/// The id of the service `arg` names among `services`.
pub fn pick_service(arg: &str, services: &[ServiceEntry]) -> anyhow::Result<String> {
    let (scope, name) = split_service_spec(arg)?;
    let hits: Vec<&ServiceEntry> = services
        .iter()
        .filter(|s| s.name == name)
        .filter(|s| match scope.as_slice() {
            [] => true,
            // Either a workspace or an environment; both readings count.
            [a] => s.workspace == *a || s.env == *a,
            [w, e] => s.workspace == *w && s.env == *e,
            _ => false,
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => anyhow::bail!("no service '{arg}' (or you cannot see it)"),
        many => anyhow::bail!(
            "'{arg}' matches {} services; say which: {}",
            many.len(),
            many.iter().map(|s| s.path()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// The name of the project `arg` names (an id or already a name) among `(id, name)` pairs.
pub fn project_name(arg: &str, projects: &[(String, String)]) -> anyhow::Result<String> {
    if !is_id(arg) {
        return Ok(arg.to_string());
    }
    projects
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(arg.trim()))
        .map(|(_, n)| n.clone())
        .ok_or_else(|| anyhow::anyhow!("no project with id {arg} in this workspace"))
}

/// Looks names up through the panel; ids pass through without a call.
pub struct Resolver {
    workspaces: WorkspacesClient<connectrpc::client::HttpClient>,
    services: ServicesClient<connectrpc::client::HttpClient>,
    projects: ProjectsClient<connectrpc::client::HttpClient>,
}

impl Resolver {
    pub fn new(server: &str, tier: Tier) -> anyhow::Result<Self> {
        let c = || crate::ctl::config(server, tier);
        let http = connectrpc::client::HttpClient::plaintext;
        Ok(Self {
            workspaces: WorkspacesClient::new(http(), c()?),
            services: ServicesClient::new(http(), c()?),
            projects: ProjectsClient::new(http(), c()?),
        })
    }

    async fn all_workspaces(&self) -> anyhow::Result<Vec<(String, String)>> {
        let resp = self
            .workspaces
            .list(ListWorkspacesRequest::default())
            .await?
            .into_owned();
        Ok(resp
            .workspaces
            .into_iter()
            .map(|w| (w.id, w.name))
            .collect())
    }

    /// Workspace id for an id or a name.
    pub async fn workspace(&self, arg: &str) -> anyhow::Result<String> {
        if is_id(arg) {
            return Ok(arg.trim().to_string());
        }
        pick_workspace(arg, &self.all_workspaces().await?)
    }

    /// Service id for an id or `[workspace/][env/]service`.
    pub async fn service(&self, arg: &str) -> anyhow::Result<String> {
        if is_id(arg) {
            return Ok(arg.trim().to_string());
        }
        let (scope, _) = split_service_spec(arg)?;
        let mut workspaces = self.all_workspaces().await?;
        // Only the workspaces the spec can mean: a first part that is not an
        // environment name must be a workspace.
        if let Some(first) = scope.first()
            && (scope.len() == 2 || !ENVS.contains(first))
        {
            workspaces.retain(|(_, n)| n == first);
        }
        let mut entries = Vec::new();
        for (id, ws_name) in &workspaces {
            let resp = self
                .services
                .list(ListServicesRequest {
                    workspace_id: id.clone(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            entries.extend(resp.services.into_iter().map(|s| ServiceEntry {
                env: crate::ctl::env_label(s.environment.as_known()).to_string(),
                id: s.id,
                workspace: ws_name.clone(),
                name: s.name,
            }));
        }
        pick_service(arg, &entries)
    }

    /// Project name for a name or an id, inside a resolved workspace.
    pub async fn project(&self, workspace_id: &str, arg: &str) -> anyhow::Result<String> {
        if !is_id(arg) {
            return Ok(arg.to_string());
        }
        let resp = self
            .projects
            .list(ListProjectsRequest {
                workspace_id: workspace_id.to_string(),
                ..Default::default()
            })
            .await?
            .into_owned();
        let pairs: Vec<(String, String)> =
            resp.projects.into_iter().map(|p| (p.id, p.name)).collect();
        project_name(arg, &pairs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS1: &str = "0193a5f0-0000-7000-8000-000000000001";

    fn svc(id: &str, ws: &str, env: &str, name: &str) -> ServiceEntry {
        ServiceEntry {
            id: id.into(),
            workspace: ws.into(),
            env: env.into(),
            name: name.into(),
        }
    }

    fn fleet() -> Vec<ServiceEntry> {
        vec![
            svc("1", "shop", "dev", "web"),
            svc("2", "shop", "prod", "web"),
            svc("3", "shop", "prod", "postgres"),
            svc("4", "blog", "prod", "web"),
            svc("5", "prod", "dev", "api"),
        ]
    }

    #[test]
    fn ids_pass_through() {
        assert!(is_id(WS1));
        assert!(is_id(&WS1.to_uppercase()));
        assert!(!is_id("shop"));
        assert!(!is_id("shop/web"));
    }

    #[test]
    fn workspaces_by_name() {
        let list = vec![
            ("a".to_string(), "shop".to_string()),
            ("b".to_string(), "blog".to_string()),
        ];
        assert_eq!(pick_workspace("blog", &list).unwrap(), "b");
        let err = pick_workspace("nope", &list).unwrap_err().to_string();
        assert!(err.contains("no workspace named 'nope'"), "{err}");
        let dup = vec![
            ("a".to_string(), "x".to_string()),
            ("b".to_string(), "x".to_string()),
        ];
        let err = pick_workspace("x", &dup).unwrap_err().to_string();
        assert!(
            err.contains("2 workspaces") && err.contains("a, b"),
            "{err}"
        );
    }

    #[test]
    fn services_by_the_shortest_unambiguous_path() {
        let f = fleet();
        assert_eq!(pick_service("postgres", &f).unwrap(), "3");
        assert_eq!(pick_service("shop/prod/web", &f).unwrap(), "2");
        assert_eq!(pick_service("blog/web", &f).unwrap(), "4");
        assert_eq!(pick_service("dev/web", &f).unwrap(), "1");
        // A workspace named like an environment still works.
        assert_eq!(pick_service("prod/api", &f).unwrap(), "5");
    }

    #[test]
    fn ambiguous_or_missing_services_are_errors() {
        let f = fleet();
        let err = pick_service("web", &f).unwrap_err().to_string();
        assert!(
            err.contains("matches 3 services")
                && err.contains("shop/dev/web")
                && err.contains("blog/prod/web"),
            "{err}"
        );
        let err = pick_service("prod/web", &f).unwrap_err().to_string();
        assert!(err.contains("matches 2 services"), "{err}");
        assert!(pick_service("shop/web", &f).is_err());
        let err = pick_service("shop/dev/cache", &f).unwrap_err().to_string();
        assert!(err.contains("no service 'shop/dev/cache'"), "{err}");
        assert!(pick_service("a/b/c/d", &f).is_err());
        assert!(pick_service("shop//web", &f).is_err());
    }

    #[test]
    fn projects_by_id_or_name() {
        let list = vec![(WS1.to_string(), "storefront".to_string())];
        assert_eq!(project_name("default", &list).unwrap(), "default");
        assert_eq!(project_name(WS1, &list).unwrap(), "storefront");
        assert!(project_name("0193a5f0-0000-7000-8000-00000000ffff", &list).is_err());
    }
}
