# Scripts d'enrichissement & utilitaires optionnels

Outils Rust **optionnels** qui complètent les binaires principaux (`script/geocoder`, `script/enrich_3dtiles`, `script/enrich_3dtiles_rnb`, `script/audit_archives`, `script/prep_parcellaire` sont hors du workspace racine avec une table `[workspace]` vide ; `enrich_3dtiles_premium` est compilé avec le workspace) :

| Outil | Dossier | Rôle |
|---|---|---|
| `build-geocoder` | [`geocoder/`](geocoder/) | Construit `addresses.sqlite` (FTS5 + R*Tree) pour `cesium-viewer --geocoder` (adresses + toponymes/hydrographie) |
| `enrich-3dtiles-addresses` | [`enrich_3dtiles/`](enrich_3dtiles/) | Ajoute une propriété `address` par proximité spatiale aux bâtiments d'une archive 3D Tiles 1.1 |
| `enrich-3dtiles-rnb` | [`enrich_3dtiles_rnb/`](enrich_3dtiles_rnb/) | Enrichit les bâtiments 3D Tiles avec BD TOPO 2026 (`rnb_id`, `address`, `usage`, `logements`, `etages`, matériaux) |
| `enrich-3dtiles-premium` | [`enrich_3dtiles_premium/`](enrich_3dtiles_premium/) | Enrichit les bâtiments 3D Tiles via les liens explicites ADRESSE-PREMIUM (2022) |
| `audit-archives` | [`audit_archives/`](audit_archives/) | Audite les archives `.sqlite` / `.mbtiles` (profil, pyramide, tuiles vides, couverture propriétés GLB) |
| `prep-parcellaire` | [`prep_parcellaire/`](prep_parcellaire/) | Consolide/filtre `PARCELLAIRE-EXPRESS` (`PARCELLE.SHP`) par département pour `build-vector` / `build-geocoder` |
| `relaunch_imagery.sh` | [`relaunch_imagery.sh`](relaunch_imagery.sh) | Relance automatique résiliente de `cesium-tiler build-imagery` |

## Compilation

```bash
for d in script/geocoder script/enrich_3dtiles script/enrich_3dtiles_rnb script/audit_archives script/prep_parcellaire; do
  cargo build --release --manifest-path "$d/Cargo.toml"
done
# Et pour enrich-3dtiles-premium :
cargo build --release -p enrich-3dtiles-premium
```

## 1. Géocodeur hors-ligne : `build-geocoder`

```bash
build-geocoder -i <fichiers ou dossiers>... -o output/addresses.sqlite \
    [--bbox ouest,sud,est,nord] [--field CLE=COLONNE]... [--ignore-number VALEUR]... \
    [--batch-rows 200000] [--no-nice]
```

Exemple (BAN IGN BD TOPO, France entière ~27 M adresses, ou découpé à un département) :

```bash
build-geocoder \
  -i chargeurIGN/donnees_BDTOPO/extrait/BDTOPO_TOUSTHEMES_3-5_GEOPARQUET_WGS84G_FRA_2026-09-15/adresse_ban.parquet \
  -o output/addresses.sqlite --bbox 5.4,44.15,7.1,45.15
```

* **Formats lus** : GeoParquet (toutes géométries WKB : Point, LineString, Polygon, Multi* — centroïde automatique + stockage `wkb` pour les polygones ; EPSG:4326 / OGC:CRS84), `.osm.pbf` OpenStreetMap natif via [`cesium-osm`](../crates/cesium-osm/) (POI `name` + `amenity`/`shop`/`tourism` + adresses `addr:*` + polygones en `wkb`, sans `osmium` ni `ogr2ogr`), CSV (colonnes lon/lat, séparateur `,` `;` tab ou `|` détecté), GeoJSON `FeatureCollection`, ainsi que `.fgb`, `.shp` et `.gpkg` (reprojetés automatiquement via `ogr2ogr`). Les dossiers sont parcourus récursivement (fichiers `lien_*` ignorés). On peut ainsi indexer aussi `toponymie.parquet` (`graphie_du_toponyme`), `PARCELLE.SHP`, `cours_d_eau.parquet`, etc., et joindre les liens `BAN-PLUS` avec `--ban-plus`.
* **Colonnes** reconnues automatiquement (insensible à la casse) : `label`, `housenumber`
  (`numero`…), `suffix` (`suffixe`, `rep`…), `street` (`nom_voie`…), `locality` (`lieu_dit`…),
  `postcode` (`code_postal`…), `city` (`nom_commune`…), `lon`, `lat`. Forcer avec
  `--field street=road`.
