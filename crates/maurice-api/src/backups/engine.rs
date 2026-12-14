//! The byte-moving half of backups (ADR-013): PostgreSQL tools run inside the
//! service's container, rclone runs in a helper container, and the panel sits in the
//! middle of the pipe, hashing and counting what goes through. Nothing is written to
//! disk on the host; the dump goes from `pg_dump`'s stdout to rclone's stdin.

use maurice_agent::{
    Agent, ByteSink, ByteSource, ExitInfo, HelperRun, RCLONE_IMAGE, StreamingProcess, UserRef,
};
use maurice_core::backup::TableCount;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Upper bound systemd puts on any one streamed process.
pub(crate) const STREAM_MAX: Duration = Duration::from_secs(24 * 3600);
/// Largest manifest the panel reads back.
const MANIFEST_LIMIT: usize = 32 * 1024 * 1024;

// ---------------------------------------------------------------------------
// S3 through rclone
// ---------------------------------------------------------------------------

/// A target as rclone sees it: configured entirely through the environment of the
/// helper container (remote `t`), credentials from podman secrets.
#[derive(Debug, Clone)]
pub(crate) struct S3 {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// Podman secret names holding the access key id and the secret key.
    pub key_id_secret: String,
    pub secret_key_secret: String,
    /// Network the helper joins: the service's environment network, so endpoints
    /// inside the workspace resolve by name and the internet is reachable as usual.
    pub network: String,
}

/// Podman secret names a target's credentials are pushed under, per workspace user.
pub(crate) fn credential_secret_names(target: &str) -> (String, String) {
    (
        format!("mrk-backup-{target}-key-id"),
        format!("mrk-backup-{target}-secret"),
    )
}

impl S3 {
    fn helper(&self, args: Vec<String>, stdin: bool) -> HelperRun {
        let mut env: Vec<(String, String)> = vec![
            ("RCLONE_CONFIG_T_TYPE".into(), "s3".into()),
            ("RCLONE_CONFIG_T_PROVIDER".into(), "Other".into()),
            ("RCLONE_CONFIG_T_ENDPOINT".into(), self.endpoint.clone()),
            ("RCLONE_CONFIG_T_ENV_AUTH".into(), "false".into()),
            // Buckets are created by their owner; scoped keys often cannot create them.
            ("RCLONE_CONFIG_T_NO_CHECK_BUCKET".into(), "true".into()),
            // 32 MiB parts: streams of unknown size up to ~320 GB (10 000 parts).
            ("RCLONE_CONFIG_T_CHUNK_SIZE".into(), "32M".into()),
        ];
        if !self.region.is_empty() {
            env.push(("RCLONE_CONFIG_T_REGION".into(), self.region.clone()));
        }
        let mut all = vec!["--config".to_string(), "/dev/null".into(), "-q".into()];
        all.extend(args);
        HelperRun {
            image: RCLONE_IMAGE.into(),
            network: self.network.clone(),
            env,
            secrets: vec![
                (
                    self.key_id_secret.clone(),
                    "RCLONE_CONFIG_T_ACCESS_KEY_ID".into(),
                ),
                (
                    self.secret_key_secret.clone(),
                    "RCLONE_CONFIG_T_SECRET_ACCESS_KEY".into(),
                ),
            ],
            args: all,
            stdin,
        }
    }

    fn path(&self, key: &str) -> String {
        format!("t:{}/{key}", self.bucket)
    }

    /// An upload of whatever is written to the returned process's stdin.
    pub async fn upload(
        &self,
        agent: &dyn Agent,
        user: &UserRef,
        key: &str,
    ) -> anyhow::Result<StreamingProcess> {
        Ok(agent
            .spawn_helper(
                user,
                &self.helper(vec!["rcat".into(), self.path(key)], true),
                STREAM_MAX,
            )
            .await?)
    }

    /// A download: the object's bytes on the returned process's stdout.
    pub async fn download(
        &self,
        agent: &dyn Agent,
        user: &UserRef,
        key: &str,
    ) -> anyhow::Result<StreamingProcess> {
        Ok(agent
            .spawn_helper(
                user,
                &self.helper(vec!["cat".into(), self.path(key)], false),
                STREAM_MAX,
            )
            .await?)
    }

    pub async fn put_bytes(
        &self,
        agent: &dyn Agent,
        user: &UserRef,
        key: &str,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        let p = self.upload(agent, user, key).await?;
        let (_, exit) = run_collect(p, bytes, 64 * 1024).await?;
        anyhow::ensure!(
            exit.success(),
            "upload of {key} failed: {}",
            last_line(&exit.stderr)
        );
        Ok(())
    }

