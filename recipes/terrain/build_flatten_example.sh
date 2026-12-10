#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Example: 3D Polygon Terrain Flattening / Grading
# =============================================================================
# 1. Generates a synthetic alpine DEM GeoTIFF (Chamonix test bounds)
# 2. Writes a 3D GeoJSON polygon (sloped pad from 1800 m to 1950 m WGS84)
# 3. Builds a quantized-mesh-1.0 pyramid with `--flatten-polygon` + 25 m blend
# =============================================================================

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
mkdir -p ./output

if [[ ! -x "${TILER}" ]]; then
  cargo build --release --workspace
fi

DEM="./output/flatten_demo_dem.tif"
POLY="./output/flatten_demo_pad3d.geojson"
OUT_DB="./output/flatten_demo_terrain.sqlite"

${TILER} generate-test-dem \
  -o "${DEM}" \
  --west 6.80 --south 45.88 --east 6.90 --north 45.95 \
  --width 1024 --height 1024

cat > "${POLY}" << 'EOF'
{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "name": "Sloped Runway Pad" },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[
          [6.835, 45.905, 1800.0],
          [6.865, 45.905, 1950.0],
          [6.865, 45.920, 1950.0],
          [6.835, 45.920, 1800.0],
          [6.835, 45.905, 1800.0]
        ]]
      }
    }
  ]
}
EOF

${TILER} build \
  -i "${DEM}" \
  -o "${OUT_DB}" \
  --no-config \
  --format sqlite \
  --min-zoom 0 --max-zoom 15 \
  --max-error 1.0 \
  --flatten-polygon "${POLY}" \
  --flatten-blend 25.0 \
  --flatten-datum wgs84

echo "Done! Preview in CesiumJS with:"
echo "  ${VIEWER} ${OUT_DB}"
