#!/usr/bin/env bash
# Recipe: full end-to-end IGN pipeline.
#
# 1. Downloads (if missing) IGN data for Paris (zone 75): RGE ALTI (terrain),
#    BD ORTHO (imagery), BD TOPO (buildings), LIDAR HD (point cloud).
# 2. Builds terrain, imagery, 3D Tiles (buildings), a LIDAR point cloud, and a
#    photogrammetric mesh (OBJ) with georeferencing/QEM/atlas/SQLite.
# 3. Exports terrain/imagery/buildings to PMTiles (cesium-pmtiles) and serves the HTML
#    demo with serve.py: PMTiles plus a read-only SQLite 3D Tiles API that streams the
#    mesh and point-cloud `.glb` tiles on demand (no cesium-viewer backend needed).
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
# Terrain: reproject the IGN MNT (Lambert-93, NGF-IGN69) to EPSG:4326 so the PMTiles
# writer (cesium-pmtiles) receives in-range tile coordinates. Without a real DEM, a
# synthetic one is generated over the same LiDAR tile extent.
MNT_IN="$(find "$INPUT/lidar" "$INPUT" -maxdepth 3 -name '*mnt*.tif' 2>/dev/null | head -1 || true)"
if [ -z "$MNT_IN" ] && [ -f "input/ign_lidar_hd/LHD_0647-6863_mnt_0m50.tif" ]; then
  MNT_IN="input/ign_lidar_hd/LHD_0647-6863_mnt_0m50.tif"
fi
test -n "$MNT_IN" && echo "MNT:     $MNT_IN"
if [ -n "$MNT_IN" ] && [ -f "$MNT_IN" ] && command -v gdalwarp >/dev/null 2>&1; then
  gdalwarp -q -overwrite -t_srs EPSG:4326 -r bilinear -dstnodata -9999 "$MNT_IN" "$OUT/dem_4326.tif"
  DEM_IN="$OUT/dem_4326.tif"
else
  "$BIN" generate-test-dem -o "$OUT/dem.tif" --west 2.272 --south 48.851 --east 2.288 --north 48.863 --width 513 --height 513 >/dev/null 2>&1
  DEM_IN="$OUT/dem.tif"
fi
ORTHO_IN="$(find "$INPUT/bdortho" \( -name '*.tif' -o -name '*.jp2' \) 2>/dev/null | head -1 || true)"
BATI_IN="$(find "$INPUT/bdtopo" \( -name '*.parquet' -o -name '*.gpkg' -o -name '*.geojson' \) 2>/dev/null | head -1 || true)"
LIDAR_IN="$(find "$INPUT/lidar" \( -name '*.laz' -o -name '*.copc.laz' \) 2>/dev/null | head -1 || true)"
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
  "$BIN" generate-test-dem -o "$OUT/dem.tif" --west 2.272 --south 48.851 --east 2.288 --north 48.863 --width 513 --height 513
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
ds.SetGeoTransform((2.272,(2.288-2.272)/256,0,48.863,0,-(48.863-48.851)/256))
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
  "$BIN" build3dtiles -i "$BATI_IN" -o "$OUT/tiles3d.sqlite" --format sqlite --leaf-zoom 14 --lod-levels 2 --no-gzip --compression quantize --dem "$OUT/terrain.sqlite" 2>&1 | tail -2
else
  python3 - "$OUT/buildings.geojson" <<'PY'
import json,sys
feats=[]
for i in range(20):
    x=2.2735+i*0.0006; y=48.8530+(i%5)*0.0016
    h=12.0+(i*7)%45
    feats.append({"type":"Feature","properties":{"height":h},"geometry":
      {"type":"Polygon","coordinates":[[[x,y],[x+0.002,y],[x+0.002,y+0.002],[x,y+0.002],[x,y]]]}})
json.dump({"type":"FeatureCollection","features":feats}, open(sys.argv[1],'w'))
PY
  "$BIN" build3dtiles -i "$OUT/buildings.geojson" -o "$OUT/tiles3d.sqlite" --format sqlite --leaf-zoom 14 --lod-levels 2 --no-gzip --compression quantize --dem "$OUT/terrain.sqlite" 2>&1 | tail -2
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
  rm -f "$OUT/osm_tiles3d.sqlite"
fi

