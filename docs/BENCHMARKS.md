# Measured Benchmarks & Honest Methodology

All benchmarks below were measured on the reference development workstation unless noted otherwise:
- **CPU:** Intel Core Ultra 9 275HX (24 logical cores)
- **GPU:** NVIDIA GeForce RTX 5060 Laptop GPU (Vulkan / `wgpu`)
- **RAM:** 62.2 GiB
- **Storage:** NVMe SSD (`/dev/nvme1n1p1`)

---

## 1. National Terrain Pipelines (Streaming `cesium-ign-downloader --pipeline` + `merge` + `PMTiles v3`)

| Dataset | Scope & Zoom | Output Produced | Disk Footprint | Elapsed Wall Time |
|---|---|---|---|---|
| **RGE ALTI® 1 m France** (`z = 0..17`, `E = 1.0 m`, geoids + hydro) | 104 deliveries (`614.91 GiB` raw decompressed) | **47,718,767 tiles** across 4 PMTiles v3 shards (`rgealti_1m_p0..p3.pmtiles`) | **265.79 GiB** peak (`56.8%` savings) → **100.51 GiB** final (**6.12×** vs raw) | **19 h 19 m 08 s** (`69,544.6 s`) |
| **BD ALTI® 25 m France** (`z = 0..13`, `merge` + PMTiles) | 104 deliveries (`11.1 GiB` peak) | `bdalti_25m.pmtiles` (`138,792` border tiles merged) | **4.02 GiB** (1 inode) | **20 min 24 s** |
| **Urban 1 m LiDAR (`D075` Paris, 138 tiles)** | `z = 0..18`, `E = 1.0 m` | **48,852 tiles** · `597 B/tile` avg at `z = 18` | **50 MiB** | **2.9 s** (`16,926 tiles/s`) |
| **Alpine 1 m LiDAR (`D005` Alps sample, 40 tiles)** | `z = 0..18`, `E = 1.0 m` | **13,480 tiles** · `674 B/tile` avg at `z = 18` | **22 MiB** | **4.0 s** (`3,342 tiles/s`) |

### Honest Caveats on the `19 h 19 m 08 s` (`RGE ALTI® 1 m`) Run

- **End-to-end time, not pure GPU tiling time:** The `69,544.6 s` (`19 h 19 m`) wall-clock measurement includes downloading all **104** `.7z` archives over the internet from IGN Geoplateforme, decompressing `614.91 GiB` of GeoTIFFs, running per-department `cesium-tiler build` (`z=17`), running `cesium-tiler merge` (`z=0..17`), and packaging into 4 sharded PMTiles v3 archives (`cesium-export --to-pmtiles --max-shard-size 45G`).
- **Contended host (real-world multitasking):** During this run, the **RTX 5060 GPU was shared with desktop applications** (slowing individual department builds from ~8–11 min to ~24–30 min during heavy desktop GPU usage), and the entire **4.8 GiB France OpenStreetMap pipeline** (`build-vector`, `build3dtiles`, `build-geocoder`, `build-mapsforge`) also ran concurrently on CPU/NVMe. On an idle, dedicated host, wall time is significantly lower.
- **Why `100.51 GiB` (1 m) vs `38 GiB` (earlier 5 m / coarser test) at `z = 0..17`:** Both archives contain ~47.72 million tiles (`z = 0..17`, gzipped, `octvertexnormals` + `watermask`). Sampling identical `z = 17` coordinates shows that flat plains still simplify to **`4` vertices/tile (`164 B`)** in both (Landes, Brittany), whereas **urban embankments (`46` vs `6` vertices in Paris)** and **alpine ridges (`1,329` vs `946` vertices in Savoie)** preserve true 1 m micro-relief (`max_error = 1.0 m`). If a ~40–50 GiB target is required for hosting, raise `--max-error` to `1.5–2.0 m` or pass `--no-normals`.

---

## 2. National OpenStreetMap France Pipeline (`france-latest.osm.pbf`, 4.8 GiB)

