//! One binary, three names. The name it is invoked by selects the safety tier
//! (ADR-007): `marik` for reversible actions, `maurice` for everything with
//! confirmation on destructive actions, `maurice-odysseus-stella` for forced,
//! scripted recovery behind an extra guard.

mod backup_cmd;
mod ctl;
mod host;
mod resolve;
mod tier;

use clap::{Parser, Subcommand};
use std::sync::Arc;
use tier::Tier;

#[derive(Parser)]
#[command(
    name = "maurice",
    version,
    about = "Maurice PaaS: deploy on rootless Podman"
)]
struct Cli {
    /// Panel address for client commands.
    #[arg(
        long,
        global = true,
        env = "MAURICE_SERVER",
        default_value = "http://127.0.0.1:7700"
    )]
    server: String,
    /// Accepted by the forced tier only; see ADR-007.
    #[arg(long = "yes-i-mean-it", global = true, hide = true)]
    _yes_i_mean_it: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the panel: API, UI and agent in one process.
    Serve {
        /// Address to listen on. Keep it on loopback until an edge proxy is in front.
        #[arg(long, env = "MAURICE_LISTEN", default_value = "127.0.0.1:7700")]
        listen: String,
        /// PostgreSQL connection string. Defaults to DATABASE_URL from the environment or /etc/maurice/maurice.env.
        #[arg(long, env = "DATABASE_URL")]
        database_url: Option<String>,
        /// Record host operations instead of performing them (no root needed).
        #[arg(long)]
        dry_run: bool,
        /// Host ports workspace blocks are carved from, e.g. 20000-39999. Defaults to
        /// MAURICE_PORT_RANGE from the environment or /etc/maurice/maurice.env.
        #[arg(long, env = "MAURICE_PORT_RANGE")]
        port_range: Option<String>,
        /// Previous images of a built service kept for rollback after a deploy, besides
        /// the current one (default 2). Defaults to MAURICE_IMAGE_KEEP from the
        /// environment or /etc/maurice/maurice.env.
        #[arg(long, env = "MAURICE_IMAGE_KEEP")]
        image_keep: Option<u32>,
    },
    /// Sign in to the panel and store a token for the other commands.
    Login {
        #[arg(long, short = 'u')]
        user: Option<String>,
    },
    /// Forget the stored token.
    Logout,
    /// Show who the stored token belongs to.
    Whoami,
    /// Workspaces (through the panel).
    Workspace {
        #[command(subcommand)]
        command: ctl::WorkspaceCommand,
    },
    /// Plans (through the panel).
    Plan {
        #[command(subcommand)]
        command: ctl::PlanCommand,
    },
    /// Services (through the panel).
    Service {
        #[command(subcommand)]
        command: ctl::ServiceCommand,
    },
    /// Secrets (through the panel).
    Secret {
        #[command(subcommand)]
        command: ctl::SecretCommand,
    },
    /// Variables: plain values templates use as ${NAME} (through the panel).
    Var {
        #[command(subcommand)]
        command: ctl::VarCommand,
    },
    /// Projects: repositories and deploy keys (through the panel).
    Project {
        #[command(subcommand)]
        command: ctl::ProjectCommand,
    },
    /// Routes and domains on the edges (through the panel).
    Route {
        #[command(subcommand)]
        command: ctl::RouteCommand,
    },
    /// Backups of stateful services to S3-compatible storage (through the panel).
    Backup {
        #[command(subcommand)]
        command: backup_cmd::BackupCommand,
    },
    /// Render the Quadlet units a workspace definition would produce, without touching the host.
    Render {
        /// Path to a workspace definition (JSON).
        file: std::path::PathBuf,
    },
    /// Print the safety tier this invocation runs with.
    Tier,
    /// Operate on this host as root: users, units, systemd. The agent's surface as commands.
    Host {
        #[command(subcommand)]
        command: host::HostCommand,
    },
}

