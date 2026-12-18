#!/usr/bin/env bash
# Regenerate the GitHub Pages demo under demo/ (Paris Seine / Eiffel Tower window).
#
# Committed subset (~79 MiB total):
#   - quantized-mesh terrain z0..8                  (work/ign_demo/output/terrain.sqlite)
#   - IGN ORTHO HR 15 cm WebP, z<=17, Paris window  (work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles)
#   - IGN BD TOPO buildings (batiment), z<=17       (work/pmtiles_demo/D075/batiment.fgb, clipped
#                                                    below; the four solid Eiffel Tower volumes are
#                                                    excluded because the tower is rendered by the
#                                                    dedicated SPZ2 splat layer instead)
#   - IGN LiDAR HD RGB point cloud, full leaves z<=16 (work/ign_demo/output/pointcloud.sqlite)
#   - SPZ2 Gaussian splats, full leaves z<=16       (work/ign_demo/output/splats.sqlite)
#   - dedicated Eiffel Tower SPZ2 splats, z<=17     (adjacent IGN LiDAR tile LHD_0648-6863,
#                                                    cropped on the tower footprint, see below)
#
# Why the tower needs its own layer: the source LiDAR tile used by
# recipes/demos/ign_full_pipeline/run.sh (LHD_0647-6863, Lambert-93
# 647000..648000 E) stops ~230 m west of the Eiffel Tower (648235 E), so the
# general point cloud / splats archives contain no tower returns at all. The
# adjacent tile LHD_0648-6863 (648000..649000 E, downloaded from the IGN
# Geoplateforme and colorized with the IGN ortho like the 0647 tile) covers
# the tower; a small dedicated splat built from its returns on the tower
# footprint (step-2 decimation) renders the lattice in SPZ2 at z17 leaves.
#
# Usage:
#   ./recipes/demos/ign_full_pipeline/run.sh   # build the source .sqlite archives first (optional if present)
#   ./recipes/build_pages_demo.sh
#
# Requires: $CESIUM_EXPORT and $CESIUM_TILER (defaults ./target/release/cesium-export
# and ./target/release/cesium-tiler), ogr2ogr (GDAL CLI, BD TOPO clip), pdal + curl
# (adjacent tile download/colorization + tower crop), python3 (imagery extraction and
# recipes/demos/ign_full_pipeline/las_to_splat_ply.py).
set -euo pipefail
cd "$(dirname "$0")/.."

V060_ONLY=0
if [ "${1:-}" = "--v060-only" ]; then
  V060_ONLY=1
fi

CESIUM_EXPORT="${CESIUM_EXPORT:-./target/release/cesium-export}"
CESIUM_TILER="${CESIUM_TILER:-./target/release/cesium-tiler}"
SRC_DIR="${SRC_DIR:-work/ign_demo/output}"
TERRAIN_SRC="${TERRAIN_SRC:-work/pmtiles_demo/D075/terrain_1m_z18.sqlite}"
HR_SRC="${HR_SRC:-work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles}"
BATI_SRC="${BATI_SRC:-work/pmtiles_demo/D075/batiment.fgb/batiment.fgb}"
TOWER_RGB="${TOWER_RGB:-input/ign_lidar_hd/LHD_0648-6863_rgb.laz}"
SPLAT_PY="recipes/demos/ign_full_pipeline/las_to_splat_ply.py"
OUT_DIR="demo/data"

if [ ! -x "$CESIUM_TILER" ]; then
  echo "error: $CESIUM_TILER not found/executable. Build it first:" >&2
  echo "  cargo build --release -p cesium-tiler" >&2
  exit 1
fi

if [ "$V060_ONLY" -eq 0 ]; then
if [ ! -x "$CESIUM_EXPORT" ]; then
  echo "error: $CESIUM_EXPORT not found/executable. Build it first:" >&2
  echo "  cargo build --release -p cesium-export" >&2
  exit 1
fi
command -v ogr2ogr >/dev/null 2>&1 || { echo "error: ogr2ogr (GDAL CLI) is required for the BD TOPO clip." >&2; exit 1; }
command -v pdal >/dev/null 2>&1 || { echo "error: pdal is required for the adjacent-tile colorization and tower crop." >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "error: curl is required to download the adjacent IGN LiDAR tile." >&2; exit 1; }
[ -f "$SPLAT_PY" ] || { echo "error: $SPLAT_PY missing (splat PLY converter from the IGN full-pipeline recipe)." >&2; exit 1; }
for f in terrain.sqlite pointcloud.sqlite splats.sqlite; do
  if [ ! -f "$SRC_DIR/$f" ]; then
    echo "error: $SRC_DIR/$f missing. Generate the sample archives first:" >&2
    echo "  ./recipes/demos/ign_full_pipeline/run.sh" >&2
    exit 1
  fi