Reproducible via [`recipes/terrain/build_osm_example.sh`](../recipes/terrain/build_osm_example.sh).

| Stage (`cesium-osm` Pure-Rust) | Input / Scope | Output Produced | File Size | Elapsed Time |
|---|---|---|---:|---:|
| **`build-vector`** | `58,111,921` features (`z = 6..15`, WebP q=55) | **312,548 tiles** (`osm_overlay.mbtiles`) | **575 MiB** (`485.4 MiB` tiles) | **201.0 s** (`204 s` wall) |
| **`build3dtiles`** *(standalone, no DEM)* | `47,886,179` buildings (`z = 12..14`, 23 workers) | **578,386 `.glb` tiles** · **888.0M triangles** | **20 GiB** (`16,388.6 MiB` payload) | **631.2 s** (`641 s` wall) |
| **`build-geocoder`** | `20,290,829` features scanned (`316,926/s`) | **12,987,816 addresses** (`FTS5` + trigram + `R*Tree`) | **2.4 GiB** (`2,376.5 MiB`) | **114.4 s** |
| **`build-mapsforge`** | `4,633,724` POIs + `67,936,951` ways (`3` subfiles) | `france.map` (Locus Map / MapsForge v3) | **3.4 GiB** (`3,470.31 MiB`) | **367.3 s** (`442 s` wall) |

### Honest Caveats on the OSM France Run

- **Ran at lowest priority under contention:** Executed with `nice -n 19 ionice -c3` **concurrently with the `RGE ALTI® 1 m` national pipeline**, sharing CPU threads and NVMe I/O.
- **No DEM draping in `build3dtiles`:** `build3dtiles` ran standalone without `--dem` (so buildings sit at base elevation `0 m`; pass `--dem <terrain.sqlite>` to drape footprints onto terrain).

---

## 3. Standalone Serving & Exporting Throughput

| Tool / Mode | Workload | Footprint | Throughput / Time |
|---|---|---|---|
| **`cesium-viewer`** | HTTP/1.1 Keep-Alive + SQLite pool | RAM < 100 MiB | **7,280 req/s** |
| **`cesium-export`** (static dir) | SQLite/MBTiles → `.terrain`/`.glb`/`.webp` + `.htaccess` | — | **42,025 tiles/s** |
| **`cesium-export --to-pmtiles`** | `bdalti_25m` (`234,571` tiles) → PMTiles v3 | **4.02 GiB** (1 inode) | **81,066 tiles/s** (`2.89 s`) |

---

## 4. Comparative Terrain Benchmark (`cesium-tiler` vs `ctb-tile` vs `tin-terrain`)

Reproducible native-binary comparison ([`bench/benchmark_terrain.sh`](../bench/benchmark_terrain.sh)) on **IGN RGE ALTI 1 m** (`40` Landes flat, `29` Finistère coastal, `73` Savoie alpine — `z = 0..17`, `E = 1.0 m`, `--format dir`):

| Tool | Completed | Prep (`gdalwarp`) | Conversion | Total Time | Peak RAM | Throughput |
|---|---|---:|---:|---:|---:|---:|
| **`cesium-tiler`** | **3 / 3** | **0.0 s** *(reads `EPSG:2154` directly)* | **253.5 s (4 min 14 s)** | **253.5 s** | **2.53–2.60 GiB** | **7,034–7,970 tiles/s** |
| `ctb-tile` (`ahuarte47`) | 0 / 3 *(OOM `SIGKILL`)* | 1,461.9 s *(24 min 22 s)* | >2,931.6 s *(partial)* | >4,393.4 s *(>73 min)* | **43.8–50.2 GiB** | 1,258–1,442 tiles/s |
| `tin-terrain` (`heremaps`) | 0 / 3 *(`bad_alloc`/OOM)* | 1,580.7 s *(26 min 21 s)* | 186.4 s *(0 tiles)* | 1,767.1 s *(~29 min)* | up to **52.3 GiB** | 0 tiles/s |

