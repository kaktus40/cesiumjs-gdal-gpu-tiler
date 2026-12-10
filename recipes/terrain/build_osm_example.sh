#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# OpenStreetMap (.osm.pbf) End-to-End Example via shared `cesium-osm` crate
# =============================================================================
# Demonstrates all 4 OSM pipelines without `osmium` or PostGIS:
#   1. `build-vector`    : .osm.pbf -> styled WebP overlay pyramid (osm_overlay.mbtiles)
#   2. `build3dtiles`    : .osm.pbf -> OGC 3D Tiles 1.1 buildings (osm_buildings_3dtiles.sqlite)
#   3. `build-geocoder`  : .osm.pbf -> offline POI & address geocoder (osm_addresses.sqlite)
#   4. `build-mapsforge` : .osm.pbf -> offline MapsForge v3 map for Locus Map (france.map)
#
#   - ./input/corse-latest.osm.pbf          : ~35 MiB (default small footprint)
#   - Override with OSM_REGION=france for national (~4.5 GiB)
#   - ./output/osm_overlay.mbtiles          : ~10-50 MiB (Corse)
#   - ./output/osm_buildings_3dtiles.sqlite : ~15-60 MiB (Corse)
#   - ./output/osm_addresses.sqlite         : ~5-20 MiB  (Corse)
#   - ./output/corse.map                    : ~15-40 MiB (Corse)
# =============================================================================

OSM_REGION="${OSM_REGION:-corse}"
TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
GEOCODER="./script/geocoder/target/release/build-geocoder"
PBF="./input/${OSM_REGION}-latest.osm.pbf"

mkdir -p ./input ./output

if [[ ! -x "${TILER}" || ! -x "${VIEWER}" ]]; then
  cargo build --release --workspace
fi
if [[ ! -x "${GEOCODER}" ]]; then
  cargo build --release --manifest-path ./script/geocoder/Cargo.toml
fi

# 0. Download Geofabrik ${OSM_REGION}-latest.osm.pbf automatically if missing
if [[ ! -f "${PBF}" ]]; then
  echo "[0/4] Downloading ${PBF} from Geofabrik..."
  t0_dl=$(date +%s)
  PBF_URL="https://download.geofabrik.de/europe/france/${OSM_REGION}-latest.osm.pbf"
  if [[ "${OSM_REGION}" == "france" ]]; then
    PBF_URL="https://download.geofabrik.de/europe/france-latest.osm.pbf"
  fi
  if command -v aria2c >/dev/null 2>&1; then
    aria2c -c -x 4 -s 4 -d "./input" -o "$(basename "${PBF}").part" "${PBF_URL}"
  else
    curl -fSL -C - -o "${PBF}.part" "${PBF_URL}"
  fi
  mv "${PBF}.part" "${PBF}"
  t1_dl=$(date +%s)
  echo "  -> Downloaded in $((t1_dl - t0_dl))s ($(du -h "${PBF}" | cut -f1))"
else
  echo "[0/4] Using existing ${PBF} ($(du -h "${PBF}" | cut -f1))"
fi

OUT_VEC="./output/osm_overlay.mbtiles"
OUT_3D="./output/osm_buildings_3dtiles.sqlite"
OUT_GEO="./output/osm_addresses.sqlite"
OUT_MAP="./output/${OSM_REGION}.map"
STYLE_PATH="./recipes/osm_style.json"
if [[ "${OSM_REGION}" != "corse" ]]; then
  STYLE_PATH="./output/.osm_style_${OSM_REGION}.json"
  sed "s|corse-latest.osm.pbf|${OSM_REGION}-latest.osm.pbf|g" ./recipes/osm_style.json > "${STYLE_PATH}"
fi

# 1. Styled WebP image overlay pyramid directly from .osm.pbf
if [[ -f "${OUT_VEC}" ]]; then
  echo "[1/4] Skipping build-vector (${OUT_VEC} already exists)."
  dur_vec="skipped"
