# Recipes & National Production Pipelines

This directory contains reproducible end-to-end recipes for generating all layers in `./output/` or `./deploy/` from IGN / OSM datasets.

## Prerequisites

All core binaries (`cesium-tiler`, `cesium-export`, `cesium-viewer`) work standalone once built. Individual recipes use standard CLI utilities depending on the scenario:

| Recipe Category | Optional Tools Needed |
|---|---|
| Zero-download demos & comparisons | `python3` (plus `gdal_translate` for `compare_drape_max_size.sh`, which writes the synthetic ortho GeoTIFF) |
| National IGN/OSM pipelines & PMTiles export | `curl` (optional `aria2c`, `7z`, `pmtiles` CLI for verification) |

## Files
- [`pipeline_rgealti_1m.toml`](./pipeline_rgealti_1m.toml) & [`run_rgealti_1m_pipeline.sh`](./run_rgealti_1m_pipeline.sh): Bounded-disk streaming pipeline for **RGE ALTI® 1m (all France, `z=0..17`)** — tiles each department at `z=17`, deletes raw GeoTIFFs immediately (`keep_raw = false`), merges all departments into `z=0..17`, and exports sharded PMTiles v3 (`<= 45G` per shard) + benchmark metrics.
- [`pipeline_bdalti_25m.toml`](./pipeline_bdalti_25m.toml) & [`run_bdalti_25m_pipeline.sh`](./run_bdalti_25m_pipeline.sh): Bounded-disk streaming pipeline for **BD ALTI® 25m (all France)** — downloads and tiles one department at a time at max zoom (`z=13`), deletes raw GeoTIFFs immediately (`keep_raw = false`), merges all departments into a full `z=0..13` pyramid (`cesium-tiler merge`), and exports sharded PMTiles v3 archives (`<= 45G` per shard).
- [`build_all_france.sh`](./build_all_france.sh): Autonomous end-to-end IGN pipeline (`cesium-ign-downloader` -> `./input/` -> `./output/*.sqlite`/`.mbtiles`). Defaults to a single department (`ZONE=D075` Paris, ~1–2 GiB) so running all recipes stays fast; pass `ZONE=all` for full France + DROM-COM (`~700 GiB` NVMe recommended).
- [`cadastre_admin_style.json`](./cadastre_admin_style.json): Mapbox GL Style v8 configuration for multi-scale administrative & cadastral pyramiding (`z=0..15`, rendered by `build-vector --tile-format webp --quality 55` — note that `--quality 55` applies **only** to `build-vector` rasterized vector overlays; orthoimagery `build-imagery` keeps `--quality 82`):
  1. `z=0..6`: **Regions** (`region` in `ADMIN-EXPRESS` GPKG, label = `nom_officiel`)
  2. `z=5..9`: **Departments** (`departement`, label = `nom_officiel`)
  3. `z=8..11`: **EPCI / Communautés de communes** (`epci`, label = `nom_officiel`)
  4. `z=10..13`: **Communes** (`commune`, label = `nom_officiel`)
  5. `z=12..14`: **Cadastral Sections** (`FEUILLE.SHP`, label = `SECTION`)
  6. `z=14..15`: **Cadastral Parcels** (`PARCELLE.SHP`, label = `NUMERO`, i.e. the alphanumeric parcel number after the section)
  All levels use a semi-transparent yellow fill, thick darker yellow outline, and centered polygon labels.
