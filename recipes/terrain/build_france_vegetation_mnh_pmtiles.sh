#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# France-wide Vegetation Canopy Height Model (MNH: height above ground)
# from IGN BD TOPO zone_de_vegetation -> quantized-mesh-1.0 or TerrainRGB
# in sharded PMTiles v3 (< 45 GiB/shard) for o2switch.
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="${TILER:-./target/release/cesium-tiler}"
DL="${DL:-./target/release/cesium-ign-downloader}"
EXPORT="${EXPORT:-./target/release/cesium-export}"

ZONE="${ZONE:-FRA}"
VEG_DIR="${VEG_DIR:-./input/bdtopo_vegetation}"
TERRAIN_FORMAT="${TERRAIN_FORMAT:-terrain-rgb}"
TILE_FORMAT="${TILE_FORMAT:-webp}"
MIN_ZOOM="${MIN_ZOOM:-0}"
MAX_ZOOM="${MAX_ZOOM:-17}"
OVERVIEW_MODE="${OVERVIEW_MODE:-max}"
OUT_SQLITE="${OUT_SQLITE:-./output/france_vegetation_mnh_${TERRAIN_FORMAT}_${TILE_FORMAT}.sqlite}"
SHARDS_DIR="${SHARDS_DIR:-./specifics/server/php/shards}"
OUT_PMTILES="${OUT_PMTILES:-${SHARDS_DIR}/vegetation_mnh.pmtiles}"
MAX_SHARD_SIZE="${MAX_SHARD_SIZE:-45G}"

mkdir -p ./input ./output "${SHARDS_DIR}"

if [[ ! -x "${TILER}" || ! -x "${DL}" || ! -x "${EXPORT}" ]]; then
  cargo build --release --workspace
fi

# 1. Download IGN BD TOPO vegetation polygons if not already present
VEG_INPUT="$(find "${VEG_DIR}" -type f \( -name 'zone_de_vegetation.fgb' -o -name 'zone_de_vegetation.gpkg' -o -name 'zone_de_vegetation.shp' \) 2>/dev/null | head -n1 || true)"
if [[ -z "${VEG_INPUT}" ]]; then
  echo ">>> Downloading IGN BD TOPO vegetation (${ZONE})..."
  ${DL} \
    --category bdtopo \
    --zone "${ZONE}" \
    --theme TOUSTHEMES \
    --format FLATGEOBUF \
    --layers zone_de_vegetation \
    --work-dir "${VEG_DIR}"
  VEG_INPUT="$(find "${VEG_DIR}" -type f \( -name 'zone_de_vegetation.fgb' -o -name 'zone_de_vegetation.gpkg' -o -name 'zone_de_vegetation.shp' \) | head -n1)"
fi

if [[ -z "${VEG_INPUT}" ]]; then
  echo "ERROR: zone_de_vegetation dataset not found under ${VEG_DIR}" >&2
  exit 1
fi

echo ">>> Vegetation input : ${VEG_INPUT}"
echo ">>> Terrain format   : ${TERRAIN_FORMAT} (z=${MIN_ZOOM}..${MAX_ZOOM}, overview=${OVERVIEW_MODE})"

# 2. Build pure MNH pyramid (0.0 m outside vegetation, h_veg inside)
${TILER} build-mnh \
  -i "${VEG_INPUT}" \
  -o "${OUT_SQLITE}" \
  --format sqlite \
  --terrain-format "${TERRAIN_FORMAT}" \
  --tile-format "${TILE_FORMAT}" \
  --min-zoom "${MIN_ZOOM}" \
  --max-zoom "${MAX_ZOOM}" \
  --overview-mode "${OVERVIEW_MODE}"

# 3. Export sharded PMTiles v3 (< 45 GiB/shard)
${EXPORT} \
  --input "${OUT_SQLITE}" \
  --output "${SHARDS_DIR}" \
  --to-pmtiles "${OUT_PMTILES}" \
  --max-shard-size "${MAX_SHARD_SIZE}" \
  --no-db-copy

echo ">>> Done. Shards manifest: ${OUT_PMTILES%.pmtiles}.shards.json"
