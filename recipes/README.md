# Recipes & National Production Pipelines

This directory contains reproducible end-to-end recipes for generating all layers in `./output/` or `./deploy/` from IGN / OSM datasets.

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
- [`build_pmtiles_dept_demo.sh`](./build_pmtiles_dept_demo.sh): Autonomous department-scale PMTiles v3 demo (`ZONE=D075` Paris by default, `z=0..18`) generating sharded `terrain_1m_z18`, `imagery_15cm_z18`, and `buildings_3dtiles` (`--compression meshopt`, ~141 MiB) archives (`>= 2` shards each capped at `<= 90M`, with `--unpack-meta-json` for static hosts like GitHub Pages) for `cesium-pmtiles`.
- [`compare_3dtiles_compression.sh`](./compare_3dtiles_compression.sh): Zero-download synthetic 400-building comparison comparing `--compression none` vs `quantize` vs `meshopt`, roof draping (`jpeg` vs `webp` vs `ktx2`), and `cesium-export --to-pmtiles` with vs without `--unpack-meta-json`.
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
