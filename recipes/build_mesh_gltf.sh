#!/usr/bin/env bash
# Recipe: build-mesh from a glTF 2.0 (.glb) input (no downloads).
set -euo pipefail

BIN="${BIN:-./target/debug/cesium-tiler}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

python3 - "$TMP" <<'PY'
import struct, json, sys
d = sys.argv[1]
pos = [0.0,0.0,0.0, 10.0,0.0,0.0, 0.0,10.0,0.0, 10.0,10.0,0.0,
       0.0,0.0,5.0, 10.0,0.0,5.0, 0.0,10.0,5.0, 10.0,10.0,5.0]
buf = struct.pack('<%df' % len(pos), *pos) + struct.pack('<12H', 0,1,2, 1,3,2, 4,5,6, 5,7,6)
while len(buf) % 4:
    buf += b'\x00'
json_obj = {
 "asset":{"version":"2.0"},
 "scene":0, "scenes":[{"nodes":[0]}], "nodes":[{"mesh":0}],
 "meshes":[{"primitives":[{"attributes":{"POSITION":0},"indices":1}]}],
 "accessors":[
   {"bufferView":0,"componentType":5126,"count":8,"type":"VEC3","min":[0,0,0],"max":[10,10,5]},
   {"bufferView":1,"componentType":5123,"count":12,"type":"SCALAR"}
 ],
 "bufferViews":[
   {"buffer":0,"byteOffset":0,"byteLength":len(pos)*4,"target":34962},
   {"buffer":0,"byteOffset":len(pos)*4,"byteLength":24,"target":34963}
 ],
 "buffers":[{"byteLength":len(buf)}]
}
jb = json.dumps(json_obj).encode()
while len(jb) % 4:
    jb += b' '
total = 12 + 8 + len(jb) + 8 + len(buf)
out = struct.pack('<III', 0x46546C67, 2, total)
out += struct.pack('<II', len(jb), 0x4E4F534A) + jb
out += struct.pack('<II', len(buf), 0x004E4942) + buf
open(d + '/mesh.glb', 'wb').write(out)
print('written')
PY

OUT="$TMP/out"
"$BIN" build-mesh -i "$TMP/mesh.glb" -o "$OUT" --max-tris-per-node 4
echo "--- files ---"
find "$OUT" -type f | head