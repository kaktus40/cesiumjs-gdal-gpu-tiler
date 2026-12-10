#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: Point Cloud 3D Tiles 1.1 Compression
# =============================================================================
# Generates a synthetic 25,000-point LAS 1.2 file (XYZ + RGB + classification)
# and benchmarks `cesium-tiler build-pointcloud` across:
#   1. --compression none      (raw IEEE-754 f32 positions + u8 colors)
#   2. --compression quantize  (KHR_mesh_quantization u16 positions, default)
#   3. --compression meshopt   (KHR_mesh_quantization + EXT_meshopt_compression)
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_pointcloud"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

LAS="${WORK}/synthetic_25k.las"

echo "[1/2] Generating synthetic 25,000-point LAS 1.2 dataset..."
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
    gx_i = i % 200
    gy_i = i // 200
    lon = 2.350 + gx_i * 0.00004
    lat = 48.850 + gy_i * 0.00003
    # Terrain undulation + blocky buildings for realistic delta compression
    is_bldg = (30 <= gx_i % 60 <= 50) and (20 <= gy_i % 50 <= 40)
    z = 40.0 + 3.0 * math.sin(gx_i * 0.08) + (18.0 if is_bldg else 0.0)
    cls = 6 if is_bldg else 2
    inten = 1800 if is_bldg else 900
    r = (48000 if is_bldg else 18000)
    g = (22000 if is_bldg else 42000)
    b = (18000 if is_bldg else 20000)
    min_lon, max_lon = min(min_lon, lon), max(max_lon, lon)
    min_lat, max_lat = min(min_lat, lat), max(max_lat, lat)
    min_z, max_z = min(min_z, z), max(max_z, z)
    pts.append((
        int(round(lon / sx)),
        int(round(lat / sy)),
        int(round(z / sz)),
        inten,
        0,
        cls,
        0,
        0,
        1,
        r,
        g,
        b,
    ))

hdr = bytearray(227)
hdr[0:4] = b"LASF"
hdr[24] = 1
hdr[25] = 2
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

echo "[2/2] Running build-pointcloud across none / quantize / meshopt..."
for mode in none quantize meshopt; do
  ${TILER} build-pointcloud \
    -i "${LAS}" \
    -o "${WORK}/pc_${mode}.sqlite" \
    --source-srs EPSG:4326 \
    --vertical-datum preserve \
    --leaf-zoom 16 --lod-levels 3 \
    --compression "${mode}" >/dev/null
done

echo ""
python3 - "${WORK}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

work = sys.argv[1]
modes = [
    ("none",     "--compression none (f32 XYZ)"),
    ("quantize", "--compression quantize (KHR_mesh_quantization)"),
    ("meshopt",  "--compression meshopt (+EXT_meshopt_compression)"),
]

base_raw = None
print(f"{'Mode':<52} | {'Raw GLB':>10} | {'Gzip GLB':>10} | {'SQLite':>9} | {'vs none':>8} | {'extensionsRequired'}")
print("-" * 124)
for mode, label in modes:
    db = os.path.join(work, f"pc_{mode}.sqlite")
    db_b = os.path.getsize(db)
    conn = sqlite3.connect(db)
    blobs = [r[0] for r in conn.execute("SELECT tile_data FROM tiles")]
    conn.close()
    gz_b = sum(len(b) for b in blobs)
    raw_b = 0
    reqs = set()
    for b in blobs:
        raw = gzip.decompress(b) if b[:2] == b"\x1f\x8b" else b
        raw_b += len(raw)
        jlen = struct.unpack("<I", raw[12:16])[0]
        g = json.loads(raw[20 : 20 + jlen])
        reqs.update(g.get("extensionsRequired", []))
    if base_raw is None:
        base_raw = raw_b
    pct = 100.0 * (raw_b - base_raw) / base_raw
    pct_s = "baseline" if mode == "none" else f"{pct:+.1f}%"
    ext_s = ", ".join(sorted(reqs)) if reqs else "(none)"
    print(f"{label:<52} | {raw_b/1024:8.1f} K | {gz_b/1024:8.1f} K | {db_b/1024:7.1f} K | {pct_s:>8} | {ext_s}")
PY
