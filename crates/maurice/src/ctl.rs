//! Client-side commands: talk to a running panel over Connect. This is what
//! `marik` and `maurice` do for day-to-day work; `host` commands bypass the
//! panel and are for the host itself.

use crate::resolve::Resolver;
use crate::tier::Tier;
use clap::Subcommand;
use connectrpc::client::{ClientConfig, HttpClient};
use maurice_api::proto::maurice::v1::*;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum WorkspaceCommand {
    /// List workspaces.
    List,
    /// Show one workspace.
    Get { id: String },
    /// Plan creating a workspace; prints the plan. Apply it with `plan apply`.
    Create {
        name: String,
        /// Environments to create: dev, staging, prod. Repeat the flag; default dev and prod.
        #[arg(long = "env", value_name = "ENV")]
        envs: Vec<String>,
        /// Host ports reserved for the workspace: 100, 500 or 1000.
        #[arg(long, default_value_t = 500)]
        block_size: u32,
    },
    /// Show the port block of a workspace, what is bound in it and the next free port.
    Ports { id: String },
    /// Plan adding an environment (and its network) to a workspace.
    AddEnv {
        id: String,
        /// dev, staging or prod.
        env: String,
    },
    /// Plan deleting a workspace. Destructive.
    Delete {
        id: String,
        /// Also remove home, containers and volumes.
        #[arg(long)]
        purge: bool,
    },
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// List services of a workspace.
    List {
        workspace: String,
        /// Only this environment.
        #[arg(long)]
        env: Option<String>,
    },
    /// Show one service as JSON.
    Get { id: String },
    /// Show the unit file that is on disk for a service.
    Unit { id: String },
    /// Print recent journal lines of a service.
    Logs {
        id: String,
        #[arg(long, default_value_t = 100)]
        tail: u32,
        /// Keep printing new lines until interrupted.
        #[arg(long, short = 'f')]
        follow: bool,
        /// Print entries as they come: epoch seconds, [journald priority], message.
        #[arg(long)]
        raw: bool,
    },
    /// Stream resource usage of a service's container.
    Stats {
        id: String,
        /// Stop after this many samples (0 = until interrupted).
        #[arg(long, default_value_t = 5)]
        count: u32,
    },
    /// Plan creating or replacing a service from a JSON definition (proto JSON, see examples/).
    Upsert {
        workspace: String,
        #[arg(long, short = 'f')]
        file: std::path::PathBuf,
        /// Project of the service: `default` for a new service, unchanged for an
        /// existing one when omitted; a different project moves the service.
        #[arg(long)]
        project: Option<String>,
        /// Environment to place the service in (required for a new service).
        #[arg(long)]
        env: Option<String>,
        // Boxed: the flags dwarf the other variants.
        #[command(flatten)]
        runtime: Box<RuntimeFlags>,
        #[command(flatten)]
        build: BuildFlags,
    },
    /// Plan starting (or restarting) a service from its units. A built service builds
    /// only when its inputs changed and reuses an existing image for the same inputs.
    /// A service that already runs, healthy, with the same image and unit is left
    /// alone ("up to date, nothing to do"); `service restart` restarts it anyway.
    Deploy {
        id: String,
        /// Branch, tag or commit to build (pinned to a commit in the plan); default: the
        /// project's ref.
        #[arg(long = "ref", value_name = "REF")]
        git_ref: Option<String>,
        /// Build even if an image for the same inputs exists, without layer cache and
        /// pulling base images again.
        #[arg(long)]
        rebuild: bool,
    },
    /// Plan deleting a service. Destructive.
    Delete {
        id: String,
        /// Also remove the service's .volume units (the data stays on disk). A scratch
        /// copy restored from a backup always loses its volumes and their data.
        #[arg(long)]
        purge_volumes: bool,
    },
    /// Restart a service now (reversible, no plan).
    Restart { id: String },
    /// Stop a service now (reversible, no plan).
    Stop { id: String },
    /// Run a one-off command in the service's running container and print its output;
    /// exits with the command's status. No terminal: `marik service exec web -- pnpm admin:create`.
    Exec {
        id: String,
        /// Seconds before the command is stopped (default 120, at most 1800).
        #[arg(long, default_value_t = 0)]
        timeout: u32,
        /// Send this command's stdin to the command (until EOF).
        #[arg(long)]
        stdin: bool,
        /// Program and arguments, after `--`. Passed as they are, without a shell.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
}

/// Overrides for the runtime fields of a JSON definition; unset flags keep the file's values.
#[derive(clap::Args, Default)]
pub struct RuntimeFlags {
    /// Health check run inside the container; the deploy waits until it passes.
    /// `none` disables the image's own check.
    #[arg(long, allow_hyphen_values = true)]
    health_cmd: Option<String>,
    /// Time between checks, a Podman duration such as 10s or 1m30s (default 10s).
    #[arg(long)]
    health_interval: Option<String>,
    /// How long one check may take (Podman's default 30s).
    #[arg(long)]
    health_timeout: Option<String>,
    /// Failed checks in a row before the container is unhealthy (Podman's default 3).
    #[arg(long)]
    health_retries: Option<u32>,
    /// Grace period after start in which failures do not count (default 15s).
    #[arg(long)]
    health_start_period: Option<String>,
    /// Replace the image's command, as shell words: --command 'dragonfly --logtostderr'.
    /// An empty string keeps the image's command.
    #[arg(long, allow_hyphen_values = true)]
    command: Option<String>,
    /// Resource limit inside the container, name=soft[:hard]; repeat the flag.
    /// Replaces the file's list, e.g. --ulimit memlock=-1:-1.
    #[arg(
        long = "ulimit",
        value_name = "NAME=SOFT[:HARD]",
        allow_hyphen_values = true
    )]
    ulimits: Vec<String>,
    /// Start after another service of the environment, NAME[:started|healthy|completed]
    /// (default started); repeat the flag. Replaces the file's list.
    #[arg(long = "depends-on", value_name = "NAME[:CONDITION]")]
    depends_on: Vec<String>,
    /// Mount a named volume, NAME:/PATH[:ro]; repeat the flag. Replaces the file's list.
    /// Host paths are not accepted.
    #[arg(long = "volume", value_name = "NAME:/PATH[:ro]")]
    volumes: Vec<String>,
}

