//! The project git mirror (design note §3.2, S1): one bare partial clone per project in
//! the workspace user's home, `~/.cache/maurice/git/<project>.git`, made with
//! `--filter=blob:none`. It holds every commit and tree but only the blobs a build
//! needed, so resolving refs, listing trees and diffing names cost no file contents.
//! A server without filter support makes git print a warning and clone everything,
//! which is slower but otherwise the same. Git still records the clone as partial
//! (`remote.origin.promisor`, `remote.origin.partialclonefilter` and a `.promisor`
//! marker next to the pack), so every later fetch would ask for the filter again and
//! warn, and `gc` would keep the cloned pack apart as a promisor pack. A clone that
//! turned out complete is therefore turned into a plain mirror right after cloning.
//!
//! Every command is a fixed `git` invocation with validated arguments. How a command
//! runs is up to the [`GitExec`]: the host agent runs it as the workspace user, tests
//! run it directly.

use crate::{AgentError, Result};
use async_trait::async_trait;
use std::path::Path;

/// Runs fixed programs for the mirror.
#[async_trait]
pub trait GitExec: Send + Sync {
    /// `git` with `args` and extra `KEY=value` environment entries, feeding `stdin`;
    /// stdout on success.
    async fn git(&self, env: &[String], args: &[&str], stdin: &[u8]) -> Result<Vec<u8>>;
    /// Another fixed program (`rm`, `mkdir`, `tar`, `mv`), as the same user.
    async fn run(&self, program: &str, args: &[&str]) -> Result<()>;
}

/// One file of a tree, as `git ls-tree -r` lists it.
pub use maurice_core::build_input::TreeEntry;

/// A project's mirror on disk and the environment its git commands need (deploy key).
pub struct Mirror<'a> {
    exec: Box<dyn GitExec + 'a>,
    dir: String,
    env: Vec<String>,
}

fn host(e: impl std::fmt::Display) -> AgentError {
    AgentError::Host(e.to_string())
}

/// Mirror and checkout names: one path component, `[A-Za-z0-9_-]`.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid name '{name}'")))
    }
}

/// Clone URLs: no leading dash, no whitespace or control characters.
pub fn validate_url(url: &str) -> Result<()> {
    if url.is_empty()
        || url.starts_with('-')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AgentError::Refused("invalid repository url".into()));
    }
    Ok(())
}

/// A full commit id: 40 (sha1) or 64 (sha256) lowercase hex characters.
pub fn validate_sha(sha: &str) -> Result<()> {
    let ok =
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid commit id '{sha}'")))
    }
}

/// A branch, tag or commit to resolve: no option look-alikes, ranges or path syntax.
pub fn validate_rev(rev: &str) -> Result<()> {
    let ok = !rev.is_empty()
        && rev.len() <= 255
        && !rev.starts_with('-')
        && !rev.contains("..")
        && !rev.contains("@{")
        && rev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'));
    if ok {
        Ok(())
    } else {
        Err(AgentError::Refused(format!("invalid git ref '{rev}'")))
    }
}

