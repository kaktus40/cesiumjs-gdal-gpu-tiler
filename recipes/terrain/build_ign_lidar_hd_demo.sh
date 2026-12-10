#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous IGN Geoplateforme LiDAR HD + ORTHO RGB -> OGC 3D Tiles 1.1
# =============================================================================
# 1. Queries IGN Geoplateforme WFS (`IGNF_LIDAR-HD_METADONNEE:metadata`) for a
#    1 km x 1 km tile around `CENTER_X/CENTER_Y` (`EPSG:2154`), downloads its
#    `.copc.laz` point cloud (~108 MiB in Paris), 0.50 m companion MNT GeoTIFF
#    (~15 MiB), and matching IGN ORTHO HR® GeoTIFF (~11.4 MiB by default).
# 2. Colorizes raw LiDAR returns with true RGB from the orthophoto via PDAL
#    `filters.colorization` (`COLORIZE_ORTHO=1`, default) and optionally crops
#    the local tile (`CLIP_SIZE_M < 1000`).
# 3. Builds a WGS84 quantized-mesh-1.0 terrain (`terrain_mnt.sqlite`), companion
#    WebP orthoimagery (`ortho_ign.mbtiles`), and an OGC 3D Tiles 1.1 point
#    cloud (`EXT_meshopt_compression` + true `COLOR_0` + ASPRS metadata).
# 4. Prints measured input/output sizes and optionally launches `cesium-viewer`
#    (`--serve`) displaying true RGB colors out of the box.
# =============================================================================

usage() {
  cat <<'EOF'
Usage: ./recipes/terrain/build_ign_lidar_hd_demo.sh [--download-only] [--serve] [-h|--help]

Options:
  --download-only  Query WFS and download IGN inputs into ./input/ign_lidar_hd/, then exit
  --serve          Launch cesium-viewer automatically after tiling
  -h, --help       Show this help message and exit

Environment overrides:
  CENTER_X         Lambert-93 (EPSG:2154) X coordinate (default: 647500, Eiffel Tower area)
  CENTER_Y         Lambert-93 (EPSG:2154) Y coordinate (default: 6862500)
  CLIP_SIZE_M      1000 uses the full 1 km x 1 km tile (default: 1000);
                   values < 1000 crop locally via PDAL
  COLORIZE_ORTHO   1 (default): fetch IGN ORTHO HR GeoTIFF, bake true RGB into LiDAR via
                   PDAL `filters.colorization`, and build companion WebP ortho MBTiles;
                   0: skip ortho colorization and serve ASPRS class colors
  ORTHO_LAYER      IGN WMS ortho layer (default: HR.ORTHOIMAGERY.ORTHOPHOTOS)
  ORTHO_PX         Ortho GeoTIFF width/height pixels for 1 km tile (default: 2000 -> 0.50 m/px)
  COMPRESSION      3D Tiles point-cloud compression: none | quantize | meshopt (default: meshopt)
  LEAF_ZOOM        Finest 3D Tiles zoom level (default: 17)
  LOD_LEVELS       Hierarchical LOD depth (default: 4)
  PORT             HTTP port for cesium-viewer when --serve is set (default: 8080)
  SERVE            Set to 1 to launch cesium-viewer automatically
EOF
}

DOWNLOAD_ONLY=0
SERVE="${SERVE:-0}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --download-only)
      DOWNLOAD_ONLY=1
      shift
      ;;
    --serve)
      SERVE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
IN_DIR="./input/ign_lidar_hd"
WORK="./output/ign_lidar_hd_demo"

CENTER_X="${CENTER_X:-647500}"
CENTER_Y="${CENTER_Y:-6862500}"
CLIP_SIZE_M="${CLIP_SIZE_M:-1000}"
COLORIZE_ORTHO="${COLORIZE_ORTHO:-1}"
ORTHO_LAYER="${ORTHO_LAYER:-HR.ORTHOIMAGERY.ORTHOPHOTOS}"
ORTHO_PX="${ORTHO_PX:-2000}"
COMPRESSION="${COMPRESSION:-meshopt}"
LEAF_ZOOM="${LEAF_ZOOM:-17}"
LOD_LEVELS="${LOD_LEVELS:-4}"
PORT="${PORT:-8080}"

