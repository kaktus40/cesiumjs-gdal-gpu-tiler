#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous LiDAR Point Cloud (.las / .laz / .copc.laz) -> OGC 3D Tiles 1.1
# =============================================================================
# Automatically downloads the smallest possible public .laz sample
# (`point-color.laz`, ~13 KiB, 1,065 points, UTM 10N EPSG:32610) into
# `./input/lidar/` if no `.las`/`.laz` file is present.
# Override `LIDAR_URL`, `SOURCE_SRS=EPSG:2154`, `VERTICAL_DATUM=wgs84` for
# IGN LiDAR HD `.copc.laz` tiles.
# =============================================================================

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
LIDAR_DIR="./input/lidar"
OUT_DB="./output/pointcloud.sqlite"
STYLE_JSON="./output/pointcloud_style.json"
DEFAULT_LAZ_URL="https://raw.githubusercontent.com/laz-rs/laz-rs/master/tests/data/point-color.laz"
LIDAR_URL="${LIDAR_URL:-${DEFAULT_LAZ_URL}}"

mkdir -p "${LIDAR_DIR}" ./output

if [[ ! -x "${TILER}" ]]; then
  cargo build --release --workspace
fi

if ! find "${LIDAR_DIR}" -maxdepth 2 -type f \( -iname '*.las' -o -iname '*.laz' \) | grep -q .; then
  DEST_LAZ="${LIDAR_DIR}/$(basename "${LIDAR_URL}")"
  echo "[1/2] Downloading tiny LiDAR sample to ${DEST_LAZ}..."
  curl -fsSL -o "${DEST_LAZ}.part" "${LIDAR_URL}"
  mv "${DEST_LAZ}.part" "${DEST_LAZ}"
fi

echo "[2/2] Building OGC 3D Tiles 1.1 point cloud (pure-Rust LAZ + streaming)..."
${TILER} build-pointcloud \
  -i "${LIDAR_DIR}" \
  -o "${OUT_DB}" \
  --source-srs "${SOURCE_SRS:-EPSG:32610}" \
  --leaf-zoom 16 \
  --lod-levels 4 \
  --vertical-datum "${VERTICAL_DATUM:-preserve}"

cat > "${STYLE_JSON}" << 'EOF'
{
  "pointSize": 3.0,
  "color": {
    "conditions": [
      ["${classification} === 2", "color('#a67c52')"],
      ["${classification} >= 3 && ${classification} <= 5", "color('#22c55e')"],
      ["${classification} === 6", "color('#ef4444')"],
      ["${classification} === 9", "color('#38bdf8')"],
      ["true", "color('#e2e8f0')"]
    ]
  }
}
EOF

echo "Done! Preview with classification styling (pass your terrain.sqlite if available):"
echo "  ${VIEWER} <terrain.sqlite> --tiles3d lidar=${OUT_DB} --tiles3d-style ${STYLE_JSON}"