- **Head-to-head on `3 × 10 km × 10 km` crops (`1 m`, `z = 0..17`, where all 3 tools succeed `3/3`):** `cesium-tiler` completes all 3 zones in **`4.26 s` total** (`1.42 s` each, `5,720–5,982 tiles/s`, `1.5 GiB` RAM) vs **`40.91 s`** (`9.6×` slower, `8.5–9.5 GiB` RAM) for `ctb-tile` and **`126.77 s`** (`29.8×` slower, up to `57.2×` slower in alpine Savoie) for `tin-terrain`.
- Full breakdown across all 3 campaigns: **[`bench/ANALYSIS.md`](../bench/ANALYSIS.md)**.

---

## 5. Paris (`D075`) 3D Tiles Texturing & PMTiles v3 Demo Benchmark

Reproducible via [`recipes/terrain/build_pmtiles_dept_demo.sh`](../recipes/terrain/build_pmtiles_dept_demo.sh) on **Paris (`D075`, ~105 km², `564,633` buildings, `15,734,975` triangles)** with `--dem` (`RGE ALTI® 1 m`, `z = 0..18` + `watermask`) and `BD ORTHO® 15 cm` (`z = 0..18`, WebP `q=78`):

| Variant (`build3dtiles` + `cesium-export --to-pmtiles --max-shard-size 90M`) | Zoom & LODs | Tiles | Build Time | Export Time | PMTiles Output | Total Demo Size *(with 33 MiB terrain + 348 MiB imagery)* |
|---|---|---:|---:|---:|---|---:|
| **`style` + `--compression meshopt`** (`EXT_meshopt_compression` + `KHR_mesh_quantization`) | `z = 12..14` (`3` LODs) | `638` | **4.92 s** | **0.20 s** | **141 MiB** (`2` shards `71M + 70M` + `88 KiB` meta, `--unpack-meta-json`) | **~522 MiB** *(fits GitHub Pages `<= 1 GiB`, **-48.5%** vs `--no-quantize`)* |
| **`style` + `--quantize`** *(default, `KHR_mesh_quantization` + `u16`)* | `z = 12..14` (`3` LODs) | `638` | **~6 s** *(build + export)* | — | **169 MiB** (`2` shards `85M + 84M` + `88 KiB` meta) | **~547 MiB** *(fits GitHub Pages `<= 1 GiB`, **-38.3%** vs `--no-quantize`)* |
| **`style` + `--no-quantize`** (`f32` + `u32` baseline, `COLOR_0` + `_FEATURE_ID_0`) | `z = 12..14` (`3` LODs) | `638` | **5.55 s** | **0.27 s** | **274 MiB** (`4` shards + `88 KiB` meta) | **~655 MiB** *(fits GitHub Pages `<= 1 GiB`)* |
| **`fine`** (finer tiles for client draping, `--no-quantize` baseline) | `z = 16..17` (`2` LODs) | `27,883` | **7.38 s** | **0.60 s** | **325 MiB** (`6` shards + `3.1 MiB` meta) | **~706 MiB** *(fits GitHub Pages `<= 1 GiB`)* |
| **`drape`** (`--drape` 15 cm roof JPEG, `max=1024 px`, `q=78`, `--no-quantize` baseline) | `z = 12..14` (`3` LODs) | `638` | **37.19 s** | **0.34 s** | **343 MiB** (`4` shards + `88 KiB` meta) | **~724 MiB** *(fits GitHub Pages `<= 1 GiB`)* |

- **Default recipe shape (`style`, `BUILDINGS_STYLE_ZOOM=18`, `meshopt`):** the rows above use `BUILDINGS_STYLE_ZOOM=14` for historical comparison. The recipe now defaults to `z18` in meshopt (**84,020** tiles, **346.8 MiB** PMTiles in the single-shard budget measurement; whole demo **~725 MiB**, see the table below). Small z18 tiles are what keep Cesium's runtime ortho draping below the GPU texture-unit limit, and the geometry-only archive is the only mode publishable within GitHub Pages quotas. Set `BUILDINGS_STYLE_ZOOM=17` for a **237.7 MiB** archive (`29,332` tiles).

