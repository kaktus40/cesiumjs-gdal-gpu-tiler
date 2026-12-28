# cesiumjs-gdal-gpu-tiler — GPGPU-First GDAL to CesiumJS `quantized-mesh-1.0`, OGC 3D Tiles 1.1, Orthoimagery & Draped Cadastral MVT Engine

[![CI](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler/actions/workflows/ci.yml/badge.svg)](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler/actions/workflows/ci.yml)
[![Live demo](https://img.shields.io/badge/Live%20demo-GitHub%20Pages-2ea44f)](https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/demo/)
[![Website](https://img.shields.io/badge/Website-GitHub%20Pages-blue)](https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/)
[![Release](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler/actions/workflows/release.yml/badge.svg)](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler/actions/workflows/release.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](Cargo.toml)

<p align="center">
  <img src="docs/images/demo_ign_lidar_rgb_paris.gif" alt="Live 3D showcase: 17.1M IGN LiDAR HD points colorized with ORTHO HR RGB over 0.50 m WGS84 terrain in CesiumJS" width="760" />
  <br/>
  <em>360° live CesiumJS flyover of Paris Trocadéro — 17.1M IGN LiDAR HD points colorized with ORTHO HR® RGB + 0.50 m WGS84 terrain + WebP orthoimagery, tiled in seconds with <code>cesium-tiler</code> (reproduced by <a href="recipes/terrain/build_ign_lidar_hd_demo.sh"><code>recipes/terrain/build_ign_lidar_hd_demo.sh</code></a>).</em>
</p>

A complete, provider-agnostic **Rust + GDAL + WebGPU (`wgpu`)** geospatial tiling suite that converts any GDAL-readable **Digital Elevation Model (DEM)**, any OGR-readable **3D vector dataset**, any GDAL-readable **aerial/satellite orthoimagery** (GeoTIFF, COG, JPEG2000, Sentinel-2, NAIP, national ortho), and any OGR-readable **2D/3D vector dataset** into CesiumJS-ready and Mapbox-compatible tile pyramids:

1. **`cesium-tiler` — Core GPGPU Tiling Engine (`quantized-mesh-1.0`, OGC 3D Tiles 1.1, Gaussian Splatting & Orthoimagery)** *(worldwide, provider-agnostic)*:
   - **`build`**: Converts DEMs into **CesiumJS `quantized-mesh-1.0`** terrain pyramids (GPU RTIN/LEB, 1D adaptive borders, oct-encoded normals ext 1, coastal + vector watermask ext 2, subtree availability ext 4, multi-resolution VRT, WGS84 geoid undulation, Morton Z-order streaming, crash-safe `--resume`).
   - **`build-mnh`**: Rasterizes 2D vegetation polygons (`.fgb`, `.gpkg`, `.shp`, `.geojson`) into a pure **Canopy Height Model (MNH: height above ground)** pyramid (`0.0 m` outside vegetation, `h_veg` inside) in **`quantized-mesh-1.0`**, **`terrain-rgb`**, or **`terrarium`** format (supporting `--tile-format png|webp` with bit-exact lossless `VP8L` WebP) via 64-shard macro-cell spilling (optional `--base-dem` adds `MNT + MNH = MNS`).
   - **`build3dtiles`**: Converts 3D vector datasets (including native `.osm.pbf` via [`cesium-osm`](crates/cesium-osm/) and multi-layer `.gpkg` via `--layer`, with `--dem` accepting GDAL rasters, `.sqlite`/`.mbtiles`, `.pmtiles`, or `.shards.json`, plus `--drape-step` for 2.5D terrain-conforming CDT draping of sloped forests/surfaces) into **OGC 3D Tiles 1.1** pyramids (`.glb` + `tileset.json` + external `z = 10` sub-tilesets, `KHR_mesh_quantization` default or `EXT_meshopt_compression` via `--compression meshopt`, optional roof draping via `--drape-format jpeg|webp|ktx2`, `EXT_mesh_features` + `EXT_structural_metadata`). `--min-root-children 200` evaluates the vector extent and automatically raises the leaf zoom until the root tileset has enough children for stable orthophoto draping.
   - **`build-pointcloud`**: Converts `.las` / `.laz` / `.copc.laz` / `.e57` LiDAR point clouds into OGC 3D Tiles 1.1 `.glb` `POINTS` pyramids (`COLOR_0`, `KHR_mesh_quantization` / `EXT_meshopt_compression` / optional pure-Rust `KHR_draco_mesh_compression` via `--features draco --compression draco --draco-precision-meters`, `EXT_structural_metadata` with optional `--attributes *` / `--extra-attributes` and `--discard-*` pruning).
   - **`build-splats`**: Converts 3D Gaussian Splatting `.ply` (binary/ASCII, SH `0..=3`), `.splat`, and `.spz` (gzip/raw `NGSP` v2/v3) scenes into OGC 3D Tiles 1.1 **`KHR_gaussian_splatting`** pyramids with ENU-aligned tangent transforms, `--origin`/`--up-axis` or `--source-srs` georeferencing, `--max-tile-span-m` SPZ 24-bit precision guard, and hierarchical 3D voxel `REPLACE` LODs. Every tile embeds a gzip-compressed **SPZ v3** blob as `bufferView` 0 (`KHR_gaussian_splatting_compression_spz_2`), the only payload CesiumJS `1.140+` rasterizes as splats; the raw attributes remain as the `POINTS` fallback unless `--spz-only` is set.
   - **`build-mesh`** *(Phase 3, complete)*: Tiler for photogrammetric meshes (`.obj` + `.mtl` or `.glb`/`.gltf` with multi-primitive materials and embedded textures) into OGC 3D Tiles 1.1 via adaptive octree subdivision, default multi-LOD QEM simplification (`--qem-ratio 0.5`, opt-out `--no-qem`), per-tile sub-atlas UV cropping & RGBA compositing (`--atlas --atlas-format jpeg|webp|ktx2` with `--ktx2-mode auto|uastc|etc1s`, `--no-ktx2-mipmaps`, `--ktx2-zcmp`), and per-tile `.glb` encoding (quantization + `meshopt` + optional pure-Rust `KHR_draco_mesh_compression` via `--features draco --compression draco` + optional gzip). CLI: `cesium-tiler build-mesh -i mesh.glb -o ./output/mesh --atlas --atlas-format webp`.
   - **`build-instances`**, **`build-citygml`**, **`build-ifc`**, **`combine-tilesets`**, **`convert-tileset`**: Semantic BIM/GIS, composition & conversion utilities — `build-instances` packs GeoJSON points into `EXT_mesh_gpu_instancing` + `EXT_instance_features` with optional `--dem` terrain draping; `build-citygml` parses CityGML 2.0/3.0 LoD2/LoD3 `<Building>` surfaces (`--source-srs` / XML `srsName` reprojection) into `EXT_structural_metadata` `.glb` pyramids; `build-ifc` ingests pure-Rust ISO-10303-21 STEP `.ifc` models (`IFC2X3`/`IFC4`) into georeferenced semantic 3D Tiles 1.1; `combine-tilesets` composes heterogeneous tilesets (`@lon,lat,height[,yaw,pitch,roll[,scale]]`, `--copy-assets`); `convert-tileset` materializes implicit `.subtree` pyramids into explicit `tileset.json` hierarchies.
   - **`build-imagery`**: Converts orthoimagery rasters into **MBTiles 1.3 (`.mbtiles` / `.sqlite`)** or static **TMS directories** (`WebP` / `JPEG` / `PNG`, `EPSG:3857` Web Mercator or `EPSG:4326` Geodetic, direct spatial tile mosaic with per-thread LRU handles — zero VRT proxy-pool contention, premultiplied-alpha 2×2 box downsampling, constant-memory Morton streaming, crash-safe `--resume`).
   - **`build-vector`**: Converts any OGR vector datasets (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`) or native `.osm.pbf` extracts ([`cesium-osm`](crates/cesium-osm/)) into a **Mapbox-style vector/raster pyramid** (`--tile-format webp` [default, smallest footprint] / `png` transparent 256×256 RGBA tiles for 60 FPS CesiumJS draping, or `--tile-format mvt` `.pbf`) driven by a Mapbox/MapLibre GL Style v8 JSON (`--style style.json` with `sources`, `layers`, `minzoom`/`maxzoom`, `filter`, `paint`, `layout`).
2. **`cesium-export` — Standalone Zero-Dependency Static Pyramid Exporter** *(worldwide)*:
   - Unpacks `.sqlite` / `.mbtiles` **terrain**, **3D Tiles 1.1** (buildings, point clouds, splats), **orthoimagery**, or **offline geocoder** archives into physical `{z}/{x}/{y}.terrain` / `.glb` / `.webp|.jpg|.png` files, `.tar[.gz]`, MariaDB/PostGIS SQL dumps, or sharded **PMTiles v3** (`--to-pmtiles --unpack-meta-json` for zero-backend static hosts like GitHub Pages / S3 / R2) + Apache/Nginx/Caddy (`Caddyfile`) configs + built-in `--serve` HTTP/1.1 previewer (**~42,000–81,000 tiles/s**). Imagery is **never transcoded**.
3. **`cesium-viewer` — Standalone Test & Visualization HTTP/1.1 Server** *(worldwide)*:
   - Dedicated testing & preview server with an embedded **CesiumJS 3D viewer** (`7,280 req/s`, HTTP/1.1 Keep-Alive + SQLite pool, simultaneous Terrain + repeatable named `--tiles3d NAME=PATH` sources + offline `--imagery` + `--geocoder` address search + custom `--wms-url` / `--wms-layer`, plus an interactive **Georeference Assistant** for click-to-place `.glb` preview and CLI/TOML command generation).
   - Completely isolated from `cesium-tiler` with **zero GDAL and zero external SQLite dependencies**.
   - Also ships a **static, single-file viewer** ([`viewer/index.html`](viewer/index.html), documented in [`viewer/README.md`](viewer/README.md)) that reads a `layers.json` manifest and renders exported terrain, imagery, overlays, buildings, point clouds, and splats from GitHub Pages / Apache / Nginx / S3 with no backend.
4. **`cesium-ign-downloader` — Optional France / IGN Geoplateforme Companion Downloader** *(France-specific)*:
   - Native Rust client for the official French IGN Geoplateforme Atom (`gpf_dl`) API (`https://data.geopf.fr/telechargement/`), supporting BD ORTHO®, RGE ALTI®, BD ALTI®, BD TOPO® (layer-by-layer GeoParquet/FlatGeoBuf with exact sizes), BD PARCELLAIRE® / Parcellaire Express (PCI), LiDAR HD, and PLAN IGN.
   - Features 7-day cached volume estimation, interactive + non-interactive CLI modes, anti-HTTP 429 `aria2c` downloads (`curl` fallback), async `7z` extraction + flat `.jp2`/`.tif` consolidation (`--flatten`), parallel ASCII DEM → Float32 GeoTIFF conversion, and atomic `.download-session.json` resume.
   - **Disk-bounded orchestrator (`--pipeline`):** Can also act as a pipeline orchestrator (`max_in_flight_departments`, `keep_raw = false`) to minimize disk footprint by streaming and purging raw archives department-by-department, at the trade-off of slower total throughput compared to pre-downloading all raw data upfront.

![From regular DEM to adaptive TIN and CesiumJS pyramid](docs/images/01_dem_vers_tin.png)

| Adaptive RTIN Mesh (`cesium-viewer` Wireframe) | Paris OSM 3D Buildings (`build3dtiles` + Geocoder) |
| :---: | :---: |
| ![Adaptive RTIN quantized-mesh-1.0 wireframe in cesium-viewer](docs/images/viewer_alpine_terrain.png) | ![Paris OGC 3D Tiles 1.1 buildings and offline geocoder in cesium-viewer](docs/images/viewer_3d_buildings_paris.png) |
| **3D Tiles Compression & WebP/KTX2 Roof Draping** | **3D Gaussian Splatting (`KHR_gaussian_splatting`)** |
| ![3D Tiles quantization, meshopt compression, and WebP/KTX2 draping](docs/images/09_glb_compression_meshopt_drape.png) | ![3D Gaussian Splatting KHR_gaussian_splatting pipeline](docs/images/10_gaussian_splatting_pipeline.png) |
| **Full IGN Pipeline — Terrain, Imagery, Buildings, Mesh, LiDAR & SPZ2 Splats** | **SPZ2 Gaussian Splats Rendered in CesiumJS 1.140** |
| ![Full IGN pipeline demo: terrain, imagery, buildings, mesh, point cloud and splats](docs/images/viewer_ign_full_pipeline.png) | ![SPZ-compressed Gaussian splat cloud rendered by CesiumJS](docs/images/viewer_splats_spz_paris.png) |
| **Air-Gapped Cesium for Unity — IGN Terrain + Ortho + 3D Buildings** | **Air-Gapped Cesium for Unreal 5.8 — IGN Terrain + Ortho + 3D Buildings** |
| ![Zero-ion air-gapped Paris scene in Unity 6 with Cesium for Unity: quantized-mesh terrain, IGN orthoimagery, and draped 3D buildings](docs/images/unity_air_gapped_paris.png) | ![Zero-ion air-gapped Paris scene in Unreal Engine 5.8 with Cesium for Unreal: quantized-mesh terrain, IGN orthoimagery, and draped 3D buildings](docs/images/unreal_air_gapped_paris.png) |

**Live GitHub Pages Demo (`cesium-pmtiles` Terrain + BD TOPO + LiDAR + SPZ2 Splats + Instancing + CityGML + IFC)**

![Live GitHub Pages Paris demo with cesium-pmtiles terrain, IGN BD TOPO buildings, LiDAR RGB, SPZ2 Eiffel Tower splats, GPU-instanced trees, CityGML LoD2 and IFC STEP BIM](docs/images/demo_pages_v060_paris.png)

---

> **Try it live:** [GitHub Pages site](https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/) ·
> [interactive demo](https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/demo/) ([`demo/`](demo/) —
> `cesium-pmtiles` quantized-mesh terrain + IGN ORTHO HR imagery + IGN BD TOPO buildings + LiDAR HD RGB point cloud +
> SPZ2 Gaussian splats (incl. a dedicated dense Eiffel Tower SPZ2 splat from the adjacent IGN LiDAR tile) +
> GPU-instanced trees, CityGML LoD2, and IFC STEP BIM over Paris Trocadéro & Champ-de-Mars, zero backend; regenerate with
> [`recipes/build_pages_demo.sh`](recipes/build_pages_demo.sh)).
> Social preview banner: [`docs/images/social-preview.png`](docs/images/social-preview.png)
> (upload it in *Settings → Social preview* on GitHub).

## Why This Project? (Self-Hosted Cesium ion & `ctb-tile` Alternative)

Built directly around the most common pain points on the CesiumJS community forums:

- **Drop-in replacement for abandoned `cesium-terrain-builder` (`ctb-tile`) & `tin-terrain`:** Reads native projections (`EPSG:2154`, UTM, etc.) directly with **zero `gdalwarp` preprocessing**, stays at **~2.6 GiB RAM** (where C++ tools OOM at 44–52 GiB), and emits full `quantized-mesh-1.0` with **Ext 1** (`octvertexnormals`), **Ext 2** (coastal + vector watermasks), and **Ext 4** (`metadata` availability).
- **100% Self-Hosted & Air-Gapped (Zero Cesium ion Dependency):** Produces your own Terrain, OGC 3D Tiles 1.1 (`KHR_mesh_quantization`, `EXT_meshopt_compression`, `EXT_texture_webp`/`KHR_texture_basisu`, `EXT_structural_metadata`), LiDAR Point Clouds, **3D Gaussian Splats (`KHR_gaussian_splatting` + `KHR_gaussian_splatting_compression_spz_2` SPZ v3)**, Orthoimagery, Draped Vector Overlays, Offline Geocoder, and **MapsForge `.map`** — all servable with `cesium-viewer` or unpacked/packaged via `cesium-export`.
- **Shared-Hosting & Cloud-Friendly (`PMTiles v3` + Sharding):** `cesium-export --to-pmtiles --max-shard-size 45G --unpack-meta-json` packs tens of millions of tiles into seekable single-file PMTiles archives (**1 inode per shard**, zero millions-of-files overhead) with a language-agnostic `.shards.json` manifest, `_meta.sqlite`, and optional plain-JSON `_meta/` directory for GitHub Pages / S3 / R2.
- **Bounded-Disk National Pipelines (`--pipeline` + `merge`):** `cesium-ign-downloader` can act as a streaming orchestrator (`max_in_flight_departments = 2`, `keep_raw = false`) to minimize disk footprint by processing and purging raw data department-by-department (at the trade-off of slower overall throughput than staging all raw datasets upfront), then merge overlapping border tiles with `cesium-tiler merge` and package at **81,000+ tiles/s**.
- **Full Open-Source Stack:** Pairs directly with **[`CesiumJs-open-sensor`](https://github.com/kaktus40/CesiumJs-open-sensor)** to visualize conic/rectangular radar & FOV sensor volumes over your self-hosted 1 m terrain and 3D buildings without needing the commercial Cesium ion SDK.

---

## Prerequisites & System Dependencies

The four executables have intentionally distinct dependency profiles so you only install heavy GIS libraries on the build machine (and the 3 core tools stay 100% worldwide and provider-agnostic):

| Executable | Scope & Purpose | Runtime Prerequisites | Build Prerequisites (from source) |
|---|---|---|---|
| **`cesium-tiler`** | **Worldwide** — Generate `quantized-mesh-1.0`, OGC 3D Tiles 1.1 & orthoimagery pyramids | **GDAL** (`libgdal` + PROJ data) · Optional **`libdeflate`** (unless built with `--no-default-features`) · Optional **Vulkan / Metal / DX12** GPU driver (`--cpu-only` works without GPU) · Optional **`toktx`** / `basisu` (only for `--drape-format ktx2`) · Optional **NVIDIA CUDA + `nvJPEG2000`** (`libnvjpeg2k.so.0` + `libcudart.so`, runtime-loaded via `dlopen` for GPU `.jp2` decoding) · *SQLite is statically bundled* | Rust 1.75+, C/C++ toolchain, `libgdal-dev`, `libclang-dev`, `pkg-config`, optional `libdeflate-dev` *(no CUDA SDK required at compile time)* |
| **`cesium-export`** | **Worldwide** — Convert `.sqlite` / `.mbtiles` archive → static terrain / 3D Tiles / imagery files for Apache/Nginx | **None** (100% self-contained: **no GDAL, no system SQLite, no GPU, no libdeflate**) | Rust 1.75+, C compiler (to compile bundled SQLite) |
| **`cesium-viewer`** | **Worldwide** — Local HTTP/1.1 test server & CesiumJS 3D visualization viewer | **None** (100% self-contained: **no GDAL, no system SQLite, no GPU, no libdeflate**) | Rust 1.75+, C compiler (to compile bundled SQLite) |
| **`cesium-ign-downloader`** | **France (IGN)** — Optional Geoplateforme Atom (`gpf_dl`) dataset downloader & extractor | **`curl`** (API requests & fallback download) · Optional **`aria2c`** (fast multi-stream downloads), **`7z`** (`.7z` extraction), **`gdal_translate`** (ASCII DEM conversion) — **zero linked shared libraries beyond libc** | Rust 1.75+ (zero C/GDAL build dependencies) |

### Installing Prerequisites for `cesium-tiler`
```bash
# Ubuntu / Debian (runtime only for prebuilt binary)
sudo apt install libgdal34t64 libdeflate0

# Ubuntu / Debian (full build from source)
sudo apt install libgdal-dev libdeflate-dev libclang-dev pkg-config build-essential

# Arch Linux
sudo pacman -S gdal libdeflate clang pkgconf base-devel
# Optional (NVIDIA GPU acceleration for .jp2 imagery via runtime dlopen):
# sudo pacman -S cuda   # + extract NVIDIA nvJPEG2000 tarball into /opt/cuda/{include,lib64} && sudo ldconfig

# macOS (Homebrew)
brew install gdal libdeflate

# Windows (prebuilt zip): GDAL, PROJ, and libdeflate DLLs are bundled in the release archive.
```

### Optional External Tools (`--drape-format ktx2` & `recipes/`)

None of these tools are required to run the core `cesium-tiler`, `cesium-export`, or `cesium-viewer` binaries, except when using the specific workflows below:

| Tool | Required By | Purpose |
|---|---|---|
| **`toktx`** (KTX-Software) or **`basisu`** | `cesium-tiler build3dtiles --drape-format ktx2` | Encodes GPU block-compressed KTX2 (`KHR_texture_basisu`) roof textures |
| **`python3`** + **`curl`** | Most scripts in [`recipes/`](recipes/README.md) | Synthetic demo generation, IGN/HuggingFace fetches, and archive inspection |
| **`pdal`** | [`recipes/terrain/build_ign_lidar_hd_demo.sh`](recipes/terrain/build_ign_lidar_hd_demo.sh) | IGN ORTHO HR® RGB colorization (`filters.colorization`) & local COPC cropping |
| **`exiftool`** + **`docker`** (`opendronemap/odm`) | [`recipes/terrain/build_drone_geotagged_demo.sh`](recipes/terrain/build_drone_geotagged_demo.sh) | EXIF GPS inspection (`--exif-only`) and OpenDroneMap photogrammetry reconstruction |
| **`opensplat`** *(optional)* | [`recipes/terrain/build_drone_geotagged_demo.sh`](recipes/terrain/build_drone_geotagged_demo.sh) | Optional 3D Gaussian Splat training from OpenDroneMap camera poses |
| **`pmtiles`** *(optional)* | PMTiles recipes (`build_splats_example.sh`, …) | Runs `pmtiles verify` on exported PMTiles v3 shards |

```bash
# Quick Ubuntu / Debian install for optional recipe tools
sudo apt install pdal libimage-exiftool-perl python3 curl
# Arch Linux: sudo pacman -S pdal perl-image-exiftool python curl docker
```

> **Tip for bare production web servers:** You do **not** need GDAL, PROJ, SQLite, or GPU drivers on your Apache/Nginx hosting server — copy only the standalone `cesium-export` binary to unpack your `.sqlite` archive directly into `/var/www/`.

---

## Benchmark Highlights (RTX 5060 Laptop GPU + 24-Thread CPU)

| Workload | Scope | Output | Time |
|---|---|---|---:|
| **Streaming National `RGE ALTI® 1 m` France** | 104 deliveries (`z = 0..17`, `614.91 GiB` raw → `265.79 GiB` peak) | **100.51 GiB** (4 PMTiles v3 shards, `47.72M` tiles) | **19 h 19 m** *(incl. IGN download + shared GPU/OSM)* |
| **Streaming National `BD ALTI® 25 m` France** | 104 deliveries (`z = 0..13`, `11.1 GiB` peak) | **4.02 GiB** (`bdalti_25m.pmtiles`, 1 inode) | **20 min 24 s** |
| **National OSM France (`france-latest.osm.pbf`, 4.8 GiB)** | `build-vector` + `build3dtiles` (no DEM) + `build-geocoder` + `build-mapsforge` | `575M` + `20G` + `2.4G` + `3.4G` (`france.map`) | **24 min 22 s** total *(at `nice -n 19`)* |
| **Paris `D075` 3D Tiles (`meshopt`)** | `564,633` buildings (`z = 12..14`, `15.7M` tris, `--compression meshopt`) | **141 MiB** (`2` PMTiles shards, **-48.5%** vs `f32`) | **4.92 s** build + **0.20 s** export |
| **3 × 1 m Departments (`cesium-tiler` vs `ctb-tile` / `tin-terrain`)** | `40` Landes + `29` Finistère + `73` Savoie (`z = 0..17`) | **3 / 3** (`2.6 GiB` RAM) vs **0 / 3 OOM** (`44–52 GiB`) | **4 min 14 s** vs `>73 min` OOM |
| **`cesium-viewer` / `cesium-export`** | HTTP/1.1 Keep-Alive · Static dir · PMTiles v3 | RAM `< 100 MiB` · Static `.terrain`/`.glb` · Sharded PMTiles | **7,280 req/s** · **42k tiles/s** · **81k tiles/s** |

> For full tables, honest test conditions (concurrent workloads, GPU sharing, `1 m` vs `5 m` vertex density), and reproducible scripts, see **[`docs/BENCHMARKS.md`](docs/BENCHMARKS.md)** and **[`bench/ANALYSIS.md`](bench/ANALYSIS.md)**.

---

## Quick Start (60 Seconds)

### 1. Inspect Hardware & Generate a Host-Tailored `cesium-tiler.toml`
`cesium-tiler init` inspects your CPU cores, RAM, all Vulkan/Metal/DX12 GPU adapters, GDAL version, available disk space, and local geoid grids, then interactively builds a **didactic, self-documented `cesium-tiler.toml`** (including host-specific choices in comments and the exact CLI override flag for every single option):

```bash
# Interactive hardware-aware setup wizard (recommended first step)
./cesium-tiler init

# Or generate non-interactively using a resource preset (workstation | balanced | dedicated)
./cesium-tiler init --profile workstation --non-interactive
```

### 2. Run a 30-Second End-to-End Test
```bash
# 1. Inspect detected hardware (CPU, RAM, GPUs, disk, geoids, GDAL)
./cesium-tiler info

# 2. Generate a synthetic alpine GeoTIFF and build a quantized-mesh-1.0 pyramid
./cesium-tiler generate-test-dem -o demo.tif
./cesium-tiler build -i demo.tif -o demo.sqlite

# 3. Preview in the standalone CesiumJS 3D test & visualization server
./cesium-viewer demo.sqlite
# -> Open http://127.0.0.1:8080/

# 4. (Optional) Export SQLite archive to static Apache/Nginx files (zero GDAL/SQLite deps!)
./cesium-export -i demo.sqlite -o ./www_terrain --web-config
```

### 3. Production Example (Complete Offline Stack: Terrain + 3D Tiles + Imagery + Styled Vector Overlay)
```bash
# 1. Terrain pyramid (auto-loads ./cesium-tiler.toml; CLI flags override file settings for this run)
./cesium-tiler build \
  -i ./data/dem_folder \
  -o ./output/terrain.sqlite \
  --max-zoom 18 --max-error 1.0 --gzip-level 9 \
  --watermask-below 0.5 \
  --watermask-vector ./data/water_polygons.parquet \
  --resume

# 2. OGC 3D Tiles 1.1 pyramid (Overture Maps, OSM, GeoPackage, GeoParquet, FlatGeobuf, GeoJSON...)
#    Default KHR_mesh_quantization (~38% smaller) or --compression meshopt (~48.5% smaller, EXT_meshopt_compression)
#    Optional roof draping: --drape ./data/ortho --drape-format webp|jpeg|ktx2
./cesium-tiler build3dtiles \
  -i ./data/buildings.parquet \
  --compression meshopt \
  -o ./output/buildings_3dtiles.sqlite

# 2b. (Optional) 3D Gaussian Splatting (.ply / .splat -> OGC 3D Tiles 1.1 KHR_gaussian_splatting)
./cesium-tiler build-splats \
  -i ./scene.ply \
  --origin 2.3522,48.8566,45.0 --up-axis y \
  --sh-degree 1 --refine replace \
  -o ./output/splats.sqlite

# 3. Orthoimagery pyramid (GeoTIFF, COG, JPEG2000; multi-resolution VRT stacking supported)
./cesium-tiler build-imagery \
  -i ./data/ortho_5m \
  -i ./data/ortho_20cm_city \
  -o ./output/imagery.mbtiles \
  --tile-format webp --quality 82 --max-zoom 18

# 4. Vector pyramid (Mapbox GL Style v8 JSON -> styled RGBA .webp [default], .png, or MVT .pbf)
./cesium-tiler build-vector \
  --style ./style.json \
  -o ./output/vectors.mbtiles \
  --tile-format webp --quality 55 \
  --min-zoom 8 --max-zoom 14

# 5. Preview locally (100% offline capable!)
#    --tiles3d and --imagery are repeatable (PATH or NAME=PATH); extra --imagery layers drape on top.
./cesium-viewer ./output/terrain.sqlite \
  --tiles3d batiments=./output/buildings_3dtiles.sqlite \
  --imagery ortho=./output/imagery.mbtiles \
  --imagery vectors=./output/vectors.mbtiles \
  --geocoder ./output/addresses.sqlite

# 6. Export any archive to static Apache/Nginx files on any bare web server (no GDAL, no SQLite needed)
./cesium-export -i ./output/terrain.sqlite -o /var/www/terrain --web-config --resume
./cesium-export -i ./output/imagery.mbtiles -o /var/www/imagery --web-config --resume
# -> TMS tiles + complete tilemapresource.xml (Cesium TileMapServiceImageryProvider.fromUrl)
./cesium-export -i ./output/imagery.mbtiles -o /var/www/imagery_wmts \
  --service wmts --wmts-base-url https://example.com/imagery --web-config
# -> XYZ tiles + WMTSCapabilities.xml (RESTful ResourceURL)
./cesium-export -i ./output/addresses.sqlite -o /var/www/geocoder \
  --to-postgis /var/www/geocoder/addresses_postgis.sql --web-config
# -> geocoder.json + addresses.sqlite (copy) + PostGIS SQL dump
```

---

## Configuration System & Precedence (`cesium-tiler.toml` + CLI)

`cesium-tiler` supports persistent machine/project configuration via **`cesium-tiler.toml`** with strict, predictable precedence:

1. **Explicit CLI flags** passed on the command line (highest priority — overrides `cesium-tiler.toml` for that single run only, including symmetric boolean toggles such as `--no-low-priority` or `--force-borders`).
2. **Configuration file** (`--config <PATH>`, or automatically loaded from `./cesium-tiler.toml` in the working directory unless `--no-config` is passed).
3. **Built-in defaults** (lowest priority).

### Note on Geoid Grids (`RAF20`, `RAC23`, `EGM2008`, etc.)
Geoid undulation grids are **official external PROJ/GDAL rasters — they are NOT generated by `cesium-tiler`**.
When `--vertical-datum wgs84` is active (the default for CesiumJS), `cesium-tiler-core` applies a 3-tier strategy:
1. Any raster grid (`.tif`, `.gtx`, `.byn`, `.grd`, `.pgm`) passed via `--geoid-grid` or placed in `./geoids/` (sorted finest-first, so national centimeter grids automatically take priority over global grids).
2. System PROJ grid directories (`$PROJ_DATA`, `~/.local/share/proj/`, `/usr/share/proj/`).
3. Built-in offline fallback model (so builds work even with zero external grid files).

To download official centimeter-accurate grids from the PROJ CDN:
```bash
mkdir -p geoids
# Global EGM2008 (~75 MiB) or national grids (e.g. IGN France RAF20 / RAC23):
curl -fSL -o geoids/us_nga_egm08_25.tif https://cdn.proj.org/us_nga_egm08_25.tif
curl -fSL -o geoids/fr_ign_RAF20.tif    https://cdn.proj.org/fr_ign_RAF20.tif
```

---

## Parameter & CLI Reference (By Theme)

All `cesium-tiler.toml` keys, CLI flags, tuning guidance, and utility subcommands live in **[`docs/CLI_REFERENCE.md`](docs/CLI_REFERENCE.md)** so this README stays concise and easy to scan:

- **Compute & I/O (`[hardware]`, `[paths]`):** `cpu_only`, `gpu_adapter`, `workers`, `gdal_readers`, `batch_size`, `geoid_grid`.
- **Terrain (`cesium-tiler build`):** `min_zoom`/`max_zoom`, `max_error`, `error_mode`, `adaptive_borders`, `include_normals`, `watermask_below`/`watermask_vector`, `flatten_polygon` (multi-zone file with optional per-feature `blend_m`) / `flatten_zone` (single inline CLI zone) / `flatten_blend` / `flatten_datum`, `metadata_availability`, `--resume`.
- **3D Tiles 1.1 (`build3dtiles`, `build-pointcloud`, `build-splats`):** `leaf_zoom`, `lod_levels`, `skirt_depth`, `buildings_only`, `--dem`, `--bbox`, `--min-root-children` (raises the leaf zoom until enough root children exist for stable orthophoto draping), `--compression none|quantize|meshopt`, `--drape-format jpeg|webp|ktx2`, point clouds (`.las`/`.laz`/`.copc.laz`/`.e57`), and 3D Gaussian Splatting (`.ply`/`.splat`, `--origin`, `--up-axis`, `--sh-degree 0..3`, `--refine replace|add`).
- **Orthoimagery (`cesium-tiler build-imagery`) & JPEG 2000 Note:** `tile_format` (`webp`/`jpeg`/`png`), `quality`, `scheme`, `nvJPEG2000` / `OPJ_NUM_THREADS=0`, `relaunch_imagery.sh`.
- **Vector Pyramids (`cesium-tiler build-vector`):** Mapbox GL Style v8 JSON → WebP/PNG/MVT `.pbf`.
- **Exporter (`cesium-export`) & Viewer (`cesium-viewer`):** `--archive`, `--to-pmtiles`, `--unpack-meta-json`, `--unpack-meta-only`, `--keep-implicit`, `--shards`/`--max-shard-size`, `--to-mysql`/`--to-postgis`, `--tiles3d NAME=PATH`, `--tiles3d-style`, `--imagery`, `--geocoder`. Static `viewer/` & `demo/` stream terrain (`geoidOffsetMeters`), imagery, 3D Tiles (`tile_bounds` in `_meta.sqlite`), MVT, `TerrainRGB`/`Terrarium`, and COG (`demRender`/`bandMath`) via `cesium-pmtiles@0.6.2`.
- **Utilities & Recipes:** `init`, `merge`, `build-mapsforge`, `build-pointcloud`, `build-splats`, `inspect`, `repair-roots`, `generate-test-dem`, `info`, `cesium-ign-downloader --pipeline`, plus the autonomous demos ([`build_ign_lidar_hd_demo.sh`](recipes/terrain/build_ign_lidar_hd_demo.sh), [`build_drone_geotagged_demo.sh`](recipes/terrain/build_drone_geotagged_demo.sh), [`build_pmtiles_dept_demo.sh`](recipes/terrain/build_pmtiles_dept_demo.sh), [`build_real_splat_demo.sh`](recipes/splats/build_real_splat_demo.sh)) and zero-download comparison recipes in [`recipes/`](recipes/README.md).

---

## Prebuilt Binaries & Building from Source

Every `v*` git tag triggers [`.github/workflows/release.yml`](.github/workflows/release.yml) to publish 6 platform archives (each containing **`cesium-tiler`**, **`cesium-export`**, and **`cesium-viewer`**) + `SHA256SUMS.txt`:

| Platform | Architecture | Archive | Runtime Dependencies |
|---|---|---|---|
| **Linux** | `x86_64` | `cesiumjs-gdal-gpu-tiler-<tag>-linux-x86_64.tar.gz` | `cesium-tiler`: `libgdal`, `libdeflate` · **`cesium-export` & `cesium-viewer`: none** |
| **Linux** | `ARM64` (`aarch64`) | `cesiumjs-gdal-gpu-tiler-<tag>-linux-arm64.tar.gz` | `cesium-tiler`: `libgdal`, `libdeflate` · **`cesium-export` & `cesium-viewer`: none** |
| **macOS** | Apple Silicon (`ARM64`) | `cesiumjs-gdal-gpu-tiler-<tag>-macos-arm64.tar.gz` | `cesium-tiler`: `brew install gdal libdeflate` · **`cesium-export` & `cesium-viewer`: none** |
| **macOS** | Intel (`x86_64`) | `cesiumjs-gdal-gpu-tiler-<tag>-macos-x86_64.tar.gz` | `cesium-tiler`: `brew install gdal libdeflate` · **`cesium-export` & `cesium-viewer`: none** |
| **Windows** | `x86_64` | `cesiumjs-gdal-gpu-tiler-<tag>-windows-x86_64.zip` | Self-contained (GDAL/PROJ/libdeflate DLLs bundled) |
| **Windows** | `ARM64` | `cesiumjs-gdal-gpu-tiler-<tag>-windows-arm64.zip` | Self-contained (GDAL/PROJ DLLs bundled) |

### Building from Source
```bash
# Build all three binaries (cesium-tiler, cesium-export, cesium-viewer)
cargo build --release --workspace

# Build ONLY the zero-dependency exporter or test server (does NOT require GDAL!)
cargo build --release -p cesium-export
cargo build --release -p cesium-viewer

# Optional: build cesium-tiler without system libdeflate (pure-Rust flate2 fallback)
cargo build --release -p cesium-tiler --no-default-features

# Run the full workspace test suite
cargo test --workspace
```

---

## Optional Enrichment & Audit Scripts (`script/`)

The `script/` folder provides **optional** Rust companion tools that complement the 4 core executables without adding any dependencies to them (standalone crates outside the root workspace, except `enrich-3dtiles-premium` which links GDAL; prebuilt binaries are also bundled under `script/` in GitHub Releases):

| Tool | Purpose | Key Usage |
|---|---|---|
| **`build-geocoder`** | Builds an offline FTS5 + R*Tree SQLite database (`addresses.sqlite`) from GeoParquet (any WKB geometry), CSV, or GeoJSON (addresses + toponyms/hydrography) for `cesium-viewer --geocoder` | `build-geocoder -i adresse_ban.parquet -o output/addresses.sqlite` |
| **`enrich-3dtiles-addresses`** | Bakes an `address` property into OGC 3D Tiles 1.1 `.glb` buildings by fast 3D spatial proximity against `addresses.sqlite` | `enrich-3dtiles-addresses -i output/buildings.sqlite -g output/addresses.sqlite` |
| **`enrich-3dtiles-rnb`** | Enriches 3D Tiles buildings using BD TOPO 2026 (`batiment.parquet`, RNB IDs, `lien_adresse_vers_bdtopo.parquet`, plus optional `--geocoder` spatial fallback) in a single pass | `enrich-3dtiles-rnb -i output/buildings.sqlite --batiment batiment.parquet` |
| **`enrich-3dtiles-premium`** | Enriches 3D Tiles buildings using explicit IGN `ADRESSE-PREMIUM` link tables (`A_ADR-PARC`, `B_ADR-BATI`, `C_BATI-PARC`) | `enrich-3dtiles-premium -i output/buildings.sqlite --adresses-ban ...` |
| **`audit-archives`** | Inspects `.sqlite` / `.mbtiles` archives and unpacked directories (profile, zoom pyramid, GLB properties, `--verify-magic`, `--deep`, and `--strict-native` Unreal/Unity conformance checks with `--json` / `--fail-on-warn`) | `audit-archives -i output/*.sqlite --strict-native` |
| **`prep-parcellaire`** | Consolidates/filters departmental `PARCELLAIRE-EXPRESS` shapefiles (`--mode symlinks`, `gpkg`, or `parquet`) for `cesium-tiler build-vector` / `build-geocoder` | `prep-parcellaire -i .../extrait -o output/parc_d05 --dept 05` |

See **[script/README.md](script/README.md)** for compilation instructions, full CLI flags, and end-to-end examples.

---

## Full Documentation

| Document | Audience | Contents |
|---|---|---|
| **[CLI & Parameter Reference](docs/CLI_REFERENCE.md)** | Users & DevOps | Complete `cesium-tiler.toml` + CLI flag reference (`[hardware]`, `[paths]`, `[terrain]`, `[tiles3d]`, `[imagery]`, `build-vector`, `cesium-export`, `cesium-viewer`, JPEG 2000 note, utilities) |
| **[Benchmarks & Honest Methodology](docs/BENCHMARKS.md)** | Evaluators & Architects | National `RGE ALTI® 1 m`, `BD ALTI® 25 m`, `france-latest.osm.pbf`, comparative `ctb-tile`/`tin-terrain` results, and transparent test conditions |
| **[User Guide & API Reference](docs/USER_GUIDE.md)** | Users & Integrators | Step-by-step workflows, recipes (`build_osm_example.sh`, `pipeline_rgealti_1m.toml`), geoid setup, **Rust library API**, **HTTP/REST API**, and **Apache/Nginx/PHP deployment** |
| **[Developer & Algorithms Guide](docs/DEVELOPER_GUIDE.md)** | Contributors & Engineers | Beginner-friendly crate tour, algorithms (RTIN/LEB, 4 WGSL shaders, Morton FIFO, 3D Tiles 1.1, `cesium-osm`), and how to maintain/extend the codebase |
| **[Architecture Diagrams](docs/ARCHITECTURE.md)** | Contributors & Engineers | Static class views, `.osm.pbf` multi-pass sequence, and end-to-end functional flowcharts |
| **[IGN Streaming Pipeline](docs/IGN_PIPELINE.md)** & **[PMTiles Sharding](docs/PMTILES_SHARDING.md)** | Production Operators | Bounded-disk `--pipeline` orchestration and `.shards.json` + `_meta.sqlite` server integration |
| **[Geospatial Data Catalog](docs/DATA_CATALOG.md)** | GIS / Data Engineers | Supported raster/vector formats, multi-resolution VRT stacking, external PROJ geoid grids, `VectorFieldMap` schema aliases, NoData sentinels, and SQLite archive schemas |
| **[Optional Enrichment Scripts](script/README.md)** | Data Enrichment Users | Optional Rust utilities in `script/`: `build-geocoder`, `enrich-3dtiles-addresses`, `enrich-3dtiles-rnb`, `enrich-3dtiles-premium`, `audit-archives`, and `prep-parcellaire` |

### Generating HTML API Documentation (`rustdoc` / Javadoc Equivalent)
Rust ships with `cargo doc` (`rustdoc`), which compiles every `///` and `//!` documentation comment in the workspace into a searchable, cross-linked HTML reference site:

```bash
# Generate and open the full HTML API documentation in your browser
cargo doc --workspace --no-deps --open

# Include internal/private module documentation as well
cargo doc --workspace --no-deps --document-private-items --open
```

The generated site is written to `target/doc/cesium_tiler_core/index.html` (and verified warning-free in CI via `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`).

---

## License

Dual-licensed under **MIT** or **Apache-2.0**, at your option.
