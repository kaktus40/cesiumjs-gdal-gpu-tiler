# User Guide & API Reference — `cesiumjs-gdal-gpu-tiler` (`cesium-tiler` / `cesium-tiler-core`)

`cesium-tiler` builds **CesiumJS `quantized-mesh-1.0` 3D terrain pyramids** (GPU-accelerated via Vulkan / Metal / DirectX 12), **OGC 3D Tiles 1.1 pyramids** (buildings, pitched roofs, 3D lattice towers, bridges/dams, sports fields with clickable metadata), and **WebP/JPEG/PNG orthoimagery MBTiles 1.3 / TMS pyramids** from any GDAL/OGR-readable raster and vector datasets.

---

## 1. Installation & Prerequisites

The workspace produces **four independent executables** (the first three are 100% worldwide and provider-agnostic; the fourth is an optional France / IGN Geoplateforme companion tool):
- **`cesium-tiler`**: GPGPU terrain (`quantized-mesh-1.0`), OGC 3D Tiles 1.1 & orthoimagery builder (requires **GDAL** + optional `libdeflate`).
- **`cesium-export`**: Standalone SQLite/MBTiles → static files exporter (**zero external dependencies**: no GDAL, no system SQLite, no GPU — runs on any bare Apache/Nginx host).
- **`cesium-viewer`**: Standalone HTTP/1.1 test & CesiumJS visualization server (**zero external dependencies**: no GDAL, no system SQLite, no GPU).
- **`cesium-ign-downloader`** *(optional, France / IGN)*: Native Rust downloader & extractor for official French IGN Geoplateforme Atom (`gpf_dl`) datasets (BD ORTHO®, RGE ALTI®, BD TOPO®, LiDAR HD, PLAN IGN — uses `curl` + optional `aria2c` / `7z` / `gdal_translate`, zero linked GIS libraries).

### Option A — Prebuilt Binaries (GitHub Releases)
Download the archive matching your platform (`linux-x86_64`, `linux-arm64`, `macos-arm64`, `macos-x86_64`, `windows-x86_64`, `windows-arm64`):
- **Windows**: unzip and run `cesium-tiler.exe info` (GDAL, PROJ, and `libdeflate` DLLs are bundled).
- **Linux / macOS**: `cesium-export` and `cesium-viewer` work out of the box with zero extra packages. For `cesium-tiler`, install GDAL & `libdeflate` (`apt install libgdal34t64 libdeflate0`, `pacman -S gdal libdeflate`, or `brew install gdal libdeflate`) and run `./cesium-tiler info`.

### Option B — Build from Source
```bash
# Prerequisites for cesium-tiler (GDAL + Clang + optional libdeflate)
# Ubuntu / Debian:
sudo apt install libgdal-dev libdeflate-dev libclang-dev pkg-config build-essential
# Arch Linux:
sudo pacman -S gdal libdeflate clang pkgconf base-devel
# macOS (Homebrew):
brew install gdal libdeflate

# Build all 3 binaries:
cargo build --release --workspace

# Or build ONLY cesium-export / cesium-viewer on a host WITHOUT GDAL:
cargo build --release -p cesium-export -p cesium-viewer

# Optional pure-Rust flate2 fallback for cesium-tiler (without system libdeflate):
cargo build --release -p cesium-tiler --no-default-features
```

---

## 2. First-Time Setup: Hardware Inspection & `cesium-tiler.toml` Wizard

Before running large builds, run the interactive configuration wizard:

```bash
./target/release/cesium-tiler init
```

`cesium-tiler init` automatically inspects:
- **CPU model & logical core count**
- **System RAM** (total & available)
- **All `wgpu` GPU adapters** (Vulkan, Metal, DX12 — highlighting discrete GPUs)
- **GDAL version**
- **Available disk space** on your chosen output directory
- **Installed geoid grids** in `./geoids/`

It then asks 5 quick questions (GPU choice, **Workstation vs Balanced vs Dedicated** resource profile, output directory & format, terrain quality/geoid defaults, and HTTP server bind/port) and generates a **didactic, fully commented `cesium-tiler.toml`** where every parameter documents:
1. What it controls and its trade-offs (size, speed, quality).
2. The exact options detected on **your host machine** in comments.
3. The exact **CLI flag** to override it for a single invocation.

### Resource Allocation Profiles
- **`workstation`**: Leaves CPU cores (`cores - 2`), disk I/O (`ionice idle`, `nice +15`), and GPU pauses (`gpu_yield_ms = 2`) so you can work comfortably alongside multi-hour 1 m builds.
- **`balanced`**: Keeps 1 core spare for the OS with full GPU throughput.
- **`dedicated`**: Consumes 100% of CPU, GPU, and NVMe I/O for headless/overnight builds.

### Non-Interactive Generation (CI / Scripts)
```bash
./target/release/cesium-tiler init --profile dedicated --non-interactive -o cesium-tiler.toml
```

### Configuration Precedence
Every command (`build`, `build3dtiles`, `serve`, `export`) automatically loads `./cesium-tiler.toml` if present (or `--config /path/to/file.toml`). Any CLI flag overrides `cesium-tiler.toml` for that single run only. Pass `--no-config` to ignore `./cesium-tiler.toml` completely.

---

## 3. Geoid Grids (WGS84 Ellipsoidal Conversion)

DEM rasters typically store **orthometric elevations** $H_{\text{ortho}}$ (above Mean Sea Level), whereas CesiumJS renders on the **WGS84 ellipsoid** (`EPSG:4979`):

$$h_{\text{WGS84}} = H_{\text{ortho}} + N(\text{lon}, \text{lat})$$

**Important:** Geoid grids (`RAF20`, `RAC23`, `EGM2008`, `GEOID18`, etc.) are **official external PROJ/GDAL rasters — they are NOT generated by `cesium-tiler`**.

`cesium-tiler-core` resolves geoid undulation using a 3-tier hierarchy:
1. Explicit `--geoid-grid <FILE_OR_DIR>` or automatic discovery of any `.tif`/`.gtx`/`.byn`/`.grd`/`.pgm` in `./geoids/` (finer regional grids automatically take priority over coarser global grids).
2. System PROJ grid paths (`$PROJ_DATA`, `~/.local/share/proj/`, `/usr/share/proj/`).
3. Built-in offline fallback model (so `--vertical-datum wgs84` always works even with zero external files).

Example downloading official PROJ CDN grids:
```bash
mkdir -p geoids
# Global EGM2008 2.5' (~75 MiB):
curl -fSL -o geoids/us_nga_egm08_25.tif https://cdn.proj.org/us_nga_egm08_25.tif
# Example national cm-accurate grids (France IGN):
curl -fSL -o geoids/fr_ign_RAF20.tif https://cdn.proj.org/fr_ign_RAF20.tif
curl -fSL -o geoids/fr_ign_RAC23.tif https://cdn.proj.org/fr_ign_RAC23.tif
```

---

## 4. Practical Recipes

### 4.1 Instant Zero-Download Smoke Test
```bash
./target/release/cesium-tiler generate-test-dem -o demo.tif
./target/release/cesium-tiler build -i demo.tif -o demo.sqlite
./target/release/cesium-viewer demo.sqlite
# -> Open http://127.0.0.1:8080/
```

