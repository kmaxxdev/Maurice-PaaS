//! `marik backup …`: targets, runs, verification, restores and schedules (ADR-013).

use crate::ctl::{config, env_label, print_plan};
use crate::resolve::{Resolver, is_id};
use crate::tier::Tier;
use clap::Subcommand;
use connectrpc::client::HttpClient;
use maurice_api::proto::maurice::v1::*;
use std::time::Duration;

#[derive(Subcommand)]
pub enum BackupCommand {
    /// S3-compatible buckets a workspace backs up to.
    Target {
        #[command(subcommand)]
        command: TargetCommand,
    },
    /// Back up a stateful PostgreSQL service now; waits for the result.
    Run {
        service: String,
        /// Target name; default: the schedule's target, else the workspace's only one.
        #[arg(long)]
        target: Option<String>,
        /// Return once the backup has started.
        #[arg(long)]
        no_wait: bool,
    },
    /// List the backups of a service, newest first.
    List {
        service: String,
        /// Include backups retention has deleted.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Show one backup with its per-table row counts.
    Get { backup: String },
    /// Delete one backup: its dump and manifest from the bucket, then its row.
    Delete {
        backup: String,
        /// Remove the row even when the objects cannot be removed (the target was
        /// deleted, the bucket refuses); they stay in the bucket.
        #[arg(long)]
        forget: bool,
    },
    /// Restore a backup into a scratch container and compare row counts with its
    /// manifest; waits for the result.
    Verify {
        backup: String,
        #[arg(long)]
        no_wait: bool,
    },
    /// Plan a restore: into a new scratch service, or in place (destructive).
    Restore {
        backup: String,
        /// Restore into a new service next to the original, for inspection.
        #[arg(long, conflicts_with = "in_place")]
        into_scratch: bool,
        /// Replace the service's database (takes a safety backup first).
        #[arg(long)]
        in_place: bool,
        /// Name of the scratch service; default <service>-r<backup id prefix>.
        #[arg(long)]
        name: Option<String>,
        /// In place: skip the safety backup (the old database is kept aside instead).
        #[arg(long)]
        skip_safety_backup: bool,
    },
    /// Show, set or turn off a service's backup schedule and retention.
    Schedule {
        service: String,
        /// hourly, daily, weekly, daily@HH:MM, <N>m, <N>h or a systemd OnCalendar expression.
        #[arg(long)]
        every: Option<String>,
        /// Keep the newest N backups (0 with --keep-daily 0 keeps everything).
        #[arg(long, default_value_t = 7)]
        keep: u32,
        /// Also keep the newest backup of each of the last D days.
        #[arg(long, default_value_t = 0)]
        keep_daily: u32,
        #[arg(long)]
        target: Option<String>,
        /// Do not verify scheduled backups before retention runs.
        #[arg(long)]
        no_verify: bool,
        /// Remove the schedule (backups stay).
        #[arg(long, conflicts_with = "every")]
        off: bool,
    },
    /// Ask the local panel to run a scheduled backup; what the timer units call.
    #[command(hide = true)]
    Fire { service_id: String },
}

#[derive(Subcommand)]
pub enum TargetCommand {
    /// Create or replace a target. The access key id and secret are read from
    /// AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or from stdin (two lines), never
    /// from the command line.
    Set {
        workspace: String,
        name: String,
        /// https://s3.<region>.amazonaws.com, https://<account>.r2.cloudflarestorage.com, ...
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        #[arg(long, default_value = "")]
        prefix: String,
        /// Signing region (R2: auto); empty = us-east-1.
        #[arg(long, default_value = "")]
        region: String,
        /// Save without listing the bucket first. The check never creates a bucket.
        #[arg(long)]
        no_check: bool,
    },
    /// List a workspace's targets (credentials are never shown).
    List { workspace: String },
    /// Delete a target; refused while a backup schedule uses it. Backups taken to it
    /// keep their rows but can no longer be verified, restored or deleted from the bucket.
    Delete { workspace: String, name: String },
}

fn backup_id(arg: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        is_id(arg),
        "'{arg}' is not a backup id (see `marik backup list`)"
    );
    Ok(arg.trim().to_string())
}