    pub async fn get_bytes(
        &self,
        agent: &dyn Agent,
        user: &UserRef,
        key: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let p = self.download(agent, user, key).await?;
        let (out, exit) = run_collect(p, b"", MANIFEST_LIMIT).await?;
        anyhow::ensure!(
            exit.success(),
            "download of {key} failed: {}",
            last_line(&exit.stderr)
        );
        Ok(out)
    }

    /// Size of an object as the store reports it.
    pub async fn size(&self, agent: &dyn Agent, user: &UserRef, key: &str) -> anyhow::Result<u64> {
        let p = agent
            .spawn_helper(
                user,
                &self.helper(
                    vec!["lsjson".into(), "--stat".into(), self.path(key)],
                    false,
                ),
                Duration::from_secs(300),
            )
            .await?;
        let (out, exit) = run_collect(p, b"", 1024 * 1024).await?;
        anyhow::ensure!(
            exit.success(),
            "stat of {key} failed: {}",
            last_line(&exit.stderr)
        );
        parse_stat_size(&out)
    }

    /// A cheap reachability check: list one level under `prefix` (the bucket root when
    /// empty) with few retries and short timeouts. Creates nothing.
    pub async fn check(
        &self,
        agent: &dyn Agent,
        user: &UserRef,
        prefix: &str,
    ) -> anyhow::Result<Result<(), TargetProblem>> {
        let path = if prefix.is_empty() {
            format!("t:{}", self.bucket)
        } else {
            self.path(prefix.trim_matches('/'))
        };
        let args = [
            "lsf",
            "--max-depth",
            "1",
            "--retries",
            "1",
            "--low-level-retries",
            "1",
            "--contimeout",
            "10s",
            "--timeout",
            "30s",
        ]
        .into_iter()
        .map(String::from)
        .chain([path])
        .collect();
        let p = agent
            .spawn_helper(user, &self.helper(args, false), Duration::from_secs(120))
            .await?;
        let (_, exit) = run_collect(p, b"", 64 * 1024).await?;
        Ok(if exit.success() {
            Ok(())
        } else {
            Err(classify_check_error(&exit.stderr))
        })
    }

    pub async fn delete(&self, agent: &dyn Agent, user: &UserRef, key: &str) -> anyhow::Result<()> {
        let p = agent
            .spawn_helper(
                user,
                &self.helper(vec!["deletefile".into(), self.path(key)], false),
                Duration::from_secs(300),
            )
            .await?;
        let (_, exit) = run_collect(p, b"", 64 * 1024).await?;
        anyhow::ensure!(
            exit.success(),
            "delete of {key} failed: {}",
            last_line(&exit.stderr)
        );
        Ok(())
    }
}

/// Why a target failed its check, from rclone's error output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetProblem {
    NoSuchBucket(String),
    Credentials(String),
    Unreachable(String),
    Other(String),
}

impl TargetProblem {
    /// The message for a target `bucket` at `endpoint`.
    pub fn message(&self, endpoint: &str, bucket: &str) -> String {
        match self {
            TargetProblem::NoSuchBucket(e) => format!(
                "bucket '{bucket}' does not exist at {endpoint}; Maurice does not create buckets, create it first ({e})"
            ),
            TargetProblem::Credentials(e) => {
                format!("{endpoint} refused the credentials for bucket '{bucket}': {e}")
            }
            TargetProblem::Unreachable(e) => format!("{endpoint} is unreachable: {e}"),
            TargetProblem::Other(e) => {
                format!("checking bucket '{bucket}' at {endpoint} failed: {e}")
            }
        }
    }
}

pub(crate) fn classify_check_error(stderr: &str) -> TargetProblem {
    let line = last_line(stderr);
    let has = |needles: &[&str]| needles.iter().any(|n| stderr.contains(n));
    if has(&[
        "NoSuchBucket",
        "bucket does not exist",
        "directory not found",
    ]) {
        TargetProblem::NoSuchBucket(line)
    } else if has(&[
        "InvalidAccessKeyId",
        "SignatureDoesNotMatch",
        "AccessDenied",
        "InvalidToken",
        "status code: 403",
        "StatusCode: 403",
    ]) {
        TargetProblem::Credentials(line)
    } else if has(&[
        "no such host",
        "connection refused",
        "connection reset",
        "request send failed",
        "i/o timeout",
        "dial tcp",
        "context deadline exceeded",
        "network is unreachable",
        "no route to host",
        "x509:",
        "tls:",
    ]) {
        TargetProblem::Unreachable(line)
    } else {
        TargetProblem::Other(line)
    }
}

