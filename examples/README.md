# Examples & National Production Pipeline

This directory contains reproducible end-to-end recipes for generating all layers in `./output/` from IGN datasets downloaded into `./input/`.

## Files
- [`build_all_france.sh`](./build_all_france.sh): Complete pipeline from `./input/` downloads (`cesium-ign-downloader`) to every `./output/*.sqlite` / `.mbtiles` archive, with per-step disk space estimates (`~700 GiB` recommended free NVMe space during build; `./input/` can be deleted afterwards, leaving `~395 GiB` in `./output/`).
- [`cadastre_admin_style.json`](./cadastre_admin_style.json): Mapbox GL Style v8 configuration for multi-scale administrative & cadastral pyramiding (`z=0..15`, rendered by `build-vector --tile-format webp --quality 55` — note that `--quality 55` applies **only** to `build-vector` rasterized vector overlays; orthoimagery `build-imagery` keeps `--quality 82`):
  1. `z=0..6`: **Regions** (`region` in `ADMIN-EXPRESS` GPKG, label = `nom_officiel`)
  2. `z=5..9`: **Departments** (`departement`, label = `nom_officiel`)
  3. `z=8..11`: **EPCI / Communautés de communes** (`epci`, label = `nom_officiel`)
  4. `z=10..13`: **Communes** (`commune`, label = `nom_officiel`)
  5. `z=12..14`: **Cadastral Sections** (`FEUILLE.SHP`, label = `SECTION`)
  6. `z=14..15`: **Cadastral Parcels** (`PARCELLE.SHP`, label = `NUMERO`, i.e. the alphanumeric parcel number after the section)
  All levels use a semi-transparent yellow fill, thick darker yellow outline, and centered polygon labels.
- [`osm_style.json`](./osm_style.json) & [`build_osm_example.sh`](./build_osm_example.sh): End-to-end `.osm.pbf` (Geofabrik) recipe using the shared [`cesium-osm`](../crates/cesium-osm/) library across all 3 executables (`build-vector` WebP overlay, `build3dtiles` building extrusion, and `build-geocoder` POI/address/polygon DB — no `osmium` or PostGIS required).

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
