#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: --min-importance filtering on Gaussian splats
# =============================================================================
# Generates a 10,000-splat scene mixing high-importance Gaussians (large,
# opaque) with low-importance ones (tiny, faint) and compares
# `cesium-tiler build-splats` with:
#   1. --min-importance 0.0  (keep everything)
#   2. --min-importance 0.1  (prune low-importance splats)
# Prints measured differences: input splats kept, tile count, archive size.
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_splats_min_importance"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

PLY="${WORK}/mixed_10k.ply"

echo "[1/3] Generating 10,000-splat scene with mixed importance..."
python3 - "${PLY}" <<'PY'
import math, random, struct, sys

ply_path = sys.argv[1]
rng = random.Random(2024)
c0 = 0.28209479177387814
rows = []

# 70% high-importance splats (large, opaque), 30% low-importance (tiny, faint).
for i in range(10000):
    if i < 7000:
        x = rng.uniform(-40.0, 40.0)
        z = rng.uniform(-40.0, 40.0)
        y = 0.5 + 0.4 * math.sin(x * 0.08)
        r, g, b = 0.72, 0.68, 0.62
        sx, sy, sz = 0.60, 0.50, 0.60
        op_lin = 0.92
    else:
        x = rng.uniform(-40.0, 40.0)
        z = rng.uniform(-40.0, 40.0)
        y = rng.uniform(0.0, 2.0)
        r, g, b = 0.40, 0.45, 0.35
        sx, sy, sz = 0.05, 0.04, 0.05
        op_lin = 0.05

    fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
    op_logit = math.log(op_lin / (1.0 - op_lin))
    frest = [0.0 for _ in range(45)]
    rot_wxyz = (1.0, 0.0, 0.0, 0.0)
    rows.append((x, y, z, *fdc, *frest, op_logit, math.log(sx), math.log(sy), math.log(sz), *rot_wxyz))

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

with open(ply_path, "wb") as fp:
    fp.write(hdr.encode("ascii"))
    for row in rows:
        fp.write(struct.pack("<" + "f" * 59, *row))
PY

run_splat() {
  local tag="$1"
  shift
  ${TILER} build-splats \
    -i "${PLY}" \
    -o "${WORK}/${tag}.sqlite" \
    --origin "2.3522,48.8566,45.0" \
    --up-axis y \
    --vertical-datum preserve \
    --leaf-zoom 18 --lod-levels 3 \
    --max-splats-per-tile 2500 \
    "$@" >"${WORK}/${tag}.log" 2>&1
}

echo "[2/3] Running build-splats with and without --min-importance..."
run_splat "01_keep_all"      --sh-degree 0 --refine replace --min-importance 0.0
run_splat "02_prune_low"    --sh-degree 0 --refine replace --min-importance 0.1

echo "[3/3] Results (10,000 splats, 70% high / 30% low importance):"
echo ""
python3 - "${WORK}" <<'PY'
import json, os, re, sqlite3, sys

work = sys.argv[1]
cases = [
    ("01_keep_all",   "--min-importance 0.0 (keep all)"),
    ("02_prune_low",  "--min-importance 0.1 (prune low)"),
]

print(f"{'Configuration':<34} | {'Splats':>7} | {'Tiles':>5} | {'SQLite':>8}")
print("-" * 62)
for tag, label in cases:
    db = os.path.join(work, f"{tag}.sqlite")
    db_b = os.path.getsize(db)
    log = open(os.path.join(work, f"{tag}.log")).read()
    m = re.search(r": (\d+) splats from", log)
    splats = int(m.group(1)) if m else 0
    c = sqlite3.connect(db)
    blobs = [r[0] for r in c.execute("SELECT tile_data FROM tiles")]
    c.close()
    print(f"{label:<34} | {splats:7d} | {len(blobs):5d} | {db_b/1024:6.1f} K")
PY