fn main() -> anyhow::Result<()> {
    // The local UTC offset can only be read soundly while the process has one thread,
    // so take it before the runtime starts; the CLI prints log times with it.
    ctl::init_local_offset();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive("info".parse()?),
        )
        .init();

    let tier = Tier::from_argv0();
    let cli = Cli::parse();

    match cli.command {
        Command::Tier => {
            println!("{tier}");
        }
        Command::Render { file } => {
            let text = std::fs::read_to_string(&file)?;
            let ws: maurice_core::Workspace = serde_json::from_str(&text)?;
            let findings = maurice_core::validate_workspace(&ws);
            for f in &findings {
                eprintln!("{:?} {} {} — {}", f.severity, f.code, f.target, f.message);
            }
            if maurice_core::validate::has_errors(&findings) {
                anyhow::bail!("validation failed");
            }
            for environment in &ws.environments {
                let env = environment.env;
                let net = maurice_quadlet::render_network(&ws, env);
                println!("# ==> {}\n{}", net.file_name, net.content);
                for svc in environment.services() {
                    for v in maurice_quadlet::render_volumes(env, svc) {
                        println!("# ==> {}\n{}", v.file_name, v.content);
                    }
                    let image = match &svc.source {
                        maurice_core::Source::Image { reference } => reference.clone(),
                        maurice_core::Source::Build { .. } => {
                            format!("localhost/{}/{env}/{}:pending", ws.name, svc.name)
                        }
                    };
                    let unit = maurice_quadlet::render_container(&maurice_quadlet::RenderInput {
                        workspace: &ws,
                        env,
                        service: svc,
                        image: &image,
                        version: &maurice_quadlet::image_version(&image),
                        resolve_ref: &|r| {
                            maurice_core::refs::resolve_for_unit(&ws, env, r).or_else(|| {
                                Some(maurice_core::refs::RefValue::Plain(format!("<{r}>")))
                            })
                        },
                        enabled: true,
                    })?;
                    println!("# ==> {}\n{}", unit.file_name, unit.content);
                }
            }
        }
        Command::Host { command } => {
            host::run(command, tier).await?;
        }
        Command::Login { user } => {
            ctl::auth(ctl::AuthCommand::Login { user }, &cli.server, tier).await?
        }
        Command::Logout => ctl::auth(ctl::AuthCommand::Logout, &cli.server, tier).await?,
        Command::Whoami => ctl::auth(ctl::AuthCommand::Whoami, &cli.server, tier).await?,
        Command::Workspace { command } => ctl::workspace(command, &cli.server, tier).await?,
        Command::Plan { command } => ctl::plan(command, &cli.server, tier).await?,
        Command::Service { command } => ctl::service(command, &cli.server, tier).await?,
        Command::Secret { command } => ctl::secret(command, &cli.server, tier).await?,
        Command::Var { command } => ctl::var(command, &cli.server, tier).await?,
        Command::Project { command } => ctl::project(command, &cli.server, tier).await?,
        Command::Route { command } => ctl::route(command, &cli.server, tier).await?,
        Command::Backup { command } => backup_cmd::run(command, &cli.server, tier).await?,
        Command::Serve {
            listen,
            database_url,
            dry_run,
            port_range,
            image_keep,
        } => {
            tier.require_at_least(Tier::Maurice)?;
            let database_url = match database_url {
                Some(u) => u,
                None => read_env_file_var("/etc/maurice/maurice.env", "DATABASE_URL").ok_or_else(
                    || {
                        anyhow::anyhow!(
                            "no DATABASE_URL; pass --database-url or run `maurice host prepare`"
                        )
                    },
                )?,
            };
            let master_key_hex = std::env::var("MAURICE_MASTER_KEY")
                .ok()
                .or_else(|| read_env_file_var("/etc/maurice/maurice.env", "MAURICE_MASTER_KEY"))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no MAURICE_MASTER_KEY; run `maurice host prepare` or set the variable"
                    )
                })?;
            let master_key = maurice_api::crypto::MasterKey::from_hex(&master_key_hex)?;
            let pool = maurice_db::connect(&database_url).await?;
            let agent: Arc<dyn maurice_agent::Agent> = if dry_run {
                tracing::warn!("dry-run agent: host operations are recorded, not performed");
                Arc::new(maurice_agent::DryRunAgent::new())
            } else {
                maurice_agent::HostAgent::check_privileges()?;
                Arc::new(maurice_agent::HostAgent::new())
            };
            let mut state =
                maurice_api::services::State::new(agent, maurice_db::Store::new(pool), master_key);
            if let Some(range) = port_range
                .or_else(|| read_env_file_var("/etc/maurice/maurice.env", "MAURICE_PORT_RANGE"))
            {
                state.port_range = maurice_api::services::parse_port_range(&range)?;
            }
            if let Some(keep) = match image_keep {
                Some(k) => Some(k),
                None => read_env_file_var("/etc/maurice/maurice.env", "MAURICE_IMAGE_KEEP")
                    .map(|v| v.trim().parse::<u32>())
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("MAURICE_IMAGE_KEEP: {e}"))?,
            } {
                state.image_keep = keep;
            }
            state.internal_addr = std::env::var("MAURICE_INTERNAL_ADDR")
                .ok()
                .or_else(|| read_env_file_var("/etc/maurice/maurice.env", "MAURICE_INTERNAL_ADDR"))
                .map(|a| a.parse())
                .transpose()?;
            if let Ok(bin) = std::env::var("MAURICE_BIN")
                && !bin.is_empty()
            {
                state.maurice_bin = bin;
            }
            state.acme_email = std::env::var("MAURICE_ACME_EMAIL")
                .ok()
                .or_else(|| read_env_file_var("/etc/maurice/maurice.env", "MAURICE_ACME_EMAIL"))
                .filter(|e| !e.is_empty());
            tracing::info!(
                range = format!("{}-{}", state.port_range.0, state.port_range.1),
                "workspace port blocks"
            );
            match state.store.fail_interrupted_backups().await {
                Ok(0) => {}
                Ok(n) => tracing::warn!(n, "backups interrupted by the last stop marked failed"),
                Err(e) => tracing::warn!(error = %e, "checking for interrupted backups"),
            }
            let state = Arc::new(state);
            if !dry_run {
                let s = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = maurice_api::backups::trigger::serve(
                        s,
                        maurice_api::backups::trigger::TRIGGER_SOCKET,
                    )
                    .await
                    {
                        tracing::error!(error = %e, "backup trigger socket; scheduled backups will fail");
                    }
                });
            }
            let app = maurice_api::app(state);
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!(%listen, %tier, "maurice serving");
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}

/// Read `KEY=value` from a simple env file; quotes around the value are stripped.
pub(crate) fn read_env_file_var(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| {
        let l = l.trim();
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
    })
}
