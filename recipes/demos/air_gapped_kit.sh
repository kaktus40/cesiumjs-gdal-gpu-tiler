#!/usr/bin/env bash
# Complete Zero-ion Air-Gapped Kit:
#   Builds Terrain (quantized-mesh-1.0), Orthoimagery (WebP MBTiles),
#   3D Buildings (3D Tiles 1.1), Textured Photogrammetric Mesh (build-mesh --atlas),
#   Point Cloud (build-pointcloud), Gaussian Splats (build-splats), and an
#   Offline Geocoder (SQLite FTS5 + R*Tree) for any geographic bounding box.
#
# Usage:
#   ./recipes/air_gapped_kit.sh [--bbox W,S,E,N] [--fetch] [--check] [--serve] [--out DIR] [--port N]
#
# By default, runs 100% offline with synthetic data generated over the requested
# bbox (default: Paris 2.285,48.855,2.295,48.862). Pass --fetch to attempt
# downloading real data for the bbox from IGN Geoplateforme (France) or
# OpenStreetMap Overpass (worldwide), with automatic synthetic fallback per layer
# whenever offline or outside coverage.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

BBOX="2.285,48.855,2.295,48.862"
FETCH=0
CHECK=0
SERVE=0
OUT="./output/air_gapped_kit"
PORT="${PORT:-8080}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bbox) BBOX="$2"; shift 2 ;;
    --fetch) FETCH=1; shift ;;
    --check) CHECK=1; shift ;;
    --serve) SERVE=1; shift ;;
    --out) OUT="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,16p' "$0"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

TILER="${BIN:-./target/release/cesium-tiler}"
EXPORTER="${EXPORT:-./target/release/cesium-export}"
VIEWER="${VIEWER:-./target/release/cesium-viewer}"
if [[ ! -x "${TILER}" || ! -x "${EXPORTER}" || ! -x "${VIEWER}" ]]; then
  cargo build --release -p cesium-tiler -p cesium-export -p cesium-viewer
fi

IFS=',' read -r WEST SOUTH EAST NORTH <<< "${BBOX}"
CENTER_LON="$(awk "BEGIN{printf \"%.6f\", (${WEST}+${EAST})/2.0}")"
CENTER_LAT="$(awk "BEGIN{printf \"%.6f\", (${SOUTH}+${NORTH})/2.0}")"
IN_FRANCE="$(awk "BEGIN{print (${WEST}>=-5.5 && ${EAST}<=10.0 && ${SOUTH}>=41.0 && ${NORTH}<=51.5) ? 1 : 0}")"

rm -rf "${OUT}"
mkdir -p "${OUT}/raw" "${OUT}/sqlite" "${OUT}/pmtiles"

echo "=== Air-Gapped Kit | bbox=${WEST},${SOUTH},${EAST},${NORTH} | fetch=${FETCH} ==="

# ---------------------------------------------------------------------------
# 1. Terrain (DEM -> quantized-mesh-1.0)
# ---------------------------------------------------------------------------
DEM_TIF="${OUT}/raw/dem.tif"
if [[ "${FETCH}" -eq 1 && "${IN_FRANCE}" -eq 1 ]] && command -v curl >/dev/null 2>&1; then
  echo "[1/7] Fetching IGN WMS-R DEM for bbox..."
  WMS_DEM_URL="https://data.geopf.fr/wms-r/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS=ELEVATION.ELEVATIONGRIDCOVERAGE.HIGHRES&STYLES=&CRS=EPSG:4326&BBOX=${SOUTH},${WEST},${NORTH},${EAST}&WIDTH=1024&HEIGHT=1024&FORMAT=image/geotiff"
  if ! curl -fsSL --max-time 25 "${WMS_DEM_URL}" -o "${DEM_TIF}" || [[ ! -s "${DEM_TIF}" ]] || ! head -c 4 "${DEM_TIF}" | grep -qE '^(II\*|MM\*)'; then
    rm -f "${DEM_TIF}"
  fi
fi
if [[ ! -s "${DEM_TIF}" ]]; then
  echo "[1/7] Generating synthetic DEM for bbox..."
  "${TILER}" generate-test-dem -o "${DEM_TIF}" \
    --west "${WEST}" --south "${SOUTH}" --east "${EAST}" --north "${NORTH}" \
    --width 257 --height 257 >/dev/null
