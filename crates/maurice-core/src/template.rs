//! Template values: literal text mixed with `${NAME}` variables and `{{service.field}}`
//! references, e.g. `https://${API_HOST}/v1` or `postgres://{{pg.host}}:5432/${DB}`.
//!
//! Syntax (a subset of compose interpolation; only the braced form, so a stray `$`
//! in an existing value stays text):
//!
//! - `${NAME}`: the value of NAME; an error when NAME is unknown
//! - `${NAME:-default}` / `${NAME-default}`: the default when NAME is unset or empty /
//!   unset; the default is itself a template
//! - `${NAME:?message}` / `${NAME?message}`: an error carrying `message` when NAME is
//!   unset or empty / unset
//! - `$$`: a literal `$`; any other `$` not followed by `{` is literal too
//! - `{{service.field}}`: a reference (see [`crate::refs`])
//!
//! `${NAME}` resolves in this order (design note §2.3): a variable of the environment,
//! a workspace variable (both already merged into [`Bindings::variables`]), a secret
//! (environment first, then workspace: [`Bindings::secrets`]), a built-in, the default.
//! A variable's value is a template of its own, so it can hold a reference. A name that
//! is both a variable and a secret is an error, not a silent choice.
//!
//! The result is a [`Resolved`]: text, or text and secrets. A template that touches a
//! secret or a credential-bearing reference is sensitive and is delivered like a
//! credential-bearing reference: composed at apply time into a Podman secret of its own
//! ([`template_secret_name`]), never written into a unit, a plan or the database. In a
//! build arg a sensitive value is refused, since it would end up in the image.

use crate::refs::{Piece, RefValue, Resolved};
use crate::{Bindings, Env, EnvValue, Service, Source, Workspace};
use std::collections::{BTreeMap, BTreeSet};

/// Built-ins available everywhere.
pub const BUILTINS: [&str; 4] = [
    "MAURICE_ENV",
    "MAURICE_WORKSPACE",
    "MAURICE_PROJECT",
    "MAURICE_SERVICE",
];

/// Built-ins only build args know: the commit is pinned when a deploy is planned.
pub const BUILD_BUILTINS: [&str; 2] = [
    crate::build_input::SOURCE_COMMIT,
    crate::build_input::MAURICE_GIT_SHA,
];

/// A variable name: `[A-Za-z_][A-Za-z0-9_]*`, like an env key.
pub fn is_variable_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// One part of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Var(Var),
    /// The whole `{{service.field}}`, braces included.
    Ref(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Var {
    pub name: String,
    pub op: Op,
    /// Default or error message; empty for [`Op::Plain`].
    pub arg: Vec<Part>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `${NAME}`
    Plain,
    /// `${NAME:-x}` (`empty` = also when set but empty) or `${NAME-x}`.
    Default { empty: bool },
    /// `${NAME:?msg}` or `${NAME?msg}`.
    Required { empty: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// Not a valid template; the text says where.
    Syntax(String),
    /// `${NAME}` without a default, and NAME is nowhere.
    Unresolved(String),
    /// `${NAME:?message}` and NAME is unset (or empty).
    Required { name: String, message: String },
    /// A `{{service.field}}` that does not resolve; the text says why.
    Ref(String),
    /// Variables that refer to each other in a circle.
    Cycle(String),
    /// NAME is both a variable and a secret.
    Ambiguous(String),
    /// A secret or credential would land where it is written down (a build arg).
    Sensitive,
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TemplateError::Syntax(m) => f.write_str(m),
            TemplateError::Unresolved(n) if BUILD_BUILTINS.contains(&n.as_str()) => write!(
                f,
                "${{{n}}} is only known in build args; give a default with ${{{n}:-…}}"
            ),
            TemplateError::Unresolved(n) => write!(
                f,
                "${{{n}}} is not a variable, a secret or a built-in; set it with \
                 `marik var set` or give a default with ${{{n}:-…}}"
            ),
            TemplateError::Required { name, message } if message.is_empty() => {
                write!(f, "${{{name}}} is required but not set")
            }
            TemplateError::Required { message, .. } => f.write_str(message),
            TemplateError::Ref(m) => f.write_str(m),
            TemplateError::Cycle(n) => write!(f, "variable {n} refers to itself"),
            TemplateError::Ambiguous(n) => {
                write!(f, "{n} is both a variable and a secret; rename one of them")
            }
            TemplateError::Sensitive => f.write_str(
                "it would carry a secret or a credential, which would be written into the \
                 image; pass it at run time through the environment instead",
            ),
        }
    }
}
impl std::error::Error for TemplateError {}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse a template.
pub fn parse(s: &str) -> Result<Vec<Part>, TemplateError> {
    let mut p = Parser {
        s: s.as_bytes(),
        src: s,
        i: 0,
    };
    let parts = p.parts(false)?;
    Ok(parts)
}

