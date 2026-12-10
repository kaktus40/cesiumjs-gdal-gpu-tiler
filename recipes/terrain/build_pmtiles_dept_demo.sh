#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous Department-Scale PMTiles v3 Demo (for `cesium-pmtiles` plugin)
# =============================================================================
# Downloads IGN resources for Paris (`D075` by default) and builds 3 sharded
# PMTiles v3 datasets at high precision:
#   1. `./output/pmtiles_demo/terrain_1m_z18.pmtiles`        (single PMTiles <=90M: RGE ALTI 1m, quantized-mesh-1.0)
#   2. `./output/pmtiles_demo/imagery_15cm_z18.shards.json`  (sharded <=90M: BD ORTHO 15cm WebP)
#   3. `./output/pmtiles_demo/buildings_3dtiles.shards.json` (sharded <=90M: OGC 3D Tiles 1.1 .glb, style z18, ~347 MiB in meshopt)
#
# Measured PMTiles sizes for Paris (`D075`, ~105 km2, see
# `docs/BENCHMARKS.md` and `recipes/comparisons/compare_zoom_budget.sh`):
#   - Terrain RGE ALTI 1m + watermask (z=0..18, ~0.85m/post): 48,852 tiles (~32.7 MiB)
#   - Imagery BD ORTHO 15cm           (z=0..18, ~0.39m/px)  : 24,974 tiles (~345.5 MiB)
#   - Buildings 3D Tiles 1.1 style z18 (--compression meshopt): 84,020 tiles (~346.8 MiB)
# Total demo: ~725 MiB, i.e. ~299 MiB of headroom under the 1 GiB GitHub Pages
# quota. Imagery is the dominant cost; set IMAGERY_MAX_ZOOM=17 to bring the
# total down to ~484 MiB when the site also hosts the viewer, guides, or other
# demos (add BUILDINGS_STYLE_ZOOM=17 to reach ~375 MiB). Run
# `./recipes/comparisons/compare_zoom_budget.sh` after this script to reproduce the
# per-resource zoom table.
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
# Buildings evaluation modes:
#   - style : leaf_zoom=18, COLOR_0 + _FEATURE_ID_0 (Cesium3DTileStyle / CustomShader), no baked
#     textures. Small z18 tiles keep Cesium's runtime ortho draping below the GPU texture-unit
#     limit, and the geometry-only archive fits the GitHub 100 MiB file / 1 GiB Pages quotas.
#     This is the default mode because it is the only one small enough to publish on GitHub Pages.
#   - fine  : leaf_zoom=17, lod_levels=2 (for ModelPrimitiveImagery draping <=16 tex units)
#   - drape : leaf_zoom=16, lod_levels=2 with baked roof textures (auto-detect KTX2 if toktx/basisu installed, else JPEG)
#     --drape-format will be 'ktx2' if tools available, 'jpeg' otherwise
#   - all   : builds all 3 variants into OUT_DIR for side-by-side comparison
# The fine/drape/all variants pass --min-root-children 200 so the builder raises
# leaf_zoom automatically when the department extent is too small for stable draping.
#
# Reuse already-built terrain/imagery pyramids (skips their expensive rebuild):
#   REUSE_BUILTINS=1 ./recipes/terrain/build_pmtiles_dept_demo.sh
# The existing SQLite pyramids under work/pmtiles_demo/<ZONE>/ must be complete.
REUSE_BUILTINS="${REUSE_BUILTINS:-0}"
BUILDINGS_MODE="${BUILDINGS_MODE:-style}"
BUILDINGS_COMPRESSION="${BUILDINGS_COMPRESSION:-meshopt}"
# Style-only leaf zoom. z18 keeps each tile small enough for Cesium's runtime ortho draping
# (few ortho tiles intersected per 3D tile) while staying comfortably under GitHub quotas:
# the whole Paris demo (terrain 18 + imagery 18 + buildings 18) measures ~725 MiB.
BUILDINGS_STYLE_ZOOM="${BUILDINGS_STYLE_ZOOM:-18}"
BUILDINGS_FINE_ZOOM="${BUILDINGS_FINE_ZOOM:-17}"
BUILDINGS_FINE_LODS="${BUILDINGS_FINE_LODS:-2}"
BUILDINGS_DRAPE_ZOOM="${BUILDINGS_DRAPE_ZOOM:-16}"
BUILDINGS_DRAPE_LODS="${BUILDINGS_DRAPE_LODS:-2}"
# Root tileset children required for stable orthophoto draping: the builder evaluates
# the department extent and raises leaf_zoom (never lowers it) until this target is met.
BUILDINGS_MIN_ROOT_CHILDREN="${BUILDINGS_MIN_ROOT_CHILDREN:-200}"
# Roof texture cap. Measured on D075 at leaf_zoom 17 (472 root children, 27,883 tiles):
#   2048 px -> 1.89 GB SQLite | 1024 px -> 1.27 GB | 512 px -> 0.80 GB
# 15 cm BD ORTHO natively resolves ~667 px on a z17 tile, so 512 keeps a good
# quality/size balance; raise to 1024 for sharper roofs and larger archives.
DRAPE_MAX_SIZE="${DRAPE_MAX_SIZE:-512}"
DRAPE_QUALITY="${DRAPE_QUALITY:-72}"

