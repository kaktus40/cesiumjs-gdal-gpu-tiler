# Recipes Showroom & Production Pipelines

This directory is organized as a **thematic showroom** of reproducible end-to-end recipes. Every script writes its outputs under `./output/` (or `./demo/` for GitHub Pages) and clearly documents what inputs are used and what outputs are expected.

---

## Prerequisites

All core binaries (`cesium-tiler`, `cesium-export`, `cesium-viewer`) work standalone once built. Individual recipes use optional standard CLI tools depending on the category:

| Recipe Category | Optional External Tools Needed |
|---|---|
| Zero-download demos & comparisons | `python3` (plus `gdal_translate` for `compare_drape_max_size.sh`) |
| IGN LiDAR HD + ORTHO RGB (`build_ign_lidar_hd_demo.sh`) | `curl`, `python3`, `pdal` (for ORTHO RGB colorization; bypass with `COLORIZE_ORTHO=0`) |
| Geotagged drone photos (`build_drone_geotagged_demo.sh`) | `curl`, `python3`, `exiftool` (`--exif-only`); `docker` (`opendronemap/odm`) + optional `opensplat` |
| National IGN/OSM pipelines & PMTiles export | `curl` (optional `aria2c`, `7z`, `pmtiles` CLI for inspection) |
| `demos/ign_full_pipeline/` (full IGN showroom) | `curl`, `python3`; optional `pdal`, `ogr2ogr`, WebGL browser (`CesiumJS >= 1.135`) |
| `validate_pmtiles_e2e.sh` (PMTiles e2e smoke test) | `node` + `npm` (`cesium-pmtiles@0.6.2`), `python3` |

---

## 1. End-to-End Showrooms & Air-Gapped Kits

Complete multi-layer demos combining terrain, imagery, 3D buildings, meshes, point clouds, and splats:

| Recipe | What It Does & Expected Output | Data Source |
|---|---|---|
| [`demos/full_capabilities_demo.sh`](demos/full_capabilities_demo.sh) | Exercises every tiler capability (terrain, imagery, 3D Tiles, splats, OBJ+glTF meshes with georeferencing/QEM/atlas/SQLite) in one run. | Zero-download synthetic |
| [`demos/full_ign_viewer_demo.sh`](demos/full_ign_viewer_demo.sh) | Full multi-layer pipeline on IGN or synthetic data, then launches `cesium-viewer` for interactive inspection. | IGN or synthetic fallback |
| [`demos/ign_viewer_demo.sh`](demos/ign_viewer_demo.sh) | Builds terrain (+ optional imagery) from IGN or synthetic data and launches `cesium-viewer`. | IGN or synthetic fallback |
| [`demos/ign_full_pipeline/`](demos/ign_full_pipeline/) | Full IGN pipeline exported to PMTiles (`terrain`, `imagery`, `buildings`) + lazy SQLite streaming (`mesh`, `pointcloud`, `splats`) served by `serve.py`. | IGN Geoplateforme (`PC_SAMPLE=16`, `SPLAT_SAMPLE=32`) |
| [`demos/air_gapped_kit.sh`](demos/air_gapped_kit.sh) | Offline Zero-ion kit (`--bbox`, optional `--fetch`): builds PMTiles v3 (`--unpack-meta-json`), textured mesh (`--atlas`), and FTS5/R*Tree geocoder (`--check` / `--serve`). | Synthetic or `--fetch` IGN |
| [`build_pages_demo.sh`](build_pages_demo.sh) | Regenerates the static GitHub Pages showcase in `demo/` (~79 MiB): terrain `z0..8`, ortho `z10..17`, meshopt buildings, LiDAR RGB, and Eiffel Tower SPZ2 splats. | Cached/IGN Paris window |

---

## 2. Terrain, Grading, Temporal & Voxels

Quantized-Mesh `1.0`, unified 3D Tiles `1.1` terrain, grading, multi-date epochs, and volumetric voxels:

