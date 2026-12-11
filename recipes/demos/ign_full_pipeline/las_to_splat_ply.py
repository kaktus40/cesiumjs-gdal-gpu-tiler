#!/usr/bin/env python3
"""Convert LIDAR points exported by PDAL into a degree-0 3D Gaussian Splatting `.ply`.

Why this exists
---------------
`cesium-tiler build-splats` expects a 3DGS `.ply` (positions, SH DC colour, opacity,
log-scales and quaternions), while IGN LIDAR HD ships as colourised `.laz` points.
This script bridges the two: it reads the compact CSV produced by PDAL
(`writers.text`, columns `X,Y,Z,Red,Green,Blue`) and writes a binary
`binary_little_endian` `.ply` that the native splat tiler can stream.

Each LIDAR return becomes one isotropic Gaussian:

* colour: sRGB channel remapped to the SH degree-0 constant
  (`f_dc = (c - 0.5) / SH_C0`), so the splat keeps the LIDAR RGB tint;
* opacity: fixed logit for a mostly opaque splat that still blends at the edges;
* scale: fixed log of a :data:`SPLAT_RADIUS_M` metre radius (isotropic quaternion);
* rotation: identity `(w, x, y, z) = (1, 0, 0, 0)`.

The coordinates are kept verbatim, so pass `--source-srs EPSG:2154` to
`build-splats` when the CSV holds Lambert-93 metres (`X`/`Y`) and NGF-IGN69
altitudes (`Z`).

Usage
-----
    python3 recipes/demos/ign_full_pipeline/las_to_splat_ply.py lidar.csv splats.ply
"""

from __future__ import annotations

import csv
import math
import struct
import sys
from pathlib import Path

#: Spherical-harmonics degree-0 normalisation constant used by 3DGS exporters.
SH_C0 = 0.28209479177387814
#: Isotropic Gaussian radius, in metres, assigned to every LIDAR return.
SPLAT_RADIUS_M = 0.6
#: Linear opacity assigned to every splat (stored logit-encoded in the PLY).
SPLAT_OPACITY = 0.6
#: Binary record layout: 14 little-endian float32 followed by 3 unsigned bytes.
RECORD = struct.Struct("<14f3B")


def parse_row(row: list[str]) -> tuple[float, float, float, int, int, int] | None:
    """Decode one CSV row into `(x, y, z, red, green, blue)`, or `None` if malformed."""
    if len(row) < 6:
        return None
    try:
        x, y, z = (float(row[i]) for i in range(3))
        red, green, blue = (int(float(row[i])) for i in range(3, 6))
    except ValueError:
        return None
    if not all(map(math.isfinite, (x, y, z))):
        return None
    return x, y, z, red, green, blue


def scan(csv_path: Path) -> tuple[int, float]:
    """Return the vertex count and the largest raw colour value seen in the CSV.

    The maximum tells 8-bit (`0..255`) and 16-bit (`0..65535`, LAS default) colour
    encodings apart without trusting the header.
    """
    count = 0
    max_colour = 0.0
    with csv_path.open("r", encoding="utf-8", newline="") as handle:
        for row in csv.reader(handle):
            values = parse_row(row)
            if values is None:
                continue  # Header line or malformed record.
            count += 1
            max_colour = max(max_colour, values[3], values[4], values[5])
    return count, max_colour


def main() -> int:
    """Convert `argv[1]` (PDAL CSV) into `argv[2]` (binary 3DGS `.ply`)."""
    if len(sys.argv) != 3:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    csv_path, ply_path = Path(sys.argv[1]), Path(sys.argv[2])

    vertex_count, max_colour = scan(csv_path)
    if vertex_count == 0:
        print(f"No valid vertices in '{csv_path}'", file=sys.stderr)
        return 1
    colour_scale = 65535.0 if max_colour > 255.0 else 255.0

    log_scale = math.log(SPLAT_RADIUS_M)
    logit_opacity = math.log(SPLAT_OPACITY / (1.0 - SPLAT_OPACITY))

    header = [
        "ply",
        "format binary_little_endian 1.0",
        f"element vertex {vertex_count}",
        "property float x",
        "property float y",
        "property float z",
        "property float f_dc_0",
        "property float f_dc_1",
        "property float f_dc_2",
        "property float opacity",
        "property float scale_0",
        "property float scale_1",
        "property float scale_2",
        "property float rot_0",
        "property float rot_1",
        "property float rot_2",
        "property float rot_3",
        "property uchar red",
        "property uchar green",
        "property uchar blue",
        "end_header",
    ]

    written = 0
    with csv_path.open("r", encoding="utf-8", newline="") as source, ply_path.open("wb") as sink:
        sink.write(("\n".join(header) + "\n").encode("ascii"))
        for row in csv.reader(source):
            values = parse_row(row)
            if values is None:
                continue
            x, y, z, red, green, blue = values
            rgb8 = [max(0, min(255, round(channel * 255.0 / colour_scale))) for channel in (red, green, blue)]
            f_dc = [(channel / 255.0 - 0.5) / SH_C0 for channel in rgb8]
            sink.write(RECORD.pack(
                x, y, z, f_dc[0], f_dc[1], f_dc[2], logit_opacity,
                log_scale, log_scale, log_scale, 1.0, 0.0, 0.0, 0.0,
                rgb8[0], rgb8[1], rgb8[2],
            ))
            written += 1

    print(f"Wrote {written} splats to '{ply_path}' ({ply_path.stat().st_size / 1e6:.1f} MB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
