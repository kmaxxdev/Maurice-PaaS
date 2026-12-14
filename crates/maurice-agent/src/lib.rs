//! The agent is the only part of Maurice that touches the host. Its surface is
//! this trait and nothing else: no "run a command" on the host, no shell. Every
//! method is one of the operations listed in ADR-002, and every call is logged.
//! The one free-form command, [`Agent::exec_in_service`], runs inside a service's
//! container as its unprivileged workspace user, never on the host.
//!
//! [`DryRunAgent`] records what it would do; [`HostAgent`] does it, as root,
//! through fixed system tools.

pub mod git;
pub mod host;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub use git::TreeEntry;
pub use host::HostAgent;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("user {0} already exists")]
    UserExists(String),
    #[error("user {0} does not exist")]
    NoSuchUser(String),
    #[error("unit {0} not found")]
    NoSuchUnit(String),
    #[error("operation refused: {0}")]
    Refused(String),
    #[error("host error: {0}")]
    Host(String),
}

pub type Result<T> = std::result::Result<T, AgentError>;

/// Identifies the workspace user an operation runs as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRef {
    pub name: String,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewUser {
    pub name: String,
    pub home: String,
    pub subuid_start: u32,
    pub subuid_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitStatus {
    pub unit: String,
    /// systemd ActiveState: active, inactive, failed, activating, deactivating
    pub active_state: String,
    /// systemd SubState: running, dead, exited, ...
    pub sub_state: String,
    pub since_unix: Option<u64>,
    /// systemd NRestarts: automatic restarts since the unit was last started by hand.
    #[serde(default)]
    pub n_restarts: Option<u32>,
}

/// The whole privileged surface of Maurice.
#[async_trait]
pub trait Agent: Send + Sync {
    // --- user lifecycle (root) ---
    async fn create_user(&self, user: &NewUser) -> Result<UserRef>;
    async fn delete_user(&self, user: &UserRef, purge_home: bool) -> Result<()>;

    // --- unit files, inside the user's quadlet directory ---
    async fn write_unit(&self, user: &UserRef, file_name: &str, content: &str) -> Result<()>;
    async fn remove_unit(&self, user: &UserRef, file_name: &str) -> Result<()>;
    async fn read_unit(&self, user: &UserRef, file_name: &str) -> Result<Option<String>>;

    // --- systemd --user of that user ---
    async fn daemon_reload(&self, user: &UserRef) -> Result<()>;
    async fn start_unit(&self, user: &UserRef, unit: &str) -> Result<()>;
    async fn stop_unit(&self, user: &UserRef, unit: &str) -> Result<()>;
    async fn restart_unit(&self, user: &UserRef, unit: &str) -> Result<()>;
    async fn unit_status(&self, user: &UserRef, unit: &str) -> Result<UnitStatus>;
    /// Clear a unit's failed state and its start rate limit (`systemctl reset-failed`).
    async fn reset_failed(&self, user: &UserRef, unit: &str) -> Result<()>;

    // --- podman secrets of that user; the value is passed on stdin, never on argv ---
    async fn set_secret(&self, user: &UserRef, name: &str, value: &[u8]) -> Result<()>;
    /// Remove a podman secret; a secret that does not exist is not an error.
    async fn remove_secret(&self, _user: &UserRef, _name: &str) -> Result<()> {
        Ok(())
    }
    /// Names of the user's podman secrets.
    async fn list_secrets(&self, _user: &UserRef) -> Result<Vec<String>> {
        Ok(vec![])
    }

    // --- podman volumes of that user ---
    /// Remove a named volume and its data; a volume that does not exist is not an
    /// error, one that a container still uses is.
    async fn remove_volume(&self, _user: &UserRef, _name: &str) -> Result<()> {
        Ok(())
    }

    // --- journal of one unit of that user, newest last ---
    /// `since_unix` drops lines older than that moment; system uids get reused, so a new
    /// workspace must not see the journal of a previous owner of its uid.
    /// `after_cursor` continues from a previous line's cursor (for follow mode).
    async fn read_journal(
        &self,
        user: &UserRef,
        unit: &str,
        tail: u32,
        since_unix: Option<u64>,
        after_cursor: Option<&str>,
    ) -> Result<Vec<JournalLine>>;

    // --- resource usage of the running container of a unit (`maurice.unit` label) ---
    async fn container_stats(
        &self,
        user: &UserRef,
        unit_stem: &str,
    ) -> Result<Option<ContainerStats>>;
    /// Health of that container: `healthy`, `unhealthy` or `starting`; `None` when it
    /// has no health check or nothing runs.
    async fn container_health(&self, user: &UserRef, unit_stem: &str) -> Result<Option<String>>;

    // --- export the project mirror at a commit and build an image, as the workspace user ---
    async fn build_image(&self, user: &UserRef, spec: &BuildSpec) -> Result<BuildResult>;

    // --- the project git mirror in the workspace home (see [`git`]), as the workspace user.
    // Default: unsupported, for agents that never plan builds. ---
    /// Create the mirror on first use and fetch every branch and tag.
    async fn git_fetch(&self, _user: &UserRef, _repo: &GitRepo) -> Result<()> {
        Err(unsupported("git_fetch"))
    }
    /// Full commit id of a branch, tag or commit in the mirror.
    async fn git_resolve(&self, _user: &UserRef, _repo: &GitRepo, _rev: &str) -> Result<String> {
        Err(unsupported("git_resolve"))
    }
    /// Every file of a commit with its object id; reads no blob.
    async fn git_ls_tree(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _sha: &str,
    ) -> Result<Vec<TreeEntry>> {
        Err(unsupported("git_ls_tree"))
    }
    /// Files that differ between two commits, limited to `:(glob)`/`:(literal)` pathspecs.
    async fn git_diff_names(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _from: &str,
        _to: &str,
        _pathspecs: &[String],
    ) -> Result<Vec<String>> {
        Err(unsupported("git_diff_names"))
    }
    /// Newest commit at or before `sha` that touched the pathspecs.
    async fn git_last_commit(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _sha: &str,
        _pathspecs: &[String],
    ) -> Result<Option<String>> {
        Err(unsupported("git_last_commit"))
    }
    /// One file's contents at a commit.
    async fn git_show(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _sha: &str,
        _path: &str,
    ) -> Result<Vec<u8>> {
        Err(unsupported("git_show"))
    }
    /// Whether the user's image store has this reference (`podman image exists`).
    async fn image_exists(&self, _user: &UserRef, _image_ref: &str) -> Result<bool> {
        Err(unsupported("image_exists"))
    }
    /// Tagged references of a `localhost/…` repository in the user's image store.
    async fn list_images(&self, _user: &UserRef, _repository: &str) -> Result<Vec<String>> {
        Ok(vec![])
    }
    /// Untag a `localhost/…` image, removing it when no other tag holds it. An image a
    /// container uses is refused by podman and stays.
    async fn remove_image(&self, _user: &UserRef, _image_ref: &str) -> Result<()> {
        Ok(())
    }
    /// `podman image prune`: dangling images only. Build cache layers that a kept
    /// image still needs are not pruned. Returns how many images went.
    async fn prune_images(&self, _user: &UserRef) -> Result<usize> {
        Ok(0)
    }

    // --- files in the workspace home outside the quadlet dir (edge config), relative paths ---
    async fn write_user_file(&self, user: &UserRef, rel_path: &str, content: &str) -> Result<()>;
    async fn read_user_file(&self, user: &UserRef, rel_path: &str) -> Result<Option<String>>;

    // --- run a command inside a running container of the workspace user ---
    async fn podman_exec(&self, user: &UserRef, container: &str, args: &[&str]) -> Result<String>;
    /// Run an operator's one-off command in the running container of a service (found by
    /// its `maurice.unit` label), as the workspace user, non-interactively. A non-zero exit
    /// is a result, not an error; the call is bounded by `timeout` and each output stream
    /// by [`EXEC_OUTPUT_LIMIT`].
    async fn exec_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        stdin: &[u8],
        timeout: std::time::Duration,
    ) -> Result<ExecOutput>;

    // --- streams for backups (ADR-013), all as the workspace user ---
    /// Start a command in the running container of a service (or of a scratch
    /// container, by the same `maurice.unit` label) with piped stdin and stdout, for
    /// `pg_dump`, `pg_restore` and a `psql` session that holds a snapshot. Like
    /// [`Agent::exec_in_service`], but streaming; systemd stops it after `max`.
    async fn spawn_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        max: std::time::Duration,
    ) -> Result<StreamingProcess>;
    /// Run a one-shot helper container (only images in [`HELPER_IMAGES`]) with piped
    /// stdio and no log driver, so a dump streamed through it never reaches the
    /// journal. Credentials come from podman secrets of the user, by name.
    async fn spawn_helper(
        &self,
        user: &UserRef,
        run: &HelperRun,
        max: std::time::Duration,
    ) -> Result<StreamingProcess>;
    /// Start a throwaway container without network (a verify restores into it).
    async fn start_scratch(&self, user: &UserRef, spec: &ScratchSpec) -> Result<()>;
    /// Remove a scratch container and its anonymous volumes; absent is fine.
    async fn remove_scratch(&self, user: &UserRef, name: &str) -> Result<()>;

    // --- systemd user units outside Quadlet (backup timers), `maurice-*` names only ---
    async fn write_user_systemd_unit(
        &self,
        user: &UserRef,
        file_name: &str,
        content: &str,
    ) -> Result<()>;
    async fn remove_user_systemd_unit(&self, user: &UserRef, file_name: &str) -> Result<()>;
    async fn read_user_systemd_unit(
        &self,
        user: &UserRef,
        file_name: &str,
    ) -> Result<Option<String>>;
    /// `systemctl --user enable --now <timer>`.
    async fn enable_timer(&self, user: &UserRef, timer: &str) -> Result<()>;
    /// `systemctl --user disable --now <timer>`.
    async fn disable_timer(&self, user: &UserRef, timer: &str) -> Result<()>;

    // --- the host edge: files under /etc/maurice and a rootful container ---
    async fn write_host_file(&self, path: &str, content: &str) -> Result<()>;
    async fn read_host_file(&self, path: &str) -> Result<Option<String>>;
    async fn podman_exec_root(&self, container: &str, args: &[&str]) -> Result<String>;

    /// True for agents that change nothing and read no repository (`serve --dry-run`);
    /// the planner then uses stand-in data where a real host would answer.
    fn simulated(&self) -> bool {
        false
    }
}