| Recipe | What It Does & Expected Output | Data Source |
|---|---|---|
| [`terrain/build_flatten_example.sh`](terrain/build_flatten_example.sh) | Generates a synthetic alpine DEM + multi-zone 3D GeoJSON (sloped runway + flat helipad with per-feature `blend_m`) and compares `--flatten-polygon` (multi-zone file) vs `--flatten-zone` (single inline CLI zone). | Zero-download synthetic |
| [`tiles3d/build_temporal_demo.sh`](tiles3d/build_temporal_demo.sh) | Builds `2024-01-01` and `2026-01-01` 3D Tiles terrain epochs and links them via `build-temporal` into one temporal root `tileset.json` (`extras.epoch`). | Zero-download synthetic |
| [`tiles3d/build_voxels_demo.sh`](tiles3d/build_voxels_demo.sh) | Generates an 8-band 3D atmospheric plume GeoTIFF and exports an `OCTREE` `3DTILES_content_voxels` directory (`tileset.json`, `.subtree`, `.glb`). | Zero-download synthetic |
| [`terrain/build_pmtiles_dept_demo.sh`](terrain/build_pmtiles_dept_demo.sh) | Department-scale (`ZONE=D075`, `z=0..18`) sharded PMTiles v3 demo (`terrain`, `imagery`, `buildings` with `BUILDINGS_MODE=style\|fine\|drape\|demo\|all` and auto KTX2). | IGN Geoplateforme |
| [`terrain/build_all_france.sh`](terrain/build_all_france.sh) | Autonomous IGN downloader + tiler (`ZONE=D075` default; `ZONE=all` for full France + DROM-COM, ~700 GiB NVMe). | IGN Geoplateforme |
| [`terrain/run_bdalti_25m_pipeline.sh`](terrain/run_bdalti_25m_pipeline.sh) | Bounded-disk streaming pipeline ([`pipeline_bdalti_25m.toml`](pipeline_bdalti_25m.toml)) for BD ALTI 25m (`z=0..13`), merging departments and exporting sharded PMTiles v3. | IGN Geoplateforme |
| [`terrain/run_rgealti_1m_pipeline.sh`](terrain/run_rgealti_1m_pipeline.sh) | Bounded-disk streaming pipeline ([`pipeline_rgealti_1m.toml`](pipeline_rgealti_1m.toml)) for RGE ALTI 1m (`z=0..17`), deleting raw GeoTIFFs per department (`keep_raw = false`). | IGN Geoplateforme |
| [`terrain/build_france_vegetation_mnh_pmtiles.sh`](terrain/build_france_vegetation_mnh_pmtiles.sh) | Rasterizes IGN BD TOPO `zone_de_vegetation.fgb` into a pure Canopy Height Model (**MNH**: `0.0 m` ground-relative + `h_veg` canopy) at `z=0..17` (`quantized-mesh` or `terrain-rgb`) and exports sharded PMTiles v3 (`< 45 GiB`/shard). | IGN Geoplateforme |
| [`terrain/build_drone_geotagged_demo.sh`](terrain/build_drone_geotagged_demo.sh) | Downloads 18 geotagged drone JPEGs (Brighton Beach), extracts EXIF (`--exif-only`), reconstructs DSM/ortho/LAZ via OpenDroneMap Docker, and tiles all 3 layers (+ optional `opensplat`). | Public drone sample |

---

## 3. 3D Buildings, BIM, CityGML, GeoPackage, OSM & Composition

Semantic 3D Tiles `1.1` (`EXT_mesh_features` + `EXT_structural_metadata`), GPU instancing, OSM vectors, and tileset composition/conversion:

| Recipe | What It Does & Expected Output | Data Source |
|---|---|---|
| [`tiles3d/build_citygml_demo.sh`](tiles3d/build_citygml_demo.sh) | Converts CityGML 2.0 LoD2 `<Building>` surfaces (`WallSurface`, `RoofSurface`) into semantic `.glb` 3D Tiles with `EXT_structural_metadata`. | Zero-download synthetic |
| [`tiles3d/build_ifc_demo.sh`](tiles3d/build_ifc_demo.sh) | Parses a pure-Rust ISO-10303-21 STEP `.ifc` pavilion (slabs, walls, roof) into georeferenced semantic 3D Tiles 1.1 (`EXT_mesh_features` + `EXT_structural_metadata`). | Zero-download synthetic |
| [`tiles3d/build_instances_demo.sh`](tiles3d/build_instances_demo.sh) | Places 500 instanced 3D trees around Champ-de-Mars (Paris) into `EXT_mesh_gpu_instancing` + `EXT_instance_features` `.glb` tiles. | Zero-download synthetic |
| [`tiles3d/build_gpkg_demo.sh`](tiles3d/build_gpkg_demo.sh) | Creates a multi-layer `EPSG:2154` GeoPackage (`.gpkg`), tiles selected layers via `build3dtiles --layer batiment,vegetation`, and audits with `audit-archives --strict-native`. | Zero-download synthetic |
| [`tiles3d/build_combine_demo.sh`](tiles3d/build_combine_demo.sh) | Composes CityGML buildings, an adjacent IFC pavilion, and instanced 3D trees into one self-contained master `tileset.json` via `combine-tilesets --copy-assets`. | Zero-download synthetic |
| [`tiles3d/build_convert_tileset_demo.sh`](tiles3d/build_convert_tileset_demo.sh) | Builds a `z=0..12` Quantized-Mesh companion terrain + `z=10..12` `--implicit-tiling` 3D Tiles 1.1 terrain, materializes explicit `tileset.json` via `convert-tileset --copy-assets`, and audits metadata. | Zero-download synthetic |
| [`tiles3d/build_france_vegetation_pmtiles.sh`](tiles3d/build_france_vegetation_pmtiles.sh) | Autonomous recipe: downloads France-wide IGN BD TOPO `zone_de_vegetation` (`FRA`) + BD ALTI 25m `--dem` (override via `DEM_SRC=...`), builds `meshopt` 3D Tiles 1.1 with 2.5D CDT terrain draping (`DRAPE_STEP=30`), and exports `< 45 GiB` sharded PMTiles v3 + `_meta/` for o2switch. | IGN Geoplateforme (`FRA`) |
| [`terrain/build_osm_example.sh`](terrain/build_osm_example.sh) | Runs all 4 OSM pipelines on Corse (`corse-latest.osm.pbf` default, `OSM_REGION=france` optional): `build-vector` ([`osm_style.json`](osm_style.json)), `build3dtiles`, `build-geocoder`, and `build-mapsforge` ([`mapsforge_tag_mapping.xml`](mapsforge_tag_mapping.xml)). | Geofabrik `.osm.pbf` |

