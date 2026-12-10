#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# =============================================================================
# Autonomous Geotagged Drone Photos (EXIF GPS -> OpenDroneMap -> CesiumJS)
# =============================================================================
# 1. Downloads the lightweight public Brighton Beach geotagged drone sample
#    (18 JPEG photos with EXIF GPS, ~62 MiB) into `./input/drone_brighton/` (or
#    uses any local directory via `DRONE_IMAGES_DIR=/path/to/jpegs`).
# 2. Extracts EXIF GPS camera coordinates with `exiftool`, prints bounding box
#    and altitude stats, and writes `./output/drone_demo/camera_positions.geojson`.
# 3. With full mode (default when `--exif-only` is not passed), runs OpenDroneMap
#    via Docker (`opendronemap/odm`) to reconstruct DSM, orthophoto, and dense
#    point cloud, tiles all 3 products with `cesium-tiler`, and if `opensplat`
#    is installed on PATH, also trains a 3D Gaussian Splat and tiles it via
#    `cesium-tiler build-splats`.
# =============================================================================

usage() {
  cat <<'EOF'
Usage: ./recipes/terrain/build_drone_geotagged_demo.sh [--download-only] [--exif-only] [--force-odm] [--serve] [-h|--help]

Options:
  --download-only  Download/extract geotagged drone photos into ./input/drone_brighton/, then exit
  --exif-only      Inspect EXIF GPS tags and export camera_positions.geojson without running Docker ODM
  --force-odm      Re-run OpenDroneMap photogrammetry even if cached ODM outputs exist
  --serve          Launch cesium-viewer automatically after tiling
  -h, --help       Show this help message and exit

Environment overrides:
  DRONE_ZIP_URL     Zip URL containing geotagged drone JPEGs
                    (default: pierotofy/drone_dataset_brighton_beach ~62 MiB, 18 photos)
  DRONE_IMAGES_DIR  Local directory of geotagged drone JPEGs (skips download)
  ODM_IMAGE         Docker image for photogrammetry (default: opendronemap/odm:latest, ~3.5 GiB first pull)
  OPENSPLAT_BIN     Optional OpenSplat binary path (auto-detected on PATH)
  SPLAT_ITERS       OpenSplat training iterations when OPENSPLAT_BIN is available (default: 2000)
  PORT              HTTP port for cesium-viewer when --serve is set (default: 8080)
  SERVE             Set to 1 to launch cesium-viewer automatically
EOF
}

DOWNLOAD_ONLY=0
EXIF_ONLY=0
FORCE_ODM=0
SERVE="${SERVE:-0}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --download-only)
      DOWNLOAD_ONLY=1
      shift
      ;;
    --exif-only)
      EXIF_ONLY=1
      shift
      ;;
    --force-odm)
      FORCE_ODM=1
      shift
      ;;
    --serve)
      SERVE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

TILER="./target/release/cesium-tiler"
VIEWER="./target/release/cesium-viewer"
IN_ROOT="./input/drone_brighton"
WORK="./output/drone_demo"

DRONE_ZIP_URL="${DRONE_ZIP_URL:-https://github.com/pierotofy/drone_dataset_brighton_beach/archive/refs/heads/master.zip}"
DRONE_IMAGES_DIR="${DRONE_IMAGES_DIR:-}"
ODM_IMAGE="${ODM_IMAGE:-opendronemap/odm:latest}"
OPENSPLAT_BIN="${OPENSPLAT_BIN:-$(command -v opensplat || true)}"
SPLAT_ITERS="${SPLAT_ITERS:-2000}"
PORT="${PORT:-8080}"

command -v python3 >/dev/null || { echo "Error: python3 is required" >&2; exit 1; }

mkdir -p "${IN_ROOT}" "${WORK}"

if [[ -n "${DRONE_IMAGES_DIR}" ]]; then
  IMG_DIR="${DRONE_IMAGES_DIR}"
  if [[ ! -d "${IMG_DIR}" ]]; then
    echo "Error: DRONE_IMAGES_DIR '${IMG_DIR}' does not exist" >&2
    exit 1
  fi
  echo "[1/5] Using local geotagged drone image directory: ${IMG_DIR}"
