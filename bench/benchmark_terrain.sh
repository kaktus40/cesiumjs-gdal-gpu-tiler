#!/usr/bin/env bash
set -euo pipefail

# Reproducible Quantized-Mesh-1.0 Terrain Benchmark (Native Local Binaries)
# Prerequisites (automated):
#   1. Download 3 French IGN RGE ALTI 1m departments via `cesium-ign-downloader`
#      (default: 40 Landes [flat], 29 Finistere [coastal], 73 Savoie [alpine])
#   2. Clone and build native Release binaries of competing open-source tools:
#      - `ctb-tile`    (tum-gis/cesium-terrain-builder)
#      - `tin-terrain` (heremaps/tin-terrain)
#   3. Run each native binary sequentially on all 3 datasets, writing .terrain files
#      directly, and generate CSV + Markdown comparison tables.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CESIUM_TILER_BIN="${CESIUM_TILER_BIN:-${ROOT_DIR}/target/release/cesium-tiler}"
IGN_DL_BIN="${IGN_DL_BIN:-${ROOT_DIR}/target/release/cesium-ign-downloader}"

CTB_REPO="${CTB_REPO:-https://github.com/ahuarte47/cesium-terrain-builder.git}"
CTB_BRANCH="${CTB_BRANCH:-master-quantized-mesh}"
TIN_TERRAIN_REPO="${TIN_TERRAIN_REPO:-https://github.com/heremaps/tin-terrain.git}"

DEPTS="40,29,73"
RESOLUTION="1m"
MIN_ZOOM=0
MAX_ZOOM=""
MAX_ERROR="1.0"
DATA_DIR="${ROOT_DIR}/bench/data"
VENDOR_DIR="${ROOT_DIR}/bench/vendors"
WORK_DIR="${ROOT_DIR}/bench/work"
OUT_DIR="${ROOT_DIR}/bench/results"
TOOLS="cesium-tiler,ctb-tile,tin-terrain"
SKIP_DOWNLOAD=0
SKIP_SETUP=0
RUN_SYNTHETIC=0
WITH_NORMALS=0
CROP_KM=0
DATASETS=()

usage() {
  cat <<EOF
Usage: $0 [options]

Options:
  --depts LIST          Comma-separated French department codes (default: ${DEPTS})
  --resolution RES      IGN RGE ALTI resolution: 1m or 5m (default: ${RESOLUTION})
  --dataset NAME=PATH   Use custom DEM file/dir instead of downloading --depts
  --min-zoom Z          Minimum zoom level (default: ${MIN_ZOOM})
  --max-zoom Z          Maximum zoom level (default: 17 for 1m, 15 for 5m)
  --max-error METERS    Geometric error tolerance at z_max (default: ${MAX_ERROR})
  --tools LIST          Comma-separated tools: cesium-tiler,ctb-tile,tin-terrain
  --with-normals        Enable oct-encoded vertex normals where supported
  --skip-download       Reuse existing bench/data/dept_* without calling cesium-ign-downloader
  --skip-setup          Skip cloning/building local competitor binaries
  --crop-km KM          Crop a central KM x KM square from each department (e.g. 10)
  --synthetic           Generate a synthetic 4096x4096 DEM instead of downloading IGN data
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --depts) DEPTS="$2"; shift 2 ;;
    --resolution) RESOLUTION="$2"; shift 2 ;;
    --dataset) DATASETS+=("$2"); shift 2 ;;
    --min-zoom) MIN_ZOOM="$2"; shift 2 ;;
    --max-zoom) MAX_ZOOM="$2"; shift 2 ;;
    --max-error) MAX_ERROR="$2"; shift 2 ;;
    --tools) TOOLS="$2"; shift 2 ;;
    --with-normals) WITH_NORMALS=1; shift ;;
    --skip-download) SKIP_DOWNLOAD=1; shift ;;
    --skip-setup) SKIP_SETUP=1; shift ;;
    --crop-km) CROP_KM="$2"; shift 2 ;;
    --synthetic) RUN_SYNTHETIC=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

if [[ -z "${MAX_ZOOM}" ]]; then
  if [[ "${RESOLUTION}" == "1m" ]]; then
    MAX_ZOOM=17
  else
    MAX_ZOOM=15
  fi
