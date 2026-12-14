//! `{{service.field}}` references between services of one environment.
//!
//! A reference resolves to pieces of text and secret names. When it carries
//! credentials (a password, or a user or database kept in a secret) its value must
//! never reach a unit file, a plan or the database: the panel composes it at apply
//! time from the decrypted secrets and hands it to Podman as a secret of its own,
//! named by [`ref_secret_name`]. Everything else resolves to plain text.
//!
//! Credentials come from the well-known environment variables of the images:
//! `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_DB` for PostgreSQL;
//! `REDIS_PASSWORD`, `VALKEY_PASSWORD` or `DFLY_requirepass` for Redis-compatible
//! stores. Each may be a literal or a secret.
//!
//! `host`, `port` and `url` name the service inside the environment network. The
//! public address comes from the service's edge route: `domain` is its one public
//! domain and `public_url` the matching `https://` (or `http://` with TLS off) URL.

use crate::{Env, EnvValue, Service, ServiceKind, Source, TlsMode, Visibility, Workspace};

/// Fields a reference can ask for.
pub const FIELDS: [&str; 8] = [
    "host",
    "port",
    "url",
    "user",
    "password",
    "database",
    "domain",
    "public_url",
];

/// Public domains attached to a service's routes, in route order.
pub fn public_domains(svc: &Service) -> Vec<&crate::Domain> {
    svc.routes
        .iter()
        .filter(|r| r.visibility == Visibility::Public)
        .flat_map(|r| r.domains.iter())
        .collect()
}

