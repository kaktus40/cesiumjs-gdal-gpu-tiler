# Quantized-Mesh-1.0 Terrain Benchmark Results (Native Local Binaries)

- **Date**: 2026-12-03 08:22 UTC
- **CPU**: Intel(R) Core(TM) Ultra 9 275HX (24 threads)
- **RAM**: 62Gi
- **GPU**: NVIDIA GeForce RTX 5060 Laptop GPU
- **Resolution**: `1m` | **Zoom range**: `z=0..=17` | **Max error**: `1.0 m` | **Normals**: `no`

| Dataset | Tool | Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | CPU (%) | Tiles | Speed (tiles/s) | Disk Size | Avg Tile (KiB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| dept_40 | cesium-tiler (ok) | 0.00 | 98.16 | 98.16 | 2619.3 | 457 | 775106 | 7896.4 | 3.1G | 0.40 |
| dept_40 | ctb-tile (failed) | 0.00 | 1108.48 | 1108.48 | 44876.9 | 1882 | 1394170 | 1257.7 | 5.4G | 0.39 |
| dept_40 | tin-terrain (failed) | 636.69 | 0.08 | 636.77 | 44.4 | 49 | 0 | 0.0 | 4.0K | 0.00 |
| dept_29 | cesium-tiler (ok) | 0.00 | 78.27 | 78.27 | 2657.9 | 455 | 623808 | 7970.0 | 2.5G | 0.48 |
| dept_29 | ctb-tile (failed) | 464.43 | 1073.54 | 1537.97 | 51380.1 | 1942 | 1547888 | 1441.9 | 6.0G | 0.33 |
| dept_29 | tin-terrain (failed) | 524.82 | 0.08 | 524.90 | 45.0 | 46 | 0 | 0.0 | 4.0K | 0.00 |
| dept_73 | cesium-tiler (ok) | 0.00 | 77.08 | 77.08 | 2589.6 | 500 | 542174 | 7033.9 | 2.8G | 2.89 |
| dept_73 | ctb-tile (failed) | 399.44 | 749.53 | 1148.97 | 45619.0 | 2102 | 1070446 | 1428.2 | 4.8G | 1.60 |
| dept_73 | tin-terrain (failed) | 419.20 | 186.28 | 605.48 | 53600.6 | 78 | 0 | 0.0 | 4.0K | 0.00 |