- [`build_france_mapsforge.sh`](./build_france_mapsforge.sh) & [`mapsforge_tag_mapping.xml`](./mapsforge_tag_mapping.xml): End-to-end France OSM (Geofabrik `france-latest.osm.pbf`) -> **MapsForge v3 (`output/france.map`)** offline vector map recipe ready for **Locus Map** (`MapsVector/`), using Locus/Elevate-compatible `tag-mapping.xml` rules, Douglas-Peucker zoom simplification, and tile-border clipping.
- [`osm_style.json`](./osm_style.json) & [`build_osm_example.sh`](./build_osm_example.sh): Autonomous `.osm.pbf` recipe defaulting to **Corse** (`corse-latest.osm.pbf`, ~35 MiB, auto-downloaded from Geofabrik; override with `OSM_REGION=france` for full France) using the shared [`cesium-osm`](../crates/cesium-osm/) library across all 4 OSM pipelines (`build-vector` WebP overlay, `build3dtiles` standalone building extrusion without DEM, `build-geocoder` POI/address DB, and `build-mapsforge` Locus Map `.map`), with atomic step-level resume and benchmark metrics.
- [`tiles3d_style_example.json`](./tiles3d_style_example.json): Sample `Cesium3DTileStyle` JSON coloring 3D buildings by height for `cesium-viewer --tiles3d-style`.
- [`build_flatten_example.sh`](./build_flatten_example.sh): Zero-download example generating a synthetic alpine DEM + 3D sloped runway GeoJSON (`PointZ`) and running `cesium-tiler build --flatten-polygon ... --flatten-blend 25`.
- [`build_pointcloud_example.sh`](./build_pointcloud_example.sh): Autonomous LiDAR `.las` / `.laz` / `.copc.laz` → OGC 3D Tiles 1.1 (`cesium-tiler build-pointcloud`) + classification-based `Cesium3DTileStyle` preview. Auto-downloads the tiny `point-color.laz` sample (~13 KiB, 1,065 points) by default; override `LIDAR_URL` / `SOURCE_SRS=EPSG:2154` / `VERTICAL_DATUM=wgs84` for IGN LiDAR HD.
- [`build_pmtiles_dept_demo.sh`](./build_pmtiles_dept_demo.sh): Autonomous department-scale PMTiles v3 demo (`ZONE=D075` Paris by default, `z=0..18`) generating sharded `terrain_1m_z18`, `imagery_15cm_z18`, and `buildings_3dtiles` (`--compression meshopt`) archives (`>= 2` shards each capped at `<= 90M`, with `--unpack-meta-json` for static hosts like GitHub Pages) for `cesium-pmtiles`. `BUILDINGS_MODE` selects `style` (default), `fine`, `drape`, `demo`, or `all`. **`style` is the only mode that fits GitHub publishing constraints**: it bakes no roof textures and defaults to `BUILDINGS_STYLE_ZOOM=18` with `TERRAIN_MAX_ZOOM=18` and `IMAGERY_MAX_ZOOM=18`, producing 84,020 small tiles (346.8 MiB PMTiles in the budget measurement; whole demo ~725 MiB, i.e. ~299 MiB of headroom under the 1 GiB GitHub Pages quota), which keeps Cesium's runtime ortho draping under the GPU texture-unit limit. The `fine`/`drape` variants pass `--min-root-children 200` so `leaf_zoom` is raised automatically for stable baked draping. `REUSE_BUILTINS=1` reuses already-built terrain/imagery SQLite pyramids instead of rebuilding them. The draped variant defaults to `DRAPE_MAX_SIZE=512` (measured on D075 at z17: 512 px → 0.80 GB, 1024 px → 1.27 GB, 2048 px → 1.89 GB with identical 472 root children and 27,883 tiles).
  - **KTX2 auto-detection**: The script auto-selects `--drape-format ktx2` if `toktx` or `basisu` is on `PATH` (4-8× smaller GPU VRAM), otherwise falls back to `jpeg`. Run `./recipes/build_pmtiles_dept_demo.sh` to test.
