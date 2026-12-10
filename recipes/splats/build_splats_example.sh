#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Example: 3D Gaussian Splatting -> OGC 3D Tiles 1.1 & PMTiles v3
# =============================================================================
# 1. Generates a synthetic binary 3DGS `.ply` scene (~12,000 anisotropic splats
#    with SH degree 1, spheres, arch monument, and foliage).
# 2. Converts it with `cesium-tiler build-splats --origin 2.3522,48.8566,45.0`
#    into a multi-LOD `KHR_gaussian_splatting` SQLite pyramid (`refine: REPLACE`).
# 3. Exports to sharded PMTiles v3 with `--unpack-meta-json` and verifies glTF
#    attributes and PMTiles integrity.
# =============================================================================

TILER="./target/release/cesium-tiler"
EXPORT="./target/release/cesium-export"
VIEWER="./target/release/cesium-viewer"
WORK="./output/splats_demo"

if [[ ! -x "${TILER}" || ! -x "${EXPORT}" ]]; then
  echo "[build] Building release binaries (cesium-tiler + cesium-export)..."
  cargo build --release -p cesium-tiler -p cesium-export
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}/pm"

PLY="${WORK}/monument_12k.ply"
DB="${WORK}/monument_splats.sqlite"
TERRAIN_DEM="${WORK}/paris_dem.tif"
TERRAIN_DB="${WORK}/paris_terrain.sqlite"

echo "[1/4] Generating synthetic 12,000-splat binary 3DGS .ply (SH degree 1)..."
python3 - "${PLY}" <<'PY'
import math, random, struct, sys

ply_path = sys.argv[1]
rng = random.Random(42)
splats = []

def push_splat(x, y, z, r, g, b, op_logit, sx, sy, sz, rot_wxyz=(1.0, 0.0, 0.0, 0.0), sh1=None):
    c0 = 0.28209479177387814
    fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
    rest = sh1 if sh1 is not None else [0.02 * (r - 0.5), -0.01, 0.015] * 3
    splats.append((x, y, z, fdc[0], fdc[1], fdc[2], *rest, op_logit, math.log(sx), math.log(sy), math.log(sz), *rot_wxyz))