/// `NAME[:CONDITION]` of `--depends-on`.
fn parse_dependency(v: &str) -> anyhow::Result<Dependency> {
    let (name, cond) = v.split_once(':').unwrap_or((v, "started"));
    let condition = match cond {
        "started" => DependencyCondition::DEPENDENCY_CONDITION_STARTED,
        "healthy" => DependencyCondition::DEPENDENCY_CONDITION_HEALTHY,
        "completed" => DependencyCondition::DEPENDENCY_CONDITION_COMPLETED,
        other => anyhow::bail!(
            "--depends-on {v}: condition '{other}' must be started, healthy or completed"
        ),
    };
    anyhow::ensure!(!name.is_empty(), "--depends-on needs a service name");
    Ok(Dependency {
        service: name.into(),
        condition: condition.into(),
        ..Default::default()
    })
}

/// `NAME:/PATH[:ro]` of `--volume`.
fn parse_volume(v: &str) -> anyhow::Result<Volume> {
    let bad = || anyhow::anyhow!("--volume {v}: expected NAME:/PATH or NAME:/PATH:ro");
    let (name, rest) = v.split_once(':').ok_or_else(bad)?;
    anyhow::ensure!(
        !name.is_empty() && !name.starts_with('/') && !name.starts_with('.'),
        "--volume {v}: only named volumes can be mounted, not host paths"
    );
    let (target, read_only) = match rest.rsplit_once(':') {
        Some((t, "ro")) => (t, true),
        Some((t, "rw")) => (t, false),
        Some(_) => return Err(bad()),
        None => (rest, false),
    };
    anyhow::ensure!(target.starts_with('/'), bad());
    Ok(Volume {
        name: name.into(),
        target: target.into(),
        read_only,
        ..Default::default()
    })
}

/// Overrides for the build fields of a JSON definition; unset flags keep the file's values.
#[derive(clap::Args, Default)]
pub struct BuildFlags {
    /// Path or glob the image depends on, from the repository root; repeat the flag.
    /// Replaces the file's list, e.g. --input 'services/api/**' --input package.json.
    /// Without inputs the whole build context counts.
    #[arg(long = "input", value_name = "GLOB")]
    inputs: Vec<String>,
    /// Dockerfile stage to build (`--target`); an empty string builds the last stage.
    #[arg(long)]
    build_target: Option<String>,
}

impl BuildFlags {
    fn apply(self, svc: &mut Service) {
        if !self.inputs.is_empty() {
            svc.build_inputs = self.inputs;
        }
        if let Some(t) = self.build_target {
            svc.build_target = t;
        }
    }
}

impl RuntimeFlags {
    fn apply(self, svc: &mut Service) -> anyhow::Result<()> {
        if let Some(v) = self.health_cmd {
            svc.health_cmd = v;
        }
        if let Some(v) = self.health_interval {
            svc.health_interval = v;
        }
        if let Some(v) = self.health_timeout {
            svc.health_timeout = v;
        }
        if let Some(v) = self.health_retries {
            svc.health_retries = v;
        }
        if let Some(v) = self.health_start_period {
            svc.health_start_period = v;
        }
        if let Some(v) = self.command {
            svc.command = split_words(&v)?;
        }
        if !self.ulimits.is_empty() {
            svc.ulimits = self.ulimits;
        }
        if !self.depends_on.is_empty() {
            svc.depends_on = self
                .depends_on
                .iter()
                .map(|d| parse_dependency(d))
                .collect::<anyhow::Result<_>>()?;
        }
        if !self.volumes.is_empty() {
            svc.volumes = self
                .volumes
                .iter()
                .map(|v| parse_volume(v))
                .collect::<anyhow::Result<_>>()?;
        }
        Ok(())
    }
}

