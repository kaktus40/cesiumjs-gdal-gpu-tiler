#!/usr/bin/env bash
# End-to-end runnable recipe: ingest a real gzip-compressed NGSP SPZ v3 file
# with `cesium-tiler build-splats`, compare hybrid vs `--spz-only` GLB output
# sizes, and validate with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/output/spz_input_demo"
SPZ_IN="$OUT/paris_arch.spz"
OUT_HYBRID="$OUT/tiles_hybrid"
OUT_SPZ_ONLY="$OUT/tiles_spz_only"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Generating synthetic gzip NGSP SPZ v3 input ($SPZ_IN) ==="
python3 - <<'PY' "$SPZ_IN"
import gzip, math, struct, sys

out_path = sys.argv[1]
n = 256
sh_degree = 1
frac_bits = 12
scale_factor = 1 << frac_bits

# Header: magic "NGSP", version=3, numPoints=n, shDegree=1, fractionalBits=12, flags=0, reserved=0
header = struct.pack("<4sIIBBBB", b"NGSP", 3, n, sh_degree, frac_bits, 0, 0)
pos_buf = bytearray()
alpha_buf = bytearray()
color_buf = bytearray()
scale_buf = bytearray()
rot_buf = bytearray()
sh_buf = bytearray()

for i in range(n):
    t = (i / max(n - 1, 1)) * math.pi
    x = 12.0 * math.cos(t)
    y = 0.5 * math.sin(i * 0.3)
    z = 12.0 * math.sin(t)
    for v in (x, y, z):
        fixed = int(round(v * scale_factor))
        pos_buf.extend(struct.pack("<i", fixed)[:3])
    alpha_buf.append(230)
    color_buf.extend((210, 175, 130))
    scale_buf.extend((145, 145, 145))
    # Identity quaternion in SPZ v3 smallest-three: largest idx = 3 (w=1), remaining = (0,0,0) -> (512,512,512)
    packed = (3 << 30) | (512 << 20) | (512 << 10) | 512
    rot_buf.extend(struct.pack("<I", packed))
    # SH degree 1 = 3 RGB coefficients (9 bytes)
    sh_buf.extend((128, 128, 128) * 3)

raw = header + pos_buf + alpha_buf + color_buf + scale_buf + rot_buf + sh_buf
with gzip.open(out_path, "wb") as f:
    f.write(raw)
print(f"Wrote {out_path} ({len(raw)} B raw -> {len(open(out_path,'rb').read())} B gzip)")
PY

echo "=== 2. Building 3D Tiles 1.1 (hybrid POINTS fallback + SPZ v3) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build-splats -i "$SPZ_IN" -o "$OUT_HYBRID" --format dir \
    --origin 2.2945,48.8584,35.0 --sh-degree 1

echo "=== 3. Building 3D Tiles 1.1 (--spz-only compact) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build-splats -i "$SPZ_IN" -o "$OUT_SPZ_ONLY" --format dir \
    --origin 2.2945,48.8584,35.0 --sh-degree 1 --spz-only

echo "=== 4. Side-by-side size comparison (hybrid vs --spz-only) ==="
du -sh "$OUT_HYBRID" "$OUT_SPZ_ONLY"

echo "=== 5. Strict cesium-native validation (including SPZ bufferView check) ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$OUT_HYBRID" "$OUT_SPZ_ONLY" --strict-native
