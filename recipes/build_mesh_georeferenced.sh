#!/usr/bin/env bash
# Recipe: georeferenced build-mesh (local mesh placed on a WGS84 tangent plane).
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
EOF

OUT="$TMP/out"
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$OUT" --origin 2.35,48.85,100 --up-axis y --max-tris-per-node 4
echo "--- bounding volume ---"
python3 -c "import json; d=json.load(open('$OUT/tileset.json')); print(json.dumps(d['root']['boundingVolume']))"
echo "--- files ---"
find "$OUT" -type f | head