### 4.2 High-Resolution Multi-Resolution Terrain Pyramid (1 m + 25 m Fallback + Watermask)
```bash
./target/release/cesium-tiler build \
  -i ./data/dem_25m_fallback \
  -i ./data/dem_1m_lidar \
  -o ./output/terrain_1m_wgs84_hydro.sqlite \
  --max-zoom 18 --max-error 1.0 \
  --adaptive-borders \
  --metadata-availability 10 \
  --watermask-below 0.5 \
  --watermask-vector ./data/water_polygons.parquet \
  --low-priority --resume
```
*Tip: Press `Ctrl-C` at any time to save `.tin_checkpoint.bin` atomically (< 1 ms). Re-run with `--resume` to continue with zero recomputation.*

*Storage sizing tip:* At `z = 18` (~0.85 m/sample) with `max_error = 1.0 m`, `--adaptive-borders`, and 16 KiB SQLite pages, a full national 1 m LiDAR build (France + Corsica + DROM-COM with 992k hydro polygons & Ext 1/2/4) weighs **~81 GiB**. Using `--max-zoom 17` (~1.7 m/sample) cuts tile count, disk size, and build time by **~4×**.

### 4.3 OGC 3D Tiles 1.1 (Buildings, Roofs, Towers, Bridges) + Combined Viewer
```bash
# Works with Overture Maps, OpenStreetMap, CityGML exports, GeoPackage, GeoParquet, FlatGeobuf, GeoJSON...
./target/release/cesium-tiler build3dtiles \
  -i ./data/buildings_folder \
  -o ./output/buildings_3dtiles.sqlite

# Optional geographic clip ("west,south,east,north" in EPSG:4326 degrees):
./target/release/cesium-tiler build3dtiles \
  -i ./data/buildings.parquet \
  -o ./output/region_3dtiles.sqlite \
  --bbox 5.4,44.15,7.1,45.15

# Serve Terrain + 3D Tiles with the standalone test/visualization server:
./target/release/cesium-viewer ./output/terrain_1m_wgs84_hydro.sqlite \
  --tiles3d ./output/buildings_3dtiles.sqlite \
  --wms-url "https://data.geopf.fr/wms-r/wms" \
  --wms-layer "ORTHOIMAGERY.ORTHOPHOTOS" \
  --port 8080
```

#### 4.3.1 Choosing 3D Tiles Compression & Roof Texture Formats (`none` / `quantize` / `meshopt` & `jpeg` / `webp` / `ktx2`)

![3D Tiles quantization, meshopt compression, and roof texture formats](images/09_glb_compression_meshopt_drape.png)

Every `.glb` tile stores coordinates (`POSITION`, `NORMAL`), optional roof UVs (`TEXCOORD_0`), and triangle indices. Pick the encoding that matches your hosting budget and target devices:

- **Geometry compression (`--compression` on `build3dtiles` and `build-pointcloud`):**
  1. **`none`** (`--no-quantize`): Raw 32-bit floats (`f32`) and `u32` indices. Largest download (~274 MiB for Paris `D075`), useful only for legacy viewers without `KHR_mesh_quantization`.
  2. **`quantize`** *(default)*: Scales vertex coordinates onto tile-local 16-bit integers (`KHR_mesh_quantization`, < 1.5 cm step on a 1 km tile), normals to 8-bit integers, and indices to `u16`. Zero extra decode CPU cost and **-38.3%** smaller on Paris (`274 → 169 MiB`).
  3. **`meshopt`** (`--compression meshopt` or `--meshopt`): Adds `EXT_meshopt_compression` delta/entropy coding on top of quantized geometry. Shrinks Paris `D075` further down to **141 MiB** (**-48.5%** vs `none`, **-16.6%** vs `quantize`) in **4.92 s** — ideal for GitHub Pages (`<= 1 GiB`) and mobile/metered links, decoded natively by CesiumJS.
- **Baked roof textures (`--drape <ortho> --drape-format ...`):**
  1. **`jpeg`** *(default)*: Universal glTF `image/jpeg` for satellite/aerial roofs.
  2. **`webp`** (`EXT_texture_webp`): **~25–35% smaller** downloads than JPEG with zero external dependencies (modern browsers & CesiumJS 1.100+).
  3. **`ktx2`** (`KHR_texture_basisu`): Encoded via `toktx` (KTX-Software) or `basisu` on `PATH`. Unlike JPEG/WebP (which expand back to full RGBA8 pixels on the GPU), KTX2 stays block-compressed **inside GPU VRAM** (`4–8×` lower GPU memory per roof texture).

⚠️ **Warning: Sufficient tile granularity is critical for stable orthophoto draping.**
When the root `tileset.json` has too few children (e.g. 6 as in `demo2`), each 3D tile covers a large ground area and intersects many ortho tiles simultaneously. This exceeds the GPU texture unit limit (`Draped imagery requires N texture units, truncating`), resulting in partial or inconsistent draping, where some buildings appear textured while others do not. For reliable draping, the root tileset must have **≥ 200 children**, each covering a small enough area that it intersects only a few ortho tiles. This is the primary cause of the `demo1` (stable, 472 root children) vs `demo2` (inconsistent, 6 root children) difference documented in the generation guidelines. Ensuring fine root tile splitting during generation eliminates the need for any viewer-side modifications.

The `--min-root-children` flag turns this rule into an automatic constraint. The builder reads the vector data bounds and computes, for each candidate zoom level, how many external sub-tilesets (root children) the extent would produce. It then **raises `leaf_zoom` (never lowers it) until the target is met**, capped at zoom `18`, so you do not have to guess the right zoom manually:

```bash
# Small city extent: automatically raises leaf_zoom until the root has >= 200 children
./target/release/cesium-tiler build3dtiles \
  -i ./data/city_buildings.gpkg \
  -o ./output/city_3dtiles.sqlite \
  --drape ./data/ortho_folder \
  --min-root-children 200
```

If the extent is too small to reach the target even at zoom `18`, the build proceeds at maximum zoom and logs a warning — draping may then remain unstable. Prefer a larger `--bbox` or a finer input dataset in that case.

> **Try it without downloading anything:** Run [`recipes/comparisons/compare_3dtiles_compression.sh`](../recipes/comparisons/compare_3dtiles_compression.sh), [`recipes/comparisons/compare_pointcloud_compression.sh`](../recipes/comparisons/compare_pointcloud_compression.sh), and [`recipes/splats/build_splats_example.sh`](../recipes/splats/build_splats_example.sh) to benchmark compression or build a Gaussian Splatting monument in seconds.

### 4.4 Orthoimagery Pyramid (`build-imagery`) + Full 3-Layer Offline Viewer
```bash
# Multi-resolution orthoimagery stacking (coarser 5 m regional base + finer 20 cm city tiles)
# Supports GeoTIFF, Cloud-Optimized GeoTIFF (COG), JPEG2000 (.jp2), and multi-CRS folders!
./target/release/cesium-tiler build-imagery \
  -i ./data/ortho_5m \
  -i ./data/ortho_20cm_city \
  -o ./output/ortho_webp.mbtiles \
  --tile-format webp --quality 82 \
  --scheme webmercator --max-zoom 18

# Preview all 3 layers together locally (100% offline capable — Local Offline Imagery auto-selected!)
./target/release/cesium-viewer ./output/terrain_1m_wgs84_hydro.sqlite \
  --tiles3d ./output/buildings_3dtiles.sqlite \
  --imagery ./output/ortho_webp.mbtiles \
  --port 8080
```

