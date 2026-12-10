#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="./target/release/cesium-tiler"
WORK="./output/bench_splats"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"
PLY="${WORK}/scene_10k.ply"
DB="${WORK}/splats.sqlite"
TIMELOG="${WORK}/time.txt"

python3 - "${PLY}" <<'PY'
import math, random, struct, sys
ply_path = sys.argv[1]
rng = random.Random(7)
splats = []
def push(x, y, z, r, g, b, op, sx, sy, sz):
    c0 = 0.28209479177387814
    fdc = ((r-0.5)/c0, (g-0.5)/c0, (b-0.5)/c0)
    rest = [0.02*(r-0.5), -0.01, 0.015]*3
    splats.append((x, y, z, fdc[0], fdc[1], fdc[2], *rest, math.log(1/(1-op+1e-6)), math.log(sx), math.log(sy), math.log(sz), 1.0, 0.0, 0.0, 0.0))
for _ in range(10000):
    x = rng.uniform(-20.0, 20.0); z = rng.uniform(-20.0, 20.0)
    y = 0.5 + rng.uniform(-0.3, 0.3)
    push(x, y, z, rng.uniform(0.3,0.9), rng.uniform(0.3,0.9), rng.uniform(0.3,0.9),
         rng.uniform(0.4,0.9), 0.4, 0.15, 0.4)
hdr = (f"ply\nformat binary_little_endian 1.0\nelement vertex {len(splats)}\n"
       "property float x\nproperty float y\nproperty float z\n"
       "property float f_dc_0\nproperty float f_dc_1\nproperty float f_dc_2\n"
       + "".join(f"property float f_rest_{i}\n" for i in range(9))
       + "property float opacity\nproperty float scale_0\nproperty float scale_1\nproperty float scale_2\n"
       "property float rot_0\nproperty float rot_1\nproperty float rot_2\nproperty float rot_3\n"
       "end_header\n")
with open(ply_path, "wb") as f:
    f.write(hdr.encode("ascii"))
    for s in splats:
        f.write(struct.pack("<" + "f"*len(s), *s))
PY

echo "[bench] Building splats (10,000 Gaussians, SH0)..."
/usr/bin/time -v -o "${TIMELOG}" \
  "${TILER}" build-splats \
    -i "${PLY}" -o "${DB}" \
    --origin "2.35,48.85,45.0" --up-axis y --vertical-datum preserve \
    --leaf-zoom 16 --lod-levels 3 --max-splats-per-tile 4000 --sh-degree 0 --refine replace >/dev/null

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
print(f"splats benchmark: tiles={len(tiles)}  bytes={total}  elapsed={elapsed}  peak_rss={int(rss)//1024} MiB")
PY