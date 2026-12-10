#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zoom Budget Sweep: What Fits Under 1 GiB (GitHub Pages Quota)?
# =============================================================================
# A GitHub Pages site is capped at 1 GiB. This recipe measures, for one
# department, how large the three demo resources are when capped at each zoom:
#
#   - Terrain  (RGE ALTI 1 m, quantized-mesh) : export `--max-zoom 15..18`
#   - Imagery  (BD ORTHO 15 cm, WebP q=78)    : export `--max-zoom 15..18`
#   - Buildings(OGC 3D Tiles 1.1, meshopt)    : rebuild `--leaf-zoom 14..18`
#
# Terrain and imagery sizes are measured by re-exporting the SAME full-detail
# pyramid with different `--max-zoom` caps, so only the zoom cutoff changes:
# every row is an apples-to-apples PMTiles v3 archive produced by
# `cesium-export`. Buildings have no meaningful partial export (tileset.json
# references every child), so they are rebuilt per leaf zoom instead.
#
# Each measurement uses a single PMTiles file (`--shards 1`) to make sizes
# comparable. Production exports split at `--max-shard-size 90M`; sharding
# only changes the file split, not the total payload (a few KiB of trailer).
#
# Prerequisites (one-time, all provided by the demo recipe):
#   ./recipes/terrain/build_pmtiles_dept_demo.sh
# This leaves the full-resolution pyramids under work/pmtiles_demo/<ZONE>/.
#
# Usage:
#   ./recipes/comparisons/compare_zoom_budget.sh
#   BUDGET_BYTES=$((1024*1024*1024)) ZONE=D075 ./recipes/comparisons/compare_zoom_budget.sh
#
# The script prints a Markdown table plus a decision block listing the total
# for the maximum-quality combination, a leaner combination, and how much
# headroom remains under the configured budget.
# =============================================================================

ZONE="${ZONE:-D075}"
BUDGET_BYTES="${BUDGET_BYTES:-1073741824}" # 1 GiB (GitHub Pages limit)
TERRAIN_ZOOMS="${TERRAIN_ZOOMS:-15 16 17 18}"
IMAGERY_ZOOMS="${IMAGERY_ZOOMS:-15 16 17 18}"
BUILDINGS_ZOOMS="${BUILDINGS_ZOOMS:-14 15 16 17 18}"
BUILDINGS_COMPRESSION="${BUILDINGS_COMPRESSION:-meshopt}"

TILER="./target/release/cesium-tiler"
EXPORT="./target/release/cesium-export"

WORK_DIR="./work/pmtiles_demo/${ZONE}"
OUT_DIR="./work/zoom_budget/${ZONE}"
# Pick the finest pyramid available for the zone (the demo names the ortho
# resolution in the file, e.g. `imagery_15cm_z18.mbtiles` or `imagery_50cm_z18.mbtiles`).
TERRAIN_DB="$(find "${WORK_DIR}" -maxdepth 1 -name 'terrain_1m_z*.sqlite' | sort -V | tail -n 1)"
IMAGERY_DB="$(find "${WORK_DIR}" -maxdepth 1 -name 'imagery_*_z*.mbtiles' | sort -V | tail -n 1)"
# The demo recipe extracts BD TOPO into a FlatGeoBuf file OR a directory of shards.
BATI_SRC="$(find "${WORK_DIR}" -maxdepth 1 -name 'batiment.fgb' | head -n 1)"

die() {
  echo "Error: $*" >&2
  exit 1
}

[[ -s "${TERRAIN_DB}" ]] || die "missing ${TERRAIN_DB}; run ./recipes/terrain/build_pmtiles_dept_demo.sh first"
[[ -s "${IMAGERY_DB}" ]] || die "missing ${IMAGERY_DB}; run ./recipes/terrain/build_pmtiles_dept_demo.sh first"
[[ -n "${BATI_SRC}" && -s "${BATI_SRC}" ]] || die "missing batiment.fgb under ${WORK_DIR}; run ./recipes/terrain/build_pmtiles_dept_demo.sh first"

