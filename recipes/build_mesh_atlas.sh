#!/usr/bin/env bash
# Recipe: build-mesh with texture atlas repacking (no downloads).
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# A tiny PPM texture (GDAL-readable) referenced by the MTL.
python3 - "$TMP" <<'PY'
d=__import__('sys').argv[1]
w,h=8,8
data=b'P6\n%d %d\n255\n'%(w,h)+bytes([ (i*37)%256 for i in range(w*h*3)])
open(d+'/tex.ppm','wb').write(data)
PY

cat > "$TMP/mesh.mtl" <<'EOF'
newmtl mat0
Kd 1.0 1.0 1.0
map_Kd tex.ppm
EOF

cat > "$TMP/mesh.obj" <<'EOF'
mtllib mesh.mtl
usemtl mat0
v 0 0 0
v 10 0 0
v 0 10 0
v 10 10 0
vt 0 0
vt 1 0
vt 0 1
vt 1 1
f 1/1 2/2 3/3
f 2/2 4/4 3/3
EOF

OUT="$TMP/out"
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$OUT" --atlas --max-tris-per-node 4
echo "--- files ---"
find "$OUT" -type f | head