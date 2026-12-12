#!/usr/bin/env bash
# Regenerate the lightweight GitHub Pages demo under demo/ from the
# ign_full_pipeline sample archives (work/ign_demo/output/*.sqlite).
#
# The committed demo is intentionally small (quantized-mesh terrain z0..8 +
# WebP imagery + OSM buildings, ~400 KiB total). Heavier LiDAR point-cloud
# (~16 MiB) and SPZ2 Gaussian-splat (~44 MiB) exports are opt-in.
#
# Usage:
#   ./recipes/demos/ign_full_pipeline/run.sh   # build the source .sqlite archives first
#   ./recipes/build_pages_demo.sh              # lightweight demo (default)
#   WITH_HEAVY=1 ./recipes/build_pages_demo.sh # also export LiDAR + splats
#
# Requires: ./target/debug/cesium-export (or $CESIUM_EXPORT), cp/mkdir.
set -euo pipefail
cd "$(dirname "$0")/.."

CESIUM_EXPORT="${CESIUM_EXPORT:-./target/debug/cesium-export}"
SRC_DIR="${SRC_DIR:-work/ign_demo/output}"
OUT_DIR="demo/data"

if [ ! -x "$CESIUM_EXPORT" ]; then
  echo "error: $CESIUM_EXPORT not found/executable. Build it first:" >&2
  echo "  cargo build -p cesium-export" >&2
  exit 1
fi
for f in terrain.sqlite imagery.sqlite tiles3d.sqlite; do
  if [ ! -f "$SRC_DIR/$f" ]; then
    echo "error: $SRC_DIR/$f missing. Generate the sample archives first:" >&2
    echo "  ./recipes/demos/ign_full_pipeline/run.sh" >&2
    exit 1
  fi
done

mkdir -p "$OUT_DIR"
export_layer() { # <sqlite> <dirname>
  echo "exporting $1 -> $OUT_DIR/$2"
  "$CESIUM_EXPORT" -i "$SRC_DIR/$1" -o "$OUT_DIR/$2" --gunzip --resume
}
export_layer terrain.sqlite terrain_mnt
export_layer imagery.sqlite imagery
export_layer tiles3d.sqlite buildings
cp viewer/index.html demo/index.html

if [ "${WITH_HEAVY:-0}" = "1" ]; then
  export_layer pointcloud.sqlite lidar
  export_layer splats.sqlite splats
  cat >&2 <<'EOF'
Heavier layers exported. Add them to demo/layers.json "tilesets":
  {"name": "LiDAR HD RGB", "kind": "pointcloud", "url": "./data/lidar/tileset.json"},
  {"name": "Splats (SPZ2)", "kind": "splats", "url": "./data/splats/tileset.json"}
Note: demo/data/lidar and demo/data/splats are git-ignored by default.
EOF
fi

echo "Demo ready: demo/index.html (serve demo/ with any static HTTP server)."
du -sh "$OUT_DIR"/* 2>/dev/null || true
