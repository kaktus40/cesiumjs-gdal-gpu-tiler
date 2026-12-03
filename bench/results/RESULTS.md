# Quantized-Mesh-1.0 Terrain Benchmark Results (Native Local Binaries)

- **Date**: 2026-12-03 14:43 UTC
- **CPU**: Intel(R) Core(TM) Ultra 9 275HX (24 threads)
- **RAM**: 62Gi
- **GPU**: NVIDIA GeForce RTX 5060 Laptop GPU
- **Resolution**: `1m` | **Zoom range**: `z=0..=17` | **Max error**: `1.0 m` | **Normals**: `no`

| Dataset | Tool | Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | CPU (%) | Tiles | Speed (tiles/s) | Disk Size | Avg Tile (KiB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| dept_40_10km | cesium-tiler (ok) | 0.00 | 1.42 | 1.42 | 1535.4 | 319 | 8295 | 5841.5 | 34M | 0.42 |
| dept_40_10km | ctb-tile (ok) | 4.38 | 9.28 | 13.66 | 8662.2 | 1952 | 9081 | 978.6 | 37M | 0.50 |
| dept_40_10km | tin-terrain (ok) | 4.92 | 14.30 | 19.22 | 1946.6 | 99 | 3203 | 224.0 | 20M | 3.74 |
| dept_29_10km | cesium-tiler (ok) | 0.00 | 1.42 | 1.42 | 1589.1 | 334 | 8123 | 5720.4 | 33M | 0.53 |
| dept_29_10km | ctb-tile (ok) | 3.96 | 9.08 | 13.04 | 8823.7 | 1933 | 10555 | 1162.4 | 43M | 0.50 |
| dept_29_10km | tin-terrain (ok) | 4.45 | 21.81 | 26.26 | 2096.6 | 99 | 3554 | 163.0 | 27M | 5.02 |
| dept_73_10km | cesium-tiler (ok) | 0.00 | 1.42 | 1.42 | 1522.9 | 440 | 8495 | 5982.4 | 55M | 4.50 |
| dept_73_10km | ctb-tile (ok) | 4.67 | 9.54 | 14.21 | 9719.0 | 1982 | 9108 | 954.7 | 50M | 3.44 |
| dept_73_10km | tin-terrain (ok) | 4.86 | 76.43 | 81.29 | 1910.6 | 99 | 3300 | 43.2 | 162M | 47.95 |