done
if [ ! -f "$HR_SRC" ]; then
  echo "error: $HR_SRC missing (IGN ORTHO HR 15 cm Paris mbtiles)." >&2
  echo "Build it with recipes/terrain/build_pmtiles_dept_demo.sh (dept 75) or set HR_SRC." >&2
  exit 1
fi
if [ ! -f "$BATI_SRC" ]; then
  echo "error: $BATI_SRC missing (IGN BD TOPO 'batiment' FlatGeoBuf for Paris D075)." >&2
  echo "Build it with recipes/terrain/build_pmtiles_dept_demo.sh (dept 75) or set BATI_SRC." >&2
  exit 1
fi

# Adjacent LiDAR tile east of the source tile (covers the Eiffel Tower):
# download the raw COPC from the IGN Geoplateforme if needed, then colorize
# it with the IGN ortho exactly like recipes/terrain/build_ign_lidar_hd_demo.sh
# colorizes the 0647 tile (true RGB baked into the LAS).
if [ ! -s "$TOWER_RGB" ]; then
  TOWER_FULL="${TOWER_RGB%_rgb.laz}_full.copc.laz"
  TOWER_FULL_URL="https://data.geopf.fr/telechargement/download/LiDARHD-NUALID/NUALHD_1-0__LAZ_LAMB93_KE_2025-06-06/LHD_FXX_0648_6863_PTS_LAMB93_IGN69.copc.laz"
  if [ ! -s "$TOWER_FULL" ]; then
    echo "Downloading adjacent IGN LiDAR HD tile LHD_0648-6863 (covers the Eiffel Tower)..."
    curl -fSL -o "$TOWER_FULL" "$TOWER_FULL_URL"
  fi
  ORTHO_TIF="/tmp/ortho_0648.tif"
  if [ ! -s "$ORTHO_TIF" ]; then
    curl -fSL -o "${ORTHO_TIF}.part" "https://data.geopf.fr/wms-r?SERVICE=WMS&VERSION=1.3.0&EXCEPTIONS=text/xml&REQUEST=GetMap&LAYERS=HR.ORTHOIMAGERY.ORTHOPHOTOS&FORMAT=image/geotiff&STYLES=&CRS=EPSG:2154&BBOX=648000,6862000,649000,6863000&WIDTH=2000&HEIGHT=2000"
    mv "${ORTHO_TIF}.part" "$ORTHO_TIF"
  fi
  cat > /tmp/pages_demo_tower_colorize.json <<EOF
{"pipeline":[
 {"type":"readers.las","filename":"$TOWER_FULL"},
 {"type":"filters.colorization","raster":"$ORTHO_TIF","dimensions":"Red:1:256.0, Green:2:256.0, Blue:3:256.0"},
 {"type":"writers.las","filename":"$TOWER_RGB","minor_version":4,"dataformat_id":7,"compression":"laszip","forward":"scale,offset"}
]}
EOF
  echo "Colorizing adjacent tile with IGN ortho -> $TOWER_RGB..."
  pdal pipeline /tmp/pages_demo_tower_colorize.json
fi

rm -rf "$OUT_DIR/terrain_mnt" "$OUT_DIR/terrain.pmtiles" "$OUT_DIR/buildings" "$OUT_DIR/lidar" "$OUT_DIR/splats" "$OUT_DIR/tower_splats" "$OUT_DIR/imagery_hr"
mkdir -p "$OUT_DIR"

