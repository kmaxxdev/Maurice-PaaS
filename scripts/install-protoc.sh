#!/usr/bin/env bash
# Install a pinned protoc (needed by maurice-api's build script) into DIR/bin, checking
# the download against a pinned SHA-256. Used by the GitHub workflows.
#
#   scripts/install-protoc.sh [DIR]     # default: $HOME/.local; prints DIR/bin
set -euo pipefail

VERSION=36.2
DIR="${1:-$HOME/.local}"

case "$(uname -m)" in
  x86_64) ARCH=x86_64; SHA=121f6c7afe1d4d0e3ea6aab9432038599250134cbf4474cb1167d2c7decd4278 ;;
  aarch64) ARCH=aarch_64; SHA=8b8f18bd2b30346efbc698dd5a73dd7c805f3ef8380f6dfc95c768f3f1852f6a ;;
  *) echo "error: no pinned protoc for $(uname -m)" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
zip="$tmp/protoc.zip"
curl -fsSL --retry 3 -o "$zip" \
  "https://github.com/protocolbuffers/protobuf/releases/download/v$VERSION/protoc-$VERSION-linux-$ARCH.zip"
echo "$SHA  $zip" | sha256sum -c --quiet -
mkdir -p "$DIR"
unzip -q -o "$zip" -d "$DIR" bin/protoc 'include/*'
rm -rf "$tmp"
"$DIR/bin/protoc" --version >&2
echo "$DIR/bin"
