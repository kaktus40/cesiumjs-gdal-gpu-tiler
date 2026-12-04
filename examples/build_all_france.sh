#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# End-to-End National France Production Pipeline (IGN -> ./input -> ./output)
# =============================================================================
# Total disk space budget (France + DROM-COM):
#   - ./geoids/          : ~404 KiB  (IGN vertical geoid grids)
#   - ./input/           : ~140-250 GiB (downloaded & extracted IGN archives;
#                                        can be deleted once ./output is built)
#   - ./output/          : ~395 GiB  (all final autonomous SQLite/MBTiles DBs)
#   - Recommended free NVMe space before starting: >= 700 GiB
# =============================================================================

TILER="./target/release/cesium-tiler"
DL="./target/release/cesium-ign-downloader"
VIEWER="./target/release/cesium-viewer"
GEOCODER="./script/geocoder/target/release/build-geocoder"

mkdir -p ./input ./output ./geoids

# -----------------------------------------------------------------------------
# 0. Initialize hardware config (./cesium-tiler.toml) & download IGN geoid grids
#    Disk: ~404 KiB in ./geoids/
# -----------------------------------------------------------------------------
${TILER} init --profile balanced --yes
${DL} --geoids --geoid-dir ./geoids

# -----------------------------------------------------------------------------
# 1. Download IGN datasets into ./input/
# -----------------------------------------------------------------------------
# 1a. RGE ALTI 1m DEM (France + DROM-COM)
#     Disk: ~80-120 GiB in ./input/rgealti_1m/
${DL} --resource RGEALTI --resolution 1m --format-mnt TIF --zone all \
  --output-dir ./input/rgealti_1m --yes

# 1b. BD ORTHO 50cm (RVB JP2)
#     Disk: ~120-160 GiB in ./input/bdortho_50cm/
${DL} --resource BDORTHO --resolution 50cm --channel RVB --zone all \
  --output-dir ./input/bdortho_50cm --yes

# 1c. BD TOPO (All themes: buildings, vegetation, pylons, power lines,
#     reservoirs, sports fields, linear/point/surface structures, BAN addresses,
#     toponymy / lieux-dits, hydrography watermask)
#     Disk: ~45 GiB extracted in ./input/bdtopo/
${DL} --resource BDTOPO --theme TOUSTHEMES --format FlatGeoBuf --zone FRA --layers all \
  --output-dir ./input/bdtopo --yes

# 1d. ADMIN-EXPRESS (Regions, Departements, EPCI, Communes)
#     Disk: ~1-2 GiB in ./input/admin_express/
${DL} --resource ADMIN-EXPRESS --format GPKG --zone FRA --layers all \
  --output-dir ./input/admin_express --yes

# 1e. PARCELLAIRE-EXPRESS (FEUILLE sections & PARCELLE cadastral parcels)
#     Disk: ~35 GiB extracted in ./input/parcellaire_express/
${DL} --resource PARCELLAIRE-EXPRESS --format SHP --zone all --layers FEUILLE,PARCELLE \
  --output-dir ./input/parcellaire_express --yes

# 1f. BAN-PLUS (Lien_Adresse-Parcelle ID_ADR <-> IDU for parcel polygons on postal addresses)
#     Disk: ~5 GiB extracted in ./input/donnees_BAN-PLUS/
${DL} --resource BAN-PLUS --format SHP --zone all --layers Lien_Adresse-Parcelle \
  --output-dir ./input/donnees_BAN-PLUS --yes

# -----------------------------------------------------------------------------
# 2. Build Quantized-Mesh Terrain Pyramid (1m, z=0..17, WGS84 + hydro watermask)
#    Output: ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite (~55 GiB)
# -----------------------------------------------------------------------------
${TILER} build \
  -i ./input/rgealti_1m \
  -o ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite \
  --format sqlite \
  --max-zoom 17 \
  --max-error 1.0 \
  --vertical-datum wgs84 \
  --geoid-grid ./geoids \
  --watermask ./input/bdtopo/surface_hydrographique.fgb \
  --watermask ./input/bdtopo/limite_terre_mer.fgb

# -----------------------------------------------------------------------------
# 3. Build Orthoimagery MBTiles Pyramid (50cm -> WebP)
#    Output: ./output/france_ortho_50cm.mbtiles (~187 GiB)
# -----------------------------------------------------------------------------
${TILER} build-imagery \
  -i ./input/bdortho_50cm \
  -o ./output/france_ortho_50cm.mbtiles \
  --format sqlite \
  --tile-format webp \
  --quality 82

# -----------------------------------------------------------------------------
# 4. Build OGC 3D Tiles 1.1 Layers
# -----------------------------------------------------------------------------
BDTOPO="./input/bdtopo"

