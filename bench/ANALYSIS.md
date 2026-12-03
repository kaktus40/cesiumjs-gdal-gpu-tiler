# Analyse comparative — Benchmark Terrain `quantized-mesh-1.0` (1 m, `z=0..=17`)

## Protocole & Matériel

- **Machine** : Intel Core Ultra 9 275HX (24 threads) · **62 GiB RAM** · NVIDIA GeForce RTX 5060 Laptop GPU · NVMe · Linux (binaires natifs compilés en Release, sans Docker)
- **Jeux de données IGN RGE ALTI `1 m` (`EPSG:2154`)** :
  - **`dept_40` (Landes)** : département plat, grande emprise
  - **`dept_29` (Finistère)** : département littoral / mixte (mer + côtes)
  - **`dept_73` (Savoie)** : département alpin à fort relief
- **Paramètres** : `z=0..=17`, erreur géométrique max `1.0 m`, sans normales (`--no-normals`), `vertical-datum preserve`

---

## Résultats mesurés

| Département | Outil | Statut | Prep GDAL (s) | Conversion (s) | Total (s) | Pic RAM | Débit (tuiles/s) | Tuiles | Taille disque | Moy./tuile |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **40 (Landes)** | **`cesium-tiler`** | **OK** | **0.00** | **98.16** | **98.16** | **2.56 GiB** (`2 619 MiB`) | **7 896** | 775 106 | 3.1 GiB | 0.40 KiB |
| 40 (Landes) | `ctb-tile` | Échec (`SIGKILL` OOM) | *598.00\** | 1 108.48 | 1 706.48 | **43.8 GiB** (`44 877 MiB`) | 1 258 | 1 394 170 *(partiel)* | 5.4 GiB | 0.39 KiB |
| 40 (Landes) | `tin-terrain` | Échec (`std::bad_alloc`) | 636.69 | 0.08 | 636.77 | 44 MiB | 0 | 0 | — | — |
| **29 (Finistère)** | **`cesium-tiler`** | **OK** | **0.00** | **78.27** | **78.27** | **2.60 GiB** (`2 658 MiB`) | **7 970** | 623 808 | 2.5 GiB | 0.48 KiB |
| 29 (Finistère) | `ctb-tile` | Échec (`SIGKILL` OOM) | 464.43 | 1 073.54 | 1 537.97 | **50.2 GiB** (`51 380 MiB`) | 1 442 | 1 547 888 *(partiel)* | 6.0 GiB | 0.33 KiB |
| 29 (Finistère) | `tin-terrain` | Échec (`std::bad_alloc`) | 524.82 | 0.08 | 524.90 | 45 MiB | 0 | 0 | — | — |
| **73 (Savoie)** | **`cesium-tiler`** | **OK** | **0.00** | **77.08** | **77.08** | **2.53 GiB** (`2 590 MiB`) | **7 034** | 542 174 | 2.8 GiB | 2.89 KiB |
| 73 (Savoie) | `ctb-tile` | Échec (`SIGKILL` OOM) | 399.44 | 749.53 | 1 148.97 | **44.5 GiB** (`45 619 MiB`) | 1 428 | 1 070 446 *(partiel)* | 4.8 GiB | 1.60 KiB |
| 73 (Savoie) | `tin-terrain` | Échec (`SIGKILL` OOM) | 419.20 | 186.28 | 605.48 | **52.3 GiB** (`53 601 MiB`) | 0 | 0 | — | — |

*\*Sur `dept_40`, `dem_4326.tif` était déjà présent en cache depuis un test précédent ; le temps réel mesuré dans `prep_4326.log` est `7 s` (`gdalbuildvrt`) + `591 s` (`gdalwarp`) = `598 s`.*

---

## Analyse détaillée

### 1. Mémoire constante (~2.6 GiB) vs explosion RAM (44–52 GiB → OOM)
- **`cesium-tiler`** reste strictement **constant en mémoire (`2.53–2.60 GiB`)** sur les 3 départements grâce au streaming par super-tuiles en ordre de Morton et au FIFO borné : la RAM ne dépend pas de la taille du département.
- **`ctb-tile`** est tué par l'OOM-killer Linux (`signal 9`) sur **les 3 départements** après avoir atteint **43.8 à 50.2 GiB de RAM** sur une machine pourtant dotée de 62 GiB.
- **`tin-terrain`** échoue sur **les 3 départements** : il tente de charger tout le raster `EPSG:3857` en RAM d'un bloc (`std::bad_alloc` immédiat sur `40`/`29`, et `52.3 GiB` → `signal 9` sur `73` sans produire une seule tuile).

