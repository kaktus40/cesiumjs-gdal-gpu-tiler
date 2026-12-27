#!/usr/bin/env bash
# Compare Gaussian Splatting 3D Tiles 1.1 with vs without --spz-only
# (hybrid POINTS fallback + SPZ v3 vs compact SPZ-only GLBs).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/compare_splats_spz_only"
rm -rf "${OUT}"
mkdir -p "${OUT}"

PLY="${OUT}/synthetic_splats.ply"
python3 - <<'PY' "${PLY}"
import math, struct, sys

path = sys.argv[1]
n = 2000
header = f"""ply
format binary_little_endian 1.0
element vertex {n}
property float x
property float y
property float z
property float f_dc_0
property float f_dc_1
property float f_dc_2
property float opacity
property float scale_0
property float scale_1
property float scale_2
property float rot_0
property float rot_1
property float rot_2
property float rot_3
end_header
"""
with open(path, "wb") as f:
    f.write(header.encode("ascii"))
    for i in range(n):
        ang = i * 0.1
        x = 5.0 * math.cos(ang)
        y = (i % 20) * 0.25
        z = 5.0 * math.sin(ang)
        f.write(struct.pack(
            "<14f",
            x, y, z,
            0.3, -0.1, 0.2,
            1.5,
            -2.0, -2.0, -2.0,
            1.0, 0.0, 0.0, 0.0,
        ))
PY

TILER="cargo run --manifest-path ${ROOT}/Cargo.toml --release --bin cesium-tiler --"

echo "=== [1/2] Build hybrid GLBs (POINTS fallback + SPZ v3) ==="
${TILER} build-splats \
  -i "${PLY}" \
  -o "${OUT}/splats_hybrid.sqlite" \
  --origin 2.2945,48.8584,35 \
  --leaf-zoom 18 --lod-levels 2 --sh-degree 0

echo "=== [2/2] Build compact SPZ-only GLBs (--spz-only) ==="
${TILER} build-splats \
  -i "${PLY}" \
  -o "${OUT}/splats_spz_only.sqlite" \
  --origin 2.2945,48.8584,35 \
  --leaf-zoom 18 --lod-levels 2 --sh-degree 0 \
  --spz-only

echo ""
echo "=== Comparison: Hybrid vs --spz-only ==="
python3 - <<'PY' "${OUT}/splats_hybrid.sqlite" "${OUT}/splats_spz_only.sqlite"
import os, sqlite3, sys

for label, path in [("Hybrid (default)", sys.argv[1]), ("SPZ-only (--spz-only)", sys.argv[2])]:
    sz = os.path.getsize(path)
    con = sqlite3.connect(path)
    tiles, payload = con.execute("SELECT COUNT(*), COALESCE(SUM(LENGTH(tile_data)), 0) FROM tiles").fetchone()
    con.close()
    print(f"  {label:24s} | file={sz/1024:8.1f} KiB | tiles={tiles:3d} | payload={payload/1024:8.1f} KiB")
PY