# Auto-detect KTX2 draping support (EXT_texture_basisu)
# KTX2 keeps textures compressed in GPU VRAM (4-8× smaller than JPEG/WebP)
# Optional dependency: toktx or basisu from KhronosGroup/KTX-Software
if command -v toktx >/dev/null 2>&1 || command -v basisu >/dev/null 2>&1; then
  DRAPE_FORMAT="ktx2"
  DRAPE_AVAILABLE="oui"
else
  DRAPE_FORMAT="jpeg"
  DRAPE_AVAILABLE="non"
fi

if [[ -z "${ORTHO_RES:-}" ]]; then
  if [[ "${ZONE}" == "D075" ]]; then
    ORTHO_RES="15cm"
  else
    ORTHO_RES="50cm"
  fi
fi

# WARNING: For stable orthophoto draping on 3D tiles, the root tileset must have
# sufficiently many children (≥200) to keep individual tiles small. With too few
# root children (e.g. 6), each tile covers a large ground area and intersects
# many ortho tiles simultaneously, exceeding GPU texture unit limits and causing
# "Draped imagery requires N texture units, truncating" / partial/inconsistent draping.
# The draped/fine variants below therefore pass --min-root-children
# (BUILDINGS_MIN_ROOT_CHILDREN, default 200): the builder reads the input vector
# extent and automatically raises leaf_zoom until the root tileset reaches the
# target (capped at zoom 18), instead of relying on a hand-tuned zoom.

TILER="./target/release/cesium-tiler"
DL="./target/release/cesium-ign-downloader"
EXPORT="./target/release/cesium-export"

IN_DIR="./input/pmtiles_demo/${ZONE}"
WORK_DIR="./work/pmtiles_demo/${ZONE}"
OUT_DIR="./output/pmtiles_demo"
GEOIDS="./geoids"

mkdir -p "${IN_DIR}" "${WORK_DIR}" "${OUT_DIR}" "${GEOIDS}"

echo "[build] Ensuring release binaries are up to date..."
cargo build --release -p cesium-tiler -p cesium-ign-downloader -p cesium-export

if [[ "${BUILDINGS_MODE}" == "style" ]]; then
  echo "[notice] BUILDINGS_MODE=style builds geometry-only tiles at leaf_zoom=${BUILDINGS_STYLE_ZOOM}:"
  echo "         small tiles stay below Cesium's GPU texture-unit limit during runtime ortho draping,"
  echo "         and no baked textures keep the archive publishable within GitHub Pages quotas."
  echo "         No --min-root-children is needed (nothing is baked); use BUILDINGS_MODE=drape for baked roofs."
fi

export_pmtiles_sharded() {
  local src_db="$1"
  local out_pmtiles="$2"
  local min_shards="${3:-$MIN_SHARDS}"
  local stem="${out_pmtiles%.pmtiles}"

  rm -rf "${stem}.pmtiles" "${stem}"_p*.pmtiles "${stem}.shards.json" "${stem}_meta.sqlite" "${stem}_meta"
  ${EXPORT} -i "${src_db}" -o "${OUT_DIR}" \
    --to-pmtiles "${out_pmtiles}" \
    --shards "${min_shards}" --unpack-meta-json --no-db-copy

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
    rm -rf "${out_pmtiles}" "${stem}"_p*.pmtiles "${stem}.shards.json" "${stem}_meta.sqlite" "${stem}_meta"
    ${EXPORT} -i "${src_db}" -o "${OUT_DIR}" \
      --to-pmtiles "${out_pmtiles}" \
      --max-shard-size "${MAX_SHARD_SIZE}" --unpack-meta-json --no-db-copy
  fi
}

# 0. IGN Geoid grids (~404 KiB)
if [[ ! -d "${GEOIDS}" ]] || [[ -z "$(ls -A "${GEOIDS}" 2>/dev/null)" ]]; then
  echo "[0/5] Downloading IGN geoid grids..."
  ${DL} --geoids --geoid-dir "${GEOIDS}"
fi

