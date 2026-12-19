#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Example: Terrain Flattening (Multi-Zone File vs Single CLI Zone)
# =============================================================================
# 1. Generates a synthetic alpine DEM GeoTIFF (Chamonix test bounds)
# 2. Writes a multi-zone 3D GeoJSON (sloped runway pad + flat helipad with
#    per-feature `blend_m` override) for `--flatten-polygon`
# 3. Builds two pyramids side by side:
#    - Multi-zone file via `--flatten-polygon`
#    - Single inline zone via `--flatten-zone "west,south,east,north,z"`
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
OUT_INLINE_DB="./output/flatten_demo_inline.sqlite"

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
    },
    {
      "type": "Feature",
      "properties": { "name": "Flat Helipad", "elevation": 1880.0, "blend_m": 8.0 },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[
          [6.815, 45.925],
          [6.825, 45.925],
          [6.825, 45.932],
          [6.815, 45.932],
          [6.815, 45.925]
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

${TILER} build \
  -i "${DEM}" \
  -o "${OUT_INLINE_DB}" \
  --no-config \
  --format sqlite \
  --min-zoom 0 --max-zoom 15 \
  --max-error 1.0 \
  --flatten-zone "6.820,45.895,6.835,45.902,1750.0" \
  --flatten-blend 15.0 \
  --flatten-datum wgs84

echo "Comparison (multi-zone file vs single inline CLI zone):"
ls -lh "${OUT_DB}" "${OUT_INLINE_DB}"
echo "Done! Preview in CesiumJS with:"
echo "  ${VIEWER} ${OUT_DB}"
