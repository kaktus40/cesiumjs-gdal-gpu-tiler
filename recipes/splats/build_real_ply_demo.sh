#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous Real-World 3D Gaussian Splatting (.ply) -> OGC 3D Tiles 1.1 & Viewer
# =============================================================================
# Downloads a real public 3DGS capture (a small Met Museum splat ~2.2 MiB by
# default from Hugging Face `cfahlgren1/met-splats-ply`, splats32k/200.ply),
# tiles it into a `KHR_gaussian_splatting` SQLite pyramid, inspects the
# generated glTF/tileset, and optionally launches `cesium-viewer`
# (`--serve` or `SERVE=1`).
#
# This recipe validates Phase-2 support for the .ply input format and the
# georeferencing / LOD / SH-degree options added in that phase.
# =============================================================================

usage() {
  cat <<'EOF'
Usage: ./recipes/splats/build_real_ply_demo.sh [--serve] [-h|--help]

Options:
  --serve          Launch cesium-viewer automatically after tiling
  -h, --help       Show this help message and exit

Environment overrides:
  PLY_URL          Full URL to a .ply file (overrides the default Met splat)
  PLY_FILE         Local .ply file path (skips download)
  ORIGIN           WGS84 lon,lat,alt placement (default: 2.3522,48.8566,45.0)
  UP_AXIS          Input up-axis convention: y | z | neg-y (default: y)
  VERTICAL_DATUM   preserve | wgs84 (default: preserve)
  LEAF_ZOOM        Finest 3D Tiles zoom level (default: 16)
  LOD_LEVELS       Hierarchical LOD depth (default: 3)
  MAX_SPLATS       Max Gaussians per tile (default: 500)
  SH_DEGREE        Output spherical harmonics degree 0..=3 (default: 0)
  REFINE           replace | add (default: replace)
  PORT             HTTP port for cesium-viewer when --serve is set (default: 8080)
  SERVE            Set to 1 to launch cesium-viewer automatically
EOF
}

