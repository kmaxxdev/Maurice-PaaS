#!/bin/sh
# Install or upgrade Maurice from a GitHub release.
#
#   curl -fsSLO https://github.com/kmaxxdev/Maurice-PaaS/releases/download/v0.3.0/install.sh && sudo sh install.sh
#   sudo sh install.sh [--version 0.3.0] [--prefix /usr/local]
#   sudo sh install.sh --tarball ./maurice-0.3.0-linux-x86_64.tar.gz   # offline
#
# Installs `maurice` and the `marik` symlink into PREFIX/bin (default /usr/local/bin) after
# checking the archive's SHA-256 against the release's SHA256SUMS. An existing binary is kept
# as maurice.prev. It never prepares the host or starts anything: it prints the next steps.
set -eu

REPO="${MAURICE_REPO:-kmaxxdev/Maurice-PaaS}"
VERSION=""
PREFIX="/usr/local"
TARBALL=""
SUMS=""
NO_VERIFY=0
TMP=""

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
cleanup() { if [ -n "$TMP" ]; then rm -rf "$TMP"; fi; }
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Install or upgrade Maurice from a GitHub release.

Usage: install.sh [options]

  --version X.Y.Z    release to install (default: the newest release, pre-releases included)
  --prefix DIR       install into DIR/bin (default: /usr/local)
  --tarball FILE     install from a local maurice-<version>-linux-<arch>.tar.gz (offline);
                     verified against SHA256SUMS next to it, or --sums FILE
  --sums FILE        SHA256SUMS file for --tarball
  --no-verify        skip the checksum check (offline only; not recommended)
  -h, --help         show this help

Environment: MAURICE_REPO (default kmaxxdev/Maurice-PaaS).
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version) [ $# -ge 2 ] || die "--version needs a value"; VERSION="${2#v}"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; VERSION="${VERSION#v}"; shift ;;
    --prefix) [ $# -ge 2 ] || die "--prefix needs a value"; PREFIX="$2"; shift 2 ;;
    --prefix=*) PREFIX="${1#*=}"; shift ;;
    --tarball) [ $# -ge 2 ] || die "--tarball needs a value"; TARBALL="$2"; shift 2 ;;
    --tarball=*) TARBALL="${1#*=}"; shift ;;
    --sums) [ $# -ge 2 ] || die "--sums needs a value"; SUMS="$2"; shift 2 ;;
    --sums=*) SUMS="${1#*=}"; shift ;;
    --no-verify) NO_VERIFY=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
done

# --- platform -------------------------------------------------------------------------

[ "$(uname -s)" = "Linux" ] || die "Maurice runs on Linux only (this is $(uname -s)); it manages systemd units and rootless Podman on the host"
case "$(uname -m)" in
  x86_64 | amd64) ARCH=x86_64 ;;
  aarch64 | arm64) ARCH=aarch64 ;;
  *) die "unsupported architecture: $(uname -m) (release binaries exist for x86_64 and aarch64)" ;;
esac
[ -d /run/systemd/system ] || say "warning: systemd does not seem to be running here; Maurice needs systemd and Quadlet"

need() { command -v "$1" >/dev/null 2>&1 || die "missing command: $1"; }
need uname
need tar
need gzip
need mktemp

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    die "missing command: sha256sum (coreutils)"
  fi
}

fetch() { # fetch URL FILE; gives up on a stalled connection instead of hanging
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --connect-timeout 20 --speed-limit 1024 --speed-time 30 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -T 30 -t 3 -O "$2" "$1"
  else
    die "missing command: curl or wget"
  fi
}

TMP=$(mktemp -d)

# --- obtain the archive -----------------------------------------------------------------

if [ -n "$TARBALL" ]; then
  [ -f "$TARBALL" ] || die "no such file: $TARBALL"
  base=$(basename "$TARBALL")
  case "$base" in
    maurice-*-linux-*.tar.gz) ;;
    *) die "unexpected archive name $base (want maurice-<version>-linux-<arch>.tar.gz)" ;;
  esac
  rest="${base#maurice-}"
  file_version="${rest%-linux-*}"
  file_arch="${rest##*-linux-}"
  file_arch="${file_arch%.tar.gz}"
  [ "$file_arch" = "$ARCH" ] || die "$base is for $file_arch, this machine is $ARCH"
  if [ -n "$VERSION" ] && [ "$VERSION" != "$file_version" ]; then
    die "--version $VERSION does not match $base"
  fi
  VERSION="$file_version"
  ASSET="$base"
  cp "$TARBALL" "$TMP/$ASSET"
  if [ "$NO_VERIFY" = 0 ]; then
    [ -n "$SUMS" ] || SUMS="$(dirname "$TARBALL")/SHA256SUMS"
    [ -f "$SUMS" ] || die "no checksum file $SUMS; pass --sums FILE (or --no-verify)"
    cp "$SUMS" "$TMP/SHA256SUMS"
  fi