echo "Extracting z=0..17 Paris demo terrain window from $TERRAIN_SRC -> $OUT_DIR/terrain.pmtiles..."
python3 - <<PYEOF
import json, math, pathlib, sqlite3
src = sqlite3.connect("file:$TERRAIN_SRC?mode=ro", uri=True)
dst_path = pathlib.Path("/tmp/pages_demo_terrain_win.sqlite")
if dst_path.exists(): dst_path.unlink()
dst = sqlite3.connect(dst_path)
dst.execute("CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT)")
dst.execute("CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row))")
W, S, E, N = 2.2775, 48.8500, 2.2990, 48.8670
max_z = 17
avail = []
for z in range(0, max_z + 1):
    deg = 180.0 / (1 << z)
    nx, ny = 2 << z, 1 << z
    x0 = max(0, min(nx - 1, int(math.floor((W + 180.0) / deg))))
    x1 = max(0, min(nx - 1, int(math.floor((E + 180.0) / deg))))
    y0 = max(0, min(ny - 1, int(math.floor((S + 90.0) / deg))))
    y1 = max(0, min(ny - 1, int(math.floor((N + 90.0) / deg))))
    rows = src.execute(
        "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles WHERE zoom_level=? AND tile_column BETWEEN ? AND ? AND tile_row BETWEEN ? AND ?",
        (z, x0, x1, y0, y1),
    ).fetchall()
    dst.executemany("INSERT INTO tiles VALUES (?, ?, ?, ?)", rows)
    avail.append([{"startX": x0, "startY": y0, "endX": x1, "endY": y1}])
for k, v in src.execute("SELECT name, value FROM metadata").fetchall():
    if k == "maxzoom": v = str(max_z)
    if k == "layer.json":
        lj = json.loads(v)
        lj["maxzoom"] = max_z
        lj["bounds"] = [W, S, E, N]
        # PMTilesTerrainProvider@0.4.1 passes available ranges directly to Cesium.TileAvailability
        # without flipping TMS->XYZ; omitting available avoids rejecting Northern Hemisphere tiles.
        lj.pop("available", None)
        v = json.dumps(lj)
    dst.execute("INSERT INTO metadata VALUES (?, ?)", (k, v))
dst.commit()
src.close(); dst.close()
PYEOF
"$CESIUM_EXPORT" -i /tmp/pages_demo_terrain_win.sqlite -o "$OUT_DIR" --to-pmtiles "$OUT_DIR/terrain.pmtiles" --no-db-copy
rm -rf /tmp/pages_demo_terrain_tmp
"$CESIUM_EXPORT" -i /tmp/pages_demo_terrain_win.sqlite -o /tmp/pages_demo_terrain_tmp --min-zoom 17 --max-zoom 17 --gunzip
python3 - <<'PYEOF'
import math, pathlib, shutil
deg = 180.0 / (1 << 17)
x = int(math.floor((2.2955 + 180.0) / deg))
y = int(math.floor((48.8563 + 90.0) / deg))
shutil.copy2(f"/tmp/pages_demo_terrain_tmp/17/{x}/{y}.terrain", "/tmp/pages_demo_z17.terrain")
pathlib.Path("/tmp/pages_demo_z17_xy.txt").write_text(f"17 {x} {y}")
PYEOF

echo "Clipping IGN BD TOPO 'batiment' to the demo window (EPSG:2154) and building 3D Tiles draped on $TERRAIN_SRC..."
# Window 2.2810..2.2970E, 48.8525..48.8660N in Lambert-93, padded so border
# buildings intersecting the bbox are kept whole (the tiler then applies --bbox).
ogr2ogr -f FlatGeoBuf /tmp/pages_demo_batiment_window.fgb "$BATI_SRC" batiment -spat 647200 6861600 648470 6863160
# Exclude the four solid BD TOPO volumes of the Eiffel Tower itself
# (cleabs ...162158/162159/162160 = 62/116/286 m tiers, ...162699 = 41.9 m base):
# the tower is rendered by the dedicated SPZ2 splat layer below, and keeping
# the solids would double-render it. NOTE: keep the filtered filename free of
# the substring "tower" -- build3dtiles classifies layers by filename and
# "tower" would be ingested as point constructions, yielding zero buildings.
ogr2ogr -f FlatGeoBuf /tmp/pages_demo_batiment_filtered.fgb /tmp/pages_demo_batiment_window.fgb -dialect SQLITE -sql "SELECT * FROM batiment WHERE cleabs NOT IN ('BATIMENT0000000000162158','BATIMENT0000000000162159','BATIMENT0000000000162160','BATIMENT0000000000162699')"
rm -f /tmp/pages_demo_bati.sqlite*
"$CESIUM_TILER" build3dtiles -i /tmp/pages_demo_batiment_filtered.fgb -o /tmp/pages_demo_bati.sqlite --format sqlite --dem "$TERRAIN_SRC" --compression meshopt --leaf-zoom 17 --bbox 2.2810,48.8525,2.2970,48.8660
"$CESIUM_EXPORT" -i /tmp/pages_demo_bati.sqlite -o "$OUT_DIR/buildings" --gunzip

