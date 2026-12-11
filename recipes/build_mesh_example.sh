#!/usr/bin/env bash
# Recipe: build-mesh on a tiny synthetic photogrammetric mesh (no downloads).
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/mesh.obj" <<'EOF'
v 0 0 0
v 10 0 0
v 0 10 0
v 10 10 0
v 0 0 5
v 10 0 5
v 0 10 5
v 10 10 5
vt 0 0
vt 1 0
vt 0 1
vt 1 1
f 1/1 2/2 3/3
f 2/2 4/4 3/3
f 5/1 6/2 7/3
f 6/2 8/4 7/3
f 1/1 5/1 2/2
f 5/1 6/2 2/2
EOF

OUT="$TMP/out"
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$OUT" --max-tris-per-node 4
echo "--- tileset.json ---"
head -c 400 "$OUT/tileset.json"; echo
echo "--- files ---"
find "$OUT" -type f | head