fn unsupported(op: &str) -> AgentError {
    AgentError::Refused(format!("{op} is not supported by this agent"))
}

/// A project's repository as the mirror operations see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRepo {
    /// Mirror name, one per project: `~/.cache/maurice/git/<mirror>.git`.
    pub mirror: String,
    /// Clone URL (https, ssh or file).
    pub url: String,
    /// Private key in PEM for ssh remotes; written to the user's home with mode 0600.
    #[serde(skip_serializing, default)]
    pub ssh_key: Option<Vec<u8>>,
}

/// Image references the panel builds or checks: `localhost/<path>:<tag>`.
pub fn validate_image_ref(r: &str) -> Result<()> {
    let ok = r.rsplit_once(':').is_some_and(|(name, tag)| {
        name.starts_with("localhost/")
            && name.len() <= 200
            && !name.contains("..")
            && name.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'/' | b'-' | b'.' | b'_')
            })
            && !tag.is_empty()
            && tag.len() <= 128
            && !tag.starts_with(['-', '.'])
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    });
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid image reference '{r}'"
        )))
    }
}

/// Relative paths the panel may write in a workspace home: a single directory level
/// under `edge/`, plain file names.
pub fn validate_user_rel_path(rel: &str) -> Result<()> {
    let ok = rel.starts_with("edge/")
        && rel.len() > 5
        && !rel.contains("..")
        && rel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'/' || b == b'.' || b == b'-' || b == b'_')
        && rel.matches('/').count() == 1;
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid file path '{rel}'")))
    }
}

