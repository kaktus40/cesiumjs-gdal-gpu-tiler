# Complete Parameter Reference (`cesium-tiler.toml` & CLI Flags)

Every configurable parameter across `cesium-tiler`, `cesium-viewer`, `cesium-export`, and `cesium-ign-downloader` is documented below with its **`cesium-tiler.toml` key**, **CLI flag(s)**, **default value**, and **operational implications** (storage, speed, memory, visual quality).

---

## Global CLI Flags (All Subcommands)

| CLI Flag | Default | Description & Implications |
|---|---|---|
| `-c, --config <PATH>` | `./cesium-tiler.toml` (auto) | Load a specific TOML configuration file. If omitted and `./cesium-tiler.toml` exists in the current directory, it is loaded automatically. |
| `--no-config` | `false` | Ignore any `./cesium-tiler.toml` in the current directory and run strictly with built-in defaults + explicit CLI flags. Useful for reproducible CI scripts. |

---

## Section `[hardware]` — Compute Backend & Resource Allocation

Applies to `build`, `build3dtiles` (`workers`), and `export` (`workers`).

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| `hardware.profile` | *(set by `cesium-tiler init --profile`)* | `"workstation"` | Informational preset label (`workstation`, `balanced`, `dedicated`, `custom`). `workstation` keeps your desktop responsive during multi-hour builds; `dedicated` saturates 100% of CPU, GPU, and NVMe bandwidth. |
| `hardware.cpu_only` | `--cpu-only` / `--gpu` | `false` | Forces the bit-exact CPU reference RTIN engine instead of `wgpu`. **Implication:** ~5×–10× slower than a discrete GPU, but requires zero GPU drivers (ideal for headless CI/cloud VMs). |
| `hardware.gpu_adapter` | `--gpu-adapter <STR>` | `""` (auto) | Case-insensitive substring matching a `wgpu` GPU adapter name (e.g. `"RTX"`, `"Radeon"`, `"Apple"`). Run `cesium-tiler info` to list exact names. **Implication:** prevents `wgpu` from picking an integrated GPU or software `llvmpipe` renderer on multi-GPU laptops. |
| `hardware.workers` | `--workers <N>` | `0` (auto: `cores - 2`) | Rayon thread pool size for tile encoding, `libdeflate` gzip, 3D Tiles extrusion, and static export. **Implication:** higher values speed up encoding linearly until disk/GDAL becomes the bottleneck; reserving 2 threads keeps desktop apps snappy. |
| `hardware.gdal_readers` | `--gdal-readers <N>` | `0` (auto: `1..4`) | Parallel GDAL super-tile reader threads (terrain GPU batches / imagery direct-source reads). **Implication:** 4–8 readers saturate NVMe SSDs, but each reader keeps up to 12 open GDAL datasets in RAM (~100–250 MiB/thread). For JP2, descend to `1` if OpenJPEG crashes — see the JPEG 2000 note below. |
| `hardware.batch_size` | `--batch-size <64\|256>` | `256` | Number of leaf tiles processed per GPU super-tile batch (`256` = 16×16, `64` = 8×8). **Implication:** `256` uses ~154 MiB VRAM and minimizes GDAL read overhead; `64` drops VRAM usage to ~40 MiB for low-VRAM GPUs. |
| `hardware.low_priority` | `--low-priority` / `--no-low-priority` | `false` | Sets Linux `nice +15` and `ionice` idle class. **Implication:** eliminates UI/audio/IDE stutter during background builds with negligible (< 5%) slowdown on an otherwise idle machine. |
| `hardware.gpu_yield_ms` | `--gpu-yield-ms <MS>` | `0` | Millisecond pause between GPU super-tiles. **Implication:** `0` maximizes throughput; `2–10` ms lowers laptop fan noise/thermals and prevents desktop compositor frame drops while working alongside a build. |

---

## Section `[paths]` — Output Directories, Storage Container & Geoids

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| `paths.output_dir` | `-o, --output <PATH>` | `"./output"` | Default output directory used when `-o` is omitted or passed as a bare filename (e.g. `-o france.sqlite` resolves to `<output_dir>/france.sqlite`). Passing a path with a directory separator (e.g. `-o /mnt/ssd/a.sqlite`) always uses that exact path. |
| `paths.format` | `--format <sqlite\|dir>` | `"sqlite"` (in `cesium-tiler.toml`) / auto | Storage backend. **`sqlite`** (recommended): single ACID file with 16 KiB B-tree pages, WAL journal, zero inode exhaustion, instant `--resume`, directly servable by `cesium-viewer` or exported later. **`dir`**: writes millions of physical `{z}/{x}/{y}.terrain` files directly (can exhaust ext4 inodes and slows down copies/deletes). Auto-selects `sqlite` whenever `-o` ends in `.sqlite`, `.mbtiles`, or `.db`. |
| `paths.geoid_grid` | `--geoid-grid <PATH>` | `""` (auto) | Explicit geoid raster file or folder (`.tif`, `.gtx`, `.byn`, `.grd`, `.pgm`). When empty, auto-discovers `./geoids/` and system PROJ paths before falling back to the built-in offline model. **Implication:** improves vertical alignment with GPS/WGS84 imagery from ~1–3 m to ±1–2 cm. |

---

