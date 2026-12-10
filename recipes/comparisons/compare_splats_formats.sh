#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# ============================================================================
# Zero-Download Comparison Recipe: .ply vs .splat vs .spz (Phase‑2 formats)
# ============================================================================
# Generates a single synthetic 10 000‑splat scene and runs
# `cesium-tiler build-splats` for each input format (.ply, .splat, .spz)
# with identical options, then reports tile counts, SQLite sizes and
# relative archive footprints.
#
# Output:
#   output/compare_splats_formats/  – one SQLite per format.
# =============================================================================

TILER="./target/release/cesium-tiler"
WORK="./output/compare_splats_formats"

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi

command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

rm -rf "${WORK}"
mkdir -p "${WORK}"

# ---- generate a single 10 000‑splat scene in three formats --------------------
PLY="${WORK}/monument_10k.ply"
SPLAT="${WORK}/monument_10k.splat"
SPZ="${WORK}/monument_10k.spz"

python3 recipes/generate_splats_scene.py "${PLY}" "${SPLAT}" "${SPZ}"

echo "[2/4] Running build-splats for each format with identical options..."
# common build-splats options
${TILER} build-splats -i "${PLY}" -o "${WORK}/monolith_ply.sqlite" --origin "2.3522,48.8566,45.0" --up-axis y --vertical-datum preserve --leaf-zoom 16 --lod-levels 3 --max-splats-per-tile 500 --sh-degree 0 --refine replace >/dev/null
${TILER} build-splats -i "${SPLAT}" -o "${WORK}/monolith_splat.sqlite" --origin "2.3522,48.8566,45.0" --up-axis y --vertical-datum preserve --leaf-zoom 16 --lod-levels 3 --max-splats-per-tile 500 --sh-degree 0 --refine replace >/dev/null
${TILER} build-splats -i "${SPZ}" -o "${WORK}/monolith_spz.sqlite" --origin "2.3522,48.8566,45.0" --up-axis y --vertical-datum preserve --leaf-zoom 16 --lod-levels 3 --max-splats-per-tile 500 --sh-degree 0 --refine replace >/dev/null

echo "[3/4] Collecting metrics..."
python3 - "${WORK}" <<'PY2'
import sys, os, sqlite3, gzip, json, struct

work = sys.argv[1]
cases = [
    ("monolith_ply",   ".ply   --sh-degree 0 --refine replace"),
    ("monolith_splat", ".splat --sh-degree 0 --refine replace"),
    ("monolith_spz",   ".spz   --sh-degree 0 --refine replace"),
]

print("'Format':<10} | {'Tiles':>5} | {'Attrs':>5} | {'SQLite':>8} | {'Raw GLB':>9} | {'Gzip GLB':>9}")
print("-" * 92)
for tag, label in cases:
    db = os.path.join(work, f"{tag}.sqlite")
    sz = os.path.getsize(db)
    c = sqlite3.connect(db)
    # read metadata tile count and attributes
    try:
        # 3D Tiles 1.1: count tiles from tile_data rows in SQLite
        rows_blobs = c.execute("SELECT tile_data FROM tiles").fetchall()
        n_tiles = len(rows_blobs)
        # count attributes from first GLB tile in SQLite
        attrs = 0
        if rows_blobs:
            b = rows_blobs[0][0]
            raw = gzip.decompress(b) if (isinstance(b, (bytes, bytearray)) and b[:2] == b"\x1f\x8b") else b
            jlen = struct.unpack("<I", raw[12:16])[0]
            glb_json = json.loads(raw[20:20+jlen])
            prim = glb_json["meshes"][0]["primitives"][0]
            attrs = len(prim.get("attributes", {}))
    except Exception as e:
        n_tiles = 0
        attrs = 0
        print(f"  WARNING for {tag}: {e}")
    c.close()

    # approximate raw GLB size by summing tile_data and decompressing if gzip
    db_conn = sqlite3.connect(db)
    rows_blobs = db_conn.execute("SELECT tile_data FROM tiles").fetchall()
    db_conn.close()
    raw_tot = 0
    gz_tot = 0
    for (b,) in rows_blobs:
        if isinstance(b, (bytes, bytearray)) and b[:2] == b"\x1f\x8b":  # gzip
            dec = gzip.decompress(b)
            gz_tot += len(b)
            raw_tot += len(dec)
        else:
            raw_tot += len(b)
            gz_tot += len(b)
    print(f"{label:<10} | {n_tiles:5d} | {attrs:5d} | {sz/1024:7.1f} K | {raw_tot/1024:7.1f} K | {gz_tot/1024:7.1f} k")

PY2

echo "[4/4] Done. Review the table above to see how .ply, .splat and .spz compare"
echo "in terms of tile count, attribute count and archive size after build-splats."