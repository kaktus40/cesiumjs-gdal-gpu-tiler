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
# Buildings evaluation modes:
#   - style : leaf_zoom=14, COLOR_0 + _FEATURE_ID_0 (Cesium3DTileStyle / CustomShader) [default, fits GitHub Pages <= 1 GiB]
#   - fine  : leaf_zoom=17, lod_levels=2 (for ModelPrimitiveImagery draping <=16 tex units)
#   - drape : leaf_zoom=16, lod_levels=2 with baked roof JPEG textures (--drape bdortho; ~1.35 GiB, for R2/S3/Nginx)
#   - all   : builds all 3 variants into OUT_DIR for side-by-side comparison
BUILDINGS_MODE="${BUILDINGS_MODE:-style}"
BUILDINGS_FINE_ZOOM="${BUILDINGS_FINE_ZOOM:-17}"
BUILDINGS_FINE_LODS="${BUILDINGS_FINE_LODS:-2}"
BUILDINGS_DRAPE_ZOOM="${BUILDINGS_DRAPE_ZOOM:-16}"
BUILDINGS_DRAPE_LODS="${BUILDINGS_DRAPE_LODS:-2}"
DRAPE_MAX_SIZE="${DRAPE_MAX_SIZE:-2048}"
DRAPE_QUALITY="${DRAPE_QUALITY:-72}"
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

echo "[build] Ensuring release binaries are up to date..."
cargo build --release -p cesium-tiler -p cesium-ign-downloader -p cesium-export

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
  if [[ ! -e "${BATI_FGB}" ]]; then
    echo "[4/5] Extracting 'batiment' layer from GPKG to FlatGeoBuf..."
    rm -rf "${BATI_FGB}.part"
    ogr2ogr -f FlatGeoBuf "${BATI_FGB}.part" "${BATI_SRC}" batiment
    mv "${BATI_FGB}.part" "${BATI_FGB}"
  fi
  BATI_SRC="${BATI_FGB}"
fi
unpack_3dtiles_meta_json() {
  local out_pmtiles="$1"
  local stem="${out_pmtiles%.pmtiles}"
  local meta_db="${stem}_meta.sqlite"
  local shards_json="${stem}.shards.json"
  local meta_dir_name
  meta_dir_name="$(basename "${stem}")_meta"
  local meta_dir
  meta_dir="$(dirname "${stem}")/${meta_dir_name}"

  [[ -f "${meta_db}" ]] || return 0

  python3 - "${meta_db}" "${meta_dir}" "${shards_json}" "${meta_dir_name}" <<'PY'
import gzip
import json
import os
import sqlite3
import sys

def to_plain_json_bytes(val):
    raw = val.encode("utf-8") if isinstance(val, str) else bytes(val)
    if raw[:2] == b"\x1f\x8b":
        raw = gzip.decompress(raw)
    return raw

meta_db, meta_dir, shards_json, meta_dir_name = sys.argv[1:5]
os.makedirs(meta_dir, exist_ok=True)

conn = sqlite3.connect(meta_db)
cur = conn.cursor()

row = cur.execute("SELECT value FROM metadata WHERE name = 'tileset.json'").fetchone()
if row is not None:
    tileset_path = os.path.join(meta_dir, "tileset.json")
    with open(tileset_path, "wb") as f:
        f.write(to_plain_json_bytes(row[0]))

for uri, data in cur.execute("SELECT uri, data FROM subtilesets"):
    rel = uri.lstrip("/")
    dst = os.path.join(meta_dir, rel)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as f:
        f.write(to_plain_json_bytes(data))

conn.close()

if os.path.isfile(shards_json):
    with open(shards_json, "r", encoding="utf-8") as f:
        manifest = json.load(f)
    manifest["meta_dir"] = meta_dir_name
    manifest["tileset_json"] = f"{meta_dir_name}/tileset.json"
    with open(shards_json, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2)
        f.write("\n")
PY
}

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
    --dem "${TERRAIN_DB}" \
    "$@"
  export_pmtiles_sharded "${bati_db}" "${OUT_DIR}/${out_name}"
  unpack_3dtiles_meta_json "${OUT_DIR}/${out_name}"
}

case "${BUILDINGS_MODE}" in
  demo)
    build_and_export_buildings "1/2 style/CustomShader, z=14" "buildings_3dtiles.pmtiles"
    build_and_export_buildings "2/2 baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px)" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  style)
    build_and_export_buildings "style/CustomShader, z=14" "buildings_3dtiles.pmtiles"
    ;;
  fine)
    build_and_export_buildings "fine z=${BUILDINGS_FINE_ZOOM}, lods=${BUILDINGS_FINE_LODS}" \
      "buildings_3dtiles_fine_z${BUILDINGS_FINE_ZOOM}.pmtiles" \
      --leaf-zoom "${BUILDINGS_FINE_ZOOM}" --lod-levels "${BUILDINGS_FINE_LODS}"
    ;;
  drape)
    build_and_export_buildings "baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px)" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  all)
    build_and_export_buildings "1/3 style/CustomShader, z=14" "buildings_3dtiles.pmtiles"
    build_and_export_buildings "2/3 fine z=${BUILDINGS_FINE_ZOOM}, lods=${BUILDINGS_FINE_LODS}" \
      "buildings_3dtiles_fine_z${BUILDINGS_FINE_ZOOM}.pmtiles" \
      --leaf-zoom "${BUILDINGS_FINE_ZOOM}" --lod-levels "${BUILDINGS_FINE_LODS}"
    build_and_export_buildings "3/3 baked roof drape (${ORTHO_RES}, z=${BUILDINGS_DRAPE_ZOOM}, max=${DRAPE_MAX_SIZE}px)" \
      "buildings_3dtiles_drape.pmtiles" \
      --leaf-zoom "${BUILDINGS_DRAPE_ZOOM}" --lod-levels "${BUILDINGS_DRAPE_LODS}" \
      --drape "${IN_DIR}/bdortho" --drape-max-size "${DRAPE_MAX_SIZE}" --drape-quality "${DRAPE_QUALITY}"
    ;;
  *)
    echo "Error: unknown BUILDINGS_MODE='${BUILDINGS_MODE}' (expected: demo|style|fine|drape|all)" >&2
    exit 1
    ;;
esac

# 5. Summary
echo ""
echo "=== PMTiles Demo Ready (${ZONE}, terrain_z=${TERRAIN_MAX_ZOOM}, imagery=${ORTHO_RES}_z${IMAGERY_MAX_ZOOM}, buildings=${BUILDINGS_MODE}, min_shards=${MIN_SHARDS}, max_shard_size=${MAX_SHARD_SIZE}) ==="
ls -lh "${OUT_DIR}"
