# Spécifications — Conversion DEM → pyramide `quantized-mesh-1.0` (GPGPU-first)

> **Historical note (2026-12-10):** This French-language v1.0 specification describes the `tin-core` / `tin-cli` prototype and is kept for traceability only. The production pipeline has since moved to `cesium-tiler-core` / `cesium-tiler`; see [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and [`docs/DEVELOPER_GUIDE.md`](docs/DEVELOPER_GUIDE.md) for the current design. The engine concept (GPU-first RTIN/LEB, 65×65 vertices, oct-encoded normals) described here is implemented by the current Rust code under those names.

> **Version :** 1.0  
> **Date :** 2026-11-26  
> **Statut :** cadrage v1.0 acté — prêt pour implémentation Phase 0 (PoC)  
> **But :** spécifier l’architecture **GPGPU-first + multithread CPU** de la bibliothèque et du CLI de génération de pyramides terrain Cesium `quantized-mesh-1.0`.

---

## 0. Comment lire ce document

1. **Sections 1 à 3** : périmètre, décisions v1.0 actées et état de l’art.
2. **Section 4** : schéma géodésique TMS Cesium (2 tuiles au zoom 0), résolution et datum vertical WGS84.
3. **Sections 5 à 7** : architecture GPGPU-first par batchs (`wgpu`/WGSL), dérivées 2e dans 8 directions, moteur **RTIN / LEB GPU** et pyramide **100 % VRAM**.
4. **Sections 8 à 10** : encodage `quantized-mesh-1.0` (normales oct-encodées, watermask, métadonnées, `layer.json`), gestion des bords/LOD et CLI.
5. **Sections 11 à 13** : structure du workspace Rust, plan de validation, feuille de route et journal des décisions (évolution v0.2 → v1.0).

Les références initiales sont `objectifs.txt`, `documentation/gdal_retile.py`, `documentation/gdal2tiles.py`, `documentation/rtin.pdf` (Evans et al.) et la spécification officielle `CesiumGS/quantized-mesh`.

---

## 1. Objectif et périmètre

### 1.1 Objectif

Créer une **bibliothèque Rust (`tin-core`) et un outil CLI (`tin-cli`)**, sur le modèle d’usage de `gdal_retile.py`, qui :

- acceptent en entrée **tous les formats raster d’élévation supportés par GDAL** (GeoTIFF, VRT, ASC, IMG, COG, etc.) ;
- reprojettent vers le schéma géodésique Cesium (`EPSG:4326`) et gèrent la **conversion verticale vers l’ellipsoïde WGS84** de façon configurable ;
- génèrent une **pyramide de tuiles `quantized-mesh-1.0`** (`.terrain` gzippés + `layer.json`) conforme CesiumJS ;
- produisent de vrais maillages **TIN adaptatifs** (pas de grille régulière) ;
- adoptent une architecture **GPGPU-first** (calculs géométriques et pyramide exécutés en **batchs en VRAM** via `wgpu` / compute shaders WGSL) combinée à un **pipeline CPU multithread** (I/O GDAL en amont, encodage binaire/gzip en aval).

### 1.2 Non-objectifs

- Pas de textures, bâtiments 3D, végétation ou objets vecteurs.
- Pas de moteur de rendu 3D intégré (un viewer CesiumJS externe ou un script HTML minimal sert uniquement à la validation).
- Pas de serveur HTTP intégré dans `tin-core` (on produit des fichiers `.terrain` + `layer.json`, et la lib expose des primitives réutilisables).

### 1.3 Contraintes fortes

- Taille logique de tuile : **65×65** sommets (64×64 cellules, profondeur RTIN 12).
- Sortie : **`quantized-mesh-1.0`** conforme Cesium (schéma **Geodetic TMS**, 2×1 tuiles au zoom 0).
- Zéro T-junction, bords **65 points garantis** à tous les niveaux.
- Construction **bottom-up** en **mémoire constante** (fenêtre glissante FIFO en VRAM + disque).
- Un seul `wgpu::Device` / `wgpu::Queue` par processus, alimenté par **batchs de tuiles** (1 workgroup GPU = 1 tuile en *shared memory*).
- Extensions supportées : **normales oct-encodées** (ext. 1, Phase 0), **watermask** (ext. 2, Phase 1), **métadonnées JSON** (ext. 4, Phase 1).

---

## 2. Décisions actées (v1.0)

| Sujet | Décision actée v1.0 | Statut | Justification |
|---|---|---|---|
| **Entrée** | Tout raster GDAL (reprojection + VRT) | Acté | Couverture universelle des DEM (`objectifs.txt`) |
| **Sortie** | `quantized-mesh-1.0` (`.terrain` gzip) + `layer.json` | Acté | Compatibilité native CesiumJS / cesium-native |
| **Schéma de tuilage** | **Cesium Geodetic TMS (`EPSG:4326`, 2 tuiles au zoom 0)** | Acté | Standard officiel Cesium (`GeographicTilingScheme`) |
| **Datum vertical** | **Ellipsoïde WGS84 configurable** via PROJ/GDAL (`--vertical-datum` / `--vertical-shift`) | Acté | Cesium attend des hauteurs ellipsoïdales ; fallback source si géoïde absent |
| **Moteur TIN cœur** | **RTIN / LEB GPU (style Martini/CBT) + pré-masque dérivées 2e (8 directions)** | Acté | 100 % *shared memory*, 0 pointeur, 0 T-junction, bords 65×65 garantis, plus compact que RQT |
| **Pré-filtrage features** | **Dérivées 2e directionnelles** (4 axes / 8 directions : rupture de pente / écart à la linéarité) | Acté | Élimine à la fois les terrains plats ET les versants plans inclinés ; préserve crêtes/talwegs/falaises |
| **Construction parents** | **100 % GPGPU en VRAM** (propagation hiérarchique par batchs / super-tuiles) | Acté | Zéro relecture/décodage disque des `.terrain`, débit maximal, bords 129→65 cohérents par construction |
| **Langage** | **Rust** (`tin-core` + `tin-cli`) | Acté | Natif, sans GC, binaire unique, écosystème `wgpu` + `gdal` + `rayon` |
| **Backend GPGPU** | **`wgpu` (Vulkan / Metal / DX12) — compute shaders WGSL** | Acté | Un seul code shader portable NVIDIA/AMD/Intel/Apple, zéro double maintenance CUDA+OpenCL |
| **Parallélisme** | **Batchs GPU (1 workgroup = 1 tuile)** + **pipeline CPU multithread** (GDAL → GPU → encodage/gzip) | Acté | Saturer réellement le GPU tout en masquant les I/O et la compression |
| **Taille de tuile** | **65×65** sommets (64 intervalles) + halo 2 px (69×69) | Acté | Compatible `heightmapWidth = 65` Cesium, 16,9 Ko en *shared memory* |
| **Extensions Phase 0** | Normales oct-encodées (ext. 1) | Acté | Indispensable pour l’éclairage Cesium dès le PoC |
| **Extensions Phase 1** | Watermask (ext. 2) + Métadonnées (ext. 4) | Acté | Complétude production |

---

## 3. Positionnement par rapport à l’état de l’art

Une étude de l’écosystème (`cesium-terrain-builder` / `ahuarte47`, `heremaps/tin-terrain`, `Gaia3D/mago-3d-terrainer`, `sogelink-research/ctod`, `pymartini`/`pydelatin`, `reearth/quantized-mesh`, Cesium ion) montre que **tous les générateurs open-source actuels sont CPU-first multithreadés**.

Les raisons historiques :
- Les algorithmes de type Delaunay glouton (`Terra`/`Delatin`) ou simplification QEM avec tas binaire sont intrinsèquement séquentiels et mal adaptés au SIMT GPU.
- Traiter 1 seule tuile 65×65 à la fois sur GPU coûte plus cher en overhead de lancement/PCIe qu’en calcul.

Notre positionnement **GPGPU-first** lève ces deux verrous grâce à :
1. Un algorithme implicitement structuré en tableau (**RTIN / LEB + dérivées 2e**) exécuté intégralement en **mémoire partagée (workgroup memory)** sans pointeurs ni allocations dynamiques.
2. Un traitement par **batchs de tuiles** et **super-tuiles en VRAM**, maintenant toute la génération (base + niveaux parents + normales + quantification) sur GPU avant un unique transfert compact vers le CPU pour l’encodage final `.terrain`.

---

## 4. Schéma géodésique Cesium, dimensions et datum vertical

### 4.1 Grille de tuile 65×65

- **65×65 = 4 225 sommets** maximum (64×64 = 4 096 cellules).
- **Profondeur binaire RTIN** : $2 \times \log_2(64) = 12$ niveaux de bisection → 2 triangles racines jusqu’à **8 192 triangles feuilles** maximum.
- **Halo de lecture** : 2 pixels de chaque côté, soit une fenêtre source **69×69** par tuile (ou partagée à l’échelle d’une super-tuile en VRAM) pour calculer sans biais les dérivées 2e et les normales aux bords.

### 4.2 Schéma TMS Géodésique Cesium (`GeographicTilingScheme`)

Dans la spécification Cesium `quantized-mesh-1.0` (`EPSG:4326`), le niveau de zoom `z = 0` comporte **2 tuiles en X et 1 tuile en Y** :
- `(z=0, x=0, y=0)` : `[-180°, -90°, 0°, +90°]` (hémisphère Ouest) ;
- `(z=0, x=1, y=0)` : `[0°, -90°, +180°, +90°]` (hémisphère Est).

Au niveau `z` :
```text
nx(z) = 2^(z + 1)         # x ∈ [0, 2^(z+1) - 1], Ouest → Est
ny(z) = 2^z               # y ∈ [0, 2^z - 1],     Sud → Nord (TMS)

tile_deg(z) = 180 / 2^z   # degrés par tuile (en lon ET en lat)
west(z, x)  = -180 + x * tile_deg(z)
east(z, x)  = west + tile_deg(z)
south(z, y) = -90  + y * tile_deg(z)
north(z, y) = south + tile_deg(z)
```

### 4.3 Calcul de `z_max` depuis la résolution source

Avec 64 intervalles par tuile (`65×65` sommets) et une résolution source `s_deg` en degrés/pixel :

```text
espacement_échantillon(z) = 180 / (2^z · 64)   [degrés]
z_max = ceil(log2(180 / (64 · s_deg)))
```

| Résolution source | `s_deg` | `z_max` (Geodetic 2×1) | Tuiles globales au `z_max` | France (~15°×10°) |
|---|---:|---:|---:|---:|
| 1″ (~30 m, SRTM 1) | 0,0002778° | **14** | ~5,37 × 10⁸ | ~320 000 |
| 3″ (~90 m, SRTM 3) | 0,0008333° | **12** | ~3,35 × 10⁷ | ~20 000 |
| 15″ (~450 m) | 0,0041667° | **10** | 2 097 152 | ~1 250 |
| 30″ (~900 m) | 0,0083333° | **9** | 524 288 | ~320 |

> **Correction actée v1.0** : par rapport à v0.2 qui utilisait `360 / (2^z · 64)` (schéma 1×1 type WebMercator), l’usage du schéma géodésique standard Cesium `180 / (2^z · 64)` décale `z_max` d’un niveau et aligne exactement les coordonnées `(z, x, y)` avec `CesiumTerrainProvider`.

### 4.4 Datum vertical (Ellipsoïde WGS84)

Cesium interprète les hauteurs des fichiers `.terrain` comme des **hauteurs ellipsoïdales au-dessus de WGS84** (`EPSG:4979`). La plupart des DEM (SRTM EGM96, Copernicus EGM2008, RGE ALTI IGN69) sont fournis en altitudes orthométriques (géoïde).

Politique configurable :
- `--vertical-datum wgs84` *(recommandé en production)* : conversion via GDAL/PROJ (`EPSG:4979`) si les grilles de géoïde PROJ sont disponibles.
- `--vertical-shift <m>` : décalage constant rapide (utile pour tests locaux ou zones homogènes).
- `--vertical-datum preserve` *(défaut tolérant au PoC si aucun CRS vertical n’est déclaré dans le fichier source)* : conserve les valeurs Z brutes avec un avertissement dans les logs.

---

## 5. Architecture GPGPU-first et pipeline multithread

```text
┌────────────────────────────────────────────────────────────────────────────┐
│                      PIPELINE ASYNCHRONE (MÉMOIRE CONSTANTE)              │
├──────────────────────────┬─────────────────────────────┬───────────────────┤
│   STAGE 1 : CPU (GDAL)   │   STAGE 2 : GPU (wgpu)      │ STAGE 3 : CPU     │
│   N threads lecteurs     │   1 Device / 1 Queue        │ M threads encode  │
│                          │   Batchs de B tuiles        │ (Rayon / pool)    │
│ • Lecture super-tuiles   │                             │                   │
│   ou fenêtres 69×69      │ 1. Dérivées 2e (8 dirs)     │ • Delta + ZigZag  │
│ • Reprojection EPSG:4326 │    + masque features/bords  │ • High-water mark │
│ • Conversion WGS84       │ 2. RTIN erreurs bottom-up   │ • Edge indices    │
│ • Gestion nodata         │    (12 niveaux, shared mem) │ • Extension 1/2/4 │
│                          │ 3. Extraction TIN + compact │ • Gzip + atomic   │
│   ═══▶ Ring-buffer ═══▶  │ 4. Normales oct + quantize  │   rename .terrain │
│        batchs H[69×69]   │ 5. Bounding sphere & H.O.P. │ • Index +         │
│                          │ 6. Réduction 2×2 en VRAM    │   layer.json      │
│                          │    (parents z-1, z-2, ...)  │                   │
│                          │        ═══▶ Readback ═══▶   │                   │
└──────────────────────────┴─────────────────────────────┴───────────────────┘
```

### 5.1 Principe du batching GPU

- Un **batch** contient $B$ tuiles (par défaut $B = 64$ à $512$, selon VRAM disponible).
- Chaque kernel traite le batch entier en un seul `dispatch_workgroups(B, 1, 1)` (ou `(B_x, B_y, 1)`), avec **1 workgroup = 1 tuile** (ex. `workgroup_size(64, 1, 1)` ou `(128, 1, 1)`).
- En *workgroup shared memory* :
  - `H_local[69 * 69]` = 19,0 Ko (`f32`) ou `H[65 * 65]` = 16,9 Ko ;
  - `err_local[65 * 65]` = 16,9 Ko (`f32`) ;
  - Total ≤ **36 Ko par workgroup** (tient aisément dans les 48–64 Ko de *shared memory* de tout GPU Vulkan/Metal/DX12 moderne ; sur GPUs limités à 32 Ko, la passe dérivées 2e et la passe RTIN sont séparées en 2 dispatches consécutifs sur buffer VRAM sans jamais dépasser 20 Ko de *shared memory*).
- **Zéro synchronisation bloquante par tuile** : double/triple buffering de staging buffers (`MAP_READ`) entre GPU et threads d’encodage CPU.

### 5.2 Backend `wgpu` (Vulkan / Metal / DX12)

- Sélection par défaut de l’adaptateur `PowerPreference::HighPerformance` (ex. GPU discret NVIDIA/AMD), surchargeable via `--gpu-adapter <nom|index>` ou `--cpu-fallback` (backend logiciel Lavapipe/CPU de référence pour tests de non-régression).
- Un seul jeu de shaders **WGSL** maintenu dans `tin-core/shaders/` et validé à la compilation/test.
- Compatibilité native Linux (Vulkan), Windows (DX12/Vulkan), macOS (Metal).

---

## 6. Pré-filtrage par dérivées 2e (8 directions) & moteur RTIN / LEB GPU

### 6.1 Pourquoi la dérivée 2e et non la dérivée 1re

Un TIN approxime la surface par des plans (triangles) :
- Sur une **pente plane uniforme** (ex. versant à 30°), la dérivée 1re (pente) est forte partout alors que tous les points intérieurs sont inutiles (2 triangles suffisent à erreur nulle).
- La **dérivée 2e directionnelle** mesure directement **l’écart à la linéarité** (rupture de pente). Elle s’annule aussi bien sur un plateau plat que sur une pente plane uniforme, éliminant instantanément les points inutiles tout en isolant crêtes, talwegs, sommets et cassures de falaise.

### 6.2 Calcul GPU des dérivées 2e dans les 8 directions (4 axes)

Pour chaque point intérieur $p = (i, j)$ de la grille 65×65 (avec halo 69×69) et les 4 axes $\mathbf{u}_k \in \{(1,0), (0,1), (1,1), (1,-1)\}$ (couvrant les 8 directions $\pm \mathbf{u}_k$) :

```text
# Écart vertical à la linéarité (en mètres)
d2_abs_k(p) = |H(p) - 0.5 * (H(p + r·u_k) + H(p - r·u_k))|

# Distance physique locale (en mètres, tenant compte de la latitude en EPSG:4326)
dx = R_earth * cos(lat) * Δlon
dy = R_earth * Δlat
L_k = r * sqrt((dx * u_k.x)² + (dy * u_k.y)²)

# Rupture de pente directionnelle (en m/m, indépendante de la résolution)
# = |pente_aval - pente_amont| = 2 * d2_abs_k / L_k
d2_slope_k(p) = 2.0 * d2_abs_k(p) / L_k

# Score normalisé
feature_score(p) = max(
    max_k(d2_abs_k(p))   / τ_d2_abs,     # seuil absolu de rupture (m), ex. 0.5–1.5 m
    max_k(d2_slope_k(p)) / τ_d2_slope    # seuil relatif de rupture de pente (m/m), ex. 0.05–0.15
)
```

- **NMS 3×3** en *shared memory* pour éviter les amas de features redondants sur les arêtes épaisses.
- **Injection dans le RTIN** : tout point retenu par `feature_score >= 1.0` après NMS reçoit un boost d’erreur (`+INF` pour les features fortes, ou facteur multiplicatif pour les features modérées) avant la propagation RTIN.
- **Bords garantis** : tous les 256 points du périmètre (`i == 0 || i == 64 || j == 0 || j == 64`) reçoivent `error = +INF`, garantissant que les **65 points de chaque bord** sont toujours présents dans le TIN final.

### 6.3 Structure RTIN / LEB (Longest-Edge Bisection, style Martini)

La grille 65×65 ($G = 64 = 2^6$) est partitionnée en 2 triangles rectangles isocèles racines orientés **CCW**, avec hypoténuse en `(a, b)` et angle droit en `c` :

```text
Root 0 (SW) : a = (64, 0),  b = (0, 64), c = (0, 0)
Root 1 (NE) : a = (0, 64),  b = (64, 0), c = (64, 64)
```

Règle unique de bisection de tout triangle `(a, b, c)` au milieu `m = (a + b) / 2` :
- **Enfant gauche** : `(c, a, m)` (CCW, hypoténuse `(c, a)`, angle droit en `m`) ;
- **Enfant droit** : `(b, c, m)` (CCW, hypoténuse `(b, c)`, angle droit en `m`).

Propriétés clés :
- **Profondeur** : niveaux `d = 0..11` (nœuds internes dont le milieu `m` tombe exactement sur un point entier de la grille 65×65), niveau `d = 12` = feuilles élémentaires ($8\,192$ triangles).
- **Bijection** : chaque point non-coin `m` de la grille 65×65 correspond à une **unique arête hypoténuse** partagée par 2 triangles (1 seul sur le bord) à un unique niveau `d(m) ∈ [0..11]`.

### 6.4 Propagation d’erreur bottom-up sur GPU (12 passes, zéro atomic)

1. **Initialisation (1 thread par point `m`)** :
   - Erreur locale RTIN : `e_loc(m) = |H(m) - 0.5 * (H(a) + H(b))|`.
   - Erreur résiduelle héritée des enfants (nulle au niveau de base `z_max`, non nulle aux niveaux parents) : `e_res(m)`.
   - `errors[m] = max(e_loc(m), e_res(m))` ; si `m` est sur un bord ou feature forte, `errors[m] = +INF`.
2. **Propagation bottom-up (`d = 11` down to `0`)** :
   - En parallèle sur tous les milieux `m` du niveau `d`, lire les milieux des enfants (2 enfants si bord, 4 si intérieur) situés au niveau `d + 1` :
     - **Mode `max` (Martini standard, défaut)** : `errors[m] = max(errors[m], child_errs...)` ;
     - **Mode `strict` (Evans et al., garantie mathématique stricte sans passe de validation)** : `errors[m] = e_loc(m) + max(child_errs...)`.
   - Chaque `m` n’est écrit que par un seul thread → **aucun conflit d’écriture, aucun atomic**, juste un `workgroupBarrier()` entre chacun des 12 niveaux.
3. **Conformité garantie (0 T-junction)** :
   - Deux triangles partageant l’hypoténuse `(a, b)` lisent **exactement le même `errors[m]`** : ils se subdivisent toujours ensemble ou jamais.
   - Par monotonicité (`errors[parent] >= errors[child]`), tout descendant ayant besoin d’être subdivisé force automatiquement tous ses ancêtres à l’être.

### 6.5 Extraction des triangles, compaction et géométrie sur GPU

- **Extraction** : pour chaque niveau ou via une pile fixe par workgroup (ou bitmask actif CBT sur 8 192 feuilles = 256 `u32`), un triangle `(a, b, c)` est émis comme feuille finale ssi `d == 12` OU `errors[m] <= E_tile`.
- **Compaction des sommets** :
  - Marquer dans un bitmask `used_vertex[4225]` les sommets référencés par au moins un triangle émis.
  - **Prefix-sum (scan exclusif)** dans le workgroup → assignation compacte `vertex_id[0..V-1]` (ordre déterministe par index grille `(j, i)`).
  - Réindexation des triangles `u16` (toujours `<= 4225 < 65536`).
- **Normales, quantification et métadonnées géométriques (GPU)** :
  - Normales par sommet en repère **ECEF (Cartesian3)** calculées par moyenne pondérée (par aire ou angle) des normales des triangles incidents, ou dérivées sur la surface lissée aux bords avec le halo 69×69 pour supprimer les coutures d’éclairage entre tuiles voisines, puis **oct-encodage sur 2 octets**.
  - Quantification `u, v, h` sur `0..32767` (`u16`).
  - Calcul de la **bounding sphere** (Ritter / centre bbox ECEF + rayon exact) et du **horizon occlusion point** (algorithme officiel Cesium).

---

## 7. Construction bottom-up de la pyramide 100 % VRAM

### 7.1 Principe : zéro relecture disque, zéro half-edge CPU

Au lieu de relire et décoder 4 fichiers `.terrain` depuis le disque pour chaque parent, la pyramide est construite **directement en VRAM** à partir des grilles `H[65×65]` et des erreurs résiduelles `E_res[65×65]` :

1. **Super-tuiles / fenêtre glissante VRAM** :
   - Les tuiles de base au `z_max` sont lues par blocs $2^k \times 2^k$ (ex. $4 \times 4$ ou $8 \times 8$ tuiles de base) ou maintenues dans un ring-buffer VRAM de **2 lignes de tuiles** par niveau.
   - Un niveau `z` ne conserve que `H[65×65]` + `E_res[65×65]` par tuile en attente de ses 3 voisines (= 33 Ko par tuile en VRAM).
2. **Kernel de réduction 2×2 → parent (100 % GPU)** :
   - 4 enfants `(0,0), (1,0), (0,1), (1,1)` de taille 65×65 forment une grille `H_129[129×129]` (les bords partagés coïncident exactement).
   - **Sous-échantillonnage pair exact** :
     ```text
     H_parent[i, j] = H_129[2*i, 2*j]    pour i, j ∈ 0..64
     ```
     Cela garantit que **les 65 points de bord du parent sont bit-à-bit identiques** avec les parents voisins (car issus exactement des mêmes échantillons pairs de la source).
   - **Calcul de l’erreur résiduelle sous-grille** : pour chaque point pair `(2i, 2j)`, on mesure l’écart maximal des points impairs éliminés autour de lui par rapport à l’interpolation linéaire de `H_parent`, combiné au `E_res` des enfants :
     ```text
     E_res_parent[i, j] = max(E_child_propagated, |H_129[impair] - H_interp_parent|)
     ```
   - `H_parent` et `E_res_parent` entrent directement dans le **même pipeline GPU RTIN/LEB** avec le seuil du niveau parent :
     ```text
     E(z) = E_base · 2^(z_max - z)
     ```
3. **Propagation récursive jusqu’à `z_min`** :
   - Dès que 4 parents au niveau `z - 1` sont prêts en VRAM, ils déclenchent automatiquement le niveau `z - 2`, etc., jusqu’à la racine (`z = 0`, 2 tuiles).

### 7.2 Bénéfices mesurés de cette architecture

- **Débit** : aucune décompression gzip, aucun décodage `.terrain`, aucune structure half-edge/tas binaire sur CPU.
- **Cohérence des coutures** : les bords de tous les niveaux (`z_max` jusqu’à `0`) proviennent de la même règle déterministe de sous-échantillonnage pair et sont verrouillés (`+INF`) dans le RTIN.
- **Mémoire constante** : même pour une pyramide mondiale, la VRAM occupée par la fenêtre glissante reste bornée à quelques dizaines de Mo.

---

## 8. Encodage `quantized-mesh-1.0` et `layer.json`

### 8.1 Structure binaire d’un fichier `.terrain`

Conforme à `CesiumGS/quantized-mesh` (little-endian, compressé `gzip`) :

1. **QuantizedMeshHeader** (88 octets) :
   - `centerX, centerY, centerZ` (`f64 × 3`, ECEF WGS84)
   - `minimumHeight, maximumHeight` (`f32 × 2`, en mètres)
   - `boundingSphereCenterX/Y/Z, boundingSphereRadius` (`f64 × 4`)
   - `horizonOcclusionPointX/Y/Z` (`f64 × 3`, en espace ellipsoïde unitaire Cesium)
2. **VertexData** :
   - `vertexCount` (`u32`)
   - `u[vertexCount]`, `v[vertexCount]`, `height[vertexCount]` (`u16` quantifiés sur `[0, 32767]`, encodés **delta + zigzag**)
3. **IndexData16** (aligné sur 2 octets) :
   - `triangleCount` (`u32`)
   - `indices[triangleCount * 3]` (`u16`, orientation **CCW**, encodage **high-water mark**)
4. **EdgeIndices16** :
   - `westVertexCount` + indices (`u == 0`, triés du nord au sud ou sud au nord selon ordre croissant/décroissant compatible skirt Cesium)
   - `southVertexCount` + indices (`v == 0`)
   - `eastVertexCount` + indices (`u == 32767`)
   - `northVertexCount` + indices (`v == 32767`)
5. **Extensions** :
   - **Extension 1 (`octvertexnormals`)** — Phase 0 : `extensionId = 1` (`u8`), `extensionLength = 2 * vertexCount` (`u32`), paires `(octX, octY)` (`u8 × 2`).
   - **Extension 2 (`watermask`)** — Phase 1 : `extensionId = 2`, 1 octet si uniforme (0 terre / 255 eau) ou 256×256 si mixte.
   - **Extension 4 (`metadata`)** — Phase 1 : `extensionId = 4`, payload JSON (`available`, stats optionnelles).

### 8.2 `layer.json` (format officiel Cesium)

```json
{
  "tilejson": "2.1.0",
  "format": "quantized-mesh-1.0",
  "version": "1.1.0",
  "scheme": "tms",
  "projection": "EPSG:4326",
  "tiles": ["{z}/{x}/{y}.terrain?v={version}"],
  "extensions": ["octvertexnormals"],
  "minzoom": 0,
  "maxzoom": 10,
  "bounds": [-5.5, 41.0, 9.8, 51.5],
  "available": [
    [{ "startX": 0, "startY": 0, "endX": 1, "endY": 0 }]
  ]
}
```

> **Note de conformité** : dans `layer.json`, chaque rectangle de `available[z]` est un objet `{ "startX", "startY", "endX", "endY" }` (et non un tableau de 4 entiers).

---

## 9. Gestion des cas limites (nodata, bords, zones plates)

- **Zones plates (`max_z == min_z`)** : quantification `h = 0` pour tous les sommets, `max_z = min_z`, normales verticales ECEF (normale ellipsoïdale locale).
- **`nodata`** : remplacé par `0.0` (ou valeur configurable `--nodata-fill`) avec masque de validité empêchant la génération de fausses features sur les frontières nodata ; une tuile 100 % nodata n’est pas émise (et exclue de `available`).
- **Tuiles partielles aux bords de l’emprise DEM** : les pixels hors emprise sont étendus par clamp ou remplis à `--nodata-fill` de façon cohérente entre tuiles voisines ; les parents n’ayant qu’une partie de leurs 4 enfants utilisent le même remplissage sur les quadrants manquants.
- **Antiméridien (`±180°`) et pôles (`±90°`)** : traités en Phase 2 via lecture circulaire en longitude et clamp en latitude.

---

## 10. Interface CLI (`tin-cli`)

```bash
tin-cli \
  --input dem.tif \
  --output ./tiles \
  --max-zoom auto \
  --min-zoom 0 \
  --max-error 0.75 \
  --error-mode max \
  --feature-d2-abs 1.0 \
  --feature-d2-slope 0.10 \
  --vertical-datum preserve \
  --normals \
  --batch-size 128 \
  --workers 8 \
  --resume
```

Options principales :
- `--input <PATH>` (un fichier DEM ou un `.vrt`)
- `--output <DIR>`
- `--min-zoom <u8>` / `--max-zoom <u8|auto>`
- `--max-error <f32>` (seuil `E_base` en mètres au `z_max`, défaut `1.0`)
- `--error-mode <max|strict>` (propagation Martini standard vs garantie additive stricte)
- `--feature-d2-abs <f32>` / `--feature-d2-slope <f32>` (seuils dérivées 2e)
- `--vertical-datum <preserve|wgs84>` / `--vertical-shift <f64>`
- `--normals` (extension 1, activé par défaut)
- `--watermask <PATH>` (Phase 1)
- `--batch-size <usize>` (nombre de tuiles par batch GPU, défaut `128`)
- `--workers <usize>` (threads CPU I/O + encodage, défaut = nb cœurs)
- `--gpu-adapter <STR>` / `--cpu-only` (diagnostic / fallback tests)
- `--resume` / `--no-gzip` (debug)

---

## 11. Structure du workspace Rust et environnement cible

### 11.1 Workspace Cargo

```text
TIN/
├── Cargo.toml                  # workspace Rust
├── SPECIFICATIONS_TIN.md       # ce document (v1.0)
├── crates/
│   ├── tin-core/
│   │   ├── Cargo.toml
│   │   ├── shaders/
│   │   │   ├── features_d2.wgsl    # dérivées 2e (8 dirs) + NMS + masque bords
│   │   │   ├── rtin_propagate.wgsl # erreurs RTIN bottom-up (12 niveaux, shared mem)
│   │   │   ├── rtin_extract.wgsl   # extraction triangles + compaction + normales + quantize
│   │   │   └── pyramid_reduce.wgsl # réduction 2×2 (129×129 → 65×65 + erreur résiduelle)
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── tiling.rs           # Geodetic TMS (2×1), bounds, z_max, available
│   │       ├── ellipsoid.rs        # WGS84 ECEF, normales, bounding sphere, horizon occlusion point
│   │       ├── gdal_io.rs          # lecture DEM, reprojection EPSG:4326, conversion WGS84
│   │       ├── gpu.rs              # contexte wgpu, pipelines compute, exécution batchs
│   │       ├── rtin_cpu.rs         # référence CPU bit-exacte pour validation & tests GPU vs CPU
│   │       ├── pyramid.rs          # orchestrateur bottom-up VRAM + pipeline multithread
│   │       └── quantized_mesh.rs   # encodeur + décodeur quantized-mesh-1.0 + layer.json
│   └── tin-cli/
│       ├── Cargo.toml
│       └── src/main.rs             # CLI clap + barre de progression + génération DEM test
```

### 11.2 Environnement de développement vérifié

- **OS** : Linux (Arch Linux)
- **Rust** : `rustc 1.100.0` / `cargo 1.100.0`
- **GDAL** : `3.13.3` (`pkg-config`, `clang`)
- **GPU / Vulkan** : Vulkan 1.4 — `NVIDIA GeForce RTX 5060 Laptop GPU` (8 GiB VRAM, driver 620.73.04) + `Intel(R) Graphics (ARL)` (Mesa 26.3.1)

---

## 12. Validation, tests et feuille de route

### 12.1 Tests obligatoires

1. **Unitaires mathématiques & géométriques** :
   - Terrain plat → nombre minimal de sommets intérieurs (élimination complète) tout en conservant les 256 points de bord.
   - Versant plan incliné à 30° → dérivée 2e = 0 → élimination complète des points intérieurs (preuve de la supériorité sur la dérivée 1re).
   - Dôme parabolique lisse → capté par les niveaux RTIN supérieurs avec `max |H - H_TIN| <= E_tile`.
   - Crête / falaise vive → captée par dérivées 2e + RTIN.
   - Égalité **GPU (`wgpu`) vs référence CPU** sur les erreurs RTIN, les sommets et les triangles.
   - Round-trip encodeur ↔ décodeur `quantized-mesh-1.0` (header, zigzag, high-water mark, edge indices, oct-normals, bounding sphere, horizon occlusion point).
2. **Intégration pyramide** :
   - Deux tuiles adjacentes → profils de bord **identiques** (0 couture).
   - Mini-pyramide 3 niveaux sur GeoTIFF test → bords parents 65 points cohérents, erreur bornée `E(z)`, `layer.json` valide.
   - Vérification visuelle dans une page CesiumJS minimale.

### 12.2 Feuille de route

- **Phase 0 — PoC GPGPU-first (en cours)** :
  - Workspace Rust (`tin-core` + `tin-cli`), backend `wgpu` + shaders WGSL (dérivées 2e + RTIN + réduction parent VRAM).
  - Lecture GDAL (avec générateur de DEM GeoTIFF synthétique réaliste pour les tests automatisés).
  - Mini-pyramide complète (3+ niveaux), encodage `.terrain` gzip + normales oct-encodées + `layer.json` + page de vérification CesiumJS.
- **Phase 1 — Échelle régionale (France / RGE ALTI / SRTM)** :
  - Pipeline asynchrone complet (GDAL multithread ↔ batchs GPU ↔ encodeurs CPU), fenêtre glissante FIFO VRAM, `--resume`, extensions 2 (watermask) et 4 (métadonnées).
- **Phase 2 — Global & robustesse** :
  - Antiméridien, pôles, tuiles partielles, multi-fichiers/VRT massifs, benchmarks débit (tuiles/s).
- **Phase 3 — Optimisations avancées** :
  - Tuning workgroups/shared memory, compression parallèle avancée (`libdeflate`), métriques/profiling GPU, viewer web optionnel.

---

## 13. Journal des décisions (évolution v0.2 → v1.0)

- **RQT → RTIN / LEB GPU (style Martini/CBT)** : après étude de l’état de l’art, le RTIN/LEB élimine la table des 16 motifs, produit moins de triangles à erreur égale, garantit zéro T-junction et les 65 points de bord par propagation `+INF`, et s’exécute intégralement en *shared memory* sans conflit d’écriture.
- **Dérivée 1re → Dérivée 2e (8 directions)** : la dérivée 1re (pente) ne permettait pas d’éliminer les points inutiles sur les versants plans inclinés ; la dérivée 2e directionnelle (écart à la linéarité / rupture de pente) résout ce point tout en se mariant naturellement avec la hiérarchie RTIN.
- **Parent Solution B (CPU QEM + relecture disque) → Pyramide 100 % GPU en VRAM** : supprimer le décodage `.terrain` et la simplification half-edge CPU est indispensable pour obtenir une vraie architecture **GPGPU-first** à haut débit.
- **CUDA + OpenCL → Rust + `wgpu` (WGSL)** : supprime la double maintenance CUDA/OpenCL et assure une portabilité native Vulkan/Metal/DX12 sur NVIDIA, AMD, Intel et Apple.
- **Batching GPU** : passage de « 1 tuile par stream » à « batchs de $B$ tuiles, 1 workgroup = 1 tuile » pour réellement exploiter le parallélisme massif du GPU.
- **Correction Cesium Geodetic TMS** : alignement sur le schéma standard 2×1 au zoom 0 (`180 / (2^z · 64)`), format objet `startX/startY/endX/endY` dans `layer.json` et gestion configurable du datum vertical WGS84.