fn status(b: &Backup) -> &'static str {
    match b.status.as_known() {
        Some(BackupStatus::BACKUP_STATUS_RUNNING) => "running",
        Some(BackupStatus::BACKUP_STATUS_SUCCEEDED) => "ok",
        Some(BackupStatus::BACKUP_STATUS_FAILED) => "failed",
        _ => "-",
    }
}

fn verify(b: &Backup) -> &'static str {
    match b.verify_status.as_known() {
        Some(VerifyStatus::VERIFY_STATUS_RUNNING) => "verifying",
        Some(VerifyStatus::VERIFY_STATUS_PASSED) => "verified",
        Some(VerifyStatus::VERIFY_STATUS_FAILED) => "verify-failed",
        _ => "unverified",
    }
}

fn when(ts: Option<&buffa_types::Timestamp>) -> String {
    match ts {
        Some(t) => {
            let at = time::OffsetDateTime::from_unix_timestamp(t.seconds)
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
                at.year(),
                u8::from(at.month()),
                at.day(),
                at.hour(),
                at.minute(),
                at.second()
            )
        }
        None => "-".into(),
    }
}

fn line(b: &Backup) -> String {
    let rows: u64 = b.tables.iter().map(|t| t.rows).sum();
    format!(
        "{:<36} {} {:<8} {:<7} {:>10} {:>3} tables {:>9} rows  {:<13} {}{}",
        b.id,
        when(b.started_at.as_option()),
        b.trigger,
        status(b),
        maurice_api::backups::human_size(b.size_bytes),
        b.tables.len(),
        rows,
        verify(b),
        b.target,
        if b.deleted { "  [deleted]" } else { "" }
    )
}

fn print_backup(b: &Backup) {
    println!("backup   {}", b.id);
    println!(
        "service  {} ({})",
        b.service,
        env_label(b.environment.as_known())
    );
    println!(
        "status   {}  trigger {}  by {}",
        status(b),
        b.trigger,
        b.created_by
    );
    println!(
        "started  {}  finished {}",
        when(b.started_at.as_option()),
        when(b.finished_at.as_option())
    );
    println!("target   {}  object {}", b.target, b.object_key);
    println!(
        "size     {} ({} bytes)  sha256 {}",
        maurice_api::backups::human_size(b.size_bytes),
        b.size_bytes,
        if b.sha256.is_empty() { "-" } else { &b.sha256 }
    );
    if !b.error.is_empty() {
        println!("error    {}", b.error);
    }
    println!(
        "verify   {}{}{}",
        verify(b),
        if b.verify_summary.is_empty() {
            ""
        } else {
            "  "
        },
        b.verify_summary
    );
    if b.deleted {
        println!("deleted  yes (objects removed from the bucket)");
    }
    if !b.tables.is_empty() {
        println!("tables (rows in the dump's snapshot):");
        for t in &b.tables {
            println!("  {:>12}  {}.{}", t.rows, t.schema, t.table);
        }
    }
}

