#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: 3D Gaussian Splatting Input/LOD/SH Modes
# =============================================================================
# Generates the exact same 10,000-splat architectural monument in both:
#   - Binary 3DGS `.ply` (full SH degree 3, log-scales, logit-opacity, wxyz rot)
#   - Antimatter15 32-byte `.splat` (linear scales, RGBA uint8, quantized rot)
# and compares `cesium-tiler build-splats` across:
#   1. .ply   --sh-degree 0 --refine replace
#   2. .ply   --sh-degree 1 --refine replace
#   3. .ply   --sh-degree 3 --refine replace
#   4. .ply   --sh-degree 0 --refine add
#   5. .splat --sh-degree 0 --refine replace
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_splats"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

PLY="${WORK}/monument_10k_sh3.ply"
SPLAT="${WORK}/monument_10k.splat"

echo "[1/3] Generating paired 10,000-splat .ply (SH degree 3) and .splat files..."
python3 - "${PLY}" "${SPLAT}" <<'PY'
import math, random, struct, sys

ply_path, splat_path = sys.argv[1], sys.argv[2]
rng = random.Random(101)
c0 = 0.28209479177387814
rows = []

for i in range(10000):
    t = i / 10000.0
    if i < 4000:
        x = rng.uniform(-60.0, 60.0)
        z = rng.uniform(-60.0, 60.0)
        y = 0.2 + 0.3 * math.sin(x * 0.1)
        r, g, b = 0.68, 0.65, 0.60
        sx, sy, sz = 0.70, 0.10, 0.70
        op_lin = 0.90
    elif i < 8000:
        ang = t * math.tau * 8.0
        rad = 10.0 + (i % 7) * 0.8
        x = math.cos(ang) * rad
        z = math.sin(ang) * rad
        y = ((i - 4000) / 4000.0) * 36.0
        r, g, b = 0.88, 0.76, 0.56
        sx, sy, sz = 0.42, 0.55, 0.42
        op_lin = 0.94
    else:
        cx = 28.0 if i % 2 == 0 else -28.0
        cz = 24.0 if (i // 2) % 2 == 0 else -24.0
        x = cx + rng.uniform(-7.0, 7.0)
        z = cz + rng.uniform(-7.0, 7.0)
        y = rng.uniform(3.0, 14.0)
        r, g, b = 0.22, 0.58, 0.26
        sx, sy, sz = 0.55, 0.40, 0.55
        op_lin = 0.86

    fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
    op_logit = math.log(op_lin / (1.0 - op_lin))
    frest = [0.015 * math.sin(j + i * 0.01) for j in range(45)]
    rot_wxyz = (1.0, 0.0, 0.0, 0.0)
    rows.append((x, y, z, *fdc, *frest, op_logit, math.log(sx), math.log(sy), math.log(sz), *rot_wxyz, r, g, b, op_lin, sx, sy, sz))

hdr = (
    f"ply\nformat binary_little_endian 1.0\nelement vertex {len(rows)}\n"
    "property float x\nproperty float y\nproperty float z\n"
    "property float f_dc_0\nproperty float f_dc_1\nproperty float f_dc_2\n"
    + "".join(f"property float f_rest_{k}\n" for k in range(45))
    + "property float opacity\n"
    "property float scale_0\nproperty float scale_1\nproperty float scale_2\n"
    "property float rot_0\nproperty float rot_1\nproperty float rot_2\nproperty float rot_3\n"
    "end_header\n"
)

with open(ply_path, "wb") as fp, open(splat_path, "wb") as fs:
    fp.write(hdr.encode("ascii"))
    for row in rows:
        ply_vals = row[:59]
        r, g, b, op_lin, sx, sy, sz = row[59:]
        fp.write(struct.pack("<" + "f" * 59, *ply_vals))
        fs.write(struct.pack(
            "<ffffffBBBBBBBB",
            row[0], row[1], row[2], sx, sy, sz,
            int(r * 255), int(g * 255), int(b * 255), int(op_lin * 255),
            255, 128, 128, 128,
        ))
PY

echo "[2/3] Running build-splats across SH degrees, refine modes & input formats..."
run_splat() {
  local tag="$1"
  local inp="$2"
  shift 2
  ${TILER} build-splats \
    -i "${inp}" \
    -o "${WORK}/${tag}.sqlite" \
    --origin "2.3522,48.8566,45.0" \
    --up-axis y \
    --vertical-datum preserve \
    --leaf-zoom 18 --lod-levels 3 \
    --max-splats-per-tile 2500 \
    "$@" >/dev/null
}

run_splat "01_ply_sh0_replace"   "${PLY}"   --sh-degree 0 --refine replace
run_splat "02_ply_sh1_replace"   "${PLY}"   --sh-degree 1 --refine replace
run_splat "03_ply_sh3_replace"   "${PLY}"   --sh-degree 3 --refine replace
run_splat "04_ply_sh0_add"       "${PLY}"   --sh-degree 0 --refine add
run_splat "05_splat_sh0_replace" "${SPLAT}" --sh-degree 0 --refine replace

echo "[3/3] Results (10,000 splats across z=16..18):"
echo ""
python3 - "${WORK}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

work = sys.argv[1]
cases = [
    ("01_ply_sh0_replace",   ".ply   --sh-degree 0 --refine replace"),
    ("02_ply_sh1_replace",   ".ply   --sh-degree 1 --refine replace"),
    ("03_ply_sh3_replace",   ".ply   --sh-degree 3 --refine replace"),
    ("04_ply_sh0_add",       ".ply   --sh-degree 0 --refine add"),
    ("05_splat_sh0_replace", ".splat --sh-degree 0 --refine replace"),
]

print(f"{'Configuration':<44} | {'Tiles':>5} | {'Attrs':>5} | {'Raw GLB':>9} | {'Gzip GLB':>9} | {'SQLite':>8} | {'Refine'}")
print("-" * 106)
for tag, label in cases:
    db = os.path.join(work, f"{tag}.sqlite")
    db_b = os.path.getsize(db)
    c = sqlite3.connect(db)
    ts = json.loads(c.execute("SELECT value FROM metadata WHERE name='tileset.json'").fetchone()[0])
    blobs = [r[0] for r in c.execute("SELECT tile_data FROM tiles")]
    c.close()
    raw_tot = 0
    gz_tot = sum(len(b) for b in blobs)
    attrs = 0
    for b in blobs:
        raw = gzip.decompress(b) if b[:2] == b"\x1f\x8b" else b
        raw_tot += len(raw)
        if attrs == 0:
            jlen = struct.unpack("<I", raw[12:16])[0]
            g = json.loads(raw[20 : 20 + jlen])
            attrs = len(g["meshes"][0]["primitives"][0]["attributes"])
    refine = ts["root"].get("refine", "?")
    print(f"{label:<44} | {len(blobs):5d} | {attrs:5d} | {raw_tot/1024:7.1f} K | {gz_tot/1024:7.1f} K | {db_b/1024:6.1f} K | {refine}")
PY
