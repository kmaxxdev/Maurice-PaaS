//! Conversions between the three shapes of a service: proto message (API),
//! database rows (store) and the domain model (validator and renderer).

use crate::proto::maurice::v1::__buffa::oneof;
use crate::proto::maurice::v1::*;
use maurice_db::{
    EnvVarRow, EnvironmentRow, PortRow, ProjectRow, ServiceFull, ServiceRow, WorkspaceRow,
};
use std::net::IpAddr;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum MapError {
    #[error("{0}")]
    Invalid(String),
}

fn invalid(msg: impl Into<String>) -> MapError {
    MapError::Invalid(msg.into())
}

/// Environment name as stored → proto enum.
pub fn env_to_proto(name: &str) -> Env {
    match name {
        "prod" => Env::ENV_PROD,
        "dev" => Env::ENV_DEV,
        "staging" => Env::ENV_STAGING,
        _ => Env::ENV_UNSPECIFIED,
    }
}

/// Proto enum → environment name; `None` for unspecified.
pub fn env_from_proto(e: buffa::EnumValue<Env>) -> Option<&'static str> {
    match e.as_known() {
        Some(Env::ENV_PROD) => Some("prod"),
        Some(Env::ENV_DEV) => Some("dev"),
        Some(Env::ENV_STAGING) => Some("staging"),
        _ => None,
    }
}

/// Name of the podman secret that carries a panel secret. Secrets of one user share a
/// namespace, so environment-scoped ones are prefixed with the environment and shared
/// ones with `ws`.
pub fn podman_secret_name(environment: Option<&str>, name: &str) -> String {
    match environment {
        Some(env) => format!("{env}-{name}"),
        None => format!("ws-{name}"),
    }
}

