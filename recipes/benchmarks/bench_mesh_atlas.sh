#!/usr/bin/env bash
# Benchmark: build-mesh before vs after texture atlas compositing (--no-atlas vs --atlas jpeg/webp).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

TILER="./target/release/cesium-tiler"
if [[ ! -x "${TILER}" ]]; then
  echo "[build] Building release binary (cesium-tiler)..."
  cargo build --release -p cesium-tiler
fi
command -v python3 >/dev/null || { echo "Error: python3 required" >&2; exit 1; }

WORK="./output/bench_mesh_atlas"
rm -rf "${WORK}"
mkdir -p "${WORK}"

# Generate a synthetic multi-material photogrammetric mesh (4 x 128x128 PPM textures, 2,048 triangles)
python3 - "${WORK}" <<'PY'
import os, sys

d = sys.argv[1]
w, h = 128, 128
palette = [(210, 80, 60), (60, 170, 90), (70, 120, 210), (200, 175, 65)]
with open(os.path.join(d, "scene.mtl"), "w") as mtl:
    for idx, (br, bg, bb) in enumerate(palette):
        tex_name = f"mat_{idx}.ppm"
        px = bytearray()
        for y in range(h):
            for x in range(w):
                chk = 25 if ((x // 16 + y // 16) % 2 == 0) else -20
                px.extend((max(0, min(255, br + chk)), max(0, min(255, bg + chk)), max(0, min(255, bb + chk))))
        with open(os.path.join(d, tex_name), "wb") as tf:
            tf.write(f"P6\n{w} {h}\n255\n".encode() + bytes(px))
        mtl.write(f"newmtl mat_{idx}\nKd 1.0 1.0 1.0\nmap_Kd {tex_name}\n")

nx = 32
ny = 32
with open(os.path.join(d, "scene.obj"), "w") as obj:
    obj.write("mtllib scene.mtl\n")
    for j in range(ny + 1):
        for i in range(nx + 1):
            z = 0.8 * ((i % 5) - 2) * ((j % 5) - 2) * 0.1
            obj.write(f"v {i * 2.0:.3f} {j * 2.0:.3f} {z:.3f}\n")
            obj.write(f"vt {i / nx:.5f} {j / ny:.5f}\n")
    for j in range(ny):
        for i in range(nx):
            mat_id = (2 if j >= ny // 2 else 0) + (1 if i >= nx // 2 else 0)
            obj.write(f"usemtl mat_{mat_id}\n")
            a = j * (nx + 1) + i + 1
            b = a + 1
            c = a + (nx + 1)
            d_idx = c + 1
            obj.write(f"f {a}/{a} {b}/{b} {c}/{c}\n")
            obj.write(f"f {b}/{b} {d_idx}/{d_idx} {c}/{c}\n")
PY

run_case() {
  local label="$1"
  shift
  local out_dir="${WORK}/${label}"
  local tlog="${WORK}/${label}_time.txt"
  /usr/bin/time -v -o "${tlog}" "${TILER}" build-mesh \
    -i "${WORK}/scene.obj" -o "${out_dir}" \
    --max-tris-per-node 512 --qem-ratio 0.5 "$@" >/dev/null
  python3 - "${label}" "${out_dir}" "${tlog}" <<'PY'
import glob, json, os, re, struct, sys

label, out_dir, tlog = sys.argv[1], sys.argv[2], sys.argv[3]
glbs = sorted(glob.glob(os.path.join(out_dir, "**", "*.glb"), recursive=True))
total_bytes = sum(os.path.getsize(p) for p in glbs)
g0 = open(glbs[0], "rb").read()
jl = struct.unpack("<I", g0[12:16])[0]
gj = json.loads(g0[20:20 + jl])
imgs = gj.get("images", [])
mime = imgs[0].get("mimeType") if imgs else "none"
has_tex = "baseColorTexture" in gj["materials"][0]["pbrMetallicRoughness"]
txt = open(tlog).read()
elapsed = re.search(r"Elapsed \(wall clock\) time.*: (.*)", txt).group(1).strip()
rss_mib = int(re.search(r"Maximum resident set size \(kbytes\): (\d+)", txt).group(1)) // 1024
print(f"{label:<22} | glbs={len(glbs):>2} | total={total_bytes/1024:>7.1f} KiB | texture={str(has_tex):<5} ({mime:<10}) | elapsed={elapsed} | rss={rss_mib} MiB")
PY
}

echo "=== Mesh Atlas Before vs After Benchmark (4x 128x128 textures, 2,048 triangles, multi-LOD) ==="
run_case "before_no_atlas"
run_case "after_atlas_jpeg" --atlas --atlas-format jpeg --atlas-quality 80
run_case "after_atlas_webp" --atlas --atlas-format webp --atlas-quality 80

rm -rf "${WORK}"
