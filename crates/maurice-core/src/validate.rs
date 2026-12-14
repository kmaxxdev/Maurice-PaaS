//! Deterministic checks that run before any plan is produced. Errors block
//! apply; warnings are shown. No I/O, no guessing: a finding is either
//! provable from the model or it is not emitted.

use crate::{Env, EnvValue, Environment, Workspace};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    /// Stable machine-readable code, e.g. `env.unresolved_ref`.
    pub code: &'static str,
    pub message: String,
    /// What the finding points at: `service:web`, `env:web/DATABASE_URL`, `port:127.0.0.1:8080`.
    pub target: String,
}

impl Finding {
    pub(crate) fn error(
        code: &'static str,
        target: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
            target: target.into(),
        }
    }
    pub(crate) fn warning(
        code: &'static str,
        target: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Severity::Warning,
            code,
            message: message.into(),
            target: target.into(),
        }
    }
}

/// Validate one workspace in isolation. Cross-workspace checks (host port
/// conflicts between workspaces) are the planner's job because they need the
/// other workspaces as input.
///
/// Aliases and references live inside an environment (each has its own
/// network); host ports are shared by the whole workspace.
pub fn validate_workspace(ws: &Workspace) -> Vec<Finding> {
    let mut findings = Vec::new();

    let mut seen_envs: HashSet<Env> = HashSet::new();
    for e in &ws.environments {
        if !seen_envs.insert(e.env) {
            findings.push(Finding::error(
                "environment.duplicate",
                format!("environment:{}", e.env),
                format!("environment '{}' is declared twice", e.env),
            ));
        }
        validate_environment(ws, e, &mut findings);
        crate::deps::check_environment(e, &mut findings);
    }

    // Published host ports and edge routes must not collide anywhere in the workspace,
    // must lie in the block, and must leave the edge its own port.
    let mut bound: HashMap<String, String> = HashMap::new();
    let mut domains: HashMap<String, String> = HashMap::new();
    for (env, s) in ws.services() {
        let who = format!("{env}/{}", s.name);
        for r in &s.routes {
            let key = format!("127.0.0.1:{}", r.block_port);
            if r.block_port == ws.port_block.edge_port() {
                findings.push(Finding::error(
                    "port.reserved",
                    format!("port:{key}"),
                    format!(
                        "'{who}' routes through {} which is the edge's own port",
                        r.block_port
                    ),
                ));
            } else if !ws.port_block.contains(r.block_port) {
                findings.push(Finding::error(
                    "port.outside_block",
                    format!("port:{key}"),
                    format!(
                        "'{who}' routes through {} but the workspace owns ports {}",
                        r.block_port, ws.port_block
                    ),
                ));
            }
            if !s.ports.iter().any(|p| p.container_port == r.container_port) {
                findings.push(Finding::error(
                    "route.unknown_port",
                    format!("route:{}/{}", s.name, r.block_port),
                    format!(
                        "'{who}' routes to container port {} which the service does not declare",
                        r.container_port
                    ),
                ));
            }
            if let Some(other) = bound.insert(key.clone(), who.clone()) {
                findings.push(Finding::error(
                    "port.conflict",
                    format!("port:{key}"),
                    format!("{key} is used by both '{other}' and '{who}'"),
                ));
            }
            for d in &r.domains {
                if !is_hostname(&d.name) {
                    findings.push(Finding::error(
                        "domain.invalid",
                        format!("domain:{}", d.name),
                        format!("'{}' is not a valid host name", d.name),
                    ));
                }
                if r.visibility != crate::Visibility::Public {
                    findings.push(Finding::error(
                        "domain.internal_route",
                        format!("domain:{}", d.name),
                        format!("'{}' is attached to an internal route of '{who}'", d.name),
                    ));
                }
                if let Some(other) = domains.insert(d.name.clone(), who.clone()) {
                    findings.push(Finding::error(
                        "domain.duplicate",
                        format!("domain:{}", d.name),
                        format!("'{}' is attached to both '{other}' and '{who}'", d.name),
                    ));
                }
            }
        }
        let mut container_ports = HashSet::new();
        for p in &s.ports {
            if !container_ports.insert(p.container_port) {
                findings.push(Finding::error(
                    "port.duplicate",
                    format!("port:{}/{}", s.name, p.container_port),
                    format!("container port {} is declared twice", p.container_port),
                ));
            }
            if let Some(pubd) = p.published {
                let key = format!("{}:{}", pubd.host_ip, pubd.host_port);
                if pubd.host_port == ws.port_block.edge_port() {
                    findings.push(Finding::error(
                        "port.reserved",
                        format!("port:{key}"),
                        format!(
                            "'{who}' publishes {} which is the edge's own port",
                            pubd.host_port
                        ),
                    ));
                } else if !ws.port_block.contains(pubd.host_port) {
                    findings.push(Finding::error(
                        "port.outside_block",
                        format!("port:{key}"),
                        format!(
                            "'{who}' publishes {} but the workspace owns ports {}",
                            pubd.host_port, ws.port_block
                        ),
                    ));
                }
                if let Some(other) = bound.insert(key.clone(), who.clone()) {
                    findings.push(Finding::error(
                        "port.conflict",
                        format!("port:{key}"),
                        format!("{key} is published by both '{other}' and '{who}'"),
                    ));
                }
                if pubd.host_ip.is_unspecified() {
                    findings.push(Finding::warning(
                        "port.public",
                        format!("port:{key}"),
                        format!(
                            "'{}' publishes {} on all interfaces",
                            s.name, pubd.host_port
                        ),
                    ));
                }
            }
        }
    }

    for (_, s) in ws.services() {
        validate_runtime(s, &mut findings);
        validate_build(s, &mut findings);
        crate::hardening::check_volumes(s, &mut findings);
        crate::hardening::check_hardening(s, &mut findings);
    }

    // Stateful services without a volume lose their data on every restart.
    for (_, s) in ws.services() {
        if s.kind == crate::ServiceKind::Stateful && s.volumes.is_empty() {
            findings.push(Finding::warning(
                "service.stateful_without_volume",
                format!("service:{}", s.name),
                "stateful service has no volume; its data will not survive a redeploy",
            ));
        }
    }

    findings.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.target.cmp(&b.target)));
    findings
}

