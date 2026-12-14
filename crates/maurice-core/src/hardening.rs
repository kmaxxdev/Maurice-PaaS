//! Checks for named volumes and the hardening fields: everything here lands verbatim
//! in a `Volume=`, `Tmpfs=`, `DropCapability=`, … line, so a value must be one line of
//! the shape Podman expects and must not smuggle in options of its own.

use crate::validate::{Finding, parse_duration_secs};
use crate::{Service, ServiceKind};
use std::collections::HashSet;

/// Where the conventional volume of a stateful service is mounted: well-known images
/// keep their data there, everything else under `/data`. A stateful service that
/// declares no volume gets one named `data` at this path (see
/// [`effective_volumes`]), exactly as before volumes were part of the API.
pub fn default_data_dir(image: Option<&str>) -> String {
    match image.unwrap_or("") {
        // The official image moved PGDATA under /var/lib/postgresql/<major>/ in 18 and
        // refuses a mount at the old /var/lib/postgresql/data.
        i if i.contains("postgres") => {
            let major: u32 = i
                .rsplit(':')
                .next()
                .unwrap_or("")
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            if major >= 18 {
                "/var/lib/postgresql".into()
            } else {
                "/var/lib/postgresql/data".into()
            }
        }
        i if i.contains("clickhouse") => "/var/lib/clickhouse".into(),
        i if i.contains("dragonfly") || i.contains("valkey") || i.contains("redis") => {
            "/data".into()
        }
        i if i.contains("rabbitmq") => "/var/lib/rabbitmq".into(),
        i if i.contains("minio") => "/data".into(),
        _ => "/data".into(),
    }
}

/// Name of the conventional volume of a stateful service.
pub const DEFAULT_VOLUME: &str = "data";

/// The volumes a service mounts: the declared ones, or for a stateful service that
/// declares none, the conventional `data` volume. Its Podman volume keeps the name it
/// always had (`<env>-<service>-data`), so services created before volumes were in the
/// API render byte-identical units and keep their data.
pub fn effective_volumes(
    kind: ServiceKind,
    image: Option<&str>,
    declared: Vec<crate::Volume>,
) -> Vec<crate::Volume> {
    if declared.is_empty() && kind == ServiceKind::Stateful {
        vec![crate::Volume {
            source: DEFAULT_VOLUME.into(),
            target: default_data_dir(image),
            read_only: false,
        }]
    } else {
        declared
    }
}

/// A volume name: becomes part of a Podman volume and unit name.
pub fn is_volume_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && s.as_bytes()[0].is_ascii_alphanumeric()
}

/// An absolute path inside the container, safe in a `Volume=` / `Tmpfs=` line.
pub fn is_container_path(p: &str) -> bool {
    p.starts_with('/')
        && p != "/"
        && p.len() <= 255
        && !p.split('/').any(|c| c == "..")
        && !p
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, ':' | ',' | '"' | '\''))
}

pub fn check_volumes(s: &Service, findings: &mut Vec<Finding>) {
    let target = format!("service:{}", s.name);
    let mut names = HashSet::new();
    let mut paths = HashSet::new();
    for v in &s.volumes {
        if v.source.starts_with('/') {
            findings.push(Finding::error(
                "volume.host_path",
                target.clone(),
                format!(
                    "'{}' is a host path; only named volumes can be mounted",
                    v.source
                ),
            ));
        } else if !is_volume_name(&v.source) {
            findings.push(Finding::error(
                "volume.invalid_name",
                target.clone(),
                format!(
                    "volume name '{}' must be lowercase letters, digits, '-' and '_', at most 40 chars",
                    v.source
                ),
            ));
        }
        if !is_container_path(&v.target) {
            findings.push(Finding::error(
                "volume.invalid_target",
                target.clone(),
                format!(
                    "volume '{}': mount path '{}' must be an absolute path other than / \
                     without spaces, ':', ',' or '..'",
                    v.source, v.target
                ),
            ));
        }
        if !names.insert(v.source.as_str()) {
            findings.push(Finding::error(
                "volume.duplicate",
                target.clone(),
                format!("volume '{}' is declared twice", v.source),
            ));
        }
        if !paths.insert(v.target.trim_end_matches('/')) {
            findings.push(Finding::error(
                "volume.duplicate_target",
                target.clone(),
                format!("two volumes are mounted at '{}'", v.target),
            ));
        }
    }
}

