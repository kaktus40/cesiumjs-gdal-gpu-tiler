#!/usr/bin/env bash
# Zero-download 3DTILES_content_voxels demo: generates an 8-band 3D atmospheric
# plume GeoTIFF and exports an OGC 3D Tiles 1.1 octree voxel tileset.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/voxels_demo"
rm -rf "${OUT}"
mkdir -p "${OUT}"

TIF="${OUT}/plume_8bands.tif"
python3 - <<'PY' "${TIF}"
import math, sys
from osgeo import gdal, osr
import numpy as np

path = sys.argv[1]
w, h, bands = 32, 32, 8
drv = gdal.GetDriverByName("GTiff")
ds = drv.Create(path, w, h, bands, gdal.GDT_Float32)
ds.SetGeoTransform([2.28, 0.02 / w, 0.0, 48.87, 0.0, -0.02 / h])
srs = osr.SpatialReference()
srs.ImportFromEPSG(4326)
ds.SetProjection(srs.ExportToWkt())

y, x = np.mgrid[0:h, 0:w].astype(np.float32)
for b in range(bands):
    z_norm = b / max(1, bands - 1)
    cx = 16.0 + 4.0 * math.sin(z_norm * math.pi)
    cy = 16.0 + 3.0 * math.cos(z_norm * math.pi)
    val = np.exp(-((x - cx) ** 2 + (y - cy) ** 2) / 36.0) * (1.0 - 0.5 * z_norm)
    ds.GetRasterBand(b + 1).WriteArray(val.astype(np.float32))
ds.FlushCache()
ds = None
PY

cargo run --manifest-path "${ROOT}/Cargo.toml" --release --bin cesium-tiler -- build-voxels \
  -i "${TIF}" \
  -o "${OUT}/voxels_3dtiles" \
  --min-height 30 --max-height 450 --grid-xy 16 --property-name concentration

ls -lh "${OUT}/voxels_3dtiles" "${OUT}/voxels_3dtiles/subtrees" "${OUT}/voxels_3dtiles/0/0/0"
