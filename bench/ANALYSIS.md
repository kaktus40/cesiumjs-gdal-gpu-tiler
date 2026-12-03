# Comparative Analysis — `quantized-mesh-1.0` Terrain Benchmark (`1 m`, `z=0..=17`)

## Protocol & Hardware

- **Host**: Intel Core Ultra 9 275HX (24 threads) · **62 GiB RAM** · NVIDIA GeForce RTX 5060 Laptop GPU · NVMe · Linux (native Release binaries, no Docker)
- **IGN RGE ALTI `1 m` datasets (`EPSG:2154`)**:
  - **`dept_40` (Landes)**: flat department, large footprint
  - **`dept_29` (Finistère)**: coastal / mixed sea-land department
  - **`dept_73` (Savoie)**: alpine department with steep relief
- **Parameters**: `z=0..=17`, max geometric error `1.0 m`, no vertex normals (`--no-normals`), `--vertical-datum preserve`

---

## 1. Full-Department Benchmark (`1 m`, `z=0..=17`)

| Department | Tool | Status | GDAL Prep (s) | Run (s) | Total (s) | Peak RAM | Throughput (tiles/s) | Tiles | Disk Size | Avg./tile |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **40 (Landes)** | **`cesium-tiler`** | **OK** | **0.00** | **98.16** | **98.16** | **2.56 GiB** (`2,619 MiB`) | **7,896** | 775,106 | 3.1 GiB | 0.40 KiB |
| 40 (Landes) | `ctb-tile` | Failed (`SIGKILL` OOM) | *598.00\** | 1,108.48 | 1,706.48 | **43.8 GiB** (`44,877 MiB`) | 1,258 | 1,394,170 *(partial)* | 5.4 GiB | 0.39 KiB |
| 40 (Landes) | `tin-terrain` | Failed (`std::bad_alloc`) | 636.69 | 0.08 | 636.77 | 44 MiB | 0 | 0 | — | — |
| **29 (Finistère)** | **`cesium-tiler`** | **OK** | **0.00** | **78.27** | **78.27** | **2.60 GiB** (`2,658 MiB`) | **7,970** | 623,808 | 2.5 GiB | 0.48 KiB |
| 29 (Finistère) | `ctb-tile` | Failed (`SIGKILL` OOM) | 464.43 | 1,073.54 | 1,537.97 | **50.2 GiB** (`51,380 MiB`) | 1,442 | 1,547,888 *(partial)* | 6.0 GiB | 0.33 KiB |
| 29 (Finistère) | `tin-terrain` | Failed (`std::bad_alloc`) | 524.82 | 0.08 | 524.90 | 45 MiB | 0 | 0 | — | — |
| **73 (Savoie)** | **`cesium-tiler`** | **OK** | **0.00** | **77.08** | **77.08** | **2.53 GiB** (`2,590 MiB`) | **7,034** | 542,174 | 2.8 GiB | 2.89 KiB |
| 73 (Savoie) | `ctb-tile` | Failed (`SIGKILL` OOM) | 399.44 | 749.53 | 1,148.97 | **44.5 GiB** (`45,619 MiB`) | 1,428 | 1,070,446 *(partial)* | 4.8 GiB | 1.60 KiB |
| 73 (Savoie) | `tin-terrain` | Failed (`SIGKILL` OOM) | 419.20 | 186.28 | 605.48 | **52.3 GiB** (`53,601 MiB`) | 0 | 0 | — | — |

*\*On `dept_40`, `dem_4326.tif` was already cached from an earlier run; the actual time recorded in `prep_4326.log` is `7 s` (`gdalbuildvrt`) + `591 s` (`gdalwarp`) = `598 s`.*

### Detailed Analysis (`1 m`, `z=0..=17`)

- **Constant memory (~2.6 GiB) vs RAM explosion (44–52 GiB -> OOM)**:
  - `cesium-tiler` stays strictly **constant in memory (`2.53–2.60 GiB`)** across all 3 departments via Morton-ordered super-tile streaming and a bounded parent FIFO.
  - `ctb-tile` is killed by the Linux OOM killer (`signal 9`) on **all 3 departments** after reaching **43.8–50.2 GiB RAM**.
  - `tin-terrain` fails on **all 3 departments** while attempting to load the entire `EPSG:3857` raster into memory (`std::bad_alloc` on `40`/`29`, and `52.3 GiB` -> `signal 9` on `73` with zero tiles written).
- **Zero preprocessing (`Prep = 0.00 s`) vs hidden `gdalwarp` cost**:
  - `cesium-tiler` reads native `EPSG:2154` tiles directly via VRT with on-the-fly GPU/CPU reprojection.
  - `ctb-tile` requires `EPSG:4326` and `tin-terrain` requires `EPSG:3857`: cumulative `gdalwarp` preparation takes **`1,461.9 s` (24 min 22 s)** for `ctb-tile` and **`1,580.7 s` (26 min 21 s)** for `tin-terrain` — **5.8x–6.2x longer** than `cesium-tiler`'s entire end-to-end execution across all 3 departments (**`253.5 s`** / `4 min 14 s`).
- **Terrain adaptation & compactness**:
  - Across `1,941,088` generated tiles (`8.4 GiB` on disk), `cesium-tiler` achieves **7,034–7,970 tiles/s**, keeping flat/coastal tiles compact (`0.40–0.48 KiB`/tile) while allocating detail where alpine relief demands it (`2.89 KiB`/tile in Savoie).

---

## 2. Reduced-Resolution Department Benchmark (`5 m`, `z=0..=10`)

