#!/usr/bin/env bash
# Recipe: build terrain (+ optional imagery) from IGN or synthetic data, then
# launch cesium-viewer to display the result in a browser.
#
# Usage:
#   BIN=./target/debug/cesium-tiler VIEWER=./target/debug/cesium-viewer \
#     bash recipes/demos/ign_viewer_demo.sh [IGN_DEM_PATH] [IGN_ORTHO_PATH]
#
# If IGN paths are given (or found under ./input/), they are used; otherwise a
# tiny synthetic DEM + RGB raster is generated so the recipe stays runnable.
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
VIEWER="${VIEWER:-./target/debug/cesium-viewer}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

DEM_IN="${1:-}"
ORTHO_IN="${2:-}"
# Auto-discover under ./input if not passed.
if [ -z "$DEM_IN" ]; then
  for c in input/*.tif input/**/*.tif input/*.vrt; do [ -f "$c" ] && { DEM_IN="$c"; break; }; done || true
fi
if [ -z "$ORTHO_IN" ]; then
  for c in input/*ortho* input/*ORTHO*; do [ -f "$c" ] && { ORTHO_IN="$c"; break; }; done || true
fi

echo "=== DEM source: ${DEM_IN:-<synthetic>} ==="
if [ -n "$DEM_IN" ] && [ -f "$DEM_IN" ]; then
  cp "$DEM_IN" "$TMP/dem.tif"
else
  "$BIN" generate-test-dem -o "$TMP/dem.tif" --west 2.30 --south 48.80 --east 2.40 --north 48.90 --width 513 --height 513
fi

echo "=== Build terrain ==="
"$BIN" build -i "$TMP/dem.tif" -o "$TMP/terrain.sqlite" --max-zoom 8 --no-gzip 2>&1 | tail -3

IMAGERY_FLAG=""
if [ -n "$ORTHO_IN" ] && [ -f "$ORTHO_IN" ]; then
  echo "=== Build imagery from $ORTHO_IN ==="
  cp "$ORTHO_IN" "$TMP/ortho.tif"
  "$BIN" build-imagery -i "$TMP/ortho.tif" -o "$TMP/imagery.sqlite" --max-zoom 8 --tile-format webp --quality 78 2>&1 | tail -2
  IMAGERY_FLAG="--imagery $TMP/imagery.sqlite"
else
  echo "=== (no ortho input; generating synthetic RGB) ==="
  python3 - "$TMP/ortho.tif" <<'PY'
import sys
from osgeo import gdal, osr
p=sys.argv[1]
ds=gdal.GetDriverByName('GTiff').Create(p,256,256,3,gdal.GDT_Byte)
ds.SetGeoTransform((2.30,(2.40-2.30)/256,0,48.90,0,-(48.90-48.80)/256))
srs=osr.SpatialReference(); srs.ImportFromEPSG(4326); ds.SetProjection(srs.ExportToWkt())
for b in range(1,4):
    ds.GetRasterBand(b).WriteRaster(0,0,256,256, bytes([(i*b*7)%256 for i in range(256*256)]))
ds.FlushCache()
PY
  "$BIN" build-imagery -i "$TMP/ortho.tif" -o "$TMP/imagery.sqlite" --max-zoom 8 --tile-format webp --quality 78 2>&1 | tail -2
  IMAGERY_FLAG="--imagery $TMP/imagery.sqlite"
fi

echo
echo "=== Launching cesium-viewer ==="
echo "Open http://127.0.0.1:8080/ in your browser."
echo "Press Ctrl-C to stop."
# shellcheck disable=SC2086
"$VIEWER" "$TMP/terrain.sqlite" $IMAGERY_FLAG --port 8080