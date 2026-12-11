#!/usr/bin/env bash
# Recipe: build-mesh writing a single SQLite archive (no downloads).
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/mesh.obj" <<'EOF'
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

OUT="$TMP/out.sqlite"
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$OUT" --max-tris-per-node 4
echo "--- sqlite tables ---"
python3 -c "import sqlite3; c=sqlite3.connect('$OUT'); print(c.execute(\"SELECT name FROM sqlite_master WHERE type='table'\").fetchall()); print('tiles:', c.execute('SELECT count(*) FROM mesh_tiles').fetchone()[0])"