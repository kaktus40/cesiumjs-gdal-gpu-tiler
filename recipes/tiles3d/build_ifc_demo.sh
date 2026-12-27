#!/usr/bin/env bash
# Zero-download IFC (ISO-10303-21 STEP) BIM demo: generates a small pavilion
# (floor slab, walls, columns, roof slab) in Paris and exports OGC 3D Tiles 1.1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/ifc_demo"
rm -rf "${OUT}"
mkdir -p "${OUT}"

IFC="${IFC_FILE:-${OUT}/pavilion.ifc}"
if [[ -z "${IFC_FILE:-}" ]]; then
cat > "${IFC}" <<'STEP'
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('pavilion.ifc','2026-12-18T13:00:00',('cesium-tiler'),('cesium-gpuTiler'),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCCARTESIANPOINT((0.,0.,0.));
#2=IFCDIRECTION((0.,0.,1.));
#3=IFCDIRECTION((1.,0.,0.));
#4=IFCAXIS2PLACEMENT3D(#1,#2,#3);
#5=IFCLOCALPLACEMENT($,#4);
/* Floor slab (10m x 8m x 0.3m) */
#10=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,10.,8.);
#11=IFCEXTRUDEDAREASOLID(#10,#4,#2,0.3);
#12=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#11));
#13=IFCPRODUCTDEFINITIONSHAPE($,$,(#12));
#14=IFCSLAB('0FLR',$,'Ground Slab',$,$,#5,#13,$);
/* South & North walls */
#20=IFCCARTESIANPOINT((0.,-3.85,0.3));
#21=IFCAXIS2PLACEMENT3D(#20,#2,#3);
#22=IFCLOCALPLACEMENT(#5,#21);
#23=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,10.,0.3);
#24=IFCEXTRUDEDAREASOLID(#23,#4,#2,3.2);
#25=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#24));
#26=IFCPRODUCTDEFINITIONSHAPE($,$,(#25));
#27=IFCWALLSTANDARDCASE('0WL_S',$,'South Wall',$,$,#22,#26,$);
#30=IFCCARTESIANPOINT((0.,3.85,0.3));
#31=IFCAXIS2PLACEMENT3D(#30,#2,#3);
#32=IFCLOCALPLACEMENT(#5,#31);
#33=IFCWALLSTANDARDCASE('0WL_N',$,'North Wall',$,$,#32,#26,$);
/* West & East walls */
#40=IFCCARTESIANPOINT((-4.85,0.,0.3));
#41=IFCAXIS2PLACEMENT3D(#40,#2,#3);
#42=IFCLOCALPLACEMENT(#5,#41);
#43=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,0.3,7.4);
#44=IFCEXTRUDEDAREASOLID(#43,#4,#2,3.2);
#45=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#44));
#46=IFCPRODUCTDEFINITIONSHAPE($,$,(#45));
#47=IFCWALLSTANDARDCASE('0WL_W',$,'West Wall',$,$,#42,#46,$);
#50=IFCCARTESIANPOINT((4.85,0.,0.3));
#51=IFCAXIS2PLACEMENT3D(#50,#2,#3);
#52=IFCLOCALPLACEMENT(#5,#51);
#53=IFCWALLSTANDARDCASE('0WL_E',$,'East Wall',$,$,#52,#46,$);
/* Roof slab */
#60=IFCCARTESIANPOINT((0.,0.,3.5));
#61=IFCAXIS2PLACEMENT3D(#60,#2,#3);
#62=IFCLOCALPLACEMENT(#5,#61);
#63=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,10.6,8.6);
#64=IFCEXTRUDEDAREASOLID(#63,#4,#2,0.25);
#65=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#64));
#66=IFCPRODUCTDEFINITIONSHAPE($,$,(#65));
#67=IFCROOF('0ROOF',$,'Terracotta Roof',$,$,#62,#66,$);
ENDSEC;
END-ISO-10303-21;
STEP
fi

cargo run --manifest-path "${ROOT}/Cargo.toml" --release --bin cesium-tiler -- build-ifc \
  -i "${IFC}" -o "${OUT}/ifc_3dtiles" --origin "2.2901,48.8581,78.0" --leaf-zoom 17

ls -lh "${OUT}/ifc_3dtiles"