echo "Building WGS84-aligned LiDAR/splat pyramids (all leaves, z<=16)..."
rm -rf /tmp/pages_demo_pc_full /tmp/pages_demo_splats_full /tmp/pages_demo_pc.sqlite* /tmp/pages_demo_splats.sqlite*
if [ -f "$SRC_DIR/lidar_sampled.laz" ]; then
  "$CESIUM_TILER" build-pointcloud -i "$SRC_DIR/lidar_sampled.laz" -o /tmp/pages_demo_pc.sqlite --format sqlite --source-srs EPSG:2154 --vertical-datum wgs84 --leaf-zoom 16 --no-gzip
  "$CESIUM_EXPORT" -i /tmp/pages_demo_pc.sqlite -o "$OUT_DIR/lidar" --gunzip
else
  "$CESIUM_EXPORT" -i "$SRC_DIR/pointcloud.sqlite" -o "$OUT_DIR/lidar" --gunzip --resume
fi
if [ -f "$SRC_DIR/lidar_splats.ply" ]; then
  "$CESIUM_TILER" build-splats -i "$SRC_DIR/lidar_splats.ply" -o /tmp/pages_demo_splats.sqlite --format sqlite --source-srs EPSG:2154 --vertical-datum wgs84 --leaf-zoom 16 --lod-levels 3 --no-gzip
  "$CESIUM_EXPORT" -i /tmp/pages_demo_splats.sqlite -o "$OUT_DIR/splats" --gunzip
else
  "$CESIUM_EXPORT" -i "$SRC_DIR/splats.sqlite" -o "$OUT_DIR/splats" --gunzip --resume
fi

echo "Building dedicated Eiffel Tower SPZ2 splats from the adjacent tile..."
# Tower footprint in Lambert-93 (BD TOPO base volume bbox 648152..648323 E,
# 6862170..6862342 N, plus the surrounding lawns/parvis): crop every return
# there, decimate by 2 (keeps the lattice dense), convert to a splat PLY and
# tile as SPZ2 (leaf zoom 17 so the close-up stays crisp).
mkdir -p /tmp/pages_demo_tower
cat > /tmp/pages_demo_tower/crop.json <<EOF
{"pipeline":[
 {"type":"readers.las","filename":"$TOWER_RGB"},
 {"type":"filters.crop","bounds":"([648155.0,648315.0],[6862195.0,6862345.0])"},
 {"type":"writers.las","filename":"/tmp/pages_demo_tower/lidar_tower.laz","compression":"laszip","minor_version":4,"dataformat_id":7,"forward":"scale,offset"}
]}
EOF
cat > /tmp/pages_demo_tower/splats.json <<'EOF'
{"pipeline":[
 {"type":"readers.las","filename":"/tmp/pages_demo_tower/lidar_tower.laz"},
 {"type":"filters.decimation","step":2},
 {"type":"writers.text","filename":"/tmp/pages_demo_tower/lidar_tower.csv","order":"X,Y,Z,Red,Green,Blue","keep_unspecified":"false","precision":2}
]}
EOF
pdal pipeline /tmp/pages_demo_tower/crop.json
pdal pipeline /tmp/pages_demo_tower/splats.json
python3 "$SPLAT_PY" /tmp/pages_demo_tower/lidar_tower.csv /tmp/pages_demo_tower/lidar_tower.ply
rm -f /tmp/pages_demo_tower_splats.sqlite*
"$CESIUM_TILER" build-splats -i /tmp/pages_demo_tower/lidar_tower.ply -o /tmp/pages_demo_tower_splats.sqlite --format sqlite --source-srs EPSG:2154 --vertical-datum wgs84 --leaf-zoom 17 --lod-levels 3 --no-gzip
"$CESIUM_EXPORT" -i /tmp/pages_demo_tower_splats.sqlite -o "$OUT_DIR/tower_splats" --gunzip

python3 - <<'PYEOF'
import math, sqlite3
from pathlib import Path

W,S,E,N = 2.2810, 48.8525, 2.2970, 48.8660

