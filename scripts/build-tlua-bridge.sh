#!/usr/bin/env bash
# Rebuild vendor/tlua/libtlua.a from the TypeLua compiler sources.
#
# The Go bridge command is committed in the TypeLua repository itself at
# cmd/aura-tlua-bridge (it imports TypeLua's internal/compiler packages, so it
# must live inside that Go module). This script only builds it.
#
#   TYPELUA_SRC=/path/to/TypeLua scripts/build-tlua-bridge.sh
#
# Default TYPELUA_SRC: ../TypeLua (the sibling checkout used by the umbrella).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TYPELUA_SRC="${TYPELUA_SRC:-$ROOT/../TypeLua}"
OUT="$ROOT/vendor/tlua"

if [ ! -f "$TYPELUA_SRC/cmd/aura-tlua-bridge/main.go" ]; then
  echo "error: $TYPELUA_SRC is not a TypeLua checkout with cmd/aura-tlua-bridge (set TYPELUA_SRC)" >&2
  exit 1
fi

mkdir -p "$OUT"
(
  cd "$TYPELUA_SRC"
  CGO_ENABLED=1 go build -buildmode=c-archive -o "$OUT/libtlua.a" ./cmd/aura-tlua-bridge
)
cp "$OUT/libtlua.h" "$OUT/tlua_bridge.h"
echo "built $OUT/libtlua.a ($(du -h "$OUT/libtlua.a" | cut -f1)) from $TYPELUA_SRC"