command -v python3 >/dev/null || { echo "Error: python3 is required" >&2; exit 1; }
command -v curl >/dev/null || { echo "Error: curl is required" >&2; exit 1; }

if [[ "${DOWNLOAD_ONLY}" != "1" ]]; then
  if [[ ! -x "${TILER}" ]]; then
    echo "[build] Building release binary (cesium-tiler)..."
    cargo build --release -p cesium-tiler
  fi
  if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
    echo "[build] Building release binary (cesium-viewer)..."
    cargo build --release -p cesium-viewer
  fi
fi

mkdir -p "${IN_DIR}" "${WORK}"

META_JSON="${IN_DIR}/wfs_meta_${CENTER_X}_${CENTER_Y}.json"
WFS_INFO="${IN_DIR}/tile_info_${CENTER_X}_${CENTER_Y}.json"

if [[ ! -s "${WFS_INFO}" ]]; then
  echo "[1/5] Querying IGN Geoplateforme WFS (IGNF_LIDAR-HD_METADONNEE:metadata) around (${CENTER_X}, ${CENTER_Y})..."
  read -r BX1 BY1 BX2 BY2 < <(python3 - "${CENTER_X}" "${CENTER_Y}" <<'PY'
import sys
cx, cy = float(sys.argv[1]), float(sys.argv[2])
print(f"{cx - 5:.1f} {cy - 5:.1f} {cx + 5:.1f} {cy + 5:.1f}")
PY
)
  WFS_URL="https://data.geopf.fr/wfs/ows?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=IGNF_LIDAR-HD_METADONNEE:metadata&COUNT=1&BBOX=${BX1},${BY1},${BX2},${BY2},EPSG:2154&OUTPUTFORMAT=application/json"
  rm -f "${META_JSON}.part"
  curl -fSL -o "${META_JSON}.part" "${WFS_URL}"
  mv "${META_JSON}.part" "${META_JSON}"

  python3 - "${META_JSON}" "${WFS_INFO}" <<'PY'
import json, sys

meta_path, out_path = sys.argv[1], sys.argv[2]
with open(meta_path, "r", encoding="utf-8") as f:
    fc = json.load(f)
feats = fc.get("features") or []
if not feats:
    raise SystemExit("No IGN LiDAR HD tile found at that coordinate in IGNF_LIDAR-HD_METADONNEE:metadata")