## Section `[terrain]` — Quantized-Mesh 1.0 Pyramid (`cesium-tiler build`)

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| *(CLI only)* | `-i, --input <PATH>...` | *(required)* | One or more input DEM files or directories. Directories are scanned recursively, deduplicated, grouped by CRS, and stacked coarsest → finest automatically. |
| *(CLI only)* | `--source-srs <SRS>` | auto | Overrides the source CRS (e.g. `"EPSG:2154"`) for rasters lacking embedded projection metadata. |
| *(CLI only)* | `--terrain-format <quantized-mesh\|3dtiles\|terrain-rgb\|terrarium>` | `quantized-mesh` | Selects classic Cesium `quantized-mesh-1.0` (`.terrain` + `layer.json`), unified OGC 3D Tiles 1.1 (`.glb` + `tileset.json`, `refine: "REPLACE"`), or lightweight 256×256 PNG heightmaps (`terrain-rgb` / `terrarium`, decoded as `HeightmapTerrainData` by `cesium-pmtiles`). |
| *(CLI only)* | `--implicit-tiling` | `false` | Emits OGC 3D Tiles 1.1 `implicitTiling` (`subtrees/0.0.0.subtree`) when `--terrain-format 3dtiles` and `--format dir` are used. |
| `terrain.auto_vrt` | `--no-auto-vrt` / `--auto-vrt` | `true` | Automatically builds a unified multi-resolution GDAL VRT in `<work_dir>/.tin_vrt/source.vrt`. Disable only when feeding a single pre-built `.vrt` or GeoTIFF directly. |
| `terrain.min_zoom` | `--min-zoom <Z>` | `0` | Coarsest TMS zoom level generated. **Implication:** CesiumJS requires `min_zoom = 0` so root globe tiles exist. |
| `terrain.max_zoom` | `--max-zoom <Z>` | `0` (auto) | Finest TMS zoom level (`0` = computed automatically from DEM resolution). **Major implication:** each `+1` zoom level multiplies total tile count, disk size, and build time by **~4×** (`z=14` ≈ 14 m/sample for 25 m DEMs; `z=16` ≈ 3.4 m; `z=17` ≈ 1.7 m; `z=18` ≈ 0.85 m for 1 m LiDAR). Terrain is cheap in bytes: see **[Deployment Size Budget](#deployment-size-budget-measured-zoom-tradeoff-read-this-before-publishing-to-github-pages)** (32.7 MiB at `z=18` for Paris). |
| `terrain.max_error` | `--max-error <METERS>` | `1.0` | Maximum vertical geometric error in meters at `z_max` (doubles at every coarser zoom level: `E(z) = max_error * 2^(z_max - z)`). **Major implication:** directly controls mesh density and disk footprint. `0.5 m` gives ultra-crisp cliffs (~1.8× larger); `1.0 m` is the balanced sweet spot; `1.5–2.0 m` yields compact archives on national 1 m builds. |
| `terrain.error_mode` | `--error-mode <max\|strict>` | `"max"` | RTIN bottom-up error propagation rule. **`max`** (Martini): compact meshes with tight practical accuracy. **`strict`** (Evans additive bound): mathematically guaranteed upper error bound across all triangles (~20–40% more triangles). |
| `terrain.feature_d2_abs` | `--feature-d2-abs <METERS>` | `0.0` (off) | Optional 2nd-order vertical curvature breakline filter in meters. When `> 0`, sharp ridges/cliffs exceeding this curvature are forced into the mesh even if below `max_error`. **Implication:** `0.0` (default) lets exact RTIN control triangle budget cleanly; small non-zero values increase triangle count and disk footprint. |
| `terrain.feature_d2_slope` | `--feature-d2-slope <M/M>` | `0.0` (off) | Optional 2nd-order slope breakline filter (m/m). Guarded by `max_abs >= 0.5 * max_error` so sub-tolerance micro-noise at `z = 17..18` never bloats tiles. **Implication:** `0.0` (default) is fastest and most compact; opt in (e.g. `0.25`) only when accentuating sharp escarpments. |
| `terrain.adaptive_borders` | `--adaptive-borders` / `--force-borders` | `true` | Uses 1D adaptive RTIN borders instead of locking all 256 perimeter vertices on every tile. **Major implication:** reduces archive size by **3×–5×** on flat/rolling terrain with zero cracks between same-zoom tiles. Low zoom levels (`z <= 5`) automatically retain curved borders to preserve 3D Earth curvature. |
| `terrain.vertical_datum` | `--vertical-datum <wgs84\|preserve>` | `"wgs84"` | **`wgs84`**: converts orthometric MSL elevations to WGS84 ellipsoidal heights (`h = H + N`) required by CesiumJS. **`preserve`**: leaves input elevations untouched (use if source DEM is already ellipsoidal WGS84). |
| `terrain.vertical_shift` | `--vertical-shift <METERS>` | `0.0` | Constant vertical offset added to all vertex heights (useful for datum calibration or bathymetry offset). |
| `terrain.include_normals` | `--no-normals` / `--normals` | `true` | Embeds Cesium Extension 1 (`octvertexnormals`, 2 bytes/vertex). **Implication:** enables dynamic solar hillshading and realistic lighting in CesiumJS for ~+15% archive size. |
| `terrain.watermask_below` | `--watermask-below <METERS>` | `""` (off) | Emits Cesium Extension 2 (`watermask`) marking orthometric heights `<= threshold` (e.g. `0.5` m) as animated ocean/coastal water. **Implication:** tiny size cost on uniform tiles (1 byte), 256×256 mask only along coastlines. |
| `terrain.watermask_vector` | `--watermask-vector <PATH>` | `""` (off) | OGR vector water polygon layer (`.parquet`, `.fgb`, `.gpkg`, `.shp`, `.geojson`) burned into Extension 2 and OR-merged with `watermask_below` for inland lakes and rivers. **Implication:** indexed once in RAM (~4 s for 1M polygons); adds ~1–5% overhead on tiles crossed by rivers/lakes. |
| `terrain.metadata_availability` | `--metadata-availability <N>` | `0` (off) / `10` (wizard) | Embeds Cesium Extension 4 subtree availability JSON into tiles at every `z % N == 0` (`0` disables). **Major implication:** essential for large/national pyramids (`10` recommended) — keeps `layer.json` under **~1 KiB** instead of tens of megabytes and eliminates CesiumJS startup lag. |
| `terrain.gzip` | `--no-gzip` / `--gzip` | `true` | Gzip-compresses `.terrain` payloads using thread-local `libdeflate` (or `flate2` fallback). **Implication:** ~3× smaller archives and directly compatible with `Content-Encoding: gzip` in CesiumJS/Nginx/Apache. |
| `terrain.gzip_level` | `--gzip-level <1..12>` | `6` | Compression level (`1..=12` with `libdeflate`, `1..=9` with `flate2`). **Implication:** `6` is fastest; `9` trims an extra **~5–8%** off final archive size with minimal wall-clock cost on multi-core CPUs. |
| `terrain.resume` | `--resume` / `--no-resume` | `false` | Resumes an interrupted build from `.tin_checkpoint.bin` with zero recomputation. Safe after `Ctrl-C` or power loss. |
| `terrain.flatten_polygon` | `--flatten-polygon <PATH>` | `""` (off) | Optional 3D OGR polygon layer (`.geojson`, `.gpkg`, `.fgb`, `.shp`) to flatten/grade terrain elevations before RTIN tessellation. Supports **multiple zones** (multiple polygons/layers/features, with optional per-feature `blend_m`/`blend` attributes and `elevation`/`height`/`z` fallback). |
| `terrain.flatten_zone` | `--flatten-zone <SPEC>` | `""` (off) | Optional **single inline** 3D flattening zone in `EPSG:4326` without creating a vector file: `"west,south,east,north,z"` (flat rectangle), `"lon1 lat1 z1, lon2 lat2 z2, ..."` (≥3 vertices), or WKT `"POLYGON Z ((...))"`. |
| `terrain.flatten_blend` | `--flatten-blend <METERS>` | `0.0` | Default smooth cosine transition width in meters outside flattening edges (`0.0` = sharp cut; overridden per feature by `blend_m`/`blend` in `--flatten-polygon` files). |
| `terrain.flatten_datum` | `--flatten-datum <wgs84\|ortho>` | `"wgs84"` | Vertical datum of flattening `Z` values (`wgs84` ellipsoidal or `ortho` MSL). |

---

## Section `[tiles3d]` — OGC 3D Tiles 1.1 Pyramid (`cesium-tiler build3dtiles`)

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| *(CLI only)* | `-i, --input <PATH>...` | *(required)* | One or more vector files or folders (`.gpkg`, `.parquet`, `.fgb`, `.geojson`, `.shp`, `.osm.pbf`). |
| *(CLI only)* | `--bbox "w,s,e,n"` | full extent | Optional WGS84 (`EPSG:4326`) geographic clip box to extract a single city/region quickly. |
| `tiles3d.leaf_zoom` | `--leaf-zoom <Z>` | `14` | Quadtree leaf zoom level (~2.2 km × 1.6 km tiles at mid-latitudes). **Implication:** lower values produce fewer, heavier `.glb` files; higher values produce more HTTP requests. `14` is optimal for city-to-national scale; `17` is the recommended GitHub-publishable size for department demos (see **[Deployment Size Budget](#deployment-size-budget-measured-zoom-tradeoff-read-this-before-publishing-to-github-pages)**). |
| `tiles3d.lod_levels` | `--lod-levels <N>` | `3` | Number of additive multi-LOD levels (`refine: "ADD"`, default `z = 12..14`). **Implication:** prevents loading millions of small houses when zoomed out while guaranteeing zero geometry duplication. |
| *(CLI only)* | `--min-root-children <N>` | none | Minimum root `tileset.json` children for stable orthophoto draping (recommended: `>= 200`). **The constraint drives the zoom level:** the input vector extent is evaluated first, then `leaf_zoom` is raised (never lowered) until the estimated external sub-tileset count reaches `N`, capped at zoom `18`. A warning is logged if the extent is too small to reach `N`. **Implication:** higher zooms mean more, smaller `.glb` tiles and more HTTP requests — use it when roofs must be draped from orthoimagery. |
| `tiles3d.skirt_depth` | `--skirt-depth <METERS>` | `2.5` | Foundation wall depth extruded below ground elevation. **Implication:** prevents buildings from appearing to float on steep mountain slopes or across TIN simplification errors. |
| `tiles3d.vertical_datum` | `--vertical-datum <wgs84\|preserve>` | `"wgs84"` | Must match your terrain pyramid's `vertical_datum` so buildings sit flush on the terrain surface. |
| `tiles3d.vertical_shift` | `--vertical-shift <METERS>` | `0.0` | Constant vertical offset added to all 3D objects. |
| `tiles3d.gzip` | `--no-gzip` / `--gzip` | `true` | Gzip-compresses `.glb` tiles and external `sub/*.json` tilesets (~3× smaller archives). |
| `tiles3d.buildings_only` | `--buildings-only` / `--include-extra` | `false` | When `true`, only extrudes buildings and tanks (skips 3D lattice towers/pylons, bridges/dams, and sports fields for smaller/faster builds). |
| *(CLI only)* | `--dem <PATH>` | none | Optional DEM source used to drape 2D layers without Z coordinates (e.g. `zone_de_vegetation`, sports fields): accepts any GDAL raster/VRT **or** a `quantized-mesh` terrain pyramid (`.sqlite`, `.mbtiles`, `.pmtiles`, or sharded `.shards.json`) built by `cesium-tiler` / `cesium-export`. |
| *(CLI only)* | `--drape-step <METERS>` | none | Enables 2.5D terrain-conforming CDT draping (`spade` + isotropic Fibonacci interior points + `d²z` curvature pruning) for sloped surface polygons (`Vegetation`, `SportsField`, `Cadastre`) when `--dem` is set (e.g. `30`). |
| *(CLI only)* | `--drape-max-dz <METERS>` | `2.0` | Minimum polygon DEM relief (`max_z - min_z`) required to trigger `--drape-step` CDT subdivision (keeps flat plains at zero overhead). |
| *(CLI only)* | `--drape-curvature <METERS>` | `0.5` | Second-order curvature threshold (`|d²z|`) below which interior Fibonacci points on locally planar slopes are pruned (`0` disables pruning). |
| *(CLI only)* | `--drape <PATH>...` | none | Optional orthoimagery files or folders to bake onto building roofs (`TEXCOORD_0`). Mosaic headers are indexed once per run. |
| *(CLI only)* | `--drape-format <jpeg\|webp\|ktx2>` | `jpeg` | Baked roof texture format: **`jpeg`** (baseline glTF), **`webp`** (`EXT_texture_webp`, ~25–35% smaller on network), or **`ktx2`** (`KHR_texture_basisu`, 4–8× smaller GPU VRAM, requires `toktx` or `basisu` on `PATH`). |
| *(CLI only)* | `--ktx2-mode <auto\|uastc\|etc1s>`, `--no-ktx2-mipmaps`, `--ktx2-zcmp <1..=22>` | `auto` / mipmaps on | Fine-grained KTX2 control when `--drape-format ktx2`: choose **`uastc`** (high-precision blocks) vs **`etc1s`** (compact BasisLZ) instead of `auto` (`uastc` when quality ≥ 90), optionally disable mipmaps (`--no-ktx2-mipmaps`), or set Zstd supercompression level (`--ktx2-zcmp` on `toktx`). |
| *(CLI only)* | `--drape-max-size <PX>` | `1024` | Maximum baked roof texture dimension (pixels) per `.glb` tile. **Implication:** texture pixels — and therefore archive size, encode time and GPU VRAM — grow with the **square** of this value, while the native ortho resolution caps the useful size. See **[Roof Texture Budget: Measured `--drape-max-size` Tradeoff](#roof-texture-budget-measured---drape-max-size-tradeoff-read-this-before-draping)** for the full measurements and how to pick a value. |
| *(CLI only)* | `--drape-quality <1..=100>` | `78` | Quality level for baked JPEG/WebP roof textures (also guides KTX2 UASTC/ETC1S quality). |
| *(CLI only)* | `--compression <none\|quantize\|meshopt>` / `--meshopt` / `--quantize` / `--no-quantize` | `quantize` | Geometry encoding: **`none`** (`f32` + `u32`), **`quantize`** (`KHR_mesh_quantization` `u16`/`i8` + `u16` indices, `-38%` size), or **`meshopt`** (`+EXT_meshopt_compression`, `-48.5%` on Paris `D075`; `--meshopt` is shorthand for `--compression meshopt`). |

### Roof Texture Budget: Measured `--drape-max-size` Tradeoff (Read This Before Draping)

> **Why this study matters.** Draping orthoimagery onto roofs (`--drape`) turns geometry-only tiles into textured tiles: every affected `.glb` embeds one JPEG/WebP/KTX2 image, and that image dominates both the archive and GPU memory. The cost is **quadratic in `--drape-max-size`** (a `2048` px texture holds 4× the pixels of a `1024` px one and 16× those of a `512` px one), but the benefit is **not** quadratic: a tile can never show more detail than the source ortho contains. Choosing the largest value "to be safe" is therefore the most expensive default mistake in a draped pyramid — on the Paris `D075` department it multiplies the archive by **2.4×** for no visible gain on roofs. The measurements below locate that cliff precisely, so you can set the flag from evidence rather than intuition.

#### Synthetic, fully reproducible run (`recipes/comparisons/compare_drape_max_size.sh`)

120 buildings, identical geometry, z=14 leaf zoom, JPEG q=72, 2048×2048 ortho (~1.09 m/px native), warm-up build discarded:

| `--drape-max-size` | Build | SQLite | Tiles | Textured tiles | Roof texture bytes | Average texture | Average GPU VRAM / tile |
|---:|---:|---:|---:|---:|---:|---:|---:|
| `128` | 383 ms | 160.0 K | 9 | 9 | 12.2 K | 65×107 | 0.03 MiB |
| `256` | 470 ms | 208.0 K | 9 | 9 | 35.3 K | 127×213 | 0.10 MiB |
| **`512`** | **490 ms** | **272.0 K** | 9 | 9 | **101.2 K** | **238×382** | **0.35 MiB** |
| `1024` | 542 ms | 352.0 K | 9 | 9 | 226.8 K | 386×611 | 0.90 MiB |
| `2048` | 592 ms | 368.0 K | 9 | 9 | 253.3 K | 411×648 | 1.02 MiB |

Reading top to bottom: **`128 → 512` buys real detail** (average roof texture grows 4.7× in pixels, archive +70%), whereas **`512 → 2048` costs 35% more archive and ~3× more VRAM for only 1.7× more pixels** — the textures are already approaching the native ortho limit, so the extra texels are mostly upsampled imagery. Build time barely moves here because this tiny dataset is geometry-bound; on a department-scale pyramid the gap becomes minutes and gigabytes (real measurements below).

#### Real department-scale run (Paris `D075`, `leaf_zoom=17`, `--min-root-children 200`)

Identical 472 root children, 27,883 tiles and 564,633 features in all three variants (JPEG q=72, 15 cm BD ORTHO®):

| `--drape-max-size` | Build time | SQLite archive | Relative size | Relative VRAM |
|---:|---:|---:|---:|---:|
| `2048` | ~3 min | **1.89 GB** | 2.4× | 16× |
| `1024` | 288 s | **1.27 GB** | 1.6× | 4× |
| **`512`** (recipe default) | **274 s** | **0.80 GB** | **1.0×** | **1.0×** |

#### Decision rule

1. Compute the native pixel span of your finest tile: `tile_width_m / ortho_resolution_m`. For 15 cm BD ORTHO at z=17 this is ≈ 667 px, so any setting above `1024` is pure upsampling.
2. Use **`512`** for department/national pyramids where roofs are viewed from a city-wide camera: ~2.4× smaller archive than `2048` with no perceptible loss at that distance.
3. Use **`1024`** when end users zoom to street level and roof detail (dormers, chimneys) is part of the product: the sharpest setting a 15 cm source can justify.
4. Exceeding **`1024`** is only meaningful with sub-10 cm imagery **and** a zoom level high enough to resolve it; otherwise you pay gigabytes for pixels the source never had.

Reproduce the synthetic study at any time (no download; needs `python3` and `gdal_translate`):

```bash
./recipes/comparisons/compare_drape_max_size.sh
```

Re-run the real department comparison end to end (IGN recipe prerequisites required):

```bash
REUSE_BUILTINS=1 BUILDINGS_MODE=drape DRAPE_MAX_SIZE=512 ./recipes/terrain/build_pmtiles_dept_demo.sh
REUSE_BUILTINS=1 BUILDINGS_MODE=drape DRAPE_MAX_SIZE=1024 ./recipes/terrain/build_pmtiles_dept_demo.sh
```

---

## Deployment Size Budget: Measured Zoom Tradeoff (Read This Before Publishing to GitHub Pages)

> **Why this study matters.** A GitHub Pages site is capped at **1 GiB**, and that quota is shared by everything you publish: the viewer, the guides, the demo images, and every archive. Each resource has its own zoom cap (`--max-zoom` for terrain and imagery, `--leaf-zoom` for 3D Tiles), and every extra zoom level multiplies tile count by roughly 4×. The three caps interact: imagery alone can consume more than half of the quota for detail nobody sees at city scale, while buildings cost mostly geometry and barely move between leaf zooms. Measuring each resource separately is the only way to spend the quota on what is actually visible.

The run below uses Paris (`D075`, ~105 km², 564,633 buildings) with the full-detail pyramids already built by `recipes/terrain/build_pmtiles_dept_demo.sh`. Each row is a real `cesium-export --to-pmtiles` archive measured with a single shard, so shard splitting (which production uses at `--max-shard-size 90M`) does not distort comparisons. Terrain and imagery are re-exports of the *same* pyramid with a different `--max-zoom`; buildings are rebuilt per `--leaf-zoom` because a partial export would break `tileset.json`.

| Resource | Max zoom | Tiles | PMTiles size |
|---|---:|---:|---:|
| Terrain (RGE ALTI 1 m, quantized-mesh) | `15` | 896 | 1.3 MiB |
| Terrain | `16` | 3,252 | 3.5 MiB |
| Terrain | `17` | 12,482 | 11.2 MiB |
| Terrain | `18` | 48,852 | **32.7 MiB** |
| Imagery (BD ORTHO 15 cm, WebP q=78) | `15` | 470 | 8.1 MiB |
| Imagery | `16` | 1,691 | 29.7 MiB |
| Imagery | `17` | 6,420 | **104.4 MiB** |
| Imagery | `18` | 24,974 | **345.5 MiB** |
| Buildings (3D Tiles 1.1, `meshopt`) | `14` | 638 | 140.4 MiB |
| Buildings | `15` | 2,360 | 153.2 MiB |
| Buildings | `16` | 8,679 | 181.7 MiB |
| Buildings | `17` | 29,332 | **237.7 MiB** |
| Buildings | `18` | 84,020 | **346.8 MiB** |

**Reading the table.** Terrain and buildings are *cheap* in bytes: terrain peaks at **32.7 MiB** at `z=18`, and buildings reach **346.8 MiB** only at the builder's maximum `leaf_zoom=18`, because building payload is dominated by geometry (the tile count jumps 46× from `z=14` to `z=17` while the archive only grows 69%). Imagery is the opposite: it is **345.5 MiB at `z=18` — 56% of the entire quota**, and `z=18` alone is 70% of all imagery bytes. That is the single lever that decides whether a shared site fits.

| Combination | Terrain | Imagery | Buildings | Total | Headroom under 1 GiB |
|---|---:|---:|---:|---:|---:|
| **Recipe default** (all resources at maximum) | `z=18` | `z=18` | `z=18` | **725.0 MiB** | 299.0 MiB |
| **Shared site** (viewer + docs + other demos) | `z=18` | `z=17` | `z=18` | **483.9 MiB** | 540.1 MiB |
| **Leaner shared site** | `z=18` | `z=17` | `z=17` | **374.8 MiB** | 649.2 MiB |

### Decision rule

1. If the Pages site publishes **only** the three 3D resources, keep the current defaults (`TERRAIN_MAX_ZOOM=18`, `IMAGERY_MAX_ZOOM=18`, `BUILDINGS_STYLE_ZOOM=18` = `18/18/18`): 725.0 MiB leaves ~300 MiB of headroom, so no zoom has to be sacrificed to the quota.
2. If the site **also** hosts the viewer, guides, demo images, or other datasets (splats, point clouds, OSM overlays), cap imagery at **`z=17`** first: the total drops to 483.9 MiB and “costs” only the last 4× zoom step (≈39 cm/px instead of 15 cm), still sharper than most screens can resolve from a city-wide camera. Adding `BUILDINGS_STYLE_ZOOM=17` on top reaches 374.8 MiB.
3. Lower `BUILDINGS_STYLE_ZOOM` only as a second step: buildings shrink by just 33% (237.7 → 181.7 MiB) from `z=17` to `z=16`, while tile footprint doubles — and small tiles are exactly what keeps Cesium's runtime ortho draping under the GPU texture-unit limit. Going from `z=17` to `z=18` costs `+109.1 MiB` and `2.9×` the tiles, which the default recipe spends on close-up detail.
4. Terrain below `z=18` saves at most 21 MiB; it is never the bottleneck. Lower it only if you need to publish a much larger extent (a whole country) under the same quota.

Reproduce the sweep (the demo run below is required once; ~30 s afterwards):

```bash
./recipes/terrain/build_pmtiles_dept_demo.sh
./recipes/comparisons/compare_zoom_budget.sh
```

Publish the shared-site shape by overriding the imagery cap (add `BUILDINGS_STYLE_ZOOM=17` for the leaner variant):

```bash
IMAGERY_MAX_ZOOM=17 BUILDINGS_STYLE_ZOOM=18 TERRAIN_MAX_ZOOM=18 ./recipes/terrain/build_pmtiles_dept_demo.sh
```

---

## Section `[imagery]` — Orthoimagery Pyramid (`cesium-tiler build-imagery`)

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| *(CLI only)* | `-i, --input <PATH>...` | *(required)* | One or more orthoimagery files or directories (`.tif`, `.tiff`, `.jp2`, `.vrt`, COG, ECW/SID if supported by GDAL). Coarser layers are automatically stacked beneath finer layers in multi-resolution VRTs. |
| *(CLI only)* | `--source-srs <SRS>` | auto | Overrides source CRS (e.g. `"EPSG:2154"`) for imagery lacking embedded projection metadata. |
| `imagery.tile_format` | `--tile-format <webp\|jpeg\|png>` | `"webp"` | **`webp`** (recommended): ~30–40% smaller than JPEG + full alpha transparency for dataset borders, native in CesiumJS & all modern browsers. **`jpeg`**: universal opaque RGB (no transparency). **`png`**: lossless RGBA (~4×–8× larger). |
| `imagery.quality` | `--quality <1..100>` | `82` | Lossy compression quality for WebP/JPEG (ignored for PNG). **`75–82`** gives crisp aerial detail at minimal disk cost; **`85–92`** is archival quality (~1.5×–2× larger). |
| `imagery.scheme` | `--scheme <webmercator\|geodetic>` | `"webmercator"` | **`webmercator`** (`EPSG:3857`): standard MBTiles 1.3 / Slippy TMS grid (`2^z × 2^z`). **`geodetic`** (`EPSG:4326`): 1:1 Cesium geodetic grid (`2^(z+1) × 2^z`) matching `quantized-mesh-1.0`. |
| `imagery.min_zoom` | `--min-zoom <Z>` | `0` | Coarsest zoom level generated (`0` recommended for full globe zoom-out). |
| `imagery.max_zoom` | `--max-zoom <Z>` | `0` (auto) | Finest zoom level (`0` = computed automatically from source pixel resolution). **Major implication:** each `+1` zoom multiplies tile count and disk size by **~4×** (`z=15` ≈ 4.8 m/px; `z=17` ≈ 1.2 m/px; `z=18` ≈ 0.6 m/px; `z=19` ≈ 0.3 m/px). **Imagery is the largest single consumer of a 1 GiB Pages quota** (`z=18` = 345.5 MiB vs `z=17` = 104.4 MiB on Paris): see **[Deployment Size Budget](#deployment-size-budget-measured-zoom-tradeoff-read-this-before-publishing-to-github-pages)** before choosing this cap. |
| `imagery.tile_size` | `--tile-size <256\|512>` | `256` | Tile edge size in pixels (`256` standard; `512` hi-DPI reduces request count 4× with 4× larger tiles). |
| `imagery.nodata_black` | `--nodata-black` / `--no-nodata-black` | `false` | Treats exact pure-black RGB `(0, 0, 0)` pixels as transparent NoData collars (useful for legacy ortho tiles without an alpha/mask band). |

> **User Note — JPEG 2000 / IGN BD ORTHO®: reliability over raw speed.**
>
> `build-imagery` decodes `.jp2` files on GPU via **NVIDIA `nvJPEG2000`** (`libnvjpeg2k.so.0` + `libcudart.so` loaded dynamically via `dlopen` when available, for windows `≤ 4096×4096`), and otherwise falls back to the GDAL `JP2OpenJPEG` (`libopenjp2`) driver with direct 1:1 reads (no global VRT) to leverage built-in wavelet overviews, keeping at most 12 open datasets per thread. For encoding, `--tile-format webp` calls `libwebp` directly via `dlopen` (`method = 1`, `RGBX`/`RGBA` import without `/vsimem/`), with automatic fallback to GDAL. Parallelism comes from Rust worker threads, **never** from internal codec thread pools.
>
> - **Keep `OPJ_NUM_THREADS=0`** (`0` disables the OpenJPEG pool; `1` spawns a 1-thread pool, which risks heap corruption under heavy concurrency). The binary already sets `OPJ_NUM_THREADS=0`, `GDAL_NUM_THREADS=1`, `VRT_NUM_THREADS=1`, and `JP2OPENJPEG_USE_THREADED_IO=NO` if unset — do not override them with `ALL_CPUS`.
> - **Without an NVIDIA GPU / `nvJPEG2000`**, all `.jp2` inputs route through GDAL `JP2OpenJPEG` (`gdalinfo --formats`). Verify that `libnvjpeg2k.so.0` + `libcudart.so` are present on your `LD_LIBRARY_PATH` if you expect GPU decoding.
> - **Sizing:** `--gdal-readers 4..8` saturates NVMe bandwidth, with `--workers` reduced accordingly (e.g., 16/8 on a 24-core host). `GDAL_CACHEMAX=1024..2048` is sufficient; `8192` does not speed up decoding. If OpenJPEG still crashes under load, **step down to `--gdal-readers 1`** — `script/relaunch_imagery.sh` does this automatically (`8 → 4 → 2 → 1` after 3/6/9 crashes).
> - **`--resume` is O(1)** thanks to `<work_dir>/.imagery_checkpoint.bin`: the Morton FIFO is restored directly without re-decoding all `z=14` tiles. Without this file (runs started before the update or with changed parameters), the tiler falls back to the legacy O(N) MBTiles scan for backward compatibility. Do not delete this file during a build.
> - **For unattended runs**, use `./script/relaunch_imagery.sh`: it checks that the MBTiles schema is readable before each resume (opening SQLite recovers the WAL; a full `quick_check` takes >15 min on a 150 GiB archive and is left as a manual check), detects stalled progress, automatically steps down `--gdal-readers`, and only exits on a clean completion (exit code 0 + `Imagery pyramid complete` + MBTiles metadata).

---

## Mapbox-Style Vector Pyramids (`cesium-tiler build-vector`)

Converts any OGR-readable vector datasets (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`) or native `.osm.pbf` extracts ([`cesium-osm`](../crates/cesium-osm/)) into a **styled transparent 256×256 RGBA WebP/PNG pyramid** (`--tile-format webp` [default] / `png`) or a **Mapbox-style MVT pyramid** (`--tile-format mvt` `.pbf`) ready for `cesium-viewer --imagery` or `cesium-export`.

| CLI Flag | Default | Implications & Tuning Guidance |
|---|---|---|
| `-i, --input <PATH>...` | optional with `--style` | One or more vector files (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`, `.osm.pbf`) or directories, searched recursively and reprojected to `EPSG:4326` / WebMercator on the fly. |
| `--style <STYLE.json>` | none | Mapbox/MapLibre GL Style v8 JSON (`version`, `name`, `sources`, `layers` with `type`: `fill`/`line`/`circle`, `source-layer`, `minzoom`/`maxzoom`, `filter`, and `paint`). |
| `-o, --output <PATH>` | `[paths].output_dir/vector.*` | `.mbtiles`/`.sqlite` for `--format sqlite` (default); a directory for `--format dir`. |
| `--format <sqlite\|dir>` | auto | `sqlite` writes an MBTiles container (`tiles` + `metadata` including `vector_layers` TileJSON and embedded `style`); `dir` writes `{z}/{x}/{y}.{pbf\|png}`. |
| `--tile-format <webp\|png\|mvt>` | `webp` | `webp` (smallest footprint) and `png` pre-render transparent 256×256 RGBA tiles from the Mapbox `paint`/`layout` rules; `mvt` encodes Mapbox Vector Tiles v2.1 (points, lines, polygons). |
| `--quality <1..=100>` | `55` | WebP encoding quality for `--tile-format webp` (55 gives ~2× smaller tiles than 85 on flat vector overlays). |
| `--layer <NAME>` | `"features"` | Default `source-layer` name when `--style` is not provided. |
| `--bbox <W,S,E,N>` | full extent | Geographic clip in EPSG:4326 degrees, e.g. `--bbox 2.25,48.80,2.40,48.95`. |
| `--min-zoom <Z>` / `--max-zoom <Z>` | `8` / `14` | Pyramid zoom range. |
| `--simplification <F>` | `1.0` | Tile-space vertex deduplication/simplification threshold in `0..=4096` MVT units. |
| `--max-tile-size <BYTES>` | `2000000` | Encoded MVT tile size cap in bytes. |
| `--gzip` / `--no-gzip` | `true` | Gzip-compresses `.pbf` MVT tiles via `libdeflate` (`Content-Encoding: gzip`). |
| `--attributes <A,B,...>` | all (max 16) | Comma-separated attribute allowlist to include in MVT tiles. |
| `--workers <N>` | config `workers` | Rayon worker threads for parallel clipping, encoding/rendering, and compression. |

Example `style.json` (Mapbox GL Style v8 subset):
```json
{
  "version": 8,
  "name": "France Vector Layers",
  "sources": {
    "bdtopo": { "type": "vector", "tiles": ["./data/routes.fgb", "./data/hydro.shp"] }
  },
  "layers": [
    {
      "id": "major-roads",
      "type": "line",
      "source": "bdtopo",
      "source-layer": "routes",
      "minzoom": 8,
      "maxzoom": 14,
      "filter": ["in", "nature", "Autoroute", "Nationale"],
      "paint": { "line-color": "#f59e0b", "line-width": 2.0, "line-opacity": 0.9 }
    }
  ]
}
```

---

## Section `[server]` — Standalone Test & Visualization Server (`cesium-viewer`)

*(Dedicated standalone executable with zero GDAL and zero system SQLite dependencies — auto-loads `[server]` from `./cesium-tiler.toml` unless `--no-config` is passed.)*

| `cesium-tiler.toml` Key | CLI Override Flag(s) | Default | Implications & Tuning Guidance |
|---|---|---|---|
| *(CLI only)* | `<PATH>` | *(optional)* | Terrain directory or `.sqlite` / `.mbtiles` archive to serve at `/tiles/`. |
| `server.tiles3d` (repeatable line) | `--tiles3d NAME=PATH` (repeatable) | none | Optional OGC 3D Tiles 1.1 directory or `.sqlite` archive served simultaneously at `/tiles3d/{name}/tileset.json`. The CLI accepts a plain `PATH` (name = file/directory stem) or an explicit `NAME=PATH`; names must be unique. Multiple sources get independent viewer toggles. |
| *(CLI only)* | `--tiles3d-style <FILE.json>` | none | Optional `Cesium3DTileStyle` JSON file applied automatically to loaded 3D Tilesets in `cesium-viewer`. |
| `server.imagery` | `--imagery <PATH>` | `""` | Optional local offline orthoimagery MBTiles/SQLite archive or TMS directory served at `/imagery/` and automatically selected as the default CesiumJS basemap (repeatable with `NAME=PATH`). |
| *(CLI only)* | `--geocoder <PATH>` | none | Optional offline address SQLite DB (`format=cesium-geocoder`, built by [`script/geocoder`](../script/README.md)). Enables the viewer search bar (`/api/geocode`) and click-to-address reverse lookup (`/api/reverse`). |
| *(CLI only)* | `-c, --config <PATH>` / `--no-config` | `./cesium-tiler.toml` (auto) | Load a specific `cesium-tiler.toml` or ignore `./cesium-tiler.toml`. |
| `server.host` | `--host <ADDR>` | `"127.0.0.1"` | Bind address (`"127.0.0.1"` = local machine only; `"0.0.0.0"` = accessible on your LAN). |
| `server.port` | `-p, --port <PORT>` | `8080` | TCP listening port for both the tile API and the embedded CesiumJS viewer (`http://<host>:<port>/`). |
| `server.wms_url` | `--wms-url <URL>` | `""` | Custom WMS base imagery endpoint added to the embedded CesiumJS viewer (default viewer provides global EOX Sentinel-2, Esri World Imagery, and OpenStreetMap). |
| `server.wms_layer` | `--wms-layer <LAYER>` | `""` | WMS layer name paired with `wms_url`. |

The browser reads `/viewer-config.json` (`terrain`, `tilesets3d`, imagery/WMS settings, `hasGeocoder`). `window.cesiumViewer` is exposed for automation/debugging.

---

## Standalone Exporter (`cesium-export`) — Zero GDAL / Zero System SQLite

`cesium-export` converts any terrain (`quantized-mesh-1.0`), OGC 3D Tiles 1.1 (including `build-mesh --format sqlite` octree archives to directory/TAR), orthoimagery MBTiles 1.3, or offline geocoder archive (`.sqlite`, `.mbtiles`, `.tar[.gz]`, or `.sql[.gz]`) into static files, POSIX TAR archives, MariaDB SQL dumps, or sharded **PMTiles v3** archives on any bare machine (no GDAL, no SQLite, no GPU required):

| CLI Flag | Default | Implications & Tuning Guidance |
|---|---|---|
| `-i, --input <PATH>` | *(required)* | Input `.sqlite`, `.mbtiles`, `.tar`/`.tar.gz`/`.tgz`, or MariaDB pyramid `.sql`/`.sql.gz` dump. |
| `-o, --output <DIR>` | *(required)* | Destination folder for `{z}/{x}/{y}.{terrain\|glb\|webp\|jpg\|png}` + `layer.json` / `tileset.json` / `tilemapresource.xml` / `WMTSCapabilities.xml` / `tilejson.json` / `geocoder.json` (or `.tar` output path). |
| `--archive <FILE.tar[.gz]>` | — | Stream the pyramid directly into a single POSIX USTAR `.tar` / `.tar.gz` archive without unpacking millions of files on disk. |
| `--to-pmtiles <FILE.pmtiles>` | — | Export a pyramid into one or more **PMTiles v3** archives (works from `.sqlite`, `.mbtiles`, `.tar[.gz]`, or `.sql[.gz]`). For 3D Tiles 1.1 with `sub/*.json` or `.subtree`, automatically emits `<stem>_meta.sqlite` (including the `tile_bounds` spatial index for out-of-frustum sensor queries) + `<stem>.shards.json`. Terrain PMTiles automatically normalize `layer.json` (`bounds`, `minzoom`, `maxzoom`, `scheme: "tms"`, `projection: "EPSG:4326"`, `verticalDatum`, `geoidOffsetMeters`, `available`). |
| `--to-mysql <FILE.sql[.gz]>` | — | Export a `cesium-geocoder` **or pyramid** (terrain, imagery, 3D Tiles) into a MariaDB 10.6+ / MySQL 8+ `.sql` / `.sql.gz` dump (`LONGBLOB` hex batches). |
| `--to-postgis <FILE.sql>` | — | For `cesium-geocoder` archives: write a standalone PostGIS dump (`geometry(Point,4326)` + GiST + `tsvector`/GIN + `COPY ... FROM STDIN`). |
| `--shards <N>` | — | Split `--to-pmtiles` or `--to-mysql` output into `N` balanced shards (`tile_column % N`) and emit `<stem>.shards.json`. Conflicts with `--max-shard-size`. |
| `--max-shard-size <SIZE>` | — | Automatically compute shard count so each shard stays under `SIZE` (e.g. `45G`, `500M`) and emit `<stem>.shards.json`. |
| `--unpack-meta-json` | `false` | When using `--to-pmtiles` on 3D Tiles 1.1, unpack `tileset.json`, plain-JSON `sub/*.json`, and binary `.subtree` files into `<stem>_meta/` alongside `<stem>_meta.sqlite`, and emit `meta_dir` / `tileset_json` keys in `<stem>.shards.json` for static hosts (GitHub Pages / S3 / R2). |
| `--unpack-meta-only` | `false` | Unpack `tileset.json`, `sub/*.json`, and `.subtree` from an existing `<stem>_meta.sqlite` (or 3D Tiles `.sqlite`) into `-o <DIR>` without touching `.glb` tiles, and update any sibling `<stem>.shards.json` with `meta_dir` / `tileset_json`. |
| `--keep-implicit` | `false` | Preserve 3D Tiles 1.1 `implicitTiling` and `.subtree` payloads when exporting to PMTiles (explicit pipeline flag; `.subtree` files are packaged in `_meta.sqlite` / `_meta/`). |
| `--min-zoom <Z>` / `--max-zoom <Z>` | all | Optional zoom range filter (e.g. export only `z = 0..14` for a preview server). |
| `--gunzip` | `false` | Decompress gzipped terrain/3D Tiles during export (ignored for imagery; increases terrain disk usage ~3×). |
| `--service tms\|wmts\|xyz` | `tms` | Imagery only. **TMS** keeps bottom-up rows (`tilemapresource.xml`); **WMTS** flips to top-down rows (`WMTSCapabilities.xml`); **XYZ** flips to top-down rows (`tilejson.json`). |
| `--wmts-base-url <URL>` | `.` | Public base URL written into the WMTS `GetCapabilities` / `ResourceURL`. |
| `--web-config` | `false` | Writes ready-to-use Apache (`.htaccess`), Nginx (`nginx_*.conf`), and Caddy (`Caddyfile`) configs in the output directory. |
| `--serve` / `--port <PORT>` | `false` / `8085` | Serves the exported static directory over HTTP/1.1 with CORS, `.terrain`/`.glb` MIME types, and automatic `Content-Encoding: gzip`. |
| `--workers <N>` | `cores - 2` | Parallel filesystem writer threads (~40,000 tiles/s on NVMe). |
| `--resume` | `false` | Skips tiles or shard outputs that already exist on disk. |
| `--no-db-copy` | `false` | Skip copying `addresses.sqlite` or unpacking tiles to disk when using `--to-mysql` / `--to-pmtiles` / `--to-postgis`. |

> **Sharded PMTiles Server Guide:** See [`docs/PMTILES_SHARDING.md`](PMTILES_SHARDING.md) for the `.shards.json` + `_meta.sqlite` + PMTiles v3 specification to implement a tile server in any language (PHP, Node.js, Python, Rust, Go).

---

## Additional `cesium-tiler` Utility Subcommands

| Subcommand | Key Flags | Purpose |
|---|---|---|
| **`cesium-tiler init`** | `-o <PATH>`, `--profile <workstation\|balanced\|dedicated>`, `-y/--non-interactive` | Inspects host hardware (CPU, RAM, GPUs, disk, geoids) and interactively generates a didactic `cesium-tiler.toml`. |
| **`cesium-tiler merge`** | `-i <SQLITE\|DIR>...`, `-o <SQLITE>`, `--no-overviews`, `--min-zoom <Z>`, `--max-error <M>`, `--delete-inputs` | Merges per-department Terrain, 3D Tiles 1.1, or Imagery `.sqlite` archives into one unified archive, merging border tiles and rebuilding `z_max-1..min_zoom` overviews. |
| **`cesium-ign-downloader --pipeline`** | `--pipeline <FILE.toml\|json>`, `-j <N>`, `-x <N>`, `--convert-workers <N>` | Declarative multi-job streaming pipeline (`[tools]` + `[[jobs]]` + hooks `on_start`, `on_department`, `on_department_error`, `on_all_downloaded`, `on_complete`, `on_error` + `keep_raw`). See [`docs/IGN_PIPELINE.md`](IGN_PIPELINE.md). |
| **`cesium-tiler build-vector`** | `-i <SHP\|GPKG\|FGB...>`, `--style <STYLE.json>`, `-o <MBTILES>`, `--tile-format <webp\|png\|mvt>`, `--quality <1..=100>`, `--layer`, `--bbox`, `--min-zoom/--max-zoom`, `--simplification`, `--attributes`, `--format`, `--gzip/--no-gzip` | Builds a Mapbox-style WebP/PNG raster or MVT vector pyramid (`--quality` defaults to `55` for vector overlays, independent of `build-imagery` ortho `--quality`). |
| **`cesium-tiler build-mapsforge`** | `-i <OSM.PBF\|GPKG\|PARQUET\|FGB\|SHP>...`, `-o <FILE.map>`, `--tag-mapping <FILE.xml\|json>`, `--comment <TEXT>` | Builds a native parallel **MapsForge v3 (`.map`)** offline vector map (Locus Map / Cruiser) with tag-mapping filtering, Douglas-Peucker simplification, tile clipping, and adaptive single/double-delta VBE encoding across 3 zoom intervals (`0..7`, `8..11`, `12..21`). |
| **`cesium-tiler build-mesh`** | `-i <OBJ\|GLB\|GLTF>`, `-o <DIR\|SQLITE>`, `--format <dir\|sqlite>`, `--max-tris-per-node <N>`, `--max-depth <N>`, `--min-node-size <M>`, `--compression <none\|quantize\|meshopt\|draco>`, `--qem-ratio <F>` (default `0.5`), `--no-qem`, `--atlas`, `--atlas-max-size <PX>`, `--atlas-format <jpeg\|webp\|ktx2>`, `--atlas-quality <1..=100>`, `--ktx2-mode <auto\|uastc\|etc1s>`, `--no-ktx2-mipmaps`, `--ktx2-zcmp <1..=22>`, `--origin "LON,LAT,ALT"`, `--up-axis <y\|z\|neg-y>`, `--source-srs <SRS>`, `--vertical-datum <wgs84\|preserve>`, `--geoid-grid <PATH>`, `--vertical-shift <M>`, `--gzip` | Converts a Wavefront `.obj` (+ `.mtl`), `.glb` or `.gltf` (including multi-primitive materials and embedded textures) into an OGC 3D Tiles 1.1 pyramid (adaptive octree, multi-LOD `REPLACE` via QEM `0.5` by default, `.glb` with quantization/`meshopt`/optional pure-Rust `KHR_draco_mesh_compression` via `--features draco`, `tileset.json`). Output to a directory or a single SQLite archive. Optional georeferencing transforms vertices to ECEF and emits `region` bounding volumes; optional `--atlas` packs per-material textures via MaxRects, remaps UVs, composites RGBA pixels, and embeds JPEG/WebP/KTX2 (`uastc`/`etc1s`, optional Zstd & mipmaps) textures directly in `.glb`. |
| **`cesium-tiler build-pointcloud`** | `-i <LAS\|LAZ\|E57\|DIR>...`, `-o <SQLITE\|DIR>`, `--source-srs <SRS>`, `--leaf-zoom <Z>`, `--lod-levels <N>`, `--vertical-datum <wgs84\|preserve>`, `--geoid-grid <PATH>`, `--compression <none\|quantize\|meshopt\|draco>`, `--draco-precision-meters <F>` (default `0.005`), `--attributes <SPEC>` (`*`/`all`/wildcards), `--extra-attributes`, `--discard-classification`, `--discard-intensity`, `--discard-rgb`, `--meshopt`, `--quantize`/`--no-quantize`, `--implicit-tiling`, `--no-gzip` | Converts `.las` / `.laz` / `.copc.laz` / `.e57` (ASTM E2807) point clouds into OGC 3D Tiles 1.1 `.glb` `POINTS` pyramids with `COLOR_0`, quantization/`meshopt`/optional pure-Rust `KHR_draco_mesh_compression` (`--features draco`), `EXT_structural_metadata` (`classification`, `intensity`, plus optional `return_number`, `number_of_returns`, `point_source_id`, `user_data`, `gps_time`), and optional `implicitTiling` (`--implicit-tiling` with `--format dir`). |
| **`cesium-tiler build-splats`** | `-i <PLY\|SPLAT\|SPZ\|DIR>...`, `-o <SQLITE\|DIR>`, `--origin "LON,LAT,ALT"`, `--up-axis <y\|z\|neg-y>`, `--source-srs <SRS>`, `--vertical-datum <wgs84\|preserve>`, `--leaf-zoom <Z>`, `--lod-levels <N>`, `--max-splats-per-tile <N>`, `--max-tile-span-m <M>`, `--sh-degree <0..=3>`, `--refine <replace\|add>`, `--min-opacity <F>`, `--min-importance <F>`, `--spz-only`, `--implicit-tiling`, `--no-gzip` | Converts 3D Gaussian Splatting `.ply` (binary/ASCII, SH `0..=3`), `.splat`, and `.spz` (Niantic SPZ) scenes into OGC 3D Tiles 1.1 `.glb` `KHR_gaussian_splatting` pyramids with voxel-merged `REPLACE` LODs and an embedded **SPZ v3** blob per tile (`KHR_gaussian_splatting_compression_spz_2`, `bufferView` 0 driven by [`splats/spz.rs`](../crates/cesium-tiler-core/src/splats/spz.rs), the only payload CesiumJS `1.140+` rasterizes as splats; raw attributes remain as the `POINTS` fallback unless `--spz-only` is set for ~5–10x smaller GLBs; `--max-tile-span-m` raises `--leaf-zoom` automatically to preserve SPZ 24-bit precision; supports `--implicit-tiling` with `--format dir`). |
| **`cesium-tiler build-voxels`** | `-i <RASTER>`, `-o <DIR>`, `--min-height <M>`, `--max-height <M>`, `--grid-xy <N>`, `--property-name <NAME>`, `--geometric-error <M>` | Converts a multi-band GDAL raster (GeoTIFF, NetCDF, Zarr; bands = Z slices) into an OGC `3DTILES_content_voxels` octree directory (`tileset.json`, `subtrees/0.0.0.0.subtree`, `0/0/0/0.glb` with `EXT_structural_metadata`). |
| **`cesium-tiler build-temporal`** | `-i <EPOCH=PATH>...`, `-o <DIR>` | Combines multiple dated OGC 3D Tiles 1.1 directories into a single temporal root `tileset.json` linking each epoch via relative URI and ISO-8601 `extras.epoch` metadata. |
| **`cesium-tiler build-instances`** | `-i <GEOJSON>`, `-o <DIR>`, `--preset <tree\|lamp>`, `--leaf-zoom <Z>`, `--default-alt <M>`, `--default-scale <F>`, `--dem <PATH>`, `--vertical-datum <wgs84\|preserve>` | Packs GeoJSON `Point`/`MultiPoint` placements into OGC 3D Tiles 1.1 `.glb` tiles using `EXT_mesh_gpu_instancing` (`TRANSLATION`, `ROTATION`, `SCALE` around a single shared prototype mesh, with optional `--dem` terrain draping). |
| **`cesium-tiler build-citygml`** | `-i <GML\|CITYGML>`, `-o <DIR>`, `--leaf-zoom <Z>`, `--source-srs <SRS>`, `--vertical-shift <M>` | Parses CityGML 2.0/3.0 LoD2/LoD3 `<Building>` surfaces (`RoofSurface`, `WallSurface`, `GroundSurface`) into semantic OGC 3D Tiles 1.1 `.glb` tiles with `EXT_mesh_features`, `EXT_structural_metadata`, and automatic/explicit CRS reprojection. |
| **`cesium-tiler build-ifc`** | `-i <IFC>`, `-o <DIR>`, `--origin "LON,LAT,ALT"`, `--leaf-zoom <Z>`, `--vertical-shift <M>` | Parses ISO-10303-21 STEP `.ifc` (`IFC2X3`/`IFC4`) BIM models (`IfcExtrudedAreaSolid`, `IfcFacetedBrep`, hierarchical `IfcLocalPlacement`) into semantic OGC 3D Tiles 1.1 `.glb` tiles with `EXT_mesh_features` + `EXT_structural_metadata` (`global_id`, `ifc_class`, `name`). |
| **`cesium-tiler build-mnh`** | `-i <FGB\|GPKG\|SHP\|GEOJSON>...`, `-o <SQLITE\|DIR>`, `--format <sqlite\|dir>`, `--terrain-format <quantized-mesh\|terrain-rgb\|terrarium>`, `--tile-format <png\|webp>`, `--min-zoom <Z>`, `--max-zoom <Z>`, `--height-attr <NAME>`, `--nature-attr <NAME>`, `--default-height <M>`, `--overview-mode <max\|mean>`, `--max-error <M>`, `--normals`, `--bounds <W,S,E,N>`, `--base-dem <PATH>`, `--workers <N>` | Rasterizes 2D vegetation polygons into a pure **Canopy Height Model (MNH: height above ground)** pyramid (`0.0 m` outside vegetation, `h_veg` inside) in `quantized-mesh-1.0`, `TerrainRGB`, or `Terrarium` format (with lossless `VP8L` WebP option via `--tile-format webp`) via 64-shard macro-cell spilling (optional `--base-dem` adds `MNT + MNH = MNS`). |
| **`cesium-tiler combine-tilesets`** | `-i <PATH[@lon,lat,height[,yaw,pitch,roll[,scale]]]>...`, `-o <DIR>`, `--copy-assets` | Composes heterogeneous OGC 3D Tiles 1.1 directories into a single master `tileset.json` with union `region` bounding volume and optional ENU placement transforms. |
| **`cesium-tiler convert-tileset`** | `-i <DIR>`, `-o <DIR>`, `--max-depth <N>`, `--copy-assets` | Materializes an OGC 3D Tiles 1.1 `implicitTiling` (`.subtree` quadtree/octree) directory into a standard explicit `tileset.json` hierarchy. |
| **`cesium-tiler inspect`** | `<FILE \| SQLITE>`, `--tile z/x/y` | Decodes a `.terrain` file (or SQLite entry) and prints ECEF header, height range, Horizon Occlusion Point, vertex/triangle counts, normals, watermask, and Extension 4 metadata. |
| **`cesium-tiler repair-roots`** | `<SQLITE>` | Repairs low-zoom (`z <= 5`) root tiles in-place (< 1 s) for legacy archives so CesiumJS 3D mode renders the globe immediately. |
| **`cesium-tiler generate-test-dem`** | `-o <TIF>`, `--west/--south/--east/--north`, `--width/--height` | Generates a synthetic alpine GeoTIFF DEM for zero-download testing and benchmarking. |
| **`cesium-tiler info`** | *(none)* | Prints the full hardware & environment report (CPU, RAM, detected `wgpu` GPUs, GDAL version, free disk space, local geoids). |
