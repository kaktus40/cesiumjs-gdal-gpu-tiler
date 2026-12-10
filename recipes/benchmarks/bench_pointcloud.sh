#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="./target/release/cesium-tiler"
WORK="./output/bench_pointcloud"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"
LAS="${WORK}/synthetic_25k.las"
DB="${WORK}/pc.sqlite"
TIMELOG="${WORK}/time.txt"

python3 - "${LAS}" <<'PY'
import math, struct, sys
las_path = sys.argv[1]
n = 25000
sx, sy, sz = 1e-7, 1e-7, 0.01
pts = []
min_lon, max_lon = 1e9, -1e9
min_lat, max_lat = 1e9, -1e9
min_z, max_z = 1e9, -1e9
for i in range(n):
    gx_i = i % 200; gy_i = i // 200
    lon = 2.350 + gx_i * 0.00004
    lat = 48.850 + gy_i * 0.00003
    is_bldg = (30 <= gx_i % 60 <= 50) and (20 <= gy_i % 50 <= 40)
    z = 40.0 + 3.0 * math.sin(gx_i * 0.08) + (18.0 if is_bldg else 0.0)
    cls = 6 if is_bldg else 2
    inten = 1800 if is_bldg else 900
    r = 48000 if is_bldg else 18000
    g = 22000 if is_bldg else 42000
    b = 18000 if is_bldg else 20000
    min_lon, max_lon = min(min_lon, lon), max(max_lon, lon)
    min_lat, max_lat = min(min_lat, lat), max(max_lat, lat)
    min_z, max_z = min(min_z, z), max(max_z, z)
    pts.append((int(round(lon/sx)), int(round(lat/sy)), int(round(z/sz)), inten, 0, cls, 0, 0, 1, r, g, b))
hdr = bytearray(227)
hdr[0:4] = b"LASF"; hdr[24] = 1; hdr[25] = 2
struct.pack_into("<HII", hdr, 94, 227, 227, 0)
hdr[104] = 2
struct.pack_into("<HI", hdr, 105, 26, n)
struct.pack_into("<ddd", hdr, 131, sx, sy, sz)
struct.pack_into("<ddd", hdr, 155, 0.0, 0.0, 0.0)
struct.pack_into("<dddddd", hdr, 179, max_lon, min_lon, max_lat, min_lat, max_z, min_z)
with open(las_path, "wb") as f:
    f.write(hdr)
    for p in pts:
        f.write(struct.pack("<iiiHBbBBHHHH", *p))
PY

echo "[bench] Building point cloud (25,000 points)..."
/usr/bin/time -v -o "${TIMELOG}" \
  "${TILER}" build-pointcloud \
    -i "${LAS}" -o "${DB}" \
    --source-srs EPSG:4326 --vertical-datum preserve \
    --leaf-zoom 16 --lod-levels 3 --compression quantize >/dev/null

python3 - "${DB}" "${TIMELOG}" <<'PY'
import re, sqlite3, sys
db, tl = sys.argv[1], sys.argv[2]
conn = sqlite3.connect(db)
tiles = conn.execute("SELECT tile_data FROM tiles").fetchall()
conn.close()
total = sum(len(r[0]) for r in tiles)
txt = open(tl).read()
elapsed = re.search(r"Elapsed \(wall clock\) time.*: (.*)", txt).group(1).strip()
rss = re.search(r"Maximum resident set size \(kbytes\): (\d+)", txt).group(1)
print(f"pointcloud benchmark: tiles={len(tiles)}  bytes={total}  elapsed={elapsed}  peak_rss={int(rss)//1024} MiB")
PY