#!/usr/bin/env bash
# CityGML 2.0 LoD2 demo: uses CITYGML_FILE / CITYGML_URL if provided (e.g., OGC
# Building_and_garage_LOD2-EPSG25832.gml), otherwise generates a zero-download
# semantic CityGML building (WallSurface + pitched RoofSurface) in Paris and
# exports OGC 3D Tiles 1.1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/citygml_demo"
rm -rf "${OUT}"
mkdir -p "${OUT}"

GML="${OUT}/paris_lod2.gml"
EXTRA_ARGS=()
if [[ -n "${CITYGML_FILE:-}" ]]; then
  GML="${CITYGML_FILE}"
elif [[ -n "${CITYGML_URL:-}" ]]; then
  GML="${OUT}/sample.gml"
  curl -fsSL "${CITYGML_URL}" -o "${GML}"
fi
if [[ -n "${SOURCE_SRS:-}" ]]; then
  EXTRA_ARGS+=(--source-srs "${SOURCE_SRS}")
fi

if [[ "${GML}" == "${OUT}/paris_lod2.gml" ]]; then
cat > "${GML}" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:bldg="http://www.opengis.net/citygml/building/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <cityObjectMember>
    <bldg:Building gml:id="PARIS_LOD2_01">
      <bldg:function>pavilion</bldg:function>
      <bldg:measuredHeight>22.0</bldg:measuredHeight>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2900 48.8580 78.0 2.2903 48.8580 78.0 2.2903 48.8580 94.0 2.2900 48.8580 94.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2903 48.8580 78.0 2.2903 48.8582 78.0 2.2903 48.8582 94.0 2.2903 48.8580 94.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2903 48.8582 78.0 2.2900 48.8582 78.0 2.2900 48.8582 94.0 2.2903 48.8582 94.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:WallSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2900 48.8582 78.0 2.2900 48.8580 78.0 2.2900 48.8580 94.0 2.2900 48.8582 94.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:WallSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2900 48.8580 94.0 2.2903 48.8580 94.0 2.2903 48.8581 100.0 2.2900 48.8581 100.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
      <bldg:boundedBy><bldg:RoofSurface><bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing>
        <gml:posList>2.2903 48.8582 94.0 2.2900 48.8582 94.0 2.2900 48.8581 100.0 2.2903 48.8581 100.0</gml:posList>
      </gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface></bldg:RoofSurface></bldg:boundedBy>
    </bldg:Building>
  </cityObjectMember>
</CityModel>
XML
fi

cargo run --manifest-path "${ROOT}/Cargo.toml" --release --bin cesium-tiler -- build-citygml \
  -i "${GML}" -o "${OUT}/citygml_3dtiles" --leaf-zoom 17 "${EXTRA_ARGS[@]}"

ls -lh "${OUT}/citygml_3dtiles"
