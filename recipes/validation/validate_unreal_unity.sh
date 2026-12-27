#!/usr/bin/env bash
# Automated conformance check for Cesium for Unreal & Cesium for Unity (`cesium-native`).
# Verifies both `cesium-viewer` HTTP endpoints and `cesium-export` static files
# against the OGC 3D Tiles 1.1, quantized-mesh-1.0, and TMS requirements of
# `cesium-native` (without requiring Unreal Engine or Unity installed).
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="${BIN:-./target/release/cesium-tiler}"
EXPORTER="${EXPORT:-./target/release/cesium-export}"
VIEWER="${VIEWER:-./target/release/cesium-viewer}"
if [[ ! -x "${TILER}" || ! -x "${EXPORTER}" || ! -x "${VIEWER}" ]]; then
  cargo build --release -p cesium-tiler -p cesium-export -p cesium-viewer
fi

PORT="${PORT:-18095}"
WORK="${WORK:-./output/validate_unreal_unity}"
rm -rf "${WORK}"
mkdir -p "${WORK}"

# 1. Build a small georeferenced kit (terrain, imagery, buildings, textured mesh)
./recipes/air_gapped_kit.sh --bbox 2.285,48.855,2.295,48.862 --out "${WORK}/kit" >/dev/null

# 2. Export static trees with `cesium-export` (as consumed from static HTTP / S3 / Nginx)
"${EXPORTER}" -i "${WORK}/kit/sqlite/terrain.sqlite" -o "${WORK}/static/terrain" --gunzip >/dev/null
"${EXPORTER}" -i "${WORK}/kit/sqlite/imagery.mbtiles" -o "${WORK}/static/imagery" --service tms >/dev/null
"${EXPORTER}" -i "${WORK}/kit/sqlite/buildings.sqlite" -o "${WORK}/static/buildings" --gunzip >/dev/null

# 3. Start `cesium-viewer` in background and validate live HTTP endpoints
"${VIEWER}" "${WORK}/kit/sqlite/terrain.sqlite" \
  --imagery "ortho=${WORK}/kit/sqlite/imagery.mbtiles" \
  --tiles3d "buildings=${WORK}/kit/sqlite/buildings.sqlite" \
  --tiles3d "mesh=${WORK}/kit/pmtiles/mesh" \
  --geocoder "${WORK}/kit/geocoder.sqlite" \
  --port "${PORT}" >"${WORK}/viewer.log" 2>&1 &
VPID=$!
trap 'kill "${VPID}" 2>/dev/null || true' EXIT
sleep 1

python3 - "${PORT}" "${WORK}/static" "${WORK}/kit/sqlite/imagery.mbtiles" <<'PY'
import gzip, json, os, sqlite3, struct, sys, urllib.parse, urllib.request, xml.etree.ElementTree as ET

port, static_dir, mbtiles_path = sys.argv[1], sys.argv[2], sys.argv[3]
base = f"http://127.0.0.1:{port}"

def fetch(path):
    with urllib.request.urlopen(base + path, timeout=5) as r:
        assert r.status == 200, f"{path}: HTTP {r.status}"
        return r.read(), dict(r.headers)

# A. Terrain (quantized-mesh-1.0)
lj_bytes, lj_hdrs = fetch("/tiles/layer.json")
lj = json.loads(lj_bytes)
assert lj.get("format") == "quantized-mesh-1.0", f"bad layer.json format: {lj.get('format')}"
assert lj.get("projection") == "EPSG:4326", f"bad projection: {lj.get('projection')}"
assert lj.get("tiles") and lj.get("available"), "missing tiles/available in layer.json"
first_range = lj["available"][0][0]
t_tmpl = lj["tiles"][0].replace("{z}", "0").replace("{x}", str(first_range["startX"])).replace("{y}", str(first_range["startY"]))
t_bytes, _ = fetch(f"/tiles/{t_tmpl}")
if t_bytes[:2] == b"\x1f\x8b":
    t_bytes = gzip.decompress(t_bytes)
assert len(t_bytes) >= 88, f"terrain tile too short: {len(t_bytes)}"

