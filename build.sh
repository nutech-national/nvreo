#!/bin/bash
# Build nvreo. Needs cargo (macOS: brew install rust) and git.
#   ./build.sh patched    neolink_core + neolink-core-idle.patch + neolink-core-recordings.patch +
#                         neolink-core-settings.patch: the helper
#   ./build.sh            unmodified neolink_core at the pinned commit (does not build: the SD card needs the patch)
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
  git -C "$SRC" clean -q -f -d
  git -C "$SRC" apply "$HERE/neolink-core-idle.patch"
  git -C "$SRC" apply "$HERE/neolink-core-recordings.patch"
  git -C "$SRC" apply "$HERE/neolink-core-settings.patch"
  if [ "${2:-}" = test ]; then      # ./build.sh patched test: the helper's own unit tests first
    CARGO_TARGET_DIR="$OUT" cargo test --release --config "patch.\"$URL\".neolink_core.path=\"$SRC/crates/core\""
  fi
  CARGO_TARGET_DIR="$OUT" cargo build --release --config "patch.\"$URL\".neolink_core.path=\"$SRC/crates/core\""
else
  CARGO_TARGET_DIR="$OUT" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release
fi
echo "built: $OUT/release/nvreo"