/// Why a reference does not resolve, for a finding; `None` when it does.
pub fn unresolved_reason(ws: &Workspace, env: Env, r: &str) -> Option<String> {
    if resolve(ws, env, r).is_some() {
        return None;
    }
    let Some((svc_name, field)) = crate::validate::parse_ref(r) else {
        return Some(format!(
            "reference '{r}' must look like {{{{service.field}}}}"
        ));
    };
    let Some(svc) = ws
        .environment(env)
        .and_then(|e| e.services().find(|s| s.name == svc_name))
    else {
        return Some(format!(
            "reference '{r}' points at unknown service '{svc_name}' in {env}"
        ));
    };
    if !FIELDS.contains(&field) {
        return Some(format!(
            "reference '{r}' asks for '{field}'; one of {}",
            FIELDS.join(", ")
        ));
    }
    if matches!(field, "domain" | "public_url") {
        let domains = public_domains(svc);
        return Some(if domains.is_empty() {
            format!("reference '{r}': '{svc_name}' has no public domain; expose it with one first")
        } else {
            format!(
                "reference '{r}': '{svc_name}' has {} public domains ({}); keep the one \
                 you mean in a variable instead",
                domains.len(),
                domains
                    .iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
    }
    Some(format!("reference '{r}' has no value for '{svc_name}'"))
}

/// One part of a resolved value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    /// Value of a Podman secret (by its Podman name), percent-encoded when it goes
    /// into a URL.
    Secret {
        name: String,
        url_encode: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub pieces: Vec<Piece>,
    /// Carries a credential even if every piece is text (a literal password).
    pub sensitive: bool,
}

impl Resolved {
    fn text(s: impl Into<String>) -> Self {
        Resolved {
            pieces: vec![Piece::Text(s.into())],
            sensitive: false,
        }
    }

    /// The value, when it carries no credentials and may be written into a unit.
    pub fn plain(&self) -> Option<String> {
        if self.sensitive {
            return None;
        }
        self.pieces
            .iter()
            .map(|p| match p {
                Piece::Text(t) => Some(t.as_str()),
                Piece::Secret { .. } => None,
            })
            .collect()
    }

    /// Podman names of the secrets the value is built from.
    pub fn secret_names(&self) -> impl Iterator<Item = &str> {
        self.pieces.iter().filter_map(|p| match p {
            Piece::Secret { name, .. } => Some(name.as_str()),
            Piece::Text(_) => None,
        })
    }

    /// The full value, with secrets looked up by Podman name. Apply time only.
    pub fn compose(&self, secret: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        let mut out = String::new();
        for p in &self.pieces {
            match p {
                Piece::Text(t) => out.push_str(t),
                Piece::Secret { name, url_encode } => {
                    let v = secret(name)?;
                    if *url_encode {
                        out.push_str(&percent_encode(&v));
                    } else {
                        out.push_str(&v);
                    }
                }
            }
        }
        Some(out)
    }
}

/// What a reference becomes in a unit: a literal value or the name of the Podman
/// secret that carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefValue {
    Plain(String),
    Secret(String),
}

/// Podman secret that carries a credential-bearing reference. Workspace secrets are
/// named `<env>-<name>` or `ws-<name>`, so the `ref-` prefix cannot collide.
pub fn ref_secret_name(env: Env, service: &str, field: &str) -> String {
    format!("ref-{env}-{service}-{field}")
}

/// Resolve a reference for use in a unit; `None` when it cannot be resolved.
pub fn resolve_for_unit(ws: &Workspace, env: Env, r: &str) -> Option<RefValue> {
    let resolved = resolve(ws, env, r)?;
    Some(match resolved.plain() {
        Some(v) => RefValue::Plain(v),
        None => {
            let (svc, field) = crate::validate::parse_ref(r)?;
            RefValue::Secret(ref_secret_name(env, svc, field))
        }
    })
}

/// What kind of server a service is, for `url` and the credential fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Postgres,
    Redis,
    Other,
}

const PG_PASSWORD: &str = "POSTGRES_PASSWORD";
const PG_USER: &str = "POSTGRES_USER";
const PG_DB: &str = "POSTGRES_DB";
const REDIS_PASSWORDS: [&str; 3] = ["REDIS_PASSWORD", "VALKEY_PASSWORD", "DFLY_requirepass"];

/// By image name, or for stateful services by the credential variables they declare
/// (images like `pgvector/pgvector` or `timescale/timescaledb` take the same env).
pub fn engine_of(svc: &Service) -> Engine {
    let image = match &svc.source {
        Source::Image { reference } => reference.as_str(),
        Source::Build { .. } => "",
    };
    let has = |k: &str| svc.env.iter().any(|e| e.key == k);
    let stateful = svc.kind == ServiceKind::Stateful;
    if ["postgres", "postgis", "pgvector", "timescale"]
        .iter()
        .any(|n| image.contains(n))
        || (stateful && (has(PG_PASSWORD) || has(PG_USER)))
    {
        Engine::Postgres
    } else if ["dragonfly", "valkey", "redis", "keydb"]
        .iter()
        .any(|n| image.contains(n))
        || (stateful && REDIS_PASSWORDS.iter().any(|k| has(k)))
    {
        Engine::Redis
    } else {
        Engine::Other
    }
}

/// A credential: a literal or a Podman secret name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cred {
    Literal(String),
    Secret(String),
}

impl Cred {
    fn piece(&self, url_encode: bool) -> Piece {
        match self {
            Cred::Literal(v) if url_encode => Piece::Text(percent_encode(v)),
            Cred::Literal(v) => Piece::Text(v.clone()),
            Cred::Secret(name) => Piece::Secret {
                name: name.clone(),
                url_encode,
            },
        }
    }
}

/// A service's own value for an env var; references are not followed.
fn env_cred(svc: &Service, key: &str) -> Option<Cred> {
    svc.env
        .iter()
        .find(|e| e.key == key)
        .and_then(|e| match &e.value {
            EnvValue::Literal(v) if !v.is_empty() => Some(Cred::Literal(v.clone())),
            EnvValue::Secret(name) => Some(Cred::Secret(name.clone())),
            _ => None,
        })
}

struct Credentials {
    user: Option<Cred>,
    password: Option<Cred>,
    database: Option<Cred>,
}

fn credentials(svc: &Service, engine: Engine) -> Credentials {
    match engine {
        Engine::Postgres => {
            // The official image: the user defaults to `postgres`, the database to the user.
            let user = env_cred(svc, PG_USER).unwrap_or(Cred::Literal("postgres".into()));
            let database = env_cred(svc, PG_DB).unwrap_or_else(|| user.clone());
            Credentials {
                user: Some(user),
                password: env_cred(svc, PG_PASSWORD),
                database: Some(database),
            }
        }
        Engine::Redis => Credentials {
            user: None,
            password: REDIS_PASSWORDS.iter().find_map(|k| env_cred(svc, k)),
            database: None,
        },
        Engine::Other => Credentials {
            user: None,
            password: None,
            database: None,
        },
    }
}

