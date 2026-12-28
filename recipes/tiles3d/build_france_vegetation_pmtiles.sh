#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# France-wide Vegetation Cover (IGN BD TOPO zone_de_vegetation) -> 3D Tiles
# 1.1 in sharded PMTiles v3 (< 45 GiB/shard) + _meta/ + _meta.sqlite for o2switch.
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="${TILER:-./target/release/cesium-tiler}"
DL="${DL:-./target/release/cesium-ign-downloader}"
EXPORT="${EXPORT:-./target/release/cesium-export}"

ZONE="${ZONE:-FRA}"
VEG_DIR="${VEG_DIR:-./input/bdtopo_vegetation}"
DEM_DIR="${DEM_DIR:-./input/bdalti_25m}"
OUT_SQLITE="${OUT_SQLITE:-./output/france_zone_de_vegetation_3dtiles.sqlite}"
SHARDS_DIR="${SHARDS_DIR:-./specifics/server/php/shards}"
OUT_PMTILES="${OUT_PMTILES:-${SHARDS_DIR}/vegetation.pmtiles}"
MAX_SHARD_SIZE="${MAX_SHARD_SIZE:-45G}"
LEAF_ZOOM="${LEAF_ZOOM:-14}"
LOD_LEVELS="${LOD_LEVELS:-3}"
DRAPE_STEP="${DRAPE_STEP:-30}"

mkdir -p ./input ./output ./geoids "${SHARDS_DIR}"

if [[ ! -x "${TILER}" || ! -x "${DL}" || ! -x "${EXPORT}" ]]; then
  cargo build --release --workspace
fi

# 1. Ensure IGN geoid grids are available for WGS84 ellipsoidal draping
if [[ -z "$(ls -A ./geoids 2>/dev/null || true)" ]]; then
  ${DL} --geoids --geoid-dir ./geoids
fi

# 2. Download IGN BD TOPO zone_de_vegetation (FlatGeoBuf) for France (or ZONE override)
if [[ -z "$(find "${VEG_DIR}" -name '*zone_de_vegetation*' 2>/dev/null | head -n1)" ]]; then
  ${DL} --resource BDTOPO --theme TOUSTHEMES --format FlatGeoBuf \
    --zone "${ZONE}" --layers zone_de_vegetation \
    --output-dir "${VEG_DIR}" --yes
fi

# 3. Ensure a France DEM is available for --dem draping (reuse local RGE ALTI sqlite or fetch BD ALTI 25m)
DEM_SRC="${DEM_SRC:-}"
if [[ -z "${DEM_SRC}" && -f "./output/france_rgealti_1m_z17_wgs84_hydro.sqlite" ]]; then
  DEM_SRC="./output/france_rgealti_1m_z17_wgs84_hydro.sqlite"
elif [[ -z "${DEM_SRC}" ]]; then
  if [[ -z "$(find "${DEM_DIR}" -type f \( -name '*.tif' -o -name '*.asc' \) 2>/dev/null | head -n1)" ]]; then
    ${DL} --resource BDALTI --resolution 25m --format-mnt ASC \
      --zone "${ZONE}" --output-dir "${DEM_DIR}" --yes
  fi
  DEM_VRT="${DEM_DIR}/bdalti_25m.vrt"
  if [[ ! -f "${DEM_VRT}" ]]; then
    mapfile -t DEM_FILES < <(find "${DEM_DIR}" -type f \( -name '*.tif' -o -name '*.asc' \) | sort)
    gdalbuildvrt "${DEM_VRT}" "${DEM_FILES[@]}"
  fi
  DEM_SRC="${DEM_VRT}"
fi

# 4. Build OGC 3D Tiles 1.1 vegetation pyramid draped on France terrain
mapfile -t VEG_INPUTS < <(find "${VEG_DIR}" -type f \( -name '*zone_de_vegetation*.fgb' -o -name '*zone_de_vegetation*.gpkg' \) | sort)
if [[ "${#VEG_INPUTS[@]}" -eq 0 ]]; then
  echo "error: no zone_de_vegetation vector files found under '${VEG_DIR}'" >&2
  exit 1
fi

${TILER} build3dtiles \
  $(printf ' -i %q' "${VEG_INPUTS[@]}") \
  -o "${OUT_SQLITE}" \
  --format sqlite \
  --dem "${DEM_SRC}" \
  --drape-step "${DRAPE_STEP}" \
  --geoid-grid ./geoids \
  --vertical-datum wgs84 \
  --leaf-zoom "${LEAF_ZOOM}" \
  --lod-levels "${LOD_LEVELS}" \
  --compression meshopt

# 5. Export to sharded PMTiles v3 (< 45 GiB/shard) + _meta.sqlite + _meta/ for o2switch
${EXPORT} \
  --input "${OUT_SQLITE}" \
  --output "${SHARDS_DIR}" \
  --to-pmtiles "${OUT_PMTILES}" \
  --max-shard-size "${MAX_SHARD_SIZE}" \
  --unpack-meta-json \
  --no-db-copy

echo "Done! France vegetation PMTiles ready for o2switch under '${SHARDS_DIR}':"
ls -lh "${SHARDS_DIR}"/vegetation*
