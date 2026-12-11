#!/usr/bin/env bash
# Recipe: full end-to-end scenario exercising (almost) every cesium-tiler capability
# on tiny synthetic datasets (zero downloads). Terrain, imagery, 3D Tiles, Gaussian
# splats, and photogrammetric meshes (OBJ + glTF), including georeferencing, QEM
# multi-LOD, texture atlas, and SQLite output.
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "=== 1. Terrain (quantized-mesh) ==="
"$BIN" generate-test-dem -o "$TMP/dem.tif" --west 2.30 --south 48.80 --east 2.40 --north 48.90 --width 257 --height 257
"$BIN" build -i "$TMP/dem.tif" -o "$TMP/terrain.sqlite" --max-zoom 6 --no-gzip
echo

echo "=== 2. Orthoimagery (WebP) ==="
# Synthetic RGB raster via GDAL.
gdal_create -outsize 128 128 -bands 3 -ot Byte "$TMP/ortho.tif" >/dev/null 2>&1 || true
python3 - "$TMP/ortho.tif" <<'PY'
import sys
try:
    from osgeo import gdal, osr
except Exception as e:
    print("GDAL python not available, skipping imagery step:", e); sys.exit(0)
p=sys.argv[1]
ds=gdal.GetDriverByName('GTiff').Create(p,128,128,3,gdal.GDT_Byte)
ds.SetGeoTransform((2.30, (2.40-2.30)/128, 0, 48.90, 0, -(48.90-48.80)/128))
srs=osr.SpatialReference(); srs.ImportFromEPSG(4326); ds.SetProjection(srs.ExportToWkt())
for b in range(1,4):
    band=ds.GetRasterBand(b)
    band.WriteRaster(0,0,128,128, bytes([(i*b*7)%256 for i in range(128*128)]))
ds.FlushCache()
PY
if [ -f "$TMP/ortho.tif" ] && python3 -c "import osgeo.gdal" 2>/dev/null; then
  "$BIN" build-imagery -i "$TMP/ortho.tif" -o "$TMP/imagery.sqlite" --max-zoom 6 --tile-format webp --quality 75 2>&1 | tail -2
fi
echo

echo "=== 3. 3D Tiles (buildings) ==="
python3 - "$TMP/buildings.geojson" <<'PY'
import json, sys
feats=[]
for i in range(5):
    x=2.32+i*0.01; y=48.83
    feats.append({"type":"Feature","properties":{"height":10.0+i*5.0},"geometry":
      {"type":"Polygon","coordinates":[[[x,y],[x+0.001,y],[x+0.001,y+0.001],[x,y+0.001],[x,y]]]}})
json.dump({"type":"FeatureCollection","features":feats}, open(sys.argv[1],'w'))
PY
"$BIN" build3dtiles -i "$TMP/buildings.geojson" -o "$TMP/tiles3d" --leaf-zoom 14 --lod-levels 1 --no-gzip --compression quantize 2>&1 | tail -2
echo

echo "=== 4. Gaussian splats ==="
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
echo

echo "=== 5. Photogrammetric mesh (OBJ, georeferenced + QEM + atlas + SQLite) ==="
cat > "$TMP/mesh.mtl" <<'EOF'
newmtl mat0
Kd 1.0 1.0 1.0
EOF
cat > "$TMP/mesh.obj" <<'EOF'
mtllib mesh.mtl
usemtl mat0
v 0 0 0
v 10 0 0
v 0 10 0
v 10 10 0
v 0 0 5
v 10 0 5
v 0 10 5
v 10 10 5
vt 0 0
vt 1 0
vt 0 1
vt 1 1
f 1/1 2/2 3/3
f 2/2 4/4 3/3
f 5/1 6/2 7/3
f 6/2 8/4 7/3
EOF
"$BIN" build-mesh -i "$TMP/mesh.obj" -o "$TMP/mesh.sqlite" --format sqlite \
  --max-tris-per-node 4 --qem-ratio 0.5 --origin 2.35,48.85,100 --up-axis y \
  --atlas --compression meshopt 2>&1 | tail -2
echo

echo "=== 6. Photogrammetric mesh (glTF input) ==="
python3 - "$TMP/mesh.glb" <<'PY'
import struct, json, sys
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

echo "=== Done. Outputs in $TMP ==="
echo "terrain:  $TMP/terrain.sqlite"
echo "imagery:  $TMP/imagery.sqlite (if gdal python available)"
echo "3dtiles:  $TMP/tiles3d"
echo "splats:   $TMP/splats.sqlite"
echo "mesh:     $TMP/mesh.sqlite"
echo "mesh gltf:$TMP/mesh_gltf"