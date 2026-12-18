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

rm -rf "$OUT_DIR/terrain_mnt" "$OUT_DIR/buildings" "$OUT_DIR/lidar" "$OUT_DIR/splats" "$OUT_DIR/tower_splats" "$OUT_DIR/imagery_hr"
mkdir -p "$OUT_DIR"
"$CESIUM_EXPORT" -i "$SRC_DIR/terrain.sqlite" -o "$OUT_DIR/terrain_mnt" --gunzip --resume

echo "Clipping IGN BD TOPO 'batiment' to the demo window (EPSG:2154) and building 3D Tiles..."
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
"$CESIUM_TILER" build3dtiles -i /tmp/pages_demo_batiment_filtered.fgb -o /tmp/pages_demo_bati.sqlite --format sqlite --compression meshopt --leaf-zoom 17 --bbox 2.2810,48.8525,2.2970,48.8660
"$CESIUM_EXPORT" -i /tmp/pages_demo_bati.sqlite -o "$OUT_DIR/buildings" --gunzip

echo "Exporting full LiDAR/splat pyramids (all leaves, z<=16)..."
# Full pyramids are committed now (no z<=15 pruning): the earlier prune removed
# the dense z16 leaf tiles that carry most of the LiDAR detail at demo zoom.
rm -rf /tmp/pages_demo_pc_full /tmp/pages_demo_splats_full
"$CESIUM_EXPORT" -i "$SRC_DIR/pointcloud.sqlite" -o /tmp/pages_demo_pc_full --gunzip --resume
"$CESIUM_EXPORT" -i "$SRC_DIR/splats.sqlite"  -o /tmp/pages_demo_splats_full --gunzip --resume
mkdir -p "$OUT_DIR/lidar" "$OUT_DIR/splats"
cp -a /tmp/pages_demo_pc_full/. "$OUT_DIR/lidar/"
cp -a /tmp/pages_demo_splats_full/. "$OUT_DIR/splats/"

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
"$CESIUM_TILER" build-splats -i /tmp/pages_demo_tower/lidar_tower.ply -o /tmp/pages_demo_tower_splats.sqlite --format sqlite --source-srs EPSG:2154 --vertical-datum preserve --leaf-zoom 17 --lod-levels 3 --no-gzip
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

echo "Building v0.6.0 showcase layers (instances, citygml, ifc) on Champ-de-Mars..."
rm -rf "$OUT_DIR/instances" "$OUT_DIR/citygml" "$OUT_DIR/ifc"
mkdir -p "$OUT_DIR"

python3 - <<'PYEOF'
import json
from pathlib import Path
feats = []
for row in range(6):
    for col in range(6):
        lon = 2.2940 + col * 0.00035
        lat = 48.8556 + row * 0.00022
        feats.append({
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": [lon, lat]},
            "properties": {"species": "Platanus", "scale": 1.15, "yaw": (row * 6 + col) * 23.0}
        })
Path("/tmp/pages_demo_trees.geojson").write_text(json.dumps({"type": "FeatureCollection", "features": feats}))
PYEOF
"$CESIUM_TILER" build-instances -i /tmp/pages_demo_trees.geojson -o "$OUT_DIR/instances" --preset tree --default-alt 78.0 --leaf-zoom 17

cat > /tmp/pages_demo_citygml.gml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:bldg="http://www.opengis.net/citygml/building/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <cityObjectMember>
    <bldg:Building gml:id="CHAMPDEMARS_LOD2">
      <bldg:function>exhibition_pavilion</bldg:function>
      <bldg:measuredHeight>20.0</bldg:measuredHeight>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8562 78.0 2.2955 48.8562 78.0 2.2955 48.8562 93.0 2.2952 48.8562 93.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8562 78.0 2.2955 48.8564 78.0 2.2955 48.8564 93.0 2.2955 48.8562 93.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8564 78.0 2.2952 48.8564 78.0 2.2952 48.8564 93.0 2.2955 48.8564 93.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8564 78.0 2.2952 48.8562 78.0 2.2952 48.8562 93.0 2.2952 48.8564 93.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2952 48.8562 93.0 2.2955 48.8562 93.0 2.2955 48.8563 98.0 2.2952 48.8563 98.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2955 48.8564 93.0 2.2952 48.8564 93.0 2.2952 48.8563 98.0 2.2955 48.8563 98.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
    </bldg:Building>
  </cityObjectMember>
</CityModel>
XML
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
"$CESIUM_TILER" build-ifc -i /tmp/pages_demo_ifc.ifc -o "$OUT_DIR/ifc" --origin "2.2960,48.8563,78.0" --leaf-zoom 17

cp viewer/index.html demo/index.html
echo "Demo ready: demo/index.html (serve demo/ with any static HTTP server)."
du -sh "$OUT_DIR"/* 2>/dev/null || true
