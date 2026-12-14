//! The real agent. Runs as root on the host and performs exactly the
//! operations of the [`Agent`] trait through fixed system tools: `useradd`,
//! `usermod`, `userdel`, `loginctl`, `systemctl --user -M`, `getent`. Every
//! argument is validated before it reaches a command line, and no command is
//! ever composed from free text.

use crate::git::{GitExec, Mirror};
use crate::{
    Agent, AgentError, BuildResult, BuildSpec, ContainerStats, EXEC_OUTPUT_LIMIT, ExecOutput,
    ExitInfo, GitRepo, HelperRun, JournalLine, NewUser, Result, STDERR_TAIL, ScratchSpec,
    StreamingProcess, TreeEntry, UnitStatus, UserRef,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Where Quadlet looks for user units, relative to the user's home.
const QUADLET_DIR: &str = ".config/containers/systemd";
/// Plain systemd user units (backup timers), relative to the user's home.
const USER_UNIT_DIR: &str = ".config/systemd/user";
/// Project mirrors (`<project>.git`) and exported build trees, relative to the home.
const MIRROR_DIR: &str = ".cache/maurice/git";
const BUILDS_DIR: &str = ".cache/maurice/builds";

/// Runs the mirror's commands as a workspace user, through its user manager.
struct UserExec<'a> {
    agent: &'a HostAgent,
    user: &'a UserRef,
}

