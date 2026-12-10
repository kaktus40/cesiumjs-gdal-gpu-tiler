#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: 3D Tiles 1.1 Compression & Roof Draping
# =============================================================================
# Builds a synthetic 400-building GeoJSON city + 512x512 RGB GeoTIFF orthophoto
# (no network downloads required) and benchmarks identical inputs across:
#   1. --compression none          (raw IEEE-754 f32 + u32 indices)
#   2. --compression quantize      (KHR_mesh_quantization + u16 indices, default)
#   3. --compression meshopt       (KHR_mesh_quantization + EXT_meshopt_compression)
#   4. --drape + --drape-format jpeg --compression meshopt
#   5. --drape + --drape-format webp --compression meshopt (EXT_texture_webp)
#   6. --drape + --drape-format ktx2 --compression meshopt (if toktx/basisu present)
#
# Also compares `cesium-export --to-pmtiles` WITHOUT vs WITH `--unpack-meta-json`.
# =============================================================================

TILER="./target/release/cesium-tiler"
EXPORT="./target/release/cesium-export"
VIEWER="./target/release/cesium-viewer"
WORK="./output/compare_3dtiles"

if [[ ! -x "${TILER}" || ! -x "${EXPORT}" ]]; then
  echo "[build] Building release binaries (cesium-tiler + cesium-export)..."
  cargo build --release -p cesium-tiler -p cesium-export
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }
command -v gdal_translate >/dev/null || { echo "Error: gdal_translate required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}/pm_raw" "${WORK}/pm_unpacked"

GEOJSON="${WORK}/city_400_buildings.geojson"
PPM="${WORK}/ortho_512.ppm"
ORTHO_TIF="${WORK}/ortho_512.tif"

echo "[1/4] Generating synthetic 400-building city GeoJSON + 512x512 GeoTIFF ortho..."
python3 - "${GEOJSON}" "${PPM}" <<'PY'
import json, math, sys

geojson_path, ppm_path = sys.argv[1], sys.argv[2]
features = []
w0, s0 = 2.340, 48.840
dx, dy = 0.0014, 0.0010

for row in range(20):
    for col in range(20):
        x = w0 + col * dx
        y = s0 + row * dy
        bw = 0.00085 + 0.00025 * ((row + col) % 3) / 2.0
        bh = 0.00062 + 0.00020 * ((row * 3 + col) % 3) / 2.0
        floors = 2 + ((row * 7 + col * 5) % 10)
        h = round(floors * 3.2 + ((row + col) % 4) * 1.1, 2)
        if (row + col) % 5 == 0:
            # L-shaped courtyard-like footprint (8 vertices) for richer mesh geometry
            ring = [
                [x, y],
                [x + bw, y],
                [x + bw, y + bh * 0.45],
                [x + bw * 0.55, y + bh * 0.45],
                [x + bw * 0.55, y + bh],
                [x, y + bh],
                [x, y],
            ]
        else:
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
                "usage": "Residential" if floors <= 6 else "Commercial",
                "nature": "Building",
                "height": h,
                "ground_elevation": 35.0 + 0.3 * row + 0.2 * col,
                "levels": floors,
                "wall_material": "Stone" if col % 2 == 0 else "Concrete",
                "roof_material": "Zinc" if row % 2 == 0 else "Tile",
                "year": str(1900 + ((row * 11 + col * 7) % 120)),
            },
            "geometry": {"type": "Polygon", "coordinates": [ring]},
        })

with open(geojson_path, "w", encoding="utf-8") as f:
    json.dump({"type": "FeatureCollection", "features": features}, f)