/// Paths inside a repository: relative, no parent traversal, no leading dash.
pub fn validate_rel_path(p: &str) -> Result<()> {
    let ok = !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('-')
        && !p.contains('\0')
        && !Path::new(p)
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

/// Pathspecs for diffs and logs: `:(glob)` or `:(literal)` magic followed by a valid path.
pub fn validate_pathspec(p: &str) -> Result<()> {
    let path = p
        .strip_prefix(":(glob)")
        .or_else(|| p.strip_prefix(":(literal)"))
        .ok_or_else(|| {
            AgentError::Refused(format!("pathspec '{p}' needs :(glob) or :(literal)"))
        })?;
    validate_rel_path(path)
}

fn is_hex_sha(s: &str) -> bool {
    validate_sha(s).is_ok()
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

/// `git ls-tree -r -z` output → entries (blobs and submodule commits).
pub fn parse_ls_tree(out: &[u8]) -> Vec<TreeEntry> {
    out.split(|&b| b == 0)
        .filter(|r| !r.is_empty())
        .filter_map(|rec| {
            let rec = String::from_utf8_lossy(rec);
            let (meta, path) = rec.split_once('\t')?;
            let mut it = meta.split(' ');
            let (_mode, _kind, oid) = (it.next()?, it.next()?, it.next()?);
            Some(TreeEntry {
                path: path.to_string(),
                oid: oid.to_string(),
            })
        })
        .collect()
}

impl<'a> Mirror<'a> {
    /// `dir` is the bare repository's absolute path; `env` goes to every git command
    /// (`GIT_SSH_COMMAND` for a deploy key, `GIT_TERMINAL_PROMPT=0`).
    pub fn new(exec: impl GitExec + 'a, dir: impl Into<String>, env: Vec<String>) -> Self {
        Self {
            exec: Box::new(exec),
            dir: dir.into(),
            env,
        }
    }

    pub fn dir(&self) -> &str {
        &self.dir
    }

    async fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.git_in(args, b"").await
    }

    async fn git_in(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
        let mut full = vec!["-C", self.dir.as_str()];
        full.extend_from_slice(args);
        self.exec.git(&self.env, &full, stdin).await
    }

    fn exists(&self) -> bool {
        Path::new(&self.dir).join("HEAD").is_file()
    }

    /// Create the mirror on first use, then bring every branch and tag up to date
    /// with `url` (which may have changed since the clone).
    pub async fn fetch(&self, url: &str) -> Result<()> {
        validate_url(url)?;
        if !self.exists() {
            // Clone next to the final place and move it there, so a failed clone never
            // leaves a half-made mirror behind.
            let tmp = format!("{}.tmp", self.dir);
            let parent = Path::new(&self.dir)
                .parent()
                .ok_or_else(|| AgentError::Refused("mirror path has no parent".into()))?
                .to_string_lossy()
                .into_owned();
            self.exec.run("mkdir", &["-p", &parent]).await?;
            self.exec.run("rm", &["-rf", &tmp]).await?;
            self.exec
                .git(
                    &self.env,
                    &[
                        "clone",
                        "--bare",
                        "--quiet",
                        "--filter=blob:none",
                        "--",
                        url,
                        &tmp,
                    ],
                    b"",
                )
                .await?;
            self.drop_promisor_if_complete(&tmp).await?;
            self.exec.run("mv", &["-T", &tmp, &self.dir]).await?;
            return Ok(());
        }
        self.git(&["remote", "set-url", "origin", url]).await?;
        self.git(&[
            "fetch",
            "--quiet",
            "--prune",
            "--force",
            "origin",
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ])
        .await?;
        Ok(())
    }

    /// After a `--filter=blob:none` clone into `dir`: when the server ignored the
    /// filter, nothing is missing, and the partial-clone settings git wrote anyway are
    /// removed. Only right after the clone is "nothing missing" proof of that; later a
    /// real partial clone may hold every blob of what it exported so far.
    async fn drop_promisor_if_complete(&self, dir: &str) -> Result<()> {
        let missing = self
            .exec
            .git(
                &self.env,
                &[
                    "-C",
                    dir,
                    "rev-list",
                    "--objects",
                    "--all",
                    "--missing=print",
                ],
                b"",
            )
            .await?;
        if missing.split(|&b| b == b'\n').any(|l| l.starts_with(b"?")) {
            return Ok(());
        }
        for key in ["remote.origin.promisor", "remote.origin.partialclonefilter"] {
            // Exit 5: the key is not set (older git writes only one of them).
            let _ = self
                .exec
                .git(&self.env, &["-C", dir, "config", "--unset", key], b"")
                .await;
        }
        let pack_dir = Path::new(dir).join("objects/pack");
        if let Ok(entries) = std::fs::read_dir(&pack_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "promisor") {
                    self.exec.run("rm", &["-f", &p.to_string_lossy()]).await?;
                }
            }
        }
        Ok(())
    }

    /// The full commit id `rev` (branch, tag, or commit) points at. A full commit id
    /// that no branch or tag reaches is fetched by id once.
    pub async fn resolve(&self, rev: &str) -> Result<String> {
        validate_rev(rev)?;
        let peeled = format!("{rev}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            peeled.as_str(),
        ];
        match self.git(&args).await {
            Ok(out) => Ok(text(out)),
            Err(e) if is_hex_sha(rev) => {
                self.git(&["fetch", "--quiet", "origin", rev])
                    .await
                    .map_err(|_| e)?;
                Ok(text(self.git(&args).await?))
            }
            Err(_) => Err(AgentError::Refused(format!(
                "'{rev}' is not a branch, tag or commit of the repository"
            ))),
        }
    }

    /// Every file of the commit's tree with its object id; reads no blob.
    pub async fn ls_tree(&self, sha: &str) -> Result<Vec<TreeEntry>> {
        validate_sha(sha)?;
        let out = self
            .git(&["ls-tree", "-r", "-z", "--full-tree", sha])
            .await?;
        Ok(parse_ls_tree(&out))
    }

    /// Names of files that differ between two commits, limited to `pathspecs`
    /// (empty = everything). Reads no blob.
    pub async fn diff_names(
        &self,
        from: &str,
        to: &str,
        pathspecs: &[String],
    ) -> Result<Vec<String>> {
        validate_sha(from)?;
        validate_sha(to)?;
        for p in pathspecs {
            validate_pathspec(p)?;
        }
        let mut args = vec!["diff", "--name-only", "-z", from, to, "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        let out = self.git(&args).await?;
        Ok(out
            .split(|&b| b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect())
    }

    /// The newest commit at or before `sha` that touched `pathspecs`.
    pub async fn last_commit(&self, sha: &str, pathspecs: &[String]) -> Result<Option<String>> {
        validate_sha(sha)?;
        for p in pathspecs {
            validate_pathspec(p)?;
        }
        let mut args = vec!["log", "-1", "--format=%H", sha, "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        let out = text(self.git(&args).await?);
        Ok((!out.is_empty()).then_some(out))
    }

    /// Contents of one file at a commit (fetches that blob if the mirror lacks it).
    pub async fn show(&self, sha: &str, path: &str) -> Result<Vec<u8>> {
        validate_sha(sha)?;
        validate_rel_path(path)?;
        let spec = format!("{sha}:{path}");
        self.git(&["cat-file", "blob", &spec]).await
    }

    /// Write the tree of `sha` into `dest` (replaced), like a checkout without `.git`.
    /// Missing blobs are fetched in one batch first; older git versions would otherwise
    /// fetch them one at a time during `git archive`.
    pub async fn export(&self, sha: &str, dest: &str) -> Result<()> {
        validate_sha(sha)?;
        if !Path::new(dest).is_absolute() || dest.contains("..") {
            return Err(AgentError::Refused(format!("invalid export path '{dest}'")));
        }
        let listing = self
            .git(&["rev-list", "--objects", "--no-walk", "--missing=print", sha])
            .await?;
        let missing: String = String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|l| l.strip_prefix('?'))
            .map(|oid| format!("{oid}\n"))
            .collect();
        if !missing.is_empty() {
            // What git itself runs to fill a partial clone (promisor-remote.c).
            self.git_in(
                &[
                    "-c",
                    "fetch.negotiationAlgorithm=noop",
                    "fetch",
                    "--quiet",
                    "origin",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--recurse-submodules=no",
                    "--filter=blob:none",
                    "--stdin",
                ],
                missing.as_bytes(),
            )
            .await?;
        }
        let tar = format!("{dest}.tar");
        self.exec.run("rm", &["-rf", dest]).await?;
        self.exec.run("mkdir", &["-p", dest]).await?;
        self.git(&["archive", "--format=tar", "-o", &tar, sha])
            .await?;
        let r = self.exec.run("tar", &["-xf", &tar, "-C", dest]).await;
        self.exec.run("rm", &["-f", &tar]).await?;
        r
    }
}

/// Runs git and friends directly as the current user; for tests and local tools.
pub struct LocalExec;

#[async_trait]
impl GitExec for LocalExec {
    async fn git(&self, env: &[String], args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
        use tokio::io::AsyncWriteExt;
        let mut cmd = tokio::process::Command::new("git");
        cmd.args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for e in env {
            if let Some((k, v)) = e.split_once('=') {
                cmd.env(k, v);
            }
        }
        let mut child = cmd.spawn().map_err(host)?;
        if let Some(mut si) = child.stdin.take() {
            si.write_all(stdin).await.map_err(host)?;
        }
        let out = child.wait_with_output().await.map_err(host)?;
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
        let out = tokio::process::Command::new(program)
            .args(args)
            .output()
            .await
            .map_err(host)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(AgentError::Host(format!(
                "{program} {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch directory removed on drop.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "maurice-git-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self, rel: &str) -> String {
            self.0.join(rel).to_string_lossy().into_owned()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn sh(dir: &str, args: &[&str]) -> String {
        let env = [
            "GIT_AUTHOR_NAME=t".to_string(),
            "GIT_AUTHOR_EMAIL=t@example.invalid".into(),
            "GIT_COMMITTER_NAME=t".into(),
            "GIT_COMMITTER_EMAIL=t@example.invalid".into(),
        ];
        let mut full = vec!["-C", dir];
        full.extend_from_slice(args);
        text(LocalExec.git(&env, &full, b"").await.unwrap())
    }

    fn write(root: &str, rel: &str, content: &str) {
        let p = Path::new(root).join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// A synthetic monorepo pushed to a bare "server" repository; returns
    /// (work tree, server url, first commit, second commit).
    async fn server(s: &Scratch, allow_filter: bool) -> (String, String, String, String) {
        let work = s.path("work");
        let srv = s.path("server.git");
        std::fs::create_dir_all(&work).unwrap();
        sh(&work, &["init", "-q", "-b", "main"]).await;
        write(&work, "services/api/main.ts", "api v1\n");
        write(&work, "services/worker/main.ts", "worker v1\n");
        write(&work, "docker/app.Dockerfile", "FROM scratch\n");
        write(&work, "README.md", "readme\n");
        sh(&work, &["add", "."]).await;
        sh(&work, &["commit", "-qm", "one"]).await;
        let one = sh(&work, &["rev-parse", "HEAD"]).await;
        write(&work, "services/worker/main.ts", "worker v2\n");
        sh(&work, &["commit", "-qam", "two"]).await;
        let two = sh(&work, &["rev-parse", "HEAD"]).await;
        sh(&work, &["tag", "v2"]).await;
        LocalExec
            .git(&[], &["clone", "-q", "--bare", &work, &srv], b"")
            .await
            .unwrap();
        if allow_filter {
            sh(&srv, &["config", "uploadpack.allowFilter", "true"]).await;
            sh(&srv, &["config", "uploadpack.allowAnySHA1InWant", "true"]).await;
        }
        (work, format!("file://{srv}"), one, two)
    }

    /// `remote.origin.promisor`, `remote.origin.partialclonefilter` and the number of
    /// `.promisor` pack markers of a mirror.
    async fn promisor_settings(dir: &str) -> (Option<String>, Option<String>, usize) {
        let get = |key: &'static str| async move {
            LocalExec
                .git(&[], &["-C", dir, "config", "--get", key], b"")
                .await
                .ok()
                .map(text)
        };
        let markers = std::fs::read_dir(Path::new(dir).join("objects/pack"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "promisor"))
            .count();
        (
            get("remote.origin.promisor").await,
            get("remote.origin.partialclonefilter").await,
            markers,
        )
    }

    async fn missing_blobs(dir: &str, sha: &str) -> usize {
        let out = LocalExec
            .git(
                &[],
                &[
                    "-C",
                    dir,
                    "rev-list",
                    "--objects",
                    "--no-walk",
                    "--missing=print",
                    sha,
                ],
                b"",
            )
            .await
            .unwrap();
        String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| l.starts_with('?'))
            .count()
    }

    #[tokio::test]
    async fn partial_mirror_resolves_lists_and_exports() {
        let s = Scratch::new("partial");
        let (work, url, one, two) = server(&s, true).await;
        let m = Mirror::new(LocalExec, s.path("git/proj.git"), vec![]);
        m.fetch(&url).await.unwrap();
        assert!(Path::new(&s.path("git/proj.git/HEAD")).is_file());
        assert!(!Path::new(&s.path("git/proj.git.tmp")).exists());

        // Ref → sha pinning: branch, tag, short and full ids all resolve to the commit.
        assert_eq!(m.resolve("main").await.unwrap(), two);
        assert_eq!(m.resolve("v2").await.unwrap(), two);
        assert_eq!(m.resolve(&one[..12]).await.unwrap(), one);
        assert_eq!(m.resolve(&one).await.unwrap(), one);
        assert!(m.resolve("nope").await.is_err());
        assert!(m.resolve("--upload-pack=x").await.is_err());
        assert!(m.resolve("main..v2").await.is_err());

        // A blob-less clone: the tree is there, the blobs are not, and git knows
        // where to fetch them from.
        assert_eq!(missing_blobs(m.dir(), &two).await, 4);
        let (promisor, filter, _) = promisor_settings(m.dir()).await;
        assert_eq!(promisor.as_deref(), Some("true"));
        assert_eq!(filter.as_deref(), Some("blob:none"));
        let tree = m.ls_tree(&two).await.unwrap();
        let paths: Vec<&str> = tree.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "README.md",
                "docker/app.Dockerfile",
                "services/api/main.ts",
                "services/worker/main.ts"
            ]
        );
        assert_eq!(
            missing_blobs(m.dir(), &two).await,
            4,
            "ls-tree reads no blob"
        );

        let changed = m.diff_names(&one, &two, &[]).await.unwrap();
        assert_eq!(changed, ["services/worker/main.ts"]);
        let api_only = m
            .diff_names(&one, &two, &[":(glob)services/api/**".into()])
            .await
            .unwrap();
        assert!(api_only.is_empty());
        assert_eq!(
            m.last_commit(&two, &[":(glob)services/api/**".into()])
                .await
                .unwrap(),
            Some(one.clone()),
            "the api's inputs last changed in the first commit"
        );
        assert_eq!(
            m.last_commit(&two, &[":(glob)services/worker".into()])
                .await
                .unwrap(),
            Some(two.clone())
        );
        assert!(
            m.diff_names(&one, &two, &["services".into()])
                .await
                .is_err(),
            "needs magic"
        );

        assert_eq!(
            m.show(&one, "services/worker/main.ts").await.unwrap(),
            b"worker v1\n"
        );

        // Export at the pinned first commit, although main has moved on.
        let dest = s.path("builds/api");
        m.export(&one, &dest).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{dest}/services/worker/main.ts")).unwrap(),
            "worker v1\n"
        );
        assert!(!Path::new(&format!("{dest}/.git")).exists());
        assert!(!Path::new(&format!("{dest}.tar")).exists());
        // Export replaces what was there.
        write(&dest, "leftover.txt", "x");
        m.export(&two, &dest).await.unwrap();
        assert!(!Path::new(&format!("{dest}/leftover.txt")).exists());
        assert_eq!(
            std::fs::read_to_string(format!("{dest}/services/worker/main.ts")).unwrap(),
            "worker v2\n"
        );
        assert_eq!(missing_blobs(m.dir(), &two).await, 0);

        // A new commit upstream arrives with the next fetch.
        write(&work, "services/api/main.ts", "api v3\n");
        sh(&work, &["commit", "-qam", "three"]).await;
        let three = sh(&work, &["rev-parse", "HEAD"]).await;
        let srv = url.trim_start_matches("file://").to_string();
        sh(&work, &["push", "-q", &srv, "main"]).await;
        assert_eq!(m.resolve("main").await.unwrap(), two, "not fetched yet");
        m.fetch(&url).await.unwrap();
        assert_eq!(m.resolve("main").await.unwrap(), three);
    }

    #[tokio::test]
    async fn server_without_filter_support_falls_back_to_a_full_clone() {
        let s = Scratch::new("nofilter");
        let (_work, url, one, two) = server(&s, false).await;
        let m = Mirror::new(LocalExec, s.path("git/proj.git"), vec![]);
        m.fetch(&url).await.unwrap();
        assert_eq!(m.resolve("main").await.unwrap(), two);
        assert_eq!(
            missing_blobs(m.dir(), &two).await,
            0,
            "everything was cloned"
        );
        // Git marks even this clone as partial; a complete mirror must not say so.
        assert_eq!(promisor_settings(m.dir()).await, (None, None, 0));
        let dest = s.path("builds/x");
        m.export(&one, &dest).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{dest}/services/api/main.ts")).unwrap(),
            "api v1\n"
        );
        m.fetch(&url).await.unwrap();
    }

    #[tokio::test]
    async fn failed_clone_leaves_no_mirror() {
        let s = Scratch::new("fail");
        let m = Mirror::new(LocalExec, s.path("git/proj.git"), vec![]);
        let url = format!("file://{}", s.path("does-not-exist.git"));
        assert!(m.fetch(&url).await.is_err());
        assert!(!Path::new(&s.path("git/proj.git")).exists());
        assert!(m.fetch("-oProxyCommand=x").await.is_err());
    }

    #[test]
    fn argument_checks() {
        assert!(validate_sha(&"a".repeat(40)).is_ok());
        assert!(validate_sha(&"a".repeat(64)).is_ok());
        assert!(validate_sha("abc").is_err());
        assert!(validate_sha(&"A".repeat(40)).is_err());
        assert!(validate_rev("release/1.2").is_ok());
        assert!(validate_rev("v1.0.0").is_ok());
        for bad in ["", "-x", "a..b", "a b", "HEAD@{1}", "a:b", "a\nb"] {
            assert!(validate_rev(bad).is_err(), "{bad:?}");
        }
        assert!(validate_pathspec(":(glob)services/**").is_ok());
        assert!(validate_pathspec(":(literal)deploy/x").is_ok());
        assert!(validate_pathspec(":(glob)../x").is_err());
        assert!(validate_pathspec("x").is_err());
        assert!(validate_name("proj-1").is_ok());
        assert!(validate_name("../x").is_err());
    }

    #[test]
    fn ls_tree_parsing() {
        let out = b"100644 blob aaaa\tREADME.md\x00160000 commit bbbb\tvendor/lib\x00100644 blob cccc\tdir/with space.txt\x00";
        let t = parse_ls_tree(out);
        assert_eq!(t.len(), 3);
        assert_eq!(t[1].path, "vendor/lib");
        assert_eq!(t[1].oid, "bbbb");
        assert_eq!(t[2].path, "dir/with space.txt");
    }
}
