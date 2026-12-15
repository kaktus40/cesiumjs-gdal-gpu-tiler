#!/usr/bin/env bash
# Zero-download benchmark for multi-primitive glTF/GLB material & texture import
# plus default QEM multi-LOD vs --no-qem / --no-atlas in `build-mesh`.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

BIN="${BIN:-./target/release/cesium-tiler}"
if [[ ! -x "${BIN}" ]]; then
  cargo build --release -p cesium-tiler
fi

WORK_DIR="${WORK_DIR:-./output/bench_mesh_gltf}"
rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}"

# Generate a synthetic multi-primitive GLB (2,048 triangles across 2 materials
# with 2 embedded 64x64 PNG textures in bufferViews).
python3 - "${WORK_DIR}/scene.glb" <<'PY'
import json, struct, sys, zlib

def make_png(w, h, rgb):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    raw = b"".join(b"\x00" + bytes(rgb) * w for _ in range(h))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 6))
        + chunk(b"IEND", b"")
    )

grid = 32
positions, uvs, idx0, idx1 = [], [], [], []
for j in range(grid + 1):
    for i in range(grid + 1):
        positions.append((float(i), float(j), 0.25 * ((i + j) % 4)))
        uvs.append((i / grid, j / grid))
for j in range(grid):
    for i in range(grid):
        a = j * (grid + 1) + i
        b, c, d = a + 1, a + grid + 1, a + grid + 2
        target = idx0 if i < grid // 2 else idx1
        target.extend([a, b, c, b, d, c])

png0 = make_png(64, 64, (220, 70, 50))
png1 = make_png(64, 64, (50, 170, 210))

buf = bytearray()
def add_slice(raw):
    off = len(buf)
    buf.extend(raw)
    while len(buf) % 4:
        buf.append(0)
    return off, len(raw)

pos_off, pos_len = add_slice(b"".join(struct.pack("<fff", *p) for p in positions))
uv_off, uv_len = add_slice(b"".join(struct.pack("<ff", *u) for u in uvs))
i0_off, i0_len = add_slice(b"".join(struct.pack("<H", x) for x in idx0))
i1_off, i1_len = add_slice(b"".join(struct.pack("<H", x) for x in idx1))
p0_off, p0_len = add_slice(png0)
p1_off, p1_len = add_slice(png1)

gltf = {
    "asset": {"version": "2.0"},
    "buffers": [{"byteLength": len(buf)}],
    "bufferViews": [
        {"buffer": 0, "byteOffset": pos_off, "byteLength": pos_len},
        {"buffer": 0, "byteOffset": uv_off, "byteLength": uv_len},
        {"buffer": 0, "byteOffset": i0_off, "byteLength": i0_len},
        {"buffer": 0, "byteOffset": i1_off, "byteLength": i1_len},
        {"buffer": 0, "byteOffset": p0_off, "byteLength": p0_len},
        {"buffer": 0, "byteOffset": p1_off, "byteLength": p1_len},
    ],
    "accessors": [
        {"bufferView": 0, "componentType": 5126, "count": len(positions), "type": "VEC3"},
        {"bufferView": 1, "componentType": 5126, "count": len(uvs), "type": "VEC2"},
        {"bufferView": 2, "componentType": 5123, "count": len(idx0), "type": "SCALAR"},
        {"bufferView": 3, "componentType": 5123, "count": len(idx1), "type": "SCALAR"},
    ],
    "images": [
        {"bufferView": 4, "mimeType": "image/png"},
        {"bufferView": 5, "mimeType": "image/png"},
    ],
    "textures": [{"source": 0}, {"source": 1}],
    "materials": [
        {"name": "mat_a", "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}},
        {"name": "mat_b", "pbrMetallicRoughness": {"baseColorTexture": {"index": 1}}},
    ],
    "meshes": [{
        "primitives": [
            {"attributes": {"POSITION": 0, "TEXCOORD_0": 1}, "indices": 2, "material": 0},
            {"attributes": {"POSITION": 0, "TEXCOORD_0": 1}, "indices": 3, "material": 1},
        ]
    }],
}

jbytes = json.dumps(gltf, separators=(",", ":")).encode("utf-8")
while len(jbytes) % 4:
    jbytes += b" "

total = 12 + 8 + len(jbytes) + 8 + len(buf)
with open(sys.argv[1], "wb") as f:
    f.write(struct.pack("<III", 0x46546C67, 2, total))
    f.write(struct.pack("<II", len(jbytes), 0x4E4F534A) + jbytes)
    f.write(struct.pack("<II", len(buf), 0x004E4942) + buf)
PY

run_case() {
  local label="$1"; shift
  local out_dir="${WORK_DIR}/${label}"
  local log_file="${WORK_DIR}/${label}.time"
  rm -rf "${out_dir}"
  /usr/bin/time -f "%e %M" -o "${log_file}" "${BIN}" build-mesh \
    -i "${WORK_DIR}/scene.glb" -o "${out_dir}" \
    --max-tris-per-node 512 "$@" >/dev/null
  local elapsed rss glbs bytes tex_info
  read -r elapsed rss < "${log_file}"
  glbs="$(find "${out_dir}" -name '*.glb' | wc -l)"
  bytes="$(find "${out_dir}" -name '*.glb' -printf '%s\n' | awk '{s+=$1} END{print s+0}')"
  local first_glb
  first_glb="$(find "${out_dir}" -name '*.glb' | sort | head -n 1)"
  tex_info="$(python3 - "${first_glb}" <<'PY'
import json, struct, sys
with open(sys.argv[1], "rb") as f:
    data = f.read()
jlen = struct.unpack("<I", data[12:16])[0]
g = json.loads(data[20:20+jlen])
imgs = g.get("images", [])
print(f"tex={len(imgs)>0} ({imgs[0].get('mimeType','none') if imgs else 'none'})")
PY
)"
  printf "%-22s | glbs=%2d | total=%7.1f KiB | %s | elapsed=%ss | rss=%d MiB\n" \
    "${label}" "${glbs}" "$(awk "BEGIN{print ${bytes}/1024}")" "${tex_info}" "${elapsed}" "$((rss / 1024))"
}

echo "=== Multi-Primitive GLB Benchmark (2x 64x64 embedded PNGs, 2,048 tris) ==="
run_case "leaves_only_no_atlas" --no-qem
run_case "default_qem_webp_atlas" --atlas --atlas-format webp
