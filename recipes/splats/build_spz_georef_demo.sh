#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Demo: 3D Gaussian Splatting .spz (Niantic SPZ v2) + Georeferencing
# =============================================================================
# Demonstrates that cesium-tiler build-splats now reads .spz files (Niantic SPZ v2)
# and supports --origin, --up-axis, --vertical-datum wgs84 for placing the splat
# scene on the WGS84 ellipsoid – a core Phase‑2 capability.
#
# Output:
#   output/spz_georef_demo/   – SQLite pyramid viewable in cesium-viewer.
# =============================================================================

usage() {
  cat <<'EOF'
Usage: ./recipes/splats/build_spz_georef_demo.sh [--serve] [-h|--help]

Options:
  --serve          Launch cesium-viewer automatically after tiling
  -h, --help       Show this help message and exit

Environment overrides:
  ORIGIN           WGS84 lon,lat,alt placement (default: 2.3522,48.8566,45.0)
  UP_AXIS          Input up-axis convention: y | z | neg-y (default: y)
  VERTICAL_DATUM   preserve | wgs84 (default: wgs84)
  LEAF_ZOOM        Finest 3D Tiles zoom level (default: 16)
  LOD_LEVELS       Hierarchical LOD depth (default: 3)
  MAX_SPLATS       Max Gaussians per tile (default: 250)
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
WORK="./output/spz_georef_demo"
PORT="${PORT:-8080}"

ORIGIN="${ORIGIN:-2.3522,48.8566,45.0}"
UP_AXIS="${UP_AXIS:-y}"
VERTICAL_DATUM="${VERTICAL_DATUM:-wgs84}"
LEAF_ZOOM="${LEAF_ZOOM:-16}"
LOD_LEVELS="${LOD_LEVELS:-3}"
MAX_SPLATS="${MAX_SPLATS:-250}"
SH_DEGREE="${SH_DEGREE:-0}"
REFINE="${REFINE:-replace}"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
  echo "[build] Building release binary (cesium-viewer)..."
  cargo build --release -p cesium-viewer
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

SPZ="${WORK}/monument_500.spz"

echo "[1/2] Generating synthetic 500-splat .spz (Niantic SPZ v2)..."
python3 - "${SPZ}" <<'PY'
import math, random, struct, sys

spz_path = sys.argv[1]
rng = random.Random(2025)
c0 = 0.28209479177387814

with open(spz_path, "wb") as fs:
    for i in range(500):
        x = rng.uniform(-20.0, 20.0)
        y = rng.uniform(0.0, 5.0)
        z = rng.uniform(-20.0, 20.0)
        r, g, b = rng.random(), rng.random(), rng.random()
        sx = 0.5 + rng.random() * 1.5
        sy = 0.3 + rng.random() * 0.7
        sz = 0.5 + rng.random() * 1.5
        op_lin = 0.8 + rng.random() * 0.2

        # quaternion wxyz encoded as round((v*128)+128)
        vx, vy, vz = rng.uniform(-1, 1), rng.uniform(-1, 1), rng.uniform(-1, 1)
        norm = math.hypot(vx, vy, vz) or 1.0
        vx, vy, vz = vx / norm, vy / norm, vz / norm
        qw, qx, qy, qz = vx, vy, vz, 1.0
        n2 = math.hypot(qw, qx, qy, qz)
        qw, qx, qy, qz = qw / n2, qx / n2, qy / n2, qz / n2
        qw_u8 = int(round((qw * 128.0) + 128.0)) % 256
        qx_u8 = int(round((qx * 128.0) + 128.0)) % 256
        qy_u8 = int(round((qy * 128.0) + 128.0)) % 256
        qz_u8 = int(round((qz * 128.0) + 128.0)) % 256

        fs.write(struct.pack("<ffffffBBBBBBBB",
            x, y, z,                    # pos (3 floats)
            sx, sy, sz,                 # scale (3 floats)
            int(r * 255) % 256,         # r
            int(g * 255) % 256,         # g
            int(b * 255) % 256,         # b
            int(op_lin * 255) % 256,    # opacity
            qw_u8, qx_u8, qy_u8, qz_u8  # rotation
        ))
PY

echo "[2/2] Running build-splats with georeferencing (--origin, --vertical-datum ${VERTICAL_DATUM})..."
OUT_DB="${WORK}/monument_spz.sqlite"
rm -f "${OUT_DB}"
"${TILER}" build-splats \
  -i "${SPZ}" \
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
wgs84_wkt = ('GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
             'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]')
with open(prj_path, "w", encoding="ascii") as f:
    f.write(wgs84_wkt)
PY
rm -f "${TERRAIN_DB}"
"${TILER}" build -i "${WORK}/flat_ground.asc" -o "${TERRAIN_DB}" --format sqlite --no-config --max-zoom 14 --vertical-datum preserve >/dev/null

echo ""
echo "=== Demo finished ==="
echo "SQLite pyramid: ${OUT_DB}"
if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${TERRAIN_DB}" --tiles3d "splats=${OUT_DB}" --port "${PORT}"
else
  echo "Preview: ${VIEWER} ${TERRAIN_DB} --tiles3d splats=${OUT_DB} --port ${PORT}"
  echo "Or re-run with --serve to auto-launch."
fi