c=sqlite3.connect('file:work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles?mode=ro',uri=True)
out=Path('demo/data/imagery_hr'); cnt=0
for z in range(0,18):
    n=2**z
    x0=int((W+180)/360*n); x1=int((E+180)/360*n)
    def my(lat): return int((1-math.log(math.tan(math.radians(lat))+1/math.cos(math.radians(lat)))/math.pi)/2*n)
    for x in range(x0,x1+1):
        for ym in range(my(N),my(S)+1):
            yt=n-1-ym
            row=c.execute("select tile_data from tiles where zoom_level=? and tile_column=? and tile_row=?",(z,x,yt)).fetchone()
            if row:
                p=out/str(z)/str(x); p.mkdir(parents=True,exist_ok=True)
                (p/f"{yt}.webp").write_bytes(row[0]); cnt+=1
print('imagery_hr tiles',cnt)
PYEOF
fi

echo "Building v0.6.0 showcase layers (instances, citygml, ifc) draped onto cesium-pmtiles relief..."
rm -rf "$OUT_DIR/instances" "$OUT_DIR/citygml" "$OUT_DIR/ifc"
mkdir -p "$OUT_DIR"

if [ -d "$OUT_DIR/terrain_mnt" ]; then
  if [ ! -x "$CESIUM_EXPORT" ]; then
    echo "error: $CESIUM_EXPORT not found/executable. Build it first: cargo build --release -p cesium-export" >&2
    exit 1
  fi
  cp "$OUT_DIR/terrain_mnt/8/259/197.terrain" /tmp/pages_demo_z8.terrain
  python3 - <<'PYEOF'
import json, pathlib, sqlite3
root = pathlib.Path("demo/data/terrain_mnt")
layer_text = (root / "layer.json").read_text()
layer = json.loads(layer_text)
db_path = pathlib.Path("/tmp/pages_demo_terrain.sqlite")
if db_path.exists(): db_path.unlink()
con = sqlite3.connect(db_path)
con.execute("CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT)")
con.execute("CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row))")
for k, v in [("layer.json", layer_text), ("format", "quantized-mesh-1.0"), ("name", "demo-terrain"), ("minzoom", str(layer.get("minzoom", 0))), ("maxzoom", str(layer.get("maxzoom", 8))), ("bounds", ",".join(map(str, layer.get("bounds", [])))), ("extensions", ",".join(layer.get("extensions", []))), ("scheme", "tms")]:
    con.execute("INSERT INTO metadata VALUES (?, ?)", (k, v))
for p in sorted(root.rglob("*.terrain")):
    z, x, y = int(p.parts[-3]), int(p.parts[-2]), int(p.stem)
    con.execute("INSERT INTO tiles VALUES (?, ?, ?, ?)", (z, x, y, p.read_bytes()))
con.commit()
con.close()
PYEOF
  rm -f "$OUT_DIR/terrain.pmtiles"
  "$CESIUM_EXPORT" -i /tmp/pages_demo_terrain.sqlite -o "$OUT_DIR" --to-pmtiles "$OUT_DIR/terrain.pmtiles" --no-db-copy
  rm -rf "$OUT_DIR/terrain_mnt"
fi

if [ ! -f /tmp/pages_demo_z17.terrain ]; then
  if [ -f "$TERRAIN_SRC" ]; then
    rm -rf /tmp/pages_demo_terrain_tmp
    "$CESIUM_EXPORT" -i "$TERRAIN_SRC" -o /tmp/pages_demo_terrain_tmp --min-zoom 17 --max-zoom 17 --gunzip
    python3 - <<'PYEOF'
import math, pathlib, shutil
deg = 180.0 / (1 << 17)
x = int(math.floor((2.2955 + 180.0) / deg))
y = int(math.floor((48.8563 + 90.0) / deg))
shutil.copy2(f"/tmp/pages_demo_terrain_tmp/17/{x}/{y}.terrain", "/tmp/pages_demo_z17.terrain")
pathlib.Path("/tmp/pages_demo_z17_xy.txt").write_text(f"17 {x} {y}")
PYEOF
  else
    echo "error: /tmp/pages_demo_z17.terrain missing for exact quantized-mesh relief sampling." >&2
    exit 1
  fi
fi

python3 - <<'PYEOF'
import gzip, json, pathlib, struct