To test whether lower resolution and a capped zoom range allow competing tools to complete at department scale, the benchmark was run with `--resolution 5m --max-zoom 10` ([RESULTS_5m_z10.md](results/RESULTS_5m_z10.md)):

| Department | Tool | Status | GDAL Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | Tiles | Disk Size |
|---|---|---|---:|---:|---:|---:|---:|---:|
| **40 (Landes)** | **`cesium-tiler`** | **OK** | **0.00** | **266.07** | **266.07** | 50,124.3 | **100** | 7.4 MiB |
| 40 (Landes) | `ctb-tile` | Failed | 630.72 | 123.54 | 754.26 | 47,431.2 | 80 *(partial)* | 384 KiB |
| 40 (Landes) | `tin-terrain` | Failed (`std::bad_alloc`) | 610.73 | 0.21 | 610.94 | 44.9 | 0 | — |
| **29 (Finistère)** | **`cesium-tiler`** | **OK** | **0.00** | **192.06** | **192.06** | 52,819.3 | **93** | 6.3 MiB |
| 29 (Finistère) | `ctb-tile` | Failed | 466.25 | 211.69 | 677.94 | 53,484.9 | 100 *(partial)* | 484 KiB |
| 29 (Finistère) | `tin-terrain` | Failed (`std::bad_alloc`) | 536.85 | 0.13 | 536.98 | 44.4 | 0 | — |
| **73 (Savoie)** | **`cesium-tiler`** | **OK** | **0.00** | **159.83** | **159.83** | 50,375.4 | **74** | 5.4 MiB |
| 73 (Savoie) | `ctb-tile` | Failed | 406.18 | 104.84 | 511.02 | 48,047.1 | 68 *(partial)* | 440 KiB |
| 73 (Savoie) | `tin-terrain` | Failed (OOM) | 430.47 | 217.00 | 647.47 | 45,357.7 | 0 | — |

- **`cesium-tiler` still succeeds `3/3`** (`617.96 s` total), whereas **`ctb-tile` and `tin-terrain` still fail `3/3`** even at `5 m` and `z=0..=10` (after spending **25–26 min** in `gdalwarp`).
- **Bottleneck identified at very low `max-zoom`**: at `z_max = 10`, `z_st = 6` produces only 2 super-tiles, each spanning nearly an entire department; reading the source VRT at 1:1 native resolution into RAM caused the ~50 GiB peak.

---

## 3. Head-to-Head Benchmark on 3 Representative `10 km × 10 km` Squares (`1 m`, `z=0..=17`)

To obtain a direct end-to-end comparison where **all three tools succeed**, a central `10 km × 10 km` square was cropped from each department (`--resolution 1m --crop-km 10 --max-zoom 17`, [RESULTS_1m_10km_z17.md](results/RESULTS_1m_10km_z17.md)):

| `10 km` Square | Tool | GDAL Prep (s) | Run (s) | Total (s) | Peak RAM (MiB) | Throughput (tiles/s) | Tiles | Disk Size | Avg./tile |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **40 (Flat)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1,535.4** | **5,841.5** | 8,295 | 34 MiB | 0.42 KiB |
| 40 (Flat) | `ctb-tile` | 4.38 | 9.28 | 13.66 | 8,662.2 | 978.6 | 9,081 | 37 MiB | 0.50 KiB |
| 40 (Flat) | `tin-terrain` | 4.92 | 14.30 | 19.22 | 1,946.6 | 224.0 | 3,203 | 20 MiB | 3.74 KiB |
| **29 (Coastal)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1,589.1** | **5,720.4** | 8,123 | 33 MiB | 0.53 KiB |
| 29 (Coastal) | `ctb-tile` | 3.96 | 9.08 | 13.04 | 8,823.7 | 1,162.4 | 10,555 | 43 MiB | 0.50 KiB |
| 29 (Coastal) | `tin-terrain` | 4.45 | 21.81 | 26.26 | 2,096.6 | 163.0 | 3,554 | 27 MiB | 5.02 KiB |
| **73 (Alpine)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1,522.9** | **5,982.4** | 8,495 | 55 MiB | 4.50 KiB |
| 73 (Alpine) | `ctb-tile` | 4.67 | 9.54 | 14.21 | 9,719.0 | 954.7 | 9,108 | 50 MiB | 3.44 KiB |
| 73 (Alpine) | `tin-terrain` | 4.86 | 76.43 | 81.29 | 1,910.6 | 43.2 | 3,300 | 162 MiB | 47.95 KiB |

---

## Overall Summary & Conclusions

1. **Department-scale scalability**: across full-department builds (`1 m / z=17` and `5 m / z=10`), `cesium-tiler` is **the only tool that completes (`6/6`)** on a 62 GiB RAM workstation; `ctb-tile` and `tin-terrain` both fail (`0/6`) due to memory exhaustion.
2. **End-to-end speed on `10 km × 10 km` (`9/9` succeeded)**:
   - `cesium-tiler` finishes all 3 squares in **`4.26 s` total** (`1.42 s` each, **5,720–5,982 tiles/s**) with zero `gdalwarp` preprocessing.
   - `ctb-tile` takes **`40.91 s` total** (**9.6x slower**) and consumes **`8.5–9.5 GiB` RAM** (**5.6x–6.4x more RAM** than `cesium-tiler`'s `1.5 GiB`).
   - `tin-terrain` takes **`126.77 s` total** (**29.8x slower**, and up to **57.2x slower** on alpine terrain `dept_73`) while producing **10.7x larger** mountain tiles (`47.95 KiB`/tile vs `4.50 KiB`).
