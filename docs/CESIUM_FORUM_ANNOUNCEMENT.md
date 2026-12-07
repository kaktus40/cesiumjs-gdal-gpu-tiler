# Annonce Forum Cesium Community — Stack Open-Source Complète

> **Statut :** Brouillon prêt à publier, avec emplacement réservé pour le futur plugin navigateur **PMTiles HTTP Range**.

---

## 1. Où publier l'annonce ? (URLs officielles)

Sur le forum **Cesium Community**, les annonces de projets et démonstrations (*Show and Tell*) se publient dans la catégorie **General** avec le tag **`showcase`** :

- **Catégorie principale pour poster l'annonce :**  
  `https://community.cesium.com/c/general/6` *(sélectionner le tag **`showcase`** lors de la création du sujet)*
- **Fil des projets communautaires (`showcase`) :**  
  `https://community.cesium.com/tag/showcase`
- **Catégorie technique CesiumJS (si besoin d'un sujet dédié au plugin PMTiles / providers) :**  
  `https://community.cesium.com/c/cesiumjs/5`

### Visuels à joindre au post lors de la publication
- Depuis ce dépôt :
  - `docs/images/viewer_alpine_terrain.png` (terrain `quantized-mesh-1.0` généré par `cesium-tiler`)
  - `docs/images/viewer_3d_buildings_paris.png` (bâtiments OGC 3D Tiles 1.1 dans `cesium-viewer`)
- Depuis `CesiumJs-open-sensor` :
  - `docs/screenshots/pylones-heatmap.png` (heatmap de couverture $N$ sur terrain + 3D Tiles)
  - `docs/screenshots/pylones-shadow-zones.png` (zones d'ombre vectorisées)

---

## 2. Texte de l'annonce (prêt à copier-coller en anglais)

**Titre suggéré :**
> `[Showcase] Full Open-Source GPGPU Stack for Self-Hosted CesiumJS: Terrain/3D Tiles/PointCloud Tiler + Sharded PMTiles Range Streaming + 3D Sensor & Viewshed Analytics`

---

Hi everyone,

I’d like to share an open-source, **zero Cesium ion SDK** ecosystem I’ve been building for self-hosted **CesiumJS** deployments—covering the entire pipeline from raw geospatial data preparation on the server/desktop to serverless **PMTiles HTTP Range** streaming and **GPGPU 3D sensor / viewshed analysis** in the browser.

---

### 1. Data Preparation & Serving — [`cesiumjs-gdal-gpu-tiler`](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler) (`v0.3.0`, Rust + WebGPU `wgpu`)

A GPGPU-first tiling engine and companion toolset (available on [crates.io](https://crates.io/crates/cesium-tiler) and via [GitHub Releases](https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler/releases) for Linux, macOS, and Windows):

- **Quantized-Mesh 1.0 Terrain (`cesium-tiler build`):**
  - Vulkan / Metal / DX12 compute shaders (`wgpu`) with bounded-RAM Morton Z-order FIFO streaming and exact tile-border continuity.
  - Built-in **WGS84 geoid conversion**, **vector hydrography watermasks**, and **3D polygon grading / terrain flattening** (`--flatten-polygon` with cosine edge blending).
- **OGC 3D Tiles 1.1 (`.glb` + `EXT_structural_metadata`):**
  - Extruded 3D buildings, vegetation, pylons, and power lines from GeoParquet / FlatGeoBuf / Shapefile / `.osm.pbf`.
  - **Pure-Rust LiDAR Point Clouds (`build-pointcloud`):** streams `.las`, `.laz`, and `.copc.laz` directly (via `laz`, zero external `las2las`/`pdal` binaries) using 64 out-of-core disk spill shards into additive (`refine: "ADD"`) `.glb` `POINTS` tiles compatible with `Cesium3DTileStyle`.
- **Imagery, OSM & Offline Tools:**
  - `build-imagery` & `build-vector` (Mapbox GL style → WebP/PNG raster overlay pyramids), shared pure-Rust `cesium-osm` reader, `build-mapsforge` (`.map`), offline geocoder (`build-geocoder`), and `cesium-ign-downloader`.
- **Zero-Dependency Viewer & Exporter:**
  - `cesium-viewer` (built-in CesiumJS server with `--tiles3d-style` support, no GDAL required).
  - `cesium-export` (unpacks SQLite/MBTiles into static files, MariaDB dumps, or **sharded PMTiles v3** + `<stem>.shards.json` for large national datasets).

*(Attach `viewer_alpine_terrain.png` & `viewer_3d_buildings_paris.png` here)*

---

### 2. Serverless Browser Streaming — `[À COMPLÉTER : Nom & Lien du plugin PMTiles CesiumJS]`

> **[TODO avant publication : insérer ici la version, le lien GitHub/npm et 3-4 puces sur le plugin PMTiles HTTP Range :]**
> - Direct browser access to single and **sharded PMTiles v3** (`<stem>.shards.json`) over **HTTP `Range` (`206 Partial Content`)**—no PHP/Node/Python tile server needed.
> - Works with `CesiumTerrainProvider` (`quantized-mesh-1.0`), `ImageryProvider` (`WebP`/`PNG`/`JPEG`), and `Cesium3DTileset` (`.glb`) via `[Service Worker / direct Cesium Providers]`.
> - 64-bit `BigInt` Hilbert indexing, `in-flight` Range request coalescing, and bounded LRU directory caching.

---

### 3. GPGPU 3D Sensor Volumes & Viewshed Analytics — [`cesiumjs-open-sensor`](https://github.com/kaktus40/CesiumJs-open-sensor) (`v2.3.0`, Apache-2.0, npm)

An open-source, GPGPU-first replacement for Cesium ion SDK sensor volumes & occlusion analytics (`npm install cesiumjs-open-sensor cesium`):

- **5,000× faster than CPU meshing:** Renders **500 dynamic sensors in `< 0.1 ms` / frame** on hardware GPU (`0.8 ms` on SwiftShader WebGL2) using a single `InstancedSensorVolume` `DrawCommand` and a fixed `16.0 MiB` `RGBA8` 2D Mega-Atlas.
- **Exact Unified GPU Occlusion:** WGS84 ellipsoid (`DF64` for orbital ranges >1,200 km), terrain Max-Pyramid Hi-Z, concave glTF models, and **real OGC 3D Tiles (`b3dm`/`glb` → GPU LBVH triangle-exact)**.
- **16 Sensor & RF Antenna Factories (`DetailedSensor`):** `conic`, `rectangular`, `elliptical`, `fanBeam`/`sar`, `torus`, `lidar`, `dome`, `scanningPair`, plus RF antennas (`antenna`, `omni`, `beamforming`, `parabolic`, `bidirectional`, `yagi`, `cardioid`, and `fromRadiationPattern`).
- **Spatial & Volumetric Queries (`0` render/query divergence):**
  - `queryVisibilityBatch()` (**50,000 pairs in `7.8 ms`** via async `PBO + fenceSync`, zero `gl.finish()`).
  - `computeVolume()` (theoretical / visible / occluded $\text{m}^3$).
  - `analyzeShadowZones()` (raster + vectorized shadow-zone polygons with interior holes).
  - Deferred ground rendering: footprint, exact contour, $N$-coverage heatmap, and viewshed.

*(Attach `pylones-heatmap.png` & `pylones-shadow-zones.png` here)*

---

### Links
- **Tiler & Exporter:** https://github.com/kaktus40/cesiumjs-gdal-gpu-tiler ([Docs & API](https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/))
- **PMTiles Range Plugin:** `[À COMPLÉTER : https://github.com/kaktus40/...]`
- **3D Sensors & Viewshed:** https://github.com/kaktus40/CesiumJs-open-sensor

Feedback, benchmarks, and contributions are very welcome!