fn validate_environment(ws: &Workspace, env: &Environment, findings: &mut Vec<Finding>) {
    let names: HashSet<&str> = env.services().map(|s| s.name.as_str()).collect();

    // Service names are network aliases: unique and DNS-safe.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for s in env.services() {
        *seen.entry(s.name.as_str()).or_default() += 1;
        if !is_dns_label(&s.name) {
            findings.push(Finding::error(
                "service.invalid_name",
                format!("service:{}", s.name),
                "service name must be a DNS label: lowercase letters, digits and dashes, 1-63 chars",
            ));
        }
    }
    for (name, count) in seen {
        if count > 1 {
            findings.push(Finding::error(
                "service.duplicate_name",
                format!("service:{name}"),
                format!(
                    "{count} services share the alias '{name}' in {}/{}",
                    ws.name, env.env
                ),
            ));
        }
    }

    // Env references must point at an existing service in the same environment.
    for s in env.services() {
        let mut keys = HashSet::new();
        for e in &s.env {
            if !keys.insert(e.key.as_str()) {
                findings.push(Finding::error(
                    "env.duplicate_key",
                    format!("env:{}/{}", s.name, e.key),
                    format!("variable '{}' is set twice", e.key),
                ));
            }
            if !is_env_key(&e.key) {
                findings.push(Finding::error(
                    "env.invalid_key",
                    format!("env:{}/{}", s.name, e.key),
                    "variable names must match [A-Za-z_][A-Za-z0-9_]*",
                ));
            }
            if let EnvValue::Ref(r) = &e.value {
                match parse_ref(r) {
                    Some((_, field)) if !crate::refs::FIELDS.contains(&field) => {
                        findings.push(Finding::error(
                            "env.unknown_field",
                            format!("env:{}/{}", s.name, e.key),
                            format!(
                                "reference '{r}' asks for '{field}'; one of {}",
                                crate::refs::FIELDS.join(", ")
                            ),
                        ))
                    }
                    Some((target, field))
                        if names.contains(target) && matches!(field, "domain" | "public_url") =>
                    {
                        if let Some(why) = crate::refs::unresolved_reason(ws, env.env, r) {
                            findings.push(Finding::error(
                                "env.public_address",
                                format!("env:{}/{}", s.name, e.key),
                                why,
                            ));
                        }
                    }
                    Some((target, _field)) if names.contains(target) => {}
                    Some((target, _)) => findings.push(Finding::error(
                        "env.unresolved_ref",
                        format!("env:{}/{}", s.name, e.key),
                        format!(
                            "reference '{r}' points at unknown service '{target}' in {}",
                            env.env
                        ),
                    )),
                    None => findings.push(Finding::error(
                        "env.malformed_ref",
                        format!("env:{}/{}", s.name, e.key),
                        format!("reference '{r}' must look like {{{{service.field}}}}"),
                    )),
                }
            }
        }
        validate_templates(ws, env, s, findings);
    }
}

