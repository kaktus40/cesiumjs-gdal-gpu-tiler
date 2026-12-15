#!/usr/bin/env bash
# Zero-download benchmark on a larger multi-material textured mesh
# (16 materials x 256x256 noisy textures, 16,384 triangles, multi-LOD)
# demonstrating per-tile sub-atlas cropping & interior LOD downsampling.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

BIN="${BIN:-./target/release/cesium-tiler}"
if [[ ! -x "${BIN}" ]]; then
  cargo build --release -p cesium-tiler
fi

WORK_DIR="${WORK_DIR:-./output/bench_mesh_large_atlas}"
rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}"

# Generate 16x 256x256 noisy PPM textures (high-frequency detail so JPEG/WebP
# payloads are realistic) and a 128x128 grid (32,768 triangles? -> 96x96 = 18,432 tris,
# or 64x64 quads = 8,192 tris, 128x64 = 16,384 tris). Let's use 96x96 quads = 18,432 tris.
python3 - "${WORK_DIR}" <<'PY'
import os, sys

work = sys.argv[1]
cols, rows = 4, 4
tex_sz = 256

with open(os.path.join(work, "scene.mtl"), "w") as mtl:
    for m in range(cols * rows):
        ppm_path = os.path.join(work, f"mat_{m}.ppm")
        r_base = (m * 53 + 40) % 256
        g_base = (m * 97 + 70) % 256
        b_base = (m * 139 + 90) % 256
        buf = bytearray(f"P6\n{tex_sz} {tex_sz}\n255\n".encode("ascii"))
        # Deterministic pseudo-random texture detail per pixel
        seed = (m + 1) * 2654435761
        for y in range(tex_sz):
            for x in range(tex_sz):
                seed = (seed * 1664525 + 1013904223) & 0xFFFFFFFF
                n = (seed >> 24) & 0x3F
                buf.append((r_base + ((x ^ y) & 0x3F) + n) & 0xFF)
                buf.append((g_base + ((x + y * 2) & 0x3F) + (n >> 1)) & 0xFF)
                buf.append((b_base + ((y * 3) & 0x3F) + (n >> 2)) & 0xFF)
        with open(ppm_path, "wb") as pf:
            pf.write(buf)
        mtl.write(f"newmtl mat_{m}\nKd 1 1 1\nmap_Kd mat_{m}.ppm\n")

grid = 96
with open(os.path.join(work, "scene.obj"), "w") as obj:
    obj.write("mtllib scene.mtl\n")
    for j in range(grid + 1):
        for i in range(grid + 1):
            z = 0.25 * ((i % 7) - 3) + 0.15 * ((j % 5) - 2)
            obj.write(f"v {i} {j} {z:.3f}\n")
            obj.write(f"vt {i / grid:.6f} {j / grid:.6f}\n")
    cur_mat = -1
    for j in range(grid):
        my = min(rows - 1, (j * rows) // grid)
        for i in range(grid):
            mx = min(cols - 1, (i * cols) // grid)
            m = my * cols + mx
            if m != cur_mat:
                obj.write(f"usemtl mat_{m}\n")
                cur_mat = m
            a = j * (grid + 1) + i + 1
            b, c, d = a + 1, a + grid + 1, a + grid + 2
            obj.write(f"f {a}/{a} {b}/{b} {c}/{c}\n")
            obj.write(f"f {b}/{b} {d}/{d} {c}/{c}\n")
PY

run_case() {
  local label="$1"; shift
  local out_dir="${WORK_DIR}/${label}"
  local log_file="${WORK_DIR}/${label}.time"
  rm -rf "${out_dir}"
  /usr/bin/time -f "%e %M" -o "${log_file}" "${BIN}" build-mesh \
    -i "${WORK_DIR}/scene.obj" -o "${out_dir}" \
    --max-tris-per-node 1024 "$@" >/dev/null
  local elapsed rss glbs bytes avg_kib
  read -r elapsed rss < "${log_file}"
  glbs="$(find "${out_dir}" -name '*.glb' | wc -l)"
  bytes="$(find "${out_dir}" -name '*.glb' -printf '%s\n' | awk '{s+=$1} END{print s+0}')"
  avg_kib="$(awk "BEGIN{print (${bytes}/1024)/${glbs}}")"
  printf "%-22s | glbs=%3d | total=%8.1f KiB | avg/glb=%6.1f KiB | elapsed=%ss | rss=%d MiB\n" \
    "${label}" "${glbs}" "$(awk "BEGIN{print ${bytes}/1024}")" "${avg_kib}" "${elapsed}" "$((rss / 1024))"
}

echo "=== Large Multi-Material Mesh Benchmark (16x 256x256 textures, 18,432 tris, multi-LOD) ==="
run_case "no_atlas"
run_case "subatlas_jpeg" --atlas --atlas-format jpeg
run_case "subatlas_webp" --atlas --atlas-format webp
