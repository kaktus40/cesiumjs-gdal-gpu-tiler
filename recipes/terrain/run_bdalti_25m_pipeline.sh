#!/usr/bin/env bash
set -euo pipefail

# Resolve project root so the recipe works regardless of the caller's cwd.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "${PROJECT_ROOT}"

# ==============================================================================
# Lance le pipeline complet BD ALTI 25m France :
#   téléchargement par département -> tuilage z_max -> nettoyage -> fusion -> PMTiles (<= 45 Go/shard)
# Affiche un récapitulatif de métriques en fin d'exécution.
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DEPLOY_DIR="$REPO_ROOT/deploy/bdalti_25m"
WORK_DIR="$REPO_ROOT/work/bdalti_25m"

T_START=$(date +%s)

echo "[build] Compilation des binaires release (ign-downloader, tiler, export)..."
cargo build --release -p cesium-ign-downloader -p cesium-tiler -p cesium-export --manifest-path "$REPO_ROOT/Cargo.toml"

"$REPO_ROOT/target/release/cesium-ign-downloader" \
  --pipeline "$SCRIPT_DIR/pipeline_bdalti_25m.toml" \
  -j 3 -x 6

T_END=$(date +%s)
ELAPSED=$((T_END - T_START))
HOURS=$((ELAPSED / 3600))
MINS=$(((ELAPSED % 3600) / 60))
SECS=$((ELAPSED % 60))

echo ""
echo "========================================================================"
echo " MÉTRIQUES PIPELINE BD ALTI 25m FRANCE"
echo "========================================================================"
printf " Durée totale        : %02dh %02dm %02ds (%ds)\n" "$HOURS" "$MINS" "$SECS" "$ELAPSED"
if [[ -f "$WORK_DIR/.pipeline-state.json" ]]; then
  DEPTS=$(grep -o '"BDALTIV2_[^"]*"' "$WORK_DIR/.pipeline-state.json" | wc -l || echo "?")
  echo " Livraisons traitées : $DEPTS"
fi
if [[ -d "$DEPLOY_DIR" ]]; then
  echo " Taille déployable   : $(du -sh "$DEPLOY_DIR" | cut -f1)"
  echo " Fichiers générés    :"
  ls -lh "$DEPLOY_DIR"
fi
echo " Espace disque libre : $(df -h "$REPO_ROOT" | awk 'NR==2 {print $4 " / " $2}')"
if [[ -f "$WORK_DIR/benchmark_metrics.md" ]]; then
  echo ""
  cat "$WORK_DIR/benchmark_metrics.md"
fi
echo "========================================================================"
