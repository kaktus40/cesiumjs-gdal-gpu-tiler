#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# Autonomous Department-Scale PMTiles v3 Demo (for `cesium-pmtiles` plugin)
# =============================================================================
# Downloads IGN resources for Paris (`D075` by default) and builds 3 sharded
# PMTiles v3 datasets at high precision:
#   1. `./output/pmtiles_demo/terrain_1m_z18.pmtiles`        (single PMTiles <=90M: RGE ALTI 1m, quantized-mesh-1.0)
#   2. `./output/pmtiles_demo/imagery_15cm_z18.shards.json`  (sharded <=90M: BD ORTHO 15cm WebP)
#   3. `./output/pmtiles_demo/buildings_3dtiles.shards.json` (sharded <=90M: OGC 3D Tiles 1.1 .glb, ~272 MiB)
#
# Volume estimates for Paris (`D075`, ~105 km2):
#   - Terrain RGE ALTI 1m + watermask (z=0..18, ~0.79m/post): ~40k tiles  (~305-510 MiB)
#   - Imagery BD ORTHO 15cm           (z=0..18, ~0.39m/px)  : ~15k tiles  (~225 MiB)
#   - Buildings 3D Tiles 1.1                                :             (~272 MiB)
#
# Sharding rule:
#   - Uses at least `MIN_SHARDS=2` (`_p0.pmtiles`, `_p1.pmtiles`, `.shards.json`)
#     to demonstrate sharded PMTiles HTTP Range routing.
#   - If any shard exceeds `MAX_SHARD_SIZE=90M` (safe margin under GitHub's
#     100 MiB file limit), automatically re-exports with `--max-shard-size 90M`.
# =============================================================================

ZONE="${ZONE:-D075}"
MIN_SHARDS="${MIN_SHARDS:-2}"
MAX_SHARD_SIZE="${MAX_SHARD_SIZE:-90M}"
MAX_SHARD_BYTES="${MAX_SHARD_BYTES:-94371840}" # 90 MiB
TERRAIN_MAX_ZOOM="${TERRAIN_MAX_ZOOM:-18}"
IMAGERY_MAX_ZOOM="${IMAGERY_MAX_ZOOM:-18}"
TERRAIN_MAX_ERROR="${TERRAIN_MAX_ERROR:-1.0}"
if [[ -z "${ORTHO_RES:-}" ]]; then
  if [[ "${ZONE}" == "D075" ]]; then
    ORTHO_RES="15cm"
  else
    ORTHO_RES="50cm"
  fi
fi

TILER="./target/release/cesium-tiler"
DL="./target/release/cesium-ign-downloader"
EXPORT="./target/release/cesium-export"

IN_DIR="./input/pmtiles_demo/${ZONE}"
WORK_DIR="./work/pmtiles_demo/${ZONE}"
OUT_DIR="./output/pmtiles_demo"
GEOIDS="./geoids"

mkdir -p "${IN_DIR}" "${WORK_DIR}" "${OUT_DIR}" "${GEOIDS}"

if [[ ! -x "${TILER}" || ! -x "${DL}" || ! -x "${EXPORT}" ]]; then
  echo "[build] Compiling release binaries..."
  cargo build --release -p cesium-tiler -p cesium-ign-downloader -p cesium-export
fi

export_pmtiles_sharded() {
  local src_db="$1"
  local out_pmtiles="$2"
  local min_shards="${3:-$MIN_SHARDS}"
  local stem="${out_pmtiles%.pmtiles}"

  rm -f "${stem}.pmtiles" "${stem}"_p*.pmtiles "${stem}.shards.json" "${stem}_meta.sqlite"
  ${EXPORT} -i "${src_db}" -o "${OUT_DIR}" \
    --to-pmtiles "${out_pmtiles}" \
    --shards "${min_shards}" --no-db-copy

  local oversized=0
  for f in "${out_pmtiles}" "${stem}"_p*.pmtiles; do
    [[ -f "${f}" ]] || continue
    local sz
    sz=$(stat -c%s "${f}" 2>/dev/null || wc -c < "${f}")
    if (( sz > MAX_SHARD_BYTES )); then
      oversized=1
      break
    fi
  done

  if (( oversized == 1 )); then
    echo "  -> Archive/shard(s) > ${MAX_SHARD_SIZE} detected, re-splitting with --max-shard-size ${MAX_SHARD_SIZE}..."
    rm -f "${out_pmtiles}" "${stem}"_p*.pmtiles "${stem}.shards.json" "${stem}_meta.sqlite"
    ${EXPORT} -i "${src_db}" -o "${OUT_DIR}" \
      --to-pmtiles "${out_pmtiles}" \
      --max-shard-size "${MAX_SHARD_SIZE}" --no-db-copy
  fi
}

# 0. IGN Geoid grids (~404 KiB)
if [[ ! -d "${GEOIDS}" ]] || [[ -z "$(ls -A "${GEOIDS}" 2>/dev/null)" ]]; then
  echo "[0/5] Downloading IGN geoid grids..."
  ${DL} --geoids --geoid-dir "${GEOIDS}"
fi

# 1. Download department IGN datasets (RGE ALTI 1m, BD ORTHO 15cm, BD TOPO buildings)
echo "[1/5] Downloading IGN datasets for ${ZONE}..."
${DL} --resource RGEALTI --resolution 1m --format TIFF --format-mnt TIF --zone "${ZONE}" \
  --output-dir "${IN_DIR}/rgealti_1m" --yes

