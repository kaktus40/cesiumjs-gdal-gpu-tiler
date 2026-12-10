#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous Real-World 3D Gaussian Splatting -> OGC 3D Tiles 1.1 & Viewer
# =============================================================================
# Downloads a real public 3DGS capture (`nike.splat` ~8.7 MiB by default from
# Hugging Face `cakewalk/splat-data`), builds a flat companion terrain at the
# placement origin, tiles the splat into a `KHR_gaussian_splatting` SQLite
# pyramid, inspects the generated glTF/tileset, and optionally launches
# `cesium-viewer` (`--serve` or `SERVE=1`).
# =============================================================================

usage() {
  cat <<'EOF'
Usage: ./recipes/splats/build_real_splat_demo.sh [--serve] [-h|--help]

Options:
  --serve          Launch cesium-viewer automatically after tiling
  -h, --help       Show this help message and exit

Environment overrides:
  SPLAT_SCENE      Scene name in cakewalk/splat-data (default: nike;
                   other examples: plush, train, stump, truck, garden, bicycle)
  SPLAT_URL        Full URL to a .splat or .ply file (overrides SPLAT_SCENE)
  SPLAT_FILE       Local .ply or .splat file path (skips download)
  ORIGIN           WGS84 lon,lat,alt placement (default: 2.2945,48.8584,38.0)
  UP_AXIS          Input up-axis convention: y | z | neg-y (default: neg-y)
  VERTICAL_DATUM   preserve | wgs84 (default: preserve)
  LEAF_ZOOM        Finest 3D Tiles zoom level (default: 18)
  LOD_LEVELS       Hierarchical LOD depth (default: 4)
  MAX_SPLATS       Max Gaussians per tile (default: 65536)
  SH_DEGREE        Output spherical harmonics degree 0..=3 (default: 0)
  REFINE           replace | add (default: replace)
  TERRAIN_DB       Existing terrain .sqlite/.mbtiles to reuse (skips flat DEM)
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
SPLAT_DIR="./input/splats"
WORK="./output/real_splat_demo"

SPLAT_SCENE="${SPLAT_SCENE:-nike}"
DEFAULT_URL="https://huggingface.co/cakewalk/splat-data/resolve/main/${SPLAT_SCENE}.splat"
SPLAT_URL="${SPLAT_URL:-${DEFAULT_URL}}"
SPLAT_FILE="${SPLAT_FILE:-}"

ORIGIN="${ORIGIN:-2.2945,48.8584,38.0}"
UP_AXIS="${UP_AXIS:-neg-y}"
VERTICAL_DATUM="${VERTICAL_DATUM:-preserve}"
LEAF_ZOOM="${LEAF_ZOOM:-18}"
LOD_LEVELS="${LOD_LEVELS:-4}"
MAX_SPLATS="${MAX_SPLATS:-65536}"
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

mkdir -p "${SPLAT_DIR}" "${WORK}"

if [[ -n "${SPLAT_FILE}" ]]; then
  if [[ ! -s "${SPLAT_FILE}" ]]; then
    echo "Error: SPLAT_FILE '${SPLAT_FILE}' does not exist or is empty" >&2
    exit 1
  fi
  SRC_FILE="${SPLAT_FILE}"
  echo "[1/4] Using local splat file: ${SRC_FILE}"
else
  BASENAME="$(basename "${SPLAT_URL%%\?*}")"
  SRC_FILE="${SPLAT_DIR}/${BASENAME}"
  if [[ -s "${SRC_FILE}" ]]; then
    echo "[1/4] Using cached splat file: ${SRC_FILE}"
  else
    command -v curl >/dev/null || { echo "Error: curl is required to download ${SPLAT_URL}" >&2; exit 1; }
    echo "[1/4] Downloading ${SPLAT_URL} -> ${SRC_FILE}..."
    rm -f "${SRC_FILE}.part"
    curl -fSL -o "${SRC_FILE}.part" "${SPLAT_URL}"
    mv "${SRC_FILE}.part" "${SRC_FILE}"
  fi
fi

STEM="$(basename "${SRC_FILE}")"
STEM="${STEM%.*}"
OUT_DB="${WORK}/${STEM}_splats.sqlite"

if [[ -n "${TERRAIN_DB:-}" ]]; then
  echo "[2/4] Reusing caller terrain archive: ${TERRAIN_DB}"
else
  TERRAIN_DB="${WORK}/terrain.sqlite"
  echo "[2/4] Building flat companion terrain at ground level under --origin ${ORIGIN}..."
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

rows = []
for r in range(nrows):
    vals = []
    for c in range(ncols):
        nx = (c / (ncols - 1)) * 2.0 - 1.0
        ny = (r / (nrows - 1)) * 2.0 - 1.0
        dist = math.hypot(nx, ny)
        hill = 500.0 * math.exp(-((dist - 0.55) ** 2) / 0.06)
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

wgs84_wkt = (
    'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
    'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]'
)
with open(prj_path, "w", encoding="ascii") as f:
    f.write(wgs84_wkt)
PY

  rm -f "${TERRAIN_DB}"
  "${TILER}" build \
    -i "${WORK}/flat_ground.asc" \
    -o "${TERRAIN_DB}" \
    --format sqlite \
    --no-config \
    --max-zoom 14 \
    --vertical-datum preserve
fi

echo "[3/4] Tiling '${SRC_FILE}' -> '${OUT_DB}' (--up-axis ${UP_AXIS}, --refine ${REFINE})..."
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

echo "[4/4] Inspecting generated KHR_gaussian_splatting archive..."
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
if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS 1.145 viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${TERRAIN_DB}" --tiles3d "splats=${OUT_DB}" --port "${PORT}"
else
  echo "Ready! Preview in CesiumJS (native KHR_gaussian_splatting):"
  echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d splats=${OUT_DB} --port ${PORT}"
  echo ""
  echo "Or re-run with auto-launch / alternative scenes:"
  echo "  ./recipes/splats/build_real_splat_demo.sh --serve"
  echo "  SPLAT_SCENE=train ./recipes/splats/build_real_splat_demo.sh --serve"
  echo "  SPLAT_FILE=./path/to/scene.ply UP_AXIS=y ./recipes/splats/build_real_splat_demo.sh --serve"
fi
