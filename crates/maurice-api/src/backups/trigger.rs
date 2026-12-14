//! The local socket backup timers call (`maurice backup fire <service-id>`).
//!
//! A timer runs as the workspace user and holds no panel token. It connects to a Unix
//! socket the panel listens on and names a service; the kernel tells the panel who is
//! calling (`SO_PEERCRED`), and the panel runs the scheduled backup only for a service
//! of the caller's own workspace that has a schedule. Nothing else can be asked for.

use crate::services::State;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

/// Where the panel listens.
pub const TRIGGER_SOCKET: &str = "/run/maurice/backup.sock";

/// Listen until the process ends. Any local user may connect; only workspace users
/// with a scheduled service get anything done.
pub async fn serve(state: Arc<State>, path: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let p = std::path::Path::new(path);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = std::fs::remove_file(p);
    let listener = UnixListener::bind(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o666))?;
    tracing::info!(socket = %path, "backup trigger listening");
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "backup trigger accept");
                continue;
            }
        };
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(state, stream).await {
                tracing::warn!(error = %e, "backup trigger");
            }
        });
    }
}

async fn handle(state: Arc<State>, stream: UnixStream) -> anyhow::Result<()> {
    let uid = stream.peer_cred()?.uid();
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    // One short line; a caller cannot make the panel buffer more.
    let mut reader = BufReader::new(read.take(256));
    reader.read_line(&mut line).await?;
    let reply = match Uuid::parse_str(line.trim()) {
        Err(_) => format!("error: expected a service id, got '{}'\n", line.trim()),
        Ok(service_id) => {
            write
                .write_all(format!("running backup of service {service_id}\n").as_bytes())
                .await?;
            match super::scheduled_run(&state, uid, service_id).await {
                Ok(summary) => format!("ok: {summary}\n"),
                Err(e) => format!("error: {e:#}\n"),
            }
        }
    };
    tracing::info!(uid, reply = %reply.trim(), "backup trigger");
    write.write_all(reply.as_bytes()).await?;
    write.shutdown().await?;
    Ok(())
}

/// The client side, for `maurice backup fire`: print what the panel says; `Ok(true)`
/// when the backup succeeded.
pub async fn fire(path: &str, service_id: &str) -> anyhow::Result<bool> {
    let stream = UnixStream::connect(path)
        .await
        .map_err(|e| anyhow::anyhow!("cannot reach the panel at {path}: {e}"))?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(format!("{}\n", service_id.trim()).as_bytes())
        .await?;
    let mut lines = BufReader::new(read).lines();
    let mut ok = false;
    while let Some(l) = lines.next_line().await? {
        println!("{l}");
        if l.starts_with("ok:") {
            ok = true;
        }
    }
    Ok(ok)
}
