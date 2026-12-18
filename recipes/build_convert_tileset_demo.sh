#!/usr/bin/env bash
# End-to-end runnable recipe: build an implicit 3D Tiles 1.1 Gaussian splat
# pyramid (`--implicit-tiling`), materialize it into an explicit `tileset.json`
# hierarchy via `cesium-tiler convert-tileset --copy-assets`, and audit both
# glTF extensions and `EXT_structural_metadata` with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/output/convert_tileset_demo"
IMP_DIR="$OUT/implicit_splats"
EXP_DIR="$OUT/explicit_splats"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Ensuring SPZ v3 input exists and tiling with --implicit-tiling ==="
"$ROOT/recipes/splats/build_spz_input_demo.sh" >/dev/null
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build-splats -i "$ROOT/output/spz_input_demo/paris_arch.spz" -o "$IMP_DIR" --format dir \
    --origin 2.2945,48.8584,35.0 --sh-degree 1 --spz-only --implicit-tiling

echo "=== 2. Converting implicit -> explicit (cesium-tiler convert-tileset --copy-assets) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    convert-tileset -i "$IMP_DIR" -o "$EXP_DIR" --copy-assets

echo "=== 3. Strict cesium-native validation + metadata/extension audit ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$EXP_DIR" "$ROOT/output/gpkg_demo/tiles3d_gpkg" --strict-native
