#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: --min-root-children Drives the Zoom Level
# =============================================================================
# Builds a synthetic 400-building GeoJSON city over a ~22 km x 22 km extent and
# benchmarks three identical inputs:
#   1. default                    (--leaf-zoom 14, no root-children constraint)
#   2. --min-root-children 200    (builder raises leaf_zoom until the extent
#                                  yields >= 200 external sub-tilesets)
#   3. --leaf-zoom 18             (explicit reference zoom that satisfies 200)
#
# The script prints, for each variant: the resolved leaf zoom written in the
# SQLite `metadata` table, the number of root `tileset.json` children, the tile
# count, and the archive size, so the "with vs without" effect is measurable.
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_min_root_children"

if [[ ! -x "${TILER}" ]] || ! "${TILER}" build3dtiles --help 2>/dev/null | grep -q -- "--min-root-children"; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || {
  echo "Error: python3 required" >&2
  exit 1
}

rm -rf "${WORK}"
mkdir -p "${WORK}"

GEOJSON="${WORK}/city_400_buildings.geojson"

echo "[1/3] Generating synthetic 400-building city GeoJSON (~22 km x 22 km)..."
python3 - "${GEOJSON}" <<'PY'
import json, sys

geojson_path = sys.argv[1]
features = []
w0, s0 = 2.24, 48.74
dx, dy = 0.0100, 0.0100  # ~740 m x 1110 m spacing -> ~0.19 deg x 0.19 deg extent

for row in range(20):
    for col in range(20):
        x = w0 + col * dx
        y = s0 + row * dy
        bw = 0.0012
        bh = 0.0009
        floors = 2 + ((row * 7 + col * 5) % 10)
        h = round(floors * 3.2, 2)
        ring = [
            [x, y],
            [x + bw, y],
            [x + bw, y + bh],
            [x, y + bh],
            [x, y],
        ]
        features.append({
            "type": "Feature",
            "properties": {
                "usage": "Residential",
                "nature": "Building",
                "height": h,
                "ground_elevation": 35.0,
                "levels": floors,
            },
            "geometry": {"type": "Polygon", "coordinates": [ring]},
        })

with open(geojson_path, "w", encoding="utf-8") as f:
    json.dump({"type": "FeatureCollection", "features": features}, f)
PY

echo "[2/3] Running build3dtiles WITH vs WITHOUT --min-root-children..."

run_variant() {
  local name="$1"
  shift
  ${TILER} build3dtiles \
    -i "${GEOJSON}" \
    -o "${WORK}/${name}.sqlite" \
    --no-config \
    --format sqlite \
    --buildings-only \
    --vertical-datum preserve \
    "$@" >/dev/null
}

run_variant "01_default"
run_variant "02_min_root_children_200" --min-root-children 200
run_variant "03_explicit_leaf_zoom_18" --leaf-zoom 18

echo "[3/3] Results (400 buildings, identical input geometry):"
echo ""
python3 - "${WORK}" <<'PY'
import json, os, sqlite3, sys

work = sys.argv[1]
variants = [
    ("01_default", "default (--leaf-zoom 14, no constraint)"),
    ("02_min_root_children_200", "--min-root-children 200 (auto zoom)"),
    ("03_explicit_leaf_zoom_18", "--leaf-zoom 18 (explicit reference)"),
]

print(f"{'Variant':<44} | {'Leaf zoom':>9} | {'Root children':>13} | {'Tiles':>7} | {'SQLite':>10}")
print("-" * 100)
for fname, label in variants:
    db = os.path.join(work, f"{fname}.sqlite")
    conn = sqlite3.connect(db)
    meta = dict(conn.execute("SELECT name, value FROM metadata"))
    tiles = conn.execute("SELECT COUNT(*) FROM tiles").fetchone()[0]
    conn.close()
    leaf_zoom = int(meta["maxzoom"])
    tileset = json.loads(meta["tileset.json"])
    root_children = len(tileset["root"].get("children", []))
    print(
        f"{label:<44} | {leaf_zoom:>9} | {root_children:>13} | {tiles:>7} | "
        f"{os.path.getsize(db) / 1024:>8.1f} K"
    )

print("")
print("Interpretation: --min-root-children evaluates the vector extent first, then raises")
print("leaf_zoom (never lowers it) until the estimated external sub-tileset count reaches")
print("the target. The default build keeps the configured zoom and produces too few root")
print("children for stable orthophoto draping; the constrained build matches the explicit")
print("--leaf-zoom 18 reference.")
PY

echo ""
echo "Preview either archive in CesiumJS:"
echo "  ./target/release/cesium-viewer ${WORK}/02_min_root_children_200.sqlite --tiles3d ${WORK}/02_min_root_children_200.sqlite --port 8080"