raw = pathlib.Path("/tmp/pages_demo_z17.terrain").read_bytes()
z_s, tx_s, ty_s = map(int, pathlib.Path("/tmp/pages_demo_z17_xy.txt").read_text().split())
data = gzip.decompress(raw) if raw[:2] == b"\x1f\x8b" else raw
_, _, _, min_h, max_h = struct.unpack("<dddff", data[:32])
v_count = struct.unpack("<I", data[88:92])[0]
off = 92
def zig(v): return (v >> 1) ^ -(v & 1)
u_enc = struct.unpack(f"<{v_count}H", data[off:off+2*v_count]); off += 2*v_count
v_enc = struct.unpack(f"<{v_count}H", data[off:off+2*v_count]); off += 2*v_count
h_enc = struct.unpack(f"<{v_count}H", data[off:off+2*v_count]); off += 2*v_count
us, vs, hs = [], [], []
cu = cv = ch = 0
for i in range(v_count):
    cu = (cu + zig(u_enc[i])) & 0xFFFF
    cv = (cv + zig(v_enc[i])) & 0xFFFF
    ch = (ch + zig(h_enc[i])) & 0xFFFF
    us.append(cu / 32767.0); vs.append(cv / 32767.0); hs.append(min_h + (ch / 32767.0) * (max_h - min_h))

if v_count <= 65536:
    if off % 2: off += 1
    tri_count = struct.unpack("<I", data[off:off+4])[0]; off += 4
    idx_enc = struct.unpack(f"<{tri_count*3}H", data[off:off+tri_count*6])
else:
    if off % 4: off += 4 - (off % 4)
    tri_count = struct.unpack("<I", data[off:off+4])[0]; off += 4
    idx_enc = struct.unpack(f"<{tri_count*3}I", data[off:off+tri_count*12])

highest = 0
tris = []
for k in range(0, len(idx_enc), 3):
    t = []
    for code in idx_enc[k:k+3]:
        idx = highest - code
        if code == 0: highest += 1
        t.append(idx)
    tris.append(t)

deg = 180.0 / (1 << z_s)
w, e = tx_s * deg - 180.0, (tx_s + 1) * deg - 180.0
s, n = ty_s * deg - 90.0, (ty_s + 1) * deg - 90.0

def sample_h(lon, lat):
    u = (lon - w) / (e - w)
    v = (lat - s) / (n - s)
    for a, b, c in tris:
        x1, y1, z1 = us[a], vs[a], hs[a]
        x2, y2, z2 = us[b], vs[b], hs[b]
        x3, y3, z3 = us[c], vs[c], hs[c]
        det = (y2 - y3)*(x1 - x3) + (x3 - x2)*(y1 - y3)
        if abs(det) < 1e-18: continue
        l1 = ((y2 - y3)*(u - x3) + (x3 - x2)*(v - y3)) / det
        l2 = ((y3 - y1)*(u - x3) + (x1 - x3)*(v - y3)) / det
        l3 = 1.0 - l1 - l2
        if l1 >= -1e-6 and l2 >= -1e-6 and l3 >= -1e-6:
            return l1*z1 + l2*z2 + l3*z3
    return min_h

feats = []
for row in range(6):
    for col in range(6):
        lon = 2.2940 + col * 0.00035
        lat = 48.8556 + row * 0.00022
        alt = round(sample_h(lon, lat), 3)
        feats.append({
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": [lon, lat, alt]},
            "properties": {"species": "Platanus", "scale": 1.15, "yaw": (row * 6 + col) * 23.0}
        })
pathlib.Path("/tmp/pages_demo_trees.geojson").write_text(json.dumps({"type": "FeatureCollection", "features": feats}))

gml_z = min(sample_h(lon, lat) for lon in (2.2952, 2.2955) for lat in (48.8562, 48.8564)) - 0.5
gml_w = gml_z + 15.0
gml_r = gml_z + 20.0
pathlib.Path("/tmp/pages_demo_citygml.gml").write_text(f"""<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:bldg="http://www.opengis.net/citygml/building/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <cityObjectMember>
    <bldg:Building gml:id="CHAMPDEMARS_LOD2">
      <bldg:function>exhibition_pavilion</bldg:function>
      <bldg:measuredHeight>20.0</bldg:measuredHeight>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8562 {gml_z:.3f} 2.2955 48.8562 {gml_z:.3f} 2.2955 48.8562 {gml_w:.3f} 2.2952 48.8562 {gml_w:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8562 {gml_z:.3f} 2.2955 48.8564 {gml_z:.3f} 2.2955 48.8564 {gml_w:.3f} 2.2955 48.8562 {gml_w:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8564 {gml_z:.3f} 2.2952 48.8564 {gml_z:.3f} 2.2952 48.8564 {gml_w:.3f} 2.2955 48.8564 {gml_w:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8564 {gml_z:.3f} 2.2952 48.8562 {gml_z:.3f} 2.2952 48.8562 {gml_w:.3f} 2.2952 48.8564 {gml_w:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8562 {gml_w:.3f} 2.2955 48.8562 {gml_w:.3f} 2.2955 48.8563 {gml_r:.3f} 2.2952 48.8563 {gml_r:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8564 {gml_w:.3f} 2.2952 48.8564 {gml_w:.3f} 2.2952 48.8563 {gml_r:.3f} 2.2955 48.8563 {gml_r:.3f}</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
    </bldg:Building>
  </cityObjectMember>
</CityModel>
""")

