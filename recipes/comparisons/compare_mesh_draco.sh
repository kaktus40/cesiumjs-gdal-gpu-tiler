#!/usr/bin/env bash
# Zero-download side-by-side comparison: build-mesh with `--compression none`,
# `--compression meshopt`, and `--compression draco` (pure-Rust `--features draco`),
# reporting GLB/tileset sizes and validating with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/output/compare_draco"
OBJ="$OUT/torus_grid.obj"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Generating synthetic high-poly OBJ mesh ($OBJ) ==="
python3 - <<'PY' "$OBJ"
import math, sys
obj_path = sys.argv[1]
nu, nv = 40, 24
R, r = 18.0, 5.0
with open(obj_path, "w") as f:
    for i in range(nu):
        u = 2.0 * math.pi * i / nu
        for j in range(nv):
            v = 2.0 * math.pi * j / nv
            x = (R + r * math.cos(v)) * math.cos(u)
            y = r * math.sin(v) + 12.0
            z = (R + r * math.cos(v)) * math.sin(u)
            f.write(f"v {x:.4f} {y:.4f} {z:.4f}\n")
    for i in range(nu):
        ni = (i + 1) % nu
        for j in range(nv):
            nj = (j + 1) % nv
            a = i * nv + j + 1
            b = ni * nv + j + 1
            c = ni * nv + nj + 1
            d = i * nv + nj + 1
            f.write(f"f {a} {b} {c}\nf {a} {c} {d}\n")
print(f"Wrote {nu*nv} vertices, {2*nu*nv} triangles -> {obj_path}")
PY

for mode in none meshopt draco; do
    echo "=== 2. Building 3D Tiles 1.1 (--compression $mode) ==="
    cargo run --manifest-path "$ROOT/Cargo.toml" --release --features draco --bin cesium-tiler -- \
        build-mesh -i "$OBJ" -o "$OUT/tiles_$mode" \
        --origin 2.2945,48.8584,35.0 --compression "$mode"
done

echo "=== 3. Side-by-side size comparison (none vs meshopt vs draco) ==="
du -sb "$OUT/tiles_none" "$OUT/tiles_meshopt" "$OUT/tiles_draco"

echo "=== 4. Strict cesium-native validation ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$OUT/tiles_none" "$OUT/tiles_meshopt" "$OUT/tiles_draco" --strict-native