# Ground plaza (-40m..40m)
for _ in range(5000):
    x = rng.uniform(-40.0, 40.0)
    z = rng.uniform(-40.0, 40.0)
    d = math.hypot(x, z)
    r, g, b = (0.72, 0.69, 0.64) if int(abs(x) // 4 + abs(z) // 4) % 2 == 0 else (0.58, 0.55, 0.50)
    if d < 12.0:
        r, g, b = 0.82, 0.77, 0.68
    push_splat(x, 0.1 + rng.uniform(-0.05, 0.05), z, r, g, b, 2.2, 0.65, 0.08, 0.65)

# Central arch / obelisk monument (4 pillars + crown up to y=32m)
for _ in range(4500):
    part = rng.randrange(5)
    if part < 4:
        px = -6.0 if part % 2 == 0 else 6.0
        pz = -6.0 if part < 2 else 6.0
        x = px + rng.uniform(-1.8, 1.8)
        z = pz + rng.uniform(-1.8, 1.8)
        y = rng.uniform(0.0, 22.0)
        push_splat(x, y, z, 0.85, 0.78, 0.62, 2.6, 0.38, 0.55, 0.38)
    else:
        x = rng.uniform(-8.0, 8.0)
        z = rng.uniform(-8.0, 8.0)
        y = rng.uniform(22.0, 31.0)
        push_splat(x, y, z, 0.90, 0.65, 0.30, 2.8, 0.48, 0.42, 0.48)

# Surrounding trees (angled anisotropic foliage splats)
centers = [(-22, -18), (22, -18), (-22, 18), (22, 18)]
for idx, (cx, cz) in enumerate(centers):
    for i in range(625):
        ang = rng.uniform(0.0, math.tau)
        rad = (rng.random() ** 0.5) * 6.0
        x = cx + math.cos(ang) * rad
        z = cz + math.sin(ang) * rad
        y = 7.0 + rng.uniform(-3.0, 4.5)
        cw = math.cos(ang * 0.5)
        cy = math.sin(ang * 0.5)
        push_splat(x, y, z, 0.22, 0.58 + 0.1 * (i % 3), 0.24, 1.9, 0.55, 0.35, 0.55, (cw, 0.0, cy, 0.0))

hdr = (
    f"ply\nformat binary_little_endian 1.0\nelement vertex {len(splats)}\n"
    "property float x\nproperty float y\nproperty float z\n"
    "property float f_dc_0\nproperty float f_dc_1\nproperty float f_dc_2\n"
    + "".join(f"property float f_rest_{i}\n" for i in range(9))
    + "property float opacity\n"
    "property float scale_0\nproperty float scale_1\nproperty float scale_2\n"
    "property float rot_0\nproperty float rot_1\nproperty float rot_2\nproperty float rot_3\n"
    "end_header\n"
)

with open(ply_path, "wb") as f:
    f.write(hdr.encode("ascii"))
    for s in splats:
        f.write(struct.pack("<" + "f" * len(s), *s))
PY

echo "[2/4] Converting .ply -> OGC 3D Tiles 1.1 KHR_gaussian_splatting..."
${TILER} build-splats \
  -i "${PLY}" \
  -o "${DB}" \
  --format sqlite \
  --origin "2.3522,48.8566,45.0" \
  --up-axis y \
  --vertical-datum preserve \
  --leaf-zoom 18 \
  --lod-levels 3 \
  --max-splats-per-tile 4000 \
  --sh-degree 1 \
  --refine replace

echo "[3/4] Exporting sharded PMTiles v3 with --unpack-meta-json..."
${EXPORT} \
  -i "${DB}" \
  -o "${WORK}/pm" \
  --to-pmtiles "${WORK}/pm/monument_splats.pmtiles" \
  --shards 2 \
  --unpack-meta-json \
  --no-db-copy

echo "[4/4] Inspecting KHR_gaussian_splatting GLB & PMTiles outputs..."
python3 - "${DB}" "${WORK}/pm" <<'PY'
import gzip, json, os, sqlite3, struct, sys

db, pm_dir = sys.argv[1], sys.argv[2]
c = sqlite3.connect(db)
tiles = c.execute("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles").fetchall()
c.close()
print(f"SQLite DB: {os.path.getsize(db)/1024:.1f} KiB, {len(tiles)} tiles")
b = tiles[0][3]
raw = gzip.decompress(b) if b[:2] == b"\x1f\x8b" else b
jlen = struct.unpack("<I", raw[12:16])[0]
g = json.loads(raw[20 : 20 + jlen])
prim = g["meshes"][0]["primitives"][0]
print("extensionsUsed:", g.get("extensionsUsed"))
print("primitive mode:", prim.get("mode"), "| attributes:", sorted(prim["attributes"].keys()))
print("KHR_gaussian_splatting metadata:", prim["extensions"]["KHR_gaussian_splatting"])
print("PMTiles dir contents:", sorted(os.listdir(pm_dir)))
print("Meta dir contents:", sorted(os.listdir(os.path.join(pm_dir, "monument_splats_meta"))))
PY

if command -v pmtiles >/dev/null 2>&1; then
  for pf in "${WORK}/pm"/monument_splats_p*.pmtiles; do
    pmtiles verify "${pf}"
  done
fi

echo ""
echo "Preview in CesiumJS 1.145 (native KHR_gaussian_splatting):"
echo "  ${TILER} generate-test-dem -o ${TERRAIN_DEM} --west 2.34 --south 48.85 --east 2.37 --north 48.87"
echo "  ${TILER} build -i ${TERRAIN_DEM} -o ${TERRAIN_DB} --no-config --max-zoom 14 --vertical-datum preserve"
echo "  ${VIEWER} ${TERRAIN_DB} --tiles3d splats=${DB} --port 8080"