> **JPEG 2000 tip:** for `.jp2` inputs (IGN BD ORTHO®), keep `OPJ_NUM_THREADS=0`, use `--gdal-readers 4..8` (down to `1` if OpenJPEG crashes) and rely on `--resume` + the automatic `.imagery_checkpoint.bin`. See the dedicated **User Note — JPEG 2000** in [CLI_REFERENCE.md](CLI_REFERENCE.md#section-imagery--orthoimagery-pyramid-cesium-tiler-build-imagery).

### 4.5 3D Gaussian Splatting (`build-splats`)

![3D Gaussian Splatting conversion and hierarchical LOD pipeline](images/10_gaussian_splatting_pipeline.png)

![CesiumJS viewer rendering Gaussian splats over the hilly companion terrain used by the splat recipes](images/viewer_splats_hills_paris.png)

Instead of crisp polygon walls, a **3D Gaussian Splat (3DGS)** scene reconstructs real-world monuments, scans, or drone captures as thousands/millions of soft, oriented, semi-transparent 3D ellipsoids with view-dependent lighting. `build-splats` packages `.ply`, `.splat`, or `.spz` files into standard **OGC 3D Tiles 1.1 (`KHR_gaussian_splatting`)** supported natively by CesiumJS `1.139+`:

- **`--origin "LON,LAT,ALT"` & `--up-axis`:** Most photogrammetry/3DGS exports use local room coordinates rather than GPS coordinates. `--origin` places `(0, 0, 0)` onto the WGS84 Earth surface, and `--up-axis` matches your exporter's vertical axis:
  - `y` *(default)*: Nerfstudio, Three.js, SuperSplat, RealityScan (Y points up).
  - `neg-y`: raw COLMAP / OpenCV camera-world coordinates (Y points down).
  - `z`: CAD / GIS local East-North-Up coordinates (Z points up).
  *(If your `.ply` is already georeferenced in UTM/Lambert, omit `--origin` and pass `--source-srs EPSG:...` instead.)*
- **`--sh-degree 0..3`:** Spherical Harmonics degree controlling view-dependent reflections/glint. `0` = smallest file size (flat matte color); `1`–`3` = richer specular highlights at larger `.glb` weight.
- **`--refine replace|add`:** `replace` *(default)* merges splats into 3D voxels at coarser zoom levels so silhouettes stay solid when zoomed out; `add` streams additive detail slices.
- **SPZ2-compressed tiles (always on):** every `.glb` tile embeds a gzip-compressed SPZ v3 blob (`KHR_gaussian_splatting_compression_spz_2`) alongside the raw glTF attributes. CesiumJS `1.140+` rasterizes splats **only** from this SPZ payload; the raw attributes (`POSITION`, `SCALE`, `ROTATION`, `OPACITY`, `COLOR_0`, higher SH bands) remain as a `POINTS` fallback for viewers without the extension. Trade-off: archive size stays dominated by the raw attributes (~48 B/splat) — the SPZ payload buys correct rendering in CesiumJS, not a smaller SQLite file.
- **`--min-opacity`:** Drops nearly invisible floating "smoke" splats (default `0.01`) to slim tiles cleanly.
- **`--min-importance`:** Drops splats whose visual importance (`opacity * cbrt(volume)`) is below the threshold (default `0.0`); useful to prune noise on captures.

```bash
# Place an un-georeferenced Nerfstudio / Three.js Y-up scene on Paris WGS84
./target/release/cesium-tiler build-splats \
  -i ./scene.ply \
  -o ./output/splats.sqlite \
  --origin "2.3522,48.8566,45.0" \
  --up-axis y \
  --leaf-zoom 18 --lod-levels 4 \
  --sh-degree 1 --refine replace

# Export for static PMTiles hosting or preview live with CesiumJS 1.139+
./target/release/cesium-export -i ./output/splats.sqlite -o ./www_splats \
  --to-pmtiles ./www_splats/splats.pmtiles --unpack-meta-json --no-db-copy
./target/release/cesium-viewer ./output/terrain.sqlite --tiles3d splats=./output/splats.sqlite --port 8080
```

> **Try it:** Run [`recipes/splats/build_splats_example.sh`](../recipes/splats/build_splats_example.sh) for a zero-download synthetic monument + PMTiles export, [`recipes/splats/build_real_splat_demo.sh`](../recipes/splats/build_real_splat_demo.sh) to auto-download a real public capture (`nike.splat`) and preview it with `--serve`, [`recipes/splats/build_real_ply_demo.sh`](../recipes/splats/build_real_ply_demo.sh) for a real `.ply` capture, [`recipes/splats/build_spz_demo.sh`](../recipes/splats/build_spz_demo.sh) / [`recipes/splats/build_spz_georef_demo.sh`](../recipes/splats/build_spz_georef_demo.sh) for `.spz` captures, or [`recipes/comparisons/compare_splats_formats.sh`](../recipes/comparisons/compare_splats_formats.sh) to compare `.ply` vs `.splat` vs `.spz` side-by-side (and [`recipes/comparisons/compare_splats_spz_only.sh`](../recipes/comparisons/compare_splats_spz_only.sh) for `--spz-only` vs hybrid).

### 4.11 Choosing Terrain Format (`quantized-mesh-1.0` vs. `3D Tiles 1.1` & `--implicit-tiling`)

By default, `cesium-tiler build` emits **`quantized-mesh-1.0`** (`.terrain` + `layer.json`), which remains the most compact per-tile format and the standard choice when draping `ImageryLayer` / orthoimagery pyramids onto the globe.

When you want a **single unified 3D Tiles 1.1 pipeline** across terrain, buildings, LiDAR, and splats (matching Cesium's migration toward `terrain-and-imagery-tiler` and enabling glTF PBR materials, 3D Tiles clipping, and styling in CesiumJS, Unreal, and Unity), pass `--terrain-format 3dtiles`. Adding `--implicit-tiling` (with `--format dir`) replaces a potentially huge explicit `tileset.json` with a constant **~700-byte `tileset.json`** backed by a compact binary `subtrees/0.0.0.subtree` availability bitstream:

| Mode | Output | `tileset.json` / `layer.json` | Best for |
|---|---|---|---|
| **Default** (`quantized-mesh`) | `.terrain` + `layer.json` | Compact `available` ranges | Draping orthoimagery / raster overlays; smallest per-tile size |
| `--terrain-format 3dtiles` | `.glb` + explicit `tileset.json` | Grows linearly with tile count | Unified 3D Tiles 1.1 scenes on small/medium areas or SQLite |
| `--terrain-format 3dtiles --implicit-tiling` | `.glb` + `subtrees/0.0.0.subtree` | **Constant ~700 B** at any scale | Large regional/national 3D Tiles 1.1 terrain, point clouds, or splats |

```bash
# Build unified 3D Tiles 1.1 terrain with implicitTiling (.subtree)
./target/release/cesium-tiler build \
  -i ./input/dem.tif -o ./output/terrain_3dtiles_implicit \
  --format dir --terrain-format 3dtiles --implicit-tiling \
  --min-zoom 10 --max-zoom 14

# Validate strict cesium-native (Unreal / Unity) conformance before deploying
cargo run --manifest-path script/audit_archives/Cargo.toml -- \
  -i ./output/terrain_3dtiles_implicit --strict-native
```

> **Try it:** Run [`recipes/comparisons/compare_terrain_3dtiles.sh`](../recipes/comparisons/compare_terrain_3dtiles.sh) to compare `quantized-mesh-1.0` vs `--terrain-format 3dtiles`, and [`recipes/comparisons/compare_implicit_tiling.sh`](../recipes/comparisons/compare_implicit_tiling.sh) to measure `tileset.json` shrinkage with `--implicit-tiling`.

### 4.8 Heterogeneous Composition, Implicit Conversion, GPKG & Draco (`v0.7.0`)

```bash
# 1. Compose heterogeneous 3D Tiles 1.1 directories with optional ENU placement
cesium-tiler combine-tilesets \
  -i citygml=./output/citygml \
  -i ifc=./output/ifc@2.2906,48.8581,78.0,0,0,0,1 \
  -i trees=./output/trees \
  -o ./output/combined --refine add --copy-assets

# 2. Materialize an implicitTiling (.subtree) pyramid into an explicit tileset.json
cesium-tiler convert-tileset \
  -i ./output/terrain_implicit \
  -o ./output/terrain_explicit --copy-assets

# 3. Compress photogrammetric meshes with pure-Rust KHR_draco_mesh_compression
cargo run --release --features draco --bin cesium-tiler -- build-mesh \
  -i ./mesh.glb -o ./output/mesh_draco --compression draco

# 4. Ingest a specific layer from a multi-layer GeoPackage (.gpkg)
cesium-tiler build3dtiles \
  -i ./city.gpkg --layer buildings -o ./output/buildings_3dtiles --format dir

# 5. Draco point-cloud compression + full LAS attribute retention (v0.8.0)
cargo run --release --features draco --bin cesium-tiler -- build-pointcloud \
  -i ./scan.laz -o ./output/pc_draco --format dir \
  --compression draco --draco-precision-meters 0.005 --extra-attributes

# 6. Guard SPZ 24-bit fixed-point precision + zero-config static serving (v0.8.0)
cesium-tiler build-splats \
  -i ./scene.spz -o ./output/splats_precise --format dir --max-tile-span-m 250 --spz-only
cesium-export -i ./output/terrain.sqlite -o ./output/static_terrain --web-config --serve --port 8085
```

> **Try it:** Run [`recipes/tiles3d/build_combine_demo.sh`](../recipes/tiles3d/build_combine_demo.sh), [`recipes/tiles3d/build_convert_tileset_demo.sh`](../recipes/tiles3d/build_convert_tileset_demo.sh), [`recipes/tiles3d/build_gpkg_demo.sh`](../recipes/tiles3d/build_gpkg_demo.sh), and [`recipes/comparisons/compare_mesh_draco.sh`](../recipes/comparisons/compare_mesh_draco.sh).

For the exhaustive table of every `cesium-tiler.toml` key and CLI flag (with implications), see [CLI_REFERENCE.md](CLI_REFERENCE.md#complete-parameter-reference-cesium-tilertoml--cli-flags).

---

## 5. Rust Library API (`cesium-tiler-core`)

`cesium-tiler-core` exposes a clean, provider-agnostic public API via `cesium_tiler_core::prelude::*`:

```toml
[dependencies]
cesium-tiler-core = { path = "crates/cesium-tiler-core" }
anyhow = "1"
```

### 5.1 Build a `quantized-mesh-1.0` Terrain Pyramid
```rust
use std::path::PathBuf;
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    let cfg = PyramidConfig {
        inputs: vec![PathBuf::from("./data/dem_folder")],
        output_dir: PathBuf::from("./output/terrain.sqlite"),
        output_format: OutputFormat::Sqlite,
        max_zoom: Some(14),
        max_error_base: 1.0,
        force_borders: false, // equivalent to --adaptive-borders
        vertical_datum: VerticalDatumMode::Wgs84,
        geoid_grid: Some(PathBuf::from("geoids")), // auto-discovered if None
        watermask_below: Some(0.5),
        watermask_vector: Some(PathBuf::from("./data/water_polygons.parquet")),
        flatten_polygon: Some(PathBuf::from("./data/pad3d.geojson")),
        flatten_zone: None, // or Some("6.82,45.89,6.83,45.90,1750.0".to_string()) for a single inline zone
        flatten_blend_m: 25.0,
        flatten_datum: cesium_tiler_core::flatten_poly::FlattenDatum::Wgs84,
        metadata_availability: Some(10),
        ..PyramidConfig::default()
    };

    let stats = build_pyramid(&cfg)?;
    let total_tiles: u64 = stats.levels.iter().map(|l| l.tiles_written).sum();
    println!("Completed in {:.2} s: {} tiles", stats.elapsed_secs, total_tiles);
    Ok(())
}
```

### 5.2 Build an OGC 3D Tiles 1.1 Pyramid with Custom Attribute Mapping
```rust
use std::path::PathBuf;
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    // VectorFieldMap automatically recognizes OSM, Overture Maps, CityGML, and national schemas.
    // You can prepend any custom column names:
    let mut field_map = VectorFieldMap::default();
    field_map.height.insert(0, "custom_height_m".to_string());

    let cfg = Tiles3dConfig {
        inputs: vec![PathBuf::from("./data/buildings.parquet")],
        output: PathBuf::from("./output/buildings_3dtiles.sqlite"),
        output_format: OutputFormat::Sqlite,
        bbox: Some(GeoBounds::new(5.4, 44.15, 7.1, 45.15)),
        leaf_zoom: 14,
        lod_levels: 3,
        include_extra: true,
        compression: MeshCompression::Meshopt,
        drape_format: DrapeTextureFormat::Webp,
        field_map,
        ..Tiles3dConfig::default()
    };

    let stats = build_3dtiles_pyramid(&cfg)?;
    println!(
        "{} features -> {} .glb tiles ({:.1} MiB) in {:.2} s",
        stats.buildings_processed,
        stats.tiles_written,
        stats.total_bytes as f64 / (1024.0 * 1024.0),
        stats.elapsed_secs
    );
    Ok(())
}
```

### 5.3 Build an Orthoimagery Pyramid (`MBTiles 1.3` / `WebP`)
```rust
use std::path::PathBuf;
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    let cfg = ImageryConfig {
        inputs: vec![PathBuf::from("./data/ortho_jp2_folder")],
        output: PathBuf::from("./output/ortho.mbtiles"),
        output_format: OutputFormat::Sqlite,
        tile_format: ImageryTileFormat::Webp,
        quality: 82,
        scheme: ImageryScheme::WebMercator,
        max_zoom: Some(15),
        ..ImageryConfig::default()
    };

    let stats = build_imagery_pyramid(&cfg)?;
    println!(
        "{} tiles ({:.1} MiB) in {:.2} s",
        stats.total_tiles,
        stats.total_bytes as f64 / (1024.0 * 1024.0),
        stats.elapsed_secs
    );
    Ok(())
}
```

### 5.4 Build an OGC 3D Tiles 1.1 Point Cloud Pyramid (`.las` / `.laz` / `.e57`)
```rust
use std::path::PathBuf;
use cesium_tiler_core::pointcloud::{build_pointcloud_pyramid, PointCloudConfig};
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    let cfg = PointCloudConfig {
        inputs: vec![PathBuf::from("./input/lidar")],
        output: PathBuf::from("./output/pointcloud.sqlite"),
        output_format: OutputFormat::Sqlite,
        source_srs: Some("EPSG:2154".to_string()),
        leaf_zoom: 16,
        lod_levels: 4,
        vertical_datum: VerticalDatumMode::Wgs84,
        compression: MeshCompression::Meshopt,
        ..PointCloudConfig::default()
    };

    let stats = build_pointcloud_pyramid(&cfg)?;
    println!("{} points -> {} .glb tiles in {:.2} s", stats.points_total, stats.tiles_written, stats.elapsed_secs);
    Ok(())
}
```

### 5.4b Build an OGC 3D Tiles 1.1 Gaussian Splatting Pyramid (`build-splats`)
```rust
use std::path::PathBuf;
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    let cfg = SplatConfig {
        inputs: vec![PathBuf::from("./scene.ply")],
        output: PathBuf::from("./output/splats.sqlite"),
        origin: Some([2.3522, 48.8566, 45.0]),
        up_axis: UpAxis::Y,
        sh_degree: 1,
        refine: SplatRefineMode::Replace,
        ..SplatConfig::default()
    };

    let stats = build_splats_pyramid(&cfg)?;
    println!("{} splats -> {} .glb tiles in {:.2} s", stats.splats_total, stats.tiles_written, stats.elapsed_secs);
    Ok(())
}
```

### 5.4c Build an OGC 3D Tiles 1.1 Photogrammetric Mesh Pyramid (`build-mesh`)
Converts `.obj` (+ `.mtl` + textures) or `.glb`/`.gltf` (including multi-primitive materials and embedded textures) into a multi-LOD OGC 3D Tiles 1.1 pyramid (`--qem-ratio 0.5` by default; pass `--no-qem` for leaf-only output).

```bash
# Multi-LOD pyramid with per-tile WebP sub-atlas and ECEF placement
cesium-tiler build-mesh \
  -i ./scene.glb \
  -o ./output/mesh \
  --atlas --atlas-format webp --atlas-quality 80 \
  --origin 2.3522,48.8566,45.0
```

| Option | Default | Trade-off |
| --- | --- | --- |
| `--qem-ratio` / `--no-qem` | `0.5` | Multi-LOD `REPLACE` adds ~7% size for smooth coarse-to-fine streaming; `--no-qem` emits leaves only |
| `--atlas-format` | `jpeg` | `webp` is typically ~25–30% smaller on smooth photogrammetry; `jpeg` is faster on high-frequency noise; `ktx2` reduces GPU VRAM (`--ktx2-mode uastc\|etc1s`, `--ktx2-zcmp <1..=22>`, `--no-ktx2-mipmaps`) |
| `--compression` | `quantize` | `meshopt` adds vertex/index compression over `KHR_mesh_quantization` |

### 5.4c-bis GPU Instancing (`build-instances`), CityGML (`build-citygml`), and IFC (`build-ifc`)
```bash
# 1) GPU-instanced trees/lamps draped onto a DEM (EXT_mesh_gpu_instancing)
cesium-tiler build-instances -i ./trees.geojson -o ./output/instances --preset tree --dem ./dem.tif

# 2) CityGML 2.0/3.0 LoD2/LoD3 semantic buildings (auto srsName or explicit --source-srs)
cesium-tiler build-citygml -i ./buildings.gml -o ./output/citygml --source-srs EPSG:25832

# 3) Pure-Rust ISO-10303-21 STEP (.ifc) BIM pavilion -> semantic 3D Tiles 1.1
cesium-tiler build-ifc -i ./model.ifc -o ./output/ifc --origin 2.2901,48.8581,35.0
```

![Live GitHub Pages Paris demo with cesium-pmtiles terrain, IGN BD TOPO buildings, LiDAR RGB, SPZ2 Eiffel Tower splats, GPU-instanced trees, CityGML LoD2 and IFC STEP BIM](images/demo_pages_v060_paris.png)

### 5.4d Air-Gapped Multi-Engine Kit (`recipes/demos/air_gapped_kit.sh`)
Generates a complete Zero-ion bundle (Terrain `quantized-mesh-1.0`, Orthoimagery TMS/PMTiles, Draped 3D Buildings with BAN addresses in France, Textured Mesh, Point Cloud, Gaussian Splats, and Offline Geocoder) for any `--bbox W,S,E,N` (with optional `--fetch` from IGN Geoplateforme and automatic synthetic fallback), consumable by CesiumJS, Cesium for Unity, and Cesium for Unreal:

```bash
./recipes/demos/air_gapped_kit.sh --bbox 2.285,48.855,2.295,48.862 --fetch --serve --port 8090
```

![Zero-ion air-gapped Paris scene rendered in Unity 6 with Cesium for Unity](images/unity_air_gapped_paris.png)

![Zero-ion air-gapped Paris scene rendered in Unreal Engine 5.8 with Cesium for Unreal](images/unreal_air_gapped_paris.png)

Capabilities demonstrated in both engines:
- **Zero-ion local serving** via `cesium-viewer` (plus **PMTiles v3** static archives via `cesium-export`)
- **GPU-built `quantized-mesh-1.0` terrain** with WGS84 geoid undulation alignment (`--vertical-datum wgs84`)
- **TMS orthoimagery (`global-mercator`)** draped directly onto the terrain via `CesiumTileMapServiceRasterOverlay`
- **OGC 3D Tiles 1.1 buildings** with `KHR_mesh_quantization`, `EXT_texture_webp` roof draping, and BAN address metadata in France

### 5.5 Query Geoid Undulation, Decode a Tile, or Export SQLite to Static Files
```rust
use std::path::{Path, PathBuf};
use cesium_tiler_core::prelude::*;

fn main() -> anyhow::Result<()> {
    // 1. Query WGS84 geoid undulation (./geoids + PROJ + built-in fallback)
    let geoid = GeoidModel::load(None)?;
    println!("Geoid undulation at (2.35, 48.86) = {:+.2} m", geoid.undulation_m(2.35, 48.86));

    // 2. Read & decode a .terrain tile directly from SQLite
    let reader = SqliteTileReader::open(Path::new("./output/terrain.sqlite"))?;
    let blob = reader.get_tile(14, 16597, 12639).expect("tile not found");
    let mesh = decode_quantized_mesh(&blob)?;
    println!(
        "Tile 14/16597/12639: {} verts, h=[{:.1}, {:.1}] m, watermask={}",
        mesh.u.len(),
        mesh.header.minimum_height,
        mesh.header.maximum_height,
        mesh.watermask.is_some()
    );

    // 3. Export SQLite archive to static Apache/Nginx directory
    let stats = export_sqlite_to_dir(&ExportConfig {
        sqlite_path: PathBuf::from("./output/buildings_3dtiles.sqlite"),
        output_dir: PathBuf::from("/var/www/tiles3d"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        resume: true,
        web_config: true,
        workers: None,
        cancel_flag: None,
    })?;
    println!("Exported {} tiles in {:.2} s", stats.tiles_exported, stats.elapsed_secs);
    Ok(())
}
```

---

## 6. HTTP / REST API (`cesium-viewer` — Standalone Test & Visualization Server)

| Endpoint | Method | `Content-Type` | Key Headers | Description |
|---|---|---|---|---|
| `/` | `GET` | `text/html; charset=utf-8` | `Connection: keep-alive` | Embedded CesiumJS 3D viewer + WMS + picking card |
| `/tiles/layer.json` | `GET`/`HEAD` | `application/json` | `Access-Control-Allow-Origin: *` | Cesium `quantized-mesh-1.0` descriptor |
| `/tiles/{z}/{x}/{y}.terrain` | `GET`/`HEAD` | `application/vnd.quantized-mesh` | `Content-Encoding: gzip` | Binary TIN tile (ext 1 + 2 + 4) |
| `/viewer-config.json` | `GET` | `application/json` | `Access-Control-Allow-Origin: *` | Viewer metadata (`terrain`, `tilesets3d`, `tiles3dStyle`, `localImageries`, `hasGeocoder`) — **custom `cesium-viewer` API** |
| `/tiles3d/{name}/tileset.json` | `GET`/`HEAD` | `application/json` | `Access-Control-Allow-Origin: *` | OGC 3D Tiles 1.1 root for named source `{name}` (when `--tiles3d` is set) |
| `/tiles3d/{name}/sub/{z}_{x}_{y}.json` | `GET`/`HEAD` | `application/json` | `Content-Encoding: gzip` | External `z = 10` sub-tileset |
| `/tiles3d/{name}/{z}/{x}/{y}.glb` | `GET`/`HEAD` | `model/gltf-binary` | `Content-Encoding: gzip` | glTF 2.0 tile + `EXT_mesh_features` + `EXT_structural_metadata` |
| `/imagery/tilemapresource.xml` | `GET`/`HEAD` | `application/xml` | `Access-Control-Allow-Origin: *` | OSGeo TMS descriptor (when `--imagery` is set) |
| `/imagery/{z}/{x}/{y}.{ext}` | `GET`/`HEAD` | `image/webp` / `jpeg` / `png` | `Access-Control-Allow-Origin: *` | Offline orthoimagery TMS tile (`y=0` South) |
| `/api/geocode?q=...&limit=8` | `GET` | `application/json` | `Access-Control-Allow-Origin: *` | Offline FTS5 address search (when `--geocoder` is set) |
| `/api/reverse?lon=...&lat=...` | `GET` | `application/json` | `Access-Control-Allow-Origin: *` | Offline R*Tree nearest-address lookup (when `--geocoder` is set) |

```bash
curl -s  http://127.0.0.1:8080/tiles/layer.json | jq .
curl -sI http://127.0.0.1:8080/tiles/0/1/0.terrain
curl -s  http://127.0.0.1:8080/viewer-config.json | jq .
curl -s  http://127.0.0.1:8080/tiles3d/batiments/tileset.json | jq '.asset, .geometricError'
```

### 6.1 How OGC 3D Tiles 1.1 Work & Standard CesiumJS vs. Project-Specific APIs

1. **Archive & Mesh Structure (`build3dtiles` & `build-pointcloud`):**
   - Both pipelines generate standard **OGC 3D Tiles 1.1** (`tileset.json` + `.glb` binary glTF 2.0 tiles) using **additive multi-LOD (`refine: "ADD"`)** so every building or LiDAR point is stored in **exactly one** `.glb` tile (zero geometry duplication across zoom levels).
   - For large vector builds (`build3dtiles`), `tileset.json` stays compact (~150 KiB nationally) by delegating leaf regions to external `sub/{z}_{x}_{y}.json` sub-tilesets.
   - Each `.glb` embeds **`EXT_mesh_features` + `EXT_structural_metadata`**:
     - `build3dtiles`: `category`, `usage`, `nature`, `height`, `levels`, `wall_material`, `roof_material`, `year`, `id_bat`, `address`.
     - `build-pointcloud` (`mode: 0` `POINTS`): `POSITION`, `COLOR_0`, `classification` (`UINT8`), `intensity` (`UINT16`).
2. **Standard CesiumJS API (Client-Side):**
   - Loading: `await Cesium.Cesium3DTileset.fromUrl(url, { maximumScreenSpaceError: 16 })`
   - Styling: `tileset.style = new Cesium.Cesium3DTileStyle({ color: ..., show: ... })`
   - Picking: `viewer.scene.pick(pos)` → `feature.getProperty("height")` / `"classification"`
3. **Project-Specific APIs (NOT Part of CesiumJS):**
   - **`cesium-viewer` Multi-Source & Style Config API:** `--tiles3d NAME=PATH`, `--tiles3d-style <FILE.json>`, `/viewer-config.json` (`tilesets3d`, `tiles3dStyle`), and `/tiles3d/{name}/...` routes are provided by `cesium-viewer`, not CesiumJS itself.
   - **Sharded PMTiles v3 3D Tiles Serving:** CesiumJS cannot natively read `.pmtiles` or `*_meta.sqlite` (`sub/*.json`). When exporting with `cesium-export --to-pmtiles`, your HTTP/PHP server (such as [`specifics/server/php/index.php`](../specifics/server/php/index.php), see [`docs/PMTILES_SHARDING.md`](PMTILES_SHARDING.md)) serves standard `/tiles3d/{name}/tileset.json`, `sub/*.json`, and `{z}/{x}/{y}.glb` URLs backed by SQLite + HTTP `Range` reads.
   - **Pure-Rust Builder API:** `cesium_tiler_core::tiles3d::build_3dtiles_pyramid` and `cesium_tiler_core::pointcloud::build_pointcloud_pyramid`.

### 6.2 Style Sheets (`Cesium3DTileStyle` & Mapbox GL Style v8)

| Style Type | Used By | Standard CesiumJS? | How It Works |
|---|---|---|---|
| **3D Tiles Style (`--tiles3d-style`)** | `cesium-viewer` / CesiumJS client | **Yes** (`Cesium.Cesium3DTileStyle`) — *CLI `--tiles3d-style` & `/viewer-config.json` `tiles3dStyle` are `cesium-viewer` helpers* | Declarative JSON (`color`, `show`, `pointSize`, `conditions` over `${height}`, `${wall_material}`, `${classification}`, etc.) evaluated at runtime on the GPU/client without rebuilding `.glb` tiles. See [`recipes/tiles3d_style_example.json`](../recipes/tiles3d_style_example.json). |
| **2D Vector Style (`build-vector --style`)** | `cesium-tiler build-vector` | **No** — CesiumJS does **not** natively parse Mapbox GL Style v8 JSON | `cesium-tiler build-vector` parses a Mapbox/MapLibre GL Style v8 subset (`sources`, `layers` `fill`/`line`/`circle`, `filter` ops `==`/`!=`/`in`/`all`/`any`/`has`, `paint` & `text-field` labels) and either **pre-renders** 256×256 transparent RGBA **WebP/PNG** tiles (natively draped by CesiumJS `ImageryProvider`, zero plugins needed) or encodes **MVT v2.1 (`.pbf`)** while embedding `style` + `vector_layers` in MBTiles `metadata`. See [`recipes/osm_style.json`](../recipes/osm_style.json) & [`recipes/cadastre_admin_style.json`](../recipes/cadastre_admin_style.json). |

---

## 7. Integrating into Your Own CesiumJS Application

```html
<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <script src="https://cesium.com/downloads/cesiumjs/releases/1.145/Build/Cesium/Cesium.js"></script>
  <link href="https://cesium.com/downloads/cesiumjs/releases/1.145/Build/Cesium/Widgets/widgets.css" rel="stylesheet" />
</head>
<body style="margin:0;height:100vh;">
  <div id="cesiumContainer" style="width:100%;height:100%;"></div>
  <script>
    (async () => {
      const viewer = new Cesium.Viewer("cesiumContainer", {
        baseLayer: new Cesium.ImageryLayer(new Cesium.WebMapServiceImageryProvider({
          url: "https://tiles.maps.eox.at/wms",
          layers: "s2cloudless-2021",
          parameters: { service: "WMS", version: "1.3.0", format: "image/jpeg", transparent: false },
        })),
        baseLayerPicker: false, geocoder: false, timeline: false, animation: false,
        shouldAnimate: true, // Required for animated watermask waves!
      });
      viewer.clock.currentTime = Cesium.JulianDate.fromIso8601("2025-07-15T11:30:00Z");

      // 1. quantized-mesh-1.0 terrain (normals + watermask + ext 4)
      viewer.terrainProvider = await Cesium.CesiumTerrainProvider.fromUrl("http://127.0.0.1:8080/tiles", {
        requestVertexNormals: true,
        requestWaterMask: true,
      });
      viewer.scene.globe.enableLighting = true;
      viewer.scene.globe.showWaterEffect = true;

      // 2. OGC 3D Tiles 1.1 buildings & structures
      const tileset = await Cesium.Cesium3DTileset.fromUrl("http://127.0.0.1:8080/tiles3d/tileset.json", {
        maximumScreenSpaceError: 16,
      });
      viewer.scene.primitives.add(tileset);

      // 3. Interactive EXT_structural_metadata inspection on click
      const handler = new Cesium.ScreenSpaceEventHandler(viewer.scene.canvas);
      handler.setInputAction((click) => {
        const feat = viewer.scene.pick(click.position);
        if (feat instanceof Cesium.Cesium3DTileFeature) {
          console.log({
            category: feat.getProperty("category"),
            usage: feat.getProperty("usage"),
            nature: feat.getProperty("nature"),
            height: feat.getProperty("height"),
            levels: feat.getProperty("levels"),
            wall_material: feat.getProperty("wall_material"),
            roof_material: feat.getProperty("roof_material"),
            year: feat.getProperty("year"),
          });
        }
      }, Cesium.ScreenSpaceEventType.LEFT_CLICK);

      viewer.camera.flyTo({
        destination: Cesium.Cartesian3.fromDegrees(6.31, 44.47, 2600),
        orientation: { heading: Cesium.Math.toRadians(35), pitch: Cesium.Math.toRadians(-20), roll: 0 },
      });
    })();
  </script>
</body>
</html>
```

---

## 8. Production Deployment (Apache & Nginx via Standalone `cesium-export`)

`cesium-export` requires **no GDAL, no system SQLite, and no GPU** — copy the single binary directly to your production web server:

```bash
# Export static terrain tiles + Apache (.htaccess) and Nginx (nginx_terrain.conf) configs
./cesium-export -i output/terrain.sqlite -o /var/www/terrain --web-config --resume

# Export static 3D Tiles + Apache (.htaccess) and Nginx (nginx_3dtiles.conf) configs
./cesium-export -i output/buildings_3dtiles.sqlite -o /var/www/tiles3d --web-config --resume

# Export static orthoimagery tiles + Apache (.htaccess) and Nginx (nginx_imagery.conf) configs.
# Default TMS keeps the MBTiles bottom-up rows and writes a complete tilemapresource.xml,
# directly usable with Cesium TileMapServiceImageryProvider.fromUrl('/imagery/').
./cesium-export -i output/ortho_webp.mbtiles -o /var/www/imagery --web-config --resume

# WMTS variant: top-down rows + WMTSCapabilities.xml with RESTful ResourceURL templates.
./cesium-export -i output/ortho_webp.mbtiles -o /var/www/imagery_wmts \
  --service wmts --wmts-base-url https://example.com/imagery --web-config

# XYZ variant: top-down rows + tilejson.json (UrlTemplateImageryProvider).
./cesium-export -i output/ortho_webp.mbtiles -o /var/www/imagery_xyz \
  --service xyz --web-config

# Styled vector overlay (WebP/PNG or MVT .pbf):
./cesium-export -i output/osm_overlay.mbtiles -o /var/www/osm_overlay --web-config --resume

# Offline geocoder: write geocoder.json and a PostGIS or MariaDB SQL dump.
./cesium-export -i output/addresses.sqlite -o /var/www/geocoder \
  --to-postgis /var/www/geocoder/addresses_postgis.sql --web-config

# Sharded PMTiles v3 export (zero tile-file inodes, bounded shard size for shared hosting):
./cesium-export -i output/terrain.sqlite -o /var/www/shards \
  --to-pmtiles /var/www/shards/rgealti.pmtiles --max-shard-size 45G --no-db-copy

# 3D Tiles 1.1 PMTiles v3 export (emits batiments.pmtiles + batiments_meta.sqlite + batiments_meta/ + batiments.shards.json):
# Pass --unpack-meta-json when serving from static hosts (GitHub Pages, S3, R2) without a SQLite backend.
./cesium-export -i output/buildings_3dtiles.sqlite -o /var/www/shards \
  --to-pmtiles /var/www/shards/batiments.pmtiles --unpack-meta-json --no-db-copy

# Merge per-department terrain pyramids and rebuild bottom-up overviews (z=0..17):
./cesium-tiler merge -i work/rgealti/parts -o work/rgealti/full.sqlite --min-zoom 0 --delete-inputs

# Automated bounded-disk IGN download + per-department tiling + merge + PMTiles export:
./cesium-ign-downloader --pipeline ./pipeline.toml -j 3 -x 6
```

`--service tms|wmts|xyz` never transcodes imagery: `metadata.format` supplies both the
file extension and the advertised MIME type, so WebP remains `image/webp` in every
manifest. `--no-db-copy` skips the SQLite copy (and disk tile unpacking when combined with `--to-mysql` or `--to-pmtiles`).
See [`PMTILES_SHARDING.md`](PMTILES_SHARDING.md) for the `.shards.json` / `_meta.sqlite` server specification and [`IGN_PIPELINE.md`](IGN_PIPELINE.md) for the full `pipeline.toml` hook reference.

### Combined Nginx Snippet (Gzipped Terrain + 3D Tiles + WebP Imagery)
```nginx
location /imagery/ {
    alias /var/www/imagery/;
    add_header Access-Control-Allow-Origin "*" always;
    location ~* \.webp$ {
        default_type image/webp;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }
}

location /terrain/ {
    alias /var/www/terrain/;
    add_header Access-Control-Allow-Origin "*" always;
    location ~* \.terrain$ {
        default_type application/vnd.quantized-mesh;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }
}

location /tiles3d/ {
    alias /var/www/tiles3d/;
    add_header Access-Control-Allow-Origin "*" always;
    location ~* \.glb$ {
        default_type model/gltf-binary;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }
    location ~* ^/tiles3d/sub/.*\.json$ {
        default_type application/json;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }
}
```

---

## 9. Updated Production Recipes (`recipes/`) & PHP Sharded Server

The [`recipes/`](../recipes/) directory ships ready-to-run national pipelines:

- **End-to-End France OpenStreetMap ([`recipes/terrain/build_osm_example.sh`](../recipes/terrain/build_osm_example.sh)):**
  - Automatically downloads `france-latest.osm.pbf` (`4.8 GiB`) via `aria2c -c -x 4 -s 4` (with `curl -C -` fallback).
  - Runs all 4 pure-Rust `cesium-osm` pipelines without `osmium` or PostGIS:
    1. `build-vector` → `./output/osm_overlay.mbtiles` (`z = 6..15`, WebP q=55)
    2. `build3dtiles` (standalone, no DEM required) → `./output/osm_buildings_3dtiles.sqlite`
    3. `build-geocoder` → `./output/osm_addresses.sqlite`
    4. `build-mapsforge` → `./output/france.map` (Locus Map offline vector map using [`recipes/mapsforge_tag_mapping.xml`](../recipes/mapsforge_tag_mapping.xml))
  - Uses atomic `.tmp` outputs + step-level resume (`Skipping ...` if the final file already exists) and prints per-stage timing and disk-size metrics.
- **Bounded-Disk National RGE ALTI® 1 m ([`recipes/terrain/run_rgealti_1m_pipeline.sh`](../recipes/terrain/run_rgealti_1m_pipeline.sh) + [`recipes/pipeline_rgealti_1m.toml`](../recipes/pipeline_rgealti_1m.toml)):**
  - Streams 104 IGN Geoplateforme deliveries (`keep_raw = false`, `max_in_flight_departments = 2`), merges border tiles (`cesium-tiler merge`), and exports 4 sharded PMTiles v3 archives (`rgealti_1m_p0..p3.pmtiles` + `rgealti_1m.shards.json`, `100.51 GiB` total).
- **Zero-Dependency PHP Shared-Hosting Server ([`specifics/server/php/`](../specifics/server/php/README.md)):**
  - [`specifics/server/php/config.php`](../specifics/server/php/config.php) auto-detects `shards/rgealti_1m.shards.json` (4 shards `< 50 GiB` each) alongside `batiments.pmtiles` / `batiments_meta.sqlite` and serves HTTP `Range` requests directly on standard PHP hosting (e.g. o2switch).
- **2.5D Terrain-Conforming Forest / Surface Draping (`--drape-step`):**
  - Large 2D polygons (`zone_de_vegetation`, `SportsField`, `Cadastre`) on steep valleys would float if extruded with a single flat centroid elevation. Pass `--drape-step 30` alongside `--dem` to enable adaptive 2.5D Constrained Delaunay Triangulation (CDT) with isotropic Fibonacci interior points and second-order curvature pruning (`--drape-max-dz 2.0`, `--drape-curvature 0.5`) — zero overhead on flat plains, sloped canopy + trapezoidal side walls on mountains:
    ```bash
    cesium-tiler build3dtiles -i zone_de_vegetation.fgb -o ./output/veg.sqlite --format sqlite --dem rgealti_1m.shards.json --drape-step 30 --compression meshopt
    ```
- **3D Styling, Terrain Flattening, IGN LiDAR HD & Geotagged Drone Photogrammetry:**
  - [`recipes/tiles3d_style_example.json`](../recipes/tiles3d_style_example.json) (`cesium-viewer --tiles3d-style`), [`recipes/terrain/build_flatten_example.sh`](../recipes/terrain/build_flatten_example.sh) (`--flatten-polygon` 3D grading), [`recipes/pointcloud/build_pointcloud_example.sh`](../recipes/pointcloud/build_pointcloud_example.sh) (`build-pointcloud` `.las`/`.laz` → OGC 3D Tiles 1.1), [`recipes/terrain/build_ign_lidar_hd_demo.sh`](../recipes/terrain/build_ign_lidar_hd_demo.sh) (live IGN Geoplateforme LiDAR HD `.copc.laz` + 0.50 m MNT + ORTHO HR® RGB colorization via `pdal` → WGS84 `terrain_mnt.sqlite` + `ortho_ign.mbtiles` + `meshopt` 3D Tiles 1.1), [`recipes/terrain/build_drone_geotagged_demo.sh`](../recipes/terrain/build_drone_geotagged_demo.sh) (geotagged drone JPEGs → EXIF GPS inspection, OpenDroneMap Docker reconstruction, optional OpenSplat `build-splats`, and multi-layer CesiumJS tiling), and [`recipes/splats/build_real_splat_demo.sh`](../recipes/splats/build_real_splat_demo.sh) (real-world 3DGS capture → terrain + `KHR_gaussian_splatting` tiles).
- **Static Hosting Without a Backend:** [`viewer/index.html`](../viewer/index.html) + [`viewer/layers.json`](../viewer/layers.json) render `cesium-export` output (terrain, imagery, overlays, buildings, point clouds, splats) from any static file server; see [`viewer/README.md`](../viewer/README.md) for the manifest format and the `--gunzip` requirement of plain static servers.
- **Department-Scale PMTiles Demo ([`recipes/terrain/build_pmtiles_dept_demo.sh`](../recipes/terrain/build_pmtiles_dept_demo.sh)):** Builds one department (`ZONE=D075` Paris by default) into sharded PMTiles v3 terrain, imagery, and buildings archives capped at `z=18` each, so the total (~725 MiB measured) stays under the 1 GiB GitHub Pages quota; see the per-resource budgets in [`docs/CLI_REFERENCE.md`](CLI_REFERENCE.md#deployment-size-budget-measured-zoom-tradeoff-read-this-before-publishing-to-github-pages).
- **Bounded-Disk BD ALTI® 25 m National Pipeline ([`recipes/terrain/run_bdalti_25m_pipeline.sh`](../recipes/terrain/run_bdalti_25m_pipeline.sh) + [`recipes/pipeline_bdalti_25m.toml`](../recipes/pipeline_bdalti_25m.toml)):** Streams all of France one department at a time at `z=0..13`, deletes raw GeoTIFFs immediately (`keep_raw = false`), merges border tiles with `cesium-tiler merge`, and exports sharded PMTiles v3 (`<= 45G` per shard).
- **Grab-All National Scripts ([`recipes/terrain/build_all_france.sh`](../recipes/terrain/build_all_france.sh)):** End-to-end IGN acquisition + tiling into `./output/*.sqlite` / `.mbtiles`; defaults to one department (`ZONE=D075`, ~1–2 GiB) and accepts `ZONE=all` for the full national build (~700 GiB of NVMe recommended).
- **Comparison Recipes (with vs without):** [`recipes/comparisons/compare_min_root_children.sh`](../recipes/comparisons/compare_min_root_children.sh) (leaf zoom raised until enough root children exist for stable draping), [`recipes/comparisons/compare_drape_max_size.sh`](../recipes/comparisons/compare_drape_max_size.sh) (`--drape-max-size` 128→2048 px tradeoffs), [`recipes/comparisons/compare_zoom_budget.sh`](../recipes/comparisons/compare_zoom_budget.sh) (per-resource budgets against the 1 GiB Pages quota: `18/18/18` = 725.0 MiB, `18/17/18` = 483.9 MiB), plus the zero-download [`recipes/comparisons/compare_3dtiles_compression.sh`](../recipes/comparisons/compare_3dtiles_compression.sh), [`recipes/comparisons/compare_drape_step.sh`](../recipes/comparisons/compare_drape_step.sh), [`recipes/comparisons/compare_pointcloud_compression.sh`](../recipes/comparisons/compare_pointcloud_compression.sh), and [`recipes/comparisons/compare_splats_modes.sh`](../recipes/comparisons/compare_splats_modes.sh).
- **Canopy Height Model (MNH) from Vector Vegetation (`cesium-tiler build-mnh`):**
  - Unlike `build3dtiles` (which extrudes 3D `.glb` polygons draped on top of a DEM), `build-mnh` rasterizes 2D vegetation polygons (`zone_de_vegetation.fgb`, GeoPackage, GeoJSON) into a **pure height-above-ground pyramid** (`0.0 m` outside vegetation, `h_veg` inside) in either **`quantized-mesh-1.0`** (adaptive RTIN `.terrain` + `layer.json`) or **`terrain-rgb` / `terrarium`** (256×256 PNG or lossless `VP8L` WebP heightmaps via `--tile-format webp`):
    ```bash
    cesium-tiler build-mnh -i zone_de_vegetation.fgb -o ./output/mnh.sqlite --terrain-format terrain-rgb --tile-format webp --max-zoom 17
    ```
  - See [`recipes/terrain/build_france_vegetation_mnh_pmtiles.sh`](../recipes/terrain/build_france_vegetation_mnh_pmtiles.sh) for the national France pipeline exported to sharded PMTiles v3.