/// Resolve `{{service.field}}` inside one environment.
pub fn resolve(ws: &Workspace, env: Env, r: &str) -> Option<Resolved> {
    let (svc_name, field) = crate::validate::parse_ref(r)?;
    let svc = ws
        .environment(env)?
        .services()
        .find(|s| s.name == svc_name)?;
    let port = svc.ports.first().map(|p| p.container_port);
    let engine = engine_of(svc);
    let creds = credentials(svc, engine);
    let cred_field = |c: Option<Cred>, sensitive: bool| {
        c.map(|c| Resolved {
            pieces: vec![c.piece(false)],
            sensitive,
        })
    };
    match field {
        "host" => Some(Resolved::text(svc.name.clone())),
        "domain" | "public_url" => match public_domains(svc).as_slice() {
            [d] if field == "domain" => Some(Resolved::text(d.name.clone())),
            [d] => Some(Resolved::text(format!(
                "{}://{}",
                if d.tls == TlsMode::Off {
                    "http"
                } else {
                    "https"
                },
                d.name
            ))),
            _ => None,
        },
        "port" => port.map(|p| Resolved::text(p.to_string())),
        "user" => cred_field(creds.user, false),
        "database" => cred_field(creds.database, false),
        "password" => cred_field(creds.password, true),
        "url" => Some(match engine {
            Engine::Postgres => {
                let mut pieces = vec![Piece::Text("postgres://".into())];
                if let Some(u) = &creds.user {
                    pieces.push(u.piece(true));
                }
                if let Some(p) = &creds.password {
                    pieces.push(Piece::Text(":".into()));
                    pieces.push(p.piece(true));
                }
                pieces.push(Piece::Text(format!(
                    "@{}:{}/",
                    svc.name,
                    port.unwrap_or(5432)
                )));
                if let Some(d) = &creds.database {
                    pieces.push(d.piece(true));
                }
                Resolved {
                    pieces: merge_text(pieces),
                    sensitive: creds.password.is_some(),
                }
            }
            Engine::Redis => {
                let mut pieces = vec![Piece::Text("redis://".into())];
                if let Some(p) = &creds.password {
                    pieces.push(Piece::Text(":".into()));
                    pieces.push(p.piece(true));
                    pieces.push(Piece::Text("@".into()));
                }
                pieces.push(Piece::Text(format!(
                    "{}:{}",
                    svc.name,
                    port.unwrap_or(6379)
                )));
                Resolved {
                    pieces: merge_text(pieces),
                    sensitive: creds.password.is_some(),
                }
            }
            Engine::Other => Resolved::text(format!("http://{}:{}", svc.name, port?)),
        }),
        _ => None,
    }
}

/// The default health check for PostgreSQL images without their own role.
pub const LEGACY_PG_HEALTH_CMD: &str = "pg_isready -U postgres";

/// Health commands that earlier versions wrote into the service row as the default
/// (the default is now computed when the unit is rendered, so it follows Maurice's
/// improvements). A stored value equal to one of these was not chosen by the operator
/// and counts as "no command given"; migration 0004 clears them in existing rows.
pub const LEGACY_DEFAULT_HEALTH_CMDS: &[&str] = &[
    LEGACY_PG_HEALTH_CMD,
    "pg_isready -U $POSTGRES_USER",
    "pg_isready -U $POSTGRES_USER -d $POSTGRES_DB",
    r#"pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}""#,
    "redis-cli ping",
];

/// Whether a stored health command is one of the old defaults.
pub fn is_legacy_default_health_cmd(cmd: &str) -> bool {
    LEGACY_DEFAULT_HEALTH_CMDS.contains(&cmd.trim())
}

/// The service with its health command filled in from [`default_health_cmd`] when the
/// operator set none; what validation, rendering and the deploy see.
pub fn with_default_health(mut svc: Service) -> Service {
    // A job is judged by its exit code; a `psql` migration on a postgres image must
    // not inherit `pg_isready`.
    if svc.health_cmd.is_none() && svc.kind != ServiceKind::Job {
        svc.health_cmd = default_health_cmd(&svc);
    }
    svc
}

