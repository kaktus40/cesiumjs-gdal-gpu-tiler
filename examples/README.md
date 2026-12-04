# Examples & National Production Pipeline

This directory contains reproducible end-to-end recipes for generating all layers in `./output/` from IGN datasets downloaded into `./input/`.

## Files
- [`build_all_france.sh`](./build_all_france.sh): Complete pipeline from `./input/` downloads (`cesium-ign-downloader`) to every `./output/*.sqlite` / `.mbtiles` archive, with per-step disk space estimates (`~700 GiB` recommended free NVMe space during build; `./input/` can be deleted afterwards, leaving `~395 GiB` in `./output/`).
- [`cadastre_admin_style.json`](./cadastre_admin_style.json): Mapbox GL Style v8 configuration for multi-scale administrative & cadastral pyramiding (`z=0..18`):
  1. `z=0..6`: **Regions** (`REGION.shp`)
  2. `z=5..9`: **Departments** (`DEPARTEMENT.shp`)
  3. `z=8..11`: **EPCI / Communautés de communes** (`EPCI.shp`)
  4. `z=10..13`: **Communes** (`COMMUNE.shp`)
  5. `z=12..14`: **Cadastral Sections** (`SECTION.SHP`, label = `SECTION`)
  6. `z=14..18`: **Cadastral Parcels** (`PARCELLE.SHP`, label = `NUMERO`, i.e. the alphanumeric parcel number after the section)
  All levels use a semi-transparent yellow fill, thick darker yellow outline, and centered polygon labels.

## Required IGN Layers for Administrative/Cadastre Styling + Combined Geocoder

1. **Administrative hierarchy (`ADMIN-EXPRESS`, SHP/GPKG):**
   - `REGION.shp`
   - `DEPARTEMENT.shp`
   - `EPCI.shp` (Communautés de communes / agglomérations / métropoles)
   - `COMMUNE.shp`
2. **Cadastral hierarchy (`PARCELLAIRE-EXPRESS`, SHP):**
   - `SECTION.SHP` (cadastral sections)
   - `PARCELLE.SHP` (cadastral parcels: `IDU`, `SECTION`, `NUMERO`, `NOM_COM`, `CODE_DEP`, `CODE_COM`)
3. **Combined Geocoder & Reverse-Geocoder (`script/geocoder` -> `addresses.sqlite`):**
   - **Addresses:** `BDTOPO` `adresse_ban.parquet` (or `ADRESSE-PREMIUM` / `adresses-france.csv.gz`)
   - **Cadastral parcels:** `PARCELLAIRE-EXPRESS` `PARCELLE.SHP` (provides `IDU` + polygon `wkb` so Cesium highlights the parcel)
   - **Address ↔ Parcel link (`BAN-PLUS`, optional):** `Lien_Adresse-Parcelle_Dxxx.shp` (`ID_ADR` ↔ `IDU`, passed via `--ban-plus ./input/donnees_BAN-PLUS`) so postal address lookups also highlight their cadastral parcel polygon; `Lien_Adresse-Bati` & `Lien_Bati-Parcelle` can likewise be used to enrich BDTOPO 3D buildings (`ID_BAT`) with exact addresses and `IDU`.
   - **Lieux-dits & Toponymy:** `BDTOPO` `toponymie_lieux_nommes.fgb` (lieux-dits habités/non habités, hameaux, cols, sommets) and `toponymie_bati.fgb` (or `lieu_dit_non_habite.fgb` / `zone_d_habitation.fgb`).