/// Host files the panel may write: inside `/etc/maurice/`, no traversal.
pub fn validate_host_path(path: &str) -> Result<()> {
    let ok = path.starts_with("/etc/maurice/") && !path.contains("..") && !path.ends_with('/');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid host path '{path}'")))
    }
}

/// Container names the panel execs into: DNS-label-like.
/// A podman volume name as Maurice renders them (`<env>-<service>-<source>`).
pub fn validate_volume_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid volume name '{name}'")))
    }
}

pub fn validate_container_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid container name '{name}'"
        )))
    }
}

/// Bytes kept of each of stdout and stderr of [`Agent::exec_in_service`].
pub const EXEC_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Longest command line (all arguments together) accepted for an exec.
pub const EXEC_COMMAND_LIMIT: usize = 64 * 1024;

/// What a command run in a container produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    /// The command's exit status; 125-127 come from `podman exec` itself (no such
    /// container, not executable, not found), -1 when there is none (killed).
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The timeout ended the command.
    pub timed_out: bool,
    /// Output beyond [`EXEC_OUTPUT_LIMIT`] was dropped.
    pub truncated: bool,
}

/// A command for an exec: at least a program, no NUL bytes, bounded length.
pub fn validate_exec_command(command: &[String]) -> Result<()> {
    let total: usize = command.iter().map(|a| a.len() + 1).sum();
    let ok = command.first().is_some_and(|p| !p.trim().is_empty())
        && !command.iter().any(|a| a.contains('\0'))
        && total <= EXEC_COMMAND_LIMIT;
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(
            "command must name a program, without NUL bytes, at most 64 KiB".into(),
        ))
    }
}

/// Something to write a process's stdin to.
pub type ByteSink = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;
/// Something to read a process's stdout from.
pub type ByteSource = Box<dyn tokio::io::AsyncRead + Send + Unpin>;

/// How a streamed process ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit status; -1 when killed by a signal.
    pub code: i32,
    /// The last [`STDERR_TAIL`] bytes of stderr, lossily decoded.
    pub stderr: String,
}

impl ExitInfo {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

/// Bytes of stderr kept for a streamed process.
pub const STDERR_TAIL: usize = 16 * 1024;

/// A running process with piped stdio. Dropping it (or `exit` before it resolves)
/// kills the local end; systemd's `RuntimeMaxSec=` bounds the remote one.
pub struct StreamingProcess {
    /// `None` when the process was started without stdin.
    pub stdin: Option<ByteSink>,
    pub stdout: ByteSource,
    pub exit: std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExitInfo>> + Send>>,
}

/// The rclone image backups upload and download through, pinned.
pub const RCLONE_IMAGE: &str = "docker.io/rclone/rclone:1.76.1";
/// Images [`Agent::spawn_helper`] may run.
pub const HELPER_IMAGES: &[&str] = &[RCLONE_IMAGE];

/// A one-shot helper container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperRun {
    pub image: String,
    /// Podman network to join (the service's environment network).
    pub network: String,
    /// Non-secret environment, `KEY=value`.
    pub env: Vec<(String, String)>,
    /// `(podman secret name, environment variable)`: delivered with
    /// `--secret <name>,type=env,target=<var>`, never on a command line.
    pub secrets: Vec<(String, String)>,
    pub args: Vec<String>,
    /// Keep stdin open (`-i`) for an upload.
    pub stdin: bool,
}

