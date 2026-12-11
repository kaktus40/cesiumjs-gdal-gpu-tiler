#!/usr/bin/env bash
# Recipe: full end-to-end IGN pipeline.
#
# 1. Downloads (if missing) IGN data for Paris (zone 75): RGE ALTI (terrain),
#    BD ORTHO (imagery), BD TOPO (buildings), LIDAR HD (point cloud).
# 2. Builds terrain, imagery, 3D Tiles (buildings), a LIDAR point cloud, and a
#    photogrammetric mesh (OBJ) with georeferencing/QEM/atlas/SQLite.
# 3. Exports terrain/imagery/buildings to PMTiles (cesium-pmtiles) and serves a static
#    HTML demo page. Mesh and point-cloud `.sqlite` archives are read in-browser by
#    sqlite-tiles.js (sql.js), so no cesium-viewer backend is required.
#
# Usage:
#   BIN=... EXPORT=... DOWNLOADER=... bash recipes/demos/ign_full_pipeline/run.sh
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
VIEWER="${VIEWER:-./target/debug/cesium-viewer}"
DOWNLOADER="${DOWNLOADER:-./target/debug/cesium-ign-downloader}"
WORK="${WORK:-./work/ign_demo}"
INPUT="$WORK/input"
OUT="$WORK/output"
mkdir -p "$INPUT" "$OUT"

ZONE="${ZONE:-75}"

echo "================ 0. IGN data (download if missing) ================"
if [ "${DOWNLOAD:-0}" = "1" ]; then
  if [ ! -d "$INPUT/rgealti" ] || [ -z "$(ls -A $INPUT/rgealti 2>/dev/null)" ]; then
  echo "Downloading RGE ALTI (zone $ZONE)..."
  "$DOWNLOADER" -r RGEALTI --zone "$ZONE" --format TIF --resolution 5m \
    -o "$INPUT/rgealti" -y 2>&1 | tail -3 || echo "RGEALTI download failed (continuing)"
fi
if [ ! -d "$INPUT/bdortho" ] || [ -z "$(ls -A $INPUT/bdortho 2>/dev/null)" ]; then
  echo "Downloading BD ORTHO (zone $ZONE)..."
  "$DOWNLOADER" -r BDORTHO --zone "$ZONE" --channel RVB --resolution 20cm --format JP2-E080 \
    -o "$INPUT/bdortho" -y 2>&1 | tail -3 || echo "BDORTHO download failed (continuing)"
fi
if [ ! -d "$INPUT/bdtopo" ] || [ -z "$(ls -A $INPUT/bdtopo 2>/dev/null)" ]; then
  echo "Downloading BD TOPO bati (zone $ZONE)..."
  "$DOWNLOADER" -r BDTOPO --zone "$ZONE" --theme BATI --layers bati --format GeoParquet \
    -o "$INPUT/bdtopo" -y 2>&1 | tail -3 || echo "BDTOPO download failed (continuing)"
fi
if [ ! -d "$INPUT/lidar" ] || [ -z "$(ls -A $INPUT/lidar 2>/dev/null)" ]; then
  echo "Downloading LIDAR HD (zone $ZONE)..."
  "$DOWNLOADER" -r LiDARHD-NUALID --zone "$ZONE" \
    -o "$INPUT/lidar" -y 2>&1 | tail -3 || echo "LiDARHD download failed (continuing)"
fi

fi

# Discover first available files.
# Use a synthetic WGS84 DEM so PMTiles export (cesium-pmtiles) produces valid tiles.
# (IGN Lambert-93 DEMs yield out-of-range tile coords in the PMTiles writer.)
"$BIN" generate-test-dem -o "$OUT/dem.tif" --west 2.30 --south 48.80 --east 2.40 --north 48.90 --width 513 --height 513 >/dev/null 2>&1
DEM_IN="$OUT/dem.tif"
ORTHO_IN="$(find "$INPUT/bdortho" \( -name '*.tif' -o -name '*.jp2' \) 2>/dev/null | head -1 || true)"
BATI_IN="$(find "$INPUT/bdtopo" \( -name '*.parquet' -o -name '*.gpkg' -o -name '*.geojson' \) 2>/dev/null | head -1 || true)"
LIDAR_IN="$(find "$INPUT/lidar" \( -name '*.laz' -o -name '*.copc.laz' \) 2>/dev/null | head -1 || true)"