fi
"${TILER}" build -i "${DEM_TIF}" -o "${OUT}/sqlite/terrain.sqlite" --no-config \
  --min-zoom 0 --max-error 1.0 >/dev/null
"${EXPORTER}" -i "${OUT}/sqlite/terrain.sqlite" -o "${OUT}/pmtiles" \
  --to-pmtiles "${OUT}/pmtiles/terrain.pmtiles" --unpack-meta-json >/dev/null

# Sample ground orthometric elevation (m) at bbox center so every synthetic
# layer aligns with the terrain once `--vertical-datum wgs84` adds the geoid.
GROUND_Z="35.0"
if command -v gdallocationinfo >/dev/null 2>&1; then
  SAMPLED_Z="$(gdallocationinfo -valonly -wgs84 "${DEM_TIF}" "${CENTER_LON}" "${CENTER_LAT}" 2>/dev/null | head -n 1 | tr -d '[:space:]' || true)"
  if [[ "${SAMPLED_Z}" =~ ^-?[0-9]+(\.[0-9]+)?$ ]]; then
    GROUND_Z="${SAMPLED_Z}"
  fi
fi

# ---------------------------------------------------------------------------
# 2. Orthoimagery (GeoTIFF -> WebP MBTiles)
# ---------------------------------------------------------------------------
ORTHO_TIF="${OUT}/raw/ortho.tif"
if [[ "${FETCH}" -eq 1 && "${IN_FRANCE}" -eq 1 ]] && command -v curl >/dev/null 2>&1; then
  echo "[2/7] Fetching IGN WMS Orthoimagery for bbox..."
  WMS_URL="https://data.geopf.fr/wms-r/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS=ORTHOIMAGERY.ORTHOPHOTOS&STYLES=&CRS=EPSG:4326&BBOX=${SOUTH},${WEST},${NORTH},${EAST}&WIDTH=2048&HEIGHT=2048&FORMAT=image/geotiff"
  if ! curl -fsSL --max-time 25 "${WMS_URL}" -o "${ORTHO_TIF}" || [[ ! -s "${ORTHO_TIF}" ]] || ! head -c 4 "${ORTHO_TIF}" | grep -qE '^(II\*|MM\*)'; then
    rm -f "${ORTHO_TIF}"
  fi
fi
if [[ ! -s "${ORTHO_TIF}" ]]; then
  echo "[2/7] Generating synthetic EPSG:4326 Ortho GeoTIFF for bbox..."
  python3 - "${ORTHO_TIF}" "${WEST}" "${SOUTH}" "${EAST}" "${NORTH}" <<'PY'
import struct, sys

out_path = sys.argv[1]
w, s, e, n = map(float, sys.argv[2:6])
width, height = 256, 256