/// Names scratch containers must carry, so the agent never removes anything else.
pub const SCRATCH_PREFIX: &str = "mrk-scratch-";

/// A throwaway container: no network, removed when stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchSpec {
    /// `mrk-scratch-…`; also its `maurice.unit` label.
    pub name: String,
    pub image: String,
    pub env: Vec<(String, String)>,
}

/// `KEY` of an environment entry: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn validate_env_key(k: &str) -> Result<()> {
    let ok = k.len() <= 128
        && k.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid environment key '{k}'"
        )))
    }
}

fn validate_env_entries(env: &[(String, String)]) -> Result<()> {
    for (k, v) in env {
        validate_env_key(k)?;
        if v.contains(['\n', '\0']) || v.len() > 4096 {
            return Err(AgentError::Refused(format!("invalid value for {k}")));
        }
    }
    Ok(())
}

pub fn validate_helper(run: &HelperRun) -> Result<()> {
    if !HELPER_IMAGES.contains(&run.image.as_str()) {
        return Err(AgentError::Refused(format!(
            "image '{}' is not a helper image",
            run.image
        )));
    }
    let net_ok = !run.network.is_empty()
        && run.network.len() <= 63
        && run
            .network
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !net_ok {
        return Err(AgentError::Refused(format!(
            "invalid network '{}'",
            run.network
        )));
    }
    validate_env_entries(&run.env)?;
    for (name, target) in &run.secrets {
        host::validate_secret_name(name)?;
        validate_env_key(target)?;
    }
    if run.args.iter().any(|a| a.contains('\0') || a.len() > 4096) {
        return Err(AgentError::Refused("invalid helper argument".into()));
    }
    Ok(())
}

pub fn validate_scratch_name(name: &str) -> Result<()> {
    let ok = name.len() <= 63
        && name.len() > SCRATCH_PREFIX.len()
        && name.starts_with(SCRATCH_PREFIX)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid scratch container name '{name}'"
        )))
    }
}

pub fn validate_scratch(spec: &ScratchSpec) -> Result<()> {
    validate_scratch_name(&spec.name)?;
    let image_ok = !spec.image.is_empty()
        && spec.image.len() <= 255
        && !spec.image.starts_with('-')
        && spec
            .image
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"./:-_@".contains(&b));
    if !image_ok {
        return Err(AgentError::Refused(format!(
            "invalid image '{}'",
            spec.image
        )));
    }
    validate_env_entries(&spec.env)
}

/// Unit files Maurice may write to a user's systemd directory: `maurice-*.timer` or
/// `maurice-*.service`, one path component.
pub fn validate_user_systemd_unit(file_name: &str) -> Result<()> {
    let ok = file_name.starts_with("maurice-")
        && file_name.len() <= 128
        && (file_name.ends_with(".timer") || file_name.ends_with(".service"))
        && file_name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && !file_name.contains("..");
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid user unit '{file_name}'"
        )))
    }
}