# 1. Download department IGN datasets if not already present (RGE ALTI 1m, BD ORTHO 15cm, BD TOPO)
echo "[1/5] Checking IGN datasets for ${ZONE}..."
if find "${IN_DIR}/rgealti_1m" -type f \( -iname '*.tif' -o -iname '*.tiff' -o -iname '*.asc' \) 2>/dev/null | grep -q .; then
  echo "  -> RGE ALTI 1m already present in ${IN_DIR}/rgealti_1m, skipping download."
else
  ${DL} --resource RGEALTI --resolution 1m --format TIFF --format-mnt TIF --zone "${ZONE}" \
    --output-dir "${IN_DIR}/rgealti_1m" --yes
fi

if find "${IN_DIR}/bdortho" -type f \( -iname '*.jp2' -o -iname '*.tif' -o -iname '*.tiff' \) 2>/dev/null | grep -q .; then
  echo "  -> BD ORTHO (${ORTHO_RES}) already present in ${IN_DIR}/bdortho, skipping download."
else
  ${DL} --resource BDORTHO --resolution "${ORTHO_RES}" --channel RVB --format JP2-E080 --zone "${ZONE}" \
    --output-dir "${IN_DIR}/bdortho" --yes
fi

if find "${IN_DIR}/bdtopo" -type f \( -iname '*.gpkg' -o -iname '*.parquet' -o -iname '*.fgb' \) 2>/dev/null | grep -q .; then
  echo "  -> BD TOPO already present in ${IN_DIR}/bdtopo, skipping download."
else
  ${DL} --resource BDTOPO --theme TOUSTHEMES --format GPKG --zone "${ZONE}" --layers all \
    --output-dir "${IN_DIR}/bdtopo" --yes
fi

# 2. Build Quantized-Mesh Terrain (RGE ALTI 1m + watermask, z=0..18, WGS84) -> PMTiles v3
HYDRO_SRC="$(find "${IN_DIR}/bdtopo" -type f \( -iname 'surface_hydrographique.parquet' -o -iname 'surface_hydrographique.fgb' -o -iname '*.gpkg' \) | head -n 1)"
if [[ -n "${HYDRO_SRC}" && "${HYDRO_SRC,,}" == *.gpkg ]]; then
  HYDRO_FGB="${WORK_DIR}/surface_hydrographique.fgb"
  if [[ ! -e "${HYDRO_FGB}" ]]; then
    echo "[2/5] Extracting 'surface_hydrographique' layer from GPKG to FlatGeoBuf..."
    rm -rf "${HYDRO_FGB}.part"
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
TERRAIN_REUSED=0
if [[ "${REUSE_BUILTINS}" == "1" && -s "${TERRAIN_DB}" ]]; then
  TERRAIN_REUSED=1
  echo "[2/5] Reusing existing terrain pyramid (${TERRAIN_DB}), skipping rebuild."
else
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
fi

TERRAIN_PMTILES="${OUT_DIR}/terrain_1m_z${TERRAIN_MAX_ZOOM}.pmtiles"
if [[ "${TERRAIN_REUSED}" == "0" || ! -f "${TERRAIN_PMTILES%.pmtiles}.shards.json" ]]; then
  export_pmtiles_sharded "${TERRAIN_DB}" "${TERRAIN_PMTILES}" 1
else
  echo "  -> terrain PMTiles already exported, skipping re-export."
fi

# 3. Build WebP Imagery (BD ORTHO ${ORTHO_RES}, z=0..18) -> PMTiles v3
IMAGERY_DB="${WORK_DIR}/imagery_${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}.mbtiles"
IMAGERY_REUSED=0
if [[ "${REUSE_BUILTINS}" == "1" && -s "${IMAGERY_DB}" ]]; then
  IMAGERY_REUSED=1
  echo "[3/5] Reusing existing imagery pyramid (${IMAGERY_DB}), skipping rebuild."
else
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
fi

IMAGERY_PMTILES="${OUT_DIR}/imagery_${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}.pmtiles"
if [[ "${IMAGERY_REUSED}" == "0" || ! -f "${IMAGERY_PMTILES%.pmtiles}.shards.json" ]]; then
  export_pmtiles_sharded "${IMAGERY_DB}" "${IMAGERY_PMTILES}"
else
  echo "  -> imagery PMTiles already exported, skipping re-export."
fi

# 4. Build OGC 3D Tiles 1.1 Buildings (draped on terrain) -> PMTiles v3
BATI_SRC="$(find "${IN_DIR}/bdtopo" -type f \( -iname 'batiment.parquet' -o -iname 'batiment.fgb' -o -iname '*.gpkg' \) | head -n 1)"
if [[ -z "${BATI_SRC}" ]]; then
  echo "Error: BDTOPO vector file (.gpkg/.parquet/.fgb) not found under ${IN_DIR}/bdtopo" >&2
  exit 1