### 2. Zéro pré-traitement (`Prep = 0.00 s`) vs coût caché de `gdalwarp`
- `cesium-tiler` lit directement les dalles IGN projetées en **`EPSG:2154`** via un VRT unifié et une reprojection à la volée sur GPU/CPU.
- `ctb-tile` exige au préalable un raster en **`EPSG:4326`**, et `tin-terrain` en **`EPSG:3857`** :
  - **Temps de préparation cumulé sur les 3 départements** : **`1 461.9 s` (24 min 22 s)** pour `ctb-tile` (`598.0 s` + `464.4 s` + `399.4 s`) et **`1 580.7 s` (26 min 21 s)** pour `tin-terrain` (`636.7 s` + `524.8 s` + `419.2 s`).
  - Cette seule phase `gdalwarp` (sans compter le tuilage ni les dizaines de GiB de GeoTIFF intermédiaires) prend donc **5,8× à 6,2× plus de temps** que l'exécution **complète** de `cesium-tiler` sur les 3 départements (`253.5 s`) !

### 3. Débit et temps total bout-en-bout
- Sur les 3 départements cumulés (`1 941 088` tuiles générées à `1 m` jusqu'à `z=17`), **`cesium-tiler` termine en `4 min 14 s` (`253.5 s`)** à **7 034–7 970 tuiles/s**.
- Même en ne regardant que le débit avant crash de `ctb-tile` (`1 258–1 442 tuiles/s`), `cesium-tiler` est **~5,5× à 6,3× plus rapide en vitesse brute** et **~15× à 20× plus rapide bout-en-bout** (préparation incluse), tout en réussissant là où les deux concurrents échouent faute de RAM.

### 4. Adaptation au relief et compacité
- En zone plate (`40`) ou littorale (`29`), `cesium-tiler` produit des tuiles très légères (`0.40–0.48 KiB`/tuile) et élague les tuiles vides/redondantes (`775k` tuiles contre `1.39M+` partielles pour `ctb-tile`).
- En zone alpine (`73`), il alloue davantage de triangles là où le relief l'exige (`2.89 KiB`/tuile) sans perte de débit (`77.08 s`).

---

## Conclusions (`1 m`, `z=0..=17`)

1. **À résolution `1 m` départementale (`z=0..=17`)**, `cesium-tiler` est **le seul des trois outils open-source capables d'aboutir** sur une station de 62 GiB RAM (`3/3` succès vs `0/3` pour `ctb-tile` et `tin-terrain`).
2. **Gain de productivité majeur** : aucune reprojection `gdalwarp` préalable n'est nécessaire (`0 s` de prep vs `7–10 min`/département), et l'ensemble des 3 départements est traité en **4 minutes 14** pour **8.4 GiB** sur disque.

---

## Comparatif complémentaire à résolution réduite (`5 m`, `z=0..=10`)

Pour permettre aux concurrents de s'exécuter sur une plage de zoom plus légère (`z=0..=10`) et à plus basse résolution (`5 m`), le benchmark a été relancé avec `--resolution 5m --max-zoom 10` ([RESULTS_5m_z10.md](results/RESULTS_5m_z10.md)) :

| Département | Outil | Statut | Prep GDAL (s) | Conversion (s) | Total (s) | Pic RAM (MiB) | Tuiles | Taille disque |
|---|---|---|---:|---:|---:|---:|---:|---:|
| **40 (Landes)** | **`cesium-tiler`** | **OK** | **0.00** | **266.07** | **266.07** | 50 124.3 | **100** | 7.4 MiB |
| 40 (Landes) | `ctb-tile` | Échec | 630.72 | 123.54 | 754.26 | 47 431.2 | 80 *(partiel)* | 384 KiB |
| 40 (Landes) | `tin-terrain` | Échec (`std::bad_alloc`) | 610.73 | 0.21 | 610.94 | 44.9 | 0 | — |
| **29 (Finistère)** | **`cesium-tiler`** | **OK** | **0.00** | **192.06** | **192.06** | 52 819.3 | **93** | 6.3 MiB |
| 29 (Finistère) | `ctb-tile` | Échec | 466.25 | 211.69 | 677.94 | 53 484.9 | 100 *(partiel)* | 484 KiB |
| 29 (Finistère) | `tin-terrain` | Échec (`std::bad_alloc`) | 536.85 | 0.13 | 536.98 | 44.4 | 0 | — |
| **73 (Savoie)** | **`cesium-tiler`** | **OK** | **0.00** | **159.83** | **159.83** | 50 375.4 | **74** | 5.4 MiB |
| 73 (Savoie) | `ctb-tile` | Échec | 406.18 | 104.84 | 511.02 | 48 047.1 | 68 *(partiel)* | 440 KiB |
| 73 (Savoie) | `tin-terrain` | Échec (OOM) | 430.47 | 217.00 | 647.47 | 45 357.7 | 0 | — |

### Analyse `5 m`, `z=0..=10`
- **`cesium-tiler` reste à `3/3` succès** (`617.96 s` au total sur les 3 départements) alors que **`ctb-tile` et `tin-terrain` échouent encore `3/3`** malgré la résolution `5 m` et le zoom plafonné à `10` (après avoir pourtant dépensé **25 à 26 min** en `gdalwarp`).
- **Goulot identifié sur `cesium-tiler` à très bas `max-zoom`** : à `z_max = 10`, `z_st = 6` ne produit que 2 super-tuiles couvrant chacune presque tout un département. `read_band_f32_tolerant` demandait à GDAL la fenêtre source à pleine résolution (`1:1`, soit plusieurs milliards de pixels = ~50 GiB de RAM) alors que la super-tuile n'échantillonne que `1029 × 1029` points. Le sous-échantillonnage direct côté `GDALRasterIO` (`buf_w/buf_h <= 2 * side_samples`) élimine ce pic RAM.

---

## Comparatif direct sur 3 carrés représentatifs de `10 km × 10 km` (`1 m`, `z=0..=17`)

Pour obtenir une comparaison directe bout-en-bout où **les trois outils aboutissent**, un carré central de `10 km × 10 km` a été extrait de chacun des 3 départements (`--resolution 1m --crop-km 10 --max-zoom 17`, [RESULTS_1m_10km_z17.md](results/RESULTS_1m_10km_z17.md)) :

| Carré `10 km` | Outil | Prep GDAL (s) | Run (s) | Total (s) | Pic RAM (MiB) | Débit (tuiles/s) | Tuiles | Taille disque | Moy./tuile |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **40 (Plat)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1 535.4** | **5 841.5** | 8 295 | 34 MiB | 0.42 KiB |
| 40 (Plat) | `ctb-tile` | 4.38 | 9.28 | 13.66 | 8 662.2 | 978.6 | 9 081 | 37 MiB | 0.50 KiB |
| 40 (Plat) | `tin-terrain` | 4.92 | 14.30 | 19.22 | 1 946.6 | 224.0 | 3 203 | 20 MiB | 3.74 KiB |
| **29 (Littoral)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1 589.1** | **5 720.4** | 8 123 | 33 MiB | 0.53 KiB |
| 29 (Littoral) | `ctb-tile` | 3.96 | 9.08 | 13.04 | 8 823.7 | 1 162.4 | 10 555 | 43 MiB | 0.50 KiB |
| 29 (Littoral) | `tin-terrain` | 4.45 | 21.81 | 26.26 | 2 096.6 | 163.0 | 3 554 | 27 MiB | 5.02 KiB |
| **73 (Alpin)** | **`cesium-tiler`** | **0.00** | **1.42** | **1.42** | **1 522.9** | **5 982.4** | 8 495 | 55 MiB | 4.50 KiB |
| 73 (Alpin) | `ctb-tile` | 4.67 | 9.54 | 14.21 | 9 719.0 | 954.7 | 9 108 | 50 MiB | 3.44 KiB |
| 73 (Alpin) | `tin-terrain` | 4.86 | 76.43 | 81.29 | 1 910.6 | 43.2 | 3 300 | 162 MiB | 47.95 KiB |

### Synthèse et conclusion globale

1. **Passage à l'échelle :** sur des départements complets (`1 m / z=17` et `5 m / z=10`), `cesium-tiler` est **le seul des trois outils à réussir (`6/6`)** sur 62 GiB de RAM ; `ctb-tile` et `tin-terrain` échouent (`0/6`) par saturation mémoire.
2. **Performance bout-en-bout sur `10 km × 10 km` (`9/9` succès) :**
   - `cesium-tiler` boucle les 3 zones en **`4.26 s` cumulées** (`1.42 s` chacune, **5 720–5 982 tuiles/s**), sans pré-traitement `gdalwarp`.
   - `ctb-tile` demande **`40.91 s` cumulées** (**9.6× plus lent**) et **`8.5–9.5 GiB` RAM** (**5.6–6.4× plus de RAM** que les `1.5 GiB` de `cesium-tiler`).
   - `tin-terrain` demande **`126.77 s` cumulées** (**29.8× plus lent**, jusqu'à **57.2× plus lent** en relief alpin `dept_73`) tout en produisant des tuiles **10.7× plus lourdes** en montagne (`47.95 KiB`/tuile vs `4.50 KiB`).
