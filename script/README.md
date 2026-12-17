# Optional Enrichment Scripts & Utilities

Optional Rust tools that complement the main binaries (`script/geocoder`, `script/enrich_3dtiles`, `script/enrich_3dtiles_rnb`, `script/audit_archives`, `script/prep_parcellaire` live outside the root workspace with an empty `[workspace]` table; `enrich_3dtiles_premium` is built with the workspace):

| Tool | Folder | Role |
|---|---|---|
| `build-geocoder` | [`geocoder/`](geocoder/) | Builds `addresses.sqlite` (FTS5 + R*Tree) for `cesium-viewer --geocoder` (addresses + toponyms/hydrography) |
| `enrich-3dtiles-addresses` | [`enrich_3dtiles/`](enrich_3dtiles/) | Adds an `address` property by spatial proximity to the buildings of a 3D Tiles 1.1 archive |
| `enrich-3dtiles-rnb` | [`enrich_3dtiles_rnb/`](enrich_3dtiles_rnb/) | Enriches 3D-tile buildings with BD TOPO 2026 (`rnb_id`, `address`, `usage`, `logements`, `etages`, `matériaux`) |
| `enrich-3dtiles-premium` | [`enrich_3dtiles_premium/`](enrich_3dtiles_premium/) | Enriches 3D-tile buildings via the explicit ADRESSE-PREMIUM links (2022) |
| `audit-archives` | [`audit_archives/`](audit_archives/) | Audits `.sqlite` / `.mbtiles` archives (profile, pyramid, empty tiles, GLB attribute coverage) |
| `prep-parcellaire` | [`prep_parcellaire/`](prep_parcellaire/) | Consolidates/filters `PARCELLAIRE-EXPRESS` (`PARCELLE.SHP`) by department for `build-vector` / `build-geocoder` |
| `relaunch_imagery.sh` | [`relaunch_imagery.sh`](relaunch_imagery.sh) | Resilient automatic restart of `cesium-tiler build-imagery` |

## Building

```bash
for d in script/geocoder script/enrich_3dtiles script/enrich_3dtiles_rnb script/audit_archives script/prep_parcellaire; do
  cargo build --release --manifest-path "$d/Cargo.toml"
done
# And for enrich-3dtiles-premium:
cargo build --release -p enrich-3dtiles-premium
```

## 1. Offline Geocoder: `build-geocoder`

```bash
build-geocoder -i <files or folders>... -o output/addresses.sqlite \
    [--bbox west,south,east,north] [--field KEY=COLUMN]... [--ignore-number VALUE]... \
    [--batch-rows 200000] [--no-nice]
```

Example (BAN IGN BD TOPO, whole France ~27 M addresses, or cut to one department):

```bash
build-geocoder \
  -i chargeurIGN/donnees_BDTOPO/extrait/BDTOPO_TOUSTHEMES_3-5_GEOPARQUET_WGS84G_FRA_2026-09-15/adresse_ban.parquet \
  -o output/addresses.sqlite --bbox 5.4,44.15,7.1,45.15
```

* **Supported formats**: GeoParquet (all WKB geometries: Point, LineString, Polygon, Multi* — automatic centroid + `wkb` storage for polygons; EPSG:4326 / OGC:CRS84), native `.osm.pbf` OpenStreetMap via [`cesium-osm`](../crates/cesium-osm/) (POI `name` + `amenity`/`shop`/`tourism` + `addr:*` addresses + `wkb` polygons, without `osmium` or `ogr2ogr`), CSV (`,` `;` tab or `|` separator detected), GeoJSON `FeatureCollection`, and `.fgb`, `.shp`, `.gpkg` (automatically reprojected via `ogr2ogr`). Folders are walked recursively (`lien_*` files ignored). You can also index `toponymie.parquet` (`graphie_du_toponyme`), `PARCELLE.SHP`, `cours_d_eau.parquet`, etc., and join the BAN-PLUS links with `--ban-plus`.
* **Automatically recognized columns** (case-insensitive): `label`, `housenumber` (`numero`…), `suffix` (`suffixe`, `rep`…), `street` (`nom_voie`…), `locality` (`lieu_dit`…), `postcode` (`code_postal`…), `city` (`nom_commune`…), `lon`, `lat`. Force with `--field street=road`.
* `--ignore-number`: "no number" sentinel (default `99999`, BAN convention; `''` disables).

