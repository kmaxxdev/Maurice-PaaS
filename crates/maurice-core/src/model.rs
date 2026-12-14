use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// An environment inside a workspace. Each has its own network, services and
/// secrets. Prod and staging never accept `apply` from non-human tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Env {
    Dev,
    Staging,
    Prod,
}

impl Env {
    pub const ALL: [Env; 3] = [Env::Dev, Env::Staging, Env::Prod];

    pub fn as_str(self) -> &'static str {
        match self {
            Env::Dev => "dev",
            Env::Staging => "staging",
            Env::Prod => "prod",
        }
    }

    pub fn parse(s: &str) -> Option<Env> {
        match s {
            "dev" => Some(Env::Dev),
            "staging" => Some(Env::Staging),
            "prod" => Some(Env::Prod),
            _ => None,
        }
    }

    /// Environments where changes must come from a human (ADR-011, ADR-012).
    pub fn human_only(self) -> bool {
        matches!(self, Env::Staging | Env::Prod)
    }
}

impl std::fmt::Display for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deploy strategy follows from the kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    /// Rolled blue-green: a new container starts, traffic switches, the old one drains.
    Stateless,
    /// Restarted in place and backed up; never two instances at once.
    Stateful,
    /// Runs to completion as a deploy step (a migration, a seed); never restarted and
    /// not started at boot. Exit 0 = done, anything else fails the deploy.
    Job,
}

/// Contiguous range of host ports a workspace may bind (ADR-012). Every host
/// binding of the workspace lives inside it, so workspaces cannot collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortBlock {
    pub start: u16,
    pub size: u16,
}

impl PortBlock {
    /// Block sizes a workspace may be created with.
    pub const SIZES: [u16; 3] = [100, 500, 1000];
    pub const DEFAULT_SIZE: u16 = 500;

    /// Last port of the block, inclusive.
    pub fn end(&self) -> u16 {
        self.start + self.size - 1
    }

    pub fn contains(&self, port: u16) -> bool {
        port >= self.start && port <= self.end()
    }

    /// The workspace edge's own listener: the last port of the block, never handed
    /// to a service.
    pub fn edge_port(&self) -> u16 {
        self.end()
    }

    /// Ports services may bind: the block without the edge's reserved port.
    pub fn usable(&self) -> std::ops::RangeInclusive<u16> {
        self.start..=self.end() - 1
    }
}

impl std::fmt::Display for PortBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.start, self.end())
    }
}

/// A workspace is a system user with its own rootless Podman and home. It owns
/// one or more environments, each with a network of its own, and a block of
/// host ports (ADR-012).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    pub unix_user: String,
    pub uid: u32,
    pub subuid_start: u32,
    pub subuid_len: u32,
    pub home: String,
    pub cpu_slice: Option<String>,
    pub port_block: PortBlock,
    pub environments: Vec<Environment>,
}

impl Workspace {
    pub fn environment(&self, env: Env) -> Option<&Environment> {
        self.environments.iter().find(|e| e.env == env)
    }

    /// Every service in every environment, with the environment it belongs to.
    pub fn services(&self) -> impl Iterator<Item = (Env, &Service)> {
        self.environments
            .iter()
            .flat_map(|e| e.services().map(move |s| (e.env, s)))
    }

    /// Name of an environment's Podman network (and its Quadlet unit stem).
    pub fn network_name(&self, env: Env) -> String {
        format!("{}-{env}", self.name)
    }
}

/// One environment of a workspace: a network and the services in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Environment {
    pub env: Env,
    pub projects: Vec<Project>,
    /// Variables and secret names `${NAME}` in templates resolves against.
    #[serde(default)]
    pub bindings: Bindings,
}

/// Names a template (`${NAME}`, see [`crate::template`]) can use inside one
/// environment. Merged by the panel: an environment's own entry overrides the
/// workspace-wide one of the same name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Bindings {
    /// Plain variables: name → value. A value is itself a template, so it may hold a
    /// reference (`{{postgres.host}}`) or another variable.
    #[serde(default)]
    pub variables: std::collections::BTreeMap<String, String>,
    /// Secrets: name → Podman secret name. Only the name is known here.
    #[serde(default)]
    pub secrets: std::collections::BTreeMap<String, String>,
}

impl Environment {
    pub fn services(&self) -> impl Iterator<Item = &Service> {
        self.projects.iter().flat_map(|p| p.services.iter())
    }
}

/// Groups the services of one repository. A project is shared by the
/// environments of a workspace; here it carries the services of one environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub git_repo: Option<String>,
    pub services: Vec<Service>,
}

