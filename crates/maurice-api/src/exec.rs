//! Helpers for `Services.Exec`: limits and the command line as the audit log shows it.

/// Timeout when the request gives none, and the most a request may ask for.
pub const DEFAULT_TIMEOUT_SECS: u32 = 120;
pub const MAX_TIMEOUT_SECS: u32 = 1800;

/// Requested timeout, defaulted and clamped.
pub fn timeout_secs(requested: u32) -> u32 {
    match requested {
        0 => DEFAULT_TIMEOUT_SECS,
        n => n.min(MAX_TIMEOUT_SECS),
    }
}

/// Words that mark an option or variable as carrying a credential.
const SENSITIVE: [&str; 8] = [
    "password", "passwd", "pwd", "secret", "token", "apikey", "api_key", "api-key",
];

fn is_sensitive_name(name: &str) -> bool {
    let n = name.trim_start_matches('-').to_ascii_lowercase();
    SENSITIVE.iter().any(|w| n.contains(w))
}

const MASK: &str = "***";

/// The command line for the audit log. The command is recorded because what an
/// operator ran inside a container is exactly what an audit must show; values that
/// look like credentials are masked on a best-effort basis:
/// - the password in a URL's userinfo (`postgres://app:***@db/shop`)
/// - the value of `--password=…`, `PGPASSWORD=…`, `API_TOKEN=…` and similar
/// - the argument after a bare `--password`, `--token`, … option
///
/// Arguments are shell-quoted so the line can be read back unambiguously.
pub fn audit_command_line(command: &[String]) -> String {
    let mut out = Vec::with_capacity(command.len());
    let mut mask_next = false;
    for arg in command {
        if mask_next {
            out.push(MASK.to_string());
            mask_next = false;
            continue;
        }
        let masked = mask_url_password(arg);
        let masked = match masked.split_once('=') {
            Some((name, _)) if is_sensitive_name(name) && !name.contains(char::is_whitespace) => {
                format!("{name}={MASK}")
            }
            _ => masked,
        };
        if arg.starts_with('-') && !arg.contains('=') && is_sensitive_name(arg) {
            mask_next = true;
        }
        out.push(shell_quote(&masked));
    }
    out.join(" ")
}

/// `scheme://user:pass@host` → `scheme://user:***@host`, anywhere in the argument.
fn mask_url_password(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut rest = arg;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rsplit_once('@') {
            Some((userinfo, host)) if userinfo.contains(':') => {
                let user = userinfo.split_once(':').map(|(u, _)| u).unwrap_or("");
                out.push_str(&format!("{user}:{MASK}@{host}"));
            }
            _ => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@,+%*".contains(&b))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(args: &[&str]) -> String {
        audit_command_line(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn plain_commands_are_recorded_as_given() {
        assert_eq!(
            line(&["pnpm", "admin:create", "--email", "ops@example.com"]),
            "pnpm admin:create --email ops@example.com"
        );
        assert_eq!(
            line(&["sh", "-c", "echo 'hi' && ls"]),
            r"sh -c 'echo '\''hi'\'' && ls'"
        );
    }

    #[test]
    fn credentials_are_masked() {
        assert_eq!(
            line(&[
                "psql",
                "postgres://app:s3cret@db:5432/shop",
                "-c",
                "select 1"
            ]),
            "psql postgres://app:***@db:5432/shop -c 'select 1'"
        );
        assert_eq!(
            line(&[
                "tool",
                "--password=hunter2",
                "PGPASSWORD=x",
                "API_TOKEN=y",
                "MODE=a"
            ]),
            "tool --password=*** PGPASSWORD=*** API_TOKEN=*** MODE=a"
        );
        assert_eq!(
            line(&["cli", "--token", "abc", "--user", "bob"]),
            "cli --token *** --user bob"
        );
        assert_eq!(
            line(&["sh", "-c", "curl https://u:p@h/x"]),
            "sh -c 'curl https://u:***@h/x'"
        );
        // A URL without a password is left alone.
        assert_eq!(line(&["curl", "https://h/x?a=b"]), "curl 'https://h/x?a=b'");
    }

    #[test]
    fn timeouts() {
        assert_eq!(timeout_secs(0), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout_secs(5), 5);
        assert_eq!(timeout_secs(100_000), MAX_TIMEOUT_SECS);
    }
}