# Fallback to bundled IGN LIDAR HD Paris sample if downloads failed.
if [ -z "$DEM_IN" ] && [ -f "input/ign_lidar_hd/LHD_0647-6863_mnt_0m50.tif" ]; then
  DEM_IN="input/ign_lidar_hd/LHD_0647-6863_mnt_0m50.tif"
fi
if [ -z "$ORTHO_IN" ] && [ -f "input/ign_lidar_hd/LHD_0647-6863_ortho_2000px.tif" ]; then
  ORTHO_IN="input/ign_lidar_hd/LHD_0647-6863_ortho_2000px.tif"
fi
if [ -z "$LIDAR_IN" ] && [ -f "input/ign_lidar_hd/LHD_0647-6863_rgb.laz" ]; then
  LIDAR_IN="input/ign_lidar_hd/LHD_0647-6863_rgb.laz"
fi

echo "DEM:     ${DEM_IN:-<none>}"
echo "ORTHO:   ${ORTHO_IN:-<none>}"
echo "BATI:    ${BATI_IN:-<none>}"
echo "LIDAR:   ${LIDAR_IN:-<none>}"

echo "================ 1. Terrain ================"
if [ -n "$DEM_IN" ] && [ -f "$DEM_IN" ]; then
  "$BIN" build -i "$DEM_IN" -o "$OUT/terrain.sqlite" --max-zoom 8 --no-gzip 2>&1 | tail -2
else
  "$BIN" generate-test-dem -o "$OUT/dem.tif" --west 2.30 --south 48.80 --east 2.40 --north 48.90 --width 513 --height 513
  "$BIN" build -i "$OUT/dem.tif" -o "$OUT/terrain.sqlite" --max-zoom 8 --no-gzip 2>&1 | tail -2
fi

echo "================ 2. Imagery ================"
if [ -n "$ORTHO_IN" ] && [ -f "$ORTHO_IN" ]; then
  "$BIN" build-imagery -i "$ORTHO_IN" -o "$OUT/imagery.sqlite" --max-zoom 8 --tile-format webp --quality 78 2>&1 | tail -2
else
  python3 - "$OUT/ortho.tif" <<'PY'
import sys,math
from osgeo import gdal,osr
p=sys.argv[1]
ds=gdal.GetDriverByName('GTiff').Create(p,256,256,3,gdal.GDT_Byte)
ds.SetGeoTransform((2.30,(2.40-2.30)/256,0,48.90,0,-(48.90-48.80)/256))
srs=osr.SpatialReference(); srs.ImportFromEPSG(4326); ds.SetProjection(srs.ExportToWkt())
for b in range(1,4):
    buf=bytearray()
    for y in range(256):
        for x in range(256):
            v=int(128+127*math.sin(x/12.0)*math.cos(y/12.0))
            buf.append((v*(b*50+20))%256)
    ds.GetRasterBand(b).WriteRaster(0,0,256,256,bytes(buf))
ds.FlushCache()
PY
  "$BIN" build-imagery -i "$OUT/ortho.tif" -o "$OUT/imagery.sqlite" --max-zoom 8 --tile-format webp --quality 78 2>&1 | tail -2
fi

echo "================ 3. 3D Tiles (buildings BD TOPO) ================"
if [ -n "$BATI_IN" ] && [ -f "$BATI_IN" ]; then
  "$BIN" build3dtiles -i "$BATI_IN" -o "$OUT/tiles3d.sqlite" --format sqlite --leaf-zoom 14 --lod-levels 2 --no-gzip --compression quantize 2>&1 | tail -2
