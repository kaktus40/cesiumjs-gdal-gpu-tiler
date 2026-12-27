#!/usr/bin/env bash
# End-to-end runnable recipe: combine heterogeneous 3D Tiles 1.1 tilesets
# (CityGML buildings + IFC BIM pavilion + SPZ v3 Gaussian splats) into one
# self-contained master tileset via `cesium-tiler combine-tilesets --copy-assets`,
# and validate with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/output/combine_demo"
COMBINED="$OUT/combined_tileset"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Ensuring CityGML, IFC (adjacent), and Instances child tilesets exist ==="
"$ROOT/recipes/build_citygml_demo.sh" >/dev/null
"$ROOT/recipes/build_ifc_demo.sh" >/dev/null
"$ROOT/recipes/build_instances_demo.sh" >/dev/null
# Place the IFC pavilion 40m east of the CityGML building so both are clearly visible side-by-side
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build-ifc -i "$ROOT/output/ifc_demo/pavilion.ifc" -o "$OUT/ifc_adjacent" \
    --origin 2.2906,48.8581,78.0 --leaf-zoom 17 >/dev/null

echo "=== 2. Combining mesh/instanced tilesets (--copy-assets) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    combine-tilesets \
    -i "citygml=$ROOT/output/citygml_demo/citygml_3dtiles" \
       "ifc=$OUT/ifc_adjacent" \
       "instances=$ROOT/output/instances_demo/trees_3dtiles" \
    -o "$COMBINED" --refine add --copy-assets

echo "=== 3. Master tileset.json ==="
cat "$COMBINED/tileset.json"

echo "=== 4. Strict cesium-native validation ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$COMBINED" --strict-native