#[async_trait]
impl GitExec for UserExec<'_> {
    async fn git(&self, env: &[String], args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
        let mut flags = Vec::new();
        for e in env {
            flags.push("-E");
            flags.push(e.as_str());
        }
        let mut full = vec!["git"];
        full.extend_from_slice(args);
        let out = self
            .agent
            .run_as_user_output(self.user, &flags, &full, stdin)
            .await?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(AgentError::Host(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    async fn run(&self, program: &str, args: &[&str]) -> Result<()> {
        let mut full = vec![program];
        full.extend_from_slice(args);
        self.agent
            .run_as_user_env(self.user, &[], &full, b"")
            .await
            .map(drop)
    }
}

pub struct HostAgent {
    /// Shell for workspace users; they never log in interactively.
    pub nologin: PathBuf,
    /// One lock per project mirror (`user/mirror`): fetches and exports that write to
    /// it run one at a time.
    mirror_locks:
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl Default for HostAgent {
    fn default() -> Self {
        Self {
            nologin: PathBuf::from("/usr/sbin/nologin"),
            mirror_locks: Default::default(),
        }
    }
}

impl HostAgent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse to run unless we are root; nothing below works otherwise.
    pub fn check_privileges() -> Result<()> {
        if unsafe_geteuid() != 0 {
            return Err(AgentError::Refused(
                "the host agent must run as root".into(),
            ));
        }
        Ok(())
    }

    async fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        tracing::debug!(program, ?args, "exec");
        let out = Command::new(program)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C")
            .output()
            .await
            .map_err(|e| AgentError::Host(format!("{program}: {e}")))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(AgentError::Host(format!(
                "{program} {}: {stderr}",
                args.join(" ")
            )))
        }
    }

    /// Run a command inside the user's manager (`systemd-run -M user@ --user`), feeding stdin.
    async fn run_as_user_with_stdin(
        &self,
        user: &UserRef,
        args: &[&str],
        stdin: &[u8],
    ) -> Result<String> {
        self.run_as_user_env(user, &[], args, stdin).await
    }

    /// Same, with extra `KEY=value` environment entries for the command.
    async fn run_as_user_env(
        &self,
        user: &UserRef,
        env: &[&str],
        args: &[&str],
        stdin: &[u8],
    ) -> Result<String> {
        let mut flags = Vec::new();
        for e in env {
            flags.push("-E");
            flags.push(e);
        }
        let out = self.run_as_user_output(user, &flags, args, stdin).await?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(AgentError::Host(format!(
                "systemd-run {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    /// The command's raw output and status through `systemd-run -M user@ --user`;
    /// `flags` go to systemd-run before the command (`-E KEY=value`, `-p Prop=value`).
    /// The child is killed if the future is dropped (timeouts).
    async fn run_as_user_output(
        &self,
        user: &UserRef,
        flags: &[&str],
        args: &[&str],
        stdin: &[u8],
    ) -> Result<std::process::Output> {
        use tokio::io::AsyncWriteExt;
        let machine = format!("{}@", user.name);
        let mut full = vec![
            "--quiet",
            "--wait",
            "--pipe",
            "--collect",
            "-M",
            machine.as_str(),
            "--user",
        ];
        full.extend_from_slice(flags);
        full.extend_from_slice(args);
        tracing::debug!(?full, "systemd-run");
        let mut child = Command::new("systemd-run")
            .args(&full)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| AgentError::Host(format!("systemd-run: {e}")))?;
        if let Some(mut si) = child.stdin.take() {
            si.write_all(stdin)
                .await
                .map_err(|e| AgentError::Host(e.to_string()))?;
            drop(si);
        }
        child
            .wait_with_output()
            .await
            .map_err(|e| AgentError::Host(e.to_string()))
    }

    /// Start a command through `systemd-run -M user@ --user --pipe` with piped stdio
    /// and return at once. stderr is drained in the background (its tail is kept) so
    /// a chatty process never blocks on it while the caller reads stdout.
    fn spawn_as_user(
        &self,
        user: &UserRef,
        flags: &[&str],
        args: &[&str],
        with_stdin: bool,
    ) -> Result<StreamingProcess> {
        let machine = format!("{}@", user.name);
        let mut full = vec![
            "--quiet",
            "--wait",
            "--pipe",
            "--collect",
            "-M",
            machine.as_str(),
            "--user",
        ];
        full.extend_from_slice(flags);
        full.extend_from_slice(args);
        tracing::debug!(?full, "systemd-run (streaming)");
        let mut child = Command::new("systemd-run")
            .args(&full)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C")
            .stdin(if with_stdin {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| AgentError::Host(format!("systemd-run: {e}")))?;
        let stdin = child.stdin.take().map(|s| Box::new(s) as crate::ByteSink);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Host("no stdout".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| AgentError::Host("no stderr".into()))?;
        let tail = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut kept: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        kept.extend_from_slice(&buf[..n]);
                        if kept.len() > 2 * STDERR_TAIL {
                            kept.drain(..kept.len() - STDERR_TAIL);
                        }
                    }
                }
            }
            if kept.len() > STDERR_TAIL {
                kept.drain(..kept.len() - STDERR_TAIL);
            }
            String::from_utf8_lossy(&kept).into_owned()
        });
        let exit = Box::pin(async move {
            let status = child
                .wait()
                .await
                .map_err(|e| AgentError::Host(e.to_string()))?;
            let stderr = tail.await.unwrap_or_default();
            Ok(ExitInfo {
                code: status.code().unwrap_or(-1),
                stderr,
            })
        });
        Ok(StreamingProcess {
            stdin,
            stdout: Box::new(stdout),
            exit,
        })
    }

    /// `(gid, systemd user unit dir)` of a verified workspace user.
    async fn user_unit_dir(&self, user: &UserRef) -> Result<(u32, PathBuf)> {
        let (gid, home) = self.home_of(user).await?;
        Ok((gid, home.join(USER_UNIT_DIR)))
    }

    /// Name of the running container of a unit (`maurice.unit` label), if any.
    async fn running_container(&self, user: &UserRef, unit_stem: &str) -> Result<Option<String>> {
        validate_unit_stem(unit_stem)?;
        let label = format!("label=maurice.unit={unit_stem}");
        let names = self
            .run_as_user_with_stdin(
                user,
                &["podman", "ps", "--filter", &label, "--format", "{{.Names}}"],
                b"",
            )
            .await?;
        Ok(names
            .lines()
            .next()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string))
    }

    /// `LimitMEMLOCK=` matching the container's memlock rlimit, if it sets one.
    async fn container_memlock(&self, user: &UserRef, container: &str) -> Result<Option<String>> {
        let out = self
            .run_as_user_with_stdin(
                user,
                &[
                    "podman",
                    "inspect",
                    "--format",
                    "{{range .HostConfig.Ulimits}}{{.Name}}={{.Soft}}:{{.Hard}} {{end}}",
                    container,
                ],
                b"",
            )
            .await?;
        Ok(memlock_property(&out))
    }

    /// `systemctl --user` of another user, as root, through systemd's own
    /// machine switch. This is the documented way to drive a user manager
    /// without a login session.
    async fn user_systemctl(&self, user: &UserRef, args: &[&str]) -> Result<String> {
        let machine = format!("{}@", user.name);
        let mut full = vec!["--user", "-M", machine.as_str()];
        full.extend_from_slice(args);
        self.run("systemctl", &full).await
    }

    /// `user@<uid>.service` is what `systemd --user` runs in; starting it blocks
    /// until the manager is up, then we confirm it accepts connections.
    async fn wait_for_user_manager(&self, uid: u32, name: &str) -> Result<()> {
        let unit = format!("user@{uid}.service");
        self.run("systemctl", &["start", &unit]).await?;
        let machine = format!("{name}@");
        for _ in 0..50 {
            let ok = Command::new("systemctl")
                .args(["--user", "-M", &machine, "is-system-running", "--quiet"])
                .env_clear()
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status()
                .await
                .map(|st| st.success())
                .unwrap_or(false);
            if ok {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(AgentError::Host(format!(
            "user manager for {name} did not come up"
        )))
    }

    /// Raise the hard memlock limit of the workspace's user manager. Rootless
    /// containers cannot raise a hard limit above their manager's, so without this
    /// `Ulimit=memlock=-1:-1` (Dragonfly, io_uring) fails to start.
    async fn write_manager_limits(&self, uid: u32) -> Result<()> {
        let dir = manager_limits_dir(uid);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tokio::fs::write(dir.join("50-maurice-limits.conf"), MANAGER_LIMITS)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        self.run("systemctl", &["daemon-reload"]).await.map(drop)
    }

    /// `(uid, gid, home)` from the passwd database, or `None` if the user does not exist.
    async fn passwd_entry(&self, name: &str) -> Result<Option<(u32, u32, PathBuf)>> {
        let out = Command::new("getent")
            .args(["passwd", name])
            .output()
            .await
            .map_err(|e| AgentError::Host(format!("getent: {e}")))?;
        if !out.status.success() {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let fields: Vec<&str> = line.trim().split(':').collect();
        if fields.len() < 6 {
            return Err(AgentError::Host(format!(
                "unexpected passwd entry for {name}"
            )));
        }
        let uid = fields[2]
            .parse()
            .map_err(|_| AgentError::Host("bad uid in passwd".into()))?;
        let gid = fields[3]
            .parse()
            .map_err(|_| AgentError::Host("bad gid in passwd".into()))?;
        Ok(Some((uid, gid, PathBuf::from(fields[5]))))
    }

    /// `(gid, home)` of a verified workspace user.
    async fn home_of(&self, user: &UserRef) -> Result<(u32, PathBuf)> {
        match self.passwd_entry(&user.name).await? {
            Some((uid, gid, home)) if uid == user.uid => Ok((gid, home)),
            Some((uid, _, _)) => Err(AgentError::Refused(format!(
                "user {} has uid {uid}, expected {}",
                user.name, user.uid
            ))),
            None => Err(AgentError::NoSuchUser(user.name.clone())),
        }
    }

    /// The mirror of a project for a verified workspace user, with the environment its
    /// git commands need. A deploy key is written to `~/.config/maurice/keys/<mirror>`
    /// (mode 0600) and used through `GIT_SSH_COMMAND`, as builds always did.
    async fn mirror<'a>(
        &'a self,
        user: &'a UserRef,
        repo: &GitRepo,
    ) -> Result<(Mirror<'a>, PathBuf)> {
        crate::git::validate_name(&repo.mirror)?;
        crate::git::validate_url(&repo.url)?;
        let (gid, home) = self.home_of(user).await?;
        ensure_user_dirs(
            &home,
            user.uid,
            gid,
            &[".cache", ".cache/maurice", MIRROR_DIR, BUILDS_DIR],
        )
        .await?;
        let mut env: Vec<String> = vec!["GIT_TERMINAL_PROMPT=0".into()];
        if let Some(key) = &repo.ssh_key {
            use std::os::unix::fs::PermissionsExt;
            let keys = home.join(".config/maurice/keys");
            tokio::fs::create_dir_all(&keys)
                .await
                .map_err(|e| AgentError::Host(e.to_string()))?;
            let key_path = keys.join(&repo.mirror);
            // Every mirror operation passes the key; rewrite it only when it changed, so
            // a concurrent ssh never reads a half-written file.
            if tokio::fs::read(&key_path).await.ok().as_deref() != Some(key.as_slice()) {
                let tmp = keys.join(format!(".{}.tmp", repo.mirror));
                tokio::fs::write(&tmp, key)
                    .await
                    .map_err(|e| AgentError::Host(e.to_string()))?;
                tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                    .await
                    .map_err(|e| AgentError::Host(e.to_string()))?;
                tokio::fs::rename(&tmp, &key_path)
                    .await
                    .map_err(|e| AgentError::Host(e.to_string()))?;
            }
            chown_recursive(&home.join(".config/maurice"), user.uid, gid).await?;
            env.push(format!(
                "GIT_SSH_COMMAND=ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new",
                key_path.display()
            ));
        }
        let dir = home.join(MIRROR_DIR).join(format!("{}.git", repo.mirror));
        let exec = UserExec { agent: self, user };
        Ok((
            Mirror::new(exec, dir.to_string_lossy().into_owned(), env),
            home,
        ))
    }

    /// Hold while writing to a mirror (clone, fetch, filling in blobs).
    async fn lock_mirror(&self, user: &UserRef, mirror: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .mirror_locks
            .lock()
            .expect("mirror locks")
            .entry(format!("{}/{mirror}", user.name))
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    /// `(gid, quadlet dir)` of a verified workspace user.
    async fn quadlet_dir(&self, user: &UserRef) -> Result<(u32, PathBuf)> {
        let (gid, home) = self.home_of(user).await?;
        Ok((gid, home.join(QUADLET_DIR)))
    }
}

/// Workspace users are `ws-<name>`; anything else is refused before it reaches a command.
pub fn validate_user_name(name: &str) -> Result<()> {
    let ok = name.len() <= 31
        && name.starts_with("ws-")
        && name.len() > 3
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid workspace user name '{name}'"
        )))
    }
}