else
  IMG_DIR="${IN_ROOT}/images"
  ZIP_PATH="${IN_ROOT}/brighton_beach.zip"
  if ! find "${IMG_DIR}" -maxdepth 1 -type f \( -iname '*.jpg' -o -iname '*.jpeg' \) 2>/dev/null | grep -q .; then
    command -v curl >/dev/null || { echo "Error: curl is required to download ${DRONE_ZIP_URL}" >&2; exit 1; }
    if [[ ! -s "${ZIP_PATH}" ]]; then
      echo "[1/5] Downloading Brighton Beach geotagged drone dataset (~62 MiB) -> ${ZIP_PATH}..."
      rm -f "${ZIP_PATH}.part"
      curl -fSL -o "${ZIP_PATH}.part" "${DRONE_ZIP_URL}"
      mv "${ZIP_PATH}.part" "${ZIP_PATH}"
    fi
    echo "[1/5] Extracting JPEG photos into ${IMG_DIR}..."
    mkdir -p "${IMG_DIR}"
    python3 - "${ZIP_PATH}" "${IMG_DIR}" <<'PY'
import os, shutil, sys, zipfile

zip_path, dest_dir = sys.argv[1], sys.argv[2]
count = 0
with zipfile.ZipFile(zip_path, "r") as zf:
    for info in zf.infolist():
        if info.is_dir():
            continue
        low = info.filename.lower()
        if low.endswith(".jpg") or low.endswith(".jpeg"):
            out_path = os.path.join(dest_dir, os.path.basename(info.filename))
            with zf.open(info) as src, open(out_path, "wb") as dst:
                shutil.copyfileobj(src, dst)
            count += 1
if count == 0:
    raise SystemExit("No JPEG files found in downloaded archive")
print(f"Extracted {count} JPEG images into {dest_dir}")
PY
  else
    echo "[1/5] Using cached drone images: ${IMG_DIR}"
  fi
fi

if [[ "${DOWNLOAD_ONLY}" == "1" ]]; then
  python3 - "${IMG_DIR}" <<'PY'
import glob, os, sys
imgs = sorted(glob.glob(os.path.join(sys.argv[1], "*.[jJ][pP]*[gG]")))
total_mib = sum(os.path.getsize(p) for p in imgs) / (1024 * 1024)
print(f"Cached drone inputs: {len(imgs)} images, {total_mib:.2f} MiB total")
PY
  exit 0
fi

command -v exiftool >/dev/null || { echo "Error: exiftool is required to inspect GPS EXIF tags" >&2; exit 1; }

echo "[2/5] Extracting EXIF GPS geotags -> ${WORK}/camera_positions.geojson..."
EXIF_JSON="${WORK}/exif_gps.json"
CAM_GEOJSON="${WORK}/camera_positions.geojson"
exiftool -q -json -n -GPSLatitude -GPSLongitude -GPSAltitude -Make -Model -ImageWidth -ImageHeight "${IMG_DIR}" > "${EXIF_JSON}"

MEAN_ORIGIN=$(python3 - "${EXIF_JSON}" "${CAM_GEOJSON}" <<'PY'
import json, os, sys

exif_path, geojson_path = sys.argv[1], sys.argv[2]
with open(exif_path, "r", encoding="utf-8") as f:
    records = json.load(f)

geotagged = []
total_bytes = 0
models = set()
for r in records:
    src = r.get("SourceFile", "")
    if src and os.path.exists(src):
        total_bytes += os.path.getsize(src)
    lat, lon = r.get("GPSLatitude"), r.get("GPSLongitude")
    alt = float(r.get("GPSAltitude", 0.0) or 0.0)
    if lat is None or lon is None:
        continue
    if r.get("Make") or r.get("Model"):
        models.add(f"{r.get('Make', '').strip()} {r.get('Model', '').strip()}".strip())
    geotagged.append({
        "type": "Feature",
        "geometry": {"type": "Point", "coordinates": [float(lon), float(lat), alt]},
        "properties": {
            "file": os.path.basename(src),
            "width": r.get("ImageWidth"),
            "height": r.get("ImageHeight"),
            "camera": f"{r.get('Make', '')} {r.get('Model', '')}".strip(),
        },
    })

if not geotagged:
    raise SystemExit("No EXIF GPSLatitude/GPSLongitude tags found in images")

lons = [f["geometry"]["coordinates"][0] for f in geotagged]
lats = [f["geometry"]["coordinates"][1] for f in geotagged]
alts = [f["geometry"]["coordinates"][2] for f in geotagged]
mean_lon = sum(lons) / len(lons)
mean_lat = sum(lats) / len(lats)
mean_alt = sum(alts) / len(alts)

with open(geojson_path, "w", encoding="utf-8") as f:
    json.dump({"type": "FeatureCollection", "features": geotagged}, f, indent=2)

print(
    f"Images: {len(geotagged)} geotagged ({total_bytes / (1024 * 1024):.2f} MiB) | "
    f"Camera: {', '.join(sorted(models)) or 'Unknown'} | "
    f"BBox WGS84: [{min(lons):.6f}, {min(lats):.6f}, {max(lons):.6f}, {max(lats):.6f}] | "
    f"Alt: {min(alts):.1f}..{max(alts):.1f} m",
    file=sys.stderr,
)
print(f"{mean_lon:.7f},{mean_lat:.7f},{mean_alt:.2f}")
PY
)

