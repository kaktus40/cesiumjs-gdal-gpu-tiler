#!/usr/bin/env bash
# End-to-end runnable recipe: create a multi-layer EPSG:2154 GeoPackage (.gpkg)
# with buildings, vegetation, and an extra ignored layer, ingest selected layers
# via `cesium-tiler build3dtiles --layer batiment,vegetation`, and verify
# `EXT_structural_metadata` + geometry with `audit-archives --strict-native`.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/output/gpkg_demo"
GPKG="$OUT/paris_multi.gpkg"
OUT_TILES="$OUT/tiles3d_gpkg"

rm -rf "$OUT"
mkdir -p "$OUT"

echo "=== 1. Creating multi-layer EPSG:2154 GeoPackage ($GPKG) ==="
python3 - <<'PY' "$GPKG"
import os, sys
from osgeo import ogr, osr

gpkg_path = sys.argv[1]
drv = ogr.GetDriverByName("GPKG")
ds = drv.CreateDataSource(gpkg_path)
srs = osr.SpatialReference()
srs.ImportFromEPSG(2154)

def make_poly(coords, z=35.0):
    ring = ogr.Geometry(ogr.wkbLinearRing)
    for x, y in coords:
        ring.AddPoint(x, y, z)
    poly = ogr.Geometry(ogr.wkbPolygon25D)
    poly.AddGeometry(ring)
    return poly

# Layer 1: batiment (2 buildings around Eiffel Tower in Lambert-93)
l_bat = ds.CreateLayer("batiment", srs, ogr.wkbPolygon25D)
l_bat.CreateField(ogr.FieldDefn("hauteur", ogr.OFTReal))
l_bat.CreateField(ogr.FieldDefn("usage_1", ogr.OFTString))
for idx, (cx, cy, h, usage) in enumerate([
    (648200.0, 6862200.0, 24.0, "Résidentiel"),
    (648260.0, 6862230.0, 38.0, "Commercial"),
]):
    f = ogr.Feature(l_bat.GetLayerDefn())
    f.SetField("hauteur", h)
    f.SetField("usage_1", usage)
    f.SetGeometry(make_poly([
        (cx - 12, cy - 10), (cx + 12, cy - 10),
        (cx + 12, cy + 10), (cx - 12, cy + 10), (cx - 12, cy - 10)
    ], 35.0 + h))
    l_bat.CreateFeature(f)

# Layer 2: vegetation (wooded park patch)
l_veg = ds.CreateLayer("vegetation", srs, ogr.wkbPolygon25D)
l_veg.CreateField(ogr.FieldDefn("hauteur", ogr.OFTReal))
l_veg.CreateField(ogr.FieldDefn("nature", ogr.OFTString))
fv = ogr.Feature(l_veg.GetLayerDefn())
fv.SetField("hauteur", 8.0)
fv.SetField("nature", "Parc urbain")
fv.SetGeometry(make_poly([
    (648300.0, 6862180.0), (648340.0, 6862180.0),
    (648340.0, 6862220.0), (648300.0, 6862220.0), (648300.0, 6862180.0)
], 43.0))
l_veg.CreateFeature(fv)

# Layer 3: extra_ignored (filtered out by --layer)
l_ign = ds.CreateLayer("extra_ignored", srs, ogr.wkbPolygon)
fi = ogr.Feature(l_ign.GetLayerDefn())
fi.SetGeometry(make_poly([
    (648400.0, 6862300.0), (648420.0, 6862300.0),
    (648420.0, 6862320.0), (648400.0, 6862320.0), (648400.0, 6862300.0)
]))
l_ign.CreateFeature(fi)
ds = None
print(f"Created {gpkg_path}")
PY

echo "=== 2. Tiling selected GPKG layers (--layer batiment,vegetation) ==="
cargo run --manifest-path "$ROOT/Cargo.toml" --release --bin cesium-tiler -- \
    build3dtiles -i "$GPKG" -o "$OUT_TILES" --format dir \
    --layer batiment,vegetation --leaf-zoom 16 --lod-levels 2

echo "=== 3. Strict cesium-native validation ==="
cargo run --manifest-path "$ROOT/script/audit_archives/Cargo.toml" -- \
    -i "$OUT_TILES" --strict-native