fn template_finding(target: String, what: &str, e: &crate::template::TemplateError) -> Finding {
    use crate::template::TemplateError as T;
    let code = match e {
        T::Syntax(_) => "template.invalid",
        T::Unresolved(_) => "template.unresolved",
        T::Required { .. } => "template.required",
        T::Ref(_) => "template.unresolved_ref",
        T::Cycle(_) => "template.cycle",
        T::Ambiguous(_) => "template.ambiguous_name",
        T::Sensitive => "template.secret_not_allowed",
    };
    Finding::error(code, target, format!("{what}: {e}"))
}

/// Template env values and build args resolve (§2.3 of the compose design note), and
/// no secret lands where it would be written down. Commands and health checks are not
/// templates (they keep shell `$VAR` semantics, expanded inside the container), but a
/// credential-bearing `{{service.field}}` written into one is refused: it would end up
/// in the unit file verbatim, and nothing would resolve it.
fn validate_templates(
    ws: &Workspace,
    env: &Environment,
    s: &crate::Service,
    findings: &mut Vec<Finding>,
) {
    use crate::template;
    for e in &s.env {
        let EnvValue::Template(t) = &e.value else {
            continue;
        };
        let target = format!("env:{}/{}", s.name, e.key);
        let what = format!("{}/{} env {}", env.env, s.name, e.key);
        match template::resolve(&template::Context::env_value(ws, env.env, &s.name), t) {
            Err(err) => findings.push(template_finding(target, &what, &err)),
            Ok(r) if r.plain().is_none() => {
                let name = template::template_secret_name(env.env, &s.name, &e.key);
                if name.len() > 64 {
                    findings.push(Finding::error(
                        "template.secret_name_too_long",
                        target,
                        format!(
                            "{what}: carries a secret, delivered as podman secret '{name}', \
                             which is longer than 64 characters; shorten the service name or key"
                        ),
                    ));
                }
            }
            Ok(_) => {}
        }
    }
    if let crate::Source::Build { .. } = &s.source
        && let Err(errors) =
            template::resolve_build_args(ws, env.env, s, template::BuildValues::default())
    {
        for (k, err) in errors {
            let what = format!("{}/{} build arg {k}", env.env, s.name);
            findings.push(template_finding(format!("service:{}", s.name), &what, &err));
        }
    }
    let written = s
        .command
        .iter()
        .map(|c| ("command", c.as_str()))
        .chain(s.health_cmd.iter().map(|c| ("health check", c.as_str())));
    for (what, text) in written {
        // Scanned, not parsed: a shell command need not be a valid template.
        let mut found = Vec::new();
        let mut rest = text;
        while let Some(i) = rest.find("{{") {
            let Some(j) = rest[i..].find("}}") else { break };
            found.push(rest[i..i + j + 2].to_string());
            rest = &rest[i + j + 2..];
        }
        for r in found {
            if crate::refs::resolve(ws, env.env, &r).is_some_and(|v| v.sensitive) {
                findings.push(Finding::error(
                    "template.secret_not_allowed",
                    format!("service:{}", s.name),
                    format!(
                        "{}/{} {what} contains {r}, which carries a credential and would be \
                         written into the unit; read it from an env var at run time instead",
                        env.env, s.name
                    ),
                ));
            }
        }
    }
}

/// Health check, command and ulimits: everything that lands verbatim in the unit.
/// Input patterns, build target and built-in variables of a built service. Whether a
/// pattern matches anything depends on the commit, so that is checked when a deploy is
/// planned (`build.input_matches_nothing`).
fn validate_build(s: &crate::Service, findings: &mut Vec<Finding>) {
    let crate::Source::Build {
        args,
        inputs,
        target: build_target,
        ..
    } = &s.source
    else {
        return;
    };
    let target = format!("service:{}", s.name);
    for p in inputs {
        if let Err(e) = crate::build_input::normalize_pattern(p) {
            findings.push(Finding::error(
                "build.input_invalid",
                target.clone(),
                format!("input pattern '{p}': {e}"),
            ));
        }
    }
    if let Some(t) = build_target
        && (t.trim().is_empty()
            || t.starts_with('-')
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        findings.push(Finding::error(
            "build.target_invalid",
            target.clone(),
            format!("build target '{t}' must be a stage name"),
        ));
    }
    if crate::build_input::uses_builtin(args, crate::build_input::MAURICE_GIT_SHA) {
        findings.push(Finding::warning(
            "build.arg_per_commit",
            target,
            "a build arg uses ${MAURICE_GIT_SHA}: every commit rebuilds this service \
             (${SOURCE_COMMIT} changes only with the service's inputs)",
        ));
    }
}

