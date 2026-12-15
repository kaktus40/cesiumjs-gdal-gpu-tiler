#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="./target/release/cesium-tiler"
if [[ ! -x "${TILER}" ]]; then
  cargo build --release --workspace
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Build a modest mesh (grid of triangles) to force subdivision.
python3 - "$TMP/mesh.obj" <<'PY'
import sys
out = sys.argv[1]
n = 8
with open(out, "w") as f:
    for i in range(n+1):
        for j in range(n+1):
            f.write(f"v {i} {j} 0\n")
    for i in range(n):
        for j in range(n):
            a = i*(n+1)+j+1
            b = a+1
            c = a+(n+1)
            d = c+1
            f.write(f"f {a} {b} {c}\n")
            f.write(f"f {b} {d} {c}\n")
PY

echo "=== Without QEM (--no-qem, leaves only) ==="
"$TILER" build-mesh -i "$TMP/mesh.obj" -o "$TMP/noqem" \
  --max-tris-per-node 8 --no-qem 2>&1 | tail -1
echo "glb files: $(find "$TMP/noqem" -name '*.glb' | wc -l)"
echo ""
echo "=== With --qem-ratio 0.25 (multi-LOD) ==="
"$TILER" build-mesh -i "$TMP/mesh.obj" -o "$TMP/qem" \
  --max-tris-per-node 8 --qem-ratio 0.25 2>&1 | tail -1
echo "glb files: $(find "$TMP/qem" -name '*.glb' | wc -l)"