/// Unit file names are a single path component with a Quadlet extension.
pub fn validate_unit_file_name(file_name: &str) -> Result<()> {
    let ok = !file_name.is_empty()
        && !file_name.contains('/')
        && !file_name.starts_with('.')
        && [
            ".container",
            ".network",
            ".volume",
            ".pod",
            ".kube",
            ".build",
            ".image",
        ]
        .iter()
        .any(|ext| file_name.ends_with(ext));
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid unit file name '{file_name}'"
        )))
    }
}

/// Unit names passed to systemctl: `name.service` or a Quadlet-generated service name.
pub fn validate_unit_name(unit: &str) -> Result<()> {
    let ok = unit.ends_with(".service")
        && unit.len() > 8
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'@');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid unit name '{unit}'")))
    }
}

pub fn validate_secret_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid secret name '{name}'")))
    }
}

/// Drop-in for `user@<uid>.service` of a workspace user.
const MANAGER_LIMITS: &str = "# Written by Maurice for a workspace user; removed with the workspace.\n\
[Service]\n\
LimitMEMLOCK=infinity\n";

fn manager_limits_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/etc/systemd/system/user@{uid}.service.d"))
}

/// Unit stems as in the `maurice.unit` label: `prod-web`.
fn validate_unit_stem(unit_stem: &str) -> Result<()> {
    if unit_stem.is_empty()
        || !unit_stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(AgentError::Refused(format!(
            "invalid unit name '{unit_stem}'"
        )));
    }
    Ok(())
}

/// The health suffix of `podman ps` status: "Up 3 minutes (healthy)" → `healthy`.
fn parse_health_status(status: &str) -> Option<String> {
    let inner = status.trim().strip_suffix(')')?.rsplit_once('(')?.1;
    matches!(inner, "healthy" | "unhealthy" | "starting").then(|| inner.to_string())
}

/// "4.755MB / 8.322GB" → (bytes, bytes). podman prints decimal units.
fn parse_pair(s: &str) -> (u64, u64) {
    let mut it = s.split('/').map(|p| parse_size(p.trim()));
    (it.next().unwrap_or(0), it.next().unwrap_or(0))
}

/// Go duration strings as podman prints them: "1h2m3.5s", "14.025ms", "250µs".
fn parse_go_duration(s: &str) -> f64 {
    let mut total = 0.0;
    let mut num = String::new();
    let mut unit = String::new();
    let flush = |num: &mut String, unit: &mut String, total: &mut f64| {
        if let Ok(n) = num.parse::<f64>() {
            *total += match unit.as_str() {
                "h" => n * 3600.0,
                "m" => n * 60.0,
                "s" => n,
                "ms" => n / 1e3,
                "µs" | "us" => n / 1e6,
                "ns" => n / 1e9,
                _ => 0.0,
            };
        }
        num.clear();
        unit.clear();
    };
    for c in s.trim().chars() {
        if c.is_ascii_digit() || c == '.' {
            if !unit.is_empty() {
                flush(&mut num, &mut unit, &mut total);
            }
            num.push(c);
        } else if !c.is_whitespace() {
            unit.push(c);
        }
    }
    flush(&mut num, &mut unit, &mut total);
    total
}

fn parse_size(s: &str) -> u64 {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.trim().parse().unwrap_or(0.0);
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "b" | "" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (n * mult).round() as u64
}

fn validate_checkout_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid checkout name '{name}'"
        )))
    }
}

/// Paths inside a repository: relative, no parent traversal, no leading dash.
fn validate_rel_path(p: &str) -> Result<()> {
    let ok = !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('-')
        && !std::path::Path::new(p)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "invalid repository path '{p}'"
        )))
    }
}

fn validate_home(home: &str) -> Result<()> {
    let p = Path::new(home);
    if p.is_absolute() && p.components().count() >= 3 && !home.contains("..") {
        Ok(())
    } else {
        Err(AgentError::Refused(format!(
            "home must be an absolute path at least two levels deep: '{home}'"
        )))
    }
}

#[async_trait]
impl Agent for HostAgent {
    async fn create_user(&self, user: &NewUser) -> Result<UserRef> {
        validate_user_name(&user.name)?;
        validate_home(&user.home)?;
        if self.passwd_entry(&user.name).await?.is_some() {
            return Err(AgentError::UserExists(user.name.clone()));
        }
        let nologin = self.nologin.to_string_lossy().into_owned();
        self.run(
            "useradd",
            &[
                "--system",
                "--user-group",
                "--create-home",
                "--home-dir",
                &user.home,
                "--shell",
                &nologin,
                "--comment",
                "Maurice workspace",
                &user.name,
            ],
        )
        .await?;
        let end = user.subuid_start + user.subuid_len - 1;
        let range = format!("{}-{}", user.subuid_start, end);
        self.run(
            "usermod",
            &["--add-subuids", &range, "--add-subgids", &range, &user.name],
        )
        .await?;
        let (uid, gid, home) = self
            .passwd_entry(&user.name)
            .await?
            .ok_or_else(|| AgentError::Host("user vanished after useradd".into()))?;
        // Before linger starts the manager, so its limits apply from the first start.
        self.write_manager_limits(uid).await?;
        self.run("loginctl", &["enable-linger", &user.name]).await?;
        // Linger starts the user manager asynchronously; wait until it answers,
        // otherwise the first `systemctl --user -M` call races it.
        self.wait_for_user_manager(uid, &user.name).await?;
        let quadlet = home.join(QUADLET_DIR);
        tokio::fs::create_dir_all(&quadlet)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        chown_recursive(&home.join(".config"), uid, gid).await?;
        // Home must not be world-readable: it holds unit files and volume data.
        self.run("chmod", &["0750", &home.to_string_lossy()])
            .await?;

        tracing::info!(user = %user.name, uid, "workspace user created");
        Ok(UserRef {
            name: user.name.clone(),
            uid,
        })
    }