async fn wait_for(
    client: &BackupsClient<HttpClient>,
    id: &str,
    done: impl Fn(&Backup) -> bool,
) -> anyhow::Result<Backup> {
    loop {
        let b = client
            .get(GetBackupRequest {
                id: id.to_string(),
                ..Default::default()
            })
            .await?
            .into_owned();
        if done(&b) {
            return Ok(b);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The access key id and secret: from the environment, else two lines on stdin.
fn read_credentials() -> anyhow::Result<(String, String)> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let (Some(a), Some(s)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Ok((a.trim().to_string(), s.trim().to_string()));
    }
    use std::io::BufRead;
    eprintln!("access key id and secret access key, one per line:");
    let mut lines = std::io::stdin().lock().lines();
    let a = lines.next().transpose()?.unwrap_or_default();
    let s = lines.next().transpose()?.unwrap_or_default();
    anyhow::ensure!(
        !a.trim().is_empty() && !s.trim().is_empty(),
        "no credentials: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY or pass them on stdin"
    );
    Ok((a.trim().to_string(), s.trim().to_string()))
}

pub async fn run(cmd: BackupCommand, server: &str, tier: Tier) -> anyhow::Result<()> {
    if let BackupCommand::Fire { service_id } = &cmd {
        // No token: the panel knows the caller by its uid on the local socket.
        let ok = maurice_api::backups::trigger::fire(
            maurice_api::backups::trigger::TRIGGER_SOCKET,
            service_id,
        )
        .await?;
        anyhow::ensure!(ok, "scheduled backup failed");
        return Ok(());
    }
    let client = BackupsClient::new(HttpClient::plaintext(), config(server, tier)?);
    let names = Resolver::new(server, tier)?;
    match cmd {
        BackupCommand::Fire { .. } => unreachable!("handled above"),
        BackupCommand::Target { command } => match command {
            TargetCommand::Set {
                workspace,
                name,
                endpoint,
                bucket,
                prefix,
                region,
                no_check,
            } => {
                let workspace_id = names.workspace(&workspace).await?;
                let (access_key_id, secret_access_key) = read_credentials()?;
                let t = client
                    .set_target(SetBackupTargetRequest {
                        workspace_id,
                        name,
                        endpoint,
                        bucket,
                        prefix,
                        region,
                        access_key_id,
                        secret_access_key,
                        skip_check: no_check,
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                println!(
                    "target {} → {} bucket {}{} (credentials stored encrypted)",
                    t.name,
                    t.endpoint,
                    t.bucket,
                    if t.prefix.is_empty() {
                        String::new()
                    } else {
                        format!(" prefix {}", t.prefix)
                    }
                );
            }
            TargetCommand::List { workspace } => {
                let resp = client
                    .list_targets(ListBackupTargetsRequest {
                        workspace_id: names.workspace(&workspace).await?,
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                if resp.targets.is_empty() {
                    println!("no backup targets");
                }
                for t in &resp.targets {
                    println!(
                        "{:<36} {:<16} {} bucket {} prefix '{}' region '{}'",
                        t.id, t.name, t.endpoint, t.bucket, t.prefix, t.region
                    );
                }
            }
            TargetCommand::Delete { workspace, name } => {
                let resp = client
                    .delete_target(DeleteBackupTargetRequest {
                        workspace_id: names.workspace(&workspace).await?,
                        name: name.clone(),
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                println!("target {name} deleted");
                match resp.backups_detached {
                    0 => {}
                    1 => println!(
                        "1 kept backup was taken to it; its objects stay in the bucket and Maurice can no longer reach them"
                    ),
                    n => println!(
                        "{n} kept backups were taken to it; their objects stay in the bucket and Maurice can no longer reach them"
                    ),
                }
            }
        },
        BackupCommand::Delete { backup, forget } => {
            let id = backup_id(&backup)?;
            let resp = client
                .delete(DeleteBackupRequest {
                    id: id.clone(),
                    forget,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.objects_removed {
                println!("backup {id} deleted (objects removed from the bucket)");
            } else {
                println!("backup {id} deleted (row only; no objects were removed now)");
            }
        }
        BackupCommand::Run {
            service,
            target,
            no_wait,
        } => {
            let b = client
                .run(RunBackupRequest {
                    service_id: names.service(&service).await?,
                    target: target.unwrap_or_default(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            println!("backup {} of {} to {} started", b.id, b.service, b.target);
            if no_wait {
                return Ok(());
            }
            let b = wait_for(&client, &b.id, |b| {
                b.status.as_known() != Some(BackupStatus::BACKUP_STATUS_RUNNING)
            })
            .await?;
            println!("{}", line(&b));
            if status(&b) != "ok" {
                anyhow::bail!("backup failed: {}", b.error);
            }
        }
        BackupCommand::List {
            service,
            all,
            limit,
        } => {
            let resp = client
                .list(ListBackupsRequest {
                    service_id: names.service(&service).await?,
                    include_deleted: all,
                    limit,
                    ..Default::default()
                })
                .await?
                .into_owned();
            if resp.backups.is_empty() {
                println!("no backups");
            }
            for b in &resp.backups {
                println!("{}", line(b));
                if !b.error.is_empty() {
                    println!("    error: {}", b.error);
                }
            }
        }
        BackupCommand::Get { backup } => {
            let b = client
                .get(GetBackupRequest {
                    id: backup_id(&backup)?,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_backup(&b);
        }
        BackupCommand::Verify { backup, no_wait } => {
            let id = backup_id(&backup)?;
            client
                .verify(VerifyBackupRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await?;
            println!(
                "verifying backup {id} (restore into a scratch container, compare row counts)"
            );
            if no_wait {
                return Ok(());
            }
            let b = wait_for(&client, &id, |b| {
                b.verify_status.as_known() != Some(VerifyStatus::VERIFY_STATUS_RUNNING)
            })
            .await?;
            println!("{}: {}", verify(&b), b.verify_summary);
            if b.verify_status.as_known() != Some(VerifyStatus::VERIFY_STATUS_PASSED) {
                anyhow::bail!("verification failed");
            }
        }
        BackupCommand::Restore {
            backup,
            into_scratch,
            in_place,
            name,
            skip_safety_backup,
        } => {
            use plan_restore_request::Mode;
            let mode = match (into_scratch, in_place) {
                (true, false) => Mode::MODE_SCRATCH,
                (false, true) => Mode::MODE_IN_PLACE,
                _ => anyhow::bail!("say --into-scratch or --in-place"),
            };
            let p = client
                .plan_restore(PlanRestoreRequest {
                    backup_id: backup_id(&backup)?,
                    mode: mode.into(),
                    scratch_name: name.unwrap_or_default(),
                    skip_safety_backup,
                    ..Default::default()
                })
                .await?
                .into_owned();
            print_plan(&p);
        }
        BackupCommand::Schedule {
            service,
            every,
            keep,
            keep_daily,
            target,
            no_verify,
            off,
        } => {
            let service_id = names.service(&service).await?;
            let s = if off {
                client
                    .set_schedule(SetBackupScheduleRequest {
                        service_id,
                        disable: true,
                        ..Default::default()
                    })
                    .await?
                    .into_owned()
            } else if let Some(every) = every {
                client
                    .set_schedule(SetBackupScheduleRequest {
                        service_id,
                        every,
                        target: target.unwrap_or_default(),
                        keep_last: keep,
                        keep_daily_days: keep_daily,
                        verify: !no_verify,
                        ..Default::default()
                    })
                    .await?
                    .into_owned()
            } else {
                client
                    .get_schedule(GetBackupScheduleRequest {
                        service_id,
                        ..Default::default()
                    })
                    .await?
                    .into_owned()
            };
            if s.enabled {
                println!(
                    "schedule {} (OnCalendar={}) to {}; keep last {}, daily {} days; verify {}; timer {}",
                    s.service_id,
                    s.on_calendar,
                    s.target,
                    s.keep_last,
                    s.keep_daily_days,
                    if s.verify { "on" } else { "off" },
                    s.timer_unit
                );
            } else {
                println!("no backup schedule for {}", s.service_id);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct T {
        #[command(subcommand)]
        cmd: BackupCommand,
    }

    #[test]
    fn restore_modes_exclude_each_other() {
        let id = "0193a5f0-0000-7000-8000-000000000001";
        assert!(T::try_parse_from(["t", "restore", id, "--into-scratch"]).is_ok());
        assert!(
            T::try_parse_from(["t", "restore", id, "--in-place", "--skip-safety-backup"]).is_ok()
        );
        assert!(T::try_parse_from(["t", "restore", id, "--in-place", "--into-scratch"]).is_err());
        assert!(T::try_parse_from(["t", "schedule", "pg", "--every", "daily", "--off"]).is_err());
        assert!(backup_id("not-an-id").is_err());
        assert!(backup_id(id).is_ok());
    }

    #[test]
    fn credentials_never_come_from_flags() {
        // There is no flag for them; an attempt is a parse error.
        assert!(
            T::try_parse_from([
                "t",
                "target",
                "set",
                "shop",
                "main",
                "--endpoint",
                "https://x",
                "--bucket",
                "b",
                "--secret-access-key",
                "s"
            ])
            .is_err()
        );
    }
}
