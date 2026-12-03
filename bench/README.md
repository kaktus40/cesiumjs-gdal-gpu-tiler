# Terrain Benchmark (`quantized-mesh-1.0`)

This directory provides a self-contained, reproducible benchmark script ([benchmark_terrain.sh](./benchmark_terrain.sh)) using **native local Release binaries** (no Docker overhead) to compare:

1. **`cesium-tiler`** (`--format dir`, writing `{z}/{x}/{y}.terrain` + `layer.json` directly)
2. **`ctb-tile`** (`tum-gis/cesium-terrain-builder`, cloned and compiled in Release with CMake)
3. **`tin-terrain`** (`heremaps/tin-terrain`, cloned and compiled in Release with CMake)

## Automated Workflow

1. **Download 3 French IGN RGE ALTI `1m` departments** via `cesium-ign-downloader`:
   - `40` (Landes — flat)
   - `29` (Finistère — coastal / mixed)
   - `73` (Savoie — alpine / high relief)
2. **Clone & build local Release binaries** of `ctb-tile` and `tin-terrain` under `bench/vendors/`.
3. **Run each tool sequentially** up to `z=17` (default for `1m` DEM), writing `.terrain` files directly, and export `bench/results/results.csv` and `bench/results/RESULTS.md`.

## Prerequisites

### 1. System Packages (Debian / Ubuntu)
```bash
sudo apt update && sudo apt install -y \
  build-essential cmake pkg-config git \
  libgdal-dev gdal-bin libclang-dev libdeflate-dev \
  time aria2 p7zip-full
```
- **Rust toolchain** (`1.75+`, `cargo` & `rustc` via [rustup.rs](https://rustup.rs/))
- **`cmake` + `g++` + `libgdal-dev`**: required to compile `cesium-tiler`, `ctb-tile` (`tum-gis/cesium-terrain-builder`), and `tin-terrain` (`heremaps/tin-terrain`) natively.
- **`gdal-bin`** (`gdalbuildvrt`, `gdalwarp`): required to prepare `EPSG:4326` GeoTIFF inputs for `ctb-tile` and `tin-terrain`.
- **GNU `time`** (`/usr/bin/time`): required to measure Peak RAM (`Max RSS`) and `CPU (%)`.
- **`aria2` + `p7zip-full`** (optional but recommended): accelerates `cesium-ign-downloader` downloads and `.7z` extraction for IGN RGE ALTI archives.

### 2. Disk Space & Network
- **RGE ALTI `1m`** for 3 departments (`40`, `29`, `73`) + intermediate `EPSG:4326` GeoTIFFs + generated `.terrain` trees (`z=0..=17` across 3 tools): plan **~150–300 GiB** of free NVMe space (or use `--resolution 5m --max-zoom 15` for a much smaller ~10–20 GiB run).
- Internet access on the first run to download IGN RGE ALTI archives and clone `ctb-tile` / `tin-terrain`.

## Run

```bash
chmod +x bench/benchmark_terrain.sh

# Full automated 3-department 1m benchmark (z=0..17):
./bench/benchmark_terrain.sh --max-zoom 17

# Bounded zoom comparison (e.g. z=0..10):
./bench/benchmark_terrain.sh --max-zoom 10

# Faster 5m run so non-streaming tools (ctb-tile, tin-terrain) fit in RAM:
./bench/benchmark_terrain.sh --resolution 5m --max-zoom 10

# Representative 10 km x 10 km crops at 1m (z=0..17) where all 3 tools complete:
./bench/benchmark_terrain.sh --resolution 1m --crop-km 10 --max-zoom 17

# Quick synthetic smoke test (no download / no external build):
./bench/benchmark_terrain.sh --synthetic --tools cesium-tiler --max-zoom 12 --skip-setup
```

## Fairness Notes

- **Native binaries**: all three tools run directly on the host OS without containerization layers.
- **Input CRS preparation (`Prep (s)`)**: `cesium-tiler` reads projected inputs (`EPSG:2154`) directly (`Prep = 0.00 s`). `ctb-tile` requires `EPSG:4326` and `tin-terrain` requires `EPSG:3857` (Web Mercator) beforehand, so `gdalbuildvrt` + `gdalwarp -t_srs EPSG:4326` / `EPSG:3857` is timed separately in `Prep (s)` and included in `Total (s)`. On a `1 m` department (e.g. Landes `dept_40`, `157,919 × 97,287` px), this reprojection alone takes several minutes and tens of GiB of intermediate disk before the competing tiler can even start.
- **Vertical datum**: `--vertical-datum preserve` is passed to `cesium-tiler` during benchmarks so heights match tools that do not apply geoid undulation.
- **Compression & Normals**: `cesium-tiler` and `ctb-tile -C` write gzipped `.terrain` tiles; pass `--with-normals` to enable oct-encoded vertex normals across supported tools.