else
  [ "$NO_VERIFY" = 0 ] || die "--no-verify is only accepted with --tarball"
  if [ -z "$VERSION" ]; then
    # /releases/latest skips pre-releases, and every 0.x release is one: list the published
    # releases and take the highest X.Y.Z.
    fetch "https://api.github.com/repos/$REPO/releases?per_page=100" "$TMP/releases.json" \
      || die "could not ask GitHub for the newest release; pass --version"
    VERSION=$(tr ',' '\n' < "$TMP/releases.json" \
      | sed -n 's/.*"tag_name": *"v\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)".*/\1/p' \
      | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
    [ -n "$VERSION" ] || die "no release found in $REPO; pass --version"
  fi
  ASSET="maurice-$VERSION-linux-$ARCH.tar.gz"
  url="https://github.com/$REPO/releases/download/v$VERSION"
  say "downloading $ASSET from $url"
  fetch "$url/$ASSET" "$TMP/$ASSET" || die "download failed: $url/$ASSET (does release v$VERSION have a $ARCH build?)"
  fetch "$url/SHA256SUMS" "$TMP/SHA256SUMS" || die "download failed: $url/SHA256SUMS"
fi

if [ "$NO_VERIFY" = 0 ]; then
  want=$(awk -v f="$ASSET" '$2 == f || $2 == "*" f { print $1; exit }' "$TMP/SHA256SUMS")
  [ -n "$want" ] || die "SHA256SUMS has no entry for $ASSET"
  got=$(sha256_of "$TMP/$ASSET")
  [ "$got" = "$want" ] || die "checksum mismatch for $ASSET: expected $want, got $got"
  say "checksum ok ($ASSET)"
else
  say "warning: checksum not verified (--no-verify)"
fi

# --- unpack and check ---------------------------------------------------------------------

gzip -dc "$TMP/$ASSET" | tar -xf - -C "$TMP"
SRC="$TMP/maurice-$VERSION-linux-$ARCH"
[ -f "$SRC/maurice" ] || die "archive does not contain maurice-$VERSION-linux-$ARCH/maurice"
printed=$("$SRC/maurice" --version 2>/dev/null) || die "the new binary does not run on this machine"
[ "$printed" = "maurice $VERSION" ] || die "the new binary reports '$printed', expected 'maurice $VERSION'"

# --- install ------------------------------------------------------------------------------

BIN="$PREFIX/bin"
mkdir -p "$BIN" 2>/dev/null || true
[ -d "$BIN" ] && [ -w "$BIN" ] || die "cannot write to $BIN; run with sudo or pick another --prefix"

old=""
if [ -f "$BIN/maurice" ]; then
  old=$("$BIN/maurice" --version 2>/dev/null || echo "maurice (unknown version)")
  cp -p "$BIN/maurice" "$BIN/maurice.prev"
fi
# Copy next to the target and rename over it: a running panel keeps its old inode.
cp "$SRC/maurice" "$BIN/.maurice.new"
chmod 0755 "$BIN/.maurice.new"
mv -f "$BIN/.maurice.new" "$BIN/maurice"
if [ -f "$BIN/marik" ] && [ ! -L "$BIN/marik" ]; then
  mv -f "$BIN/marik" "$BIN/marik.prev"
fi
ln -sf maurice "$BIN/marik"

if [ -n "$old" ]; then
  say "upgraded: $old -> maurice $VERSION in $BIN (previous binary kept as $BIN/maurice.prev)"
else
  say "installed: maurice $VERSION and marik in $BIN"
fi

# --- next steps ---------------------------------------------------------------------------

case ":${PATH}:" in
  *":$BIN:"*) ;;
  *) say "note: $BIN is not on PATH" ;;
esac

unit=/etc/systemd/system/maurice.service
if [ -f "$unit" ]; then
  exec_path=$(sed -n 's/^ExecStart=\([^ ]*\).*/\1/p' "$unit" | head -n 1)
  say ""
  say "This host is already prepared. Restart the panel to run the new version;"
  say "database migrations are applied when it starts:"
  say ""
  say "    sudo systemctl restart maurice"
  say "    sudo maurice host prepare     # optional: picks up host settings added by this release"
  if [ -n "$exec_path" ] && [ "$exec_path" != "$BIN/maurice" ]; then
    say ""
    say "warning: $unit runs $exec_path, not $BIN/maurice."
    say "Run 'sudo $BIN/maurice host prepare' to point the unit at the new binary."
  fi
  say ""
  say "To go back: sudo mv $BIN/maurice.prev $BIN/maurice && sudo systemctl restart maurice"
  say "(only while the previous version understands the database schema)."
else
  if ! command -v podman >/dev/null 2>&1; then
    say ""
    say "Podman is not installed. Maurice needs Podman 5 with crun, netavark, aardvark-dns,"
    say "passt and uidmap; on Ubuntu 26.04:"
    say ""
    say "    sudo apt install -y podman crun netavark aardvark-dns passt uidmap systemd-container git"
  fi
  say ""
  say "Next steps:"
  say ""
  say "  1. sudo maurice host prepare"
  say "     Installs the panel's PostgreSQL, the host edge (Caddy on 80/443), journald limits"
  say "     and maurice.service, and prints the password of the first user 'admin' ONCE."
  say "  2. sudo systemctl enable --now maurice"
  say "     The panel listens on 127.0.0.1:7700 on this host."
  say "  3. marik login -u admin"
  say "     From your own machine open the UI through SSH:"
  say "       ssh -L 7700:127.0.0.1:7700 <user>@<this host>   then   http://127.0.0.1:7700/"
  say ""
  say "Lost the admin password? sudo maurice host password-reset admin"
fi
