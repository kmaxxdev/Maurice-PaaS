#!/usr/bin/env bash
# The release version lives in one place: `version` under [workspace.package] in the
# root Cargo.toml. Every crate inherits it (`version.workspace = true`); this script
# copies it into the private pnpm packages and Cargo.lock so nothing drifts.
#
# Usage:
#   scripts/version.sh              # print the version
#   scripts/version.sh check [TAG]  # fail unless every copy matches (and TAG == v<version>)
#   scripts/version.sh set 0.4.0    # bump Cargo.toml, package.json files and Cargo.lock
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PACKAGES=("$ROOT/packages/web/package.json" "$ROOT/packages/ui/package.json")

die() { echo "error: $*" >&2; exit 1; }

cargo_version() {
  # First `version = "..."` after [workspace.package].
  awk '/^\[workspace\.package\]/ {s=1; next} /^\[/ {s=0} s && /^version *=/ {gsub(/.*= *"|".*/, ""); print; exit}' "$ROOT/Cargo.toml"
}

package_version() {
  sed -n 's/^  "version": "\([^"]*\)".*/\1/p' "$1" | head -1
}

cmd_check() {
  local v tag="${1:-}" bad=0
  v=$(cargo_version)
  [ -n "$v" ] || die "no version under [workspace.package] in Cargo.toml"
  for p in "${PACKAGES[@]}"; do
    local pv; pv=$(package_version "$p")
    if [ "$pv" != "$v" ]; then
      echo "mismatch: ${p#"$ROOT"/} has $pv, Cargo.toml has $v" >&2
      bad=1
    fi
  done
  if ! grep -A1 -x 'name = "maurice"' "$ROOT/Cargo.lock" | grep -qx "version = \"$v\""; then
    echo "mismatch: Cargo.lock does not record maurice $v (run: cargo update --workspace)" >&2
    bad=1
  fi
  if [ -n "$tag" ] && [ "$tag" != "v$v" ]; then
    echo "mismatch: tag $tag, Cargo.toml has $v (expected tag v$v)" >&2
    bad=1
  fi
  [ "$bad" = 0 ] || exit 1
  echo "$v"
}

cmd_set() {
  local new="${1:-}"
  [[ "$new" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: $0 set MAJOR.MINOR.PATCH"
  local old; old=$(cargo_version)
  awk -v new="$new" '
    /^\[workspace\.package\]/ {s=1}
    /^\[/ && !/^\[workspace\.package\]/ {s=0}
    s && /^version *=/ && !done {print "version = \"" new "\""; done=1; next}
    {print}' "$ROOT/Cargo.toml" > "$ROOT/Cargo.toml.tmp"
  mv "$ROOT/Cargo.toml.tmp" "$ROOT/Cargo.toml"
  for p in "${PACKAGES[@]}"; do
    sed -i "0,/^  \"version\": \"[^\"]*\"/s//  \"version\": \"$new\"/" "$p"
  done
  (cd "$ROOT" && cargo update --workspace --offline --quiet)
  echo "$old -> $new"
  cmd_check >/dev/null
}

case "${1:-}" in
  "") cargo_version ;;
  check) shift; cmd_check "$@" ;;
  set) shift; cmd_set "$@" ;;
  *) sed -n '2,10p' "$0"; exit 1 ;;
esac