/// Proto definition → rows. `project_id` is set by the caller; env secret
/// references are resolved to secret ids by the caller via `secret_ids`.
pub fn service_from_proto(
    svc: &Service,
    id: Uuid,
    environment_id: Uuid,
    project_id: Uuid,
    secret_ids: &dyn Fn(&str) -> Option<Uuid>,
) -> Result<(ServiceRow, Vec<PortRow>, Vec<EnvVarRow>), MapError> {
    let kind = match svc.kind.as_known() {
        Some(ServiceKind::SERVICE_KIND_STATELESS) => "stateless",
        Some(ServiceKind::SERVICE_KIND_STATEFUL) => "stateful",
        _ => {
            return Err(invalid(
                "kind must be SERVICE_KIND_STATELESS or SERVICE_KIND_STATEFUL",
            ));
        }
    };
    let (source_kind, image_ref, dockerfile, build_context) = match &svc.source {
        Some(oneof::service::Source::ImageRef(r)) if !r.trim().is_empty() => {
            // Short names are stored qualified, as a build on this host would resolve them.
            ("image", Some(maurice_core::image::qualify(r)), None, None)
        }
        Some(oneof::service::Source::DockerfilePath(p)) if !p.is_empty() => {
            // The build context is given, or the Dockerfile's directory inside the repository.
            let context = if svc.build_context.trim().is_empty() {
                std::path::Path::new(p)
                    .parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| ".".into())
            } else {
                svc.build_context.trim().trim_end_matches('/').to_string()
            };
            if context.starts_with('/') || context.split('/').any(|c| c == "..") {
                return Err(invalid(
                    "build context must be a relative path inside the repository",
                ));
            }
            ("build", None, Some(p.clone()), Some(context))
        }
        _ => return Err(invalid("source must be image_ref or dockerfile_path")),
    };
    let row = ServiceRow {
        id,
        environment_id,
        project_id,
        name: svc.name.clone(),
        kind: kind.into(),
        source_kind: source_kind.into(),
        image_ref,
        dockerfile,
        build_context,
        build_args: serde_json::Value::Object(
            svc.build_args
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect(),
        ),
        cpu: (svc.cpu > 0.0).then_some(svc.cpu as f32),
        memory_bytes: (svc.memory > 0).then_some(svc.memory as i64),
        isolated: svc.isolated,
        health_cmd: non_empty(&svc.health_cmd),
        health_interval: non_empty(&svc.health_interval),
        health_timeout: non_empty(&svc.health_timeout),
        health_retries: match svc.health_retries {
            0 => None,
            n => Some(i32::try_from(n).map_err(|_| invalid("health retries out of range"))?),
        },
        health_start_period: non_empty(&svc.health_start_period),
        command: string_array(&svc.command),
        ulimits: string_array(
            &svc.ulimits
                .iter()
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty())
                .collect::<Vec<_>>(),
        ),
        // Build sources only; patterns are checked by the validator.
        build_inputs: string_array(
            &svc.build_inputs
                .iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty() && source_kind == "build")
                .collect::<Vec<_>>(),
        ),
        build_target: non_empty(&svc.build_target).filter(|_| source_kind == "build"),
        created_at: OffsetDateTime::now_utc(),
    };
    let mut ports = Vec::new();
    for p in &svc.ports {
        if p.container_port == 0 || p.container_port > 65535 {
            return Err(invalid(format!(
                "container port {} out of range",
                p.container_port
            )));
        }
        let (host_ip, host_port) = if p.published {
            let ip = if p.host_ip.is_empty() {
                "127.0.0.1".to_string()
            } else {
                p.host_ip.clone()
            };
            ip.parse::<IpAddr>()
                .map_err(|_| invalid(format!("host ip '{ip}' is not an address")))?;
            if p.host_port == 0 || p.host_port > 65535 {
                return Err(invalid("published port needs a host port"));
            }
            (Some(ip), Some(p.host_port as i32))
        } else {
            (None, None)
        };
        ports.push(PortRow {
            id: Uuid::now_v7(),
            service_id: id,
            container_port: p.container_port as i32,
            published: p.published,
            host_ip,
            host_port,
        });
    }
    let mut env = Vec::new();
    for e in &svc.env {
        let (value_kind, value, secret_id) = match &e.value {
            Some(oneof::env_var::Value::Literal(v)) => ("literal", Some(v.clone()), None),
            Some(oneof::env_var::Value::Ref(v)) => ("ref", Some(v.clone()), None),
            Some(oneof::env_var::Value::Template(v)) => ("template", Some(v.clone()), None),
            Some(oneof::env_var::Value::SecretName(n)) => {
                let sid = secret_ids(n).ok_or_else(|| {
                    invalid(format!(
                        "env {}: secret '{n}' does not exist in this environment or workspace",
                        e.key
                    ))
                })?;
                ("secret", None, Some(sid))
            }
            None => return Err(invalid(format!("env {} has no value", e.key))),
        };
        env.push(EnvVarRow {
            id: Uuid::now_v7(),
            service_id: id,
            key: e.key.clone(),
            value_kind: value_kind.into(),
            value,
            secret_id,
        });
    }
    Ok((row, ports, env))
}

