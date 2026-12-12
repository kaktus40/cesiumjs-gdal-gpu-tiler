#!/usr/bin/env bash
# Regenerate the GitHub Pages demo under demo/ (Paris Seine / Eiffel Tower window).
#
# Committed subset (~17 MiB total):
#   - quantized-mesh terrain z0..8                (work/ign_demo/output/terrain.sqlite)
#   - IGN ORTHO HR 15 cm WebP, z<=17, Paris window (work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles)
#   - IGN BD TOPO buildings (batiment), z<=17      (work/pmtiles_demo/D075/batiment.fgb, clipped below)
#   - IGN LiDAR HD RGB point cloud, z<=15 pruned   (work/ign_demo/output/pointcloud.sqlite)
#   - SPZ2 Gaussian splats, z<=15 pruned           (work/ign_demo/output/splats.sqlite)
#
# Usage:
#   ./recipes/demos/ign_full_pipeline/run.sh   # build the source .sqlite archives first (optional if present)
#   ./recipes/build_pages_demo.sh
#
# Requires: $CESIUM_EXPORT and $CESIUM_TILER (defaults ./target/debug/cesium-export
# and ./target/release/cesium-tiler), ogr2ogr (GDAL CLI, BD TOPO clip), python3.
set -euo pipefail
cd "$(dirname "$0")/.."

CESIUM_EXPORT="${CESIUM_EXPORT:-./target/release/cesium-export}"
CESIUM_TILER="${CESIUM_TILER:-./target/release/cesium-tiler}"
SRC_DIR="${SRC_DIR:-work/ign_demo/output}"
HR_SRC="${HR_SRC:-work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles}"
BATI_SRC="${BATI_SRC:-work/pmtiles_demo/D075/batiment.fgb/batiment.fgb}"
OUT_DIR="demo/data"

if [ ! -x "$CESIUM_EXPORT" ]; then
  echo "error: $CESIUM_EXPORT not found/executable. Build it first:" >&2
  echo "  cargo build --release -p cesium-export" >&2
  exit 1
fi
if [ ! -x "$CESIUM_TILER" ]; then
  echo "error: $CESIUM_TILER not found/executable. Build it first:" >&2
  echo "  cargo build --release -p cesium-tiler" >&2
  exit 1
fi
command -v ogr2ogr >/dev/null 2>&1 || { echo "error: ogr2ogr (GDAL CLI) is required for the BD TOPO clip." >&2; exit 1; }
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

rm -rf "$OUT_DIR/terrain_mnt" "$OUT_DIR/buildings" "$OUT_DIR/lidar" "$OUT_DIR/splats" "$OUT_DIR/imagery_hr"
mkdir -p "$OUT_DIR"
"$CESIUM_EXPORT" -i "$SRC_DIR/terrain.sqlite" -o "$OUT_DIR/terrain_mnt" --gunzip --resume

echo "Clipping IGN BD TOPO 'batiment' to the demo window (EPSG:2154) and building 3D Tiles..."
# Window 2.2810..2.2970E, 48.8525..48.8660N in Lambert-93, padded so border
# buildings intersecting the bbox are kept whole (the tiler then applies --bbox).
ogr2ogr -f FlatGeoBuf /tmp/pages_demo_batiment_window.fgb "$BATI_SRC" batiment -spat 647200 6861600 648470 6863160
rm -f /tmp/pages_demo_bati.sqlite*
"$CESIUM_TILER" build3dtiles -i /tmp/pages_demo_batiment_window.fgb -o /tmp/pages_demo_bati.sqlite --format sqlite --compression meshopt --leaf-zoom 17 --bbox 2.2810,48.8525,2.2970,48.8660
"$CESIUM_EXPORT" -i /tmp/pages_demo_bati.sqlite -o "$OUT_DIR/buildings" --gunzip

echo "Exporting full LiDAR/splat pyramids to a scratch dir, then pruning..."
"$CESIUM_EXPORT" -i "$SRC_DIR/pointcloud.sqlite" -o /tmp/pages_demo_pc_full --gunzip --resume
"$CESIUM_EXPORT" -i "$SRC_DIR/splats.sqlite"  -o /tmp/pages_demo_splats_full --gunzip --resume

python3 - <<'PYEOF'
import json, math, shutil, sqlite3
from pathlib import Path

W,S,E,N = 2.2810, 48.8525, 2.2970, 48.8660
bbox=[math.radians(W),math.radians(S),math.radians(E),math.radians(N)]
def hit(r): return not (r[2]<bbox[0] or r[0]>bbox[2] or r[3]<bbox[1] or r[1]>bbox[3])
def prune(src_dir,dst_dir,maxz):
    src,dst=Path(src_dir),Path(dst_dir)
    ts=json.load(open(src/'tileset.json')); kept=set()
    def walk(node):
        uri=node.get('content',{}).get('uri','') if isinstance(node.get('content'),dict) else ''
        z=int(uri.split('/')[0]) if uri and uri.split('/')[0].isdigit() else None
        if uri and z is not None and z>maxz: return None
        reg=node.get('boundingVolume',{}).get('region')
        if reg and not hit(reg): return None
        new=dict(node)
        if uri: kept.add(uri)
        if 'children' in node:
            kids=[k for k in (walk(c) for c in node['children']) if k]
            if kids: new['children']=kids
            elif not uri: return None
        return new
    ts['root']=walk(ts['root'])
    for rel in kept:
        d=dst/rel; d.parent.mkdir(parents=True,exist_ok=True); shutil.copy2(src/rel,d)
    dst.mkdir(parents=True,exist_ok=True)
    json.dump(ts,open(dst/'tileset.json','w'),indent=2)
    print(dst_dir,'tiles',len(kept))
prune('/tmp/pages_demo_pc_full','demo/data/lidar',15)
prune('/tmp/pages_demo_splats_full','demo/data/splats',15)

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

cp viewer/index.html demo/index.html
echo "Demo ready: demo/index.html (serve demo/ with any static HTTP server)."
du -sh "$OUT_DIR"/* 2>/dev/null || true