pixels = bytearray(width * height * 3)
for y in range(height):
    for x in range(width):
        idx = (y * width + x) * 3
        grid = ((x // 32 + y // 32) % 2) * 35
        pixels[idx] = min(255, 70 + grid + (x * 110) // width)
        pixels[idx + 1] = min(255, 110 + grid + (y * 90) // height)
        pixels[idx + 2] = min(255, 65 + grid)

# Minimal valid little-endian GeoTIFF (EPSG:4326)
strip_offset = 8
ifd_offset = strip_offset + len(pixels)
if (ifd_offset % 2) != 0:
    pixels.append(0)
    ifd_offset += 1

px_scale = ((e - w) / width, (n - s) / height, 0.0)
tiepoint = (0.0, 0.0, 0.0, w, n, 0.0)
geo_keys = (1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326)

extras_offset = ifd_offset + 2 + 12 * 12 + 4
bps_off = extras_offset
scale_off = bps_off + 6
tie_off = scale_off + 24
gkey_off = tie_off + 48

entries = [
    (256, 4, 1, width),
    (257, 4, 1, height),
    (258, 3, 3, bps_off),
    (259, 3, 1, 1),
    (262, 3, 1, 2),
    (273, 4, 1, strip_offset),
    (277, 3, 1, 3),
    (278, 4, 1, height),
    (279, 4, 1, width * height * 3),
    (33550, 12, 3, scale_off),
    (33922, 12, 6, tie_off),
    (34735, 3, len(geo_keys), gkey_off),
]

with open(out_path, "wb") as f:
    f.write(struct.pack("<2sHI", b"II", 42, ifd_offset))
    f.write(pixels)
    f.write(struct.pack("<H", len(entries)))
    for tag, typ, cnt, val in entries:
        f.write(struct.pack("<HHII", tag, typ, cnt, val))
    f.write(struct.pack("<I", 0))
    f.write(struct.pack("<HHH", 8, 8, 8))
    f.write(struct.pack("<ddd", *px_scale))
    f.write(struct.pack("<dddddd", *tiepoint))
    f.write(struct.pack(f"<{len(geo_keys)}H", *geo_keys))
PY
fi
"${TILER}" build-imagery -i "${ORTHO_TIF}" -o "${OUT}/sqlite/imagery.mbtiles" \
  --no-config --tile-format png >/dev/null

# Keep only zoom levels that actually have tiles in imagery.mbtiles so
# CesiumTileMapServiceRasterOverlay never requests missing zoom 0/1 tiles.
python3 - "${OUT}/sqlite/imagery.mbtiles" <<'PY'
import re, sqlite3, sys

db = sys.argv[1]
conn = sqlite3.connect(db)
min_z, max_z = conn.execute("SELECT MIN(zoom_level), MAX(zoom_level) FROM tiles").fetchone()
if min_z is not None and max_z is not None:
    row = conn.execute("SELECT value FROM metadata WHERE name='tilemapresource.xml'").fetchone()
    if row and row[0]:
        xml = re.sub(
            r'\s*<TileSet\s+[^>]*order="(\d+)"[^>]*/?>',
            lambda m: m.group(0) if min_z <= int(m.group(1)) <= max_z else "",
            row[0],
        )
        conn.execute("UPDATE metadata SET value=? WHERE name='tilemapresource.xml'", (xml,))
        conn.execute("UPDATE metadata SET value=? WHERE name='minzoom'", (str(min_z),))
        conn.commit()
conn.close()
PY

"${EXPORTER}" -i "${OUT}/sqlite/imagery.mbtiles" -o "${OUT}/pmtiles" \
  --to-pmtiles "${OUT}/pmtiles/imagery.pmtiles" >/dev/null

# Align 3D buildings leaf zoom with the imagery pyramid's maximum zoom
IMAGERY_MAX_Z="$(python3 - "${OUT}/sqlite/imagery.mbtiles" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
z = c.execute("SELECT COALESCE(MAX(zoom_level), 18) FROM tiles").fetchone()[0]
print(int(z))
PY
)"
echo "    Imagery max zoom: z=${IMAGERY_MAX_Z}"

# ---------------------------------------------------------------------------
# 3. 3D Buildings (GeoJSON -> OGC 3D Tiles 1.1)
# ---------------------------------------------------------------------------
BLDG_JSON="${OUT}/raw/buildings.geojson"
if [[ "${FETCH}" -eq 1 && "${IN_FRANCE}" -eq 1 ]] && command -v curl >/dev/null 2>&1; then
  echo "[3/7] Fetching IGN WFS BDTOPO buildings & BAN addresses for bbox..."
  WFS_URL="https://data.geopf.fr/wfs/ows?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=BDTOPO_V3:batiment&OUTPUTFORMAT=application/json&SRSNAME=CRS:84&BBOX=${WEST},${SOUTH},${EAST},${NORTH},CRS:84&COUNT=300"
  if ! curl -fsSL --max-time 25 "${WFS_URL}" -o "${BLDG_JSON}" || ! python3 -c "import json,sys; d=json.load(open(sys.argv[1])); sys.exit(0 if len(d.get('features',[]))>0 else 1)" "${BLDG_JSON}" 2>/dev/null; then
    rm -f "${BLDG_JSON}"
  fi
  BAN_JSON="${OUT}/raw/addresses.geojson"
  BAN_URL="https://data.geopf.fr/wfs/ows?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=BAN.DATA.GOUV:ban&OUTPUTFORMAT=application/json&SRSNAME=CRS:84&BBOX=${WEST},${SOUTH},${EAST},${NORTH},CRS:84&COUNT=1000"
  if ! curl -fsSL --max-time 25 "${BAN_URL}" -o "${BAN_JSON}" || ! python3 -c "import json,sys; d=json.load(open(sys.argv[1])); sys.exit(0 if len(d.get('features',[]))>0 else 1)" "${BAN_JSON}" 2>/dev/null; then
    rm -f "${BAN_JSON}"
  fi
fi
write_synthetic_buildings() {
  python3 - "$1" "${WEST}" "${SOUTH}" "${EAST}" "${NORTH}" <<'PY'
import json, sys

out_path = sys.argv[1]
w, s, e, n = map(float, sys.argv[2:6])
dx, dy = (e - w), (n - s)
features = []
for i in range(4):
    for j in range(4):
        x0 = w + dx * (0.15 + i * 0.18)
        y0 = s + dy * (0.15 + j * 0.18)
        x1 = x0 + dx * 0.08
        y1 = y0 + dy * 0.08
        features.append({
            "type": "Feature",
            "properties": {"hauteur": 12.0 + ((i + j) % 4) * 6.0},
            "geometry": {
                "type": "Polygon",
                "coordinates": [[[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]]],
            },
        })
with open(out_path, "w") as f:
    json.dump({"type": "FeatureCollection", "features": features}, f)
PY
}
if [[ ! -s "${BLDG_JSON}" ]]; then
  echo "[3/7] Generating synthetic 3D buildings GeoJSON for bbox..."
  write_synthetic_buildings "${BLDG_JSON}"
elif [[ -s "${OUT}/raw/addresses.geojson" ]]; then
  echo "[3/7] Enriching French buildings with nearest BAN addresses..."
  python3 - "${BLDG_JSON}" "${OUT}/raw/addresses.geojson" <<'PY'
import json, math, sys

bldg_path, ban_path = sys.argv[1], sys.argv[2]
bldgs = json.load(open(bldg_path))
ban = json.load(open(ban_path))

addrs = []
for f in ban.get("features", []):
    p = f.get("properties") or {}
    g = f.get("geometry") or {}
    coords = g.get("coordinates")
    if not coords or len(coords) < 2:
        continue
    num = str(p.get("numero") or "").strip()
    rep = str(p.get("rep") or "").strip()
    voie = str(p.get("nom_voie") or "").strip()
    cp = str(p.get("code_postal") or "").strip()
    commune = str(p.get("nom_commune") or "").strip()
    head = f"{num}{(' ' + rep) if rep else ''} {voie}".strip()
    label = f"{head}, {cp} {commune}".strip(" ,")
    if label:
        addrs.append((float(coords[0]), float(coords[1]), label, cp, commune))

def ring_centroid(ring):
    if not ring:
        return None
    sx = sum(pt[0] for pt in ring)
    sy = sum(pt[1] for pt in ring)
    return (sx / len(ring), sy / len(ring))

matched = 0
max_d2 = 0.0005 ** 2  # ~50 m
for f in bldgs.get("features", []):
    g = f.get("geometry") or {}
    t = g.get("type")
    c = None
    if t == "Polygon" and g.get("coordinates"):
        c = ring_centroid(g["coordinates"][0])
    elif t == "MultiPolygon" and g.get("coordinates") and g["coordinates"][0]:
        c = ring_centroid(g["coordinates"][0][0])
    if not c or not addrs:
        continue
    cx, cy = c
    best = None
    best_d2 = max_d2
    for ax, ay, label, cp, commune in addrs:
        d2 = (ax - cx) ** 2 + (ay - cy) ** 2
        if d2 < best_d2:
            best_d2 = d2
            best = (label, cp, commune)
    if best:
        props = f.setdefault("properties", {})
        props["adresse"] = best[0]
        if best[1]:
            props["code_postal"] = best[1]
        if best[2]:
            props["commune"] = best[2]
        matched += 1

with open(bldg_path, "w") as out:
    json.dump(bldgs, out)
print(f"    Matched {matched}/{len(bldgs.get('features', []))} buildings with BAN addresses.")
PY
fi
if ! "${TILER}" build3dtiles -i "${BLDG_JSON}" -o "${OUT}/sqlite/buildings.sqlite" \
  --no-config --bbox "${BBOX}" --dem "${DEM_TIF}" \
  --drape "${ORTHO_TIF}" --drape-format webp --drape-max-size 2048 \
  --leaf-zoom "${IMAGERY_MAX_Z}" --lod-levels 2 --vertical-datum wgs84 >/dev/null; then
  echo "[3/7] Fetched buildings failed to tile; falling back to synthetic buildings..."
  write_synthetic_buildings "${BLDG_JSON}"
  "${TILER}" build3dtiles -i "${BLDG_JSON}" -o "${OUT}/sqlite/buildings.sqlite" \
    --no-config --bbox "${BBOX}" --dem "${DEM_TIF}" \
    --drape "${ORTHO_TIF}" --drape-format webp --drape-max-size 2048 \
    --leaf-zoom "${IMAGERY_MAX_Z}" --lod-levels 2 --vertical-datum wgs84 >/dev/null
fi
"${EXPORTER}" -i "${OUT}/sqlite/buildings.sqlite" -o "${OUT}/pmtiles" \
  --to-pmtiles "${OUT}/pmtiles/buildings.pmtiles" --unpack-meta-json >/dev/null

# ---------------------------------------------------------------------------
# 4. Photogrammetric Textured Mesh (OBJ + MTL + texture -> build-mesh --atlas)
# ---------------------------------------------------------------------------
echo "[4/7] Building georeferenced textured photogrammetric mesh..."
python3 - "${OUT}/raw" <<'PY'
import os, sys

raw = sys.argv[1]
ppm = bytearray(b"P6\n64 64\n255\n")
for y in range(64):
    for x in range(64):
        ppm.extend((80 + (x * 2) % 160, 120 + (y * 2) % 120, 180))
with open(os.path.join(raw, "mesh_tex.ppm"), "wb") as f:
    f.write(ppm)
with open(os.path.join(raw, "mesh.mtl"), "w") as f:
    f.write("newmtl roof\nKd 1 1 1\nmap_Kd mesh_tex.ppm\n")
with open(os.path.join(raw, "mesh.obj"), "w") as f:
    f.write("mtllib mesh.mtl\nusemtl roof\n")
    f.write("v -15 0 -15\nv 15 0 -15\nv 15 0 15\nv -15 0 15\nv 0 22 0\n")
    f.write("vt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nvt 0.5 0.5\n")
    f.write("f 1/1 2/2 5/5\nf 2/2 3/3 5/5\nf 3/3 4/4 5/5\nf 4/4 1/1 5/5\n")
PY
"${TILER}" build-mesh -i "${OUT}/raw/mesh.obj" -o "${OUT}/sqlite/mesh.sqlite" \
  --format sqlite --atlas --atlas-format webp --origin "${CENTER_LON},${CENTER_LAT},${GROUND_Z}" \
  --up-axis y --vertical-datum wgs84 --max-tris-per-node 4 >/dev/null
"${EXPORTER}" -i "${OUT}/sqlite/mesh.sqlite" -o "${OUT}/pmtiles/mesh" >/dev/null

# ---------------------------------------------------------------------------
# 5. LiDAR Point Cloud (LAS -> build-pointcloud)
# ---------------------------------------------------------------------------
echo "[5/7] Building LiDAR point cloud 3D Tiles..."
python3 - "${OUT}/raw/cloud.las" "${WEST}" "${SOUTH}" "${EAST}" "${NORTH}" "${GROUND_Z}" <<'PY'
import math, struct, sys

las_path = sys.argv[1]
w, s, e, n, base_z = map(float, sys.argv[2:7])
pts = []
sx, sy, sz = 1e-7, 1e-7, 0.01
min_x = min_y = min_z = 1e9
max_x = max_y = max_z = -1e9
for gy in range(40):
    for gx in range(40):
        lon = w + (e - w) * (0.2 + 0.6 * gx / 39.0)
        lat = s + (n - s) * (0.2 + 0.6 * gy / 39.0)
        z = base_z + 12.0 + 10.0 * math.sin(gx * 0.25) * math.cos(gy * 0.25)
        min_x, max_x = min(min_x, lon), max(max_x, lon)
        min_y, max_y = min(min_y, lat), max(max_y, lat)
        min_z, max_z = min(min_z, z), max(max_z, z)
        pts.append((int(round(lon / sx)), int(round(lat / sy)), int(round(z / sz)),
                    1200, 0, 5, 0, 0, 1, 20000, 48000, 26000))
hdr = bytearray(227)
hdr[0:4] = b"LASF"; hdr[24] = 1; hdr[25] = 2
struct.pack_into("<HII", hdr, 94, 227, 227, 0)
hdr[104] = 2
struct.pack_into("<HI", hdr, 105, 26, len(pts))
struct.pack_into("<ddd", hdr, 131, sx, sy, sz)
struct.pack_into("<ddd", hdr, 155, 0.0, 0.0, 0.0)
struct.pack_into("<dddddd", hdr, 179, max_x, min_x, max_y, min_y, max_z, min_z)
with open(las_path, "wb") as f:
    f.write(hdr)
    for p in pts:
        f.write(struct.pack("<iiiHBbBBHHHH", *p))
PY
"${TILER}" build-pointcloud -i "${OUT}/raw/cloud.las" -o "${OUT}/sqlite/pointcloud.sqlite" \
  --no-config --source-srs EPSG:4326 --vertical-datum wgs84 \
  --leaf-zoom 15 --lod-levels 2 >/dev/null
"${EXPORTER}" -i "${OUT}/sqlite/pointcloud.sqlite" -o "${OUT}/pmtiles" \
  --to-pmtiles "${OUT}/pmtiles/pointcloud.pmtiles" --unpack-meta-json >/dev/null

# ---------------------------------------------------------------------------
# 6. 3D Gaussian Splats (PLY -> build-splats)
# ---------------------------------------------------------------------------
echo "[6/7] Building 3D Gaussian Splats 3D Tiles..."
python3 - "${OUT}/raw/splats.ply" <<'PY'
import math, random, struct, sys

rng = random.Random(42)
splats = []
c0 = 0.28209479177387814
for _ in range(400):
    x, z = rng.uniform(-12.0, 12.0), rng.uniform(-12.0, 12.0)
    y = rng.uniform(0.0, 6.0)
    r, g, b = rng.uniform(0.3, 0.9), rng.uniform(0.4, 0.9), rng.uniform(0.2, 0.8)
    fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
    splats.append((x, y, z, *fdc, math.log(1.0 / 0.2), math.log(0.4), math.log(0.2), math.log(0.4), 1.0, 0.0, 0.0, 0.0))
hdr = (
    f"ply\nformat binary_little_endian 1.0\nelement vertex {len(splats)}\n"
    "property float x\nproperty float y\nproperty float z\n"
    "property float f_dc_0\nproperty float f_dc_1\nproperty float f_dc_2\n"
    "property float opacity\nproperty float scale_0\nproperty float scale_1\nproperty float scale_2\n"
    "property float rot_0\nproperty float rot_1\nproperty float rot_2\nproperty float rot_3\n"
    "end_header\n"
)
with open(sys.argv[1], "wb") as f:
    f.write(hdr.encode("ascii"))
    for s in splats:
        f.write(struct.pack("<" + "f" * len(s), *s))
PY
"${TILER}" build-splats -i "${OUT}/raw/splats.ply" -o "${OUT}/sqlite/splats.sqlite" \
  --origin "${CENTER_LON},${CENTER_LAT},${GROUND_Z}" --up-axis y --vertical-datum wgs84 \
  --leaf-zoom 15 --lod-levels 2 --sh-degree 0 --refine replace >/dev/null
"${EXPORTER}" -i "${OUT}/sqlite/splats.sqlite" -o "${OUT}/pmtiles" \
  --to-pmtiles "${OUT}/pmtiles/splats.pmtiles" --unpack-meta-json >/dev/null

# ---------------------------------------------------------------------------
# 7. Offline Geocoder (SQLite FTS5 + R*Tree)
# ---------------------------------------------------------------------------
echo "[7/7] Building offline FTS5 + R*Tree geocoder database..."
python3 - "${OUT}/geocoder.sqlite" "${WEST}" "${SOUTH}" "${EAST}" "${NORTH}" "${CENTER_LON}" "${CENTER_LAT}" "${OUT}/raw/addresses.geojson" <<'PY'
import json, os, sqlite3, sys

db_path = sys.argv[1]
w, s, e, n, clon, clat = map(float, sys.argv[2:8])
ban_path = sys.argv[8]
rows = []
if os.path.exists(ban_path):
    ban = json.load(open(ban_path))
    for idx, f in enumerate(ban.get("features", []), start=1):
        p = f.get("properties") or {}
        coords = (f.get("geometry") or {}).get("coordinates") or []
        if len(coords) < 2:
            continue
        num = str(p.get("numero") or "").strip()
        rep = str(p.get("rep") or "").strip()
        voie = str(p.get("nom_voie") or "").strip()
        cp = str(p.get("code_postal") or "").strip()
        commune = str(p.get("nom_commune") or "").strip()
        hn = f"{num}{(' ' + rep) if rep else ''}".strip()
        label = f"{hn} {voie}, {cp} {commune}".strip(" ,")
        if label:
            rows.append((idx, label, hn, voie, cp, commune, float(coords[0]), float(coords[1])))

if not rows:
    rows = [
        (1, "Air-Gapped Kit Center Landmark", "1", "Center Avenue", "00000", "AirGap", clon, clat),
        (2, "Air-Gapped Kit South-West Gate", "2", "South-West Road", "00000", "AirGap", w + (e - w) * 0.2, s + (n - s) * 0.2),
        (3, "Air-Gapped Kit North-East Tower", "3", "North-East Street", "00000", "AirGap", w + (e - w) * 0.8, s + (n - s) * 0.8),
    ]
conn = sqlite3.connect(db_path)
conn.executescript(
    f"""
    CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
    INSERT INTO metadata VALUES ('format', 'cesium-geocoder'), ('count', '{len(rows)}');
    CREATE TABLE addresses (
      id INTEGER PRIMARY KEY, label TEXT NOT NULL, housenumber TEXT,
      street TEXT, postcode TEXT, city TEXT, lon REAL NOT NULL, lat REAL NOT NULL
    );
    """
)
conn.executemany("INSERT INTO addresses VALUES (?,?,?,?,?,?,?,?)", rows)
conn.executescript(
    """
    CREATE VIRTUAL TABLE addresses_fts USING fts5(
      label, content='addresses', content_rowid='id',
      tokenize='unicode61 remove_diacritics 2'
    );
    INSERT INTO addresses_fts(addresses_fts) VALUES('rebuild');
    CREATE VIRTUAL TABLE addresses_rtree USING rtree(id, min_lon, max_lon, min_lat, max_lat);
    INSERT INTO addresses_rtree SELECT id, lon, lon, lat, lat FROM addresses;
    """
)
conn.commit()
conn.close()
PY

VIEWER_ARGS=(
  "${OUT}/sqlite/terrain.sqlite"
  --imagery "ortho=${OUT}/sqlite/imagery.mbtiles"
  --tiles3d "buildings=${OUT}/sqlite/buildings.sqlite"
  --tiles3d "mesh=${OUT}/pmtiles/mesh"
  --tiles3d "pointcloud=${OUT}/sqlite/pointcloud.sqlite"
  --tiles3d "splats=${OUT}/sqlite/splats.sqlite"
  --geocoder "${OUT}/geocoder.sqlite"
  --port "${PORT}"
)

if [[ "${CHECK}" -eq 1 ]]; then
  echo "Verifying offline cesium-viewer endpoints on port ${PORT}..."
  "${VIEWER}" "${VIEWER_ARGS[@]}" >"${OUT}/viewer.log" 2>&1 &
  VPID=$!
  trap 'kill "${VPID}" 2>/dev/null || true' EXIT
  sleep 1
  python3 - "${PORT}" "${OUT}/geocoder.sqlite" <<'PY'
import json, sqlite3, sys, urllib.parse, urllib.request

port, gdb = sys.argv[1], sys.argv[2]
first_label = sqlite3.connect(gdb).execute("SELECT label FROM addresses LIMIT 1").fetchone()[0]
q = urllib.parse.quote(first_label.split()[0])
base = f"http://127.0.0.1:{port}"
checks = [
    "/tiles/layer.json",
    "/tiles3d/buildings/tileset.json",
    "/tiles3d/mesh/tileset.json",
    "/tiles3d/pointcloud/tileset.json",
    "/tiles3d/splats/tileset.json",
    f"/api/geocode?q={q}",
]
for path in checks:
    with urllib.request.urlopen(base + path, timeout=5) as resp:
        assert resp.status == 200, f"{path} returned {resp.status}"
        body = resp.read()
        assert len(body) > 0, f"{path} empty"
        if path.startswith("/api/geocode"):
            data = json.loads(body)
            assert len(data) >= 1, "geocoder returned no hits"
print("All 6 air-gapped endpoints returned HTTP 200 OK.")
PY
  kill "${VPID}" 2>/dev/null || true
  wait "${VPID}" 2>/dev/null || true
fi

echo ""
echo "Complete Air-Gapped Kit ready in ${OUT}"
echo "  PMTiles v3 archives : ${OUT}/pmtiles/*.pmtiles (+ unpacked metadata + mesh/)"
ls -lh "${OUT}/pmtiles/"*.pmtiles
echo "Serve via cesium-viewer (with offline geocoder):"
echo "  ${VIEWER} ${VIEWER_ARGS[*]}"

if [[ "${SERVE}" -eq 1 ]]; then
  exec "${VIEWER}" "${VIEWER_ARGS[@]}"
fi
