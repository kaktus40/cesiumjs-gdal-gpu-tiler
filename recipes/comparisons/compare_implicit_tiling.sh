#!/usr/bin/env bash
# Compare explicit tileset.json vs OGC 3D Tiles 1.1 --implicit-tiling (.subtree)
# on a synthetic DEM exported as 3D Tiles 1.1 terrain.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/compare_implicit_tiling"
rm -rf "${OUT}"
mkdir -p "${OUT}"

TILER="cargo run --manifest-path ${ROOT}/Cargo.toml --release --bin cesium-tiler --"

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
z = 120.0 + 45.0 * np.sin(xx) * np.cos(yy)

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

echo "=== [1/2] Build explicit 3D Tiles 1.1 directory ==="
${TILER} build -i "${DEM}" -o "${OUT}/explicit" --format dir --terrain-format 3dtiles --min-zoom 8 --max-zoom 13

echo "=== [2/2] Build implicitTiling 3D Tiles 1.1 directory (--implicit-tiling) ==="
${TILER} build -i "${DEM}" -o "${OUT}/implicit" --format dir --terrain-format 3dtiles --implicit-tiling --min-zoom 8 --max-zoom 13

echo ""
echo "=== Comparison: Explicit vs --implicit-tiling ==="
python3 - <<'PY' "${OUT}/explicit" "${OUT}/implicit"
import json, os, sys

for label, d in [("Explicit tileset.json", sys.argv[1]), ("Implicit (.subtree)", sys.argv[2])]:
    ts = os.path.join(d, "tileset.json")
    ts_sz = os.path.getsize(ts)
    sub = os.path.join(d, "subtrees", "0.0.0.subtree")
    sub_sz = os.path.getsize(sub) if os.path.exists(sub) else 0
    glbs = sum(1 for r, _, fs in os.walk(d) for f in fs if f.endswith(".glb"))
    doc = json.load(open(ts))
    has_impl = "implicitTiling" in doc.get("root", {})
    print(f"  {label:24s} | tileset.json={ts_sz:6d} B | subtree={sub_sz:5d} B | glbs={glbs:3d} | implicitTiling={has_impl}")
PY
