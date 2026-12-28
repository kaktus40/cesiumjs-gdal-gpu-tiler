#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# Side-by-Side Comparison: Flat Centroid Extrusion vs 2.5D CDT Terrain Draping
# (`--drape-step 30` with isotropic Fibonacci + d²z curvature pruning + spade)
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="${TILER:-./target/release/cesium-tiler}"
if [[ ! -x "${TILER}" ]]; then
  cargo build --release --bin cesium-tiler --offline
fi

WORK="./output/compare_drape_step"
rm -rf "${WORK}"
mkdir -p "${WORK}"

# 1. Generate synthetic steep V-valley DEM (140 m floor -> 440 m ridges around Berlou)
python3 - <<'PY'
cols, rows = 100, 100
west, south, east, north = 2.940, 43.485, 2.965, 43.510
cell = (east - west) / cols
with open("./output/compare_drape_step/valley_dem.asc", "w") as f:
    f.write(f"ncols {cols}\nnrows {rows}\nxllcorner {west}\nyllcorner {south}\ncellsize {cell}\nnodata_value -9999\n")
    for r in range(rows):
        row_vals = [f"{140.0 + 300.0 * abs(c - 50) / 50.0:.2f}" for c in range(cols)]
        f.write(" ".join(row_vals) + "\n")
with open("./output/compare_drape_step/valley_dem.prj", "w") as f:
    f.write('GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]')
PY

# 2. Write a synthetic 400m x 400m forest polygon spanning the steep slope
cat > "${WORK}/zone_de_vegetation.geojson" <<'EOF'
{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "nature": "Forêt de feuillus" },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[
          [2.9495, 43.4952],
          [2.9545, 43.4952],
          [2.9545, 43.4988],
          [2.9495, 43.4988],
          [2.9495, 43.4952]
        ]]
      }
    }
  ]
}
EOF

# 3. Build WITHOUT --drape-step (flat centroid extrusion)
"${TILER}" build3dtiles \
  -i "${WORK}/zone_de_vegetation.geojson" \
  -o "${WORK}/flat_centroid.sqlite" \
  --format sqlite \
  --dem "${WORK}/valley_dem.asc" \
  --vertical-datum preserve \
  --leaf-zoom 14 \
  --lod-levels 1 \
  --compression meshopt

# 4. Build WITH --drape-step 30 (2.5D CDT + Fibonacci + d²z curvature pruning)
"${TILER}" build3dtiles \
  -i "${WORK}/zone_de_vegetation.geojson" \
  -o "${WORK}/draped_cdt.sqlite" \
  --format sqlite \
  --dem "${WORK}/valley_dem.asc" \
  --drape-step 30 \
  --drape-max-dz 2.0 \
  --drape-curvature 0.5 \
  --vertical-datum preserve \
  --leaf-zoom 14 \
  --lod-levels 1 \
  --compression meshopt

echo ""
echo "=== Comparison Summary ==="
ls -lh "${WORK}/flat_centroid.sqlite" "${WORK}/draped_cdt.sqlite"
echo "Done. Inspect outputs under ${WORK}"