echo "================ 4. Point cloud + Gaussian splats (LIDAR) ================"
SPLAT_PLY=""
SPLAT_SYNTHETIC=0
if [ -n "$LIDAR_IN" ] && [ -f "$LIDAR_IN" ]; then
  case "$LIDAR_IN" in
    *.ply)
      SPLAT_PLY="$LIDAR_IN"
      ;;
    *)
      echo "Converting LIDAR to point cloud 3D Tiles..."
      # serve.py streams point-cloud tiles on demand, so the browser never loads the
      # archive; decimation now only trades detail for build time/disk (PC_SAMPLE=1 keeps
      # every point, expect a ~240 MiB archive and a longer build).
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
      "$BIN" build-pointcloud -i "$PC_SRC" -o "$OUT/pointcloud.sqlite" --format sqlite --source-srs EPSG:2154 --vertical-datum preserve --no-gzip 2>&1 | tail -2 || echo "pointcloud build skipped"

      # Turn the same LIDAR returns into Gaussian splats: PDAL exports the colourised
      # points as CSV, then las_to_splat_ply.py encodes them as a degree-0 3DGS `.ply`
      # (one isotropic Gaussian per return, LIDAR RGB as SH DC colour).
      if command -v pdal >/dev/null 2>&1; then
        echo "Converting LIDAR to Gaussian splats..."
        SPLAT_CSV="$OUT/lidar_splats.csv"
        cat > "$OUT/pdal_splats.json" <<JSON
{"pipeline":[
 {"type":"readers.las","filename":"$LIDAR_IN"},
 {"type":"filters.decimation","step":${SPLAT_SAMPLE:-32}},
 {"type":"writers.text","filename":"$SPLAT_CSV","order":"X,Y,Z,Red,Green,Blue","keep_unspecified":"false","precision":2}
]}
JSON
        if pdal pipeline "$OUT/pdal_splats.json" 2>&1 | tail -1; then
          SPLAT_PLY="$OUT/lidar_splats.ply"
          python3 "$(dirname "$0")"/las_to_splat_ply.py "$SPLAT_CSV" "$SPLAT_PLY" 2>&1 | tail -1 || SPLAT_PLY=""
          rm -f "$SPLAT_CSV"
        fi
      fi
      ;;
  esac
else
  SPLAT_PLY="$OUT/scene.ply"
  SPLAT_SYNTHETIC=1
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
fi

if [ -n "$SPLAT_PLY" ] && [ -f "$SPLAT_PLY" ]; then
  if [ "$SPLAT_SYNTHETIC" = "1" ]; then
    SPLAT_PLACEMENT=(--origin 2.35,48.85,0)
  else
    SPLAT_PLACEMENT=(--source-srs EPSG:2154)
  fi
  "$BIN" build-splats -i "$SPLAT_PLY" -o "$OUT/splats.sqlite" --format sqlite \
    "${SPLAT_PLACEMENT[@]}" --vertical-datum preserve --leaf-zoom 16 --lod-levels 3 --no-gzip 2>&1 | tail -2 \
    || echo "splats build skipped"
else
  echo "No LIDAR input; skipping Gaussian splats"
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
  --max-tris-per-node 4 --qem-ratio 0.5 --origin 2.2795,48.8570,80 --up-axis y \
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
echo "splats:   $OUT/splats.sqlite (served by serve.py, /api/tileset/splats)"
echo "mesh:     $OUT/mesh.sqlite (served by serve.py, /api/tileset/mesh)"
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
if [ -s "$OUT/osm_tiles3d.sqlite" ]; then
  "$EXPORT" -i "$OUT/osm_tiles3d.sqlite" -o "$OUT/pm" --to-pmtiles "$OUT/pm/osm_buildings.pmtiles" --unpack-meta-json 2>&1 | tail -2 || true
fi
# The mesh and point cloud keep hierarchical (non z/x/y) content, so they cannot be
# packed as a z/x/y PMTiles pyramid. Their `.sqlite` archives are staged under
# `$OUT/sqlite/` and served tile-by-tile by serve.py (`/api/tileset`, `/api/tile`).

# Stage the SQLite 3D Tiles archives for the serve.py tile API.
mkdir -p "$OUT/sqlite"
cp -f "$OUT/mesh.sqlite" "$OUT/pointcloud.sqlite" "$OUT/splats.sqlite" "$OUT/sqlite/" 2>/dev/null || true

echo
echo "Open http://127.0.0.1:8081/ (HTML demo, cesium-pmtiles + SQLite tile API). Ctrl-C to stop."
# Copy the HTML demo page into the output dir so PMTiles resolve under /pm/.
cp "$(dirname "$0")"/index.html "$(dirname "$0")"/main.js "$(dirname "$0")"/style.css "$OUT/" 2>/dev/null || true
# serve.py serves pm/*.pmtiles and the page as static files, and answers /api/tileset and
# /api/tile by querying sqlite/*.sqlite read-only, one tile per request.
python3 "$(dirname "$0")"/serve.py --root "$OUT" --port 8081 >/dev/null 2>&1 &
HTTP_PID=$!
wait $HTTP_PID
