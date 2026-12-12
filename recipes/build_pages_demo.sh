#!/usr/bin/env bash
# Regenerate the GitHub Pages demo under demo/ (Paris Seine / Eiffel Tower window).
#
# Committed subset (~15 MiB total):
#   - quantized-mesh terrain z0..8                (work/ign_demo/output/terrain.sqlite)
#   - IGN ORTHO HR 15 cm WebP, z<=17, Paris window (work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles)
#   - OSM buildings 3D Tiles                       (work/ign_demo/output/tiles3d.sqlite)
#   - IGN LiDAR HD RGB point cloud, z<=15 pruned   (work/ign_demo/output/pointcloud.sqlite)
#   - SPZ2 Gaussian splats, z<=15 pruned           (work/ign_demo/output/splats.sqlite)
#
# Usage:
#   ./recipes/demos/ign_full_pipeline/run.sh   # build the source .sqlite archives first (optional if present)
#   ./recipes/build_pages_demo.sh
#
# Requires: $CESIUM_EXPORT (default ./target/debug/cesium-export), python3.
set -euo pipefail
cd "$(dirname "$0")/.."

CESIUM_EXPORT="${CESIUM_EXPORT:-./target/debug/cesium-export}"
SRC_DIR="${SRC_DIR:-work/ign_demo/output}"
HR_SRC="${HR_SRC:-work/pmtiles_demo/D075/imagery_15cm_z18.mbtiles}"
OUT_DIR="demo/data"

if [ ! -x "$CESIUM_EXPORT" ]; then
  echo "error: $CESIUM_EXPORT not found/executable. Build it first:" >&2
  echo "  cargo build -p cesium-export" >&2
  exit 1
fi
for f in terrain.sqlite tiles3d.sqlite pointcloud.sqlite splats.sqlite; do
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

rm -rf "$OUT_DIR/terrain_mnt" "$OUT_DIR/buildings" "$OUT_DIR/lidar" "$OUT_DIR/splats" "$OUT_DIR/imagery_hr"
mkdir -p "$OUT_DIR"
"$CESIUM_EXPORT" -i "$SRC_DIR/terrain.sqlite" -o "$OUT_DIR/terrain_mnt" --gunzip --resume
"$CESIUM_EXPORT" -i "$SRC_DIR/tiles3d.sqlite" -o "$OUT_DIR/buildings" --gunzip --resume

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
for z in range(10,18):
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
