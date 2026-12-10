#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# ============================================================================
# Phase‑2 Demo: download a tiny Niantic .spz file, convert via cesium-tiler,
# and visualise the resulting 3D Tiles SQLite pyramid with cesium-viewer.
#
# Prerequisites
# -------------
# * cargo build --release -p cesium-tiler (or prebuilt binary)
# * python3 (for the synthetic fallback generator)
# * cesium-viewer binary (built with `cargo build --release -p cesium-viewer`)
#
# The script first tries to download a real .spz from a public URL (you must
# set SPZ_URL in the environment or edit the variable).  If the download fails
# (network problem, missing file) it falls back to generating a small synthetic
# .spz so the demo still works offline.
#
# Output
# ------
#   output/spz_demo/      – SQLite pyramid + optional viewer launch.
# =============================================================================

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
WORK="./output/spz_demo"
PORT="${PORT:-8080}"
SERVE="${SERVE:-0}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --serve)
      SERVE=1
      shift
      ;;
    -h|--help)
      echo "Usage: ./recipes/splats/build_spz_demo.sh [--serve]"
      echo "  --serve   Launch cesium-viewer after building"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building cesium-tiler release binary..."
  cargo build --release -p cesium-tiler
fi

if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
  echo "[build] Building cesium-viewer release binary..."
  cargo build --release -p cesium-viewer
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

# ---------------------------------------------------------------------------
# 1️⃣ Try to download a real .spz from the internet.
# ---------------------------------------------------------------------------
# Large .spz files that work out‑of‑the‑box:
#   • snow‑street.spz   9.9 MB  (outdoor street scene) – Spark/SparkJS CDN
#   • cactus.spz      6.5 MB  (cactus model) – Innerscene public domain
#   Set SPZ_URL environment variable to override, or keep the default.
SPZ_URL="${SPZ_URL:-https://sparkjs.dev/assets/splats/snow-street.spz}"
SPZ="${WORK}/demo.spz"
# If the splat is already present, reuse it; otherwise try to download it.
if [[ -f "${SPZ}" ]]; then
  echo "[1/3] Using existing .spz at ${SPZ} ($(stat -c%s "${SPZ}") bytes)"
else
  echo "[1/3] Downloading .spz from ${SPZ_URL} ..."
  if ! curl --fail --silent --output "${SPZ}" "${SPZ_URL}"; then
    echo "  ↳ Download failed – falling back to synthetic data."
    rm -f "${SPZ}"
    echo "[2/3] Generating a synthetic 200‑splat .spz file..."
    python3 - "${SPZ}" <<'PY'
import math, random, struct, sys

spz_path = sys.argv[1]
rng = random.Random(2025)
c0 = 0.28209479177387814
n = 200
with open(spz_path, "wb") as fs:
    for i in range(n):
        x = rng.uniform(-10.0, 10.0)
        y = rng.uniform(0.0, 3.0)
        z = rng.uniform(-10.0, 10.0)
        r, g, b = rng.random(), rng.random(), rng.random()
        sx, sy, sz = 0.5 + rng.random() * 1.0, 0.3 + rng.random() * 0.7, 0.5 + rng.random() * 1.0
        op_lin = 0.8 + rng.random() * 0.2
        fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
        vx, vy, vz = rng.uniform(-1,1), rng.uniform(-1,1), rng.uniform(-1,1)
        norm = math.hypot(vx, vy, vz) or 1.0
        vx, vy, vz = vx/norm, vy/norm, vz/norm
        qw, qx, qy, qz = vx, vy, vz, 1.0
        n2 = math.hypot(qw, qx, qy, qz)
        qw, qx, qy, qz = qw/n2, qx/n2, qy/n2, qz/n2
        qw_u8 = int(round((qw * 128.0) + 128.0)) % 256
        qx_u8 = int(round((qx * 128.0) + 128.0)) % 256
        qy_u8 = int(round((qy * 128.0) + 128.0)) % 256
        qz_u8 = int(round((qz * 128.0) + 128.0)) % 256
        rec = struct.pack("<ffff", x, y, z, sx, sy, sz)
        rec += struct.pack("<BBBB", int(r*255)%256, int(g*255)%256, int(b*255)%256, 255)
        rec += struct.pack("<BBBB", qw_u8, qx_u8, qy_u8, qz_u8)
        fs.write(rec)
PY
  fi
fi

download_spz() {
  echo "[1/3] Attempting to download .spz from ${SPZ_URL} ..."
  if curl --fail --silent --output "${SPZ}" "${SPZ_URL}"; then
    echo "  → Downloaded ${SPZ} ($(stat -c%s "${SPZ}") bytes)"
  else
    echo "  ↳ Download failed – falling back to synthetic data."
    rm -f "${SPZ}"
    return 1
  fi
}