fi

has_tool_in_list() {
  [[ ",${TOOLS}," == *",$1,"* ]]
}

mkdir -p "${DATA_DIR}" "${VENDOR_DIR}" "${WORK_DIR}" "${OUT_DIR}"

# ---------------------------------------------------------------------------
# Phase 0: Build workspace binaries if needed
# ---------------------------------------------------------------------------
if [[ ! -x "${CESIUM_TILER_BIN}" ]]; then
  echo "-> Building cesium-tiler (release)..."
  cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml" -p cesium-tiler
fi
if [[ "${RUN_SYNTHETIC}" -eq 0 && ${#DATASETS[@]} -eq 0 && "${SKIP_DOWNLOAD}" -eq 0 && ! -x "${IGN_DL_BIN}" ]]; then
  echo "-> Building cesium-ign-downloader (release)..."
  cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml" -p cesium-ign-downloader
fi

# ---------------------------------------------------------------------------
# Phase 1: Download 3 IGN RGE ALTI departments (or synthetic fallback)
# ---------------------------------------------------------------------------
if [[ "${RUN_SYNTHETIC}" -eq 1 && ${#DATASETS[@]} -eq 0 ]]; then
  SYN_DEM="${WORK_DIR}/synthetic_dem.tif"
  if [[ ! -f "${SYN_DEM}" ]]; then
    "${CESIUM_TILER_BIN}" generate-test-dem -o "${SYN_DEM}" --width 4096 --height 4096
  fi
  DATASETS=("synthetic=${SYN_DEM}")
elif [[ ${#DATASETS[@]} -eq 0 ]]; then
  IFS=',' read -ra DEPT_ARR <<< "${DEPTS}"
  for dept in "${DEPT_ARR[@]}"; do
    dept_clean="$(echo "${dept}" | tr -d '[:space:]')"
    dept_zone="$(printf "D%03d" "$((10#${dept_clean}))")"
    dept_dir="${DATA_DIR}/dept_${dept_clean}_${RESOLUTION}"
    mkdir -p "${dept_dir}"
    if [[ "${SKIP_DOWNLOAD}" -eq 0 ]]; then
      existing_rasters="$(find "${dept_dir}" -type f \( -iname '*.tif' -o -iname '*.tiff' -o -iname '*.asc' \) | head -n1 || true)"
      if [[ -z "${existing_rasters}" ]]; then
        echo "-> Downloading IGN RGE ALTI ${RESOLUTION} for ${dept_zone} into ${dept_dir}..."
        "${IGN_DL_BIN}" \
          --resource RGEALTI \
          --resolution "${RESOLUTION}" \
          --format-mnt TIF \
          --zone "${dept_zone}" \
          --output-dir "${dept_dir}" \
          --yes
      else
        echo "-> Reusing existing DEM files in ${dept_dir}"
      fi
    fi
    if [[ "${CROP_KM}" -gt 0 ]]; then
      crop_tif="${WORK_DIR}/dept_${dept_clean}_${RESOLUTION}_${CROP_KM}km.tif"
      if [[ ! -f "${crop_tif}" ]]; then
        echo "-> Cropping central ${CROP_KM}x${CROP_KM} km square for dept_${dept_clean} (${RESOLUTION})..."
        crop_vrt="${WORK_DIR}/dept_${dept_clean}_${RESOLUTION}_crop.vrt"
        find "${dept_dir}" -type f \( -iname '*.tif' -o -iname '*.tiff' -o -iname '*.asc' -o -iname '*.vrt' \) | sort > "${WORK_DIR}/dept_${dept_clean}_${RESOLUTION}_files.txt"
        gdalbuildvrt -input_file_list "${WORK_DIR}/dept_${dept_clean}_${RESOLUTION}_files.txt" "${crop_vrt}" >/dev/null
        read -r cx cy < <(gdalinfo -nomd -noct "${crop_vrt}" | awk -F'[(), ]+' '/^Center/ {print $2, $3; exit}')
        half_m="$(awk -v km="${CROP_KM}" 'BEGIN {printf "%.0f", (km * 1000.0) / 2.0}')"
        ulx="$(awk -v c="${cx}" -v h="${half_m}" 'BEGIN {printf "%.0f", c - h}')"
        uly="$(awk -v c="${cy}" -v h="${half_m}" 'BEGIN {printf "%.0f", c + h}')"
        lrx="$(awk -v c="${cx}" -v h="${half_m}" 'BEGIN {printf "%.0f", c + h}')"
        lry="$(awk -v c="${cy}" -v h="${half_m}" 'BEGIN {printf "%.0f", c - h}')"
        gdal_translate -projwin "${ulx}" "${uly}" "${lrx}" "${lry}" -co COMPRESS=LZW -co TILED=YES "${crop_vrt}" "${crop_tif}" >/dev/null
      fi
      DATASETS+=("dept_${dept_clean}_${CROP_KM}km=${crop_tif}")
    else
      DATASETS+=("dept_${dept_clean}=${dept_dir}")
    fi
  done
fi

# ---------------------------------------------------------------------------
# Phase 2: Clone and compile native local binaries for competing repositories
# ---------------------------------------------------------------------------
CTB_BIN="${CTB_BIN:-$(command -v ctb-tile || true)}"
TIN_TERRAIN_BIN="${TIN_TERRAIN_BIN:-$(command -v tin-terrain || true)}"

if [[ "${SKIP_SETUP}" -eq 0 ]]; then
  if has_tool_in_list "ctb-tile" && [[ -z "${CTB_BIN}" ]]; then
    ctb_dir="${VENDOR_DIR}/cesium-terrain-builder"
    ctb_prefix="${VENDOR_DIR}/ctb-install"
    if [[ ! -d "${ctb_dir}/.git" ]]; then
      echo "-> Cloning ahuarte47/cesium-terrain-builder (${CTB_BRANCH})..."
      git clone -b "${CTB_BRANCH}" --depth 1 "${CTB_REPO}" "${ctb_dir}"
    fi
    if [[ ! -x "${ctb_prefix}/bin/ctb-tile" ]]; then
      echo "-> Building ctb-tile (Release)..."
      cmake -S "${ctb_dir}" -B "${ctb_dir}/build" -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="${ctb_prefix}"
      cmake --build "${ctb_dir}/build" -j"$(nproc)"
      cmake --install "${ctb_dir}/build"
    fi
    CTB_BIN="${ctb_prefix}/bin/ctb-tile"
    export LD_LIBRARY_PATH="${ctb_prefix}/lib:${ctb_prefix}/lib64:${LD_LIBRARY_PATH:-}"
  fi

  if has_tool_in_list "tin-terrain" && [[ -z "${TIN_TERRAIN_BIN}" ]]; then
    tin_dir="${VENDOR_DIR}/tin-terrain"
    if [[ ! -d "${tin_dir}/.git" ]]; then
      echo "-> Cloning heremaps/tin-terrain..."
      git clone --depth 1 "${TIN_TERRAIN_REPO}" "${tin_dir}"
    fi
    tin_candidate="$(find "${tin_dir}/build" -type f -name tin-terrain -perm -111 2>/dev/null | head -n1 || true)"
    if [[ -z "${tin_candidate}" ]]; then
      echo "-> Building tin-terrain (Release)..."
      # Fix removed boost::filesystem::extension() on Boost >= 1.85
      sed -i 's/boost::filesystem::extension(\([^)]*\))/boost::filesystem::path(\1).extension().string()/g' "${tin_dir}/src/cmd.cpp"
      cmake -S "${tin_dir}" -B "${tin_dir}/build" -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5
      cmake --build "${tin_dir}/build" -j"$(nproc)"
      tin_candidate="$(find "${tin_dir}/build" -type f -name tin-terrain -perm -111 2>/dev/null | head -n1 || true)"
    fi
    TIN_TERRAIN_BIN="${tin_candidate}"
  fi
fi

# Detect GNU time for Max RSS & CPU %
GNU_TIME=""
if command -v /usr/bin/time >/dev/null 2>&1 && /usr/bin/time -v true >/dev/null 2>&1; then
  GNU_TIME="/usr/bin/time"
fi

CROP_SUFFIX=""
if [[ "${CROP_KM}" -gt 0 ]]; then
  CROP_SUFFIX="_${CROP_KM}km"
fi
CSV_FILE="${OUT_DIR}/results_${RESOLUTION}${CROP_SUFFIX}_z${MAX_ZOOM}.csv"
MD_FILE="${OUT_DIR}/RESULTS_${RESOLUTION}${CROP_SUFFIX}_z${MAX_ZOOM}.md"
echo "dataset,tool,status,prep_s,run_s,total_s,max_rss_mib,cpu_pct,tiles,tiles_per_s,disk_bytes,disk_human,avg_tile_kib" > "${CSV_FILE}"

CPU_MODEL="$(LC_ALL=C lscpu 2>/dev/null | awk -F: '/Model name/ {gsub(/^[ \t]+/, "", $2); print $2; exit}' || uname -m)"
RAM_TOTAL="$(free -h 2>/dev/null | awk '/Mem:/ {print $2}' || echo "unknown")"
GPU_MODEL="$(nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null | head -n1 || echo "none/vulkan")"

cat > "${MD_FILE}" <<EOF
# Quantized-Mesh-1.0 Terrain Benchmark Results (Native Local Binaries)

- **Date**: $(date -u +"%Y-%m-%d %H:%M UTC")
- **CPU**: ${CPU_MODEL} ($(nproc) threads)
- **RAM**: ${RAM_TOTAL}
- **GPU**: ${GPU_MODEL}
- **Resolution**: \`${RESOLUTION}\` | **Zoom range**: \`z=${MIN_ZOOM}..=${MAX_ZOOM}\` | **Max error**: \`${MAX_ERROR} m\` | **Normals**: \`$([[ "${WITH_NORMALS}" -eq 1 ]] && echo "yes" || echo "no")\`

| Dataset | Tool | Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | CPU (%) | Tiles | Speed (tiles/s) | Disk Size | Avg Tile (KiB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
EOF

run_measured() {
  local log_file="$1"
  local time_file="$2"
  shift 2
  local t0 t1 rc=0
  t0="$(date +%s.%N)"
  if [[ -n "${GNU_TIME}" ]]; then
    "${GNU_TIME}" -v -o "${time_file}" "$@" > "${log_file}" 2>&1 || rc=$?
  else
    "$@" > "${log_file}" 2>&1 || rc=$?
    : > "${time_file}"
  fi
  t1="$(date +%s.%N)"
  awk -v a="${t0}" -v b="${t1}" 'BEGIN {printf "%.2f", b - a}'
  return "${rc}"
}

extract_metric() {
  local time_file="$1"
  local pattern="$2"
  local default_val="$3"
  if [[ -s "${time_file}" ]]; then
    local val
    val="$(awk -F: -v pat="${pattern}" '$0 ~ pat {gsub(/^[ \t]+|[% \t]+$/, "", $2); print $2; exit}' "${time_file}")"
    echo "${val:-${default_val}}"
  else
    echo "${default_val}"
  fi
}

prepare_reprojected_tif() {
  local ds_name="$1"
  local input_path="$2"
  local epsg="$3"
  local prep_dir="${WORK_DIR}/${ds_name}_prep"
  local out_tif="${prep_dir}/dem_${epsg}.tif"
  mkdir -p "${prep_dir}"

  if [[ -f "${out_tif}" ]]; then
    echo "0.00"
    return 0
  fi

  local t0 t1
  t0="$(date +%s.%N)"
  if [[ -d "${input_path}" ]]; then
    local file_list="${prep_dir}/inputs.txt"
    if [[ ! -f "${prep_dir}/source.vrt" ]]; then
      find "${input_path}" -type f \( -iname '*.tif' -o -iname '*.tiff' -o -iname '*.asc' -o -iname '*.vrt' \) | sort > "${file_list}"
      gdalbuildvrt -input_file_list "${file_list}" "${prep_dir}/source.vrt" > "${prep_dir}/prep_${epsg}.log" 2>&1
    fi
    gdalwarp -t_srs "EPSG:${epsg}" -r bilinear -multi -wo NUM_THREADS=ALL_CPUS -co COMPRESS=LZW -co TILED=YES -co BIGTIFF=IF_SAFER "${prep_dir}/source.vrt" "${out_tif}" >> "${prep_dir}/prep_${epsg}.log" 2>&1
  else
    gdalwarp -t_srs "EPSG:${epsg}" -r bilinear -multi -wo NUM_THREADS=ALL_CPUS -co COMPRESS=LZW -co TILED=YES -co BIGTIFF=IF_SAFER "${input_path}" "${out_tif}" > "${prep_dir}/prep_${epsg}.log" 2>&1
  fi
  t1="$(date +%s.%N)"
  awk -v a="${t0}" -v b="${t1}" 'BEGIN {printf "%.2f", b - a}'
}

record_result() {
  local ds_name="$1" tool="$2" status="$3" prep_s="$4" run_s="$5" time_file="$6" out_path="$7"
  local total_s max_rss_kb max_rss_mib cpu_pct tiles tiles_per_s disk_bytes disk_human avg_kib
  total_s="$(awk -v p="${prep_s}" -v r="${run_s}" 'BEGIN {printf "%.2f", p + r}')"
  max_rss_kb="$(extract_metric "${time_file}" "Maximum resident set size" "0")"
  max_rss_mib="$(awk -v k="${max_rss_kb}" 'BEGIN {printf "%.1f", k / 1024.0}')"
  cpu_pct="$(extract_metric "${time_file}" "Percent of CPU this job got" "0")"

  if [[ -d "${out_path}" ]]; then
    tiles="$(find "${out_path}" -type f -name '*.terrain' | wc -l | tr -d ' ')"
    disk_bytes="$(du -sb "${out_path}" | awk '{print $1}')"
    disk_human="$(LC_ALL=C du -sh "${out_path}" | awk '{print $1}')"
  else
    tiles=0
    disk_bytes=0
    disk_human="0B"
  fi

  tiles_per_s="$(awk -v n="${tiles}" -v t="${run_s}" 'BEGIN {if (t > 0) printf "%.1f", n / t; else print "0.0"}')"
  avg_kib="$(awk -v b="${disk_bytes}" -v n="${tiles}" 'BEGIN {if (n > 0) printf "%.2f", (b / 1024.0) / n; else print "0.00"}')"

  echo "${ds_name},${tool},${status},${prep_s},${run_s},${total_s},${max_rss_mib},${cpu_pct},${tiles},${tiles_per_s},${disk_bytes},${disk_human},${avg_kib}" >> "${CSV_FILE}"
  echo "| ${ds_name} | ${tool} (${status}) | ${prep_s} | ${run_s} | ${total_s} | ${max_rss_mib} | ${cpu_pct} | ${tiles} | ${tiles_per_s} | ${disk_human} | ${avg_kib} |" >> "${MD_FILE}"
}

# ---------------------------------------------------------------------------
# Phase 3: Run each native binary sequentially on every dataset
# ---------------------------------------------------------------------------
for entry in "${DATASETS[@]}"; do
  ds_name="${entry%%=*}"
  ds_path="${entry#*=}"
  echo "=== Dataset: ${ds_name} (${ds_path}) ==="

  # 1. cesium-tiler (direct .terrain directory output, reads native CRS directly)
  if has_tool_in_list "cesium-tiler"; then
    out_ct="${WORK_DIR}/${ds_name}/cesium-tiler"
    rm -rf "${out_ct}" && mkdir -p "${out_ct}"
    extra_flags=(--vertical-datum preserve)
    if [[ "${WITH_NORMALS}" -eq 1 ]]; then
      extra_flags+=(--normals)
    else
      extra_flags+=(--no-normals)
    fi
    echo "-> Running cesium-tiler..."
    status="ok"
    run_s="$(run_measured "${WORK_DIR}/${ds_name}_cesium-tiler.log" "${WORK_DIR}/${ds_name}_cesium-tiler.time" \
      "${CESIUM_TILER_BIN}" --no-config build -i "${ds_path}" -o "${out_ct}" --format dir \
      --min-zoom "${MIN_ZOOM}" --max-zoom "${MAX_ZOOM}" --max-error "${MAX_ERROR}" "${extra_flags[@]}")" || status="failed"
    record_result "${ds_name}" "cesium-tiler" "${status}" "0.00" "${run_s}" "${WORK_DIR}/${ds_name}_cesium-tiler.time" "${out_ct}"
  fi

  # 2. ctb-tile (tum-gis/cesium-terrain-builder, requires EPSG:4326)
  if has_tool_in_list "ctb-tile"; then
    if [[ -n "${CTB_BIN}" && -x "${CTB_BIN}" ]]; then
      prep_4326_s="0.00"
      tif_4326="${WORK_DIR}/${ds_name}_prep/dem_4326.tif"
      if command -v gdalwarp >/dev/null 2>&1; then
        echo "-> Preparing EPSG:4326 GeoTIFF for ctb-tile..."
        prep_4326_s="$(prepare_reprojected_tif "${ds_name}" "${ds_path}" "4326")"
      fi
      if [[ -f "${tif_4326}" ]]; then
        out_ctb="${WORK_DIR}/${ds_name}/ctb-tile"
        rm -rf "${out_ctb}" && mkdir -p "${out_ctb}"
        ctb_args=(-f Mesh -C -s "${MAX_ZOOM}" -e "${MIN_ZOOM}" -o "${out_ctb}")
        if [[ "${WITH_NORMALS}" -eq 1 ]]; then
          ctb_args=(-N "${ctb_args[@]}")
        fi
        echo "-> Running ctb-tile (${CTB_BIN})..."
        status="ok"
        run_s="$(run_measured "${WORK_DIR}/${ds_name}_ctb.log" "${WORK_DIR}/${ds_name}_ctb.time" \
          "${CTB_BIN}" "${ctb_args[@]}" "${tif_4326}")" || status="failed"
        record_result "${ds_name}" "ctb-tile" "${status}" "${prep_4326_s}" "${run_s}" "${WORK_DIR}/${ds_name}_ctb.time" "${out_ctb}"
      fi
    else
      echo "Skipping ctb-tile: binary not found." >&2
    fi
  fi

  # 3. tin-terrain (heremaps/tin-terrain, requires EPSG:3857 Web Mercator)
  if has_tool_in_list "tin-terrain"; then
    if [[ -n "${TIN_TERRAIN_BIN}" && -x "${TIN_TERRAIN_BIN}" ]]; then
      prep_3857_s="0.00"
      tif_3857="${WORK_DIR}/${ds_name}_prep/dem_3857.tif"
      if command -v gdalwarp >/dev/null 2>&1; then
        echo "-> Preparing EPSG:3857 (Web Mercator) GeoTIFF for tin-terrain..."
        prep_3857_s="$(prepare_reprojected_tif "${ds_name}" "${ds_path}" "3857")"
      fi
      if [[ -f "${tif_3857}" ]]; then
        out_tin="${WORK_DIR}/${ds_name}/tin-terrain"
        rm -rf "${out_tin}" && mkdir -p "${out_tin}"
        echo "-> Running tin-terrain (${TIN_TERRAIN_BIN})..."
        status="ok"
        run_s="$(run_measured "${WORK_DIR}/${ds_name}_tin.log" "${WORK_DIR}/${ds_name}_tin.time" \
          "${TIN_TERRAIN_BIN}" dem2tintiles --input "${tif_3857}" --output-dir "${out_tin}" \
          --max-zoom "${MAX_ZOOM}" --min-zoom "${MIN_ZOOM}" --max-error "${MAX_ERROR}")" || status="failed"
        record_result "${ds_name}" "tin-terrain" "${status}" "${prep_3857_s}" "${run_s}" "${WORK_DIR}/${ds_name}_tin.time" "${out_tin}"
      fi
    else
      echo "Skipping tin-terrain: binary not found." >&2
    fi
  fi
done

cp "${CSV_FILE}" "${OUT_DIR}/results.csv"
cp "${MD_FILE}" "${OUT_DIR}/RESULTS.md"

echo ""
echo "Benchmark complete:"
echo "  CSV     : ${CSV_FILE}"
echo "  Markdown: ${MD_FILE}"
cat "${MD_FILE}"
