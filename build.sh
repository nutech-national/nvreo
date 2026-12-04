#!/bin/bash
# Build nvreo. Needs cargo (macOS: brew install rust) and git.
#   proof/build.sh            unmodified neolink_core at the pinned commit
#   proof/build.sh patched    neolink_core + neolink-core-idle.patch (the cheap-idle build the numbers come from)
# The binary lands in $NVREO_TARGET/release/nvreo (default: a temp dir printed at the end; ~270 MB of build files).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
REV=6e05e7844b5b50f89787d30bffcbbd3471bfcfde
URL=https://github.com/QuantumEntangledAndy/neolink.git
OUT="${NVREO_TARGET:-$(mktemp -d)}"
cd "$HERE/nvreo"
if [ "${1:-}" = patched ]; then
  SRC="$OUT/neolink-src"
  [ -d "$SRC/.git" ] || git clone -q "$URL" "$SRC"
  git -C "$SRC" checkout -q -f "$REV"
  git -C "$SRC" apply "$HERE/neolink-core-idle.patch"
  CARGO_TARGET_DIR="$OUT" cargo build --release --config "patch.\"$URL\".neolink_core.path=\"$SRC/crates/core\""
else
  CARGO_TARGET_DIR="$OUT" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release
fi
echo "built: $OUT/release/nvreo"