fn validate_runtime(s: &crate::Service, findings: &mut Vec<Finding>) {
    let target = format!("service:{}", s.name);
    // A line break would end the directive and let a value write its own unit lines.
    let has_control = |v: &str| v.chars().any(char::is_control);

    match s.health_cmd.as_deref() {
        Some(cmd) if cmd.trim().is_empty() || has_control(cmd) => {
            findings.push(Finding::error(
                "health.invalid_cmd",
                target.clone(),
                "health command must be one non-empty line",
            ));
        }
        None | Some(crate::HEALTH_CMD_NONE) if !s.health.is_empty() => {
            findings.push(Finding::error(
                "health.timing_without_cmd",
                target.clone(),
                "health interval, timeout, retries and start period need a health command",
            ));
        }
        _ => {}
    }
    for (what, v) in [
        ("interval", &s.health.interval),
        ("timeout", &s.health.timeout),
        ("start period", &s.health.start_period),
    ] {
        if let Some(v) = v
            && parse_duration_secs(v).is_none()
        {
            findings.push(Finding::error(
                "health.invalid_duration",
                target.clone(),
                format!("health {what} '{v}' is not a duration like 30s, 1m30s or 500ms"),
            ));
        }
    }
    if s.health.interval.as_deref().and_then(parse_duration_secs) == Some(0.0) {
        findings.push(Finding::error(
            "health.invalid_duration",
            target.clone(),
            "health interval must be longer than zero",
        ));
    }
    if s.health.retries == Some(0) {
        findings.push(Finding::error(
            "health.invalid_retries",
            target.clone(),
            "health retries must be at least 1",
        ));
    }

    if s.command.iter().any(|a| has_control(a)) {
        findings.push(Finding::error(
            "command.invalid",
            target.clone(),
            "command arguments must not contain line breaks or control characters",
        ));
    }

    let mut seen = HashSet::new();
    for u in &s.ulimits {
        match parse_ulimit(u) {
            Ok(name) => {
                if !seen.insert(name) {
                    findings.push(Finding::error(
                        "ulimit.duplicate",
                        target.clone(),
                        format!("ulimit '{name}' is set twice"),
                    ));
                }
            }
            Err(msg) => findings.push(Finding::error("ulimit.invalid", target.clone(), msg)),
        }
    }
}

/// Limits `podman run --ulimit` accepts.
pub const ULIMIT_NAMES: [&str; 15] = [
    "core",
    "cpu",
    "data",
    "fsize",
    "locks",
    "memlock",
    "msgqueue",
    "nice",
    "nofile",
    "nproc",
    "rss",
    "rtprio",
    "rttime",
    "sigpending",
    "stack",
];

/// Check `name=soft[:hard]` (`-1` = unlimited) and return the limit name.
pub fn parse_ulimit(u: &str) -> Result<&str, String> {
    let bad = || format!("ulimit '{u}' must look like name=soft[:hard], e.g. memlock=-1:-1");
    let (name, values) = u.split_once('=').ok_or_else(bad)?;
    if !ULIMIT_NAMES.contains(&name) {
        return Err(format!(
            "unknown ulimit '{name}'; one of {}",
            ULIMIT_NAMES.join(", ")
        ));
    }
    let (soft, hard) = match values.split_once(':') {
        Some((s, h)) => (s, Some(h)),
        None => (values, None),
    };
    let num = |v: &str| v.parse::<i64>().ok().filter(|n| *n >= -1);
    let soft = num(soft).ok_or_else(bad)?;
    if let Some(h) = hard {
        let hard = num(h).ok_or_else(bad)?;
        // -1 is unlimited: a finite soft limit under an unlimited hard one is fine.
        if hard != -1 && (soft == -1 || soft > hard) {
            return Err(format!("ulimit '{u}': soft limit is above the hard limit"));
        }
    }
    Ok(name)
}

/// Seconds in a Podman (Go) duration: `30s`, `1m30s`, `500ms`, `2h`. Bare numbers are
/// refused because Podman would read them as nanoseconds.
pub fn parse_duration_secs(s: &str) -> Option<f64> {
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    let mut total = 0.0;
    let mut rest = s;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let n: f64 = rest[..num_len].parse().ok()?;
        rest = &rest[num_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let factor = match &rest[..unit_len] {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" | "µs" => 1e-6,
            "ns" => 1e-9,
            _ => return None,
        };
        total += n * factor;
        rest = &rest[unit_len..];
    }
    Some(total)
}

pub fn has_errors(findings: &[Finding]) -> bool {
    findings.iter().any(|f| f.severity == Severity::Error)
}

/// A host name for a domain: dot-separated DNS labels, at most 253 characters.
pub fn is_hostname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.ends_with('.')
        && s.split('.').all(is_dns_label)
        && s.contains('.')
}