fi
if [[ "${BATI_SRC,,}" == *.gpkg ]]; then
  BATI_FGB="${WORK_DIR}/batiment.fgb"
  if [[ ! -e "${BATI_FGB}" ]]; then
    echo "[4/5] Extracting 'batiment' layer from GPKG to FlatGeoBuf..."
    rm -rf "${BATI_FGB}.part"
    ogr2ogr -f FlatGeoBuf "${BATI_FGB}.part" "${BATI_SRC}" batiment
    mv "${BATI_FGB}.part" "${BATI_FGB}"
  fi
  BATI_SRC="${BATI_FGB}"
fi

build_and_export_buildings() {
  local label="$1"
  local out_name="$2"
  shift 2
  local bati_db="${WORK_DIR}/${out_name%.pmtiles}.sqlite"
  rm -f "${bati_db}"*
  echo "[4/5] Building OGC 3D Tiles 1.1 buildings (${label}) from ${BATI_SRC}..."
  ${TILER} build3dtiles \
    -i "${BATI_SRC}" \
    -o "${bati_db}" \
    --format sqlite \
    --buildings-only \
    --compression "${BUILDINGS_COMPRESSION}" \
    --dem "${TERRAIN_DB}" \
    "$@"
  export_pmtiles_sharded "${bati_db}" "${OUT_DIR}/${out_name}"
}

case "${BUILDINGS_MODE}" in
  demo)
    build_and_export_buildings "1/2 style/CustomShader, z=${BUILDINGS_STYLE_ZOOM}" "buildings_3dtiles.pmtiles" \
      --leaf-zoom "${BUILDINGS_STYLE_ZOOM}"
    build_and_export_buildings "2/2 baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px, format=${DRAPE_FORMAT}, min_root_children=${BUILDINGS_MIN_ROOT_CHILDREN})" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --min-root-children "${BUILDINGS_MIN_ROOT_CHILDREN}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-format "${DRAPE_FORMAT}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  style)
    build_and_export_buildings "style/CustomShader, z=${BUILDINGS_STYLE_ZOOM}" "buildings_3dtiles.pmtiles" \
      --leaf-zoom "${BUILDINGS_STYLE_ZOOM}"
    ;;
  fine)
    build_and_export_buildings "fine z=${BUILDINGS_FINE_ZOOM}, lods=${BUILDINGS_FINE_LODS}, min_root_children=${BUILDINGS_MIN_ROOT_CHILDREN}" \
      "buildings_3dtiles_fine_z${BUILDINGS_FINE_ZOOM}.pmtiles" \
      --leaf-zoom "${BUILDINGS_FINE_ZOOM}" --lod-levels "${BUILDINGS_FINE_LODS}" \
      --min-root-children "${BUILDINGS_MIN_ROOT_CHILDREN}"
    ;;
  drape)
    build_and_export_buildings "baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px, min_root_children=${BUILDINGS_MIN_ROOT_CHILDREN})" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --min-root-children "${BUILDINGS_MIN_ROOT_CHILDREN}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-format "${DRAPE_FORMAT}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  all)
    build_and_export_buildings "1/3 style/CustomShader, z=${BUILDINGS_STYLE_ZOOM}" "buildings_3dtiles.pmtiles" \
      --leaf-zoom "${BUILDINGS_STYLE_ZOOM}"
    build_and_export_buildings "2/3 fine z=${BUILDINGS_FINE_ZOOM}, lods=${BUILDINGS_FINE_LODS}, min_root_children=${BUILDINGS_MIN_ROOT_CHILDREN}" \
      "buildings_3dtiles_fine_z${BUILDINGS_FINE_ZOOM}.pmtiles" \
      --leaf-zoom "${BUILDINGS_FINE_ZOOM}" --lod-levels "${BUILDINGS_FINE_LODS}" \
      --min-root-children "${BUILDINGS_MIN_ROOT_CHILDREN}"
    build_and_export_buildings "3/3 baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px, min_root_children=${BUILDINGS_MIN_ROOT_CHILDREN})" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --min-root-children "${BUILDINGS_MIN_ROOT_CHILDREN}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-format "${DRAPE_FORMAT}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  *)
    echo "Error: unknown BUILDINGS_MODE='${BUILDINGS_MODE}' (expected: demo|style|fine|drape|all)" >&2
    exit 1
    ;;
esac

# 5. Summary
echo ""
echo "=== PMTiles Demo Ready (${ZONE}, terrain_z=${TERRAIN_MAX_ZOOM}, imagery=${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}, buildings=${BUILDINGS_MODE}, compression=${BUILDINGS_COMPRESSION}, min_shards=${MIN_SHARDS}, max_shard_size=${MAX_SHARD_SIZE}) ==="
ls -lh "${OUT_DIR}"