# Quantized-Mesh-1.0 Terrain Benchmark Results (Native Local Binaries)

- **Date**: 2026-12-03 11:13 UTC
- **CPU**: Intel(R) Core(TM) Ultra 9 275HX (24 threads)
- **RAM**: 62Gi
- **GPU**: NVIDIA GeForce RTX 5060 Laptop GPU
- **Resolution**: `5m` | **Zoom range**: `z=0..=10` | **Max error**: `1.0 m` | **Normals**: `no`

| Dataset | Tool | Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | CPU (%) | Tiles | Speed (tiles/s) | Disk Size | Avg Tile (KiB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| dept_40 | cesium-tiler (ok) | 0.00 | 266.07 | 266.07 | 50124.3 | 96 | 100 | 0.4 | 7.4M | 70.24 |
| dept_40 | ctb-tile (failed) | 630.72 | 123.54 | 754.26 | 47431.2 | 1867 | 80 | 0.6 | 384K | 0.32 |
| dept_40 | tin-terrain (failed) | 610.73 | 0.21 | 610.94 | 44.9 | 40 | 0 | 0.0 | 4.0K | 0.00 |
| dept_29 | cesium-tiler (ok) | 0.00 | 192.06 | 192.06 | 52819.3 | 107 | 93 | 0.5 | 6.3M | 64.58 |
| dept_29 | ctb-tile (failed) | 466.25 | 211.69 | 677.94 | 53484.9 | 1905 | 100 | 0.5 | 484K | 0.30 |
| dept_29 | tin-terrain (failed) | 536.85 | 0.13 | 536.98 | 44.4 | 42 | 0 | 0.0 | 4.0K | 0.00 |
| dept_73 | cesium-tiler (ok) | 0.00 | 159.83 | 159.83 | 50375.4 | 93 | 74 | 0.5 | 5.4M | 68.41 |
| dept_73 | ctb-tile (failed) | 406.18 | 104.84 | 511.02 | 48047.1 | 1790 | 68 | 0.6 | 440K | 3.08 |
| dept_73 | tin-terrain (failed) | 430.47 | 217.00 | 647.47 | 45357.7 | 70 | 0 | 0.0 | 4.0K | 0.00 |