Supporting style & mapping configs: [`cadastre_admin_style.json`](cadastre_admin_style.json) (Mapbox GL v8 multi-scale admin + cadastre overlays), [`tiles3d_style_example.json`](tiles3d_style_example.json) (height-based `Cesium3DTileStyle`).

---

## 4. Photogrammetric Meshes (`build-mesh`)

Adaptive octree subdivision, QEM multi-LOD simplification, sub-atlas packing, and geometry compression:

| Recipe | What It Does & Expected Output | Data Source |
|---|---|---|
| [`mesh/build_mesh_example.sh`](mesh/build_mesh_example.sh) | Converts a synthetic `.obj` mesh into an explicit OGC 3D Tiles 1.1 directory (`tileset.json` + `.glb` leaves). | Zero-download synthetic |
| [`mesh/build_mesh_georeferenced.sh`](mesh/build_mesh_georeferenced.sh) | Places a local `.obj` mesh on the WGS84 ellipsoid via `--origin`, emitting `region` bounding volumes. | Zero-download synthetic |
| [`mesh/build_mesh_gltf.sh`](mesh/build_mesh_gltf.sh) | Tiles a multi-primitive `.glb` (glTF 2.0) with embedded textures into 3D Tiles 1.1. | Zero-download synthetic |
| [`mesh/build_mesh_sqlite.sh`](mesh/build_mesh_sqlite.sh) | Writes a `build-mesh` octree pyramid into a single self-contained `.sqlite` archive (`--format sqlite`). | Zero-download synthetic |
| [`mesh/build_mesh_atlas.sh`](mesh/build_mesh_atlas.sh) | Repacks per-material textures into a single per-tile atlas via `--atlas` (reducing draw calls). | Zero-download synthetic |

---

## 5. Point Clouds (`build-pointcloud`) & 3D Gaussian Splats (`build-splats`)

LiDAR `.las`/`.laz`/`.e57` and 3D Gaussian Splatting `.ply`/`.splat`/`.spz` pipelines:

| Recipe | What It Does & Expected Output | Data Source |
|---|---|---|
| [`pointcloud/build_pointcloud_example.sh`](pointcloud/build_pointcloud_example.sh) | Tiles a `.las`/`.laz`/`.copc.laz` point cloud into additive 3D Tiles 1.1 (`POINTS` + classification styling). | Zero-download or sample |
| [`pointcloud/build_pointcloud_e57_example.sh`](pointcloud/build_pointcloud_e57_example.sh) | Pure-Rust ASTM E2807 `.e57` reader -> OGC 3D Tiles 1.1 (`POINTS`), zero external tools. | Tiny public sample (`~13 KiB`) |
| [`terrain/build_ign_lidar_hd_demo.sh`](terrain/build_ign_lidar_hd_demo.sh) | Downloads 1 km² IGN LiDAR HD `.copc.laz` (17.1M pts) + MNT + ORTHO HR around Eiffel Tower, colorizes RGB via PDAL, and tiles terrain + ortho + `meshopt` point cloud. | IGN Geoplateforme |
| [`splats/build_splats_example.sh`](splats/build_splats_example.sh) | Generates 12,000 SH-1 Gaussians in `.ply`, tiles with `--refine replace`, and exports sharded PMTiles v3 (`--unpack-meta-json`). | Zero-download synthetic |
| [`splats/build_spz_georef_demo.sh`](splats/build_spz_georef_demo.sh) | Generates a synthetic 500-splat SPZ v2 scene and places it on WGS84 via `--origin --up-axis y --vertical-datum wgs84`. | Zero-download synthetic |
| [`splats/build_spz_input_demo.sh`](splats/build_spz_input_demo.sh) | Generates a gzipped `NGSP` SPZ v3 scene (SH 1 + smallest-three quaternions), tiles in hybrid & `--spz-only` modes, and runs `audit-archives --strict-native`. | Zero-download synthetic |
| [`splats/build_real_splat_demo.sh`](splats/build_real_splat_demo.sh) | Downloads `nike.splat` (~8.7 MiB), builds a hilly companion terrain, and tiles with `build-splats --up-axis neg-y` (`--serve`). | Hugging Face sample |
| [`splats/build_real_ply_demo.sh`](splats/build_real_ply_demo.sh) | Downloads a Met Museum `.ply` splat (~2.2 MiB, 32,768 Gaussians) and tiles with `build-splats --up-axis y` (`--serve`). | Hugging Face sample |
| [`splats/build_spz_demo.sh`](splats/build_spz_demo.sh) | Downloads `snow-street.spz` (~9.9 MB) or uses local `SPZ_URL`, georeferences it, and launches `cesium-viewer`. | Public SPZ CDN |

---

## 6. Side-by-Side Comparisons ("With vs Without")

Every comparison prints measured disk sizes, tile counts, and payload differences:

| Recipe | What It Compares |
|---|---|
| [`comparisons/compare_terrain_3dtiles.sh`](comparisons/compare_terrain_3dtiles.sh) | `quantized-mesh-1.0` vs unified 3D Tiles 1.1 terrain (`--terrain-format 3dtiles`) on a 256×256 DEM. |
| [`comparisons/compare_implicit_tiling.sh`](comparisons/compare_implicit_tiling.sh) | Explicit `tileset.json` vs `--implicit-tiling` (`subtrees/0.0.0.subtree` + tiny `tileset.json`). |
| [`comparisons/compare_splats_spz_only.sh`](comparisons/compare_splats_spz_only.sh) | Hybrid `.glb` (SPZ v3 + raw `POINTS` fallback) vs `--spz-only` (~5–10× smaller GLBs). |
| [`comparisons/compare_3dtiles_compression.sh`](comparisons/compare_3dtiles_compression.sh) | `--compression none` vs `quantize` vs `meshopt`, roof draping (`jpeg`/`webp`/`ktx2`), and PMTiles `--unpack-meta-json`. |
| [`comparisons/compare_min_root_children.sh`](comparisons/compare_min_root_children.sh) | Impact of `--min-root-children 200` on resolved `leaf_zoom` (`14 -> 18`), root child count, and archive size. |
| [`comparisons/compare_drape_max_size.sh`](comparisons/compare_drape_max_size.sh) | `--drape-max-size 128\|256\|512\|1024\|2048` tradeoff (SQLite size, decoded roof pixels, GPU VRAM). |
| [`comparisons/compare_zoom_budget.sh`](comparisons/compare_zoom_budget.sh) | Per-layer zoom sweep (`z=15..18`) against the **1 GiB GitHub Pages quota** (measured on Paris D075). |
| [`comparisons/compare_pointcloud_compression.sh`](comparisons/compare_pointcloud_compression.sh) | `build-pointcloud` `--compression none` vs `quantize` vs `meshopt` on 25,000 LAS points. |
| [`comparisons/compare_mesh_qem.sh`](comparisons/compare_mesh_qem.sh) | `build-mesh` with vs without `--qem-ratio` simplification (leaf & `.glb` counts). |
| [`comparisons/compare_mesh_draco.sh`](comparisons/compare_mesh_draco.sh) | `build-mesh` `--compression none` vs `meshopt` vs `draco` (`--features draco`) + `audit-archives --strict-native`. |
| [`comparisons/compare_splats_modes.sh`](comparisons/compare_splats_modes.sh) | `--sh-degree 0\|1\|3`, `--refine replace\|add`, and `.ply` vs `.splat` on 10,000 splats. |
| [`comparisons/compare_splats_min_importance.sh`](comparisons/compare_splats_min_importance.sh) | Effect of `--min-importance` pruning on splats kept, tile count, and archive size. |
| [`comparisons/compare_splats_formats.sh`](comparisons/compare_splats_formats.sh) | Identical 10,000-splat scene ingested from `.ply` vs `.splat` vs `.spz`. |
| [`comparisons/compare_drape_step.sh`](comparisons/compare_drape_step.sh) | Flat centroid extrusion vs `--drape-step 30` (2.5D CDT + isotropic Fibonacci + `d²z` curvature pruning) on a steep synthetic valley. |

