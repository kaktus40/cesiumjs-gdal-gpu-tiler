#!/usr/bin/env bash
# Compare terrain output formats on a synthetic DEM:
#   1) quantized-mesh-1.0 (.terrain + layer.json)
#   2) OGC 3D Tiles 1.1 (--terrain-format 3dtiles: .glb + tileset.json)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/compare_terrain_3dtiles"
rm -rf "${OUT}"
mkdir -p "${OUT}"

TILER="cargo run --manifest-path ${ROOT}/Cargo.toml --release --bin cesium-tiler --"

echo "=== [1/3] Generate synthetic 256x256 DEM ==="
DEM="${OUT}/synthetic_dem.tif"
python3 - <<'PY' "${DEM}"
import math, sys
from osgeo import gdal, osr
import numpy as np

path = sys.argv[1]
w, h = 256, 256
x = np.linspace(0, 4 * math.pi, w, dtype=np.float32)
y = np.linspace(0, 4 * math.pi, h, dtype=np.float32)
xx, yy = np.meshgrid(x, y)
z = 120.0 + 45.0 * np.sin(xx) * np.cos(yy) + 15.0 * np.sin(0.5 * xx)

drv = gdal.GetDriverByName("GTiff")
ds = drv.Create(path, w, h, 1, gdal.GDT_Float32)
ds.SetGeoTransform([2.28, 0.02 / w, 0.0, 48.87, 0.0, -0.02 / h])
srs = osr.SpatialReference()
srs.ImportFromEPSG(4326)
ds.SetProjection(srs.ExportToWkt())
ds.GetRasterBand(1).WriteArray(z)
ds.FlushCache()
ds = None
PY

echo "=== [2/3] Build quantized-mesh-1.0 SQLite ==="
${TILER} build -i "${DEM}" -o "${OUT}/terrain_qm.sqlite" --format sqlite --min-zoom 8 --max-zoom 12

echo "=== [3/3] Build OGC 3D Tiles 1.1 terrain SQLite (--terrain-format 3dtiles) ==="
${TILER} build -i "${DEM}" -o "${OUT}/terrain_3dtiles.sqlite" --format sqlite --terrain-format 3dtiles --min-zoom 8 --max-zoom 12

echo ""
echo "=== Comparison: quantized-mesh-1.0 vs 3D Tiles 1.1 ==="
python3 - <<'PY' "${OUT}/terrain_qm.sqlite" "${OUT}/terrain_3dtiles.sqlite"
import os, sqlite3, sys

for label, path in [("quantized-mesh-1.0", sys.argv[1]), ("3D Tiles 1.1 (.glb)", sys.argv[2])]:
    sz = os.path.getsize(path)
    con = sqlite3.connect(path)
    tiles, payload = con.execute("SELECT COUNT(*), COALESCE(SUM(LENGTH(tile_data)), 0) FROM tiles").fetchone()
    fmt = con.execute("SELECT value FROM metadata WHERE name='format'").fetchone()[0]
    con.close()
    print(f"  {label:22s} | format={fmt:18s} | file={sz/1024:8.1f} KiB | tiles={tiles:3d} | payload={payload/1024:8.1f} KiB")
PY
