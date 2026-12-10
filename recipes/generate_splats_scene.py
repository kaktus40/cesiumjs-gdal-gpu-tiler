#!/usr/bin/env python3
"""Generate a synthetic 10,000-splat scene in ply, splat, and spz formats."""
import math
import random
import struct
import sys

def main():
    if len(sys.argv) != 4:
        print("Usage: generate_splats_scene.py <ply_path> <splat_path> <spz_path>", file=sys.stderr)
        sys.exit(1)

    ply_path, splat_path, spz_path = sys.argv[1], sys.argv[2], sys.argv[3]
    rng = random.Random(101)
    c0 = 0.28209479177387814

    rows = []
    for i in range(10000):
        t = i / 10000.0
        if i < 4000:
            x = rng.uniform(-60.0, 60.0)
            z = rng.uniform(-60.0, 60.0)
            y = 0.2 + 0.3 * math.sin(x * 0.1)
            r, g, b = 0.68, 0.65, 0.60
            sx, sy, sz = 0.70, 0.10, 0.70
            op_lin = 0.90
        elif i < 8000:
            ang = t * math.tau * 8.0
            rad = 10.0 + (i % 7) * 0.8
            x = math.cos(ang) * rad
            z = math.sin(ang) * rad
            y = ((i - 4000) / 4000.0) * 36.0
            r, g, b = 0.88, 0.76, 0.56
            sx, sy, sz = 0.42, 0.55, 0.42
            op_lin = 0.94
        else:
            cx = 28.0 if i % 2 == 0 else -28.0
            cz = 24.0 if (i // 2) % 2 == 0 else -24.0
            x = cx + rng.uniform(-7.0, 7.0)
            z = cz + rng.uniform(-7.0, 7.0)
            y = rng.uniform(3.0, 14.0)
            r, g, b = 0.22, 0.58, 0.26
            sx, sy, sz = 0.55, 0.40, 0.55
            op_lin = 0.86

        fdc = ((r - 0.5) / c0, (g - 0.5) / c0, (b - 0.5) / c0)
        op_logit = math.log(op_lin / (1.0 - op_lin))
        frest = [0.015 * math.sin(j + i * 0.01) for j in range(45)]
        rot_wxyz = (1.0, 0.0, 0.0, 0.0)
        rows.append((x, y, z, *fdc, *frest, op_logit, math.log(sx), math.log(sy), math.log(sz),
                     *rot_wxyz, r, g, b, op_lin, sx, sy, sz))

    # Write .ply
    hdr = "ply\n"
    hdr += "format binary_little_endian 1.0\n"
    hdr += f"element vertex {len(rows)}\n"
    hdr += "property float x\n"
    hdr += "property float y\n"
    hdr += "property float z\n"
    hdr += "property float f_dc_0\n"
    hdr += "property float f_dc_1\n"
    hdr += "property float f_dc_2\n"
    hdr += "".join(f"property float f_rest_{k}\n" for k in range(45))
    hdr += "property float opacity\n"
    hdr += "property float scale_0\n"
    hdr += "property float scale_1\n"
    hdr += "property float scale_2\n"
    hdr += "property float rot_0\n"
    hdr += "property float rot_1\n"
    hdr += "property float rot_2\n"
    hdr += "property float rot_3\n"
    hdr += "end_header\n"

    with open(ply_path, "wb") as fp:
        fp.write(hdr.encode("ascii"))
        for row in rows:
            fp.write(struct.pack("<" + "f" * 66, *row))

    # Write .splat (32-byte records)
    # Row layout: [x,y,z, fdc0,fdc1,fdc2, rest[45], opacity, logsx, logsy, logsz, 
    #               logrotw, logrotx, logroty, logrotz, r,g,b, op_lin, sx,sy,sz]
    # We pack: pos(3 floats) + scale(3 floats, exp of logs) + rgba(4 bytes) + rot(4 u8) = 32 bytes
    with open(splat_path, "wb") as fs:
        for row in rows:
            # Position
            pos = (row[0], row[1], row[2])
            # Scale: stored as log(sx), log(sy), log(sz) at indices 52,53,54
            sx = math.exp(row[52]) if len(row) > 52 else 1.0
            sy = math.exp(row[53]) if len(row) > 53 else 1.0
            sz = math.exp(row[54]) if len(row) > 54 else 1.0
            # RGBA: r,g,b at indices 59,60,61; op_lin at index 62
            r = int(row[59] * 255) if len(row) > 59 else 0
            g = int(row[60] * 255) if len(row) > 60 else 0
            b = int(row[61] * 255) if len(row) > 61 else 0
            op_lin = int(row[62] * 255) if len(row) > 62 else 0
            # Quaternion: stored as log(qw), log(qx), log(qy), log(qz) at indices 55,56,57,58
            # Round to [0,255] same convention as .splat format
            qw = int(min(255, max(0, round(row[55] * 128 + 128)))) if len(row) > 55 else 128
            qx = int(min(255, max(0, round(row[56] * 128 + 128)))) if len(row) > 56 else 128
            qy = int(min(255, max(0, round(row[57] * 128 + 128)))) if len(row) > 57 else 128
            qz = int(min(255, max(0, round(row[58] * 128 + 128)))) if len(row) > 58 else 128
            rot_u8 = (qw, qx, qy, qz)
            fs.write(struct.pack("<ffffffBBBBBBBB",
                *pos,                          # pos (3 floats)
                sx, sy, sz,                    # scale (3 floats)
                r, g, b, op_lin,               # rgba (4 bytes)
                *rot_u8))                        # rot (4 u8 bytes)

    # Write .spz (32-byte records, same layout as .splat)
    with open(spz_path, "wb") as fz:
        for row in rows:
            # Position
            pos = (row[0], row[1], row[2])
            # Scale: stored as log(sx), log(sy), log(sz) at indices 52,53,54
            sx = math.exp(row[52]) if len(row) > 52 else 1.0
            sy = math.exp(row[53]) if len(row) > 53 else 1.0
            sz = math.exp(row[54]) if len(row) > 54 else 1.0
            # RGBA: r,g,b at indices 59,60,61; op_lin at index 62
            r = int(row[59] * 255) if len(row) > 59 else 0
            g = int(row[60] * 255) if len(row) > 60 else 0
            b = int(row[61] * 255) if len(row) > 61 else 0
            op_lin = int(row[62] * 255) if len(row) > 62 else 0
            # Quaternion: stored as log(qw), log(qx), log(qy), log(qz) at indices 55,56,57,58
            # Round to [0,255] same convention as .splat format
            qw = int(min(255, max(0, round(row[55] * 128 + 128)))) if len(row) > 55 else 128
            qx = int(min(255, max(0, round(row[56] * 128 + 128)))) if len(row) > 56 else 128
            qy = int(min(255, max(0, round(row[57] * 128 + 128)))) if len(row) > 57 else 128
            qz = int(min(255, max(0, round(row[58] * 128 + 128)))) if len(row) > 58 else 128
            rot_u8 = (qw, qx, qy, qz)
            fz.write(struct.pack("<ffffffBBBBBBBB",
                *pos,                          # pos (3 floats)
                sx, sy, sz,                    # scale (3 floats)
                r, g, b, op_lin,               # rgba (4 bytes)
                *rot_u8))                        # rot (4 u8 bytes)

if __name__ == "__main__":
    main()