if [[ "${EXIF_ONLY}" == "1" ]]; then
  echo "EXIF summary complete (mean camera origin: ${MEAN_ORIGIN})."
  echo "Camera GeoJSON written to: ${CAM_GEOJSON}"
  echo ""
  echo "Next: run the full photogrammetry + tiling pipeline (pulls ~3.5 GiB opendronemap/odm Docker image once):"
  echo "  ./recipes/terrain/build_drone_geotagged_demo.sh --serve"
  exit 0
fi

command -v docker >/dev/null || { echo "Error: docker is required for OpenDroneMap photogrammetry" >&2; exit 1; }
docker info >/dev/null 2>&1 || { echo "Error: Docker daemon is not running or not accessible for this user" >&2; exit 1; }

if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
if [[ "${SERVE}" == "1" && ! -x "${VIEWER}" ]]; then
  echo "[build] Building release binary (cesium-viewer)..."
  cargo build --release -p cesium-viewer
fi

ODM_ROOT="$(cd "${WORK}" && pwd)/odm"
ODM_PROJ="${ODM_ROOT}/project"
DSM_TIF="${ODM_PROJ}/odm_dem/dsm.tif"
ORTHO_TIF="${ODM_PROJ}/odm_orthophoto/odm_orthophoto.tif"
MODEL_LAZ="${ODM_PROJ}/odm_georeferencing/odm_georeferenced_model.laz"