/// `all` or a capability name (`NET_BIND_SERVICE`, `CAP_CHOWN`), any case.
pub fn is_capability(c: &str) -> bool {
    c.eq_ignore_ascii_case("all")
        || (!c.is_empty()
            && c.len() <= 40
            && c.chars().all(|ch| ch.is_ascii_alphabetic() || ch == '_')
            && c.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic()))
}

/// `number[unit]` as Podman sizes are written: `64m`, `1g`, `1048576`.
pub fn is_size(v: &str) -> bool {
    let digits =
        v.trim_end_matches(|c: char| matches!(c.to_ascii_lowercase(), 'b' | 'k' | 'm' | 'g'));
    v.len() - digits.len() <= 1
        && !digits.is_empty()
        && digits.len() <= 15
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.bytes().any(|b| b != b'0')
}

/// A user or group inside the container: a name or a numeric id.
fn is_user_part(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && (v.bytes().all(|b| b.is_ascii_digit())
            || (v.as_bytes()[0].is_ascii_lowercase() || v.as_bytes()[0] == b'_')
                && v.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                }))
}

/// `user[:group]` split into its parts; `None` when malformed.
pub fn parse_user(v: &str) -> Option<(&str, Option<&str>)> {
    let (u, g) = match v.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (v, None),
    };
    (is_user_part(u) && g.is_none_or(is_user_part)).then_some((u, g))
}

/// Tmpfs mount options: `size=64m,mode=1777,noexec`.
fn is_tmpfs_options(o: &str) -> bool {
    !o.is_empty()
        && o.split(',').all(|opt| {
            !opt.is_empty()
                && opt
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '=' | '_' | '-' | '.'))
        })
}

pub fn check_hardening(s: &Service, findings: &mut Vec<Finding>) {
    let h = &s.hardening;
    let target = format!("service:{}", s.name);
    let mut mounts = HashSet::new();
    for t in &h.tmpfs {
        let (path, opts) = match t.split_once(':') {
            Some((p, o)) => (p, Some(o)),
            None => (t.as_str(), None),
        };
        if !is_container_path(path) || opts.is_some_and(|o| !is_tmpfs_options(o)) {
            findings.push(Finding::error(
                "hardening.invalid_tmpfs",
                target.clone(),
                format!("tmpfs '{t}' must look like /tmp or /tmp:size=64m,mode=1777"),
            ));
        } else if !mounts.insert(path.trim_end_matches('/'))
            || s.volumes
                .iter()
                .any(|v| v.target.trim_end_matches('/') == path.trim_end_matches('/'))
        {
            findings.push(Finding::error(
                "hardening.duplicate_mount",
                target.clone(),
                format!("'{path}' is mounted twice"),
            ));
        }
    }
    for (what, caps) in [("cap_drop", &h.cap_drop), ("cap_add", &h.cap_add)] {
        let mut seen = HashSet::new();
        for c in caps {
            if !is_capability(c) {
                findings.push(Finding::error(
                    "hardening.invalid_capability",
                    target.clone(),
                    format!(
                        "{what}: '{c}' is not a capability name such as NET_BIND_SERVICE or all"
                    ),
                ));
            } else if !seen.insert(capability_key(c)) {
                findings.push(Finding::error(
                    "hardening.duplicate_capability",
                    target.clone(),
                    format!("{what}: '{c}' is listed twice"),
                ));
            }
        }
    }
    if h.cap_add.iter().any(|c| c.eq_ignore_ascii_case("all")) {
        findings.push(Finding::warning(
            "hardening.cap_add_all",
            target.clone(),
            "cap_add: all gives the container every capability",
        ));
    }
    if let Some(v) = &h.shm_size
        && !is_size(v)
    {
        findings.push(Finding::error(
            "hardening.invalid_shm_size",
            target.clone(),
            format!("shm_size '{v}' must be a size like 64m or 1g"),
        ));
    }
    if let Some(v) = &h.stop_grace_period {
        match parse_duration_secs(v) {
            Some(secs) if (1.0..=3600.0).contains(&secs) => {}
            _ => findings.push(Finding::error(
                "hardening.invalid_stop_grace_period",
                target.clone(),
                format!("stop_grace_period '{v}' must be a duration between 1s and 1h, like 30s"),
            )),
        }
    }
    if let Some(v) = &h.user
        && parse_user(v).is_none()
    {
        findings.push(Finding::error(
            "hardening.invalid_user",
            target.clone(),
            format!("user '{v}' must be a name or numeric id, optionally :group"),
        ));
    }
}