/// `Size` from `rclone lsjson --stat`.
pub(crate) fn parse_stat_size(out: &[u8]) -> anyhow::Result<u64> {
    let v: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| anyhow::anyhow!("unexpected lsjson output: {e}"))?;
    v["Size"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("lsjson output has no Size"))
}

// ---------------------------------------------------------------------------
// Process plumbing
// ---------------------------------------------------------------------------

/// The last non-empty line of a stderr tail, for error messages.
pub(crate) fn last_line(s: &str) -> String {
    s.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no error output")
        .to_string()
}

/// Feed `input` to a process, read its stdout (keeping at most `limit` bytes) and wait.
pub(crate) async fn run_collect(
    mut p: StreamingProcess,
    input: &[u8],
    limit: usize,
) -> anyhow::Result<(Vec<u8>, ExitInfo)> {
    let stdin = p.stdin.take();
    let write = async move {
        if let Some(mut si) = stdin {
            // A process that exits without reading closes the pipe; its exit status
            // tells what happened, so a write error here is not the story.
            let _ = si.write_all(input).await;
            let _ = si.shutdown().await;
        }
    };
    let mut stdout = p.stdout;
    let read = async move {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = stdout.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if out.len() < limit {
                let take = n.min(limit - out.len());
                out.extend_from_slice(&buf[..take]);
            }
        }
        Ok::<_, std::io::Error>(out)
    };
    let ((), out) = tokio::join!(write, read);
    let exit = p.exit.await?;
    Ok((out?, exit))
}

/// What went through a pump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pumped {
    pub size: u64,
    pub sha256: String,
}

/// Copy `src` into `dst`, hashing on the way; closes `dst` at the end.
pub(crate) async fn pump(mut src: ByteSource, mut dst: ByteSink) -> std::io::Result<Pumped> {
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
        dst.write_all(&buf[..n]).await?;
    }
    dst.shutdown().await?;
    Ok(Pumped {
        size,
        sha256: hex::encode(hasher.finalize()),
    })
}

// ---------------------------------------------------------------------------
// PostgreSQL inside the service's container
// ---------------------------------------------------------------------------

/// Role and database the official image is configured with, read from the
/// container's own environment (they may come from secrets).
const PG_ENV: &str = r#"U="${POSTGRES_USER:-postgres}"; D="${POSTGRES_DB:-$U}""#;

fn sh(script: &str, args: &[&str]) -> Vec<String> {
    let mut v = vec![
        "sh".to_string(),
        "-c".into(),
        format!("{PG_ENV}; {script}"),
        "sh".into(),
    ];
    v.extend(args.iter().map(|a| a.to_string()));
    v
}

/// `pg_dump` of the service's database in custom format, inside an exported snapshot.
pub(crate) fn pg_dump_command(snapshot: &str) -> Vec<String> {
    sh(
        r#"exec pg_dump -U "$U" -d "$D" --format=custom --snapshot="$1""#,
        &[snapshot],
    )
}