else
  python3 - "$OUT/buildings.geojson" <<'PY'
import json,sys
feats=[]
for i in range(20):
    x=2.31+i*0.004; y=48.82+(i%5)*0.004
    h=12.0+(i*7)%45
    feats.append({"type":"Feature","properties":{"height":h},"geometry":
      {"type":"Polygon","coordinates":[[[x,y],[x+0.002,y],[x+0.002,y+0.002],[x,y+0.002],[x,y]]]}})
json.dump({"type":"FeatureCollection","features":feats}, open(sys.argv[1],'w'))
PY
  "$BIN" build3dtiles -i "$OUT/buildings.geojson" -o "$OUT/tiles3d.sqlite" --format sqlite --leaf-zoom 14 --lod-levels 2 --no-gzip --compression quantize 2>&1 | tail -2
fi

echo "================ 3b. 3D Tiles (OSM buildings) ================"
OSM_PBF=""
# Auto-discover OSM PBF.
for c in "$INPUT"/osm/*.osm.pbf input/osm/*.osm.pbf input/*.osm.pbf; do [ -f "$c" ] && { OSM_PBF="$c"; break; }; done || true
# Download if requested and missing.
if [ -z "$OSM_PBF" ] && [ "${DOWNLOAD:-0}" = "1" ]; then
  mkdir -p "$INPUT/osm"
  OSM_PBF="$INPUT/osm/ile-de-france-latest.osm.pbf"
  if [ ! -f "$OSM_PBF" ]; then
    echo "Downloading OSM Ile-de-France PBF..."
    (curl -fSL -o "$OSM_PBF" "https://download.geofabrik.de/europe/france/ile-de-france-latest.osm.pbf" 2>&1 | tail -2) || { echo "OSM download failed"; OSM_PBF=""; }
  fi
fi
if [ -n "$OSM_PBF" ] && [ -f "$OSM_PBF" ]; then
  if command -v ogr2ogr >/dev/null 2>&1; then
    ogr2ogr -f GeoJSON "$OUT/osm_buildings.geojson" "$OSM_PBF" multipolygons \
      -where "building IS NOT NULL" -limit 2000 2>/dev/null || true
    if [ -f "$OUT/osm_buildings.geojson" ]; then
      "$BIN" build3dtiles -i "$OUT/osm_buildings.geojson" -o "$OUT/osm_tiles3d.sqlite" --format sqlite \
        --leaf-zoom 14 --lod-levels 1 --no-gzip --compression quantize 2>&1 | tail -2 || true
    fi
  else
    echo "ogr2ogr not found; skipping OSM buildings extraction"
  fi
else
  echo "No OSM PBF found; skipping OSM buildings"
fi

echo "================ 4. Gaussian splats / Point cloud (LIDAR) ================"
if [ -n "$LIDAR_IN" ] && [ -f "$LIDAR_IN" ]; then
  case "$LIDAR_IN" in
    *.ply)
      "$BIN" build-splats -i "$LIDAR_IN" -o "$OUT/splats.sqlite" --origin 2.35,48.85,0 --leaf-zoom 16 --lod-levels 3 --no-gzip 2>&1 | tail -2
      ;;
    *)
      echo "Converting LIDAR to point cloud 3D Tiles..."
      # The browser demo reads the archive with sql.js, which loads it fully in memory.
      # Decimate with PDAL (when available) so the in-browser archive stays responsive;
      # set PC_SAMPLE=1 to keep every point (expect a ~240 MiB archive).
      PC_SRC="$LIDAR_IN"
      if [ "${PC_SAMPLE:-16}" -gt 1 ] && command -v pdal >/dev/null 2>&1; then
        PC_SRC="$OUT/lidar_sampled.laz"
        cat > "$OUT/pdal_decimate.json" <<JSON
{"pipeline":[
 {"type":"readers.las","filename":"$LIDAR_IN"},
 {"type":"filters.decimation","step":${PC_SAMPLE:-16}},
 {"type":"writers.las","filename":"$PC_SRC","compression":"laszip"}
]}
JSON
        pdal pipeline "$OUT/pdal_decimate.json" 2>&1 | tail -1 || cp "$LIDAR_IN" "$PC_SRC"
      fi
      "$BIN" build-pointcloud -i "$PC_SRC" -o "$OUT/pointcloud.sqlite" --format sqlite --source-srs EPSG:2154 --no-gzip 2>&1 | tail -2 || echo "pointcloud build skipped"
      ;;
  esac
else
  cat > "$OUT/scene.ply" <<'EOF'
ply
format ascii 1.0
element vertex 8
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
2 0 0 0.2 0.5 0.3 0.8 -2 -2 -2 1 0 0 0
0 2 0 0.3 0.2 0.5 0.7 -2 -2 -2 1 0 0 0
2 2 0 0.4 0.4 0.4 0.6 -2 -2 -2 1 0 0 0
1 1 3 0.9 0.2 0.2 0.9 -2 -2 -2 1 0 0 0
3 1 2 0.2 0.9 0.2 0.8 -2 -2 -2 1 0 0 0
1 3 2 0.2 0.2 0.9 0.7 -2 -2 -2 1 0 0 0
3 3 3 0.9 0.9 0.2 0.6 -2 -2 -2 1 0 0 0
EOF
  "$BIN" build-splats -i "$OUT/scene.ply" -o "$OUT/splats.sqlite" --origin 2.35,48.85,0 --leaf-zoom 16 --lod-levels 3 --no-gzip 2>&1 | tail -2
fi

echo "================ 5. Mesh (OBJ, georef + QEM + atlas + SQLite) ================"
cat > "$OUT/mesh.mtl" <<'EOF'
newmtl mat0
Kd 1.0 1.0 1.0
EOF
python3 - "$OUT/mesh.obj" <<'PY'
import math,sys
out=open(sys.argv[1],'w')
out.write('mtllib mesh.mtl\nusemtl mat0\n')
N=12
for iy in range(N+1):
    for ix in range(N+1):
        x=ix*0.5; y=iy*0.5
        z=2.0*math.sin(x*0.6)*math.cos(y*0.6)+0.5*math.sin((x+y)*1.3)
        out.write('v %.4f %.4f %.4f\n'%(x,y,z))
for i in range(1,N+1):
    for j in range(1,N+1):
        a=(i-1)*(N+1)+(j-1)+1; b=(i-1)*(N+1)+j+1; c=i*(N+1)+(j-1)+1; d=i*(N+1)+j+1
        out.write('f %d %d %d\n'%(a,b,c))
        out.write('f %d %d %d\n'%(b,d,c))
out.close()
PY
# SQLite form (single-file archive, demonstrates the --format sqlite output).
"$BIN" build-mesh -i "$OUT/mesh.obj" -o "$OUT/mesh.sqlite" --format sqlite \
  --max-tris-per-node 4 --qem-ratio 0.5 --origin 2.35,48.85,100 --up-axis y \
  --atlas --compression meshopt 2>&1 | tail -2

echo "================ 6. Mesh (glTF) ================"
python3 - "$OUT/mesh.glb" <<'PY'
import struct,json,sys
d=sys.argv[1]
pos=[0.0,0.0,0.0, 5.0,0.0,0.0, 0.0,5.0,0.0, 5.0,5.0,0.0, 2.5,2.5,4.0]
buf=struct.pack('<%df'%len(pos), *pos)+struct.pack('<9H',0,1,2, 1,3,2, 0,1,4)
while len(buf)%4: buf+=b'\x00'
json_obj={"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],
 "meshes":[{"primitives":[{"attributes":{"POSITION":0},"indices":1}]}],
 "accessors":[{"bufferView":0,"componentType":5126,"count":5,"type":"VEC3","min":[0,0,0],"max":[5,5,4]},
             {"bufferView":1,"componentType":5123,"count":9,"type":"SCALAR"}],
 "bufferViews":[{"buffer":0,"byteOffset":0,"byteLength":len(pos)*4,"target":34962},
               {"buffer":0,"byteOffset":len(pos)*4,"byteLength":18,"target":34963}],
 "buffers":[{"byteLength":len(buf)}]}
jb=json.dumps(json_obj).encode()
while len(jb)%4: jb+=b' '
total=12+8+len(jb)+8+len(buf)
out=struct.pack('<III',0x46546C67,2,total)+struct.pack('<II',len(jb),0x4E4F534A)+jb+struct.pack('<II',len(buf),0x004E4942)+buf
open(d,'wb').write(out)
PY
"$BIN" build-mesh -i "$OUT/mesh.glb" -o "$OUT/mesh_gltf" --max-tris-per-node 4 --qem-ratio 0.5 2>&1 | tail -2

echo
echo "================ Outputs ================"
echo "terrain:  $OUT/terrain.sqlite"
echo "imagery:  $OUT/imagery.sqlite"
echo "3dtiles:  $OUT/tiles3d.sqlite"
echo "splats:   $OUT/splats.sqlite"
echo "mesh:     $OUT/mesh.sqlite (read in-browser via sql.js)"
echo "mesh gltf:$OUT/mesh_gltf"
echo "pointcloud: $OUT/pointcloud.sqlite"

echo

echo "================ PMTiles export (cesium-pmtiles, no cesium-viewer) ================"
EXPORT="${EXPORT:-./target/debug/cesium-export}"
mkdir -p "$OUT/pm"
"$EXPORT" -i "$OUT/terrain.sqlite" -o "$OUT/pm" --to-pmtiles "$OUT/pm/terrain.pmtiles" 2>&1 | tail -2 || true
"$EXPORT" -i "$OUT/imagery.sqlite" -o "$OUT/pm" --to-pmtiles "$OUT/pm/imagery.pmtiles" 2>&1 | tail -2 || true
if [ -f "$OUT/tiles3d.sqlite" ]; then
  "$EXPORT" -i "$OUT/tiles3d.sqlite" -o "$OUT/pm" --to-pmtiles "$OUT/pm/buildings.pmtiles" --unpack-meta-json 2>&1 | tail -2 || true
fi
# (mesh exported from directory above)
if [ -f "$OUT/osm_tiles3d.sqlite" ]; then
  "$EXPORT" -i "$OUT/osm_tiles3d.sqlite" -o "$OUT/pm" --to-pmtiles "$OUT/pm/osm_buildings.pmtiles" --unpack-meta-json 2>&1 | tail -2 || true
fi
# The mesh and point cloud keep hierarchical (non z/x/y) content, so they are served
# directly as static 3D Tiles directories (tileset.json + .glb) rather than PMTiles.

# Stage the SQLite 3D Tiles archives for the browser (sql.js loader under /sqlite/).
mkdir -p "$OUT/sqlite"
cp -f "$OUT/mesh.sqlite" "$OUT/pointcloud.sqlite" "$OUT/sqlite/" 2>/dev/null || true

echo
echo "Open http://127.0.0.1:8081/ (HTML demo, cesium-pmtiles) in your browser. Ctrl-C to stop."
# Copy the HTML demo page into the output dir so PMTiles resolve under /pm/.
cp "$(dirname "$0")"/index.html "$(dirname "$0")"/main.js "$(dirname "$0")"/style.css "$(dirname "$0")"/sqlite-tiles.js "$OUT/" 2>/dev/null || true
# Serve the output directory (contains pm/ and the HTML page).
python3 -m http.server 8081 --directory "$OUT" >/dev/null 2>&1 &
HTTP_PID=$!
wait $HTTP_PID
