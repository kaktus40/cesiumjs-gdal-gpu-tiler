#!/usr/bin/env bash
# Recipe: single end-to-end scenario combining EVERY cesium-tiler capability
# (terrain, imagery, 3D Tiles, Gaussian splats, photogrammetric mesh OBJ+glTF
# with georeferencing/QEM/atlas/SQLite) on IGN data when available (auto-discovered
# under ./input/ or passed as args) or on tiny synthetic data, then launching
# cesium-viewer to display terrain + imagery.
#
# Usage:
#   BIN=... VIEWER=... bash recipes/demos/full_ign_viewer_demo.sh [IGN_DEM] [IGN_ORTHO]
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
VIEWER="${VIEWER:-./target/debug/cesium-viewer}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

DEM_IN="${1:-}"
ORTHO_IN="${2:-}"
# Prefer real IGN LIDAR HD Paris data when present (gives real relief + imagery).
if [ -z "$DEM_IN" ]; then
  for c in \
    input/ign_lidar_hd/*mnt*.tif \
    input/ign_lidar_hd/*mnt*.tif \
    input/*mnt*.tif \
    input/*.tif \
    input/**/*.tif; do
    [ -f "$c" ] && { DEM_IN="$c"; break; }
  done || true
fi
if [ -z "$ORTHO_IN" ]; then
  for c in \
    input/ign_lidar_hd/*ortho*.tif \
    input/*ortho*.tif \
    input/*ORTHO*.tif \
    input/*ortho*; do
    [ -f "$c" ] && { ORTHO_IN="$c"; break; }
  done || true
fi

echo "================ 1. Terrain ================"
if [ -n "$DEM_IN" ] && [ -f "$DEM_IN" ]; then
  echo "Using IGN DEM: $DEM_IN"; cp "$DEM_IN" "$TMP/dem.tif"
else
  echo "Synthetic DEM"; "$BIN" generate-test-dem -o "$TMP/dem.tif" --west 2.30 --south 48.80 --east 2.40 --north 48.90 --width 513 --height 513
fi
"$BIN" build -i "$TMP/dem.tif" -o "$TMP/terrain.sqlite" --max-zoom 8 --no-gzip 2>&1 | tail -2

echo "================ 2. Imagery ================"
if [ -n "$ORTHO_IN" ] && [ -f "$ORTHO_IN" ]; then
  echo "Using IGN ortho: $ORTHO_IN"; cp "$ORTHO_IN" "$TMP/ortho.tif"
else
  echo "Synthetic RGB"; python3 - "$TMP/ortho.tif" <<'PY'
import sys
from osgeo import gdal, osr
p=sys.argv[1]
ds=gdal.GetDriverByName('GTiff').Create(p,256,256,3,gdal.GDT_Byte)
ds.SetGeoTransform((2.30,(2.40-2.30)/256,0,48.90,0,-(48.90-48.80)/256))
srs=osr.SpatialReference(); srs.ImportFromEPSG(4326); ds.SetProjection(srs.ExportToWkt())
import math
for b in range(1,4):
    buf=bytearray()
    for y in range(256):
        for x in range(256):
            v=int(128+127*math.sin(x/12.0)*math.cos(y/12.0))
            buf.append((v*(b*50+20))%256)
    ds.GetRasterBand(b).WriteRaster(0,0,256,256, bytes(buf))
ds.FlushCache()
PY
fi
"$BIN" build-imagery -i "$TMP/ortho.tif" -o "$TMP/imagery.sqlite" --max-zoom 8 --tile-format webp --quality 78 2>&1 | tail -2

echo "================ 3. 3D Tiles ================"
python3 - "$TMP/buildings.geojson" <<'PY'
import json,sys
feats=[]
for i in range(12):
    x=2.31+i*0.008; y=48.82+(i%4)*0.008
    h=15.0+(i*7)%40
    feats.append({"type":"Feature","properties":{"height":h,"name":"B%d"%i},"geometry":
      {"type":"Polygon","coordinates":[[[x,y],[x+0.003,y],[x+0.003,y+0.003],[x,y+0.003],[x,y]]]}})
json.dump({"type":"FeatureCollection","features":feats}, open(sys.argv[1],'w'))
PY
"$BIN" build3dtiles -i "$TMP/buildings.geojson" -o "$TMP/tiles3d" --leaf-zoom 14 --lod-levels 1 --no-gzip --compression quantize 2>&1 | tail -2

echo "================ 4. Gaussian splats ================"
cat > "$TMP/scene.ply" <<'EOF'
ply
format ascii 1.0
element vertex 4
property float x
property float y
property float z
property float f_dc_0
property float f_dc_1
property float f_dc_2
property float opacity
property float scale_0
property float scale_1
property float scale_2
property float rot_0
property float rot_1
property float rot_2
property float rot_3
end_header
0 0 0 0.5 0.3 0.2 0.9 -2 -2 -2 1 0 0 0
1 0 0 0.2 0.5 0.3 0.8 -2 -2 -2 1 0 0 0
0 1 0 0.3 0.2 0.5 0.7 -2 -2 -2 1 0 0 0
1 1 0 0.4 0.4 0.4 0.6 -2 -2 -2 1 0 0 0
EOF
"$BIN" build-splats -i "$TMP/scene.ply" -o "$TMP/splats.sqlite" --origin 2.35,48.85,0 --leaf-zoom 16 --lod-levels 2 --no-gzip 2>&1 | tail -2

echo "================ 5. Mesh (OBJ) ================"
cat > "$TMP/mesh.mtl" <<'EOF'
newmtl mat0
Kd 1.0 1.0 1.0
EOF
python3 - "$TMP/mesh.obj" <<'PY'
import math,sys
out=open(sys.argv[1],'w')
out.write('mtllib mesh.mtl\nusemtl mat0\n')
N=8
vs=[]
for iy in range(N+1):
    for ix in range(N+1):
        x=ix*0.5; y=iy*0.5
        z=2.0*math.sin(x*0.6)*math.cos(y*0.6)+0.5*math.sin((x+y)*1.3)
        vs.append((x,y,z))
        out.write('v %.4f %.4f %.4f\n'%(x,y,z))
for i in range(1,N+1):
    for j in range(1,N+1):
        a=(i-1)*(N+1)+(j-1)+1; b=(i-1)*(N+1)+j+1; c=i*(N+1)+(j-1)+1; d=i*(N+1)+j+1
        out.write('f %d %d %d\n'%(a,b,c))
        out.write('f %d %d %d\n'%(b,d,c))
out.close()
PY
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$TMP/mesh.sqlite" --format sqlite \
  --max-tris-per-node 4 --qem-ratio 0.5 --origin 2.35,48.85,100 --up-axis y \
  --atlas --compression meshopt 2>&1 | tail -2

echo "================ 6. Mesh (glTF) ================"
python3 - "$TMP/mesh.glb" <<'PY'
import struct,json,sys
d=sys.argv[1]
pos=[0.0,0.0,0.0, 5.0,0.0,0.0, 0.0,5.0,0.0, 5.0,5.0,0.0]
buf=struct.pack('<%df'%len(pos), *pos)+struct.pack('<6H',0,1,2,1,3,2)
while len(buf)%4: buf+=b'\x00'
json_obj={"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],
 "meshes":[{"primitives":[{"attributes":{"POSITION":0},"indices":1}]}],
 "accessors":[{"bufferView":0,"componentType":5126,"count":4,"type":"VEC3","min":[0,0,0],"max":[5,5,0]},
             {"bufferView":1,"componentType":5123,"count":6,"type":"SCALAR"}],
 "bufferViews":[{"buffer":0,"byteOffset":0,"byteLength":len(pos)*4,"target":34962},
               {"buffer":0,"byteOffset":len(pos)*4,"byteLength":12,"target":34963}],
 "buffers":[{"byteLength":len(buf)}]}
jb=json.dumps(json_obj).encode()
while len(jb)%4: jb+=b' '
total=12+8+len(jb)+8+len(buf)
out=struct.pack('<III',0x46546C67,2,total)+struct.pack('<II',len(jb),0x4E4F534A)+jb+struct.pack('<II',len(buf),0x004E4942)+buf
open(d,'wb').write(out)
PY
"$BIN" build-mesh -i "$TMP/mesh.glb" -o "$TMP/mesh_gltf" --max-tris-per-node 4 --qem-ratio 0.5 2>&1 | tail -2

echo
echo "================ Outputs ================"
echo "terrain:  $TMP/terrain.sqlite"
echo "imagery:  $TMP/imagery.sqlite"
echo "3dtiles:  $TMP/tiles3d"
echo "splats:   $TMP/splats.sqlite"
echo "mesh:     $TMP/mesh.sqlite"
echo "mesh gltf:$TMP/mesh_gltf"

echo
echo "================ Viewer ================"
echo "Open http://127.0.0.1:8080/ in your browser. Ctrl-C to stop."
"$VIEWER" "$TMP/terrain.sqlite" \
  --imagery "$TMP/imagery.sqlite" \
  --tiles3d "buildings=$TMP/tiles3d" \
  --tiles3d "mesh_obj=$TMP/mesh.sqlite" \
  --tiles3d "mesh_gltf=$TMP/mesh_gltf" \
  --tiles3d "splats=$TMP/splats.sqlite" \
  --port 8080