struct Parser<'a> {
    s: &'a [u8],
    src: &'a str,
    i: usize,
}

fn push_text(parts: &mut Vec<Part>, t: &str) {
    if t.is_empty() {
        return;
    }
    match parts.last_mut() {
        Some(Part::Text(prev)) => prev.push_str(t),
        _ => parts.push(Part::Text(t.to_string())),
    }
}

impl Parser<'_> {
    fn err(&self, what: &str) -> TemplateError {
        TemplateError::Syntax(format!(
            "{what} at character {} of '{}'",
            self.i + 1,
            self.src
        ))
    }

    /// Parts up to the end, or (`nested`) up to the `}` that closes a `${…}`, which is
    /// consumed. Bare braces inside a default nest, so `${X:-{"a":1}}` keeps its JSON.
    fn parts(&mut self, nested: bool) -> Result<Vec<Part>, TemplateError> {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        let mut start = self.i;
        while self.i < self.s.len() {
            let rest = &self.s[self.i..];
            if rest.starts_with(b"$$") {
                push_text(&mut parts, &self.src[start..self.i]);
                push_text(&mut parts, "$");
                self.i += 2;
                start = self.i;
            } else if rest.starts_with(b"${") {
                push_text(&mut parts, &self.src[start..self.i]);
                self.i += 2;
                parts.push(Part::Var(self.var()?));
                start = self.i;
            } else if rest.starts_with(b"{{") {
                push_text(&mut parts, &self.src[start..self.i]);
                let end = self.src[self.i..]
                    .find("}}")
                    .ok_or_else(|| self.err("'{{' without '}}'"))?;
                let r = &self.src[self.i..self.i + end + 2];
                if crate::validate::parse_ref(r).is_none() || r[2..r.len() - 2].contains('{') {
                    return Err(
                        self.err(&format!("'{r}' is not a {{{{service.field}}}} reference"))
                    );
                }
                parts.push(Part::Ref(r.to_string()));
                self.i += end + 2;
                start = self.i;
            } else if nested && rest[0] == b'{' {
                depth += 1;
                self.i += 1;
            } else if nested && rest[0] == b'}' {
                if depth == 0 {
                    push_text(&mut parts, &self.src[start..self.i]);
                    self.i += 1;
                    return Ok(parts);
                }
                depth -= 1;
                self.i += 1;
            } else {
                // Step over a whole character so slicing stays on boundaries.
                self.i += self.src[self.i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if nested {
            return Err(self.err("'${' without a closing '}'"));
        }
        push_text(&mut parts, &self.src[start..self.i]);
        Ok(parts)
    }

    /// After `${`: a name, then `}` or an operator and its argument.
    fn var(&mut self) -> Result<Var, TemplateError> {
        let start = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
        {
            self.i += 1;
        }
        let name = &self.src[start..self.i];
        if name.is_empty() || name.as_bytes()[0].is_ascii_digit() {
            return Err(self.err("'${' must be followed by a variable name"));
        }
        let name = name.to_string();
        let rest = &self.s[self.i..];
        let op = if rest.starts_with(b"}") {
            self.i += 1;
            return Ok(Var {
                name,
                op: Op::Plain,
                arg: vec![],
            });
        } else if rest.starts_with(b":-") {
            self.i += 2;
            Op::Default { empty: true }
        } else if rest.starts_with(b"-") {
            self.i += 1;
            Op::Default { empty: false }
        } else if rest.starts_with(b":?") {
            self.i += 2;
            Op::Required { empty: true }
        } else if rest.starts_with(b"?") {
            self.i += 1;
            Op::Required { empty: false }
        } else {
            return Err(self.err(&format!(
                "unexpected character after ${{{name}; use }}, :-, -, :? or ?"
            )));
        };
        let arg = self.parts(true)?;
        Ok(Var { name, op, arg })
    }
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

/// Commit values for build args, once a deploy has pinned them. `None` leaves the
/// built-in as `${NAME}`: the input hash is computed before `SOURCE_COMMIT` is known
/// and hashes it as written (it follows from the hashed inputs anyway).
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildValues<'a> {
    pub git_sha: Option<&'a str>,
    pub source_commit: Option<&'a str>,
}

/// Where a template is resolved.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    pub ws: &'a Workspace,
    pub env: Env,
    /// The service the value belongs to, for `MAURICE_SERVICE` and `MAURICE_PROJECT`.
    pub service: &'a str,
    /// `Some` in build args: the commit built-ins exist there.
    pub build: Option<BuildValues<'a>>,
}

static EMPTY: std::sync::OnceLock<Bindings> = std::sync::OnceLock::new();

impl<'a> Context<'a> {
    pub fn env_value(ws: &'a Workspace, env: Env, service: &'a str) -> Self {
        Context {
            ws,
            env,
            service,
            build: None,
        }
    }

    pub fn build_arg(ws: &'a Workspace, env: Env, service: &'a str, v: BuildValues<'a>) -> Self {
        Context {
            ws,
            env,
            service,
            build: Some(v),
        }
    }

    fn bindings(&self) -> &'a Bindings {
        self.ws
            .environment(self.env)
            .map(|e| &e.bindings)
            .unwrap_or_else(|| EMPTY.get_or_init(Bindings::default))
    }

    /// What NAME is bound to, before defaults. `Ok(None)` = unset.
    fn lookup(
        &self,
        name: &str,
        stack: &mut Vec<String>,
    ) -> Result<Option<Resolved>, TemplateError> {
        let b = self.bindings();
        let var = b.variables.get(name);
        let secret = b.secrets.get(name);
        if var.is_some() && secret.is_some() {
            return Err(TemplateError::Ambiguous(name.to_string()));
        }
        if let Some(v) = var {
            if stack.iter().any(|n| n == name) {
                return Err(TemplateError::Cycle(name.to_string()));
            }
            stack.push(name.to_string());
            let parts = parse(v).map_err(|e| match e {
                TemplateError::Syntax(m) => TemplateError::Syntax(format!("variable {name}: {m}")),
                e => e,
            })?;
            let r = self.eval(&parts, stack);
            stack.pop();
            return r.map(Some);
        }
        if let Some(podman) = secret {
            return Ok(Some(Resolved {
                pieces: vec![Piece::Secret {
                    name: podman.clone(),
                    url_encode: false,
                }],
                sensitive: true,
            }));
        }
        let text = |s: String| {
            Ok(Some(Resolved {
                pieces: vec![Piece::Text(s)],
                sensitive: false,
            }))
        };
        match name {
            "MAURICE_ENV" => return text(self.env.to_string()),
            "MAURICE_WORKSPACE" => return text(self.ws.name.clone()),
            "MAURICE_SERVICE" => return text(self.service.to_string()),
            "MAURICE_PROJECT" => {
                let project = self.ws.environment(self.env).and_then(|e| {
                    e.projects
                        .iter()
                        .find(|p| p.services.iter().any(|s| s.name == self.service))
                });
                if let Some(p) = project {
                    return text(p.name.clone());
                }
            }
            _ => {}
        }
        if let Some(b) = self.build {
            let value = match name {
                crate::build_input::SOURCE_COMMIT => Some(b.source_commit),
                crate::build_input::MAURICE_GIT_SHA => Some(b.git_sha),
                _ => None,
            };
            if let Some(v) = value {
                return text(
                    v.map(str::to_string)
                        .unwrap_or_else(|| format!("${{{name}}}")),
                );
            }
        }
        Ok(None)
    }

    fn eval(&self, parts: &[Part], stack: &mut Vec<String>) -> Result<Resolved, TemplateError> {
        let mut pieces = Vec::new();
        let mut sensitive = false;
        for part in parts {
            let r = match part {
                Part::Text(t) => Resolved {
                    pieces: vec![Piece::Text(t.clone())],
                    sensitive: false,
                },
                Part::Ref(r) => crate::refs::resolve(self.ws, self.env, r).ok_or_else(|| {
                    TemplateError::Ref(
                        crate::refs::unresolved_reason(self.ws, self.env, r)
                            .unwrap_or_else(|| format!("reference '{r}' does not resolve")),
                    )
                })?,
                Part::Var(v) => {
                    let found = self.lookup(&v.name, stack)?;
                    let empty = |r: &Resolved| r.plain().is_some_and(|t| t.is_empty());
                    match (v.op, found) {
                        (Op::Plain, Some(r)) => r,
                        (Op::Plain, None) => return Err(TemplateError::Unresolved(v.name.clone())),
                        (Op::Default { empty: e }, Some(r)) if !(e && empty(&r)) => r,
                        (Op::Default { .. }, _) => self.eval(&v.arg, stack)?,
                        (Op::Required { empty: e }, Some(r)) if !(e && empty(&r)) => r,
                        (Op::Required { .. }, _) => {
                            let message = self
                                .eval(&v.arg, stack)
                                .ok()
                                .and_then(|m| m.plain())
                                .unwrap_or_default();
                            return Err(TemplateError::Required {
                                name: v.name.clone(),
                                message,
                            });
                        }
                    }
                }
            };
            sensitive |= r.sensitive;
            pieces.extend(r.pieces);
        }
        Ok(Resolved {
            pieces: crate::refs::merge_text(pieces),
            sensitive,
        })
    }
}