    async fn delete_user(&self, user: &UserRef, purge_home: bool) -> Result<()> {
        validate_user_name(&user.name)?;
        let _ = self.home_of(user).await?;
        // Stop everything the user manager runs, then the manager itself.
        let _ = self.user_systemctl(user, &["stop", "default.target"]).await;
        let _ = self.run("loginctl", &["disable-linger", &user.name]).await;
        let _ = self.run("loginctl", &["terminate-user", &user.name]).await;
        let uid = user.uid.to_string();
        let _ = self
            .run("systemctl", &["stop", &format!("user@{uid}.service")])
            .await;
        // Containers, images and volumes live under the user's home; reset as the user.
        if purge_home {
            let _ = self
                .run(
                    "systemd-run",
                    &[
                        "--wait",
                        "--pipe",
                        "-M",
                        &format!("{}@", user.name),
                        "--user",
                        "podman",
                        "system",
                        "reset",
                        "--force",
                    ],
                )
                .await;
        }
        let dropin = manager_limits_dir(user.uid);
        if tokio::fs::remove_dir_all(&dropin).await.is_ok() {
            let _ = self.run("systemctl", &["daemon-reload"]).await;
        }
        let mut args = vec!["--force"];
        if purge_home {
            args.push("--remove");
        }
        args.push(&user.name);
        self.run("userdel", &args).await?;
        tracing::info!(user = %user.name, purge_home, "workspace user deleted");
        Ok(())
    }

    async fn write_unit(&self, user: &UserRef, file_name: &str, content: &str) -> Result<()> {
        validate_unit_file_name(file_name)?;
        let (gid, dir) = self.quadlet_dir(user).await?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        let path = dir.join(file_name);
        let tmp = dir.join(format!(".{file_name}.tmp"));
        tokio::fs::write(&tmp, content)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        std::os::unix::fs::chown(&tmp, Some(user.uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tracing::info!(user = %user.name, file = %path.display(), "unit written");
        Ok(())
    }

    async fn remove_unit(&self, user: &UserRef, file_name: &str) -> Result<()> {
        validate_unit_file_name(file_name)?;
        let path = self.quadlet_dir(user).await?.1.join(file_name);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(AgentError::NoSuchUnit(file_name.into()))
            }
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn read_unit(&self, user: &UserRef, file_name: &str) -> Result<Option<String>> {
        validate_unit_file_name(file_name)?;
        let path = self.quadlet_dir(user).await?.1.join(file_name);
        match tokio::fs::read_to_string(&path).await {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn daemon_reload(&self, user: &UserRef) -> Result<()> {
        self.user_systemctl(user, &["daemon-reload"])
            .await
            .map(drop)
    }

    async fn start_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        validate_unit_name(unit)?;
        self.user_systemctl(user, &["start", unit]).await.map(drop)
    }

    async fn stop_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        validate_unit_name(unit)?;
        self.user_systemctl(user, &["stop", unit]).await.map(drop)
    }

    async fn restart_unit(&self, user: &UserRef, unit: &str) -> Result<()> {
        validate_unit_name(unit)?;
        self.user_systemctl(user, &["restart", unit])
            .await
            .map(drop)
    }

    async fn reset_failed(&self, user: &UserRef, unit: &str) -> Result<()> {
        validate_unit_name(unit)?;
        self.user_systemctl(user, &["reset-failed", unit])
            .await
            .map(drop)
    }

    async fn set_secret(&self, user: &UserRef, name: &str, value: &[u8]) -> Result<()> {
        validate_secret_name(name)?;
        // `--replace` updates an existing secret and creates a missing one, so the first
        // set of a name does not leave a failed `podman secret rm` in the journal.
        self.run_as_user_with_stdin(
            user,
            &["podman", "secret", "create", "--replace", name, "-"],
            value,
        )
        .await
        .map(drop)
    }

    async fn remove_secret(&self, user: &UserRef, name: &str) -> Result<()> {
        validate_secret_name(name)?;
        self.run_as_user_with_stdin(user, &["podman", "secret", "rm", "--ignore", name], b"")
            .await
            .map(drop)
    }

    async fn remove_volume(&self, user: &UserRef, name: &str) -> Result<()> {
        crate::validate_volume_name(name)?;
        let exists = self
            .run_as_user_output(user, &[], &["podman", "volume", "exists", name], b"")
            .await?;
        if exists.status.code() == Some(1) {
            return Ok(());
        }
        // No --force: that would also remove containers still using the volume.
        self.run_as_user_with_stdin(user, &["podman", "volume", "rm", name], b"")
            .await
            .map(drop)
    }

    async fn list_secrets(&self, user: &UserRef) -> Result<Vec<String>> {
        let out = self
            .run_as_user_with_stdin(
                user,
                &[
                    "podman",
                    "secret",
                    "ls",
                    "--noheading",
                    "--format",
                    "{{.Name}}",
                ],
                b"",
            )
            .await?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|n| validate_secret_name(n).is_ok())
            .map(str::to_string)
            .collect())
    }