Produced format (read by `crates/cesium-viewer/src/geocoder.rs`):

```
metadata(name TEXT PRIMARY KEY, value TEXT)   -- format='cesium-geocoder', version, count, bounds, sources, created
addresses(id, label, housenumber, street, postcode, city, lon, lat)
addresses_fts    -- FTS5 external content on label, tokenize 'unicode61 remove_diacritics 2'
addresses_rtree  -- R*Tree (id, min_lon, max_lon, min_lat, max_lat)
```

### Use in the viewer

```bash
cesium-viewer <terrain> --geocoder output/addresses.sqlite
```

## 2. Addresses on 3D Buildings: `enrich-3dtiles-addresses`

```bash
enrich-3dtiles-addresses -i output/d005_hautes_alpes_3dtiles.sqlite -g output/addresses.sqlite \
    [-o output.sqlite | --in-place] [--max-gap 12] [-k 8] [-j N]
```

* Input: `.sqlite` archive or static folder produced by `cesium-tiler build3dtiles`.
* Default output: `<input>_addresses.sqlite` (copy); the input is only modified with `--in-place`.
* Algorithm: pass 1 = decode each GLB, centroid + horizontal radius per feature; join = k nearest centroids (kd-tree) of each address, score `distance − radius ≤ --max-gap`; a building receiving several addresses keeps the closest one (`(+N)` suffix); pass 2 = rewrite (parallel, per-tile) only the affected tiles.
* `-j`: threads (default: 1/3 of logical cores). The process lowers its own priority (`nice`).

Visualization:

```bash
cesium-viewer <terrain> --tiles3d output/d005_hautes_alpes_3dtiles_addresses.sqlite \
    --geocoder output/addresses.sqlite
```

## 3. Full BD TOPO 2026 + RNB Enrichment: `enrich-3dtiles-rnb`

```bash
script/enrich_3dtiles_rnb/target/release/enrich-3dtiles-rnb \
  -i output/d005_hautes_alpes_3dtiles.sqlite \
  --batiment chargeurIGN/donnees_BDTOPO/extrait/.../batiment.parquet \
  --rnb chargeurIGN/donnees_BDTOPO/extrait/.../batiment_rnb_lien_bdtopo.parquet \
  --lien-adresse chargeurIGN/donnees_BDTOPO/extrait/.../lien_adresse_vers_bdtopo.parquet
```

* Pass 1: collects the `cleabs` identifiers actually present in the archive `.glb` tiles.
* Pass 2: streams the Parquet files keeping only those buildings.
* Pass 3: injects `rnb_id`, `address`, `usage`, `logements`, `etages`, `materiaux_murs`, `materiaux_toit` into `EXT_structural_metadata` (`--in-place` or `*_rnb.sqlite` copy).

## 4. Archive Audit & Strict `cesium-native` Validator: `audit-archives`

```bash
script/audit_archives/target/release/audit-archives \
  -i output/*.sqlite output/unpacked_3dtiles [--deep] [--sample-glb 500] [--strict-native] [--fail-on-warn] [--json]
```

* Automatically detects the profile (`terrain`, `3dtiles`, `imagery`, `geocoder`), and prints metadata, the per-zoom pyramid, empty tiles, and GLB attribute presence rates.
* With `--strict-native`, runs `cesium-native` (Unreal Engine / Unity) conformance checks on `.sqlite` archives and unpacked directories (`tileset.json` / `layer.json`): `boundingVolume` containment, `EXT_mesh_features` / `EXT_structural_metadata` schema & bufferView bounds, and `quantized-mesh-1.0` `.terrain` binary integrity. Use `--json` for CI output and `--fail-on-warn` to treat warnings as fatal.

## 5. PARCELLAIRE-EXPRESS Preparation: `prep-parcellaire`

```bash
# Instant consolidation via symlinks (0 extra bytes):
script/prep_parcellaire/target/release/prep-parcellaire \
  -i chargeurIGN/donnees_PARCELLAIRE-EXPRESS/extrait \
  -o output/parcellaire_d05 --dept 05 --mode symlinks

# Then (styled PNG pyramid with build-vector, or indexing into addresses.sqlite):
./target/release/cesium-tiler build-vector -i output/parcellaire_d05 -o output/cadastre_d05.mbtiles --tile-format png
```

* Also supports `--mode gpkg` and `--mode parquet` (merge reprojected to EPSG:4326 via `ogr2ogr`).
