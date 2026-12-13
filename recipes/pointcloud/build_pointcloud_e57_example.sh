#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous LiDAR Point Cloud (.e57, ASTM E2807) -> OGC 3D Tiles 1.1
# =============================================================================
# Generates a synthetic ~200 000-point E57 spread over Paris (EPSG:4326) with
# RGB colour via the gen_e57_paris example, then tiles it with build-pointcloud.
# Preview with cesium-viewer using --serve (or SERVE=1).
# =============================================================================

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
BUNNY_URL="https://raw.githubusercontent.com/cry-inc/e57/master/testdata/bunnyDouble.e57"
BUNNY_FILE="./output/bunnyDouble.e57"
E57_FILE="./output/paris_bunny.e57"
OUT_DB="./output/pointcloud_e57.sqlite"
PORT="${PORT:-8080}"
SERVE="${SERVE:-0}"
N_POINTS="${N_POINTS:-200000}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --serve)
      SERVE=1
      shift
      ;;
    -h|--help)
      echo "Usage: ./recipes/pointcloud/build_pointcloud_e57_example.sh [--serve]"
      echo "  --serve   Launch cesium-viewer after building"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

mkdir -p ./output

if [[ ! -x "${TILER}" ]]; then
  cargo build --release -p cesium-tiler
fi

if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
  cargo build --release -p cesium-viewer
fi

if [[ ! -f "${BUNNY_FILE}" ]]; then
  echo "[1/4] Downloading Stanford bunny sample (bunnyDouble.e57, 743 KB)..."
  curl -sL -o "${BUNNY_FILE}" "${BUNNY_URL}"
fi
echo "[2/4] Re-projecting bunny onto Paris (coloured by height)..."
cargo run --quiet --example gen_e57_bunny_paris -p cesium-tiler-core -- "${BUNNY_FILE}" "${E57_FILE}"

echo "[2/3] Building OGC 3D Tiles 1.1 point cloud from E57 (pure-Rust reader)..."
${TILER} build-pointcloud \
  -i "${E57_FILE}" \
  -o "${OUT_DB}" \
  --source-srs EPSG:4326 \
  --leaf-zoom 16 \
  --lod-levels 4 \
  --vertical-datum preserve

# Minimal companion terrain over the same extent so cesium-viewer has a source.
TERRAIN_DB="./output/pointcloud_e57_terrain.sqlite"
if [[ ! -f "${TERRAIN_DB}" ]]; then
  cat > ./output/paris_terrain.asc <<'EOF'
ncols         8
nrows         8
xllcorner     2.29
yllcorner     48.81
cellsize      0.015
NODATA_value  -9999
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
10.0 10.0 10.0 10.0 10.0 10.0 10.0 10.0
EOF
  ${TILER} build -i ./output/paris_terrain.asc -o "${TERRAIN_DB}" --format sqlite --no-config --max-zoom 12 --vertical-datum preserve >/dev/null 2>&1
fi

echo "Done! Output: ${OUT_DB}"
if [[ "${SERVE}" == "1" ]]; then
  echo "[3/3] Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  STYLE_JSON="./output/pointcloud_e57_style.json"
cat > "${STYLE_JSON}" << 'EOF'
{
  "pointSize": 8.0,
  "color": "color('cyan')"
}
EOF
exec "${VIEWER}" "${TERRAIN_DB}" --tiles3d "e57=${OUT_DB}" --tiles3d-style "${STYLE_JSON}" --port "${PORT}"
else
  echo "To visualise it with CesiumJS, run:"
  STYLE_JSON="./output/pointcloud_e57_style.json"
  echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d e57=${OUT_DB} --tiles3d-style ${STYLE_JSON} --port ${PORT}"
  echo ""
  echo "Or re-run with auto-launch:"
  echo "  ./recipes/pointcloud/build_pointcloud_e57_example.sh --serve"
fi