/// Rows → proto message. Secret env values are shown by secret name.
pub fn service_to_proto(
    full: &ServiceFull,
    secret_name: &dyn Fn(Uuid) -> Option<String>,
) -> Service {
    let s = &full.service;
    Service {
        id: s.id.to_string(),
        project_id: s.project_id.to_string(),
        name: s.name.clone(),
        kind: match s.kind.as_str() {
            "stateless" => ServiceKind::SERVICE_KIND_STATELESS,
            "stateful" => ServiceKind::SERVICE_KIND_STATEFUL,
            _ => ServiceKind::SERVICE_KIND_UNSPECIFIED,
        }
        .into(),
        source: match s.source_kind.as_str() {
            "image" => s.image_ref.clone().map(oneof::service::Source::ImageRef),
            "build" => s
                .dockerfile
                .clone()
                .map(oneof::service::Source::DockerfilePath),
            _ => None,
        },
        ports: full
            .ports
            .iter()
            .map(|p| Port {
                container_port: p.container_port as u32,
                published: p.published,
                host_ip: p.host_ip.clone().unwrap_or_default(),
                host_port: p.host_port.unwrap_or(0) as u32,
                ..Default::default()
            })
            .collect(),
        env: full
            .env
            .iter()
            .map(|e| EnvVar {
                key: e.key.clone(),
                value: match e.value_kind.as_str() {
                    "literal" => e.value.clone().map(oneof::env_var::Value::Literal),
                    "ref" => e.value.clone().map(oneof::env_var::Value::Ref),
                    "template" => e.value.clone().map(oneof::env_var::Value::Template),
                    "secret" => e
                        .secret_id
                        .and_then(secret_name)
                        .map(oneof::env_var::Value::SecretName),
                    _ => None,
                },
                ..Default::default()
            })
            .collect(),
        cpu: s.cpu.unwrap_or(0.0) as f64,
        memory: s.memory_bytes.unwrap_or(0) as u64,
        isolated: s.isolated,
        environment: env_to_proto(&full.environment).into(),
        build_context: if s.source_kind == "build" {
            s.build_context.clone().unwrap_or_default()
        } else {
            String::new()
        },
        build_args: build_args_of(s).into_iter().collect(),
        health_cmd: s.health_cmd.clone().unwrap_or_default(),
        health_interval: s.health_interval.clone().unwrap_or_default(),
        health_timeout: s.health_timeout.clone().unwrap_or_default(),
        health_retries: s.health_retries.unwrap_or(0).max(0) as u32,
        health_start_period: s.health_start_period.clone().unwrap_or_default(),
        command: strings_of(&s.command),
        ulimits: strings_of(&s.ulimits),
        build_inputs: strings_of(&s.build_inputs),
        build_target: s.build_target.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// Trimmed text, `None` when blank.
fn non_empty(v: &str) -> Option<String> {
    let v = v.trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn string_array(v: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        v.iter()
            .map(|s| serde_json::Value::String(s.clone()))
            .collect(),
    )
}

/// A jsonb array of strings as stored; anything else reads as empty.
fn strings_of(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Build args of a row as an ordered map.
fn build_args_of(s: &ServiceRow) -> std::collections::BTreeMap<String, String> {
    s.build_args
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Rows → domain model, for the validator and the renderer. `secret_name` must
/// return the podman secret name (see [`podman_secret_name`]).
pub fn service_to_core(
    full: &ServiceFull,
    secret_name: &dyn Fn(Uuid) -> Option<String>,
) -> maurice_core::Service {
    // The row holds only what the operator set; defaults are computed here, so an
    // improved default reaches existing services on their next render.
    maurice_core::refs::with_default_health(stored_service_to_core(full, secret_name))
}

/// The service as stored, without computed defaults.
fn stored_service_to_core(
    full: &ServiceFull,
    secret_name: &dyn Fn(Uuid) -> Option<String>,
) -> maurice_core::Service {
    let s = &full.service;
    maurice_core::Service {
        name: s.name.clone(),
        kind: if s.kind == "stateful" {
            maurice_core::ServiceKind::Stateful
        } else {
            maurice_core::ServiceKind::Stateless
        },
        source: if s.source_kind == "build" {
            maurice_core::Source::Build {
                dockerfile: s.dockerfile.clone().unwrap_or_else(|| "Dockerfile".into()),
                context: s.build_context.clone().unwrap_or_else(|| ".".into()),
                args: build_args_of(s),
                inputs: strings_of(&s.build_inputs),
                target: s.build_target.clone(),
            }
        } else {
            maurice_core::Source::Image {
                reference: s.image_ref.clone().unwrap_or_default(),
            }
        },
        ports: full
            .ports
            .iter()
            .map(|p| maurice_core::Port {
                container_port: p.container_port as u16,
                published: if p.published {
                    Some(maurice_core::Published {
                        host_ip: p
                            .host_ip
                            .as_deref()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(IpAddr::from([127, 0, 0, 1])),
                        host_port: p.host_port.unwrap_or(0) as u16,
                    })
                } else {
                    None
                },
            })
            .collect(),
        env: full
            .env
            .iter()
            .filter_map(|e| {
                let value = match e.value_kind.as_str() {
                    "literal" => maurice_core::EnvValue::Literal(e.value.clone()?),
                    "ref" => maurice_core::EnvValue::Ref(e.value.clone()?),
                    "template" => maurice_core::EnvValue::Template(e.value.clone()?),
                    "secret" => maurice_core::EnvValue::Secret(secret_name(e.secret_id?)?),
                    _ => return None,
                };
                Some(maurice_core::EnvVar {
                    key: e.key.clone(),
                    value,
                })
            })
            .collect(),
        // Stateful services get a data volume by convention until volumes are part of the API.
        volumes: if s.kind == "stateful" {
            vec![maurice_core::Volume {
                source: "data".into(),
                target: default_data_dir(s.image_ref.as_deref()),
                read_only: false,
            }]
        } else {
            vec![]
        },
        resources: maurice_core::Resources {
            cpu: s.cpu,
            memory: s.memory_bytes.map(|m| m as u64),
        },
        isolated: s.isolated,
        health_cmd: s.health_cmd.clone(),
        health: maurice_core::HealthTiming {
            interval: s.health_interval.clone(),
            timeout: s.health_timeout.clone(),
            retries: s.health_retries.map(|r| r.max(0) as u32),
            start_period: s.health_start_period.clone(),
        },
        command: strings_of(&s.command),
        ulimits: strings_of(&s.ulimits),
        routes: full
            .routes
            .iter()
            .map(|(r, domains)| maurice_core::Route {
                container_port: r.container_port as u16,
                block_port: r.block_port as u16,
                visibility: maurice_core::Visibility::parse(&r.visibility)
                    .unwrap_or(maurice_core::Visibility::Public),
                domains: domains
                    .iter()
                    .map(|d| maurice_core::Domain {
                        name: d.name.clone(),
                        public_ip: d.public_ip.as_deref().and_then(|s| s.parse().ok()),
                        tls: maurice_core::TlsMode::parse(&d.tls_mode)
                            .unwrap_or(maurice_core::TlsMode::Auto),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// Where well-known images keep their data; `/data` otherwise.
fn default_data_dir(image: Option<&str>) -> String {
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

pub fn port_block_of(w: &WorkspaceRow) -> maurice_core::PortBlock {
    maurice_core::PortBlock {
        start: w.port_block_start as u16,
        size: w.port_block_size as u16,
    }
}

/// Rows → domain model of the whole workspace. Projects are workspace-wide; inside
/// the model each environment lists the projects with its own services.
pub fn workspace_to_core(
    w: &WorkspaceRow,
    environments: &[EnvironmentRow],
    projects: &[ProjectRow],
    services: &[ServiceFull],
    secret_name: &dyn Fn(Uuid) -> Option<String>,
) -> maurice_core::Workspace {
    maurice_core::Workspace {
        name: w.name.clone(),
        unix_user: w.unix_user.clone(),
        uid: w.uid as u32,
        subuid_start: w.subuid_start as u32,
        subuid_len: w.subuid_len as u32,
        home: w.home.clone(),
        cpu_slice: w.cpu_slice.clone(),
        port_block: port_block_of(w),
        environments: environments
            .iter()
            .filter_map(|e| {
                let env = maurice_core::Env::parse(&e.name)?;
                Some(maurice_core::Environment {
                    env,
                    bindings: Default::default(),
                    projects: projects
                        .iter()
                        .map(|p| maurice_core::Project {
                            name: p.name.clone(),
                            git_repo: p.git_repo.clone(),
                            services: services
                                .iter()
                                .filter(|s| {
                                    s.project.id == p.id && s.service.environment_id == e.id
                                })
                                .map(|s| service_to_core(s, secret_name))
                                .collect(),
                        })
                        .collect(),
                })
            })
            .collect(),
    }
}

/// Fill in each environment's [`maurice_core::Bindings`]: its own variables and
/// secrets over the workspace-wide ones. `secrets` lists (environment id, name) of every
/// secret; `None` = workspace-wide.
pub fn apply_bindings(
    core: &mut maurice_core::Workspace,
    environments: &[EnvironmentRow],
    variables: &[maurice_db::VariableRow],
    secrets: &[(Option<Uuid>, String)],
) {
    for e in &mut core.environments {
        let Some(row) = environments.iter().find(|r| r.name == e.env.as_str()) else {
            continue;
        };
        let mut b = maurice_core::Bindings::default();
        // Workspace-wide first, so the environment's own entry overwrites it.
        for scope in [None, Some(row.id)] {
            for v in variables.iter().filter(|v| v.environment_id == scope) {
                b.variables.insert(v.name.clone(), v.value.clone());
            }
            for (_, name) in secrets.iter().filter(|(env, _)| *env == scope) {
                let podman = podman_secret_name(scope.map(|_| row.name.as_str()), name);
                b.secrets.insert(name.clone(), podman);
            }
        }
        e.bindings = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(svc: &Service) -> ServiceFull {
        let id = Uuid::now_v7();
        let (row, ports, env) =
            service_from_proto(svc, id, Uuid::now_v7(), Uuid::now_v7(), &|_| None).unwrap();
        ServiceFull {
            project: maurice_db::ProjectRow {
                id: row.project_id,
                workspace_id: Uuid::now_v7(),
                name: "p".into(),
                git_repo: None,
                git_ref: "main".into(),
                git_key_secret_id: None,
            },
            service: row,
            environment: "dev".into(),
            ports,
            env,
            routes: vec![],
        }
    }

    #[test]
    fn runtime_options_round_trip() {
        let svc = Service {
            name: "cache".into(),
            kind: ServiceKind::SERVICE_KIND_STATEFUL.into(),
            source: Some(oneof::service::Source::ImageRef(
                "docker.dragonflydb.io/dragonflydb/dragonfly".into(),
            )),
            health_cmd: " redis-cli ping ".into(),
            health_interval: "5s".into(),
            health_timeout: "".into(),
            health_retries: 4,
            health_start_period: "30s".into(),
            command: vec!["--logtostderr".into(), "--cache_mode=true".into()],
            ulimits: vec!["memlock=-1:-1".into(), " ".into()],
            ..Default::default()
        };
        let f = full(&svc);
        assert_eq!(f.service.health_cmd.as_deref(), Some("redis-cli ping"));
        assert_eq!(f.service.health_timeout, None, "blank is unset");
        let core = service_to_core(&f, &|_| None);
        assert_eq!(core.health.interval.as_deref(), Some("5s"));
        assert_eq!(core.health.retries, Some(4));
        assert_eq!(core.health.start_period.as_deref(), Some("30s"));
        assert_eq!(core.command, ["--logtostderr", "--cache_mode=true"]);
        assert_eq!(core.ulimits, ["memlock=-1:-1"]);
        let back = service_to_proto(&f, &|_| None);
        assert_eq!(back.health_cmd, "redis-cli ping");
        assert_eq!(back.health_retries, 4);
        assert_eq!(back.health_timeout, "");
        assert_eq!(back.command, svc.command);
        assert_eq!(back.ulimits, ["memlock=-1:-1"]);
    }

    #[test]
    fn build_inputs_round_trip() {
        let svc = Service {
            name: "api".into(),
            kind: ServiceKind::SERVICE_KIND_STATELESS.into(),
            source: Some(oneof::service::Source::DockerfilePath(
                "docker/app.Dockerfile".into(),
            )),
            build_context: ".".into(),
            build_inputs: vec![" services/api/** ".into(), "".into(), "package.json".into()],
            build_target: " runtime ".into(),
            ..Default::default()
        };
        let f = full(&svc);
        let core = service_to_core(&f, &|_| None);
        match &core.source {
            maurice_core::Source::Build { inputs, target, .. } => {
                assert_eq!(inputs, &["services/api/**", "package.json"]);
                assert_eq!(target.as_deref(), Some("runtime"));
            }
            other => panic!("{other:?}"),
        }
        let back = service_to_proto(&f, &|_| None);
        assert_eq!(back.build_inputs, ["services/api/**", "package.json"]);
        assert_eq!(back.build_target, "runtime");

        // Image sources keep no build fields.
        let img = full(&Service {
            source: Some(oneof::service::Source::ImageRef("nginx".into())),
            ..svc
        });
        assert_eq!(img.service.build_inputs, serde_json::json!([]));
        assert_eq!(img.service.build_target, None);
    }

    #[test]
    fn health_default_is_computed_not_stored() {
        let svc = Service {
            name: "db".into(),
            kind: ServiceKind::SERVICE_KIND_STATEFUL.into(),
            source: Some(oneof::service::Source::ImageRef(
                "docker.io/library/postgres:18-alpine".into(),
            )),
            ..Default::default()
        };
        let f = full(&svc);
        assert_eq!(
            f.service.health_cmd, None,
            "the row keeps the operator's choice"
        );
        let core = service_to_core(&f, &|_| None);
        assert_eq!(
            core.health_cmd.as_deref(),
            Some(maurice_core::refs::LEGACY_PG_HEALTH_CMD),
            "the unit gets the current default"
        );
        assert_eq!(service_to_proto(&f, &|_| None).health_cmd, "");
        assert!(maurice_core::refs::is_legacy_default_health_cmd(
            "pg_isready -U postgres"
        ));
        assert!(!maurice_core::refs::is_legacy_default_health_cmd(
            "pg_isready -U app"
        ));
    }

    #[test]
    fn rows_from_before_the_migration_still_load() {
        // A plan stored before 0003 has no runtime fields in its ServiceRow.
        let mut v = serde_json::to_value(
            full(&Service {
                name: "web".into(),
                kind: ServiceKind::SERVICE_KIND_STATELESS.into(),
                source: Some(oneof::service::Source::ImageRef("nginx".into())),
                ..Default::default()
            })
            .service,
        )
        .unwrap();
        for k in [
            "health_interval",
            "health_timeout",
            "health_retries",
            "health_start_period",
            "command",
            "ulimits",
            "build_inputs",
            "build_target",
        ] {
            v.as_object_mut().unwrap().remove(k);
        }
        let row: ServiceRow = serde_json::from_value(v).unwrap();
        assert_eq!(row.command, serde_json::json!([]));
        assert_eq!(row.build_inputs, serde_json::json!([]));
        assert_eq!(row.build_target, None);
        assert_eq!(row.health_retries, None);
    }

    #[test]
    fn template_env_round_trip() {
        let svc = Service {
            name: "api".into(),
            kind: ServiceKind::SERVICE_KIND_STATELESS.into(),
            source: Some(oneof::service::Source::ImageRef("nginx".into())),
            env: vec![EnvVar {
                key: "API_URL".into(),
                value: Some(oneof::env_var::Value::Template(
                    "https://${API_HOST}/v1".into(),
                )),
                ..Default::default()
            }],
            ..Default::default()
        };
        let f = full(&svc);
        assert_eq!(f.env[0].value_kind, "template");
        assert_eq!(
            service_to_core(&f, &|_| None).env[0].value,
            maurice_core::EnvValue::Template("https://${API_HOST}/v1".into())
        );
        assert_eq!(service_to_proto(&f, &|_| None).env, svc.env);
    }

    #[test]
    fn environment_bindings_override_the_workspace() {
        let wid = Uuid::now_v7();
        let env_row = |name: &str| EnvironmentRow {
            id: Uuid::now_v7(),
            workspace_id: wid,
            name: name.into(),
            created_at: OffsetDateTime::now_utc(),
        };
        let (dev, prod) = (env_row("dev"), env_row("prod"));
        let var = |env: Option<Uuid>, name: &str, value: &str| maurice_db::VariableRow {
            id: Uuid::now_v7(),
            workspace_id: wid,
            environment_id: env,
            name: name.into(),
            value: value.into(),
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };
        let mut core = maurice_core::Workspace {
            name: "shop".into(),
            unix_user: "ws-shop".into(),
            uid: 1,
            subuid_start: 1,
            subuid_len: 1,
            home: "/srv/ws/shop".into(),
            cpu_slice: None,
            port_block: maurice_core::PortBlock {
                start: 20000,
                size: 100,
            },
            environments: [maurice_core::Env::Dev, maurice_core::Env::Prod]
                .into_iter()
                .map(|env| maurice_core::Environment {
                    env,
                    bindings: Default::default(),
                    projects: vec![],
                })
                .collect(),
        };
        apply_bindings(
            &mut core,
            &[dev.clone(), prod.clone()],
            &[
                var(Some(prod.id), "API_HOST", "api.example.test"),
                var(None, "API_HOST", "localhost:8080"),
                var(None, "REGION", "eu"),
            ],
            &[(None, "token".into()), (Some(prod.id), "token".into())],
        );
        let b = |env| &core.environment(env).unwrap().bindings;
        assert_eq!(
            b(maurice_core::Env::Dev).variables["API_HOST"],
            "localhost:8080"
        );
        assert_eq!(
            b(maurice_core::Env::Prod).variables["API_HOST"],
            "api.example.test"
        );
        assert_eq!(b(maurice_core::Env::Prod).variables["REGION"], "eu");
        assert_eq!(b(maurice_core::Env::Dev).secrets["token"], "ws-token");
        assert_eq!(b(maurice_core::Env::Prod).secrets["token"], "prod-token");
    }
}