/// Split a command line like a POSIX shell does for words: whitespace separates,
/// single quotes are literal, double quotes allow `\"` and `\\`, a backslash escapes
/// the next character outside quotes. No expansion of any kind.
fn split_words(s: &str) -> anyhow::Result<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => anyhow::bail!("unterminated ' in command"),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => cur.push(c),
                            Some(c) => {
                                cur.push('\\');
                                cur.push(c);
                            }
                            None => anyhow::bail!("unterminated \" in command"),
                        },
                        Some(c) => cur.push(c),
                        None => anyhow::bail!("unterminated \" in command"),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(c) => cur.push(c),
                    None => anyhow::bail!("trailing \\ in command"),
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// List projects of a workspace with their repositories.
    List { workspace: String },
    /// Create a project or set its repository, branch and deploy key secret.
    Set {
        workspace: String,
        name: String,
        /// Clone URL. Use ssh:// or git@ for private repositories and pass --key-secret.
        #[arg(long)]
        repo: Option<String>,
        /// Branch or tag to build from.
        #[arg(long = "ref", default_value = "main")]
        git_ref: String,
        /// Workspace secret holding the private deploy key (PEM).
        #[arg(long)]
        key_secret: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SecretCommand {
    /// List secret names and versions of a workspace.
    List { workspace: String },
    /// Set a secret value; reads the value from stdin.
    Set {
        workspace: String,
        name: String,
        /// Scope the secret to one environment; without it the secret is shared by the workspace.
        #[arg(long)]
        env: Option<String>,
    },
    /// Delete a secret: every version and its podman secret. Refused while a service,
    /// a deploy key or an installed unit uses it. Needs the maurice tier.
    Delete {
        workspace: String,
        name: String,
        /// The environment's secret; without it the shared one.
        #[arg(long)]
        env: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum VarCommand {
    /// List the variables of a workspace, workspace-wide and per environment.
    List { workspace: String },
    /// Set a variable. Prints one plan per environment for the services that use it
    /// (apply them to rewrite units and restart) and the built services to redeploy.
    Set {
        workspace: String,
        name: String,
        /// May hold {{service.field}} references and other ${NAME}s.
        #[arg(allow_hyphen_values = true)]
        value: String,
        /// Scope the variable to one environment; without it the whole workspace sees it.
        #[arg(long)]
        env: Option<String>,
    },
    /// Delete a variable; refused while a template needs it.
    Delete {
        workspace: String,
        name: String,
        #[arg(long)]
        env: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum PlanCommand {
    /// Show a plan.
    Get { id: String },
    /// Apply a plan and stream progress.
    Apply {
        id: String,
        /// Confirm a destructive plan.
        #[arg(long)]
        confirm: bool,
    },
    /// Discard a plan.
    Discard { id: String },
}

#[derive(Subcommand)]
pub enum RouteCommand {
    /// List routes of a workspace: block port → service port, visibility, domains.
    List { workspace: String },
    /// Show both edges' state for a workspace.
    Status { workspace: String },
    /// Plan exposing a container port of a service on the workspace edge.
    Expose {
        service: String,
        /// Container port to proxy to.
        #[arg(long)]
        port: u32,
        /// Reachable only from other workspaces on the internal address.
        #[arg(long)]
        internal: bool,
        /// Block port to listen on; default: next free.
        #[arg(long, default_value_t = 0)]
        block_port: u32,
        /// Attach a domain on the host edge (public routes).
        #[arg(long)]
        domain: Option<String>,
        /// auto (public CA), internal (Caddy's CA) or off (plain HTTP).
        #[arg(long, default_value = "auto")]
        tls: String,
        /// Public address the domain listens on; default: every address.
        #[arg(long)]
        public_ip: Option<String>,
    },
    /// Plan removing a route and its domains.
    Unexpose { route: String },
    /// Plan attaching a domain to a public route.
    AddDomain {
        route: String,
        domain: String,
        #[arg(long, default_value = "auto")]
        tls: String,
        #[arg(long)]
        public_ip: Option<String>,
    },
    /// Plan removing a domain.
    RemoveDomain { domain: String },
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Sign in with a login and password; stores an API token for later calls.
    Login {
        /// Panel login; asked for when omitted.
        #[arg(long, short = 'u')]
        user: Option<String>,
    },
    /// Forget the stored token.
    Logout,
    /// Show who the stored token belongs to.
    Whoami,
}

type Client = HttpClient;

/// Where the CLI keeps its token: `$XDG_CONFIG_HOME/maurice/token` or `~/.config/maurice/token`.
fn token_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("maurice").join("token"))
}

fn stored_token() -> Option<String> {
    if let Ok(t) = std::env::var("MAURICE_TOKEN")
        && !t.trim().is_empty()
    {
        return Some(t.trim().to_string());
    }
    let text = std::fs::read_to_string(token_path()?).ok()?;
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn save_token(token: &str) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = token_path().ok_or_else(|| anyhow::anyhow!("no HOME to store the token in"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, format!("{token}\n"))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(path)
}

/// Client configuration: the stored token as a bearer and the tier for the audit log.
pub(crate) fn config(server: &str, tier: Tier) -> anyhow::Result<ClientConfig> {
    let mut headers = http::HeaderMap::new();
    if let Some(t) = stored_token() {
        headers.insert(http::header::AUTHORIZATION, format!("Bearer {t}").parse()?);
    }
    headers.insert(
        http::HeaderName::from_static(maurice_api::auth::TIER_HEADER),
        tier.to_string().parse()?,
    );
    Ok(ClientConfig::new(server.parse()?).with_default_headers(headers))
}

fn parse_tls(s: &str) -> anyhow::Result<TlsMode> {
    match s {
        "auto" => Ok(TlsMode::TLS_MODE_AUTO),
        "internal" => Ok(TlsMode::TLS_MODE_INTERNAL),
        "off" => Ok(TlsMode::TLS_MODE_OFF),
        other => anyhow::bail!("tls must be auto, internal or off, got {other}"),
    }
}

pub async fn route(cmd: RouteCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = EdgeClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        RouteCommand::List { workspace } => {
            let resp = client
                .list_routes(ListRoutesRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.routes.is_empty() {
                println!("no routes");
            }
            for r in &resp.routes {
                let domains: Vec<String> = r
                    .domains
                    .iter()
                    .map(|d| {
                        format!(
                            "{} ({})",
                            d.name,
                            format!("{:?}", d.tls)
                                .to_lowercase()
                                .replace("tls_mode_", "")
                        )
                    })
                    .collect();
                println!(
                    "{:<36} :{:<6} → {:<8} {:<10}:{:<6} {:<9} {:<28} {}",
                    r.id,
                    r.block_port,
                    env_label(r.environment.as_known()),
                    r.service,
                    r.container_port,
                    format!("{:?}", r.visibility)
                        .to_lowercase()
                        .replace("visibility_", ""),
                    if r.upstream.is_empty() {
                        "(not deployed)".to_string()
                    } else {
                        r.upstream.clone()
                    },
                    domains.join(", ")
                );
            }
        }
        RouteCommand::Status { workspace } => {
            let s = client
                .get_edge_status(GetEdgeStatusRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!(
                "host edge: {}  workspace edge: {}  internal address: {}",
                s.host_edge,
                s.workspace_edge,
                if s.internal_addr.is_empty() {
                    "-"
                } else {
                    &s.internal_addr
                }
            );
        }
        RouteCommand::Expose {
            service,
            port,
            internal,
            block_port,
            domain,
            tls,
            public_ip,
        } => {
            let p = client
                .plan_expose(PlanExposeRequest {
                    service_id: names.service(&service).await?,
                    container_port: port,
                    visibility: if internal {
                        Visibility::VISIBILITY_INTERNAL
                    } else {
                        Visibility::VISIBILITY_PUBLIC
                    }
                    .into(),
                    block_port,
                    domain: domain.unwrap_or_default(),
                    public_ip: public_ip.unwrap_or_default(),
                    tls: parse_tls(&tls)?.into(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        RouteCommand::Unexpose { route } => {
            let p = client
                .plan_unexpose(PlanUnexposeRequest {
                    route_id: route,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        RouteCommand::AddDomain {
            route,
            domain,
            tls,
            public_ip,
        } => {
            let p = client
                .plan_add_domain(PlanAddDomainRequest {
                    route_id: route,
                    domain,
                    public_ip: public_ip.unwrap_or_default(),
                    tls: parse_tls(&tls)?.into(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        RouteCommand::RemoveDomain { domain } => {
            let p = client
                .plan_remove_domain(PlanRemoveDomainRequest {
                    domain_id: domain,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
    }
    Ok(())
}

pub async fn auth(cmd: AuthCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = AuthClient::new(Client::plaintext(), config(server, tier)?);
    match cmd {
        AuthCommand::Login { user } => {
            let login = match user {
                Some(u) => u,
                None => {
                    eprint!("login: ");
                    let mut l = String::new();
                    std::io::stdin().read_line(&mut l)?;
                    l.trim().to_string()
                }
            };
            // Scripts pass the password in the environment; humans are prompted.
            let password = match std::env::var("MAURICE_PASSWORD") {
                Ok(p) if !p.is_empty() => p,
                _ => rpassword::prompt_password("password: ")?,
            };
            let host = std::fs::read_to_string("/etc/hostname")
                .map(|h| h.trim().to_string())
                .unwrap_or_else(|_| "host".into());
            let resp = client
                .login(LoginRequest {
                    login: login.clone(),
                    password,
                    create_token: true,
                    token_name: format!("cli@{host}"),
                    ..Default::default()
                })
                .await?
                .into_owned();
            let path = save_token(&resp.token)?;
            let role = resp
                .user
                .as_option()
                .map(|u| format!("{:?}", u.role).to_lowercase().replace("role_", ""))
                .unwrap_or_default();
            println!(
                "signed in as {login} ({role}); token stored in {}",
                path.display()
            );
        }
        AuthCommand::Logout => {
            if let Some(p) = token_path()
                && p.exists()
            {
                std::fs::remove_file(&p)?;
                println!("token removed from {}", p.display());
            } else {
                println!("no stored token");
            }
        }
        AuthCommand::Whoami => {
            let u = client.me(MeRequest::default()).await?.into_owned();
            println!(
                "{} ({}){}",
                u.login,
                format!("{:?}", u.role).to_lowercase().replace("role_", ""),
                if u.disabled { "  [disabled]" } else { "" }
            );
        }
    }
    Ok(())
}

fn parse_env(s: &str) -> anyhow::Result<Env> {
    match s {
        "dev" => Ok(Env::ENV_DEV),
        "staging" => Ok(Env::ENV_STAGING),
        "prod" => Ok(Env::ENV_PROD),
        other => anyhow::bail!("env must be dev, staging or prod, got {other}"),
    }
}

pub(crate) fn env_label(e: Option<Env>) -> &'static str {
    match e {
        Some(Env::ENV_DEV) => "dev",
        Some(Env::ENV_STAGING) => "staging",
        Some(Env::ENV_PROD) => "prod",
        _ => "-",
    }
}

static LOCAL_OFFSET: std::sync::OnceLock<time::UtcOffset> = std::sync::OnceLock::new();

/// Read the local UTC offset; call while the process is still single-threaded.
pub fn init_local_offset() {
    if let Ok(o) = time::UtcOffset::current_local_offset() {
        let _ = LOCAL_OFFSET.set(o);
    }
}

fn local_offset() -> time::UtcOffset {
    LOCAL_OFFSET.get().copied().unwrap_or(time::UtcOffset::UTC)
}

/// One journal entry as `2026-12-14 10:23:45.123  message`, local time, trailing
/// newlines dropped so entries do not come out double-spaced.
fn log_line(secs: i64, nanos: i32, message: &str, offset: time::UtcOffset) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(secs)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
        .to_offset(offset);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}  {}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        nanos.clamp(0, 999_999_999) / 1_000_000,
        message.trim_end_matches(['\n', '\r'])
    )
}

fn print_json<T: serde::Serialize>(v: &T) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub(crate) fn print_plan(p: &Plan) {
    println!(
        "plan {}{}",
        p.id,
        if p.destructive { "  [destructive]" } else { "" }
    );
    for c in &p.changes {
        println!(
            "  {:<14} {}",
            format!("{:?}", c.kind).to_lowercase().replace("kind_", ""),
            c.target
        );
        if !c.diff.is_empty() {
            for line in c.diff.lines() {
                println!("    {line}");
            }
        }
    }
    for f in &p.findings {
        println!(
            "  {:<8} {} {} — {}",
            format!("{:?}", f.severity)
                .to_lowercase()
                .replace("severity_", ""),
            f.code,
            f.target,
            f.message
        );
    }
    let has_errors = p
        .findings
        .iter()
        .any(|f| f.severity == Severity::SEVERITY_ERROR);
    if has_errors {
        println!("  → plan cannot be applied until the errors are fixed");
    } else if p.destructive {
        println!("  → apply with: maurice plan apply {} --confirm", p.id);
    } else {
        println!("  → apply with: marik plan apply {}", p.id);
    }
}

pub async fn workspace(cmd: WorkspaceCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = WorkspacesClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        WorkspaceCommand::List => {
            let resp = client
                .list(ListWorkspacesRequest::default())
                .await?
                .into_owned();
            if resp.workspaces.is_empty() {
                println!("no workspaces");
            }
            for w in &resp.workspaces {
                let envs: Vec<&str> = w
                    .environments
                    .iter()
                    .map(|e| env_label(e.as_known()))
                    .collect();
                println!(
                    "{:<36} {:<16} {:<18} {:<12} uid {:<6} ports {}-{}  subuid {}+{}  {}",
                    w.id,
                    w.name,
                    envs.join(","),
                    w.unix_user,
                    w.uid,
                    w.port_block_start,
                    w.port_block_start + w.port_block_size - 1,
                    w.subuid_start,
                    w.subuid_len,
                    w.home
                );
            }
        }
        WorkspaceCommand::Get { id } => {
            let w = client
                .get(GetWorkspaceRequest {
                    id: names.workspace(&id).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_json(&w)?;
        }
        WorkspaceCommand::Create {
            name,
            envs,
            block_size,
        } => {
            let environments = envs
                .iter()
                .map(|e| parse_env(e).map(Into::into))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let p = client
                .plan_create(PlanCreateWorkspaceRequest {
                    name,
                    environments,
                    port_block_size: block_size,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        WorkspaceCommand::Ports { id } => {
            let p = client
                .get_ports(GetPortsRequest {
                    workspace_id: names.workspace(&id).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!(
                "block {}-{} ({} ports), next free {}",
                p.block_start,
                p.block_start + p.block_size - 1,
                p.block_size,
                if p.next_free == 0 {
                    "none".to_string()
                } else {
                    p.next_free.to_string()
                }
            );
            for u in &p.used {
                println!(
                    "  {}:{:<6} {:<8} {}",
                    u.host_ip,
                    u.host_port,
                    env_label(u.environment.as_known()),
                    u.service
                );
            }
        }
        WorkspaceCommand::AddEnv { id, env } => {
            let p = client
                .plan_add_environment(PlanAddEnvironmentRequest {
                    workspace_id: names.workspace(&id).await?,
                    environment: parse_env(&env)?.into(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        WorkspaceCommand::Delete { id, purge } => {
            let p = client
                .plan_delete(PlanDeleteWorkspaceRequest {
                    id: names.workspace(&id).await?,
                    purge,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
    }
    Ok(())
}

pub async fn plan(cmd: PlanCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = PlansClient::new(Client::plaintext(), config(server, tier)?);
    match cmd {
        PlanCommand::Get { id } => {
            let p = client
                .get(GetPlanRequest {
                    id,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        PlanCommand::Apply { id, confirm } => {
            let p = client
                .get(GetPlanRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            if p.destructive {
                // ADR-007: marik refuses, maurice needs --confirm, the long name needs the extra guard.
                tier.require_at_least(Tier::Maurice)?;
                if tier == Tier::OdysseusStella {
                    tier.require_force_guard()?;
                } else if !confirm {
                    anyhow::bail!("plan {id} is destructive; re-run with --confirm");
                }
            }
            let mut stream = client
                .apply(ApplyPlanRequest {
                    plan_id: id,
                    confirmed: confirm || tier == Tier::OdysseusStella,
                    ..Default::default()
                })
                .await?;
            let mut failed = false;
            while let Some(msg) = stream.message().await? {
                let ev = msg.to_owned_message();
                let status = format!("{:?}", ev.status)
                    .to_lowercase()
                    .replace("status_", "");
                println!("[{}] {:<8} {}", ev.change_index, status, ev.detail);
                if ev.status == apply_event::Status::STATUS_FAILED {
                    failed = true;
                }
            }
            if failed {
                anyhow::bail!("apply failed");
            }
        }
        PlanCommand::Discard { id } => {
            client
                .discard(DiscardPlanRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await?;
            println!("plan {id} discarded");
        }
    }
    Ok(())
}

pub async fn service(cmd: ServiceCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = ServicesClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        ServiceCommand::List { workspace, env } => {
            let environment = match env {
                Some(e) => parse_env(&e)?.into(),
                None => Env::ENV_UNSPECIFIED.into(),
            };
            let resp = client
                .list(ListServicesRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    environment,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.services.is_empty() {
                println!("no services");
            }
            for s in &resp.services {
                let source = match &s.source {
                    Some(maurice_api::proto::maurice::v1::__buffa::oneof::service::Source::ImageRef(r)) => r.clone(),
                    Some(maurice_api::proto::maurice::v1::__buffa::oneof::service::Source::DockerfilePath(p)) => format!("build:{p}"),
                    None => "-".into(),
                };
                let ports: Vec<String> = s
                    .ports
                    .iter()
                    .map(|p| {
                        if p.published {
                            format!("{}→{}:{}", p.container_port, p.host_ip, p.host_port)
                        } else {
                            p.container_port.to_string()
                        }
                    })
                    .collect();
                println!(
                    "{:<36} {:<8} {:<14} {:<10} {:<40} ports {}",
                    s.id,
                    env_label(s.environment.as_known()),
                    s.name,
                    format!("{:?}", s.kind)
                        .to_lowercase()
                        .replace("service_kind_", ""),
                    source,
                    if ports.is_empty() {
                        "-".to_string()
                    } else {
                        ports.join(",")
                    }
                );
            }
        }
        ServiceCommand::Get { id } => {
            let s = client
                .get(GetServiceRequest {
                    id: names.service(&id).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_json(&s)?;
        }
        ServiceCommand::Unit { id } => {
            let u = client
                .get_unit(GetUnitRequest {
                    service_id: names.service(&id).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!(
                "# {}{}",
                u.path,
                if u.deployment_id.is_empty() {
                    String::new()
                } else {
                    format!("  (deployment {})", u.deployment_id)
                }
            );
            if u.content.is_empty() {
                println!("# (no unit on disk yet; apply an upsert plan)");
            } else {
                print!("{}", u.content);
            }
        }
        ServiceCommand::Stats { id, count } => {
            let mut stream = client
                .stats(StatsRequest {
                    service_id: names.service(&id).await?,
                    ..Default::default()
                })
                .await?;
            let mut n = 0;
            println!(
                "{:<10} {:>8} {:>10} {:>12} {:>12}",
                "time", "cpu", "memory", "net rx", "net tx"
            );
            while let Some(msg) = stream.message().await? {
                let s = msg.to_owned_message();
                let t = s.time.as_option().map(|t| t.seconds).unwrap_or(0);
                if s.memory_bytes == 0 && s.cpu_cores == 0.0 {
                    println!("{t:<10} (not running)");
                } else {
                    println!(
                        "{t:<10} {:>7.2}c {:>6} MiB {:>12} {:>12}",
                        s.cpu_cores,
                        s.memory_bytes / 1_048_576,
                        s.net_rx_bytes,
                        s.net_tx_bytes
                    );
                }
                n += 1;
                if count > 0 && n >= count {
                    break;
                }
            }
        }
        ServiceCommand::Logs {
            id,
            tail,
            follow,
            raw,
        } => {
            let mut stream = client
                .logs(LogsRequest {
                    service_id: names.service(&id).await?,
                    tail,
                    follow,
                    ..Default::default()
                })
                .await?;
            while let Some(msg) = stream.message().await? {
                let l = msg.to_owned_message();
                let (secs, nanos) = l
                    .time
                    .as_option()
                    .map(|t| (t.seconds, t.nanos))
                    .unwrap_or((0, 0));
                if raw {
                    println!("{secs} [{}] {}", l.priority, l.message);
                } else {
                    println!("{}", log_line(secs, nanos, &l.message, local_offset()));
                }
            }
        }
        ServiceCommand::Upsert {
            workspace,
            file,
            project,
            env,
            runtime,
            build,
        } => {
            let text = std::fs::read_to_string(&file)?;
            let mut svc: Service = serde_json::from_str(&text)?;
            runtime.apply(&mut svc)?;
            build.apply(&mut svc);
            let environment = match env {
                Some(e) => parse_env(&e)?.into(),
                None => Env::ENV_UNSPECIFIED.into(),
            };
            let workspace_id = names.workspace(&workspace).await?;
            let project = match project {
                Some(p) => names.project(&workspace_id, &p).await?,
                None => String::new(),
            };
            let p = client
                .plan_upsert(PlanUpsertServiceRequest {
                    workspace_id,
                    project,
                    service: svc.into(),
                    environment,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        ServiceCommand::Deploy {
            id,
            git_ref,
            rebuild,
        } => {
            let p = client
                .plan_deploy(PlanDeployRequest {
                    service_id: names.service(&id).await?,
                    version: git_ref.unwrap_or_default(),
                    force_rebuild: rebuild,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        ServiceCommand::Delete { id, purge_volumes } => {
            let p = client
                .plan_delete(PlanDeleteServiceRequest {
                    id: names.service(&id).await?,
                    purge_volumes,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        ServiceCommand::Restart { id } => {
            client
                .restart(RestartRequest {
                    service_id: names.service(&id).await?,
                    ..Default::default()
                })
                .await?;
            println!("restarted {id}");
        }
        ServiceCommand::Exec {
            id,
            timeout,
            stdin,
            command,
        } => {
            use std::io::{Read, Write};
            let mut input = Vec::new();
            if stdin {
                std::io::stdin().read_to_end(&mut input)?;
            }
            let r = client
                .exec(ExecRequest {
                    service_id: names.service(&id).await?,
                    command,
                    stdin: input,
                    timeout_secs: timeout,
                    ..Default::default()
                })
                .await?
                .into_owned();
            std::io::stdout().write_all(&r.stdout)?;
            std::io::stdout().flush()?;
            std::io::stderr().write_all(&r.stderr)?;
            if r.truncated {
                eprintln!("marik: output was cut at 1 MiB per stream");
            }
            if r.timed_out {
                eprintln!("marik: the command was stopped by the timeout");
            }
            if r.exit_code != 0 {
                std::process::exit(if (1..=255).contains(&r.exit_code) {
                    r.exit_code
                } else {
                    1
                });
            }
        }
        ServiceCommand::Stop { id } => {
            client
                .stop(StopRequest {
                    service_id: names.service(&id).await?,
                    ..Default::default()
                })
                .await?;
            println!("stopped {id}");
        }
    }
    Ok(())
}

pub async fn secret(cmd: SecretCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = SecretsClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        SecretCommand::List { workspace } => {
            let resp = client
                .list(ListSecretsRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.secrets.is_empty() {
                println!("no secrets");
            }
            for s in &resp.secrets {
                let scope = match s.environment.as_known() {
                    Some(Env::ENV_UNSPECIFIED) | None => "shared",
                    _ => env_label(s.environment.as_known()),
                };
                println!("{:<36} {:<8} {:<24} v{}", s.id, scope, s.name, s.version);
            }
        }
        SecretCommand::Set {
            workspace,
            name,
            env,
        } => {
            let environment = match env {
                Some(e) => parse_env(&e)?.into(),
                None => Env::ENV_UNSPECIFIED.into(),
            };
            let workspace_id = names.workspace(&workspace).await?;
            use std::io::Read;
            let mut value = Vec::new();
            std::io::stdin().read_to_end(&mut value)?;
            while value.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                value.pop();
            }
            let info = client
                .set(SetSecretRequest {
                    workspace_id,
                    name: name.clone(),
                    value,
                    environment,
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!("secret {name} stored as version {}", info.version);
        }
        SecretCommand::Delete {
            workspace,
            name,
            env,
        } => {
            // The value is gone for good: not something the everyday tier does.
            tier.require_at_least(Tier::Maurice)?;
            let environment = match env {
                Some(e) => parse_env(&e)?.into(),
                None => Env::ENV_UNSPECIFIED.into(),
            };
            let r = client
                .delete(DeleteSecretRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    name: name.clone(),
                    environment,
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!(
                "secret {name} deleted ({} versions); podman secret {} removed",
                r.versions_deleted, r.podman_secret
            );
        }
    }
    Ok(())
}

fn print_variable_change(what: &str, c: &VariableChange) {
    println!("{what}");
    if c.plans.is_empty() && c.rebuild.is_empty() {
        println!("  no service uses it; nothing to apply");
    }
    for p in &c.plans {
        print_plan(p);
    }
    for r in &c.rebuild {
        println!("  rebuild  {r}: its build args use the variable; deploy it to rebuild");
    }
}

pub async fn var(cmd: VarCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = VariablesClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    let scope = |env: Option<String>| -> anyhow::Result<Env> {
        Ok(match env {
            Some(e) => parse_env(&e)?,
            None => Env::ENV_UNSPECIFIED,
        })
    };
    match cmd {
        VarCommand::List { workspace } => {
            let resp = client
                .list(ListVariablesRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.variables.is_empty() {
                println!("no variables");
            }
            for v in &resp.variables {
                let scope = match v.environment.as_known() {
                    Some(Env::ENV_UNSPECIFIED) | None => "shared",
                    _ => env_label(v.environment.as_known()),
                };
                println!("{:<8} {:<28} {}", scope, v.name, v.value);
            }
        }
        VarCommand::Set {
            workspace,
            name,
            value,
            env,
        } => {
            let label = env.clone().unwrap_or_else(|| "shared".into());
            let c = client
                .set(SetVariableRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    environment: scope(env)?.into(),
                    name: name.clone(),
                    value,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_variable_change(&format!("variable {name} ({label}) stored"), &c);
        }
        VarCommand::Delete {
            workspace,
            name,
            env,
        } => {
            let label = env.clone().unwrap_or_else(|| "shared".into());
            let c = client
                .delete(DeleteVariableRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    environment: scope(env)?.into(),
                    name: name.clone(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_variable_change(&format!("variable {name} ({label}) deleted"), &c);
        }
    }
    Ok(())
}

pub async fn project(cmd: ProjectCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    let client = ProjectsClient::new(Client::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        ProjectCommand::List { workspace } => {
            let resp = client
                .list(ListProjectsRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.projects.is_empty() {
                println!("no projects");
            }
            for p in &resp.projects {
                println!(
                    "{:<36} {:<14} {} @ {}{}",
                    p.id,
                    p.name,
                    if p.git_repo.is_empty() {
                        "(no repository)"
                    } else {
                        &p.git_repo
                    },
                    p.git_ref,
                    if p.git_key_secret.is_empty() {
                        String::new()
                    } else {
                        format!("  key: {}", p.git_key_secret)
                    }
                );
            }
        }
        ProjectCommand::Set {
            workspace,
            name,
            repo,
            git_ref,
            key_secret,
        } => {
            let p = client
                .upsert(UpsertProjectRequest {
                    workspace_id: names.workspace(&workspace).await?,
                    name,
                    git_repo: repo.unwrap_or_default(),
                    git_ref,
                    git_key_secret: key_secret.unwrap_or_default(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!(
                "project {} → {} @ {}",
                p.name,
                if p.git_repo.is_empty() {
                    "(no repository)"
                } else {
                    &p.git_repo
                },
                p.git_ref
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_and_volume_flags() {
        let d = parse_dependency("db:healthy").unwrap();
        assert_eq!(d.service, "db");
        assert_eq!(
            d.condition.as_known(),
            Some(DependencyCondition::DEPENDENCY_CONDITION_HEALTHY)
        );
        assert_eq!(
            parse_dependency("cache").unwrap().condition.as_known(),
            Some(DependencyCondition::DEPENDENCY_CONDITION_STARTED)
        );
        assert!(parse_dependency("db:ready").is_err());
        let v = parse_volume("wal:/var/lib/postgresql/wal:ro").unwrap();
        assert_eq!(
            (v.name.as_str(), v.target.as_str(), v.read_only),
            ("wal", "/var/lib/postgresql/wal", true)
        );
        assert!(!parse_volume("data:/data").unwrap().read_only);
        for bad in ["/srv/data:/data", "./x:/x", "data", "data:rel", "data:/x:z"] {
            assert!(parse_volume(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn example_definitions_parse() {
        let job: Service =
            serde_json::from_str(include_str!("../../../examples/migrate-job.json")).unwrap();
        assert_eq!(job.kind.as_known(), Some(ServiceKind::SERVICE_KIND_JOB));
        assert_eq!(job.depends_on[0].service, "postgres");
        let api: Service =
            serde_json::from_str(include_str!("../../../examples/hardened-service.json")).unwrap();
        assert_eq!(api.depends_on.len(), 2);
        assert_eq!(api.volumes[0].target, "/srv/uploads");
        let h = api.hardening.as_option().unwrap();
        assert!(h.read_only && h.no_new_privileges && h.init);
        assert_eq!(h.cap_drop, ["all"]);
        assert_eq!(h.stop_grace_period, "30s");
    }

    #[test]
    fn command_words() {
        assert_eq!(
            split_words("dragonfly --logtostderr  --cache_mode=true").unwrap(),
            ["dragonfly", "--logtostderr", "--cache_mode=true"]
        );
        assert_eq!(
            split_words(r#"sh -c 'echo $HOME && exit 1' "a \"b\"" c\ d """#).unwrap(),
            ["sh", "-c", "echo $HOME && exit 1", "a \"b\"", "c d", ""]
        );
        assert!(split_words("").unwrap().is_empty());
        assert!(split_words("'open").is_err());
        assert!(split_words("\"open").is_err());
    }

    #[test]
    fn exec_takes_the_command_after_the_separator() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(subcommand)]
            c: ServiceCommand,
        }
        let t = T::try_parse_from([
            "t",
            "exec",
            "web",
            "--timeout",
            "30",
            "--",
            "pnpm",
            "admin:create",
            "--email",
            "a@b",
        ])
        .unwrap();
        match t.c {
            ServiceCommand::Exec {
                id,
                timeout,
                stdin,
                command,
            } => {
                assert_eq!(id, "web");
                assert_eq!(timeout, 30);
                assert!(!stdin);
                assert_eq!(command, ["pnpm", "admin:create", "--email", "a@b"]);
            }
            _ => panic!("not exec"),
        }
        assert!(T::try_parse_from(["t", "exec", "web"]).is_err());
    }

    #[test]
    fn log_lines_are_readable() {
        let utc = time::UtcOffset::UTC;
        assert_eq!(
            log_line(1_792_745_707, 123_456_789, "ready\n", utc),
            "2026-10-23 08:55:07.123  ready"
        );
        let plus3 = time::UtcOffset::from_hms(3, 0, 0).unwrap();
        assert_eq!(
            log_line(1_792_745_707, 0, "a\r\n", plus3),
            "2026-10-23 11:55:07.000  a"
        );
    }

    #[test]
    fn deploy_and_build_flags() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(subcommand)]
            c: ServiceCommand,
        }
        match T::try_parse_from(["t", "deploy", "api", "--rebuild", "--ref", "v1.2"])
            .unwrap()
            .c
        {
            ServiceCommand::Deploy {
                id,
                git_ref,
                rebuild,
            } => {
                assert_eq!(id, "api");
                assert_eq!(git_ref.as_deref(), Some("v1.2"));
                assert!(rebuild);
            }
            _ => panic!("not deploy"),
        }
        match T::try_parse_from([
            "t",
            "upsert",
            "shop",
            "-f",
            "api.json",
            "--input",
            "services/api/**",
            "--input",
            "package.json",
            "--build-target",
            "runtime",
        ])
        .unwrap()
        .c
        {
            ServiceCommand::Upsert { build, .. } => {
                let mut svc = Service {
                    build_inputs: vec!["from-file/**".into()],
                    ..Default::default()
                };
                build.apply(&mut svc);
                assert_eq!(svc.build_inputs, ["services/api/**", "package.json"]);
                assert_eq!(svc.build_target, "runtime");
            }
            _ => panic!("not upsert"),
        }
    }

    #[test]
    fn runtime_flags_override_the_file() {
        let mut svc = Service {
            health_cmd: "from-file".into(),
            ulimits: vec!["nofile=1024".into()],
            ..Default::default()
        };
        RuntimeFlags {
            health_interval: Some("5s".into()),
            health_retries: Some(5),
            command: Some("node dist/main.js --port 3000".into()),
            ulimits: vec!["memlock=-1:-1".into()],
            ..Default::default()
        }
        .apply(&mut svc)
        .unwrap();
        assert_eq!(svc.health_cmd, "from-file");
        assert_eq!(svc.health_interval, "5s");
        assert_eq!(svc.health_retries, 5);
        assert_eq!(svc.command, ["node", "dist/main.js", "--port", "3000"]);
        assert_eq!(svc.ulimits, ["memlock=-1:-1"]);
    }
}