/// Where the image comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Pull by reference; digests are preferred once a deployment exists.
    Image { reference: String },
    /// Build from a Dockerfile in the project repository; tagged by input hash
    /// (see [`crate::build_input`]).
    Build {
        dockerfile: String,
        context: String,
        /// `--build-arg` values, e.g. public URLs a front-end inlines at build time.
        /// `${SOURCE_COMMIT}` and `${MAURICE_GIT_SHA}` are substituted at build time.
        #[serde(default)]
        args: std::collections::BTreeMap<String, String>,
        /// Paths (globs) from the repository root whose contents the image depends on;
        /// empty = the whole build context.
        #[serde(default)]
        inputs: Vec<String>,
        /// Stage to build (`podman build --target`); `None` = the last stage.
        #[serde(default)]
        target: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    /// Stable network alias inside the environment. Unique per environment.
    pub name: String,
    pub kind: ServiceKind,
    pub source: Source,
    pub ports: Vec<Port>,
    pub env: Vec<EnvVar>,
    pub volumes: Vec<Volume>,
    pub resources: Resources,
    /// Run under a dedicated `ws-<project>-<service>` user instead of the workspace user.
    pub isolated: bool,
    /// Health check command run inside the container; enables `Notify=healthy`.
    /// [`HEALTH_CMD_NONE`] disables the image's own check.
    pub health_cmd: Option<String>,
    /// Timing of the health check; only used together with `health_cmd`.
    #[serde(default)]
    pub health: HealthTiming,
    /// Arguments that replace the image's command (`Exec=`); empty keeps the image's.
    #[serde(default)]
    pub command: Vec<String>,
    /// Resource limits inside the container, `name=soft[:hard]` (`Ulimit=`), e.g. `memlock=-1:-1`.
    #[serde(default)]
    pub ulimits: Vec<String>,
    /// HTTP routes on the workspace edge ("expose" in the panel, ADR-009).
    #[serde(default)]
    pub routes: Vec<Route>,
    /// Services of the same environment this one starts after (see [`crate::deps`]).
    #[serde(default)]
    pub depends_on: Vec<Dependency>,
    /// Root filesystem, capabilities, init and stop settings (see [`Hardening`]).
    #[serde(default)]
    pub hardening: Hardening,
}

/// `depends_on` entry: another service of the environment and when it counts as ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub service: String,
    pub condition: DependencyCondition,
}

/// Compose's `service_started`, `service_healthy` and `service_completed_successfully`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyCondition {
    /// The dependency's unit is active.
    Started,
    /// The dependency passes its health check (it must have one).
    Healthy,
    /// The dependency is a job whose last run of its current definition exited 0.
    Completed,
}

impl DependencyCondition {
    pub fn as_str(self) -> &'static str {
        match self {
            DependencyCondition::Started => "started",
            DependencyCondition::Healthy => "healthy",
            DependencyCondition::Completed => "completed",
        }
    }
    pub fn parse(s: &str) -> Option<DependencyCondition> {
        match s {
            "started" => Some(DependencyCondition::Started),
            "healthy" => Some(DependencyCondition::Healthy),
            "completed" => Some(DependencyCondition::Completed),
            _ => None,
        }
    }
}

/// Runtime restrictions of a container. Each field maps to one Quadlet key; the
/// defaults render nothing, so a service without hardening keeps its unit unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hardening {
    /// Read-only root filesystem (`ReadOnly=true`); Podman still mounts tmpfs on
    /// /dev, /dev/shm, /run, /tmp and /var/tmp (`ReadOnlyTmpfs=` defaults to true).
    pub read_only: bool,
    /// `CONTAINER-DIR[:OPTIONS]` (`Tmpfs=`), e.g. `/tmp` or `/cache:size=64m,mode=1777`.
    pub tmpfs: Vec<String>,
    /// Capabilities to drop (`DropCapability=`); `all` drops every capability.
    pub cap_drop: Vec<String>,
    /// Capabilities to add back (`AddCapability=`), e.g. `NET_BIND_SERVICE`.
    pub cap_add: Vec<String>,
    /// `NoNewPrivileges=true` (compose `security_opt: [no-new-privileges:true]`).
    pub no_new_privileges: bool,
    /// Size of /dev/shm, `number[unit]` (`ShmSize=`), e.g. `256m`.
    pub shm_size: Option<String>,
    /// A minimal init as PID 1 that forwards signals and reaps zombies (`RunInit=true`).
    pub init: bool,
    /// Time between the stop signal and SIGKILL, a duration like `30s` (`StopTimeout=`).
    pub stop_grace_period: Option<String>,
    /// `user[:group]`, names or numeric ids, inside the container (`User=`, `Group=`).
    pub user: Option<String>,
}