- [`compare_3dtiles_compression.sh`](./compare_3dtiles_compression.sh): Zero-download synthetic 400-building comparison comparing `--compression none` vs `quantize` vs `meshopt`, roof draping (`jpeg` vs `webp` vs `ktx2`), and `cesium-export --to-pmtiles` with vs without `--unpack-meta-json`.
- [`compare_min_root_children.sh`](./compare_min_root_children.sh): Zero-download synthetic 400-building comparison showing how `--min-root-children 200` evaluates the input extent and raises the leaf zoom (e.g. `14 -> 18`) so the root tileset reaches enough children for stable orthophoto draping; prints resolved leaf zoom, root children, tile count, and archive size with vs without the constraint.
- [`compare_drape_max_size.sh`](./compare_drape_max_size.sh): Zero-download synthetic 120-building comparison measuring the `--drape-max-size 128|256|512|1024|2048` tradeoff (build time, SQLite size, decoded roof-texture bytes, average texture pixels and GPU VRAM), showing where the native ortho resolution stops rewarding larger textures.
- [`compare_zoom_budget.sh`](./compare_zoom_budget.sh): Per-resource zoom-budget sweep against the **1 GiB GitHub Pages quota**, reusing the pyramids from `build_pmtiles_dept_demo.sh` (~31 s). Re-exports terrain and imagery at `--max-zoom 15..18`, rebuilds buildings at `--leaf-zoom 14..18` (`meshopt`), and prints a Markdown table plus the maximum-detail (`18/18/18` → 725.0 MiB) and imagery-one-level-down (`18/17/18` → 483.9 MiB) combinations with headroom. Measured on Paris `D075`: imagery is the dominant cost (**345.5 MiB at z18** vs 104.4 MiB at z17), terrain peaks at 32.7 MiB, buildings at 346.8 MiB (`leaf_zoom=18`).
- [`compare_pointcloud_compression.sh`](./compare_pointcloud_compression.sh): Zero-download synthetic 25,000-point LAS comparison measuring `build-pointcloud` across `--compression none`, `quantize`, and `meshopt`.
- [`build_splats_example.sh`](./build_splats_example.sh): Zero-download 3D Gaussian Splatting recipe generating a 12,000-splat binary `.ply` scene (SH degree 1), tiling with `cesium-tiler build-splats --refine replace`, and exporting sharded PMTiles v3 with `--unpack-meta-json`.
- [`compare_splats_modes.sh`](./compare_splats_modes.sh): Zero-download side-by-side comparison generating paired 10,000-splat `.ply` (SH degree 3) and `.splat` datasets and benchmarking `--sh-degree 0|1|3`, `--refine replace|add`, and `.ply` vs `.splat`.

## Required IGN Layers for Administrative/Cadastre Styling + Combined Geocoder

1. **Administrative hierarchy (`ADMIN-EXPRESS`, GPKG/SHP):**
   - `region`, `departement`, `epci`, `commune` (multi-layer `ADE_4-0_GPKG_*.gpkg`, or individual `.shp` files)
2. **Cadastral hierarchy (`PARCELLAIRE-EXPRESS`, SHP):**
   - `FEUILLE.SHP` (cadastral sections/sheets, field `SECTION`)
   - `PARCELLE.SHP` (cadastral parcels: `IDU`, `SECTION`, `NUMERO`, `NOM_COM`, `CODE_DEP`, `CODE_COM`)
3. **Combined Geocoder & Reverse-Geocoder (`script/geocoder` -> `addresses.sqlite`):**
   - **Addresses:** `BDTOPO` `adresse_ban.parquet` (or `ADRESSE-PREMIUM` / `adresses-france.csv.gz`)
   - **Cadastral parcels:** `PARCELLAIRE-EXPRESS` `PARCELLE.SHP` (provides `IDU` + polygon `wkb` so Cesium highlights the parcel)
   - **Address ↔ Parcel link (`BAN-PLUS`, optional):** `Lien_Adresse-Parcelle_Dxxx.shp` (`ID_ADR` ↔ `IDU`, passed via `--ban-plus ./input/donnees_BAN-PLUS`) so postal address lookups also highlight their cadastral parcel polygon; `Lien_Adresse-Bati` & `Lien_Bati-Parcelle` can likewise be used to enrich BDTOPO 3D buildings (`ID_BAT`) with exact addresses and `IDU`.
   - **Lieux-dits & Toponymy:** `BDTOPO` `toponymie_lieux_nommes.fgb` (lieux-dits habités/non habités, hameaux, cols, sommets) and `toponymie_bati.fgb` (or `lieu_dit_non_habite.fgb` / `zone_d_habitation.fgb`).