${DL} --resource BDORTHO --resolution "${ORTHO_RES}" --channel RVB --format JP2-E080 --zone "${ZONE}" \
  --output-dir "${IN_DIR}/bdortho" --yes

${DL} --resource BDTOPO --theme TOUSTHEMES --format GPKG --zone "${ZONE}" --layers all \
  --output-dir "${IN_DIR}/bdtopo" --yes

# 2. Build Quantized-Mesh Terrain (RGE ALTI 1m + watermask, z=0..18, WGS84) -> PMTiles v3
HYDRO_SRC="$(find "${IN_DIR}/bdtopo" -type f \( -iname 'surface_hydrographique.parquet' -o -iname 'surface_hydrographique.fgb' -o -iname '*.gpkg' \) | head -n 1)"
if [[ -n "${HYDRO_SRC}" && "${HYDRO_SRC,,}" == *.gpkg ]]; then
  HYDRO_FGB="${WORK_DIR}/surface_hydrographique.fgb"
  if [[ ! -f "${HYDRO_FGB}" ]]; then
    echo "[2/5] Extracting 'surface_hydrographique' layer from GPKG to FlatGeoBuf..."
    ogr2ogr -f FlatGeoBuf "${HYDRO_FGB}.part" "${HYDRO_SRC}" surface_hydrographique
    mv "${HYDRO_FGB}.part" "${HYDRO_FGB}"
  fi
  HYDRO_SRC="${HYDRO_FGB}"
fi

WATERMASK_ARGS=(--watermask-below 0.5)
if [[ -n "${HYDRO_SRC}" ]]; then
  WATERMASK_ARGS+=(--watermask-vector "${HYDRO_SRC}")
fi

TERRAIN_DB="${WORK_DIR}/terrain_1m_z${TERRAIN_MAX_ZOOM}.sqlite"
rm -f "${TERRAIN_DB}"*
echo "[2/5] Building terrain pyramid (z=0..${TERRAIN_MAX_ZOOM}, max-error=${TERRAIN_MAX_ERROR}m, watermask, WGS84)..."
${TILER} build \
  -i "${IN_DIR}/rgealti_1m" \
  -o "${TERRAIN_DB}" \
  --no-config \
  --format sqlite \
  --min-zoom 0 --max-zoom "${TERRAIN_MAX_ZOOM}" \
  --max-error "${TERRAIN_MAX_ERROR}" \
  --vertical-datum wgs84 \
  --geoid-grid "${GEOIDS}" \
  "${WATERMASK_ARGS[@]}"

export_pmtiles_sharded "${TERRAIN_DB}" "${OUT_DIR}/terrain_1m_z${TERRAIN_MAX_ZOOM}.pmtiles" 1

# 3. Build WebP Imagery (BD ORTHO ${ORTHO_RES}, z=0..18) -> PMTiles v3
IMAGERY_DB="${WORK_DIR}/imagery_${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}.mbtiles"
rm -f "${IMAGERY_DB}"*
echo "[3/5] Building WebP imagery pyramid (${ORTHO_RES}, z=0..${IMAGERY_MAX_ZOOM})..."
${TILER} build-imagery \
  -i "${IN_DIR}/bdortho" \
  -o "${IMAGERY_DB}" \
  --no-config \
  --format sqlite \
  --tile-format webp \
  --quality 78 \
  --max-zoom "${IMAGERY_MAX_ZOOM}"

export_pmtiles_sharded "${IMAGERY_DB}" "${OUT_DIR}/imagery_${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}.pmtiles"

# 4. Build OGC 3D Tiles 1.1 Buildings (draped on terrain) -> PMTiles v3
BATI_SRC="$(find "${IN_DIR}/bdtopo" -type f \( -iname 'batiment.parquet' -o -iname 'batiment.fgb' -o -iname '*.gpkg' \) | head -n 1)"
if [[ -z "${BATI_SRC}" ]]; then
  echo "Error: BDTOPO vector file (.gpkg/.parquet/.fgb) not found under ${IN_DIR}/bdtopo" >&2
  exit 1
fi
if [[ "${BATI_SRC,,}" == *.gpkg ]]; then
  BATI_FGB="${WORK_DIR}/batiment.fgb"
  if [[ ! -f "${BATI_FGB}" ]]; then
    echo "[4/5] Extracting 'batiment' layer from GPKG to FlatGeoBuf..."
    ogr2ogr -f FlatGeoBuf "${BATI_FGB}.part" "${BATI_SRC}" batiment
    mv "${BATI_FGB}.part" "${BATI_FGB}"
  fi
  BATI_SRC="${BATI_FGB}"
fi
BATI_DB="${WORK_DIR}/buildings_3dtiles.sqlite"
rm -f "${BATI_DB}"*
echo "[4/5] Building OGC 3D Tiles 1.1 buildings from ${BATI_SRC}..."
${TILER} build3dtiles \
  -i "${BATI_SRC}" \
  -o "${BATI_DB}" \
  --format sqlite \
  --buildings-only \
  --dem "${TERRAIN_DB}"

export_pmtiles_sharded "${BATI_DB}" "${OUT_DIR}/buildings_3dtiles.pmtiles"

# 5. Summary
echo ""
echo "=== PMTiles Demo Ready (${ZONE}, terrain_z=${TERRAIN_MAX_ZOOM}, imagery=${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}, min_shards=${MIN_SHARDS}, max_shard_size=${MAX_SHARD_SIZE}) ==="
ls -lh "${OUT_DIR}"
