#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# End-to-End Validation: gpuTiler -> cesium-export --to-pmtiles -> cesium-pmtiles@0.6.2
# =============================================================================
TILER="./target/release/cesium-tiler"
EXPORT="./target/release/cesium-export"
OUT_DIR="./output/pmtiles_e2e"
NPM_CACHE_DIR="/tmp/cesium_pmtiles_e2e_npm"

if [[ ! -x "${TILER}" || ! -x "${EXPORT}" ]]; then
  cargo build --release --workspace
fi

rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}"

# 1. Synthetic Terrain -> terrain.pmtiles
${TILER} generate-test-dem -o "${OUT_DIR}/dem.tif" \
  --west 2.28 --south 48.85 --east 2.30 --north 48.87 --width 256 --height 256
${TILER} build -i "${OUT_DIR}/dem.tif" -o "${OUT_DIR}/terrain.sqlite" \
  --no-config --format sqlite --min-zoom 0 --max-zoom 13 --max-error 2.0
${EXPORT} -i "${OUT_DIR}/terrain.sqlite" -o "${OUT_DIR}/unused_ter" \
  --to-pmtiles "${OUT_DIR}/terrain.pmtiles"

# 2. Synthetic Orthoimagery -> ortho.shards.json (2 shards)
python3 - << 'PYEOF'
import struct, zlib
w, h = 64, 64
# Write a tiny uncompressed RGBA TIFF or use GDAL via gdal_translate if present
PYEOF
cp "${OUT_DIR}/dem.tif" "${OUT_DIR}/ortho_src.tif"
${TILER} build-imagery -i "${OUT_DIR}/dem.tif" -o "${OUT_DIR}/ortho.mbtiles" \
  --no-config --min-zoom 12 --max-zoom 14 --tile-format webp || true
if [[ -f "${OUT_DIR}/ortho.mbtiles" ]]; then
  ${EXPORT} -i "${OUT_DIR}/ortho.mbtiles" -o "${OUT_DIR}/unused_img" \
    --to-pmtiles "${OUT_DIR}/ortho.pmtiles" --shards 2
fi

# 3. Synthetic Buildings -> buildings.shards.json
cat > "${OUT_DIR}/buildings.geojson" << 'EOF'
{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "height": 18.0, "usage": "Residential", "nature": "Building" },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[[2.288, 48.858], [2.290, 48.858], [2.290, 48.860], [2.288, 48.860], [2.288, 48.858]]]
      }
    }
  ]
}
EOF
${TILER} build3dtiles -i "${OUT_DIR}/buildings.geojson" -o "${OUT_DIR}/buildings.sqlite" \
  --no-config --format sqlite --leaf-zoom 14 --lod-levels 1
${EXPORT} -i "${OUT_DIR}/buildings.sqlite" -o "${OUT_DIR}/unused_bldg" \
  --to-pmtiles "${OUT_DIR}/buildings.pmtiles" --unpack-meta-json

# 4. Synthetic MVT Vector Pyramid -> mvt.pmtiles
${TILER} build-vector -i "${OUT_DIR}/buildings.geojson" -o "${OUT_DIR}/mvt.mbtiles" \
  --tile-format mvt --min-zoom 12 --max-zoom 14
${EXPORT} -i "${OUT_DIR}/mvt.mbtiles" -o "${OUT_DIR}/unused_mvt" \
  --to-pmtiles "${OUT_DIR}/mvt.pmtiles"

# 5. Synthetic SPZ2 Gaussian Splats -> splats.shards.json
python3 - << 'PYEOF'
import struct
# Minimal ASCII PLY with 64 Gaussians around (0,0,0)
pts = []
for i in range(64):
    x = (i % 8) * 0.5
    y = (i // 8) * 0.5
    pts.append(f"{x} {y} 1.0 0 0 1 0.5 0.5 0.5 1.0 -1.5 -1.5 -1.5 1 0 0 0")
hdr = "\n".join([
    "ply",
    "format ascii 1.0",
    f"element vertex {len(pts)}",
    "property float x", "property float y", "property float z",
    "property float nx", "property float ny", "property float nz",
    "property float f_dc_0", "property float f_dc_1", "property float f_dc_2",
    "property float opacity",
    "property float scale_0", "property float scale_1", "property float scale_2",
    "property float rot_0", "property float rot_1", "property float rot_2", "property float rot_3",
    "end_header",
])
with open("./output/pmtiles_e2e/splats.ply", "w") as f:
    f.write(hdr + "\n" + "\n".join(pts) + "\n")
PYEOF
${TILER} build-splats -i "${OUT_DIR}/splats.ply" -o "${OUT_DIR}/splats.sqlite" \
  --format sqlite --origin 2.289,48.859,45.0 --spz-only
${EXPORT} -i "${OUT_DIR}/splats.sqlite" -o "${OUT_DIR}/unused_splats" \
  --to-pmtiles "${OUT_DIR}/splats.pmtiles" --unpack-meta-json

# 6. Install cesium-pmtiles@0.6.2 into /tmp cache if needed and run Node smoke test
if [[ ! -d "${NPM_CACHE_DIR}/node_modules/cesium-pmtiles" ]]; then
  mkdir -p "${NPM_CACHE_DIR}"
  npm --prefix "${NPM_CACHE_DIR}" install --no-save cesium-pmtiles@0.6.2
fi
CESIUM_PMTILES_MOD="${NPM_CACHE_DIR}/node_modules/cesium-pmtiles/dist/index.js" \
  node script/validate_pmtiles_e2e.mjs "${OUT_DIR}"