/// Findings for a definition change of `service` from `old` to `new` volumes (both
/// effective, see [`effective_volumes`]). Nothing is ever deleted: a volume left out is
/// only unmounted and keeps its data, and its Podman volume is reported so it can be
/// purged deliberately or mounted again under the same name.
pub fn volume_changes(
    env: crate::Env,
    service: &str,
    old: &[crate::Volume],
    new: &[crate::Volume],
) -> Vec<Finding> {
    let target = format!("service:{service}");
    let mut out = Vec::new();
    for o in old.iter().filter(|o| !o.source.starts_with('/')) {
        let podman = format!("{env}-{service}-{}", o.source);
        match new.iter().find(|n| n.source == o.source) {
            None => out.push(Finding::warning(
                "volume.removed",
                target.clone(),
                format!(
                    "volume '{}' ({}) is no longer mounted at {}; it and its data stay until \
                     purged (`marik service delete --purge-volumes`, or `podman volume rm {podman}` \
                     as the workspace user)",
                    o.source, podman, o.target
                ),
            )),
            Some(n) if n.target.trim_end_matches('/') != o.target.trim_end_matches('/') => {
                out.push(Finding::warning(
                    "volume.moved",
                    target.clone(),
                    format!(
                        "volume '{}' ({}) moves from {} to {}; the data stays in the volume, \
                         the image must look for it at the new path",
                        o.source, podman, o.target, n.target
                    ),
                ))
            }
            Some(_) => {}
        }
    }
    out
}

/// Capability as compared and rendered: upper case without `CAP_`, `all` lower case.
pub fn capability_key(c: &str) -> String {
    if c.eq_ignore_ascii_case("all") {
        return "all".into();
    }
    let up = c.to_ascii_uppercase();
    up.strip_prefix("CAP_").unwrap_or(&up).to_string()
}