/// Health check for well-known images when the service names none, so `Notify=healthy`
/// works out of the box. PostgreSQL checks as the service's own role and database:
/// when `POSTGRES_USER` / `POSTGRES_DB` are set (literal, secret or reference) the
/// command reads them from the container's environment at check time, so a value kept
/// in a secret never reaches the unit. Without them the image defaults apply (role
/// `postgres`, database named after the role), which `pg_isready -U <role>` already
/// implies. The renderer escapes `$` for systemd; Podman runs the string with `sh -c`.
pub fn default_health_cmd(svc: &Service) -> Option<String> {
    let Source::Image { reference } = &svc.source else {
        return None;
    };
    let declared = |k: &str| {
        svc.env
            .iter()
            .any(|e| e.key == k && !matches!(&e.value, EnvValue::Literal(v) if v.trim().is_empty()))
    };
    if ["postgres", "postgis", "pgvector", "timescale"]
        .iter()
        .any(|n| reference.contains(n))
    {
        // Quoted so odd values survive the shell; `${POSTGRES_DB:-…}` covers a
        // database variable that is declared but empty at run time. The renderer wraps
        // a command that ends in a quote so Quadlet does not strip it.
        Some(if declared(PG_USER) {
            r#"pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}""#.into()
        } else if declared(PG_DB) {
            r#"pg_isready -U postgres -d "${POSTGRES_DB:-postgres}""#.into()
        } else {
            "pg_isready -U postgres".into()
        })
    } else if ["dragonfly", "valkey", "redis"]
        .iter()
        .any(|n| reference.contains(n))
    {
        // `redis-cli ping` exits 0 on any reply, `NOAUTH` included: compare the reply.
        // With a password variable the CLI authenticates from the container's own env
        // (`REDISCLI_AUTH`), so the secret never reaches the unit.
        Some(match REDIS_PASSWORDS.iter().find(|k| declared(k)) {
            Some(k) => format!(r#"[ "$(REDISCLI_AUTH="${k}" redis-cli ping)" = PONG ]"#),
            None => r#"[ "$(redis-cli ping)" = PONG ]"#.into(),
        })
    } else {
        None
    }
}

/// Join adjacent text pieces so a plain value is a single piece.
pub(crate) fn merge_text(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
    for p in pieces {
        match (out.last_mut(), p) {
            (Some(Piece::Text(prev)), Piece::Text(t)) => prev.push_str(&t),
            (_, p) => out.push(p),
        }
    }
    out
}

/// Percent-encode everything but RFC 3986 unreserved characters, for the user,
/// password and database parts of a URL.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    fn svc(
        name: &str,
        image: &str,
        kind: ServiceKind,
        port: u16,
        env: Vec<(&str, EnvValue)>,
    ) -> Service {
        Service {
            name: name.into(),
            kind,
            source: Source::Image {
                reference: image.into(),
            },
            ports: vec![Port {
                container_port: port,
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
            hardening: Hardening::default(),
        }
    }

    fn ws(services: Vec<Service>) -> Workspace {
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
                bindings: Default::default(),
                projects: vec![Project {
                    name: "p".into(),
                    git_repo: None,
                    services,
                }],
            }],
        }
    }

    fn secrets(name: &str) -> Option<String> {
        match name {
            "dev-pg_password" => Some("p@ss:w/rd".into()),
            "dev-pg_user" => Some("app".into()),
            "dev-df_password" => Some("s3cr3t".into()),
            _ => None,
        }
    }

    fn lit(v: &str) -> EnvValue {
        EnvValue::Literal(v.into())
    }
    fn sec(v: &str) -> EnvValue {
        EnvValue::Secret(v.into())
    }

    #[test]
    fn postgres_url_with_secret_password_is_a_secret() {
        let pg = svc(
            "postgres",
            "docker.io/library/postgres:18",
            ServiceKind::Stateful,
            5432,
            vec![
                ("POSTGRES_USER", lit("app")),
                ("POSTGRES_DB", lit("shop")),
                ("POSTGRES_PASSWORD", sec("dev-pg_password")),
            ],
        );
        let w = ws(vec![pg]);
        let url = resolve(&w, Env::Dev, "{{postgres.url}}").unwrap();
        assert_eq!(url.plain(), None, "never written into a unit");
        assert_eq!(url.secret_names().collect::<Vec<_>>(), ["dev-pg_password"]);
        assert_eq!(
            url.compose(&secrets).unwrap(),
            "postgres://app:p%40ss%3Aw%2Frd@postgres:5432/shop"
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{postgres.url}}"),
            Some(RefValue::Secret("ref-dev-postgres-url".into()))
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{postgres.user}}"),
            Some(RefValue::Plain("app".into()))
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{postgres.database}}"),
            Some(RefValue::Plain("shop".into()))
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{postgres.password}}"),
            Some(RefValue::Secret("ref-dev-postgres-password".into()))
        );
        let pw = resolve(&w, Env::Dev, "{{postgres.password}}").unwrap();
        assert_eq!(
            pw.compose(&secrets).unwrap(),
            "p@ss:w/rd",
            "not encoded on its own"
        );
    }

    #[test]
    fn postgres_defaults_and_secret_user() {
        // Official defaults: user postgres, database = user.
        let pg = svc(
            "db",
            "docker.io/library/postgres:16",
            ServiceKind::Stateful,
            5432,
            vec![("POSTGRES_PASSWORD", lit("dev"))],
        );
        let url = resolve(&ws(vec![pg]), Env::Dev, "{{db.url}}").unwrap();
        assert!(
            url.sensitive,
            "a literal password still keeps the URL out of units"
        );
        assert_eq!(
            url.compose(&secrets).unwrap(),
            "postgres://postgres:dev@db:5432/postgres"
        );

        // A user kept in a secret is also the default database; detected by env on a
        // stateful service even though the image name says nothing.
        let pg = svc(
            "vec",
            "docker.io/pgvector/pgvector:pg17",
            ServiceKind::Stateful,
            5433,
            vec![
                ("POSTGRES_USER", sec("dev-pg_user")),
                ("POSTGRES_PASSWORD", sec("dev-pg_password")),
            ],
        );
        let w = ws(vec![pg]);
        assert_eq!(
            resolve(&w, Env::Dev, "{{vec.url}}")
                .unwrap()
                .compose(&secrets)
                .unwrap(),
            "postgres://app:p%40ss%3Aw%2Frd@vec:5433/app"
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{vec.user}}"),
            Some(RefValue::Secret("ref-dev-vec-user".into()))
        );
        // Without a password the URL stays plain, as before.
        let trust = svc(
            "pg",
            "postgres:16",
            ServiceKind::Stateful,
            5432,
            vec![("POSTGRES_HOST_AUTH_METHOD", lit("trust"))],
        );
        assert_eq!(
            resolve_for_unit(&ws(vec![trust]), Env::Dev, "{{pg.url}}"),
            Some(RefValue::Plain(
                "postgres://postgres@pg:5432/postgres".into()
            ))
        );
    }

    #[test]
    fn redis_compatible_urls() {
        let df = svc(
            "cache",
            "docker.dragonflydb.io/dragonflydb/dragonfly:v1.25",
            ServiceKind::Stateful,
            6379,
            vec![("DFLY_requirepass", sec("dev-df_password"))],
        );
        let open = svc(
            "valkey",
            "valkey/valkey:8",
            ServiceKind::Stateful,
            6380,
            vec![],
        );
        let w = ws(vec![df, open]);
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{cache.url}}"),
            Some(RefValue::Secret("ref-dev-cache-url".into()))
        );
        assert_eq!(
            resolve(&w, Env::Dev, "{{cache.url}}")
                .unwrap()
                .compose(&secrets)
                .unwrap(),
            "redis://:s3cr3t@cache:6379"
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{valkey.url}}"),
            Some(RefValue::Plain("redis://valkey:6380".into()))
        );
        assert_eq!(resolve(&w, Env::Dev, "{{valkey.password}}"), None);
        assert_eq!(resolve(&w, Env::Dev, "{{cache.database}}"), None);
    }

    #[test]
    fn plain_fields_and_unknowns() {
        let api = svc(
            "api",
            "ghcr.io/org/api:1",
            ServiceKind::Stateless,
            8080,
            vec![
                // A stateless app that reads POSTGRES_* to connect is not a database.
                ("POSTGRES_PASSWORD", sec("dev-pg_password")),
            ],
        );
        let w = ws(vec![api]);
        assert_eq!(
            engine_of(&w.environments[0].projects[0].services[0]),
            Engine::Other
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{api.url}}"),
            Some(RefValue::Plain("http://api:8080".into()))
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{api.host}}"),
            Some(RefValue::Plain("api".into()))
        );
        assert_eq!(
            resolve_for_unit(&w, Env::Dev, "{{api.port}}"),
            Some(RefValue::Plain("8080".into()))
        );
        assert_eq!(resolve(&w, Env::Dev, "{{api.password}}"), None);
        assert_eq!(resolve(&w, Env::Dev, "{{api.nope}}"), None);
        assert_eq!(resolve(&w, Env::Dev, "{{other.url}}"), None);
        assert_eq!(resolve(&w, Env::Prod, "{{api.url}}"), None);
        // A secret that cannot be read fails composition instead of leaving a hole.
        let pg = svc(
            "pg",
            "postgres:16",
            ServiceKind::Stateful,
            5432,
            vec![("POSTGRES_PASSWORD", sec("dev-missing"))],
        );
        let url = resolve(&ws(vec![pg]), Env::Dev, "{{pg.url}}").unwrap();
        assert_eq!(url.compose(&secrets), None);
    }

    #[test]
    fn percent_encoding() {
        assert_eq!(percent_encode("a-Z_0.~"), "a-Z_0.~");
        assert_eq!(percent_encode("p@ss word/#?"), "p%40ss%20word%2F%23%3F");
        assert_eq!(percent_encode("ü"), "%C3%BC");
    }

    #[test]
    fn postgres_default_check_follows_the_service_role() {
        let lit = |v: &str| EnvValue::Literal(v.into());
        let sec = |v: &str| EnvValue::Secret(v.into());
        let pg = |env| {
            svc(
                "db",
                "docker.io/library/postgres:18",
                ServiceKind::Stateful,
                5432,
                env,
            )
        };
        assert_eq!(
            default_health_cmd(&pg(vec![("POSTGRES_PASSWORD", sec("pg"))])).as_deref(),
            Some(LEGACY_PG_HEALTH_CMD)
        );
        assert_eq!(
            default_health_cmd(&pg(vec![("POSTGRES_USER", lit("app"))])).as_deref(),
            Some(r#"pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}""#)
        );
        assert_eq!(
            default_health_cmd(&pg(vec![
                ("POSTGRES_USER", sec("dev-pg_user")),
                ("POSTGRES_DB", lit("shop")),
            ]))
            .as_deref(),
            Some(r#"pg_isready -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}""#)
        );
        // An empty literal means the image default.
        assert_eq!(
            default_health_cmd(&pg(vec![("POSTGRES_USER", lit(""))])).as_deref(),
            Some(LEGACY_PG_HEALTH_CMD)
        );
        let df = svc(
            "cache",
            "docker.dragonflydb.io/dragonflydb/dragonfly",
            ServiceKind::Stateful,
            6379,
            vec![],
        );
        assert_eq!(
            default_health_cmd(&df).as_deref(),
            Some(r#"[ "$(redis-cli ping)" = PONG ]"#)
        );
        let df_auth = svc(
            "cache",
            "docker.dragonflydb.io/dragonflydb/dragonfly",
            ServiceKind::Stateful,
            6379,
            vec![("DFLY_requirepass", sec("dev-df_password"))],
        );
        assert_eq!(
            default_health_cmd(&df_auth).as_deref(),
            Some(r#"[ "$(REDISCLI_AUTH="$DFLY_requirepass" redis-cli ping)" = PONG ]"#)
        );
        let web = svc(
            "web",
            "docker.io/library/caddy:2",
            ServiceKind::Stateless,
            80,
            vec![],
        );
        assert_eq!(default_health_cmd(&web), None);
    }
}
