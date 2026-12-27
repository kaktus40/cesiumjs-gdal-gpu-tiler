#!/usr/bin/env bash
# Zero-download EXT_mesh_gpu_instancing demo: generates 500 georeferenced tree
# points around Champ-de-Mars (Paris) and packs them into instanced 3D Tiles 1.1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${ROOT}/output/instances_demo"
rm -rf "${OUT}"
mkdir -p "${OUT}"

GEO="${OUT}/trees_paris.geojson"
python3 - <<'PY' "${GEO}"
import json, math, sys

features = []
for i in range(500):
    row = i // 25
    col = i % 25
    lon = 2.288 + col * 0.00025
    lat = 48.856 + row * 0.00018
    features.append({
        "type": "Feature",
        "properties": {
            "yaw": (i * 37) % 360,
            "scale": 0.8 + 0.4 * ((i % 5) / 4.0),
        },
        "geometry": {"type": "Point", "coordinates": [lon, lat, 34.0]},
    })

with open(sys.argv[1], "w") as f:
    json.dump({"type": "FeatureCollection", "features": features}, f)
PY

EXTRA_ARGS=()
if [[ -f "${ROOT}/output/air_gapped_kit/raw/dem.tif" ]]; then
  EXTRA_ARGS+=(--dem "${ROOT}/output/air_gapped_kit/raw/dem.tif")
fi

cargo run --manifest-path "${ROOT}/Cargo.toml" --release --bin cesium-tiler -- build-instances \
  -i "${GEO}" \
  -o "${OUT}/trees_3dtiles" \
  --preset tree --leaf-zoom 17 "${EXTRA_ARGS[@]}"

ls -lh "${OUT}/trees_3dtiles"
