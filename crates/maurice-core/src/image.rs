//! Image references.
//!
//! Short names like `postgres:18-alpine` resolve through `registries.conf` on the host.
//! `maurice host prepare` makes Docker Hub the only unqualified-search registry, so a
//! `FROM caddy:2` in a build pulls `docker.io/library/caddy:2`. Service images are
//! qualified the same way before they are stored, so units carry the full name: that
//! is what a build would pull, and `AutoUpdate=registry` requires it.

/// The registry short names resolve to.
pub const DEFAULT_REGISTRY: &str = "docker.io";

/// Qualify a short image name the way Docker Hub does: `caddy:2` →
/// `docker.io/library/caddy:2`, `pgvector/pgvector:pg17` → `docker.io/pgvector/pgvector:pg17`.
/// A reference whose first component names a registry (has a `.` or `:`, or is
/// `localhost`) is returned unchanged, as is an empty string.
pub fn qualify(reference: &str) -> String {
    let r = reference.trim();
    if r.is_empty() {
        return String::new();
    }
    match r.split_once('/') {
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            r.to_string()
        }
        Some(_) => format!("{DEFAULT_REGISTRY}/{r}"),
        None => format!("{DEFAULT_REGISTRY}/library/{r}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names_go_to_docker_hub() {
        assert_eq!(qualify("caddy:2"), "docker.io/library/caddy:2");
        assert_eq!(
            qualify("postgres:18-alpine"),
            "docker.io/library/postgres:18-alpine"
        );
        assert_eq!(qualify("redis"), "docker.io/library/redis");
        assert_eq!(
            qualify("pgvector/pgvector:pg17"),
            "docker.io/pgvector/pgvector:pg17"
        );
        assert_eq!(
            qualify("postgres@sha256:abc"),
            "docker.io/library/postgres@sha256:abc"
        );
    }

    #[test]
    fn qualified_names_are_kept() {
        for r in [
            "docker.io/library/postgres:16",
            "ghcr.io/org/app:1",
            "quay.io/podman/stable",
            "localhost/shop/dev/web:abc",
            "registry.local:5000/app",
            "localhost:5000/app:1",
        ] {
            assert_eq!(qualify(r), r);
        }
        assert_eq!(qualify(""), "");
        assert_eq!(qualify("  caddy  "), "docker.io/library/caddy");
    }
}
