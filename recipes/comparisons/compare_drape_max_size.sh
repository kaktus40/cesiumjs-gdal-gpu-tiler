#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Zero-Download Comparison Recipe: Roof Texture Resolution (--drape-max-size)
# =============================================================================
# Builds a synthetic 120-building GeoJSON city + 2048x2048 RGB GeoTIFF ortho
# (no network downloads required) and benchmarks the same input across
#   --drape-max-size 128 | 256 | 512 | 1024 | 2048
# with identical geometry, z=14 leaf zoom, JPEG quality 72.
#
# For each variant it measures:
#   - wall-clock build time (texture reading + JPEG encoding dominance)
#   - SQLite archive size and tile count
#   - decoded roof-texture bytes and average texture dimensions/VRAM per tile
#
# Goal: pick a DRAPE_MAX_SIZE that keeps archives small and builds fast while
# still resolving the native ortho resolution of each tile. For example, at
# z=17 a tile spans ~100 m; with 15 cm BD ORTHO that is ~667 px, so values
# above 1024 px are wasted for that zoom.
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_drape_max_size"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }
command -v gdal_translate >/dev/null || { echo "Error: gdal_translate required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

GEOJSON="${WORK}/city_120_buildings.geojson"
PPM="${WORK}/ortho_2048.ppm"
ORTHO_TIF="${WORK}/ortho_2048.tif"

echo "[1/3] Generating synthetic 120-building city + 2048x2048 GeoTIFF ortho..."
python3 - "${GEOJSON}" "${PPM}" <<'PY'
import json, math, sys

geojson_path, ppm_path = sys.argv[1], sys.argv[2]
features = []
w0, s0 = 2.338, 48.848
dx, dy = 0.0015, 0.0012

for row in range(10):
    for col in range(12):
        x = w0 + col * dx
        y = s0 + row * dy
        # Mix three footprint classes so the build exercises z=12/13/14 LOD tiles:
        #   large  (~1630 m2) -> leaf-2 landmarks, medium (~610 m2) -> leaf-1,
        #   small  (~205 m2) -> leaf zoom.
        kind = (row + col) % 3
        if kind == 0:
            bw, bh = 0.00050, 0.00040
            floors = 8 + (row % 5)
        elif kind == 1:
            bw, bh = 0.00030, 0.00025
            floors = 4 + (row % 3)
        else:
            bw, bh = 0.00018, 0.00014
            floors = 2 + (row % 3)
        h = round(floors * 3.2, 2)
        ring = [[x, y], [x + bw, y], [x + bw, y + bh], [x, y + bh], [x, y]]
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

W = H = 2048
buf = bytearray(W * H * 3)
for py in range(H):
    row_base = int(70 + 60 * (py / H))
    row_block = (py // 32) % 2
    off = py * W * 3
    for px in range(W):
        col_block = (px // 32) % 2
        r = (row_base + 45 * col_block + 25 * row_block) & 0xFF
        g = (row_base + 35 * col_block) & 0xFF
        b = (row_base + 55 * ((px + py) // 64 % 2)) & 0xFF
        i = off + px * 3
        buf[i] = r
        buf[i + 1] = g
        buf[i + 2] = b

with open(ppm_path, "wb") as f:
    f.write(f"P6\n{W} {H}\n255\n".encode("ascii"))
    f.write(buf)
PY

gdal_translate -q -of GTiff -a_srs EPSG:4326 -a_ullr 2.335 48.865 2.355 48.845 "${PPM}" "${ORTHO_TIF}"
rm -f "${PPM}"

echo "[2/3] Running build3dtiles across --drape-max-size 128..2048..."
RESULTS="${WORK}/timings.tsv"
: > "${RESULTS}"

# Warm-up build: loads GDAL, the ortho mosaic, and the JPEG encoder once so the
# first timed variant is not charged with one-time initialization.
echo "  -> warm-up (discarded)"
${TILER} build3dtiles \
  -i "${GEOJSON}" \
  -o "${WORK}/drape_warmup.sqlite" \
  --no-config \
  --format sqlite \
  --buildings-only \
  --vertical-datum preserve \
  --leaf-zoom 14 --lod-levels 3 \
  --compression meshopt \
  --drape "${ORTHO_TIF}" \
  --drape-format jpeg \
  --drape-max-size 512 \
  --drape-quality 72 >/dev/null
rm -f "${WORK}/drape_warmup.sqlite"*

for SIZE in 128 256 512 1024 2048; do
  DB="${WORK}/drape_${SIZE}.sqlite"
  echo "  -> --drape-max-size ${SIZE}"
  START=$(date +%s%N)
  ${TILER} build3dtiles \
    -i "${GEOJSON}" \
    -o "${DB}" \
    --no-config \
    --format sqlite \
    --buildings-only \
    --vertical-datum preserve \
    --leaf-zoom 14 --lod-levels 3 \
    --compression meshopt \
    --drape "${ORTHO_TIF}" \
    --drape-format jpeg \
    --drape-max-size "${SIZE}" \
    --drape-quality 72 >/dev/null
  END=$(date +%s%N)
  echo -e "${SIZE}\t$(( (END - START) / 1000000 ))\t${DB}" >> "${RESULTS}"
done

echo "[3/3] Results (120 buildings, identical geometry, JPEG q=72):"
echo ""
python3 - "${RESULTS}" <<'PY'
import gzip, json, os, sqlite3, struct, sys

timings = sys.argv[1]

def jpeg_size(data):
    """Return (width, height) from a JPEG SOF marker, or (0, 0)."""
    i = 2
    n = len(data)
    while i + 9 < n:
        if data[i] != 0xFF:
            i += 1
            continue
        marker = data[i + 1]
        if marker in (0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF):
            h = struct.unpack(">H", data[i + 5 : i + 7])[0]
            w = struct.unpack(">H", data[i + 7 : i + 9])[0]
            return w, h
        if marker in (0xD8, 0xD9) or 0xD0 <= marker <= 0xD7:
            i += 2
            continue
        seg = struct.unpack(">H", data[i + 2 : i + 4])[0]
        i += 2 + seg
    return 0, 0

print(f"{'drape-max-size':>14} | {'build':>8} | {'SQLite':>9} | {'tiles':>6} | {'textured':>8} | {'texture KiB':>12} | {'avg px':>12} | {'avg VRAM MiB':>12}")
print("-" * 112)

for line in open(timings, encoding="utf-8"):
    size, ms, db = line.rstrip("\n").split("\t")
    conn = sqlite3.connect(db)
    blobs = [r[0] for r in conn.execute("SELECT tile_data FROM tiles")]
    conn.close()

    tex_bytes = 0
    tex_count = 0
    dims = []
    for blob in blobs:
        raw = gzip.decompress(blob) if blob[:2] == b"\x1f\x8b" else blob
        jlen = struct.unpack("<I", raw[12:16])[0]
        gltf = json.loads(raw[20 : 20 + jlen])
        bin_start = 20 + jlen + 8
        for img in gltf.get("images", []):
            bv = gltf["bufferViews"][img["bufferView"]]
            off = bv.get("byteOffset", 0)
            length = bv["byteLength"]
            data = raw[bin_start + off : bin_start + off + length]
            tex_bytes += length
            tex_count += 1
            w, h = jpeg_size(data)
            if w and h:
                dims.append((w, h))

    avg_px = "-"
    avg_vram = "-"
    if dims:
        avg_w = sum(w for w, _ in dims) / len(dims)
        avg_h = sum(h for _, h in dims) / len(dims)
        avg_px = f"{avg_w:.0f}x{avg_h:.0f}"
        avg_vram = f"{avg_w * avg_h * 4 / (1024 * 1024):.2f}"

    print(
        f"{int(size):>14} | {int(ms):>7} ms | {os.path.getsize(db)/1024:>7.1f} K | "
        f"{len(blobs):>6} | {tex_count:>8} | {tex_bytes/1024:>10.1f} K | {avg_px:>12} | {avg_vram:>12}"
    )

print("")
print("Interpretation: texture pixels (and GPU VRAM) scale with DRAPE_MAX_SIZE^2, while the")
print("native ortho resolution caps the useful value per zoom. Lower it until average texture")
print("pixels stop shrinking, then keep quality/size where roofs still look sharp.")
PY