# 4a. Buildings (~22 GiB, optionally enriched with RNB/BAN via script/enrich_3dtiles_*)
${TILER} build3dtiles \
  -i "${BDTOPO}/batiment.parquet" \
  -o ./output/france_batiments_3dtiles_rnb.sqlite \
  --format sqlite

# 4b. Vegetation (2D polygons draped onto the quantized-mesh terrain .sqlite: ~51 GiB)
${TILER} build3dtiles \
  -i "${BDTOPO}/zone_de_vegetation.fgb" \
  -o ./output/france_zone_de_vegetation_3dtiles.sqlite \
  --format sqlite \
  --dem ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite

# 4c. Extra BD TOPO 3D Layers:
#   - construction_lineaire.fgb   -> ~1.3 GiB
#   - pylone.fgb                  -> ~516 MiB
#   - reservoir.fgb               -> ~265 MiB
#   - terrain_de_sport.fgb        -> ~155 MiB
#   - construction_ponctuelle.fgb -> ~149 MiB
#   - ligne_electrique.fgb        -> ~80 MiB
#   - construction_surfacique.fgb -> ~35 MiB
for layer in \
  construction_lineaire \
  construction_ponctuelle \
  construction_surfacique \
  ligne_electrique \
  pylone \
  reservoir \
  terrain_de_sport
do
  ${TILER} build3dtiles \
    -i "${BDTOPO}/${layer}.fgb" \
    -o "./output/france_${layer}_3dtiles.sqlite" \
    --format sqlite \
    --dem ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite
done

# -----------------------------------------------------------------------------
# 5. Build Mapbox-Style Raster Image Pyramid (Admin Boundaries + Cadastre)
#    Output: ./output/france_cadastre_admin.mbtiles (~22 GiB, transparent RGBA WebP)
#    Rendered as an imagery pyramid (60 FPS WebGL draping) using --style.
# -----------------------------------------------------------------------------
${TILER} build-vector \
  --style ./examples/cadastre_admin_style.json \
  -o ./output/france_cadastre_admin.mbtiles \
  --format sqlite \
  --tile-format webp \
  --quality 55 \
  --min-zoom 0 --max-zoom 15

# -----------------------------------------------------------------------------
# 6. Build Combined Geocoder & Reverse-Geocoder DB
#    (BAN Addresses + Toponymy / Lieux-dits + Cadastral Parcels + BAN-PLUS links)
#    Output: ./output/addresses.sqlite (~50 GiB with parcel polygon WKB)
#    Note: --ban-plus joins Lien_Adresse-Parcelle*.shp (ID_ADR <-> IDU) so
#    searching or reverse-geocoding a postal address also highlights its parcel.
# -----------------------------------------------------------------------------
cargo build --release --manifest-path ./script/geocoder/Cargo.toml
GEO_ARGS=(
  -i "${BDTOPO}/adresse_ban.parquet"
  -i "${BDTOPO}/toponymie.parquet"
)
while IFS= read -r shp; do
  GEO_ARGS+=(-i "${shp}")
done < <(find ./input/parcellaire_express -type f -iname 'PARCELLE.SHP' | sort)

${GEOCODER} \
  "${GEO_ARGS[@]}" \
  --ban-plus ./input/donnees_BAN-PLUS \
  -o ./output/addresses.sqlite

# -----------------------------------------------------------------------------
# 7. Preview everything in CesiumJS 3D Viewer
# -----------------------------------------------------------------------------
${VIEWER} ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite \
  --imagery ortho=./output/france_ortho_50cm.mbtiles \
  --imagery cadastre=./output/france_cadastre_admin.mbtiles \
  --geocoder ./output/addresses.sqlite \
  --tiles3d batiments=./output/france_batiments_3dtiles_rnb.sqlite \
  --tiles3d zone_de_vegetation=./output/france_zone_de_vegetation_3dtiles.sqlite \
  --tiles3d construction_lineaire=./output/france_construction_lineaire_3dtiles.sqlite \
  --tiles3d construction_ponctuelle=./output/france_construction_ponctuelle_3dtiles.sqlite \
  --tiles3d construction_surfacique=./output/france_construction_surfacique_3dtiles.sqlite \
  --tiles3d ligne_electrique=./output/france_ligne_electrique_3dtiles.sqlite \
  --tiles3d pylone=./output/france_pylone_3dtiles.sqlite \
  --tiles3d reservoir=./output/france_reservoir_3dtiles.sqlite \
  --tiles3d terrain_de_sport=./output/france_terrain_de_sport_3dtiles.sqlite \
  --host 127.0.0.1 --port 8080