/// Resolve a template.
pub fn resolve(cx: &Context<'_>, template: &str) -> Result<Resolved, TemplateError> {
    let parts = parse(template)?;
    cx.eval(&parts, &mut Vec::new())
}

/// Podman secret that carries a sensitive template value of one env var. Workspace
/// secrets are `<env>-<name>` / `ws-<name>` and references `ref-…`, so `tpl-` cannot
/// collide with either.
pub fn template_secret_name(env: Env, service: &str, key: &str) -> String {
    format!("tpl-{env}-{service}-{key}")
}

/// An env template as written into a unit: plain text, or the Podman secret that
/// carries a sensitive value (composed at apply time).
pub fn resolve_for_unit(
    ws: &Workspace,
    env: Env,
    service: &str,
    key: &str,
    template: &str,
) -> Result<RefValue, TemplateError> {
    let r = resolve(&Context::env_value(ws, env, service), template)?;
    Ok(match r.plain() {
        Some(v) => RefValue::Plain(v),
        None => RefValue::Secret(template_secret_name(env, service, key)),
    })
}

/// A service's build args with every template resolved. A sensitive value is refused:
/// build args are recorded in the image. Errors come back per key.
pub fn resolve_build_args(
    ws: &Workspace,
    env: Env,
    svc: &Service,
    values: BuildValues<'_>,
) -> Result<BTreeMap<String, String>, Vec<(String, TemplateError)>> {
    let Source::Build { args, .. } = &svc.source else {
        return Ok(BTreeMap::new());
    };
    let cx = Context::build_arg(ws, env, &svc.name, values);
    let mut out = BTreeMap::new();
    let mut errors = Vec::new();
    for (k, v) in args {
        match resolve(&cx, v) {
            Ok(r) => match r.plain() {
                Some(t) => {
                    out.insert(k.clone(), t);
                }
                None => errors.push((k.clone(), TemplateError::Sensitive)),
            },
            Err(e) => errors.push((k.clone(), e)),
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// Variable and secret names a template uses, following variables into their values.
/// Built-ins and unknown names are included as written.
pub fn names_used(bindings: &Bindings, template: &str) -> BTreeSet<String> {
    fn walk(b: &Bindings, parts: &[Part], out: &mut BTreeSet<String>) {
        for p in parts {
            if let Part::Var(v) = p {
                if out.insert(v.name.clone())
                    && let Some(value) = b.variables.get(&v.name)
                    && let Ok(inner) = parse(value)
                {
                    walk(b, &inner, out);
                }
                walk(b, &v.arg, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    if let Ok(parts) = parse(template) {
        walk(bindings, &parts, &mut out);
    }
    out
}

/// `{{service.field}}` references a template contains directly (not through variables).
pub fn refs_in(template: &str) -> Vec<String> {
    fn walk(parts: &[Part], out: &mut Vec<String>) {
        for p in parts {
            match p {
                Part::Ref(r) => out.push(r.clone()),
                Part::Var(v) => walk(&v.arg, out),
                Part::Text(_) => {}
            }
        }
    }
    let mut out = Vec::new();
    if let Ok(parts) = parse(template) {
        walk(&parts, &mut out);
    }
    out
}

/// `{{service.field}}` references a template reaches: its own and those in the values
/// of the variables it uses, followed through variables that use other variables.
pub fn refs_reached(bindings: &Bindings, template: &str) -> Vec<String> {
    let mut out = refs_in(template);
    for name in names_used(bindings, template) {
        if let Some(value) = bindings.variables.get(&name) {
            out.extend(refs_in(value));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Where a service uses a name: in env values, in build args.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub env: bool,
    pub build: bool,
}

/// Whether a service's templates use `name` (directly or through other variables).
pub fn usage(bindings: &Bindings, svc: &Service, name: &str) -> Usage {
    let env = svc.env.iter().any(|e| match &e.value {
        EnvValue::Template(t) => names_used(bindings, t).contains(name),
        _ => false,
    });
    let build = match &svc.source {
        Source::Build { args, .. } => args
            .values()
            .any(|v| names_used(bindings, v).contains(name)),
        Source::Image { .. } => false,
    };
    Usage { env, build }
}

/// Whether a service's env values or build args use the public address of `of`
/// (`{{of.domain}}`, `{{of.public_url}}`): directly, inside a template or through the
/// variables a template uses. Such values change when `of`'s routes or domains do.
pub fn public_address_usage(bindings: &Bindings, svc: &Service, of: &str) -> Usage {
    let hits = |refs: &[String]| {
        refs.iter().any(|r| {
            crate::validate::parse_ref(r)
                .is_some_and(|(t, f)| t == of && matches!(f, "domain" | "public_url"))
        })
    };
    let env = svc.env.iter().any(|e| match &e.value {
        EnvValue::Ref(r) => hits(std::slice::from_ref(r)),
        EnvValue::Template(t) => hits(&refs_reached(bindings, t)),
        _ => false,
    });
    let build = match &svc.source {
        Source::Build { args, .. } => args.values().any(|v| hits(&refs_reached(bindings, v))),
        Source::Image { .. } => false,
    };
    Usage { env, build }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refs::Piece;
    use crate::*;

    fn svc(name: &str, image: &str, kind: ServiceKind, env: Vec<(&str, EnvValue)>) -> Service {
        Service {
            name: name.into(),
            kind,
            source: Source::Image {
                reference: image.into(),
            },
            ports: vec![Port {
                container_port: 5432,
                published: None,
            }],
            env: env
                .into_iter()
                .map(|(k, v)| EnvVar {
                    key: k.into(),
                    value: v,
                })
                .collect(),
            volumes: vec![],
            resources: Resources::default(),
            isolated: false,
            health_cmd: None,
            health: HealthTiming::default(),
            command: vec![],
            ulimits: vec![],
            routes: vec![],
            depends_on: vec![],
            hardening: Default::default(),
        }
    }

    fn built(name: &str, args: &[(&str, &str)]) -> Service {
        let mut s = svc(name, "", ServiceKind::Stateless, vec![]);
        s.source = Source::Build {
            dockerfile: "Dockerfile".into(),
            context: ".".into(),
            args: args
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            inputs: vec![],
            target: None,
        };
        s
    }

    fn pg() -> Service {
        svc(
            "pg",
            "docker.io/library/postgres:18",
            ServiceKind::Stateful,
            vec![
                ("POSTGRES_USER", EnvValue::Literal("app".into())),
                (
                    "POSTGRES_PASSWORD",
                    EnvValue::Secret("dev-pg_password".into()),
                ),
            ],
        )
    }

    fn ws(services: Vec<Service>, vars: &[(&str, &str)], secrets: &[(&str, &str)]) -> Workspace {
        Workspace {
            name: "shop".into(),
            unix_user: "ws-shop".into(),
            uid: 60001,
            subuid_start: 1_000_000,
            subuid_len: 65536,
            home: "/srv/ws/shop".into(),
            cpu_slice: None,
            port_block: PortBlock {
                start: 20000,
                size: 500,
            },
            environments: vec![Environment {
                env: Env::Dev,
                projects: vec![Project {
                    name: "store".into(),
                    git_repo: None,
                    services,
                }],
                bindings: Bindings {
                    variables: vars
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    secrets: secrets
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                },
            }],
        }
    }

    fn plain(w: &Workspace, t: &str) -> Result<String, TemplateError> {
        resolve(&Context::env_value(w, Env::Dev, "api"), t).map(|r| r.plain().expect("plain"))
    }

    #[test]
    fn parsing() {
        assert_eq!(
            parse("no vars").unwrap(),
            vec![Part::Text("no vars".into())]
        );
        // `$$` is a dollar; a `$` not followed by `{` stays text.
        assert_eq!(
            parse("a$$b $5 $x ${A}").unwrap(),
            vec![
                Part::Text("a$b $5 $x ".into()),
                Part::Var(Var {
                    name: "A".into(),
                    op: Op::Plain,
                    arg: vec![]
                })
            ]
        );
        assert_eq!(parse("$${A}").unwrap(), vec![Part::Text("${A}".into())]);
        // Bare braces nest inside a default; a nested variable and a reference too.
        let p = parse(r#"${J:-{"a":{"b":1}}}!"#).unwrap();
        assert_eq!(
            p,
            vec![
                Part::Var(Var {
                    name: "J".into(),
                    op: Op::Default { empty: true },
                    arg: vec![Part::Text(r#"{"a":{"b":1}}"#.into())]
                }),
                Part::Text("!".into())
            ]
        );
        let p = parse("${A-${B:?need B}}/{{pg.host}}").unwrap();
        let Part::Var(v) = &p[0] else { panic!() };
        assert_eq!(v.op, Op::Default { empty: false });
        assert!(
            matches!(&v.arg[0], Part::Var(b) if b.name == "B" && b.op == Op::Required { empty: true })
        );
        assert_eq!(p[2], Part::Ref("{{pg.host}}".into()));
        // A lone closing brace outside `${…}` is text.
        assert_eq!(parse("a}b").unwrap(), vec![Part::Text("a}b".into())]);
        assert_eq!(parse("ü${A}é").unwrap().len(), 3);
        for bad in [
            "${",
            "${A",
            "${1A}",
            "${}",
            "${A!x}",
            "{{pg}}",
            "{{pg.host",
            "${A:-{x}",
        ] {
            assert!(
                matches!(parse(bad), Err(TemplateError::Syntax(_))),
                "{bad} should not parse"
            );
        }
    }

    #[test]
    fn resolution_order_and_defaults() {
        let w = ws(
            vec![pg()],
            &[
                ("API_HOST", "api.example.test"),
                ("EMPTY", ""),
                // A variable wins over a built-in of the same name.
                ("MAURICE_SERVICE", "custom"),
                ("DB", "{{pg.host}}:${PORT:-5432}"),
            ],
            &[("TOKEN", "dev-token")],
        );
        assert_eq!(
            plain(&w, "https://${API_HOST}/v1").unwrap(),
            "https://api.example.test/v1"
        );
        assert_eq!(
            plain(&w, "${MAURICE_SERVICE}/${MAURICE_ENV}/${MAURICE_WORKSPACE}").unwrap(),
            "custom/dev/shop"
        );
        assert_eq!(
            plain(&w, "${DB}").unwrap(),
            "pg:5432",
            "a variable holds a reference"
        );
        assert_eq!(plain(&w, "${MISSING:-fallback}").unwrap(), "fallback");
        assert_eq!(plain(&w, "${EMPTY:-x}").unwrap(), "x", ":- also when empty");
        assert_eq!(plain(&w, "${EMPTY-x}").unwrap(), "", "- only when unset");
        assert_eq!(
            plain(&w, "${MISSING-${API_HOST}}").unwrap(),
            "api.example.test"
        );
        assert_eq!(
            plain(&w, "${API_HOST:?unused}").unwrap(),
            "api.example.test"
        );
        assert_eq!(
            plain(&w, "${MISSING}"),
            Err(TemplateError::Unresolved("MISSING".into()))
        );
        assert_eq!(
            plain(&w, "${MISSING:?set MISSING to the public host}"),
            Err(TemplateError::Required {
                name: "MISSING".into(),
                message: "set MISSING to the public host".into()
            })
        );
        assert!(matches!(
            plain(&w, "${EMPTY:?}"),
            Err(TemplateError::Required { .. })
        ));
        assert_eq!(plain(&w, "${EMPTY?}").unwrap(), "");
        // Build-only built-ins say so outside build args.
        let e = plain(&w, "${SOURCE_COMMIT}").unwrap_err();
        assert!(e.to_string().contains("only known in build args"), "{e}");
        assert!(matches!(
            plain(&w, "{{nope.host}}"),
            Err(TemplateError::Ref(_))
        ));
    }

    #[test]
    fn cycles_and_ambiguous_names() {
        let w = ws(
            vec![],
            &[("A", "${B}"), ("B", "x${A}"), ("S", "v")],
            &[("S", "dev-s")],
        );
        assert_eq!(plain(&w, "${A}"), Err(TemplateError::Cycle("A".into())));
        assert_eq!(
            plain(&w, "${S:-d}"),
            Err(TemplateError::Ambiguous("S".into()))
        );
    }

    #[test]
    fn secrets_taint_the_value() {
        let w = ws(
            vec![pg()],
            &[("DB_NAME", "shop"), ("PASS", "${DB_PASSWORD}")],
            &[("DB_PASSWORD", "dev-db_password")],
        );
        // Plain text stays an Environment= value.
        assert_eq!(
            resolve_for_unit(
                &w,
                Env::Dev,
                "api",
                "DSN",
                "postgres://{{pg.host}}:5432/${DB_NAME}"
            ),
            Ok(RefValue::Plain("postgres://pg:5432/shop".into()))
        );
        // A secret, directly or through a variable, makes it a podman secret of its own.
        for t in ["user:${DB_PASSWORD}@x", "user:${PASS}@x"] {
            assert_eq!(
                resolve_for_unit(&w, Env::Dev, "api", "DSN", t),
                Ok(RefValue::Secret("tpl-dev-api-DSN".into()))
            );
            let r = resolve(&Context::env_value(&w, Env::Dev, "api"), t).unwrap();
            assert!(r.sensitive);
            assert_eq!(
                r.compose(&|n| (n == "dev-db_password").then(|| "p@ss".to_string())),
                Some("user:p@ss@x".into())
            );
        }
        // So does a credential-bearing reference.
        let r = resolve(
            &Context::env_value(&w, Env::Dev, "api"),
            "{{pg.url}}?sslmode=disable",
        )
        .unwrap();
        assert!(r.sensitive);
        assert!(r.pieces.iter().any(|p| matches!(p, Piece::Secret { .. })));
        assert_eq!(
            resolve_for_unit(
                &w,
                Env::Dev,
                "api",
                "DATABASE_URL",
                "{{pg.url}}?sslmode=disable"
            ),
            Ok(RefValue::Secret("tpl-dev-api-DATABASE_URL".into()))
        );
    }

    #[test]
    fn build_args_refuse_secrets_and_resolve_builtins() {
        let api = built(
            "web",
            &[
                ("API_URL", "https://${API_HOST}/v1"),
                ("REV", "${SOURCE_COMMIT}-${MAURICE_GIT_SHA}"),
                ("PLAIN", "x"),
            ],
        );
        let w = ws(
            vec![pg(), api.clone()],
            &[("API_HOST", "api.example.test")],
            &[("KEY", "dev-key")],
        );
        let deferred = resolve_build_args(&w, Env::Dev, &api, BuildValues::default()).unwrap();
        assert_eq!(deferred["API_URL"], "https://api.example.test/v1");
        assert_eq!(deferred["REV"], "${SOURCE_COMMIT}-${MAURICE_GIT_SHA}");
        let hashed = resolve_build_args(
            &w,
            Env::Dev,
            &api,
            BuildValues {
                git_sha: Some("bbb"),
                source_commit: None,
            },
        )
        .unwrap();
        assert_eq!(hashed["REV"], "${SOURCE_COMMIT}-bbb");
        let full = resolve_build_args(
            &w,
            Env::Dev,
            &api,
            BuildValues {
                git_sha: Some("bbb"),
                source_commit: Some("aaa"),
            },
        )
        .unwrap();
        assert_eq!(full["REV"], "aaa-bbb");

        for bad in ["${KEY}", "{{pg.password}}", "{{pg.url}}"] {
            let s = built("web", &[("X", bad)]);
            let w = ws(vec![pg(), s.clone()], &[], &[("KEY", "dev-key")]);
            assert_eq!(
                resolve_build_args(&w, Env::Dev, &s, BuildValues::default()),
                Err(vec![("X".to_string(), TemplateError::Sensitive)]),
                "{bad}"
            );
        }
        // A plain reference is fine.
        let s = built("web", &[("X", "{{pg.host}}")]);
        let w = ws(vec![pg(), s.clone()], &[], &[]);
        assert_eq!(
            resolve_build_args(&w, Env::Dev, &s, BuildValues::default()).unwrap()["X"],
            "pg"
        );
    }

    #[test]
    fn a_variable_in_a_build_arg_changes_only_that_services_hash() {
        use crate::build_input::{BuildInputs, TreeEntry, input_hash};
        let tree = vec![
            TreeEntry {
                path: "Dockerfile".into(),
                oid: "d1".into(),
            },
            TreeEntry {
                path: "src/main.ts".into(),
                oid: "s1".into(),
            },
        ];
        let web = built("web", &[("VITE_API_URL", "https://${API_HOST}/v1")]);
        let admin = built("admin", &[("TITLE", "Admin")]);
        let hash = |host: &str, s: &Service| {
            let w = ws(vec![web.clone(), admin.clone()], &[("API_HOST", host)], &[]);
            let args = resolve_build_args(
                &w,
                Env::Dev,
                s,
                BuildValues {
                    git_sha: Some("abc"),
                    source_commit: None,
                },
            )
            .unwrap();
            input_hash(
                &tree,
                &BuildInputs {
                    dockerfile: "Dockerfile",
                    context: ".",
                    target: None,
                    patterns: &[],
                    args: &args,
                },
            )
            .unwrap()
            .hash
        };
        assert_ne!(hash("a.example.test", &web), hash("b.example.test", &web));
        assert_eq!(
            hash("a.example.test", &admin),
            hash("b.example.test", &admin)
        );
        let w = ws(vec![web.clone(), admin.clone()], &[("API_HOST", "x")], &[]);
        let b = &w.environments[0].bindings;
        assert_eq!(
            usage(b, &web, "API_HOST"),
            Usage {
                env: false,
                build: true
            }
        );
        assert_eq!(usage(b, &admin, "API_HOST"), Usage::default());
    }

    #[test]
    fn names_are_followed_through_variables() {
        let b = Bindings {
            variables: [("URL", "https://${HOST}/"), ("HOST", "h")]
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            secrets: Default::default(),
        };
        let used = names_used(&b, "${URL}${X:-${Y}}");
        assert_eq!(
            used.into_iter().collect::<Vec<_>>(),
            ["HOST", "URL", "X", "Y"]
        );
        assert_eq!(
            refs_in("a{{pg.host}}${X:-{{pg.port}}}"),
            ["{{pg.host}}", "{{pg.port}}"]
        );
        assert!(is_variable_name("API_HOST") && is_variable_name("_x1"));
        assert!(!is_variable_name("1A") && !is_variable_name("A-B") && !is_variable_name(""));
    }

    #[test]
    fn refs_are_reached_through_variables() {
        let mut b = Bindings::default();
        b.variables
            .insert("DB_HOST".into(), "{{postgres.host}}".into());
        b.variables.insert(
            "DSN".into(),
            "postgres://${DB_HOST}:{{postgres.port}}/app".into(),
        );
        b.variables.insert("UNUSED".into(), "{{redis.url}}".into());
        assert_eq!(
            refs_reached(&b, "${DSN}?x={{api.domain}}"),
            ["{{api.domain}}", "{{postgres.host}}", "{{postgres.port}}"]
        );
        assert!(refs_reached(&b, "plain").is_empty());
    }

    #[test]
    fn public_address_usage_follows_variables() {
        let mut b = Bindings::default();
        b.variables
            .insert("API_URL".into(), "{{api.public_url}}/v1".into());
        let mut web = svc("web", "img", ServiceKind::Stateless, vec![]);
        web.env = vec![EnvVar {
            key: "API".into(),
            value: EnvValue::Template("${API_URL}".into()),
        }];
        assert_eq!(
            public_address_usage(&b, &web, "api"),
            Usage {
                env: true,
                build: false
            }
        );
        assert_eq!(public_address_usage(&b, &web, "web"), Usage::default());
        web.env = vec![EnvVar {
            key: "HOST".into(),
            value: EnvValue::Ref("{{api.domain}}".into()),
        }];
        assert!(public_address_usage(&b, &web, "api").env);
        web.env = vec![EnvVar {
            key: "HOST".into(),
            value: EnvValue::Ref("{{api.host}}".into()),
        }];
        assert!(!public_address_usage(&b, &web, "api").env);
        let mut built = web.clone();
        built.env.clear();
        built.source = Source::Build {
            dockerfile: "Dockerfile".into(),
            context: ".".into(),
            args: [("VITE_API_URL".to_string(), "${API_URL}".to_string())].into(),
            inputs: vec![],
            target: None,
        };
        assert!(public_address_usage(&b, &built, "api").build);
    }
}