impl Hardening {
    pub fn is_empty(&self) -> bool {
        self == &Hardening::default()
    }
}

/// `health_cmd` value that turns the image's built-in health check off.
pub const HEALTH_CMD_NONE: &str = "none";

/// Health check timing as Podman durations (`30s`, `1m30s`); `None` = Maurice's default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HealthTiming {
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<u32>,
    pub start_period: Option<String>,
}

impl HealthTiming {
    /// Defaults rendered when nothing is set; they predate the settable timing.
    pub const DEFAULT_INTERVAL: &'static str = "10s";
    pub const DEFAULT_START_PERIOD: &'static str = "15s";
    /// Podman's own defaults for the values Maurice does not render unless set.
    pub const PODMAN_TIMEOUT_SECS: u64 = 30;
    pub const PODMAN_RETRIES: u32 = 3;

    pub fn is_empty(&self) -> bool {
        self == &HealthTiming::default()
    }

    /// Upper bound, in seconds, for a fresh container to become healthy or be declared
    /// unhealthy: the start period plus `retries` failed checks of `interval + timeout`.
    pub fn worst_case_secs(&self) -> u64 {
        let d = |v: &Option<String>, def: u64| {
            v.as_deref()
                .and_then(crate::validate::parse_duration_secs)
                .map(|s| s.ceil() as u64)
                .unwrap_or(def)
        };
        let interval = d(&self.interval, 10);
        let timeout = d(&self.timeout, Self::PODMAN_TIMEOUT_SECS);
        let start = d(&self.start_period, 15);
        let retries = self.retries.unwrap_or(Self::PODMAN_RETRIES) as u64;
        start + (retries + 1) * (interval + timeout)
    }
}

/// Who may reach a route: the internet through the host edge, or other
/// workspaces on the internal host address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Internal,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Internal => "internal",
        }
    }
    pub fn parse(s: &str) -> Option<Visibility> {
        match s {
            "public" => Some(Visibility::Public),
            "internal" => Some(Visibility::Internal),
            _ => None,
        }
    }
}

/// A route on the workspace edge: a block port that proxies to a container port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub container_port: u16,
    /// Host port inside the workspace block the edge listens on.
    pub block_port: u16,
    pub visibility: Visibility,
    /// Domains the host edge attaches to this route (public routes only).
    #[serde(default)]
    pub domains: Vec<Domain>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub name: String,
    /// Public address to listen on; `None` = every address.
    pub public_ip: Option<IpAddr>,
    pub tls: TlsMode,
}

/// How the host edge serves a domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    /// Certificates from a public CA (HTTP-01); plain HTTP redirects.
    Auto,
    /// Caddy's internal CA; for test hosts without public DNS.
    Internal,
    /// Plain HTTP only.
    Off,
}

impl TlsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TlsMode::Auto => "auto",
            TlsMode::Internal => "internal",
            TlsMode::Off => "off",
        }
    }
    pub fn parse(s: &str) -> Option<TlsMode> {
        match s {
            "auto" => Some(TlsMode::Auto),
            "internal" => Some(TlsMode::Internal),
            "off" => Some(TlsMode::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub container_port: u16,
    /// Nothing is reachable from outside the environment network unless published.
    pub published: Option<Published>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    /// Host address to bind. Defaults to loopback so only the edge proxy sees it.
    pub host_ip: IpAddr,
    pub host_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    pub key: String,
    pub value: EnvValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvValue {
    Literal(String),
    /// `{{service.field}}`, resolved by the panel at generation time.
    Ref(String),
    /// Name of a podman secret; the value never appears in a unit file.
    Secret(String),
    /// Literal text mixed with `${NAME}` variables and `{{service.field}}` references,
    /// e.g. `https://${API_HOST}/v1` (see [`crate::template`]). Resolved by the panel;
    /// a value that touches a secret or a credential reaches the container as a Podman
    /// secret of its own, like a credential-bearing reference.
    Template(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    /// Named volume: Podman volume and unit `<env>-<service>-<name>(.volume)`. A value
    /// starting with `/` would be a host path; the API never produces one and the
    /// validator refuses it.
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Resources {
    /// Fractional cores; `None` = unlimited.
    pub cpu: Option<f32>,
    /// Bytes; `None` = unlimited.
    pub memory: Option<u64>,
}