* `--ignore-number` : numéro « sans numéro » (défaut `99999`, convention BAN ; `''` désactive).

Format produit (lu par `crates/cesium-viewer/src/geocoder.rs`) :

```
metadata(name TEXT PRIMARY KEY, value TEXT)   -- format='cesium-geocoder', version, count, bounds, sources, created
addresses(id, label, housenumber, street, postcode, city, lon, lat)
addresses_fts    -- FTS5 external content sur label, tokenize 'unicode61 remove_diacritics 2'
addresses_rtree  -- R*Tree (id, min_lon, max_lon, min_lat, max_lat)
```

### Utilisation dans le viewer

```bash
cesium-viewer <terrain> --geocoder output/addresses.sqlite
```

## 2. Adresses sur les bâtiments 3D : `enrich-3dtiles-addresses`

```bash
enrich-3dtiles-addresses -i output/d005_hautes_alpes_3dtiles.sqlite -g output/addresses.sqlite \
    [-o sortie.sqlite | --in-place] [--max-gap 12] [-k 8] [-j N]
```

* Entrée : archive `.sqlite` ou dossier statique produit par `cesium-tiler build3dtiles`.
* Sortie par défaut : `<entrée>_addresses.sqlite` (copie) ; l'entrée n'est modifiée qu'avec `--in-place`.
* Algorithme : passe 1 = décodage de chaque GLB, centroïde + rayon horizontal par feature ;
  jointure = k plus proches centroïdes (kd-tree) de chaque adresse, score
  `distance − rayon ≤ --max-gap` ; un bâtiment recevant plusieurs adresses garde la plus proche
  (suffixe `(+N)`) ; passe 2 = réécriture (parallèle, rayon) des seules tuiles concernées.
* `-j` : threads (défaut : 1/3 des cœurs logiques). Le processus baisse sa priorité (`nice`).

Visualisation :

```bash
cesium-viewer <terrain> --tiles3d output/d005_hautes_alpes_3dtiles_addresses.sqlite \
    --geocoder output/addresses.sqlite
```

## 3. Enrichissement complet BD TOPO 2026 + RNB : `enrich-3dtiles-rnb`

```bash
script/enrich_3dtiles_rnb/target/release/enrich-3dtiles-rnb \
  -i output/d005_hautes_alpes_3dtiles.sqlite \
  --batiment chargeurIGN/donnees_BDTOPO/extrait/.../batiment.parquet \
  --rnb chargeurIGN/donnees_BDTOPO/extrait/.../batiment_rnb_lien_bdtopo.parquet \
  --lien-adresse chargeurIGN/donnees_BDTOPO/extrait/.../lien_adresse_vers_bdtopo.parquet
```

* Passe 1 : collecte les identifiants `cleabs` réellement présents dans les `.glb` de l'archive.
* Passe 2 : lit en streaming les fichiers Parquet en ne conservant que ces bâtiments.
* Passe 3 : injecte `rnb_id`, `address`, `usage`, `logements`, `etages`, `materiaux_murs`, `materiaux_toit` dans `EXT_structural_metadata` (`--in-place` ou copie `*_rnb.sqlite`).

## 4. Audit d'archives : `audit-archives`

```bash
script/audit_archives/target/release/audit-archives -i output/*.sqlite output/*.mbtiles [--deep] [--sample-glb 500]
```

* Détecte automatiquement le profil (`terrain`, `3dtiles`, `imagery`, `geocoder`), affiche les métadonnées, la pyramide par zoom, les tuiles vides et le taux de présence des propriétés GLB.

## 5. Préparation `PARCELLAIRE-EXPRESS` : `prep-parcellaire`

```bash
# Consolidation instantanée par liens symboliques (0 octet supplémentaire) :
script/prep_parcellaire/target/release/prep-parcellaire \
  -i chargeurIGN/donnees_PARCELLAIRE-EXPRESS/extrait \
  -o output/parcellaire_d05 --dept 05 --mode symlinks

# Puis (pyramide PNG stylée avec build-vector ou indexation dans addresses.sqlite) :
./target/release/cesium-tiler build-vector -i output/parcellaire_d05 -o output/cadastre_d05.mbtiles --tile-format png
```

* Supporte aussi `--mode gpkg` et `--mode parquet` (fusion reprojetée en `EPSG:4326` via `ogr2ogr`).