mkdir -p "${OUT_DIR}"
rm -rf "${OUT_DIR}"/*

# Sum the bytes of every file in one measurement directory (PMTiles + manifest).
dir_bytes() {
  find "$1" -type f -printf '%s\n' | awk '{s += $1} END {print s + 0}'
}

# Convert bytes to a fixed-point MiB string for stable Markdown alignment.
mib() {
  awk -v b="$1" 'BEGIN { printf "%.1f", b / 1048576 }'
}

# Number of tiles the exporter wrote (parsed from its stdout summary line).
tiles_written() {
  grep -oE '[0-9]+ tiles written' "$1" | awk '{print $1}' | tail -n 1
}

export_capped() {
  local db="$1" dir="$2" zoom="$3"
  rm -rf "${dir}"
  mkdir -p "${dir}"
  "${EXPORT}" -i "${db}" -o "${dir}" \
    --to-pmtiles "${dir}/layer.pmtiles" \
    --max-zoom "${zoom}" --shards 1 --no-db-copy \
    >"${dir}/export.log" 2>&1
}

# --- Terrain and imagery: re-export the same pyramid with a zoom cap ---------
declare -A TERRAIN_BYTES TERRAIN_TILES IMAGERY_BYTES IMAGERY_TILES

echo "[1/3] Exporting terrain (z<=15..18) from ${TERRAIN_DB}..."
for z in ${TERRAIN_ZOOMS}; do
  dir="${OUT_DIR}/terrain_z${z}"
  export_capped "${TERRAIN_DB}" "${dir}" "${z}"
  TERRAIN_BYTES[${z}]=$(dir_bytes "${dir}")
  TERRAIN_TILES[${z}]=$(tiles_written "${dir}/export.log")
done

echo "[2/3] Exporting imagery (z<=15..18) from ${IMAGERY_DB}..."
for z in ${IMAGERY_ZOOMS}; do
  dir="${OUT_DIR}/imagery_z${z}"
  export_capped "${IMAGERY_DB}" "${dir}" "${z}"
  IMAGERY_BYTES[${z}]=$(dir_bytes "${dir}")
  IMAGERY_TILES[${z}]=$(tiles_written "${dir}/export.log")
done

# --- Buildings: a partial export would break tileset.json, so rebuild -------
declare -A BUILDINGS_BYTES BUILDINGS_TILES BUILDINGS_SECS

echo "[3/3] Building 3D Tiles at leaf_zoom 14..18 (${BUILDINGS_COMPRESSION})..."
for z in ${BUILDINGS_ZOOMS}; do
  db="${OUT_DIR}/buildings_z${z}.sqlite"
  dir="${OUT_DIR}/buildings_z${z}"
  rm -f "${db}"*
  rm -rf "${dir}"
  start=$(date +%s.%N)
  "${TILER}" build3dtiles \
    -i "${BATI_SRC}" \
    -o "${db}" \
    --format sqlite \
    --buildings-only \
    --compression "${BUILDINGS_COMPRESSION}" \
    --dem "${TERRAIN_DB}" \
    --leaf-zoom "${z}" \
    >"${OUT_DIR}/buildings_z${z}.build.log" 2>&1
  mkdir -p "${dir}"
  "${EXPORT}" -i "${db}" -o "${dir}" \
    --to-pmtiles "${dir}/layer.pmtiles" \
    --shards 1 --no-db-copy --unpack-meta-json \
    >"${dir}/export.log" 2>&1
  BUILDINGS_BYTES[${z}]=$(dir_bytes "${dir}")
  BUILDINGS_TILES[${z}]=$(tiles_written "${dir}/export.log")
  BUILDINGS_SECS[${z}]=$(awk -v a="${start}" -v b="$(date +%s.%N)" 'BEGIN { printf "%.1f", b - a }')
done

# --- Report -----------------------------------------------------------------
echo ""
echo "## Zoom budget for ${ZONE} (PMTiles v3, single-shard measurement)"
echo ""
echo "| Resource | Max zoom | Tiles | PMTiles size | Build + export |"
echo "|---|---:|---:|---:|---:|"
for z in ${TERRAIN_ZOOMS}; do
  printf "| Terrain (1 m, quantized-mesh) | %s | %s | %s MiB | export only |\n" \
    "${z}" "${TERRAIN_TILES[${z}]}" "$(mib "${TERRAIN_BYTES[${z}]}")"
done
for z in ${IMAGERY_ZOOMS}; do
  printf "| Imagery (15 cm, WebP q=78) | %s | %s | %s MiB | export only |\n" \
    "${z}" "${IMAGERY_TILES[${z}]}" "$(mib "${IMAGERY_BYTES[${z}]}")"
done
for z in ${BUILDINGS_ZOOMS}; do
  printf "| Buildings (3D Tiles, %s) | %s | %s | %s MiB | %ss |\n" \
    "${BUILDINGS_COMPRESSION}" "${z}" "${BUILDINGS_TILES[${z}]}" \
    "$(mib "${BUILDINGS_BYTES[${z}]}")" "${BUILDINGS_SECS[${z}]}"
done

# Highest zoom present in each list (lists are ascending by construction).
max_of() { echo "$@" | awk '{print $NF}'; }
TERRAIN_MAX=$(max_of ${TERRAIN_ZOOMS})
IMAGERY_MAX=$(max_of ${IMAGERY_ZOOMS})
BUILDINGS_MAX=$(max_of ${BUILDINGS_ZOOMS})

FULL_BYTES=$((TERRAIN_BYTES[${TERRAIN_MAX}] + IMAGERY_BYTES[${IMAGERY_MAX}] + BUILDINGS_BYTES[${BUILDINGS_MAX}]))

# Leaner candidate: imagery one level down if that level was measured, else max.
IMAGERY_LEAN="${IMAGERY_MAX}"
for z in ${IMAGERY_ZOOMS}; do
  if (( z == IMAGERY_MAX - 1 )); then IMAGERY_LEAN="${z}"; fi
done
LEAN_BYTES=$((TERRAIN_BYTES[${TERRAIN_MAX}] + IMAGERY_BYTES[${IMAGERY_LEAN}] + BUILDINGS_BYTES[${BUILDINGS_MAX}]))

echo ""
echo "Budget: **$(mib "${BUDGET_BYTES}") MiB** (GitHub Pages quota)."
echo ""
echo "| Combination | Terrain | Imagery | Buildings | Total | Headroom | Verdict |"
echo "|---|---:|---:|---:|---:|---:|---|"
verdict_full="fits"
(( FULL_BYTES > BUDGET_BYTES )) && verdict_full="**exceeds**"
printf "| Maximum detail | z%s | z%s | z%s | %s MiB | %s MiB | %s |\n" \
  "${TERRAIN_MAX}" "${IMAGERY_MAX}" "${BUILDINGS_MAX}" \
  "$(mib "${FULL_BYTES}")" "$(mib $((BUDGET_BYTES - FULL_BYTES)))" "${verdict_full}"
verdict_lean="fits"
(( LEAN_BYTES > BUDGET_BYTES )) && verdict_lean="**exceeds**"
printf "| Imagery one level down | z%s | z%s | z%s | %s MiB | %s MiB | %s |\n" \
  "${TERRAIN_MAX}" "${IMAGERY_LEAN}" "${BUILDINGS_MAX}" \
  "$(mib "${LEAN_BYTES}")" "$(mib $((BUDGET_BYTES - LEAN_BYTES)))" "${verdict_lean}"
echo ""
echo "Measured archives: ${OUT_DIR}/<resource>_z<zoom>/"
echo "Add the viewer, docs, and any other deployed assets before publishing;"
echo "this table covers the three 3D resources only."
