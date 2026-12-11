#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"

if [[ ! -x "${TILER}" ]]; then
  cargo build --release --workspace
fi

OUT="./output/air_gapped_kit"
rm -rf "${OUT}"
mkdir -p "${OUT}"

# 1. Terrain (quantized-mesh-1.0)
DEM="${OUT}/dem.tif"
TERRAIN_DB="${OUT}/terrain.sqlite"
"${TILER}" generate-test-dem -o "${DEM}" \
  --west 6.80 --south 45.88 --east 6.90 --north 45.95 \
  --width 512 --height 512
"${TILER}" build -i "${DEM}" -o "${TERRAIN_DB}" --no-config \
  --min-zoom 0 --max-zoom 12 --max-error 2.0

# 2. Photogrammetric mesh (local frame, .glb tiles)
MESH_OBJ="${OUT}/mesh.obj"
cat > "${MESH_OBJ}" <<'EOF'
v 0 0 0
v 10 0 0
v 0 10 0
v 10 10 0
v 0 0 5
v 10 0 5
v 0 10 5
v 10 10 5
vt 0 0
vt 1 0
vt 0 1
vt 1 1
f 1/1 2/2 3/3
f 2/2 4/4 3/3
f 5/1 6/2 7/3
f 6/2 8/4 7/3
EOF
MESH_DIR="${OUT}/mesh"
"${TILER}" build-mesh -i "${MESH_OBJ}" -o "${MESH_DIR}" --max-tris-per-node 4

echo ""
echo "Air-gapped kit ready in ${OUT}"
echo "Serve offline with:"
echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d mesh=${MESH_DIR} --port 8080"
echo "Then open http://localhost:8080 in CesiumJS (no network / no Cesium ion required)."