---

## 7. Benchmarks & Conformance Validation

| Recipe | Expected Output & Metrics |
|---|---|
| [`benchmarks/bench_pointcloud.sh`](benchmarks/bench_pointcloud.sh) | Wall-clock time, peak RSS, tile count, and total bytes for `build-pointcloud` (25,000 LAS points). |
| [`benchmarks/bench_splats.sh`](benchmarks/bench_splats.sh) | Wall-clock time, peak RSS, tile count, and total bytes for `build-splats` (10,000 Gaussians). |
| [`benchmarks/bench_mesh_atlas.sh`](benchmarks/bench_mesh_atlas.sh) | Wall time, peak RSS, and `.glb` size for `build-mesh` without vs with `--atlas --atlas-format jpeg\|webp`. |
| [`benchmarks/bench_mesh_gltf.sh`](benchmarks/bench_mesh_gltf.sh) | `--no-qem` (leaves only) vs default QEM `0.5` + `--atlas --atlas-format webp` on a textured `.glb`. |
| [`benchmarks/bench_mesh_large_atlas.sh`](benchmarks/bench_mesh_large_atlas.sh) | Sub-atlas cropping & interior LOD downsampling on a 16-material, 18,432-triangle mesh. |
| [`validation/validate_unreal_unity.sh`](validation/validate_unreal_unity.sh) | Automated `cesium-native` (Unreal / Unity) conformance check on `cesium-viewer` endpoints and `cesium-export` static trees. |
| [`validation/validate_pmtiles_e2e.sh`](validation/validate_pmtiles_e2e.sh) | End-to-end synthetic pipeline (`terrain`, `imagery`, `buildings`, `mvt`, `splats` SPZ2) exported via `--to-pmtiles` and validated with `cesium-pmtiles@0.6.2` in Node (`script/validate_pmtiles_e2e.mjs`). |

---

## 8. Required IGN Layers for Administrative/Cadastre Styling + Combined Geocoder

1. **Administrative hierarchy (`ADMIN-EXPRESS`, GPKG/SHP):** `region`, `departement`, `epci`, `commune` (multi-layer `ADE_4-0_GPKG_*.gpkg` or `.shp`).
2. **Cadastral hierarchy (`PARCELLAIRE-EXPRESS`, SHP):** `FEUILLE.SHP` (`SECTION`) and `PARCELLE.SHP` (`IDU`, `SECTION`, `NUMERO`, `NOM_COM`, `CODE_DEP`, `CODE_COM`).
3. **Combined Geocoder & Reverse-Geocoder (`script/geocoder` -> `addresses.sqlite`):**
   - **Addresses:** `BDTOPO` `adresse_ban.parquet` (or `ADRESSE-PREMIUM` / `adresses-france.csv.gz`).
   - **Cadastral parcels:** `PARCELLE.SHP` (`IDU` + polygon `wkb`).
   - **Address ↔ Parcel link (`BAN-PLUS`, optional):** `Lien_Adresse-Parcelle_Dxxx.shp` (`ID_ADR` ↔ `IDU`, `--ban-plus`).
   - **Named places & Toponymy:** `BDTOPO` `toponymie_lieux_nommes.fgb` and `toponymie_bati.fgb`.

---

## 9. Inspecting Building `_FEATURE_ID_0` & Metadata for `cesium-sensors` Occlusion Filtering

All `build3dtiles` variants (including `--drape` textured roofs and `--fine` procedural facades) emit a consistent per-building `_FEATURE_ID_0` vertex attribute and an `EXT_structural_metadata` property table (`category`, `usage`, `nature`, `height`, `levels`, `wall_material`, `roof_material`, `year`):

1. Open the exported tileset in `viewer/index.html` (or `cesium-viewer`) and **left-click any building**.
2. The feature card displays the `Cesium3DTileFeature` properties (`height`, `usage`, `nature`, …) and in the browser console you can read `picked.featureId` (`_FEATURE_ID_0`) directly:
   ```js
   // Inspect clicked building featureId + metadata for cesium-sensors exclusion
   console.log({ featureId: picked.featureId, height: picked.getProperty("height"), usage: picked.getProperty("usage") });
   ```
3. Pass that `featureId` (or an attribute predicate on `height` / `usage` / `nature`) to `cesium-sensors` occlusion filtering so a rooftop sensor is not occluded by the building it is mounted on.
