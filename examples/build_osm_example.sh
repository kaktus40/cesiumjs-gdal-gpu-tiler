#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# OpenStreetMap (.osm.pbf) End-to-End Example via shared `cesium-osm` crate
# =============================================================================
# Demonstrates all 3 OSM pipelines without `osmium` or PostGIS:
#   1. `build-vector` : .osm.pbf -> styled WebP overlay pyramid (osm_overlay.mbtiles)
#   2. `build3dtiles` : .osm.pbf -> OGC 3D Tiles 1.1 buildings (osm_buildings_3dtiles.sqlite)
#   3. `build-geocoder`: .osm.pbf -> offline POI & address geocoder (osm_addresses.sqlite)
#
# Disk space (France Geofabrik extract):
#   - ./input/france-latest.osm.pbf         : ~4.5 GiB (or regional extract ~100-500 MiB)
#   - ./output/osm_overlay.mbtiles          : ~1-5 GiB
#   - ./output/osm_buildings_3dtiles.sqlite : ~5-15 GiB
#   - ./output/osm_addresses.sqlite         : ~1-3 GiB
# =============================================================================

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
GEOCODER="./script/geocoder/target/release/build-geocoder"
PBF="./input/france-latest.osm.pbf"

mkdir -p ./input ./output

if [[ ! -x "${TILER}" || ! -x "${VIEWER}" ]]; then
  cargo build --release --workspace
fi
if [[ ! -x "${GEOCODER}" ]]; then
  cargo build --release --manifest-path ./script/geocoder/Cargo.toml
fi

# 0. Download a Geofabrik .osm.pbf extract if missing (example: France or PACA region)
if [[ ! -f "${PBF}" ]]; then
  echo "Download a Geofabrik extract first, e.g.:"
  echo "  curl -L -o ${PBF} https://download.geofabrik.de/europe/france-latest.osm.pbf"
  echo "  # Or smaller regional test:"
  echo "  # curl -L -o ${PBF} https://download.geofabrik.de/europe/france/provence-alpes-cote-d-azur-latest.osm.pbf"
  exit 1
fi

# 1. Styled WebP image overlay pyramid directly from .osm.pbf
${TILER} build-vector \
  --style ./examples/osm_style.json \
  -o ./output/osm_overlay.mbtiles \
  --format sqlite \
  --tile-format webp \
  --quality 55 \
  --min-zoom 6 --max-zoom 15

# 2. OGC 3D Tiles 1.1 buildings directly from .osm.pbf (add --dem <terrain.sqlite> if available)
${TILER} build3dtiles \
  -i "${PBF}" \
  -o ./output/osm_buildings_3dtiles.sqlite \
  --format sqlite

# 3. Offline POI + address geocoder directly from .osm.pbf
${GEOCODER} \
  -i "${PBF}" \
  -o ./output/osm_addresses.sqlite

echo "Done! Preview in CesiumJS with:"
echo "  ${VIEWER} ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite --imagery ortho=./output/france_ortho_50cm.mbtiles --imagery osm=./output/osm_overlay.mbtiles --tiles3d osm_buildings=./output/osm_buildings_3dtiles.sqlite --geocoder ./output/osm_addresses.sqlite"
