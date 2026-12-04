#!/usr/bin/env bash
set -euo pipefail

# =============================================================================
# Temporary Pipeline: Downloads + Cadastre/Admin WebP Pyramid + Geocoder/Reverse
# =============================================================================
# Non-interactive (--layers explicitly specified on every downloader call) and
# idempotent (skips downloads whose extracted files are already present).
# =============================================================================

DL="./target/release/cesium-ign-downloader"
TILER="./target/release/cesium-tiler"
GEOCODER="./script/geocoder/target/release/build-geocoder"

mkdir -p ./input ./output

# -----------------------------------------------------------------------------
# 0. Build release binaries if missing
# -----------------------------------------------------------------------------
if [[ ! -x "${DL}" || ! -x "${TILER}" ]]; then
  cargo build --release --workspace
fi
if [[ ! -x "${GEOCODER}" ]]; then
  cargo build --release --manifest-path ./script/geocoder/Cargo.toml
fi

# -----------------------------------------------------------------------------
# 1. Pre-download required IGN datasets into ./input/ (non-interactive)
# -----------------------------------------------------------------------------
# 1a. ADMIN-EXPRESS (GPKG: region, departement, epci, commune)
if [[ -z "$(find ./input/admin_express -type f -name 'ADE_*.gpkg' 2>/dev/null | head -n 1)" ]]; then
  ${DL} --resource ADMIN-EXPRESS --format GPKG --zone FRA --layers all \
    --output-dir ./input/admin_express --yes
fi

# 1b. PARCELLAIRE-EXPRESS (SHP: FEUILLE + PARCELLE only)
if [[ -z "$(find ./input/parcellaire_express -type f -iname 'PARCELLE.SHP' 2>/dev/null | head -n 1)" ]]; then
  ${DL} --resource PARCELLAIRE-EXPRESS --format SHP --zone all --layers FEUILLE,PARCELLE \
    --output-dir ./input/parcellaire_express --yes
fi

# 1c. BAN-PLUS (SHP: Lien_Adresse-Parcelle only)
if [[ -z "$(find ./input/donnees_BAN-PLUS -type f -iname 'Lien_Adresse-Parcelle*.shp' 2>/dev/null | head -n 1)" ]]; then
  ${DL} --resource BAN-PLUS --format SHP --zone all --layers Lien_Adresse-Parcelle \
    --output-dir ./input/donnees_BAN-PLUS --yes
fi

# 1d. BD TOPO GeoParquet (adresse_ban + toponymie only)
ADRESSE_BAN="$(find ./input/donnees_BDTOPO -type f -name 'adresse_ban.parquet' 2>/dev/null | head -n 1 || true)"
TOPONYMIE="$(find ./input/donnees_BDTOPO -type f -name 'toponymie.parquet' 2>/dev/null | head -n 1 || true)"
if [[ -z "${ADRESSE_BAN}" || -z "${TOPONYMIE}" ]]; then
  ${DL} --resource BDTOPO --theme TOUSTHEMES --format GeoParquet --zone FRA \
    --layers adresse_ban,toponymie \
    --output-dir ./input --yes
  ADRESSE_BAN="$(find ./input/donnees_BDTOPO -type f -name 'adresse_ban.parquet' | head -n 1)"
  TOPONYMIE="$(find ./input/donnees_BDTOPO -type f -name 'toponymie.parquet' | head -n 1)"
fi

# -----------------------------------------------------------------------------
# 2. Build Cadastre & Administrative Boundaries WebP Image Pyramid
#    256x256 transparent RGBA WebP tiles (smallest disk footprint, 60 FPS WebGL).
# -----------------------------------------------------------------------------
${TILER} build-vector \
  --style ./examples/cadastre_admin_style.json \
  -o ./output/france_cadastre_admin.mbtiles \
  --format sqlite \
  --tile-format webp \
  --min-zoom 0 --max-zoom 18

# -----------------------------------------------------------------------------
# 3. Build Combined Geocoder & Reverse-Geocoder DB (addresses.sqlite)
# -----------------------------------------------------------------------------
GEO_ARGS=(
  -i "${ADRESSE_BAN}"
  -i "${TOPONYMIE}"
)
while IFS= read -r shp; do
  GEO_ARGS+=(-i "${shp}")
done < <(find ./input/parcellaire_express -type f -iname 'PARCELLE.SHP' | sort)

${GEOCODER} \
  "${GEO_ARGS[@]}" \
  --ban-plus ./input/donnees_BAN-PLUS \
  -o ./output/addresses.sqlite

echo "Done! Launch viewer with:"
echo "  ./target/release/cesium-viewer ./output/france_rgealti_1m_z17_wgs84_hydro.sqlite --imagery cadastre=./output/france_cadastre_admin.mbtiles --geocoder ./output/addresses.sqlite"