SERVE="${SERVE:-0}"
while [[ $# -gt 0 ]]; do
  case "$1" in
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
PLY_DIR="./input/splats"
WORK="./output/real_ply_demo"

DEFAULT_URL="https://huggingface.co/datasets/cfahlgren1/met-splats-ply/resolve/main/splats32k/200.ply"
PLY_URL="${PLY_URL:-${DEFAULT_URL}}"
PLY_FILE="${PLY_FILE:-}"

ORIGIN="${ORIGIN:-2.3522,48.8566,45.0}"
UP_AXIS="${UP_AXIS:-y}"
VERTICAL_DATUM="${VERTICAL_DATUM:-preserve}"
LEAF_ZOOM="${LEAF_ZOOM:-16}"
LOD_LEVELS="${LOD_LEVELS:-3}"
MAX_SPLATS="${MAX_SPLATS:-500}"
SH_DEGREE="${SH_DEGREE:-0}"
REFINE="${REFINE:-replace}"
PORT="${PORT:-8080}"

command -v python3 >/dev/null || { echo "Error: python3 is required" >&2; exit 1; }

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
  echo "[build] Building release binary (cesium-viewer)..."
  cargo build --release -p cesium-viewer
fi

mkdir -p "${PLY_DIR}" "${WORK}"

if [[ -n "${PLY_FILE}" ]]; then
  if [[ ! -s "${PLY_FILE}" ]]; then
    echo "Error: PLY_FILE '${PLY_FILE}' does not exist or is empty" >&2
    exit 1
  fi
  SRC_FILE="${PLY_FILE}"
  echo "[1/3] Using local ply file: ${SRC_FILE}"
else
  BASENAME="$(basename "${PLY_URL%%\?*}")"
  SRC_FILE="${PLY_DIR}/${BASENAME}"
  if [[ -s "${SRC_FILE}" ]]; then
    echo "[1/3] Using cached ply file: ${SRC_FILE}"
  else
    command -v curl >/dev/null || { echo "Error: curl is required to download ${PLY_URL}" >&2; exit 1; }
    echo "[1/3] Downloading ${PLY_URL} -> ${SRC_FILE}..."
    rm -f "${SRC_FILE}.part"
    curl -fSL -o "${SRC_FILE}.part" "${PLY_URL}"
    mv "${SRC_FILE}.part" "${SRC_FILE}"
  fi
fi

STEM="$(basename "${SRC_FILE}")"
STEM="${STEM%.*}"
OUT_DB="${WORK}/${STEM}_splats.sqlite"

echo "[2/3] Tiling '${SRC_FILE}' -> '${OUT_DB}' (--up-axis ${UP_AXIS}, --refine ${REFINE})..."
rm -f "${OUT_DB}"
"${TILER}" build-splats \
  -i "${SRC_FILE}" \
  -o "${OUT_DB}" \
  --format sqlite \
  --origin "${ORIGIN}" \
  --up-axis "${UP_AXIS}" \
  --vertical-datum "${VERTICAL_DATUM}" \
  --leaf-zoom "${LEAF_ZOOM}" \
  --lod-levels "${LOD_LEVELS}" \
  --max-splats-per-tile "${MAX_SPLATS}" \
  --sh-degree "${SH_DEGREE}" \
  --refine "${REFINE}"

echo "[3/3] Inspecting generated KHR_gaussian_splatting archive..."
python3 - "${OUT_DB}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

db = sys.argv[1]
con = sqlite3.connect(db)
tiles = con.execute("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles ORDER BY zoom_level ASC").fetchall()
meta = dict(con.execute("SELECT name, value FROM metadata").fetchall())
con.close()

zooms = sorted({z for z, _, _, _ in tiles})
print(f"SQLite DB: {db} ({os.path.getsize(db) / 1024:.1f} KiB)")
print(f"Tile count: {len(tiles)} across zoom levels: {zooms}")
if tiles:
    b = tiles[-1][3]
    raw = gzip.decompress(b) if b[:2] == b"\x1f\x8b" else b
    jlen = struct.unpack("<I", raw[12:16])[0]
    glb_json = json.loads(raw[20 : 20 + jlen])
    prim = glb_json["meshes"][0]["primitives"][0]
    print("extensionsUsed:", glb_json.get("extensionsUsed"))
    print("primitive attributes:", sorted(prim["attributes"].keys()))
    print("KHR_gaussian_splatting:", prim.get("extensions", {}).get("KHR_gaussian_splatting"))
if "tileset.json" in meta:
    ts = json.loads(meta["tileset.json"])
    print("root boundingVolume:", ts.get("root", {}).get("boundingVolume"))
PY

echo ""
# Build a flat companion terrain at the placement origin so the viewer has a
# terrain source; the splat pyramid is served as a 3D Tiles overlay.
TERRAIN_DB="${WORK}/terrain.sqlite"
python3 - "${ORIGIN}" "${WORK}/flat_ground.asc" "${WORK}/flat_ground.prj" <<'PY'
import math
import sys
origin_str, asc_path, prj_path = sys.argv[1], sys.argv[2], sys.argv[3]
parts = [float(x.strip()) for x in origin_str.split(",")]
if len(parts) != 3:
    raise SystemExit(f"Expected ORIGIN='lon,lat,alt', got '{origin_str}'")
lon, lat, alt = parts
ground_alt = alt - 3.0
ncols, nrows = 64, 64
half_span = 0.02
cellsize = (2.0 * half_span) / ncols
xllcorner = lon - half_span
yllcorner = lat - half_span
# Build a small hilly landscape: a relatively flat central plaza where the
# museum splat sits, surrounded by a ring of hills so the scene reads better
# than a flat elevated rectangle.
rows = []
for r in range(nrows):
    vals = []
    for c in range(ncols):
        nx = (c / (ncols - 1)) * 2.0 - 1.0
        ny = (r / (nrows - 1)) * 2.0 - 1.0
        dist = math.hypot(nx, ny)
        # Hills form a ring around the centre (museum location).
        hill = 500.0 * math.exp(-((dist - 0.55) ** 2) / 0.06)
        # Secondary smaller bumps for natural relief.
        bump = 150.0 * math.sin(5.0 * nx) * math.cos(5.0 * ny)
        elev = ground_alt + hill + bump
        vals.append(f"{elev:.3f}")
    rows.append(" ".join(vals) + "\n")
with open(asc_path, "w", encoding="ascii") as f:
    f.write(f"ncols         {ncols}\n")
    f.write(f"nrows         {nrows}\n")
    f.write(f"xllcorner     {xllcorner:.8f}\n")
    f.write(f"yllcorner     {yllcorner:.8f}\n")
    f.write(f"cellsize      {cellsize:.10f}\n")
    f.write("NODATA_value  -9999\n")
    for row in rows:
        f.write(row)
wgs84_wkt = ('GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
             'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]')
with open(prj_path, "w", encoding="ascii") as f:
    f.write(wgs84_wkt)
PY
rm -f "${TERRAIN_DB}"
"${TILER}" build -i "${WORK}/flat_ground.asc" -o "${TERRAIN_DB}" --format sqlite --no-config --max-zoom 14 --vertical-datum preserve >/dev/null

if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${TERRAIN_DB}" --tiles3d "splats=${OUT_DB}" --port "${PORT}"
else
  echo "Ready! Preview in CesiumJS (native KHR_gaussian_splatting):"
  echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d splats=${OUT_DB} --port ${PORT}"
  echo ""
  echo "Or re-run with auto-launch:"
  echo "  ./recipes/splats/build_real_ply_demo.sh --serve"
  echo ""
  echo "Override the source with a local .ply:"
  echo "  PLY_FILE=./path/to/scene.ply ./recipes/splats/build_real_ply_demo.sh --serve"
fi