ifc_z = sample_h(2.2960, 48.8563) - 0.3
pathlib.Path("/tmp/pages_demo_ifc_origin.txt").write_text(f"2.2960,48.8563,{ifc_z:.3f}")
print(f"Sampled relief heights: citygml_z={gml_z:.2f}m, ifc_z={ifc_z:.2f}m")
PYEOF
"$CESIUM_TILER" build-instances -i /tmp/pages_demo_trees.geojson -o "$OUT_DIR/instances" --preset tree --leaf-zoom 17
"$CESIUM_TILER" build-citygml -i /tmp/pages_demo_citygml.gml -o "$OUT_DIR/citygml" --leaf-zoom 17

cat > /tmp/pages_demo_ifc.ifc <<'STEP'
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('pavilion.ifc','2026-12-18T13:30:00',('cesium-tiler'),('cesium-gpuTiler'),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCCARTESIANPOINT((0.,0.,0.));
#2=IFCDIRECTION((0.,0.,1.));
#3=IFCDIRECTION((1.,0.,0.));
#4=IFCAXIS2PLACEMENT3D(#1,#2,#3);
#5=IFCLOCALPLACEMENT($,#4);
#10=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,14.,10.);
#11=IFCEXTRUDEDAREASOLID(#10,#4,#2,0.4);
#12=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#11));
#13=IFCPRODUCTDEFINITIONSHAPE($,$,(#12));
#14=IFCSLAB('0FLR',$,'Ground Slab',$,$,#5,#13,$);
#20=IFCCARTESIANPOINT((0.,-4.8,0.4));
#21=IFCAXIS2PLACEMENT3D(#20,#2,#3);
#22=IFCLOCALPLACEMENT(#5,#21);
#23=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,14.,0.4);
#24=IFCEXTRUDEDAREASOLID(#23,#4,#2,4.5);
#25=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#24));
#26=IFCPRODUCTDEFINITIONSHAPE($,$,(#25));
#27=IFCWALLSTANDARDCASE('0WL_S',$,'South Wall',$,$,#22,#26,$);
#30=IFCCARTESIANPOINT((0.,4.8,0.4));
#31=IFCAXIS2PLACEMENT3D(#30,#2,#3);
#32=IFCLOCALPLACEMENT(#5,#31);
#33=IFCWALLSTANDARDCASE('0WL_N',$,'North Wall',$,$,#32,#26,$);
#60=IFCCARTESIANPOINT((0.,0.,4.9));
#61=IFCAXIS2PLACEMENT3D(#60,#2,#3);
#62=IFCLOCALPLACEMENT(#5,#61);
#63=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,15.,11.);
#64=IFCEXTRUDEDAREASOLID(#63,#4,#2,0.35);
#65=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#64));
#66=IFCPRODUCTDEFINITIONSHAPE($,$,(#65));
#67=IFCROOF('0ROOF',$,'Terracotta Roof',$,$,#62,#66,$);
ENDSEC;
END-ISO-10303-21;
STEP
IFC_ORIGIN="$(cat /tmp/pages_demo_ifc_origin.txt)"
"$CESIUM_TILER" build-ifc -i /tmp/pages_demo_ifc.ifc -o "$OUT_DIR/ifc" --origin "$IFC_ORIGIN" --leaf-zoom 17

LARGE_FILES="$(find demo -type f -size +95M || true)"
if [ -n "$LARGE_FILES" ]; then
  echo "error: GitHub Pages file size limit (>95 MiB) exceeded:" >&2
  echo "$LARGE_FILES" >&2
  exit 1
fi

cp viewer/index.html demo/index.html
echo "Demo ready: demo/index.html (GitHub Pages checks OK, total $(du -sh demo | cut -f1))."
du -sh "$OUT_DIR"/* 2>/dev/null || true