if [[ "${FORCE_ODM}" == "1" || ! -s "${DSM_TIF}" || ! -s "${ORTHO_TIF}" || ! -s "${MODEL_LAZ}" ]]; then
  echo "[3/5] Running OpenDroneMap photogrammetry (${ODM_IMAGE}) on ${IMG_DIR}..."
  mkdir -p "${ODM_PROJ}/images"
  cp -f "${IMG_DIR}"/*.[jJ][pP]*[gG] "${ODM_PROJ}/images/"
  # Clear any partial outputs from an interrupted earlier run and give PoissonRecon a writable cwd (-w /tmp)
  rm -rf "${ODM_PROJ}/odm_meshing" "${ODM_PROJ}/odm_dem" "${ODM_PROJ}/odm_orthophoto" "${ODM_PROJ}/odm_georeferencing" "${ODM_PROJ}/odm_texturing"
  docker run --rm \
    -u "$(id -u):$(id -g)" \
    -w /tmp \
    -e HOME=/tmp \
    -v "${ODM_ROOT}:/datasets" \
    "${ODM_IMAGE}" \
    --project-path /datasets project \
    --dsm \
    --orthophoto-resolution 5 \
    --pc-quality medium \
    --fast-orthophoto \
    --rerun-all \
    --skip-report
else
  echo "[3/5] Using cached OpenDroneMap outputs in ${ODM_PROJ}"
fi

TERRAIN_DB="${WORK}/drone_terrain.sqlite"
ORTHO_DB="${WORK}/drone_ortho.mbtiles"
PC_DB="${WORK}/drone_pointcloud.sqlite"
SPLAT_PLY="${WORK}/drone_splat.ply"
SPLATS_DB="${WORK}/drone_splats.sqlite"

echo "[4/5] Tiling ODM DSM, orthophoto, and dense point cloud into CesiumJS archives..."
rm -f "${TERRAIN_DB}" "${ORTHO_DB}" "${PC_DB}"

"${TILER}" build \
  -i "${DSM_TIF}" \
  -o "${TERRAIN_DB}" \
  --format sqlite \
  --no-config \
  --max-zoom 18 \
  --vertical-datum preserve

"${TILER}" build-imagery \
  -i "${ORTHO_TIF}" \
  -o "${ORTHO_DB}" \
  --tile-format webp \
  --quality 82 \
  --max-zoom 20

"${TILER}" build-pointcloud \
  -i "${MODEL_LAZ}" \
  -o "${PC_DB}" \
  --vertical-datum preserve \
  --leaf-zoom 18 \
  --lod-levels 4 \
  --compression meshopt

VIEWER_ARGS=("${TERRAIN_DB}" "--imagery" "drone=${ORTHO_DB}" "--tiles3d" "points=${PC_DB}")

if [[ -n "${OPENSPLAT_BIN}" && -x "${OPENSPLAT_BIN}" ]]; then
  echo "[4/5] Optional OpenSplat detected (${OPENSPLAT_BIN}) — training 3D Gaussian Splat (${SPLAT_ITERS} iters)..."
  "${OPENSPLAT_BIN}" "${ODM_PROJ}" -n "${SPLAT_ITERS}" -o "${SPLAT_PLY}"
  SPLAT_ORIGIN="${MEAN_ORIGIN}"
  if [[ -s "${ODM_PROJ}/odm_georeferencing/coords.txt" ]] && command -v gdaltransform >/dev/null; then
    SPLAT_ORIGIN=$(python3 - "${ODM_PROJ}/odm_georeferencing/coords.txt" <<'PY'
import subprocess, sys
lines = [l.strip() for l in open(sys.argv[1], encoding="utf-8") if l.strip()]
if len(lines) >= 2:
    srs = lines[0]
    parts = lines[1].split()
    if len(parts) >= 2:
        out = subprocess.check_output(
            ["gdaltransform", "-s_srs", srs, "-t_srs", "EPSG:4326"],
            input=f"{parts[0]} {parts[1]} 0\n",
            text=True,
        ).strip().split()
        if len(out) >= 2:
            print(f"{float(out[0]):.7f},{float(out[1]):.7f},0.0")
            raise SystemExit(0)
raise SystemExit(1)
PY
    ) || SPLAT_ORIGIN="${MEAN_ORIGIN}"
  fi
  rm -f "${SPLATS_DB}"
  "${TILER}" build-splats \
    -i "${SPLAT_PLY}" \
    -o "${SPLATS_DB}" \
    --origin "${SPLAT_ORIGIN}" \
    --up-axis z \
    --vertical-datum preserve \
    --sh-degree 1 \
    --refine replace
  VIEWER_ARGS+=("--tiles3d" "splats=${SPLATS_DB}")
else
  echo "[4/5] OpenSplat binary not found on PATH — skipping optional 3DGS training (set OPENSPLAT_BIN to enable)."
fi

echo "[5/5] Measured input & output sizes:"
python3 - "${IMG_DIR}" "${DSM_TIF}" "${ORTHO_TIF}" "${MODEL_LAZ}" "${TERRAIN_DB}" "${ORTHO_DB}" "${PC_DB}" "${SPLATS_DB}" <<'PY'
import glob, os, sys

img_dir = sys.argv[1]
imgs = glob.glob(os.path.join(img_dir, "*.[jJ][pP]*[gG]"))
img_mib = sum(os.path.getsize(p) for p in imgs) / (1024 * 1024)
print(f"  Input JPEGs ({len(imgs)}) : {img_mib:.2f} MiB")
for label, p in zip(
    ["ODM DSM GeoTIFF", "ODM Orthophoto", "ODM PointCloud", "Terrain SQLite", "Ortho MBTiles", "PointCloud SQLite", "Splats SQLite"],
    sys.argv[2:],
):
    if os.path.exists(p):
        print(f"  {label:<18}: {p} -> {os.path.getsize(p) / (1024 * 1024):.2f} MiB")
PY

echo ""
if [[ "${SERVE}" == "1" ]]; then
  echo "Launching CesiumJS viewer at http://127.0.0.1:${PORT}/ ..."
  exec "${VIEWER}" "${VIEWER_ARGS[@]}" --port "${PORT}"
else
  echo "Ready! Preview reconstructed drone site in CesiumJS:"
  echo "  ${VIEWER} ${VIEWER_ARGS[*]} --port ${PORT}"
fi