- **`KHR_mesh_quantization` + `u16` index packing (default in `v0.4.0`):** Cuts Paris `D075` 3D Tiles PMTiles from **274 MiB (`4` shards)** down to **169 MiB (`2` shards, `-38.3%`)** at zero extra build time (`~6 s` total for 564,633 buildings), bringing the entire Paris demo (`terrain 1m z=18` + `ortho 15cm z=18` + `3D buildings`) to **547 MiB** (~480 MiB below GitHub Pages' 1 GiB limit).
- **`EXT_meshopt_compression` (`--compression meshopt` / `--meshopt`):** Applies meshopt vertex codec v0 (`ATTRIBUTES`) and triangle index codec v1 (`TRIANGLES`) on top of quantized attributes, reducing Paris `D075` 3D Tiles PMTiles further to **141 MiB** (`71M + 70M`, `-48.5%` vs `--no-quantize` and `-16.6%` vs `--quantize`) in **4.92 s** build + **0.20 s** export (`--unpack-meta-json`).
- All generated `.pmtiles` archives passed `pmtiles verify`.
- Baking `15 cm` roof textures directly into `.glb` (`--drape`, `--no-quantize` baseline) adds **+69 MiB** (`+25%`) over untextured `COLOR_0` buildings and **+31.6 s** for full `D075` (including JP2 mosaic indexing and JPEG encoding).

### Per-Resource Zoom Budget for a 1 GiB GitHub Pages Site

Reproducible via [`recipes/comparisons/compare_zoom_budget.sh`](../recipes/comparisons/compare_zoom_budget.sh) (reuses the full pyramids built by the demo recipe; ~31 s total). Each row is one real `cesium-export --to-pmtiles --shards 1` archive: terrain and imagery are the same `z=18` pyramid re-exported with `--max-zoom`, buildings are rebuilt per `--leaf-zoom` (`meshopt`) because a partial export would break `tileset.json`.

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

| Combination | Terrain | Imagery | Buildings | Total | Headroom under 1 GiB |
|---|---:|---:|---:|---:|---:|
| **Recipe default** (all resources at maximum) | `z=18` | `z=18` | `z=18` | **725.0 MiB** | 299.0 MiB |
| **Shared site** (viewer + docs + other demos) | `z=18` | `z=17` | `z=18` | **483.9 MiB** | 540.1 MiB |
| **Leaner shared site** | `z=18` | `z=17` | `z=17` | **374.8 MiB** | 649.2 MiB |

- **Imagery decides the quota.** `z=18` imagery is **345.5 MiB** (56% of a 1 GiB Pages site) and `z=18` alone is 70% of all imagery bytes; dropping to `z=17` saves **241.1 MiB** (≈39 cm/px instead of 15 cm). Terrain is negligible (**32.7 MiB** at `z=18`), and buildings grow only **69%** from `leaf_zoom=14` to `17` while tile count grows **46×**, because building payload is geometry-bound. `18/18/18` (**725.0 MiB**) fits the quota, so the demo recipe now defaults to all three caps at `z=18`; lower them only when the site shares its 1 GiB with other assets.
- **Recommended shapes:** defaults (`18/18/18` → 725.0 MiB) if the site publishes only the three 3D resources; `IMAGERY_MAX_ZOOM=17 TERRAIN_MAX_ZOOM=18 BUILDINGS_STYLE_ZOOM=18` (→ 483.9 MiB) when the viewer, guides, demo images, or other datasets share the quota, plus `BUILDINGS_STYLE_ZOOM=17` (→ 374.8 MiB) when that is still too tight.
- Measurement artifacts live under `work/zoom_budget/<ZONE>/` (not committed).
