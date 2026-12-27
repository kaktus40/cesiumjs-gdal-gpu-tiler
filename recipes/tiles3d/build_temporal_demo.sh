#!/usr/bin/env bash
# Zero-download temporal 3D Tiles 1.1 demo: builds two dated terrain epochs
# (2024-01-01 and 2026-01-01) and combines them with `cesium-tiler build-temporal`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/temporal_demo"
rm -rf "${OUT}"
mkdir -p "${OUT}"

TILER="cargo run --manifest-path ${ROOT}/Cargo.toml --release --bin cesium-tiler --"

python3 - <<'PY' "${OUT}/dem_2024.tif" "${OUT}/dem_2026.tif"
import math, sys
from osgeo import gdal, osr
import numpy as np

for idx, path in enumerate(sys.argv[1:]):
    w, h = 128, 128
    x = np.linspace(0, 2 * math.pi, w, dtype=np.float32)
    y = np.linspace(0, 2 * math.pi, h, dtype=np.float32)
    xx, yy = np.meshgrid(x, y)
    shift = 0.0 if idx == 0 else 12.0
    z = 100.0 + 25.0 * np.sin(xx) * np.cos(yy) + shift * np.exp(-((xx - 3.14) ** 2 + (yy - 3.14) ** 2))
    drv = gdal.GetDriverByName("GTiff")
    ds = drv.Create(path, w, h, 1, gdal.GDT_Float32)
    ds.SetGeoTransform([2.28, 0.02 / w, 0.0, 48.87, 0.0, -0.02 / h])
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(4326)
    ds.SetProjection(srs.ExportToWkt())
    ds.GetRasterBand(1).WriteArray(z.astype(np.float32))
    ds.FlushCache()
    ds = None
PY

${TILER} build -i "${OUT}/dem_2024.tif" -o "${OUT}/epoch_2024" --format dir --terrain-format 3dtiles --min-zoom 10 --max-zoom 12
${TILER} build -i "${OUT}/dem_2026.tif" -o "${OUT}/epoch_2026" --format dir --terrain-format 3dtiles --min-zoom 10 --max-zoom 12
${TILER} build-temporal \
  -i "2024-01-01=${OUT}/epoch_2024" "2026-01-01=${OUT}/epoch_2026" \
  -o "${OUT}/merged_temporal"

cat "${OUT}/merged_temporal/tileset.json"