    async fn build_image(&self, user: &UserRef, spec: &BuildSpec) -> Result<BuildResult> {
        validate_checkout_name(&spec.checkout)?;
        validate_rel_path(&spec.dockerfile)?;
        validate_rel_path(&spec.context)?;
        crate::validate_image_ref(&spec.image_ref)?;
        crate::git::validate_sha(&spec.commit)?;
        if let Some(t) = &spec.target
            && (t.is_empty()
                || t.starts_with('-')
                || !t
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
        {
            return Err(AgentError::Refused(format!("invalid build target '{t}'")));
        }
        let mut build_args: Vec<String> = Vec::new();
        for (k, v) in &spec.args {
            let ok = !k.is_empty()
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !v.contains('\n');
            if !ok {
                return Err(AgentError::Refused(format!("invalid build arg '{k}'")));
            }
            build_args.push(format!("{k}={v}"));
        }
        let (mirror, home) = self.mirror(user, &spec.repo).await?;
        let _lock = self.lock_mirror(user, &spec.repo.mirror).await;
        // The plan fetched the mirror and pinned the commit; fetch again only if the
        // mirror is gone or lacks it (removed by hand, or the commit is not on a branch).
        if mirror.resolve(&spec.commit).await.is_err() {
            mirror.fetch(&spec.repo.url).await?;
            mirror.resolve(&spec.commit).await?;
        }
        let dir = home.join(BUILDS_DIR).join(&spec.checkout);
        // The tree of exactly that commit; nothing from an earlier build survives.
        mirror.export(&spec.commit, &dir.to_string_lossy()).await?;
        let dockerfile = dir.join(&spec.dockerfile).to_string_lossy().into_owned();
        let context = dir.join(&spec.context).to_string_lossy().into_owned();
        tracing::info!(user = %user.name, image_ref = %spec.image_ref, commit = %spec.commit, force = spec.force, "building image");
        // Docker format: OCI image configs have no health check, so buildah drops a
        // Dockerfile HEALTHCHECK when writing OCI. A unit's `HealthCmd=` still wins.
        let mut cmd: Vec<&str> = vec!["podman", "build", "--format", "docker"];
        if spec.force {
            cmd.extend_from_slice(&["--no-cache", "--pull=always"]);
        } else {
            cmd.push("--pull=newer");
        }
        cmd.extend_from_slice(&["-t", &spec.image_ref]);
        if let Some(t) = &spec.target {
            cmd.extend_from_slice(&["--target", t]);
        }
        for a in &build_args {
            cmd.push("--build-arg");
            cmd.push(a);
        }
        cmd.extend_from_slice(&["-f", &dockerfile, &context]);
        let out = self.run_as_user_env(user, &[], &cmd, b"").await?;
        let lines: Vec<&str> = out.lines().collect();
        let log_tail = lines[lines.len().saturating_sub(20)..].join("\n");
        Ok(BuildResult {
            git_sha: spec.commit.clone(),
            image_ref: spec.image_ref.clone(),
            log_tail,
        })
    }

    async fn git_fetch(&self, user: &UserRef, repo: &GitRepo) -> Result<()> {
        let (mirror, _) = self.mirror(user, repo).await?;
        let _lock = self.lock_mirror(user, &repo.mirror).await;
        mirror.fetch(&repo.url).await
    }

    async fn git_resolve(&self, user: &UserRef, repo: &GitRepo, rev: &str) -> Result<String> {
        let (mirror, _) = self.mirror(user, repo).await?;
        // A commit no branch reaches is fetched by id.
        let _lock = self.lock_mirror(user, &repo.mirror).await;
        mirror.resolve(rev).await
    }

    async fn git_ls_tree(
        &self,
        user: &UserRef,
        repo: &GitRepo,
        sha: &str,
    ) -> Result<Vec<TreeEntry>> {
        let (mirror, _) = self.mirror(user, repo).await?;
        mirror.ls_tree(sha).await
    }

    async fn git_diff_names(
        &self,
        user: &UserRef,
        repo: &GitRepo,
        from: &str,
        to: &str,
        pathspecs: &[String],
    ) -> Result<Vec<String>> {
        let (mirror, _) = self.mirror(user, repo).await?;
        mirror.diff_names(from, to, pathspecs).await
    }

    async fn git_last_commit(
        &self,
        user: &UserRef,
        repo: &GitRepo,
        sha: &str,
        pathspecs: &[String],
    ) -> Result<Option<String>> {
        let (mirror, _) = self.mirror(user, repo).await?;
        mirror.last_commit(sha, pathspecs).await
    }

    async fn git_show(
        &self,
        user: &UserRef,
        repo: &GitRepo,
        sha: &str,
        path: &str,
    ) -> Result<Vec<u8>> {
        let (mirror, _) = self.mirror(user, repo).await?;
        // May fetch the blob.
        let _lock = self.lock_mirror(user, &repo.mirror).await;
        mirror.show(sha, path).await
    }

    async fn image_exists(&self, user: &UserRef, image_ref: &str) -> Result<bool> {
        crate::validate_image_ref(image_ref)?;
        let out = self
            .run_as_user_output(user, &[], &["podman", "image", "exists", image_ref], b"")
            .await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(AgentError::Host(format!(
                "podman image exists {image_ref}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    async fn list_images(&self, user: &UserRef, repository: &str) -> Result<Vec<String>> {
        crate::validate_image_ref(&format!("{repository}:x"))?;
        let filter = format!("reference={repository}");
        let out = self
            .run_as_user_with_stdin(
                user,
                &[
                    "podman",
                    "images",
                    "--noheading",
                    "--filter",
                    &filter,
                    "--format",
                    "{{.Repository}}:{{.Tag}}",
                ],
                b"",
            )
            .await?;
        let mut refs: Vec<String> = out
            .lines()
            .map(str::trim)
            .filter(|r| {
                r.rsplit_once(':')
                    .is_some_and(|(repo, tag)| repo == repository && tag != "<none>")
            })
            .map(str::to_string)
            .collect();
        refs.dedup();
        Ok(refs)
    }

    async fn remove_image(&self, user: &UserRef, image_ref: &str) -> Result<()> {
        crate::validate_image_ref(image_ref)?;
        // No --force: an image a container uses must stay.
        self.run_as_user_with_stdin(user, &["podman", "rmi", image_ref], b"")
            .await
            .map(drop)
    }

    async fn prune_images(&self, user: &UserRef) -> Result<usize> {
        // Dangling images only (no --all, no --build-cache): layers a kept image still
        // needs stay, so the layer cache of current builds survives.
        let out = self
            .run_as_user_with_stdin(user, &["podman", "image", "prune", "--force"], b"")
            .await?;
        Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
    }

    async fn container_stats(
        &self,
        user: &UserRef,
        unit_stem: &str,
    ) -> Result<Option<ContainerStats>> {
        let Some(name) = self.running_container(user, unit_stem).await? else {
            return Ok(None);
        };
        let name = name.as_str();
        let out = self
            .run_as_user_with_stdin(
                user,
                &["podman", "stats", "--no-stream", "--format", "json", name],
                b"",
            )
            .await?;
        let v: serde_json::Value = serde_json::from_str(out.trim())
            .map_err(|e| AgentError::Host(format!("stats json: {e}")))?;
        let Some(row) = v.as_array().and_then(|a| a.first()) else {
            return Ok(None);
        };
        let (mem, mem_limit) = parse_pair(row["mem_usage"].as_str().unwrap_or(""));
        let (rx, tx) = parse_pair(row["net_io"].as_str().unwrap_or(""));
        Ok(Some(ContainerStats {
            container: name.to_string(),
            cpu_percent: row["cpu_percent"]
                .as_str()
                .and_then(|s| s.trim_end_matches('%').parse().ok())
                .unwrap_or(0.0),
            cpu_time_secs: parse_go_duration(row["cpu_time"].as_str().unwrap_or("")),
            mem_bytes: mem,
            mem_limit_bytes: mem_limit,
            net_rx_bytes: rx,
            net_tx_bytes: tx,
            pids: row["pids"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        }))
    }

    async fn container_health(&self, user: &UserRef, unit_stem: &str) -> Result<Option<String>> {
        validate_unit_stem(unit_stem)?;
        let label = format!("label=maurice.unit={unit_stem}");
        let out = self
            .run_as_user_with_stdin(
                user,
                &[
                    "podman",
                    "ps",
                    "--filter",
                    &label,
                    "--format",
                    "{{.Status}}",
                ],
                b"",
            )
            .await?;
        Ok(out.lines().next().and_then(parse_health_status))
    }

    async fn read_journal(
        &self,
        user: &UserRef,
        unit: &str,
        tail: u32,
        since_unix: Option<u64>,
        after_cursor: Option<&str>,
    ) -> Result<Vec<JournalLine>> {
        validate_unit_name(unit)?;
        let uid = user.uid.to_string();
        let n = tail.clamp(1, 5000).to_string();
        let since = since_unix.map(|t| format!("@{t}"));
        let uid_f = format!("_UID={uid}");
        let unit_f = format!("_SYSTEMD_USER_UNIT={unit}");
        let mut args = vec!["--no-pager", "-o", "json", "-n", &n, &uid_f, &unit_f];
        if let Some(s) = &since {
            args.push("--since");
            args.push(s);
        }
        if let Some(c) = after_cursor {
            if c.is_empty() || c.chars().any(char::is_whitespace) || c.starts_with('-') {
                return Err(AgentError::Refused("invalid journal cursor".into()));
            }
            args.push("--after-cursor");
            args.push(c);
        }
        let out = self.run("journalctl", &args).await?;
        let mut lines = Vec::new();
        for raw in out.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
                continue;
            };
            let msg = match &v["MESSAGE"] {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Array(bytes) => String::from_utf8_lossy(
                    &bytes
                        .iter()
                        .filter_map(|b| b.as_u64().map(|b| b as u8))
                        .collect::<Vec<_>>(),
                )
                .into_owned(),
                _ => String::new(),
            };
            lines.push(JournalLine {
                cursor: v["__CURSOR"].as_str().unwrap_or("").to_string(),
                realtime_usec: v["__REALTIME_TIMESTAMP"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                priority: v["PRIORITY"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(6),
                identifier: v["SYSLOG_IDENTIFIER"].as_str().unwrap_or("").to_string(),
                message: msg,
            });
        }
        Ok(lines)
    }

    async fn unit_status(&self, user: &UserRef, unit: &str) -> Result<UnitStatus> {
        validate_unit_name(unit)?;
        let out = self
            .user_systemctl(
                user,
                &[
                    "show",
                    "-p",
                    "ActiveState,SubState,ActiveEnterTimestamp,NRestarts",
                    unit,
                ],
            )
            .await?;
        let mut status = UnitStatus {
            unit: unit.into(),
            active_state: String::new(),
            sub_state: String::new(),
            since_unix: None,
            n_restarts: None,
        };
        for line in out.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "ActiveState" => status.active_state = v.into(),
                    "SubState" => status.sub_state = v.into(),
                    "ActiveEnterTimestamp" => status.since_unix = parse_systemd_timestamp(v),
                    "NRestarts" => status.n_restarts = v.parse().ok(),
                    _ => {}
                }
            }
        }
        Ok(status)
    }

    async fn write_user_file(&self, user: &UserRef, rel_path: &str, content: &str) -> Result<()> {
        crate::validate_user_rel_path(rel_path)?;
        let (gid, home) = self.home_of(user).await?;
        let path = home.join(rel_path);
        let dir = path.parent().expect("validated path has a parent");
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        std::os::unix::fs::chown(dir, Some(user.uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
        let tmp = dir.join(format!(
            ".{}.tmp",
            path.file_name().expect("file name").to_string_lossy()
        ));
        tokio::fs::write(&tmp, content)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        std::os::unix::fs::chown(&tmp, Some(user.uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tracing::info!(user = %user.name, file = %path.display(), "file written");
        Ok(())
    }

    async fn read_user_file(&self, user: &UserRef, rel_path: &str) -> Result<Option<String>> {
        crate::validate_user_rel_path(rel_path)?;
        let (_, home) = self.home_of(user).await?;
        match tokio::fs::read_to_string(home.join(rel_path)).await {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn podman_exec(&self, user: &UserRef, container: &str, args: &[&str]) -> Result<String> {
        crate::validate_container_name(container)?;
        let mut full = vec!["podman", "exec", container];
        full.extend_from_slice(args);
        self.run_as_user_with_stdin(user, &full, b"").await
    }

    async fn exec_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        stdin: &[u8],
        timeout: std::time::Duration,
    ) -> Result<ExecOutput> {
        crate::validate_exec_command(command)?;
        let Some(container) = self.running_container(user, unit_stem).await? else {
            return Err(AgentError::Refused(format!(
                "{unit_stem} has no running container"
            )));
        };
        crate::validate_container_name(&container)?;
        // `podman exec` applies the container's rlimits to the new process; one above
        // the caller's own hard limit fails (`setrlimit RLIMIT_MEMLOCK: Operation not
        // permitted`). Give the transient unit the container's memlock limit.
        let memlock = self.container_memlock(user, &container).await?;
        let secs = timeout.as_secs().max(1);
        // systemd stops the transient unit at the limit even if this process goes away;
        // the local timeout is a backstop a little later.
        let max = format!("RuntimeMaxSec={secs}");
        let mut args: Vec<&str> = vec!["podman", "exec"];
        if !stdin.is_empty() {
            args.push("-i");
        }
        // Everything after the container name is the command, flags included.
        args.push(&container);
        args.extend(command.iter().map(String::as_str));
        let started = std::time::Instant::now();
        let mut flags = vec!["-p", max.as_str()];
        if let Some(m) = &memlock {
            flags.extend(["-p", m.as_str()]);
        }
        let run = self.run_as_user_output(user, &flags, &args, stdin);
        let out = match tokio::time::timeout(std::time::Duration::from_secs(secs + 5), run).await {
            Ok(out) => out?,
            Err(_) => {
                return Ok(ExecOutput {
                    exit_code: -1,
                    timed_out: true,
                    ..Default::default()
                });
            }
        };
        let exit_code = out.status.code().unwrap_or(-1);
        let timed_out = exit_code != 0 && started.elapsed().as_secs() >= secs;
        let (stdout, t1) = cap(out.stdout);
        let (stderr, t2) = cap(out.stderr);
        tracing::info!(user = %user.name, unit_stem, exit_code, timed_out, "exec in service");
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out,
            truncated: t1 || t2,
        })
    }

    async fn spawn_in_service(
        &self,
        user: &UserRef,
        unit_stem: &str,
        command: &[String],
        max: std::time::Duration,
    ) -> Result<StreamingProcess> {
        crate::validate_exec_command(command)?;
        let Some(container) = self.running_container(user, unit_stem).await? else {
            return Err(AgentError::Refused(format!(
                "{unit_stem} has no running container"
            )));
        };
        crate::validate_container_name(&container)?;
        let memlock = self.container_memlock(user, &container).await?;
        let max = format!("RuntimeMaxSec={}", max.as_secs().max(1));
        let mut flags = vec!["-p", max.as_str()];
        if let Some(m) = &memlock {
            flags.extend(["-p", m.as_str()]);
        }
        let mut args: Vec<&str> = vec!["podman", "exec", "-i", &container];
        args.extend(command.iter().map(String::as_str));
        tracing::info!(user = %user.name, unit_stem, program = %command[0], "streaming exec in service");
        self.spawn_as_user(user, &flags, &args, true)
    }

    async fn spawn_helper(
        &self,
        user: &UserRef,
        run: &HelperRun,
        max: std::time::Duration,
    ) -> Result<StreamingProcess> {
        crate::validate_helper(run)?;
        let max = format!("RuntimeMaxSec={}", max.as_secs().max(1));
        let network = format!("--network={}", run.network);
        let env: Vec<String> = run.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let secrets: Vec<String> = run
            .secrets
            .iter()
            .map(|(name, target)| format!("{name},type=env,target={target}"))
            .collect();
        let mut args: Vec<&str> = vec![
            "podman",
            "run",
            "--rm",
            // No log driver: the bytes streamed through stdout (a dump on download)
            // must not be copied into the journal.
            "--log-driver=none",
            "--pull=missing",
            &network,
        ];
        if run.stdin {
            args.push("-i");
        }
        for e in &env {
            args.extend(["-e", e.as_str()]);
        }
        for s in &secrets {
            args.extend(["--secret", s.as_str()]);
        }
        args.push(&run.image);
        args.extend(run.args.iter().map(String::as_str));
        tracing::info!(user = %user.name, image = %run.image, args = ?run.args, "helper container");
        self.spawn_as_user(user, &["-p", max.as_str()], &args, run.stdin)
    }

    async fn start_scratch(&self, user: &UserRef, spec: &ScratchSpec) -> Result<()> {
        crate::validate_scratch(spec)?;
        // The container runs in the foreground of a transient user unit of its own: a
        // detached `podman run -d` inside a `systemd-run --wait` would be killed with
        // that unit's cgroup. Stopping the unit ends the container; `--rm` removes it
        // and its anonymous volumes.
        let machine = format!("{}@", user.name);
        let unit = format!("--unit={}", spec.name);
        let max = format!("RuntimeMaxSec={}", 24 * 3600);
        let label = format!("maurice.unit={}", spec.name);
        let env: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut args: Vec<&str> = vec![
            "--quiet",
            "--collect",
            "-M",
            &machine,
            "--user",
            &unit,
            "-p",
            &max,
            "podman",
            "run",
            "--rm",
            "--replace",
            "--name",
            &spec.name,
            "--label",
            &label,
            "--label",
            "maurice.scratch=true",
            "--network=none",
            "--pull=missing",
        ];
        for e in &env {
            args.extend(["-e", e.as_str()]);
        }
        args.push(&spec.image);
        self.run("systemd-run", &args).await?;
        tracing::info!(user = %user.name, name = %spec.name, "scratch container started");
        Ok(())
    }

    async fn remove_scratch(&self, user: &UserRef, name: &str) -> Result<()> {
        crate::validate_scratch_name(name)?;
        let unit = format!("{name}.service");
        // Absent when it already ended; the container is removed below either way.
        let _ = self.user_systemctl(user, &["stop", &unit]).await;
        self.run_as_user_with_stdin(
            user,
            &[
                "podman",
                "rm",
                "--force",
                "--volumes",
                "--ignore",
                "-t",
                "5",
                name,
            ],
            b"",
        )
        .await?;
        tracing::info!(user = %user.name, name, "scratch container removed");
        Ok(())
    }

    async fn write_user_systemd_unit(
        &self,
        user: &UserRef,
        file_name: &str,
        content: &str,
    ) -> Result<()> {
        crate::validate_user_systemd_unit(file_name)?;
        let (gid, dir) = self.user_unit_dir(user).await?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        let (_, home) = self.home_of(user).await?;
        chown_recursive(&home.join(".config/systemd"), user.uid, gid).await?;
        let path = dir.join(file_name);
        let tmp = dir.join(format!(".{file_name}.tmp"));
        tokio::fs::write(&tmp, content)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        std::os::unix::fs::chown(&tmp, Some(user.uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tracing::info!(user = %user.name, file = %path.display(), "user unit written");
        Ok(())
    }

    async fn remove_user_systemd_unit(&self, user: &UserRef, file_name: &str) -> Result<()> {
        crate::validate_user_systemd_unit(file_name)?;
        let path = self.user_unit_dir(user).await?.1.join(file_name);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(AgentError::NoSuchUnit(file_name.into()))
            }
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn read_user_systemd_unit(
        &self,
        user: &UserRef,
        file_name: &str,
    ) -> Result<Option<String>> {
        crate::validate_user_systemd_unit(file_name)?;
        let path = self.user_unit_dir(user).await?.1.join(file_name);
        match tokio::fs::read_to_string(&path).await {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn enable_timer(&self, user: &UserRef, timer: &str) -> Result<()> {
        crate::validate_timer_name(timer)?;
        self.user_systemctl(user, &["enable", "--now", timer])
            .await
            .map(drop)
    }

    async fn disable_timer(&self, user: &UserRef, timer: &str) -> Result<()> {
        crate::validate_timer_name(timer)?;
        self.user_systemctl(user, &["disable", "--now", timer])
            .await
            .map(drop)
    }

    async fn write_host_file(&self, path: &str, content: &str) -> Result<()> {
        crate::validate_host_path(path)?;
        let p = std::path::Path::new(path);
        let dir = p.parent().expect("validated path has a parent");
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        let tmp = dir.join(format!(
            ".{}.tmp",
            p.file_name().expect("file name").to_string_lossy()
        ));
        tokio::fs::write(&tmp, content)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tokio::fs::rename(&tmp, p)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        tracing::info!(file = %path, "host file written");
        Ok(())
    }

    async fn read_host_file(&self, path: &str) -> Result<Option<String>> {
        crate::validate_host_path(path)?;
        match tokio::fs::read_to_string(path).await {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AgentError::Host(e.to_string())),
        }
    }

    async fn podman_exec_root(&self, container: &str, args: &[&str]) -> Result<String> {
        crate::validate_container_name(container)?;
        let mut full = vec!["exec", container];
        full.extend_from_slice(args);
        self.run("podman", &full).await
    }
}

/// Keep at most [`EXEC_OUTPUT_LIMIT`] bytes; tells whether anything was dropped.
fn cap(mut v: Vec<u8>) -> (Vec<u8>, bool) {
    let over = v.len() > EXEC_OUTPUT_LIMIT;
    v.truncate(EXEC_OUTPUT_LIMIT);
    (v, over)
}

/// Create directories under a home (as root) owned by the user, without walking
/// what is inside them: a mirror can hold many thousands of objects.
async fn ensure_user_dirs(home: &Path, uid: u32, gid: u32, rels: &[&str]) -> Result<()> {
    for rel in rels {
        let p = home.join(rel);
        tokio::fs::create_dir_all(&p)
            .await
            .map_err(|e| AgentError::Host(e.to_string()))?;
        std::os::unix::fs::chown(&p, Some(uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
    }
    Ok(())
}

async fn chown_recursive(root: &Path, uid: u32, gid: u32) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        std::os::unix::fs::chown(&p, Some(uid), Some(gid))
            .map_err(|e| AgentError::Host(e.to_string()))?;
        if p.is_dir() {
            let mut rd = tokio::fs::read_dir(&p)
                .await
                .map_err(|e| AgentError::Host(e.to_string()))?;
            while let Some(entry) = rd
                .next_entry()
                .await
                .map_err(|e| AgentError::Host(e.to_string()))?
            {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

/// systemd prints `Thu 2026-10-23 08:55:07 UTC`; we only need a rough epoch, so use `date` semantics lazily.
fn parse_systemd_timestamp(v: &str) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    // Keep it dependency-free: "DOW YYYY-MM-DD HH:MM:SS TZ"
    let mut it = v.split_whitespace();
    let _dow = it.next()?;
    let date = it.next()?;
    let time = it.next()?;
    let (y, m, d) = {
        let mut p = date.split('-');
        (
            p.next()?.parse::<i64>().ok()?,
            p.next()?.parse::<i64>().ok()?,
            p.next()?.parse::<i64>().ok()?,
        )
    };
    let (hh, mm, ss) = {
        let mut p = time.split(':');
        (
            p.next()?.parse::<i64>().ok()?,
            p.next()?.parse::<i64>().ok()?,
            p.next()?.parse::<i64>().ok()?,
        )
    };
    // days from civil (Howard Hinnant's algorithm)
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hh * 3600 + mm * 60 + ss).max(0) as u64)
}

fn unsafe_geteuid() -> u32 {
    // Reading /proc is the dependency-free way to learn our uid without libc bindings.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|u| u.parse().ok())
        })
        .unwrap_or(u32::MAX)
}

/// `LimitMEMLOCK=soft:hard` from `podman inspect` ulimits (`RLIMIT_MEMLOCK=-1:-1 …`);
/// `-1` is unlimited.
fn memlock_property(ulimits: &str) -> Option<String> {
    let v = ulimits
        .split_whitespace()
        .find_map(|u| u.strip_prefix("RLIMIT_MEMLOCK="))?;
    let (soft, hard) = v.split_once(':')?;
    let limit = |x: &str| -> Option<String> {
        if x == "-1" || x == u64::MAX.to_string() {
            return Some("infinity".into());
        }
        x.parse::<u64>().ok().map(|n| n.to_string())
    };
    Some(format!("LimitMEMLOCK={}:{}", limit(soft)?, limit(hard)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memlock_limit_for_exec() {
        assert_eq!(
            memlock_property("RLIMIT_MEMLOCK=-1:-1 RLIMIT_NOFILE=524288:524288 ").as_deref(),
            Some("LimitMEMLOCK=infinity:infinity")
        );
        assert_eq!(
            memlock_property("RLIMIT_MEMLOCK=65536:18446744073709551615").as_deref(),
            Some("LimitMEMLOCK=65536:infinity")
        );
        assert_eq!(memlock_property("RLIMIT_NOFILE=524288:524288 "), None);
        assert_eq!(memlock_property("RLIMIT_MEMLOCK=x:1"), None);
    }

    #[test]
    fn user_names() {
        assert!(validate_user_name("ws-shop").is_ok());
        assert!(validate_user_name("ws-shop-2").is_ok());
        assert!(validate_user_name("shop").is_err());
        assert!(validate_user_name("ws-").is_err());
        assert!(validate_user_name("ws-Shop").is_err());
        assert!(validate_user_name("ws-a b").is_err());
        assert!(validate_user_name("ws-../x").is_err());
    }

    #[test]
    fn unit_file_names() {
        assert!(validate_unit_file_name("web.container").is_ok());
        assert!(validate_unit_file_name("shop-net.network").is_ok());
        assert!(validate_unit_file_name("../web.container").is_err());
        assert!(validate_unit_file_name("web.service").is_err());
        assert!(validate_unit_file_name(".hidden.container").is_err());
    }

    #[test]
    fn unit_names() {
        assert!(validate_unit_name("postgres.service").is_ok());
        assert!(validate_unit_name("web@a1b2.service").is_ok());
        assert!(validate_unit_name("postgres").is_err());
        assert!(validate_unit_name("x; rm -rf /.service").is_err());
    }

    #[test]
    fn go_durations() {
        assert!((parse_go_duration("14.025ms") - 0.014025).abs() < 1e-9);
        assert!((parse_go_duration("1m2.5s") - 62.5).abs() < 1e-9);
        assert!((parse_go_duration("1h0m0s") - 3600.0).abs() < 1e-9);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4.755MB"), 4_755_000);
        assert_eq!(parse_size("198B"), 198);
        assert_eq!(parse_pair("4.755MB / 8.322GB"), (4_755_000, 8_322_000_000));
    }

    #[test]
    fn health_status() {
        assert_eq!(
            parse_health_status("Up 3 minutes (healthy)").as_deref(),
            Some("healthy")
        );
        assert_eq!(
            parse_health_status("Up 2 seconds (starting)").as_deref(),
            Some("starting")
        );
        assert_eq!(
            parse_health_status("Up 1 hour (unhealthy)").as_deref(),
            Some("unhealthy")
        );
        assert_eq!(parse_health_status("Up 3 minutes"), None);
        assert_eq!(parse_health_status(""), None);
    }

    #[test]
    fn systemd_timestamp() {
        assert_eq!(
            parse_systemd_timestamp("Thu 2026-10-23 08:55:07 UTC"),
            Some(1_792_745_707)
        );
        assert_eq!(parse_systemd_timestamp(""), None);
    }
}