/// Workspace and service names are DNS labels: lowercase letters, digits, dashes, 1-63 chars.
pub fn is_dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn is_env_key(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Parse `{{service.field}}` into `(service, field)`.
pub fn parse_ref(r: &str) -> Option<(&str, &str)> {
    let inner = r.strip_prefix("{{")?.strip_suffix("}}")?.trim();
    let (svc, field) = inner.split_once('.')?;
    if svc.is_empty() || field.is_empty() {
        return None;
    }
    Some((svc, field))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use std::net::Ipv4Addr;

    fn svc(name: &str) -> Service {
        Service {
            name: name.into(),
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

    fn codes(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|x| x.code).collect()
    }

    #[test]
    fn health_check_settings() {
        let mut web = svc("web");
        web.health_cmd = Some("curl -f http://localhost:3000/health".into());
        web.health = HealthTiming {
            interval: Some("5s".into()),
            timeout: Some("2s".into()),
            retries: Some(5),
            start_period: Some("1m30s".into()),
        };
        assert!(validate_workspace(&ws(vec![web.clone()])).is_empty());

        let mut bad = web.clone();
        bad.health.interval = Some("10".into());
        bad.health.retries = Some(0);
        let f = validate_workspace(&ws(vec![bad]));
        assert!(codes(&f).contains(&"health.invalid_duration"), "{f:?}");
        assert!(codes(&f).contains(&"health.invalid_retries"), "{f:?}");

        let mut injected = web.clone();
        injected.health_cmd = Some("true\nExecStartPre=/bin/evil".into());
        assert_eq!(
            codes(&validate_workspace(&ws(vec![injected]))),
            vec!["health.invalid_cmd"]
        );

        let mut orphan = web.clone();
        orphan.health_cmd = None;
        assert_eq!(
            codes(&validate_workspace(&ws(vec![orphan]))),
            vec!["health.timing_without_cmd"]
        );
        let mut disabled = web;
        disabled.health_cmd = Some(HEALTH_CMD_NONE.into());
        disabled.health = HealthTiming::default();
        assert!(validate_workspace(&ws(vec![disabled])).is_empty());
    }

    #[test]
    fn build_inputs_and_target() {
        let mut api = svc("api");
        api.source = Source::Build {
            dockerfile: "docker/app.Dockerfile".into(),
            context: ".".into(),
            args: [("SERVICE".to_string(), "api".to_string())].into(),
            inputs: vec!["services/api/**".into(), "package.json".into()],
            target: Some("runtime".into()),
        };
        assert!(validate_workspace(&ws(vec![api.clone()])).is_empty());

        let mut bad = api.clone();
        if let Source::Build { inputs, target, .. } = &mut bad.source {
            inputs.push("../outside".into());
            *target = Some("a b".into());
        }
        let f = validate_workspace(&ws(vec![bad]));
        assert_eq!(
            codes(&f),
            vec!["build.input_invalid", "build.target_invalid"],
            "{f:?}"
        );

        let mut per_commit = api;
        if let Source::Build { args, .. } = &mut per_commit.source {
            args.insert("REV".into(), "${MAURICE_GIT_SHA}".into());
        }
        assert_eq!(
            codes(&validate_workspace(&ws(vec![per_commit]))),
            vec!["build.arg_per_commit"]
        );
    }

    #[test]
    fn command_and_ulimits() {
        let mut df = svc("dragonfly");
        df.command = vec!["--logtostderr".into(), "--cache_mode=true".into()];
        df.ulimits = vec!["memlock=-1:-1".into(), "nofile=65536:65536".into()];
        assert!(validate_workspace(&ws(vec![df.clone()])).is_empty());

        df.ulimits = vec![
            "memlock=-1".into(),
            "memlock=1:2".into(),
            "nofile=10:5".into(),
            "files=1".into(),
            "nproc".into(),
        ];
        df.command = vec!["a\nb".into()];
        let f = validate_workspace(&ws(vec![df]));
        let c = codes(&f);
        assert_eq!(
            c.iter().filter(|c| **c == "ulimit.invalid").count(),
            3,
            "{f:?}"
        );
        assert!(c.contains(&"ulimit.duplicate"));
        assert!(c.contains(&"command.invalid"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_secs("30s"), Some(30.0));
        assert_eq!(parse_duration_secs("1m30s"), Some(90.0));
        assert_eq!(parse_duration_secs("500ms"), Some(0.5));
        assert_eq!(parse_duration_secs("2h"), Some(7200.0));
        assert_eq!(parse_duration_secs("30"), None);
        assert_eq!(parse_duration_secs("s"), None);
        assert_eq!(parse_duration_secs(""), None);
        assert_eq!(parse_duration_secs("10 s"), None);
        let t = HealthTiming {
            interval: Some("5s".into()),
            timeout: Some("2s".into()),
            retries: Some(3),
            start_period: Some("1m".into()),
        };
        assert_eq!(t.worst_case_secs(), 60 + 4 * 7);
        assert_eq!(HealthTiming::default().worst_case_secs(), 15 + 4 * 40);
    }

    fn ws(services: Vec<Service>) -> Workspace {
        ws_envs(vec![(Env::Dev, services)])
    }

    fn ws_envs(envs: Vec<(Env, Vec<Service>)>) -> Workspace {
        Workspace {
            name: "shop".into(),
            unix_user: "ws-shop".into(),
            uid: 60001,
            subuid_start: 1_000_000,
            subuid_len: 65536,
            home: "/srv/ws/shop".into(),
            cpu_slice: None,
            port_block: PortBlock {
                start: 8000,
                size: 1000,
            },
            environments: envs
                .into_iter()
                .map(|(env, services)| Environment {
                    env,
                    bindings: Default::default(),
                    projects: vec![Project {
                        name: "storefront".into(),
                        git_repo: None,
                        services,
                    }],
                })
                .collect(),
        }
    }

    #[test]
    fn clean_workspace_has_no_findings() {
        assert!(validate_workspace(&ws(vec![svc("web")])).is_empty());
    }

    #[test]
    fn unresolved_ref_is_an_error() {
        let mut web = svc("web");
        web.env.push(EnvVar {
            key: "DATABASE_URL".into(),
            value: EnvValue::Ref("{{postgres.url}}".into()),
        });
        let f = validate_workspace(&ws(vec![web]));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "env.unresolved_ref");
        assert_eq!(f[0].severity, Severity::Error);
    }

    #[test]
    fn resolved_ref_passes() {
        let mut web = svc("web");
        web.env.push(EnvVar {
            key: "DATABASE_URL".into(),
            value: EnvValue::Ref("{{postgres.url}}".into()),
        });
        let mut pg = svc("postgres");
        pg.kind = ServiceKind::Stateful;
        pg.volumes.push(Volume {
            source: "data".into(),
            target: "/var/lib/postgresql".into(),
            read_only: false,
        });
        assert!(validate_workspace(&ws(vec![web, pg])).is_empty());
    }

    #[test]
    fn host_port_conflict_and_public_bind() {
        let lo = Published {
            host_ip: Ipv4Addr::LOCALHOST.into(),
            host_port: 8080,
        };
        let mut a = svc("a");
        a.ports.push(Port {
            container_port: 80,
            published: Some(lo),
        });
        let mut b = svc("b");
        b.ports.push(Port {
            container_port: 80,
            published: Some(lo),
        });
        let mut c = svc("c");
        c.ports.push(Port {
            container_port: 80,
            published: Some(Published {
                host_ip: Ipv4Addr::UNSPECIFIED.into(),
                host_port: 9000,
            }),
        });
        let f = validate_workspace(&ws(vec![a, b, c]));
        assert!(
            f.iter()
                .any(|x| x.code == "port.conflict" && x.severity == Severity::Error)
        );
        assert!(
            f.iter()
                .any(|x| x.code == "port.public" && x.severity == Severity::Warning)
        );
    }

    #[test]
    fn duplicate_and_invalid_names() {
        let f = validate_workspace(&ws(vec![svc("web"), svc("web"), svc("Bad_Name")]));
        assert!(f.iter().any(|x| x.code == "service.duplicate_name"));
        assert!(f.iter().any(|x| x.code == "service.invalid_name"));
    }

    #[test]
    fn same_alias_in_two_environments_is_fine_but_refs_stay_inside() {
        let mut web = svc("web");
        web.env.push(EnvVar {
            key: "DATABASE_URL".into(),
            value: EnvValue::Ref("{{postgres.url}}".into()),
        });
        let mut pg = svc("postgres");
        pg.kind = ServiceKind::Stateful;
        pg.volumes.push(Volume {
            source: "data".into(),
            target: "/var/lib/postgresql".into(),
            read_only: false,
        });
        // prod has both; dev has only web, so its reference dangles.
        let f = validate_workspace(&ws_envs(vec![
            (Env::Prod, vec![web.clone(), pg]),
            (Env::Dev, vec![web]),
        ]));
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].code, "env.unresolved_ref");
        assert!(f[0].message.contains("in dev"));
    }

    #[test]
    fn host_ports_are_shared_across_environments() {
        let lo = Published {
            host_ip: Ipv4Addr::LOCALHOST.into(),
            host_port: 8080,
        };
        let mut a = svc("web");
        a.ports.push(Port {
            container_port: 80,
            published: Some(lo),
        });
        let f = validate_workspace(&ws_envs(vec![
            (Env::Dev, vec![a.clone()]),
            (Env::Prod, vec![a]),
        ]));
        assert!(f.iter().any(|x| x.code == "port.conflict"), "{f:?}");
    }

    #[test]
    fn host_port_outside_the_block_is_an_error() {
        let mut a = svc("web");
        a.ports.push(Port {
            container_port: 80,
            published: Some(Published {
                host_ip: Ipv4Addr::LOCALHOST.into(),
                host_port: 18080,
            }),
        });
        let f = validate_workspace(&ws(vec![a]));
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].code, "port.outside_block");
        assert!(f[0].message.contains("8000-8999"));
    }

    #[test]
    fn routes_follow_the_block_rules() {
        let mut web = svc("web");
        web.ports.push(Port {
            container_port: 80,
            published: None,
        });
        web.routes.push(Route {
            container_port: 80,
            block_port: 8080,
            visibility: Visibility::Public,
            domains: vec![Domain {
                name: "shop.example.com".into(),
                public_ip: None,
                tls: TlsMode::Auto,
            }],
        });
        assert!(validate_workspace(&ws(vec![web.clone()])).is_empty());
        // Reserved edge port, unknown container port, bad and duplicate domains.
        web.routes.push(Route {
            container_port: 81,
            block_port: 8999,
            visibility: Visibility::Internal,
            domains: vec![Domain {
                name: "shop.example.com".into(),
                public_ip: None,
                tls: TlsMode::Off,
            }],
        });
        let f = validate_workspace(&ws(vec![web]));
        let codes: Vec<&str> = f.iter().map(|x| x.code).collect();
        for c in [
            "port.reserved",
            "route.unknown_port",
            "domain.duplicate",
            "domain.internal_route",
        ] {
            assert!(codes.contains(&c), "{c} missing in {codes:?}");
        }
    }

    #[test]
    fn hostnames() {
        assert!(is_hostname("shop.example.com"));
        assert!(is_hostname("a.b"));
        assert!(!is_hostname("localhost"));
        assert!(!is_hostname("Shop.Example.com"));
        assert!(!is_hostname("shop..com"));
    }

    #[test]
    fn port_block_bounds() {
        let b = PortBlock {
            start: 21000,
            size: 500,
        };
        assert_eq!(b.end(), 21499);
        assert!(b.contains(21000) && b.contains(21499));
        assert!(!b.contains(20999) && !b.contains(21500));
        assert_eq!(b.to_string(), "21000-21499");
    }

    #[test]
    fn ref_parser() {
        assert_eq!(parse_ref("{{postgres.url}}"), Some(("postgres", "url")));
        assert_eq!(parse_ref("{{ postgres.url }}"), Some(("postgres", "url")));
        assert_eq!(parse_ref("{{postgres}}"), None);
        assert_eq!(parse_ref("postgres.url"), None);
    }

    fn tpl(v: &str) -> EnvValue {
        EnvValue::Template(v.into())
    }

    fn pg_with_password() -> Service {
        let mut pg = svc("pg");
        pg.kind = crate::ServiceKind::Stateful;
        pg.source = Source::Image {
            reference: "docker.io/library/postgres:18".into(),
        };
        pg.volumes = vec![crate::Volume {
            source: "data".into(),
            target: "/var/lib/postgresql".into(),
            read_only: false,
        }];
        pg.env = vec![EnvVar {
            key: "POSTGRES_PASSWORD".into(),
            value: EnvValue::Secret("dev-pg_password".into()),
        }];
        pg
    }

    #[test]
    fn templates_must_resolve() {
        let mut api = svc("api");
        api.env = vec![
            EnvVar {
                key: "API_URL".into(),
                value: tpl("https://${API_HOST}/v1"),
            },
            EnvVar {
                key: "REGION".into(),
                value: tpl("${REGION:?set REGION for this environment}"),
            },
            EnvVar {
                key: "BAD".into(),
                value: tpl("${oops"),
            },
            EnvVar {
                key: "OK".into(),
                value: tpl("${MISSING:-fine}"),
            },
        ];
        let f = validate_workspace(&ws(vec![api.clone()]));
        assert_eq!(
            codes(&f),
            vec![
                "template.unresolved",
                "template.invalid",
                "template.required"
            ],
            "{f:?}"
        );
        let unresolved = f.iter().find(|x| x.code == "template.unresolved").unwrap();
        assert_eq!(unresolved.target, "env:api/API_URL");
        assert!(
            unresolved.message.contains("dev/api env API_URL"),
            "{unresolved:?}"
        );
        assert!(unresolved.message.contains("${API_HOST}"), "{unresolved:?}");
        let required = f.iter().find(|x| x.code == "template.required").unwrap();
        assert!(
            required
                .message
                .ends_with("set REGION for this environment"),
            "{required:?}"
        );

        api.env.retain(|e| e.key == "API_URL" || e.key == "OK");
        let mut w = ws(vec![api]);
        w.environments[0]
            .bindings
            .variables
            .insert("API_HOST".into(), "api.example.test".into());
        assert!(validate_workspace(&w).is_empty());
    }

    #[test]
    fn secrets_stay_out_of_build_args_commands_and_health_checks() {
        let mut web = svc("web");
        web.source = Source::Build {
            dockerfile: "Dockerfile".into(),
            context: ".".into(),
            args: [
                ("TOKEN".to_string(), "${API_TOKEN}".to_string()),
                ("DB".to_string(), "{{pg.url}}".to_string()),
                ("HOST".to_string(), "{{pg.host}}".to_string()),
            ]
            .into(),
            inputs: vec![],
            target: None,
        };
        web.command = vec!["serve".into(), "--db={{pg.password}}".into()];
        web.health_cmd = Some("check {{pg.url}}".into());
        let mut w = ws(vec![web, pg_with_password()]);
        w.environments[0]
            .bindings
            .secrets
            .insert("API_TOKEN".into(), "dev-API_TOKEN".into());
        let f = validate_workspace(&w);
        let refused: Vec<&Finding> = f
            .iter()
            .filter(|x| x.code == "template.secret_not_allowed")
            .collect();
        assert_eq!(refused.len(), 4, "{f:?}");
        assert!(
            refused
                .iter()
                .any(|x| x.message.contains("build arg TOKEN"))
        );
        assert!(refused.iter().any(|x| x.message.contains("build arg DB")));
        assert!(refused.iter().any(|x| x.message.contains("command")));
        assert!(refused.iter().any(|x| x.message.contains("health check")));
        assert!(!f.iter().any(|x| x.message.contains("build arg HOST")));

        // In an env value the same secret is fine: it is delivered as a podman secret.
        let mut api = svc("api");
        api.env = vec![EnvVar {
            key: "AUTH".into(),
            value: tpl("Bearer ${API_TOKEN}"),
        }];
        let mut w = ws(vec![api]);
        w.environments[0]
            .bindings
            .secrets
            .insert("API_TOKEN".into(), "dev-API_TOKEN".into());
        assert!(validate_workspace(&w).is_empty());
    }

    #[test]
    fn public_address_references() {
        let route = |domains: &[&str]| crate::Route {
            container_port: 80,
            block_port: 8100,
            visibility: crate::Visibility::Public,
            domains: domains
                .iter()
                .map(|d| crate::Domain {
                    name: d.to_string(),
                    public_ip: None,
                    tls: crate::TlsMode::Auto,
                })
                .collect(),
        };
        let mut app = svc("app");
        app.ports = vec![Port {
            container_port: 80,
            published: None,
        }];
        let mut api = svc("api");
        api.env = vec![
            EnvVar {
                key: "ORIGIN".into(),
                value: EnvValue::Ref("{{app.public_url}}".into()),
            },
            EnvVar {
                key: "CALLBACK".into(),
                value: tpl("{{app.public_url}}/auth/callback"),
            },
        ];
        let with = |domains: &[&str]| {
            let mut a = app.clone();
            a.routes = vec![route(domains)];
            validate_workspace(&ws(vec![a, api.clone()]))
        };
        assert!(with(&["app.example.test"]).is_empty());
        let w = {
            let mut a = app.clone();
            a.routes = vec![route(&["app.example.test"])];
            ws(vec![a, api.clone()])
        };
        assert_eq!(
            crate::refs::resolve_for_unit(&w, Env::Dev, "{{app.domain}}"),
            Some(crate::refs::RefValue::Plain("app.example.test".into()))
        );
        assert_eq!(
            crate::template::resolve_for_unit(
                &w,
                Env::Dev,
                "api",
                "CALLBACK",
                "{{app.public_url}}/cb"
            ),
            Ok(crate::refs::RefValue::Plain(
                "https://app.example.test/cb".into()
            ))
        );

        let none = with(&[]);
        assert_eq!(
            codes(&none),
            vec!["template.unresolved_ref", "env.public_address"],
            "{none:?}"
        );
        assert!(none[0].message.contains("no public domain"), "{none:?}");
        let several = with(&["a.example.test", "b.example.test"]);
        assert!(
            several.iter().all(|x| x
                .message
                .contains("2 public domains (a.example.test, b.example.test)")),
            "{several:?}"
        );
    }
}