pub fn validate_timer_name(timer: &str) -> Result<()> {
    validate_user_systemd_unit(timer)?;
    if timer.ends_with(".timer") {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("'{timer}' is not a timer")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSpec {
    /// The project repository; its mirror is fetched first if it lacks `commit`.
    pub repo: GitRepo,
    /// Full commit id to build, pinned when the deploy was planned.
    pub commit: String,
    /// Dockerfile path and context directory, both relative to the repository root.
    pub dockerfile: String,
    pub context: String,
    /// `--build-arg KEY=value` pairs.
    #[serde(default)]
    pub args: Vec<(String, String)>,
    /// Stage to build (`--target`).
    #[serde(default)]
    pub target: Option<String>,
    /// Full reference to tag, e.g. `localhost/shop/web/api:in-5be0c4d1e8a27f93`.
    pub image_ref: String,
    /// Scratch name for the exported tree, e.g. the unit stem.
    pub checkout: String,
    /// Ignore every cache: `--no-cache --pull=always`.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildResult {
    pub git_sha: String,
    /// Full image reference that was built, `<image>:<short sha>`.
    pub image_ref: String,
    /// Tail of the build output for the apply log.
    pub log_tail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerStats {
    pub container: String,
    /// podman's own percentage; averaged since container start in one-shot mode, so
    /// callers that want a live figure should derive it from `cpu_time_secs` deltas.
    pub cpu_percent: f64,
    /// Cumulative CPU time consumed by the container, in seconds.
    pub cpu_time_secs: f64,
    pub mem_bytes: u64,
    pub mem_limit_bytes: u64,
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    pub pids: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalLine {
    /// Opaque journal cursor; pass it back as `after_cursor` to continue.
    pub cursor: String,
    /// Microseconds since the Unix epoch.
    pub realtime_usec: u64,
    pub priority: u8,
    pub identifier: String,
    pub message: String,
}

/// One recorded call, for tests, dry runs and the audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    CreateUser(NewUser),
    DeleteUser {
        user: String,
        purge_home: bool,
    },
    WriteUnit {
        user: String,
        file_name: String,
        content: String,
    },
    RemoveUnit {
        user: String,
        file_name: String,
    },
    DaemonReload {
        user: String,
    },
    StartUnit {
        user: String,
        unit: String,
    },
    StopUnit {
        user: String,
        unit: String,
    },
    RestartUnit {
        user: String,
        unit: String,
    },
    ResetFailed {
        user: String,
        unit: String,
    },
    /// The value is deliberately not recorded.
    SetSecret {
        user: String,
        name: String,
    },
    RemoveSecret {
        user: String,
        name: String,
    },
    RemoveVolume {
        user: String,
        name: String,
    },
    RemoveImage {
        user: String,
        image: String,
    },
    PruneImages {
        user: String,
    },
    BuildImage {
        user: String,
        repo: String,
        commit: String,
        image: String,
        force: bool,
    },
    GitFetch {
        user: String,
        mirror: String,
        url: String,
    },
    WriteUserFile {
        user: String,
        rel_path: String,
        content: String,
    },
    PodmanExec {
        user: String,
        container: String,
        args: Vec<String>,
    },
    /// The command line is recorded as given; stdin and output are not.
    ExecInService {
        user: String,
        unit_stem: String,
        command: Vec<String>,
    },
    /// Command lines only; the bytes streamed are not recorded.
    SpawnInService {
        user: String,
        unit_stem: String,
        command: Vec<String>,
    },
    /// Secrets are recorded by name.
    SpawnHelper {
        user: String,
        image: String,
        args: Vec<String>,
    },
    StartScratch {
        user: String,
        name: String,
        image: String,
    },
    RemoveScratch {
        user: String,
        name: String,
    },
    WriteUserSystemdUnit {
        user: String,
        file_name: String,
        content: String,
    },
    RemoveUserSystemdUnit {
        user: String,
        file_name: String,
    },
    EnableTimer {
        user: String,
        timer: String,
    },
    DisableTimer {
        user: String,
        timer: String,
    },
    WriteHostFile {
        path: String,
        content: String,
    },
    PodmanExecRoot {
        container: String,
        args: Vec<String>,
    },
}

impl StreamingProcess {
    /// A process that already ended successfully with no output (dry runs, tests).
    pub fn finished() -> Self {
        Self {
            stdin: Some(Box::new(tokio::io::sink())),
            stdout: Box::new(tokio::io::empty()),
            exit: Box::pin(async { Ok(ExitInfo::default()) }),
        }
    }
}

/// Records operations instead of performing them.
#[derive(Default)]
pub struct DryRunAgent {
    ops: Mutex<Vec<Op>>,
    next_uid: Mutex<u32>,
}

impl DryRunAgent {
    pub fn new() -> Self {
        Self {
            ops: Mutex::new(Vec::new()),
            next_uid: Mutex::new(60001),
        }
    }
    pub fn ops(&self) -> Vec<Op> {
        self.ops.lock().expect("dry-run log").clone()
    }
    fn record(&self, op: Op) {
        tracing::info!(?op, "dry-run");
        self.ops.lock().expect("dry-run log").push(op);
    }
}

#[async_trait]
impl Agent for DryRunAgent {
    fn simulated(&self) -> bool {
        true
    }
    async fn create_user(&self, user: &NewUser) -> Result<UserRef> {
        self.record(Op::CreateUser(user.clone()));
        let mut uid = self.next_uid.lock().expect("uid counter");
        let assigned = *uid;
        *uid += 1;
        Ok(UserRef {
            name: user.name.clone(),
            uid: assigned,
        })
    }
    async fn delete_user(&self, user: &UserRef, purge_home: bool) -> Result<()> {
        self.record(Op::DeleteUser {
            user: user.name.clone(),
            purge_home,
        });
        Ok(())
    }
    async fn write_unit(&self, user: &UserRef, file_name: &str, content: &str) -> Result<()> {
        self.record(Op::WriteUnit {
            user: user.name.clone(),
            file_name: file_name.into(),
            content: content.into(),
        });
        Ok(())
    }
    async fn remove_unit(&self, user: &UserRef, file_name: &str) -> Result<()> {
        self.record(Op::RemoveUnit {
            user: user.name.clone(),
            file_name: file_name.into(),
        });
        Ok(())
    }
    async fn read_unit(&self, _user: &UserRef, _file_name: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn daemon_reload(&self, user: &UserRef) -> Result<()> {
        self.record(Op::DaemonReload {
            user: user.name.clone(),
        });
        Ok(())
    }
    async fn start_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        self.record(Op::StartUnit {
            user: user.name.clone(),
            unit: unit.into(),
        });
        Ok(())
    }
    async fn stop_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        self.record(Op::StopUnit {
            user: user.name.clone(),
            unit: unit.into(),
        });
        Ok(())
    }
    async fn restart_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        self.record(Op::RestartUnit {
            user: user.name.clone(),
            unit: unit.into(),
        });
        Ok(())
    }
    async fn unit_status(&self, user: &UserRef, unit: &str) -> Result<UnitStatus> {
        // A unit started (and not stopped since) in this process reports as running, so
        // deploys under `serve --dry-run` settle instead of failing as "stayed down".
        let running = self
            .ops
            .lock()
            .expect("dry-run log")
            .iter()
            .rev()
            .find_map(|op| match op {
                Op::StartUnit { user: u, unit: n } | Op::RestartUnit { user: u, unit: n }
                    if *u == user.name && n == unit =>
                {
                    Some(true)
                }
                Op::StopUnit { user: u, unit: n } if *u == user.name && n == unit => Some(false),
                _ => None,
            })
            .unwrap_or(false);
        let (active, sub) = if running {
            ("active", "running")
        } else {
            ("inactive", "dead")
        };
        Ok(UnitStatus {
            unit: unit.into(),
            active_state: active.into(),
            sub_state: sub.into(),
            since_unix: None,
            n_restarts: None,
        })
    }
    async fn reset_failed(&self, user: &UserRef, unit: &str) -> Result<()> {
        self.record(Op::ResetFailed {
            user: user.name.clone(),
            unit: unit.into(),
        });
        Ok(())
    }
    async fn set_secret(&self, user: &UserRef, name: &str, _value: &[u8]) -> Result<()> {
        self.record(Op::SetSecret {
            user: user.name.clone(),
            name: name.into(),
        });
        Ok(())
    }
    async fn remove_secret(&self, user: &UserRef, name: &str) -> Result<()> {
        self.record(Op::RemoveSecret {
            user: user.name.clone(),
            name: name.into(),
        });
        Ok(())
    }
    async fn remove_volume(&self, user: &UserRef, name: &str) -> Result<()> {
        self.record(Op::RemoveVolume {
            user: user.name.clone(),
            name: name.into(),
        });
        Ok(())
    }
    async fn list_images(&self, user: &UserRef, repository: &str) -> Result<Vec<String>> {
        // What this process "built" and did not remove since.
        let ops = self.ops.lock().expect("dry-run log");
        let mut images: Vec<String> = Vec::new();
        for op in ops.iter() {
            match op {
                Op::BuildImage { user: u, image, .. }
                    if *u == user.name
                        && image.rsplit_once(':').is_some_and(|(r, _)| r == repository)
                        && !images.contains(image) =>
                {
                    images.push(image.clone())
                }
                Op::RemoveImage { user: u, image } if *u == user.name => {
                    images.retain(|i| i != image)
                }
                _ => {}
            }
        }
        Ok(images)
    }
    async fn remove_image(&self, user: &UserRef, image_ref: &str) -> Result<()> {
        validate_image_ref(image_ref)?;
        self.record(Op::RemoveImage {
            user: user.name.clone(),
            image: image_ref.into(),
        });
        Ok(())
    }
    async fn prune_images(&self, user: &UserRef) -> Result<usize> {
        self.record(Op::PruneImages {
            user: user.name.clone(),
        });
        Ok(0)
    }
    async fn read_journal(
        &self,
        _user: &UserRef,
        _unit: &str,
        _tail: u32,
        _since_unix: Option<u64>,
        _after_cursor: Option<&str>,
    ) -> Result<Vec<JournalLine>> {
        Ok(vec![])
    }

    async fn container_stats(
        &self,
        _user: &UserRef,
        _unit_stem: &str,
    ) -> Result<Option<ContainerStats>> {
        Ok(None)
    }
    async fn container_health(&self, _user: &UserRef, _unit_stem: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn build_image(&self, user: &UserRef, spec: &BuildSpec) -> Result<BuildResult> {
        self.record(Op::BuildImage {
            user: user.name.clone(),
            repo: spec.repo.url.clone(),
            commit: spec.commit.clone(),
            image: spec.image_ref.clone(),
            force: spec.force,
        });
        Ok(BuildResult {
            git_sha: spec.commit.clone(),
            image_ref: spec.image_ref.clone(),
            log_tail: "dry-run".into(),
        })
    }
    async fn git_fetch(&self, user: &UserRef, repo: &GitRepo) -> Result<()> {
        git::validate_name(&repo.mirror)?;
        git::validate_url(&repo.url)?;
        self.record(Op::GitFetch {
            user: user.name.clone(),
            mirror: repo.mirror.clone(),
            url: repo.url.clone(),
        });
        Ok(())
    }
    async fn git_resolve(&self, _user: &UserRef, _repo: &GitRepo, rev: &str) -> Result<String> {
        git::validate_rev(rev)?;
        Ok(if git::validate_sha(rev).is_ok() {
            rev.to_string()
        } else {
            "0".repeat(40)
        })
    }
    async fn git_ls_tree(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        sha: &str,
    ) -> Result<Vec<TreeEntry>> {
        git::validate_sha(sha)?;
        Ok(vec![])
    }
    async fn git_diff_names(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _from: &str,
        _to: &str,
        _pathspecs: &[String],
    ) -> Result<Vec<String>> {
        Ok(vec![])
    }
    async fn git_last_commit(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        sha: &str,
        _pathspecs: &[String],
    ) -> Result<Option<String>> {
        Ok(Some(sha.to_string()))
    }
    async fn git_show(
        &self,
        _user: &UserRef,
        _repo: &GitRepo,
        _sha: &str,
        _path: &str,
    ) -> Result<Vec<u8>> {
        Ok(vec![])
    }
    async fn image_exists(&self, user: &UserRef, image_ref: &str) -> Result<bool> {
        validate_image_ref(image_ref)?;
        // Images "built" earlier in this process exist, so a second dry-run deploy at the
        // same inputs plans "unchanged" like a real host would.
        Ok(self.ops.lock().expect("dry-run log").iter().any(|op| {
            matches!(op, Op::BuildImage { user: u, image, .. } if *u == user.name && image == image_ref)
        }))
    }

    async fn write_user_file(&self, user: &UserRef, rel_path: &str, content: &str) -> Result<()> {
        validate_user_rel_path(rel_path)?;
        self.record(Op::WriteUserFile {
            user: user.name.clone(),
            rel_path: rel_path.into(),
            content: content.into(),
        });
        Ok(())
    }
    async fn read_user_file(&self, _user: &UserRef, rel_path: &str) -> Result<Option<String>> {
        validate_user_rel_path(rel_path)?;
        Ok(None)
    }
    async fn podman_exec(&self, user: &UserRef, container: &str, args: &[&str]) -> Result<String> {
        validate_container_name(container)?;
        self.record(Op::PodmanExec {
            user: user.name.clone(),
            container: container.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        });
        Ok(String::new())
    }
    async fn exec_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        _stdin: &[u8],
        _timeout: std::time::Duration,
    ) -> Result<ExecOutput> {
        validate_exec_command(command)?;
        self.record(Op::ExecInService {
            user: user.name.clone(),
            unit_stem: unit_stem.into(),
            command: command.to_vec(),
        });
        Ok(ExecOutput::default())
    }
    async fn spawn_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        _max: std::time::Duration,
    ) -> Result<StreamingProcess> {
        validate_exec_command(command)?;
        self.record(Op::SpawnInService {
            user: user.name.clone(),
            unit_stem: unit_stem.into(),
            command: command.to_vec(),
        });
        Ok(StreamingProcess::finished())
    }
    async fn spawn_helper(
        &self,
        user: &UserRef,
        run: &HelperRun,
        _max: std::time::Duration,
    ) -> Result<StreamingProcess> {
        validate_helper(run)?;
        self.record(Op::SpawnHelper {
            user: user.name.clone(),
            image: run.image.clone(),
            args: run.args.clone(),
        });
        Ok(StreamingProcess::finished())
    }
    async fn start_scratch(&self, user: &UserRef, spec: &ScratchSpec) -> Result<()> {
        validate_scratch(spec)?;
        self.record(Op::StartScratch {
            user: user.name.clone(),
            name: spec.name.clone(),
            image: spec.image.clone(),
        });
        Ok(())
    }
    async fn remove_scratch(&self, user: &UserRef, name: &str) -> Result<()> {
        validate_scratch_name(name)?;
        self.record(Op::RemoveScratch {
            user: user.name.clone(),
            name: name.into(),
        });
        Ok(())
    }
    async fn write_user_systemd_unit(
        &self,
        user: &UserRef,
        file_name: &str,
        content: &str,
    ) -> Result<()> {
        validate_user_systemd_unit(file_name)?;
        self.record(Op::WriteUserSystemdUnit {
            user: user.name.clone(),
            file_name: file_name.into(),
            content: content.into(),
        });
        Ok(())
    }
    async fn remove_user_systemd_unit(&self, user: &UserRef, file_name: &str) -> Result<()> {
        validate_user_systemd_unit(file_name)?;
        self.record(Op::RemoveUserSystemdUnit {
            user: user.name.clone(),
            file_name: file_name.into(),
        });
        Ok(())
    }
    async fn read_user_systemd_unit(
        &self,
        _user: &UserRef,
        file_name: &str,
    ) -> Result<Option<String>> {
        validate_user_systemd_unit(file_name)?;
        Ok(None)
    }
    async fn enable_timer(&self, user: &UserRef, timer: &str) -> Result<()> {
        validate_timer_name(timer)?;
        self.record(Op::EnableTimer {
            user: user.name.clone(),
            timer: timer.into(),
        });
        Ok(())
    }
    async fn disable_timer(&self, user: &UserRef, timer: &str) -> Result<()> {
        validate_timer_name(timer)?;
        self.record(Op::DisableTimer {
            user: user.name.clone(),
            timer: timer.into(),
        });
        Ok(())
    }
    async fn write_host_file(&self, path: &str, content: &str) -> Result<()> {
        validate_host_path(path)?;
        self.record(Op::WriteHostFile {
            path: path.into(),
            content: content.into(),
        });
        Ok(())
    }
    async fn read_host_file(&self, path: &str) -> Result<Option<String>> {
        validate_host_path(path)?;
        Ok(None)
    }
    async fn podman_exec_root(&self, container: &str, args: &[&str]) -> Result<String> {
        validate_container_name(container)?;
        self.record(Op::PodmanExecRoot {
            container: container.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        });
        Ok(String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper() -> HelperRun {
        HelperRun {
            image: RCLONE_IMAGE.into(),
            network: "shop-prod".into(),
            env: vec![("RCLONE_CONFIG_T_TYPE".into(), "s3".into())],
            secrets: vec![(
                "mrk-bk-main-akid".into(),
                "RCLONE_CONFIG_T_ACCESS_KEY_ID".into(),
            )],
            args: vec!["rcat".into(), "t:bucket/key".into()],
            stdin: true,
        }
    }

    #[test]
    fn helpers_are_limited_to_known_images() {
        assert!(validate_helper(&helper()).is_ok());
        let mut h = helper();
        h.image = "docker.io/library/alpine:3".into();
        assert!(validate_helper(&h).is_err());
        let mut h = helper();
        h.network = "host; rm".into();
        assert!(validate_helper(&h).is_err());
        let mut h = helper();
        h.env.push(("BAD KEY".into(), "x".into()));
        assert!(validate_helper(&h).is_err());
        let mut h = helper();
        h.env.push(("K".into(), "line\nbreak".into()));
        assert!(validate_helper(&h).is_err());
        let mut h = helper();
        h.secrets.push(("bad/name".into(), "K".into()));
        assert!(validate_helper(&h).is_err());
    }

    #[test]
    fn scratch_and_user_units() {
        let spec = |name: &str, image: &str| ScratchSpec {
            name: name.into(),
            image: image.into(),
            env: vec![("POSTGRES_HOST_AUTH_METHOD".into(), "trust".into())],
        };
        assert!(
            validate_scratch(&spec(
                "mrk-scratch-v-0193a5f0",
                "docker.io/library/postgres:18-alpine"
            ))
            .is_ok()
        );
        assert!(validate_scratch(&spec("prod-postgres", "postgres")).is_err());
        assert!(validate_scratch(&spec("mrk-scratch-", "postgres")).is_err());
        assert!(validate_scratch(&spec("mrk-scratch-x", "--privileged")).is_err());
        assert!(validate_scratch(&spec("mrk-scratch-x", "a b")).is_err());
        assert!(validate_user_systemd_unit("maurice-backup-prod-postgres.timer").is_ok());
        assert!(validate_user_systemd_unit("maurice-backup-prod-postgres.service").is_ok());
        assert!(validate_user_systemd_unit("evil.service").is_err());
        assert!(validate_user_systemd_unit("maurice-../x.timer").is_err());
        assert!(validate_user_systemd_unit("maurice-x.socket").is_err());
        assert!(validate_timer_name("maurice-backup-prod-postgres.service").is_err());
    }

    #[test]
    fn image_refs() {
        assert!(validate_image_ref("localhost/shop/web/api:in-5be0c4d1e8a27f93").is_ok());
        assert!(validate_image_ref("localhost/shop/dev/api:a732268fc93d").is_ok());
        assert!(
            validate_image_ref("localhost/shop/api").is_err(),
            "needs a tag"
        );
        assert!(validate_image_ref("docker.io/library/nginx:1").is_err());
        assert!(validate_image_ref("localhost/Shop/api:x").is_err());
        assert!(validate_image_ref("localhost/shop/api:-x").is_err());
        assert!(validate_image_ref("localhost/../api:x").is_err());
    }

    #[test]
    fn exec_commands() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(validate_exec_command(&v(&["pnpm", "admin:create", "--email", "a@b"])).is_ok());
        assert!(validate_exec_command(&v(&["sh", "-c", "echo $HOME"])).is_ok());
        assert!(validate_exec_command(&[]).is_err());
        assert!(validate_exec_command(&v(&["", "x"])).is_err());
        assert!(validate_exec_command(&v(&["echo", "a\0b"])).is_err());
        assert!(validate_exec_command(&["x".repeat(EXEC_COMMAND_LIMIT + 1)]).is_err());
    }
}