/// `pg_restore` of a custom-format dump from stdin into database `$1`, all or nothing.
/// `portable` drops ownership and grants (a scratch server lacks the source's roles).
pub(crate) fn pg_restore_command(database: &str, portable: bool) -> Vec<String> {
    let extra = if portable { " --no-owner --no-acl" } else { "" };
    sh(
        &format!(r#"exec pg_restore -U "$U" -d "$1" --single-transaction --exit-on-error{extra}"#),
        &[database],
    )
}

/// `psql` reading statements from stdin, connected to `$1` or the service's database.
fn psql_command(database: Option<&str>) -> Vec<String> {
    sh(
        r#"exec psql -X -q -A -t -v ON_ERROR_STOP=1 -U "$U" -d "${1:-$D}""#,
        &[database.unwrap_or("")],
    )
}

/// The database name the service uses (`POSTGRES_DB`, defaulting like the image).
pub(crate) fn database_name_command() -> Vec<String> {
    sh(r#"printf '%s' "$D""#, &[])
}

/// Generates one `count(*)` per ordinary table (partitions included, extension-owned
/// tables and system schemas left out) and runs them with `\gexec`; each prints one
/// JSON line `{"s": schema, "t": table, "n": rows}`.
pub(crate) const COUNT_SQL: &str = r#"SELECT format('SELECT json_build_object(''s'', %L, ''t'', %L, ''n'', count(*)) FROM %I.%I', n.nspname, c.relname, n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\_%' AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e') ORDER BY n.nspname, c.relname \gexec"#;

/// Parse the lines [`COUNT_SQL`] prints.
pub(crate) fn parse_counts(lines: &[String]) -> anyhow::Result<Vec<TableCount>> {
    let mut out = Vec::with_capacity(lines.len());
    for l in lines.iter().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(l)
            .map_err(|e| anyhow::anyhow!("unexpected count line '{l}': {e}"))?;
        out.push(TableCount {
            schema: v["s"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("count line without schema: {l}"))?
                .to_string(),
            table: v["t"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("count line without table: {l}"))?
                .to_string(),
            rows: v["n"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("count line without rows: {l}"))?,
        });
    }
    Ok(out)
}

/// A `psql` session kept open across statements: the transaction that exports the
/// snapshot must outlive `pg_dump`, and the counts run inside it.
pub(crate) struct Psql {
    stdin: ByteSink,
    lines: tokio::io::Lines<BufReader<ByteSource>>,
    exit: std::pin::Pin<
        Box<dyn std::future::Future<Output = maurice_agent::Result<ExitInfo>> + Send>,
    >,
    seq: u32,
}

impl Psql {
    pub async fn open(
        agent: &dyn Agent,
        user: &UserRef,
        unit_stem: &str,
        database: Option<&str>,
    ) -> anyhow::Result<Self> {
        let p = agent
            .spawn_in_service(user, unit_stem, &psql_command(database), STREAM_MAX)
            .await?;
        Ok(Self {
            stdin: p
                .stdin
                .ok_or_else(|| anyhow::anyhow!("psql started without stdin"))?,
            lines: BufReader::new(p.stdout).lines(),
            exit: p.exit,
            seq: 0,
        })
    }

    /// Run statements (and psql meta-commands) and return the lines they print.
    pub async fn run(&mut self, sql: &str) -> anyhow::Result<Vec<String>> {
        self.seq += 1;
        let marker = format!("__maurice_done_{}__", self.seq);
        let text = format!("{sql}\n\\echo {marker}\n");
        if let Err(e) = self.stdin.write_all(text.as_bytes()).await {
            return Err(self.failure(&format!("writing to psql: {e}")).await);
        }
        let _ = self.stdin.flush().await;
        let mut out = Vec::new();
        loop {
            match self.lines.next_line().await {
                Ok(Some(l)) if l == marker => return Ok(out),
                Ok(Some(l)) => out.push(l),
                Ok(None) => return Err(self.failure("psql ended").await),
                Err(e) => return Err(self.failure(&format!("reading psql: {e}")).await),
            }
        }
    }

    /// One value from a single-row, single-column query.
    pub async fn value(&mut self, sql: &str) -> anyhow::Result<String> {
        let lines = self.run(sql).await?;
        lines
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no result for: {sql}"))
    }

    async fn failure(&mut self, what: &str) -> anyhow::Error {
        let tail = match tokio::time::timeout(Duration::from_secs(10), &mut self.exit).await {
            Ok(Ok(x)) => last_line(&x.stderr),
            Ok(Err(e)) => e.to_string(),
            Err(_) => "psql did not exit".into(),
        };
        anyhow::anyhow!("{what}: {tail}")
    }

    /// End the session; an open transaction is rolled back.
    pub async fn close(mut self) -> anyhow::Result<()> {
        let _ = self.stdin.write_all(b"\\q\n").await;
        let _ = self.stdin.shutdown().await;
        drop(self.stdin);
        let x = self.exit.await?;
        anyhow::ensure!(x.success(), "psql: {}", last_line(&x.stderr));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_check_errors_are_told_apart() {
        let e = classify_check_error(
            "2026/12/14 10:00:00 ERROR : : error listing: operation error S3: ListObjectsV2, https response error StatusCode: 404, api error NoSuchBucket: The specified bucket does not exist\n",
        );
        assert!(matches!(e, TargetProblem::NoSuchBucket(_)), "{e:?}");
        assert!(
            e.message("http://10.200.0.1:21590", "b")
                .contains("create it first")
        );
        let e = classify_check_error(
            "ERROR : error listing: operation error S3: ListObjectsV2, https response error StatusCode: 403, api error InvalidAccessKeyId: The Access Key Id you provided does not exist in our records.",
        );
        assert!(matches!(e, TargetProblem::Credentials(_)), "{e:?}");
        let e = classify_check_error(
            "ERROR : error listing: SignatureDoesNotMatch: The request signature we calculated does not match",
        );
        assert!(matches!(e, TargetProblem::Credentials(_)), "{e:?}");
        let e = classify_check_error(
            "Failed to lsf: RequestError: send request failed\ncaused by: Get \"http://minio:9000/b\": dial tcp: lookup minio on 10.89.0.1:53: no such host",
        );
        assert!(matches!(e, TargetProblem::Unreachable(_)), "{e:?}");
        // Seen on a host: a port inside a workspace edge's block with no route behind it.
        let e = classify_check_error(
            "ERROR : error listing: operation error S3: ListObjects, exceeded maximum number of attempts, 1, https response error StatusCode: 0, RequestID: , HostID: , request send failed, Get \"http://10.200.0.1:22499/b?delimiter=%2F\": read tcp 10.89.0.13:57446->10.200.0.1:22499: read: connection reset by peer",
        );
        assert!(matches!(e, TargetProblem::Unreachable(_)), "{e:?}");
        let e = classify_check_error("dial tcp 10.200.0.1:1: connect: connection refused");
        assert!(matches!(e, TargetProblem::Unreachable(_)), "{e:?}");
        let e = classify_check_error("something else\n\n");
        assert_eq!(e, TargetProblem::Other("something else".into()));
    }

    #[test]
    fn counts_parse() {
        let lines = vec![
            r#"{"s" : "public", "t" : "users", "n" : 1200}"#.to_string(),
            String::new(),
            r#"{"s" : "we\"ird", "t" : "a b", "n" : 0}"#.to_string(),
        ];
        let c = parse_counts(&lines).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].qualified(), "public.users");
        assert_eq!(c[0].rows, 1200);
        assert_eq!(c[1].schema, "we\"ird");
        assert!(parse_counts(&["not json".to_string()]).is_err());
        assert!(parse_counts(&[r#"{"s":"a","t":"b"}"#.to_string()]).is_err());
    }

    #[test]
    fn commands_keep_values_out_of_the_script() {
        let d = pg_dump_command("00000003-1");
        assert_eq!(&d[..2], &["sh".to_string(), "-c".to_string()]);
        assert!(d[2].contains("--snapshot=\"$1\""));
        assert_eq!(d.last().unwrap(), "00000003-1");
        let r = pg_restore_command("app__restore_x", true);
        assert!(r[2].contains("--single-transaction --exit-on-error --no-owner --no-acl"));
        assert_eq!(r.last().unwrap(), "app__restore_x");
        assert!(!pg_restore_command("x", false)[2].contains("--no-owner"));
        // The user and database come from the container's environment.
        assert!(r[2].starts_with(PG_ENV));
    }

    #[test]
    fn rclone_is_configured_by_environment_and_secrets() {
        let (id, secret) = credential_secret_names("main");
        let s3 = S3 {
            endpoint: "https://s3.example.com".into(),
            bucket: "bk".into(),
            region: "auto".into(),
            key_id_secret: id.clone(),
            secret_key_secret: secret.clone(),
            network: "shop-prod".into(),
        };
        let h = s3.helper(vec!["rcat".into(), s3.path("a/b.dump")], true);
        assert!(maurice_agent::validate_helper(&h).is_ok());
        assert_eq!(h.args.last().unwrap(), "t:bk/a/b.dump");
        assert!(
            h.env
                .contains(&("RCLONE_CONFIG_T_REGION".into(), "auto".into()))
        );
        assert_eq!(
            h.secrets,
            vec![
                (id, "RCLONE_CONFIG_T_ACCESS_KEY_ID".to_string()),
                (secret, "RCLONE_CONFIG_T_SECRET_ACCESS_KEY".to_string())
            ]
        );
        // No credential value anywhere in the arguments or the plain environment.
        let all: Vec<&String> = h.args.iter().chain(h.env.iter().map(|(_, v)| v)).collect();
        assert!(all.iter().all(|v| !v.contains("mrk-backup")));
        assert_eq!(
            parse_stat_size(br#"{"Path":"x","Size":1234}"#).unwrap(),
            1234
        );
        assert!(parse_stat_size(b"[]").is_err());
    }

    #[tokio::test]
    async fn pump_hashes_what_it_copies() {
        let src: ByteSource = Box::new(std::io::Cursor::new(b"hello".to_vec()));
        let (w, mut r) = tokio::io::duplex(64);
        let dst: ByteSink = Box::new(w);
        let p = pump(src, dst).await.unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"hello");
        assert_eq!(p.size, 5);
        assert_eq!(
            p.sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