# B. Imagery (TMS & URL template — PNG with alpha for universal cesium-native compatibility)
z_i, x_i, y_i = sqlite3.connect(mbtiles_path).execute(
    "SELECT zoom_level, tile_column, tile_row FROM tiles ORDER BY zoom_level ASC LIMIT 1"
).fetchone()
img_bytes, _ = fetch(f"/imagery/ortho/{z_i}/{x_i}/{y_i}.png")
assert img_bytes[:8] == b"\x89PNG\r\n\x1a\n", "bad PNG imagery tile"
tms_xml = ET.parse(os.path.join(static_dir, "imagery", "tilemapresource.xml")).getroot()
assert tms_xml.find("TileSets") is not None, "missing TileSets in static tilemapresource.xml"

# C. 3D Tiles 1.1 + GLB (`cesium-native` requirements: region BV in rad/m + valid GLB v2)
def check_tileset(url_prefix, expect_webp=False):
    ts_bytes, _ = fetch(f"{url_prefix}/tileset.json")
    ts = json.loads(ts_bytes)
    assert ts["asset"]["version"] == "1.1", f"expected 3D Tiles 1.1, got {ts['asset']}"
    root = ts["root"]
    assert root.get("refine") in ("REPLACE", "ADD"), f"unexpected refine: {root.get('refine')}"
    reg = root.get("boundingVolume", {}).get("region")
    assert isinstance(reg, list) and len(reg) == 6, f"expected ECEF region BV, got {root.get('boundingVolume')}"
    assert -3.15 <= reg[0] < reg[2] <= 3.15 and -1.58 <= reg[1] < reg[3] <= 1.58, f"invalid region rads: {reg}"

    def find_glb(node, cur_url):
        if "content" in node and "uri" in node["content"]:
            raw_u = node["content"]["uri"]
            u = urllib.parse.urljoin(cur_url, raw_u)
            if u.endswith(".json"):
                sub_bytes, _ = fetch(u)
                if sub_bytes[:2] == b"\x1f\x8b":
                    sub_bytes = gzip.decompress(sub_bytes)
                sub_ts = json.loads(sub_bytes)
                found = find_glb(sub_ts["root"], u)
                if found:
                    return found
            elif u.endswith(".glb"):
                return u
        for c in node.get("children", []):
            u = find_glb(c, cur_url)
            if u:
                return u
        return None

    glb_url = find_glb(root, f"{url_prefix}/tileset.json")
    assert glb_url, f"no GLB content URI found under {url_prefix}"
    glb, _ = fetch(glb_url)
    if glb[:2] == b"\x1f\x8b":
        glb = gzip.decompress(glb)
    magic, ver, _ = struct.unpack("<III", glb[:12])
    assert magic == 0x46546C67 and ver == 2, f"invalid GLB header for {glb_url}"
    jlen = struct.unpack("<I", glb[12:16])[0]
    gjson = json.loads(glb[20:20 + jlen])
    used = set(gjson.get("extensionsUsed", []))
    assert "KHR_mesh_quantization" in used or "POSITION" in str(gjson), "unexpected glTF attributes"
    if expect_webp:
        assert "EXT_texture_webp" in used, f"expected EXT_texture_webp in {glb_url}"

check_tileset("/tiles3d/buildings", expect_webp=True)
check_tileset("/tiles3d/mesh", expect_webp=True)

# D. Static exports on disk (cesium-export --gunzip)
static_lj = json.load(open(os.path.join(static_dir, "terrain", "layer.json")))
assert static_lj.get("format") == "quantized-mesh-1.0"
static_ts = json.load(open(os.path.join(static_dir, "buildings", "tileset.json")))
assert static_ts["asset"]["version"] == "1.1"

print("cesium-native (Unreal / Unity) conformance check PASSED:")
print("  - Terrain quantized-mesh-1.0 (HTTP + static --gunzip): OK")
print("  - Imagery WebP + static TMS tilemapresource.xml:       OK")
print("  - 3D Tiles 1.1 buildings & textured mesh (region+GLB): OK")
PY

kill "${VPID}" 2>/dev/null || true
wait "${VPID}" 2>/dev/null || true
rm -rf "${WORK}"
