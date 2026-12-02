#!/usr/bin/env bash
# Relance automatiquement `cesium-tiler build-imagery` avec --resume jusqu'à
# une fin PROPRE (code 0 + ligne "Imagery pyramid complete" + metadata MBTiles).
#
# Repli progressif si OpenJPEG continue de planter : 8 -> 4 -> 2 -> 1 lecteur.
# Arrêt manuel : touch ./output/france_ortho_50cm.mbtiles.stop
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BIN="${BIN:-./target/release/cesium-tiler}"
INPUT="${INPUT:-./chargeurIGN/donnees_BDORTHO/jp2}"
OUTPUT="${OUTPUT:-./output/france_ortho_50cm.mbtiles}"
LOG="${LOG:-./output/france_ortho_50cm.build.log}"
CRASH_LOG="${CRASH_LOG:-./output/france_ortho_50cm.crashes.log}"
MAX_ATTEMPTS="${MAX_ATTEMPTS:-100}"   # 0 = illimité
RETRY_SLEEP="${RETRY_SLEEP:-10}"      # secondes entre deux tentatives
WORKERS="${WORKERS:-16}"
READERS="${READERS:-8}"

# Réglages JP2 : NE PAS changer OPJ_NUM_THREADS (0 désactive le pool OpenJPEG).
export OPJ_NUM_THREADS=0
export GDAL_CACHEMAX="${GDAL_CACHEMAX:-2048}"
export GDAL_NUM_THREADS=1
export VRT_NUM_THREADS=1
export JP2OPENJPEG_USE_THREADED_IO=NO

mkdir -p "$(dirname "$LOG")" "$(dirname "$OUTPUT")"

# Un seul superviseur à la fois.
exec 9>"${OUTPUT}.lock"
if ! flock -n 9; then
    echo "Un autre build tourne déjà (lock ${OUTPUT}.lock)" >&2
    exit 1
fi

say() {
    printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" | tee -a "$LOG" >&2
}

last_progress() {
    local n
    n="$(grep -o 'Imagery: [0-9]\+/' "$1" 2>/dev/null | tail -n 1 | tr -dc '0-9')"
    printf '%s' "${n:-0}"
}

# Juste après la fermeture du writer SQLite, une requête peut tomber sur un
# verrou transitoire (WAL/-shm) et renvoyer vide : on réessaie avant de
# conclure (à tort) que les metadata sont absentes et de relancer un build
# déjà terminé.
metadata_ok() {
    local meta=""
    for _ in 1 2 3 4 5; do
        meta="$(sqlite3 "$OUTPUT" \
            "PRAGMA busy_timeout=5000; SELECT COUNT(*) FROM metadata WHERE name='cesium-tiler-imagery';" \
            2>/dev/null || true)"
        if [ "$meta" = "1" ]; then
            return 0
        fi
        sleep 2
    done
    return 1
}

# Repli progressif jusqu'à un seul lecteur JP2 si les crashes continuent.
apply_fallback() {
    local target="$1" cache="$2"
    if [ "$READERS" -le "$target" ]; then
        return
    fi
    READERS="$target"
    GDAL_CACHEMAX="$cache"
    export GDAL_CACHEMAX
    stall=0   # on laisse une chance à la nouvelle configuration
    say "$crashes crashes : repli sur gdal_readers=$READERS, GDAL_CACHEMAX=$GDAL_CACHEMAX."
}

attempt=0
crashes=0
last_p=0
stall=0

while :; do
    if [ -e "${OUTPUT}.stop" ]; then
        say "Fichier '${OUTPUT}.stop' présent : arrêt demandé."
        exit 5
    fi
    if [ "$MAX_ATTEMPTS" -gt 0 ] && [ "$attempt" -ge "$MAX_ATTEMPTS" ]; then
        say "Limite de $MAX_ATTEMPTS tentatives atteinte sans fin propre."
        exit 4
    fi

    attempt=$((attempt + 1))
    attempt_log="${LOG}.attempt-${attempt}"
    : > "$attempt_log"
    say "=== tentative $attempt | workers=$WORKERS gdal_readers=$READERS cache=$GDAL_CACHEMAX ==="

    "$BIN" build-imagery \
        -i "$INPUT" \
        -o "$OUTPUT" \
        --tile-format webp --quality 80 --max-zoom 17 \
        --workers "$WORKERS" --gdal-readers "$READERS" \
        --resume --no-low-priority \
        >>"$attempt_log" 2>&1
    rc=$?
    cat "$attempt_log" >> "$LOG"

    # Succès = code 0 + ligne de fin + metadata écrite (le binaire n'écrit les
    # metadata qu'à la fin non interrompue : imagery.rs:2442).
    if [ "$rc" -eq 0 ] && grep -q 'Imagery pyramid complete in' "$attempt_log"; then
        if metadata_ok; then
            check="$(sqlite3 "$OUTPUT" \
                "PRAGMA busy_timeout=5000; SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tiles';" 2>&1)"
            say "BUILD TERMINÉ PROPREMENT (schéma MBTiles lisible: $check). Arrêt du superviseur."
            say "Vérification approfondie optionnelle : sqlite3 '$OUTPUT' 'PRAGMA quick_check;'"
            exit 0
        fi
        say "Code 0 mais metadata absente après 5 vérifications : relance quand même."
    fi

    crashes=$((crashes + 1))
    say "Échec/crash rc=$rc (crash #$crashes). Dernières lignes :"
    tail -n 15 "$attempt_log" | tee -a "$LOG" >&2
    printf '%s rc=%s\n' "$(date -u +%FT%TZ)" "$rc" >> "$CRASH_LOG"
    tail -n 40 "$attempt_log" >> "$CRASH_LOG"
    printf '\n' >> "$CRASH_LOG"

    # Vérification RAPIDE avant --resume : l'ouverture SQLite récupère déjà le WAL.
    # Un quick_check complet prend >15 min sur un MBTiles de 150 Gio et bloquerait
    # chaque relance ; on vérifie seulement que le schéma est lisible.
    chk="$(sqlite3 "$OUTPUT" \
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tiles';" 2>&1 || true)"
    if [ "$chk" != "1" ]; then
        say "MBTiles illisible, arrêt sécurisé : $chk"
        exit 2
    fi

    # Repli AVANT le contrôle de stagnation, sinon on s'arrêterait à 3 crashes
    # sans jamais essayer la configuration réduite.
    case "$crashes" in
        3) apply_fallback 4 1024 ;;
        6) apply_fallback 2 512  ;;
        9) apply_fallback 1 512  ;;
    esac

    # Détection de blocage : le compteur de super-tiles doit progresser.
    p="$(last_progress "$attempt_log")"
    if [ "$p" -le "$last_p" ]; then
        stall=$((stall + 1))
    else
        stall=0
    fi
    last_p="$p"
    if [ "$stall" -ge 3 ]; then
        say "Aucun progrès depuis 3 tentatives (super-tile $p) : arrêt."
        exit 3
    fi

    say "Reprise dans ${RETRY_SLEEP}s (tentative $((attempt + 1)))."
    sleep "$RETRY_SLEEP"
done
