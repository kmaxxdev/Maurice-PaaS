#!/usr/bin/env bash
# Build and package a release tarball, the same way locally and in
# .github/workflows/release.yml.
#
#   scripts/package-release.sh build [--target TRIPLE] [--out DIR]
#       Builds `maurice` for TRIPLE (default: the host's <arch>-unknown-linux-musl) as a
#       static binary and writes DIR/maurice-<version>-linux-<arch>.tar.gz (default DIR: dist).
#       The web UI must already be built (`pnpm install && pnpm build`): the binary embeds
#       packages/web/dist at compile time.
#   scripts/package-release.sh checksums [DIR]
#       Writes DIR/SHA256SUMS for every other file in DIR.
#   scripts/package-release.sh notes [VERSION]
#       Prints the CHANGELOG.md section of VERSION (default: the Cargo version).
#
# A musl target needs a musl C compiler for ring and zstd (`apt install musl-tools`).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
die() { echo "error: $*" >&2; exit 1; }

host_arch() {
  case "$(uname -m)" in
    x86_64 | amd64) echo x86_64 ;;
    aarch64 | arm64) echo aarch64 ;;
    *) die "unsupported build machine: $(uname -m)" ;;
  esac
}

cmd_build() {
  local target="" out="$ROOT/dist"
  while [ $# -gt 0 ]; do
    case "$1" in
      --target) target="$2"; shift 2 ;;
      --out) out="$2"; shift 2 ;;
      *) die "unknown option: $1" ;;
    esac
  done
  [ -n "$target" ] || target="$(host_arch)-unknown-linux-musl"
  local arch="${target%%-*}"
  case "$arch" in x86_64 | aarch64) ;; *) die "unsupported target: $target" ;; esac

  local version
  version=$("$ROOT/scripts/version.sh" check)
  [ -f "$ROOT/packages/web/dist/index.html" ] \
    || die "packages/web/dist/index.html missing: run 'pnpm install && pnpm build' first, or the binary ships without its UI"

  echo "building maurice $version for $target"
  (cd "$ROOT" && CARGO_PROFILE_RELEASE_STRIP=symbols \
    cargo build --release --locked --target "$target" -p maurice)
  local bin="$ROOT/target/$target/release/maurice"
  [ -x "$bin" ] || die "no binary at $bin"
  if command -v file >/dev/null 2>&1; then
    file "$bin" | grep -q 'statically linked\|static-pie linked' || die "$bin is not statically linked: $(file "$bin")"
  fi
  if [ "$arch" = "$(host_arch)" ]; then
    local printed; printed=$("$bin" --version)
    [ "$printed" = "maurice $version" ] || die "binary prints '$printed', expected 'maurice $version'"
  fi

  local name="maurice-$version-linux-$arch"
  local stage; stage=$(mktemp -d)
  mkdir -p "$stage/$name"
  install -m 0755 "$bin" "$stage/$name/maurice"
  ln -s maurice "$stage/$name/marik"
  install -m 0644 "$ROOT/LICENSE" "$stage/$name/LICENSE"
  cat > "$stage/$name/README-install.txt" <<EOF
Maurice $version for Linux $arch

maurice  static binary: the panel, the host agent and the CLI
marik    symlink to maurice; the same binary in the safe tier (refuses destructive plans)

Install (or upgrade) with the installer from the same release:

    sudo sh install.sh --tarball $name.tar.gz

or by hand:

    sudo install -m 0755 maurice /usr/local/bin/maurice
    sudo ln -sf maurice /usr/local/bin/marik

Then, on a fresh host with Podman 5 installed:

    sudo maurice host prepare            # prints the admin password once
    sudo systemctl enable --now maurice  # the panel listens on 127.0.0.1:7700
    marik login -u admin

After an upgrade: sudo systemctl restart maurice (database migrations run at start).

Docs: https://github.com/kmaxxdev/Maurice-PaaS/blob/v$version/docs/install-from-release.md
EOF

  chmod 0755 "$stage/$name"
  chmod 0644 "$stage/$name/README-install.txt"

  mkdir -p "$out"
  # Reproducible archive: fixed owner, order and timestamps (the commit time).
  local epoch="${SOURCE_DATE_EPOCH:-$(cd "$ROOT" && git log -1 --format=%ct 2>/dev/null || date +%s)}"
  tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="@$epoch" -cf - "$name" | gzip -n -9 > "$out/$name.tar.gz"
  rm -rf "$stage"
  echo "wrote $out/$name.tar.gz ($(du -h "$out/$name.tar.gz" | cut -f1))"
}

cmd_checksums() {
  local dir="${1:-$ROOT/dist}"
  [ -d "$dir" ] || die "no directory $dir"
  (cd "$dir" && find . -maxdepth 1 -type f ! -name SHA256SUMS -printf '%f\n' | LC_ALL=C sort \
    | xargs sha256sum > SHA256SUMS)
  cat "$dir/SHA256SUMS"
}

cmd_notes() {
  local version="${1:-$("$ROOT/scripts/version.sh")}"
  local text
  text=$(awk -v v="$version" '
    index($0, "## [" v "]") == 1 {on=1; next}
    on && /^## \[/ {exit}
    on && /^\[[^]]+\]: / {exit}
    on {print}' "$ROOT/CHANGELOG.md")
  [ -n "$(printf '%s' "$text" | tr -d '[:space:]')" ] || die "CHANGELOG.md has no section for $version"
  printf '%s\n' "$text" | sed -e '/./,$!d'
}

case "${1:-}" in
  build) shift; cmd_build "$@" ;;
  checksums) shift; cmd_checksums "$@" ;;
  notes) shift; cmd_notes "$@" ;;
  *) sed -n '2,17p' "$0"; exit 1 ;;
esac