props = feats[0]["properties"]
nw = props["coordonnees_nw"]
info = {
    "tile_id": nw,
    "url_npl": props["url_npl"],
    "url_mnt": props["url_mnt"],
    "nombre_points": props.get("nombre_points"),
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(info, f, indent=2)
print(f"Matched tile {nw} ({props.get('nombre_points')} pts full tile)")
PY
else
  echo "[1/5] Using cached IGN WFS tile metadata: ${WFS_INFO}"
fi

read -r TILE_ID URL_NPL URL_MNT KM_X KM_Y_MIN KM_X_MAX KM_Y < <(python3 - "${WFS_INFO}" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as f:
    d = json.load(f)
tid = d["tile_id"]
km_x, km_y = [int(v) * 1000 for v in tid.split("-")]
print(tid, d["url_npl"], d["url_mnt"], km_x, km_y - 1000, km_x + 1000, km_y)
PY
)

FULL_LAZ="${IN_DIR}/LHD_${TILE_ID}_full.copc.laz"
if [[ ! -s "${FULL_LAZ}" ]]; then
  echo "[1/5] Downloading 1 km IGN COPC tile -> ${FULL_LAZ}..."
  rm -f "${FULL_LAZ}.part"
  curl -fSL -o "${FULL_LAZ}.part" "${URL_NPL}"
  mv "${FULL_LAZ}.part" "${FULL_LAZ}"
else
  echo "[1/5] Using cached full COPC tile: ${FULL_LAZ}"
fi

MNT_TIF="${IN_DIR}/LHD_${TILE_ID}_mnt_0m50.tif"
if [[ ! -s "${MNT_TIF}" ]]; then
  echo "[1/5] Downloading IGN 0.50 m companion MNT GeoTIFF -> ${MNT_TIF}..."
  rm -f "${MNT_TIF}.part"
  curl -fSL -o "${MNT_TIF}.part" "${URL_MNT}"
  mv "${MNT_TIF}.part" "${MNT_TIF}"
else
  echo "[1/5] Using cached companion MNT GeoTIFF: ${MNT_TIF}"
fi

ORTHO_TIF="${IN_DIR}/LHD_${TILE_ID}_ortho_${ORTHO_PX}px.tif"
if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
  if [[ ! -s "${ORTHO_TIF}" ]]; then
    echo "[1/5] Downloading IGN ORTHO HR GeoTIFF (${ORTHO_PX}x${ORTHO_PX} px) -> ${ORTHO_TIF}..."
    ORTHO_URL="https://data.geopf.fr/wms-r?SERVICE=WMS&VERSION=1.3.0&EXCEPTIONS=text/xml&REQUEST=GetMap&LAYERS=${ORTHO_LAYER}&FORMAT=image/geotiff&STYLES=&CRS=EPSG:2154&BBOX=${KM_X},${KM_Y_MIN},${KM_X_MAX},${KM_Y}&WIDTH=${ORTHO_PX}&HEIGHT=${ORTHO_PX}"
    rm -f "${ORTHO_TIF}.part"
    curl -fSL -o "${ORTHO_TIF}.part" "${ORTHO_URL}"
    mv "${ORTHO_TIF}.part" "${ORTHO_TIF}"
  else
    echo "[1/5] Using cached IGN ORTHO HR GeoTIFF: ${ORTHO_TIF}"
  fi
fi

if [[ "${DOWNLOAD_ONLY}" == "1" ]]; then
  ARGS=("${FULL_LAZ}" "${MNT_TIF}")
  [[ "${COLORIZE_ORTHO}" == "1" ]] && ARGS+=("${ORTHO_TIF}")
  python3 - "${ARGS[@]}" <<'PY'
import os, sys
for p in sys.argv[1:]:
    print(f"Cached input: {p} ({os.path.getsize(p) / (1024 * 1024):.2f} MiB)")
PY
  exit 0
fi

# Step 2: Optional local crop and/or ORTHO HR RGB colorization via PDAL
LAZ_FILE="${FULL_LAZ}"
if [[ "${COLORIZE_ORTHO}" == "1" || "${CLIP_SIZE_M}" -lt 1000 ]]; then
  if ! command -v pdal >/dev/null 2>&1; then
    echo "Error: pdal is required when COLORIZE_ORTHO=1 or CLIP_SIZE_M < 1000 (install pdal, or rerun with COLORIZE_ORTHO=0)" >&2
    exit 1
  fi
  SUFFIX=""
  [[ "${CLIP_SIZE_M}" -lt 1000 ]] && SUFFIX="clip${CLIP_SIZE_M}m"
  if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
    SUFFIX="${SUFFIX:+${SUFFIX}_}rgb"
  fi
  LAZ_FILE="${IN_DIR}/LHD_${TILE_ID}_${SUFFIX}.laz"

  if [[ ! -s "${LAZ_FILE}" ]]; then
    PIPE_JSON="${WORK}/pdal_prepare.json"
    python3 - "${FULL_LAZ}" "${LAZ_FILE}.part" "${PIPE_JSON}" "${COLORIZE_ORTHO}" "${ORTHO_TIF}" "${CLIP_SIZE_M}" "${TILE_ID}" "${CENTER_X}" "${CENTER_Y}" <<'PY'
import json, sys

full_laz, out_part, pipe_path, col_flag, ortho_tif, clip_s, nw, cx_s, cy_s = sys.argv[1:10]
stages = [{"type": "readers.las", "filename": full_laz}]

if int(clip_s) < 1000:
    km_x, km_y = [int(v) * 1000 for v in nw.split("-")]
    cx, cy, half = float(cx_s), float(cy_s), float(clip_s) * 0.5
    xmin = max(float(km_x), cx - half)
    xmax = min(float(km_x + 1000), cx + half)
    ymin = max(float(km_y - 1000), cy - half)
    ymax = min(float(km_y), cy + half)
    if xmin >= xmax or ymin >= ymax:
        raise SystemExit("Invalid clamped crop bounds for tile")
    stages.append({"type": "filters.crop", "bounds": f"([{xmin:.2f},{xmax:.2f}],[{ymin:.2f},{ymax:.2f}])"})

if col_flag == "1":
    # Scale 8-bit GeoTIFF bands (0..255) by 256 -> LAS 16-bit RGB (0..65280)
    stages.append({
        "type": "filters.colorization",
        "raster": ortho_tif,
        "dimensions": "Red:1:256.0, Green:2:256.0, Blue:3:256.0",
    })
    stages.append({
        "type": "writers.las",
        "filename": out_part,
        "minor_version": 4,
        "dataformat_id": 7,
        "compression": "laszip",
        "forward": "scale,offset",
    })
else:
    stages.append({
        "type": "writers.copc",
        "filename": out_part,
        "forward": "all",
    })

with open(pipe_path, "w", encoding="utf-8") as f:
    json.dump(stages, f, indent=2)
PY
    echo "[2/5] Running PDAL pipeline (colorize=${COLORIZE_ORTHO}, clip=${CLIP_SIZE_M}m) -> ${LAZ_FILE}..."
    rm -f "${LAZ_FILE}.part"
    pdal pipeline "${PIPE_JSON}"
    mv "${LAZ_FILE}.part" "${LAZ_FILE}"
  else
    echo "[2/5] Using cached prepared LAZ: ${LAZ_FILE}"
  fi
else
  echo "[2/5] Skipping PDAL crop/colorization (COLORIZE_ORTHO=0, CLIP_SIZE_M=${CLIP_SIZE_M})."
fi

TERRAIN_DB="${WORK}/terrain_mnt.sqlite"
ORTHO_DB="${WORK}/ortho_ign.mbtiles"
if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
  PC_DB="${WORK}/lidar_hd_rgb_${COMPRESSION}.sqlite"
else
  PC_DB="${WORK}/lidar_hd_${COMPRESSION}.sqlite"
fi
STYLE_JSON="${WORK}/lidar_hd_style.json"

echo "[3/5] Building WGS84 terrain pyramid from 0.50 m IGN MNT -> ${TERRAIN_DB}..."
rm -f "${TERRAIN_DB}"
"${TILER}" build \
  -i "${MNT_TIF}" \
  -o "${TERRAIN_DB}" \
  --format sqlite \
  --no-config \
  --max-zoom 16 \
  --vertical-datum wgs84

if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
  echo "[3/5] Building companion WebP orthoimagery MBTiles from IGN ORTHO HR -> ${ORTHO_DB}..."
  rm -f "${ORTHO_DB}"
  "${TILER}" build-imagery \
    -i "${ORTHO_TIF}" \
    -o "${ORTHO_DB}" \
    --tile-format webp \
    --quality 82 \
    --max-zoom 18
fi

echo "[4/5] Tiling IGN LiDAR HD -> ${PC_DB} (--compression ${COMPRESSION})..."
rm -f "${PC_DB}"
"${TILER}" build-pointcloud \
  -i "${LAZ_FILE}" \
  -o "${PC_DB}" \
  --source-srs EPSG:2154 \
  --vertical-datum wgs84 \
  --leaf-zoom "${LEAF_ZOOM}" \
  --lod-levels "${LOD_LEVELS}" \
  --compression "${COMPRESSION}"

cat > "${STYLE_JSON}" << 'EOF'
{
  "pointSize": 2.5,
  "color": {
    "conditions": [
      ["${classification} === 2", "color('#a67c52')"],
      ["${classification} >= 3 && ${classification} <= 5", "color('#22c55e')"],
      ["${classification} === 6", "color('#ef4444')"],
      ["${classification} === 9", "color('#38bdf8')"],
      ["${classification} === 17", "color('#f59e0b')"],
      ["true", "color('#e2e8f0')"]
    ]
  }
}
EOF

echo "[5/5] Inspecting measured input & output sizes..."
python3 - "${FULL_LAZ}" "${MNT_TIF}" "${ORTHO_TIF}" "${LAZ_FILE}" "${TERRAIN_DB}" "${ORTHO_DB}" "${PC_DB}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

full_laz, mnt_p, ortho_p, prep_laz, ter_db, ortho_db, pc_db = sys.argv[1:8]
def mib(path):
    return os.path.getsize(path) / (1024 * 1024)

con_t = sqlite3.connect(ter_db)
t_count = con_t.execute("SELECT COUNT(*) FROM tiles").fetchone()[0]
con_t.close()

con_p = sqlite3.connect(pc_db)
tiles = con_p.execute("SELECT zoom_level, tile_data FROM tiles ORDER BY zoom_level ASC").fetchall()
con_p.close()
zooms = sorted({z for z, _ in tiles})
ext, attrs = [], []
if tiles:
    raw = gzip.decompress(tiles[-1][1]) if tiles[-1][1][:2] == b"\x1f\x8b" else tiles[-1][1]
    jlen = struct.unpack("<I", raw[12:16])[0]
    g = json.loads(raw[20 : 20 + jlen])
    ext = g.get("extensionsUsed", [])
    attrs = sorted(g["meshes"][0]["primitives"][0]["attributes"].keys())

print("--- Measured Input Sizes ---")
print(f"  Raw COPC LAZ   : {full_laz} -> {mib(full_laz):.2f} MiB")
print(f"  IGN MNT 0.50m  : {mnt_p} -> {mib(mnt_p):.2f} MiB")
if os.path.exists(ortho_p):
    print(f"  IGN ORTHO HR   : {ortho_p} -> {mib(ortho_p):.2f} MiB")
if prep_laz != full_laz and os.path.exists(prep_laz):
    print(f"  Prepared LAZ   : {prep_laz} -> {mib(prep_laz):.2f} MiB")
print("--- Measured Output Sizes ---")
print(f"  Terrain DB     : {ter_db} -> {mib(ter_db):.2f} MiB ({t_count} tiles)")
if os.path.exists(ortho_db):
    print(f"  Ortho MBTiles  : {ortho_db} -> {mib(ortho_db):.2f} MiB")
print(f"  PointCloud DB  : {pc_db} -> {mib(pc_db):.2f} MiB ({len(tiles)} tiles, z={zooms})")
print(f"  extensionsUsed : {ext} | attributes: {attrs}")
PY

if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
  VIEWER_ARGS=("${TERRAIN_DB}" "--imagery" "ortho=${ORTHO_DB}" "--tiles3d" "lidar=${PC_DB}")
else
  VIEWER_ARGS=("${TERRAIN_DB}" "--tiles3d" "lidar=${PC_DB}" "--tiles3d-style" "${STYLE_JSON}")
fi

echo ""
if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${VIEWER_ARGS[@]}" --port "${PORT}"
else
  echo "Ready! Preview IGN LiDAR HD in CesiumJS:"
  echo "  ${VIEWER} ${VIEWER_ARGS[*]} --port ${PORT}"
  echo ""
  if [[ "${COLORIZE_ORTHO}" == "1" ]]; then
    echo "Optional: switch view to ASPRS classification colors instead of ORTHO RGB:"
    echo "  ${VIEWER} ${TERRAIN_DB} --imagery ortho=${ORTHO_DB} --tiles3d lidar=${PC_DB} --tiles3d-style ${STYLE_JSON} --port ${PORT}"
    echo ""
  fi
  echo "Or re-run with auto-launch / smaller local crop:"
  echo "  ./recipes/terrain/build_ign_lidar_hd_demo.sh --serve"
  echo "  CLIP_SIZE_M=250 ./recipes/terrain/build_ign_lidar_hd_demo.sh --serve"
fi