if ! download_spz; then
  # -----------------------------------------------------------------------
  # 2️⃣ Fallback: generate a small synthetic .spz (Niantic SPZ v2) using Python.
  # -----------------------------------------------------------------------
  echo "[2/3] Generating a synthetic 200‑splat .spz file..."
  python3 - "${SPZ}" <<'PY'
import math, random, struct, sys

spz_path = sys.argv[1]
rng = random.Random(2025)
c0 = 0.28209479177387814
n = 200
with open(spz_path, "wb") as fs:
    for i in range(n):
        # position
        x = rng.uniform(-10.0, 10.0)
        y = rng.uniform(0.0, 3.0)
        z = rng.uniform(-10.0, 10.0)
        # rgb
        r, g, b = rng.random(), rng.random(), rng.random()
        # scale
        sx, sy, sz = 0.5 + rng.random() * 1.0, 0.3 + rng.random() * 0.7, 0.5 + rng.random() * 1.0
        # opacity (linear)
        op_lin = 0.8 + rng.random() * 0.2
        # SH DC only (rest zero)
        fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
        # quaternion wxyz encoded as round((v*128)+128)
        vx, vy, vz = rng.uniform(-1,1), rng.uniform(-1,1), rng.uniform(-1,1)
        norm = math.hypot(vx, vy, vz) or 1.0
        vx, vy, vz = vx/norm, vy/norm, vz/norm
        qw, qx, qy, qz = vx, vy, vz, 1.0
        n2 = math.hypot(qw, qx, qy, qz)
        qw, qx, qy, qz = qw/n2, qx/n2, qy/n2, qz/n2
        qw_u8 = int(round((qw * 128.0) + 128.0)) % 256
        qx_u8 = int(round((qx * 128.0) + 128.0)) % 256
        qy_u8 = int(round((qy * 128.0) + 128.0)) % 256
        qz_u8 = int(round((qz * 128.0) + 128.0)) % 256
        # pack 32‑byte record
        rec = struct.pack("<ffff", x, y, z, sx, sy, sz)   # 24 bytes
        rec += struct.pack("<BBBB", int(r*255)%256, int(g*255)%256, int(b*255)%256, 255)  # 4 bytes
        rec += struct.pack("<BBBB", qw_u8, qx_u8, qy_u8, qz_u8)  # 4 bytes -> 32
        fs.write(rec)
PY
fi

# ---------------------------------------------------------------------------
# 3️⃣ Run build-splats with georeferencing (same options as Phase‑2)
# ---------------------------------------------------------------------------
echo "[3/3] Converting .spz → OGC 3D Tiles 1.1 SQLite pyramid..."
${TILER} build-splats \
  -i "${SPZ}" \
  -o "${WORK}/demo.sqlite" \
  --format sqlite \
  --origin "2.3522,48.8566,45.0" \
  --up-axis y \
  --vertical-datum wgs84 \
  --leaf-zoom 16 \
  --lod-levels 3 \
  --max-splats-per-tile 250 \
  --sh-degree 0 \
  --refine replace >/dev/null

# ---------------------------------------------------------------------------
# 4️⃣ Build a flat companion terrain at the placement origin (viewer needs a
#    terrain source; the splat pyramid is served as a 3D Tiles overlay).
# ---------------------------------------------------------------------------
TERRAIN_DB="${WORK}/terrain.sqlite"
python3 - "2.3522,48.8566,45.0" "${WORK}/flat_ground.asc" "${WORK}/flat_ground.prj" <<'PY'
import math
import sys
origin_str, asc_path, prj_path = sys.argv[1], sys.argv[2], sys.argv[3]
parts = [float(x.strip()) for x in origin_str.split(",")]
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
echo "SQLite pyramid created at ${WORK}/demo.sqlite"
if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${TERRAIN_DB}" --tiles3d "splats=${WORK}/demo.sqlite" --port "${PORT}"
else
  echo "To visualise it with CesiumJS, run:"
  echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d splats=${WORK}/demo.sqlite --port ${PORT}"
  echo ""
  echo "Open http://localhost:${PORT} in your browser to see the 3D Tiles scene."
  echo ""
  echo "Or re-run with auto-launch:"
  echo "  ./recipes/splats/build_spz_demo.sh --serve"
  echo ""
  echo "Notes"
  echo "-----"
  echo "• Replace SPZ_URL with a real Niantic .spz file URL if you want to use"
  echo "  an actual dataset instead of the synthetic fallback."
  echo "• The --origin/--up-axis/--vertical-datum options demonstrate the"
  echo "  georeferencing capabilities added in Phase‑2."
  echo "• If you only want to inspect the SQLite metadata, run e.g."
  echo "  sqlite3 ${WORK}/demo.sqlite \"SELECT * FROM metadata LIMIT 5\";"
fi