else
  echo "[1/4] Running build-vector..."
  t0_vec=$(date +%s)
  rm -f ./output/.osm_overlay.tmp.mbtiles*
  ${TILER} build-vector \
    --style "${STYLE_PATH}" \
    -o ./output/.osm_overlay.tmp.mbtiles \
    --format sqlite \
    --tile-format webp \
    --quality 55 \
    --min-zoom 6 --max-zoom 15
  mv ./output/.osm_overlay.tmp.mbtiles "${OUT_VEC}"
  t1_vec=$(date +%s)
  dur_vec="$((t1_vec - t0_vec))s"
fi

# 2. OGC 3D Tiles 1.1 buildings directly from .osm.pbf (standalone, no DEM)
if [[ -f "${OUT_3D}" ]]; then
  echo "[2/4] Skipping build3dtiles (${OUT_3D} already exists)."
  dur_3d="skipped"
else
  echo "[2/4] Running build3dtiles (no DEM)..."
  t0_3d=$(date +%s)
  rm -f ./output/.osm_buildings_3dtiles.tmp.sqlite*
  ${TILER} build3dtiles \
    -i "${PBF}" \
    -o ./output/.osm_buildings_3dtiles.tmp.sqlite \
    --format sqlite
  mv ./output/.osm_buildings_3dtiles.tmp.sqlite "${OUT_3D}"
  t1_3d=$(date +%s)
  dur_3d="$((t1_3d - t0_3d))s"
fi

# 3. Offline POI + address geocoder directly from .osm.pbf
if [[ -f "${OUT_GEO}" ]]; then
  echo "[3/4] Skipping build-geocoder (${OUT_GEO} already exists)."
  dur_geo="skipped"
else
  echo "[3/4] Running build-geocoder..."
  t0_geo=$(date +%s)
  rm -f ./output/.osm_addresses.tmp.sqlite*
  ${GEOCODER} \
    -i "${PBF}" \
    -o ./output/.osm_addresses.tmp.sqlite
  mv ./output/.osm_addresses.tmp.sqlite "${OUT_GEO}"
  t1_geo=$(date +%s)
  dur_geo="$((t1_geo - t0_geo))s"
fi

# 4. Offline MapsForge v3 (.map) for Locus Map directly from .osm.pbf
if [[ -f "${OUT_MAP}" ]]; then
  echo "[4/4] Skipping build-mapsforge (${OUT_MAP} already exists)."
  dur_mf="skipped"
else
  echo "[4/4] Running build-mapsforge (Locus Map)..."
  t0_mf=$(date +%s)
  rm -f "./output/.${OSM_REGION}.tmp.map"*
  ${TILER} build-mapsforge \
    --input "${PBF}" \
    --output "./output/.${OSM_REGION}.tmp.map" \
    --tag-mapping ./recipes/mapsforge_tag_mapping.xml \
    --comment "${OSM_REGION} OSM (MapsForge v3 / Locus Map)"
  mv "./output/.${OSM_REGION}.tmp.map" "${OUT_MAP}"
  t1_mf=$(date +%s)
  dur_mf="$((t1_mf - t0_mf))s"
fi

echo ""
echo "=== OSM Benchmark Metrics ==="
echo "  Input PBF       : $(du -h "${PBF}" | cut -f1) (${PBF})"
echo "  build-vector    : ${dur_vec} -> $(du -h "${OUT_VEC}" | cut -f1)"
echo "  build3dtiles    : ${dur_3d} -> $(du -h "${OUT_3D}" | cut -f1)"
echo "  build-geocoder  : ${dur_geo} -> $(du -h "${OUT_GEO}" | cut -f1)"
echo "  build-mapsforge : ${dur_mf} -> $(du -h "${OUT_MAP}" | cut -f1)"
echo ""
echo "Done! Preview standalone in CesiumJS (no DEM required) with:"
echo "  ${VIEWER} --imagery osm=./output/osm_overlay.mbtiles --tiles3d osm_buildings=./output/osm_buildings_3dtiles.sqlite --geocoder ./output/osm_addresses.sqlite"
echo "Or copy ${OUT_MAP} to /Android/media/menion.android.locus/MapsVector/ for Locus Map."
