#!/usr/bin/env bash
# End-to-end runnable recipe: build an implicit 3D Tiles 1.1 terrain pyramid
# (`--terrain-format 3dtiles --implicit-tiling`), materialize it into an explicit
# `tileset.json` hierarchy via `cesium-tiler convert-tileset --copy-assets`, and
# audit glTF extensions + `EXT_structural_metadata` with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/output/convert_tileset_demo"
DEM="$OUT/test_dem.tif"
QM="$OUT/terrain_qm.sqlite"
IMP_DIR="$OUT/implicit_terrain"
EXP_DIR="$OUT/explicit_terrain"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Generating synthetic DEM and building terrain_qm.sqlite + --terrain-format 3dtiles --implicit-tiling ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    generate-test-dem -o "$DEM" --width 256 --height 256

cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build -i "$DEM" -o "$QM" --format sqlite --min-zoom 0 --max-zoom 12

cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build -i "$DEM" -o "$IMP_DIR" --format dir --terrain-format 3dtiles \
    --min-zoom 10 --max-zoom 12 --implicit-tiling

echo "=== 2. Converting implicit -> explicit (cesium-tiler convert-tileset --copy-assets) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    convert-tileset -i "$IMP_DIR" -o "$EXP_DIR" --copy-assets

echo "=== 3. Strict cesium-native validation + metadata/extension audit ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$EXP_DIR" "$ROOT/output/gpkg_demo/tiles3d_gpkg" --strict-native