/// Seconds of a valid `stop_grace_period`, rounded up.
pub fn stop_grace_secs(v: &str) -> Option<u64> {
    parse_duration_secs(v).map(|s| s.ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    fn svc() -> Service {
        Service {
            name: "web".into(),
            kind: ServiceKind::Stateless,
            source: Source::Image {
                reference: "docker.io/library/nginx:1".into(),
            },
            ports: vec![],
            env: vec![],
            volumes: vec![],
            resources: Resources::default(),
            isolated: false,
            health_cmd: None,
            health: HealthTiming::default(),
            command: vec![],
            ulimits: vec![],
            routes: vec![],
            depends_on: vec![],
            hardening: Hardening::default(),
        }
    }

    fn vol(name: &str, target: &str) -> Volume {
        Volume {
            source: name.into(),
            target: target.into(),
            read_only: false,
        }
    }

    fn codes(s: &Service) -> Vec<&'static str> {
        let mut f = Vec::new();
        check_volumes(s, &mut f);
        check_hardening(s, &mut f);
        f.iter().map(|f| f.code).collect()
    }

    #[test]
    fn conventional_volume_only_without_declared_ones() {
        let pg17 = effective_volumes(
            ServiceKind::Stateful,
            Some("docker.io/library/postgres:17-alpine"),
            vec![],
        );
        assert_eq!(pg17, [vol("data", "/var/lib/postgresql/data")]);
        let pg18 = effective_volumes(
            ServiceKind::Stateful,
            Some("docker.io/library/postgres:18-alpine"),
            vec![],
        );
        assert_eq!(pg18, [vol("data", "/var/lib/postgresql")]);
        assert_eq!(
            effective_volumes(ServiceKind::Stateful, None, vec![]),
            [vol("data", "/data")]
        );
        assert!(effective_volumes(ServiceKind::Stateless, Some("x"), vec![]).is_empty());
        assert!(effective_volumes(ServiceKind::Job, Some("postgres:17"), vec![]).is_empty());
        let declared = vec![vol("meta", "/var/lib/garage/meta"), vol("blobs", "/data")];
        assert_eq!(
            effective_volumes(ServiceKind::Stateful, Some("garage"), declared.clone()),
            declared
        );
    }

    #[test]
    fn volume_checks() {
        let mut s = svc();
        s.volumes = vec![vol("data", "/data"), vol("cache", "/var/cache/app")];
        assert!(codes(&s).is_empty());
        s.volumes = vec![
            vol("/srv/secrets", "/run/secrets"),
            vol("Bad Name", "/a"),
            vol("x", "relative"),
            vol("y", "/"),
            vol("z", "/a/../etc"),
            vol("w", "/a:rw"),
            vol("x", "/b"),
            vol("v", "/b/"),
        ];
        assert_eq!(
            codes(&s),
            [
                "volume.host_path",
                "volume.invalid_name",
                "volume.invalid_target",
                "volume.invalid_target",
                "volume.invalid_target",
                "volume.invalid_target",
                "volume.duplicate",
                "volume.duplicate_target",
            ]
        );
    }

    #[test]
    fn hardening_checks() {
        let mut s = svc();
        s.hardening = Hardening {
            read_only: true,
            tmpfs: vec!["/tmp".into(), "/cache:size=64m,mode=1777".into()],
            cap_drop: vec!["all".into()],
            cap_add: vec!["NET_BIND_SERVICE".into(), "cap_chown".into()],
            no_new_privileges: true,
            shm_size: Some("256m".into()),
            init: true,
            stop_grace_period: Some("1m30s".into()),
            user: Some("1000:1000".into()),
        };
        assert!(codes(&s).is_empty(), "{:?}", codes(&s));
        s.volumes = vec![vol("data", "/cache")];
        s.hardening = Hardening {
            tmpfs: vec![
                "tmp".into(),
                "/x:size=1m\nExec=evil".into(),
                "/run".into(),
                "/run".into(),
                "/cache".into(),
            ],
            cap_drop: vec!["NET_RAW; rm".into(), "chown".into(), "CAP_CHOWN".into()],
            cap_add: vec!["ALL".into()],
            shm_size: Some("lots".into()),
            stop_grace_period: Some("30".into()),
            user: Some("root:wheel:x".into()),
            ..Hardening::default()
        };
        assert_eq!(
            codes(&s),
            [
                "hardening.invalid_tmpfs",
                "hardening.invalid_tmpfs",
                "hardening.duplicate_mount",
                "hardening.duplicate_mount",
                "hardening.invalid_capability",
                "hardening.duplicate_capability",
                "hardening.cap_add_all",
                "hardening.invalid_shm_size",
                "hardening.invalid_stop_grace_period",
                "hardening.invalid_user",
            ]
        );
    }

    #[test]
    fn removing_a_volume_is_a_finding_not_a_deletion() {
        let old = vec![vol("data", "/var/lib/postgresql/data"), vol("wal", "/wal")];
        let new = vec![vol("data", "/var/lib/postgresql/data/")];
        let f = volume_changes(Env::Prod, "postgres", &old, &new);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].code, "volume.removed");
        assert_eq!(f[0].severity, crate::Severity::Warning);
        assert_eq!(f[0].target, "service:postgres");
        assert!(f[0].message.contains("prod-postgres-wal"));
        let moved = volume_changes(Env::Prod, "postgres", &new, &[vol("data", "/pgdata")]);
        assert_eq!(moved[0].code, "volume.moved");
        assert!(volume_changes(Env::Prod, "postgres", &old, &old).is_empty());
    }

    #[test]
    fn sizes_users_and_capabilities() {
        for ok in ["64m", "1g", "1048576", "512K", "10b"] {
            assert!(is_size(ok), "{ok}");
        }
        for bad in ["", "m", "0", "1.5g", "64mb", "-1m", "64 m"] {
            assert!(!is_size(bad), "{bad}");
        }
        assert_eq!(parse_user("app"), Some(("app", None)));
        assert_eq!(parse_user("1000:1000"), Some(("1000", Some("1000"))));
        assert_eq!(parse_user("Root"), None);
        assert_eq!(parse_user("app:"), None);
        assert_eq!(capability_key("cap_net_raw"), "NET_RAW");
        assert_eq!(capability_key("ALL"), "all");
    }
}