W = H = 512
buf = bytearray(W * H * 3)
for py in range(H):
    for px in range(W):
        idx = (py * W + px) * 3
        tile = ((px // 16) + (py // 16)) % 2
        r = int(110 + 70 * math.sin(px * 0.06) + 35 * tile) & 0xFF
        g = int(105 + 55 * math.cos(py * 0.05) + 25 * tile) & 0xFF
        b = int(95 + 50 * math.sin((px + py) * 0.04)) & 0xFF
        buf[idx : idx + 3] = bytes((max(20, min(240, r)), max(20, min(240, g)), max(20, min(240, b))))

with open(ppm_path, "wb") as f:
    f.write(f"P6\n{W} {H}\n255\n".encode("ascii"))
    f.write(buf)
PY

gdal_translate -q -of GTiff -a_srs EPSG:4326 -a_ullr 2.338 48.862 2.372 48.838 "${PPM}" "${ORTHO_TIF}"
rm -f "${PPM}"

echo "[2/4] Running build3dtiles across compression & drape-format variants..."
run_variant() {
  local name="$1"
  shift
  local db="${WORK}/${name}.sqlite"
  ${TILER} build3dtiles \
    -i "${GEOJSON}" \
    -o "${db}" \
    --no-config \
    --format sqlite \
    --buildings-only \
    --vertical-datum preserve \
    "$@" >/dev/null
}

run_variant "01_none"          --compression none
run_variant "02_quantize"      --compression quantize
run_variant "03_meshopt"       --compression meshopt
run_variant "04_drape_jpeg"    --compression meshopt --drape "${ORTHO_TIF}" --drape-format jpeg --drape-max-size 512 --drape-quality 78
run_variant "05_drape_webp"    --compression meshopt --drape "${ORTHO_TIF}" --drape-format webp --drape-max-size 512 --drape-quality 78

HAS_KTX2=0
if command -v toktx >/dev/null 2>&1 || command -v basisu >/dev/null 2>&1; then
  HAS_KTX2=1
  run_variant "06_drape_ktx2" --compression meshopt --drape "${ORTHO_TIF}" --drape-format ktx2 --drape-max-size 512 --drape-quality 78
fi

echo "[3/4] Comparing cesium-export --to-pmtiles WITHOUT vs WITH --unpack-meta-json..."
${EXPORT} -i "${WORK}/03_meshopt.sqlite" -o "${WORK}/pm_raw" \
  --to-pmtiles "${WORK}/pm_raw/city.pmtiles" --shards 2 --no-db-copy >/dev/null
${EXPORT} -i "${WORK}/03_meshopt.sqlite" -o "${WORK}/pm_unpacked" \
  --to-pmtiles "${WORK}/pm_unpacked/city.pmtiles" --shards 2 --unpack-meta-json --no-db-copy >/dev/null

echo "[4/4] Results (400 buildings, identical input geometry):"
echo ""
python3 - "${WORK}" "${HAS_KTX2}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

work, has_ktx2 = sys.argv[1], int(sys.argv[2])
variants = [
    ("01_none",       "--compression none (f32 + u32)"),
    ("02_quantize",   "--compression quantize (KHR_mesh_quantization)"),
    ("03_meshopt",    "--compression meshopt (+EXT_meshopt_compression)"),
    ("04_drape_jpeg", "--compression meshopt --drape-format jpeg"),
    ("05_drape_webp", "--compression meshopt --drape-format webp"),
]
if has_ktx2:
    variants.append(("06_drape_ktx2", "--compression meshopt --drape-format ktx2"))

rows = []
base_raw_glb = None
for fname, label in variants:
    db = os.path.join(work, f"{fname}.sqlite")
    db_bytes = os.path.getsize(db)
    conn = sqlite3.connect(db)
    blobs = [r[0] for r in conn.execute("SELECT tile_data FROM tiles")]
    conn.close()
    gz_total = sum(len(b) for b in blobs)
    raw_total = 0
    reqs = set()
    mimes = set()
    for b in blobs:
        raw = gzip.decompress(b) if b[:2] == b"\x1f\x8b" else b
        raw_total += len(raw)
        jlen = struct.unpack("<I", raw[12:16])[0]
        g = json.loads(raw[20 : 20 + jlen])
        reqs.update(g.get("extensionsRequired", []))
        for img in g.get("images", []):
            mimes.add(img.get("mimeType", ""))
    if base_raw_glb is None:
        base_raw_glb = raw_total
    rows.append((label, db_bytes, raw_total, gz_total, sorted(reqs), sorted(mimes)))

print(f"{'Variant':<52} | {'Raw GLB':>10} | {'Gzip GLB':>10} | {'SQLite':>9} | {'vs none':>8} | {'extensionsRequired'}")
print("-" * 130)
for label, db_b, raw_b, gz_b, reqs, mimes in rows:
    pct = 100.0 * (raw_b - base_raw_glb) / base_raw_glb
    pct_s = "baseline" if abs(pct) < 1e-9 else f"{pct:+.1f}%"
    ext_s = ", ".join(reqs) if reqs else "(none)"
    if mimes:
        ext_s += f" [{','.join(mimes)}]"
    print(f"{label:<52} | {raw_b/1024:8.1f} K | {gz_b/1024:8.1f} K | {db_b/1024:7.1f} K | {pct_s:>8} | {ext_s}")
PY

echo ""
if (( HAS_KTX2 == 0 )); then
  echo "Note: toktx/basisu not found on PATH -> skipped 06_drape_ktx2 (install KTX-Software for VRAM-compressed KTX2)."
fi
echo "PMTiles WITHOUT --unpack-meta-json:"
ls -1 "${WORK}/pm_raw"
echo "PMTiles WITH --unpack-meta-json (plain JSON ready for GitHub Pages / S3 / Nginx):"
ls -1 "${WORK}/pm_unpacked" "${WORK}/pm_unpacked/city_meta"
echo "Manifest excerpt (${WORK}/pm_unpacked/city.shards.json):"
grep -E 'meta_sqlite|meta_dir|tileset_json' "${WORK}/pm_unpacked/city.shards.json" || true
echo ""
echo "Preview textured meshopt output in CesiumJS:"
echo "  ${TILER} generate-test-dem -o ${WORK}/dem.tif --west 2.33 --south 48.83 --east 2.38 --north 48.87"
echo "  ${TILER} build -i ${WORK}/dem.tif -o ${WORK}/terrain.sqlite --no-config --max-zoom 14"
echo "  ${VIEWER} ${WORK}/terrain.sqlite --tiles3d webp=${WORK}/05_drape_webp.sqlite --port 8080"
