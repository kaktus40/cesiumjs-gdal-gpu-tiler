# Developer, Algorithms & Architecture Guide — `cesiumjs-gdal-gpu-tiler` (`cesium-tiler-core` / `cesium-tiler`)

> **Target audience:** any developer joining the project to maintain, optimize, or extend it — covering every algorithm in the Rust source code and all four **WGSL compute shaders**, illustrated with architecture diagrams, data-flow charts, memory layouts, and mathematical formulas.
>
> For details on supported GIS formats, geoid grids, attribute aliases, and SQLite schemas, see the **[Geospatial Data Catalog](DATA_CATALOG.md)**.

---

## 1. Global Architecture — 4 Pipelines, 5 Workspace Crates (4 Binaries)

`cesiumjs-gdal-gpu-tiler` converts raw GIS data (DEMs, 3D vectors, orthoimagery, 2D cadastral parcels) into all four core **CesiumJS** streaming layers while isolating runtime dependencies across **three worldwide core executables** plus an optional **France / IGN companion downloader (`cesium-ign-downloader`)**:

```mermaid
flowchart TD
    subgraph Inputs["Raw Geospatial Inputs"]
        DEM["DEM Rasters (GDAL)\n25 m / 5 m / 1 m LiDAR"]
        GEOID["Geoid Grids (PROJ / GDAL)\nRAF20, RAC23, EGM2008"]
        HYDRO["Water Polygons (OGR)\nGeoParquet / GPKG / FGB"]
        VEC["3D Vectors (OGR / .osm.pbf)\nBuildings, Towers, Bridges"]
        ORTHO["Orthoimagery (GDAL)\nGeoTIFF / COG / JP2"]
        STYLE["Styled Vectors / OSM\nMapbox Style v8 / .osm.pbf"]
    end

    subgraph Engine["cesium-tiler (uses cesium-tiler-core + GDAL + wgpu)"]
        T["build: GPGPU Terrain\n4 WGSL Shaders + libdeflate"]
        B["build3dtiles: OGC 3D Tiles 1.1\nRayon Earcut + Roofs + glTF 2.0"]
        I["build-imagery: Orthoimagery\nDirectZoneMosaic + nvJPEG2000 / WebP"]
        V["build-vector & build-mapsforge\nWebP/PNG/MVT + MapsForge .map"]
    end

    subgraph Archives["Self-Contained SQLite / MBTiles / .map Containers"]
        DB_T["terrain.sqlite\nquantized-mesh-1.0 (16 KiB WAL)"]
        DB_3D["buildings_3dtiles.sqlite\n.glb + sub/*.json (16 KiB WAL)"]
        DB_I["imagery.mbtiles\nMBTiles 1.3 WebP (4 KiB ROWID)"]
        DB_V["vector.mbtiles / france.map\nWebP/MVT or Locus Map"]
    end

    subgraph ZeroDep["Standalone Zero-Dependency Binaries (NO GDAL / NO system SQLite / NO GPU)"]
        EXP["cesium-export\nStatic files, TAR, SQL & Sharded PMTiles v3"]
        VWR["cesium-viewer\nHTTP/1.1 Keep-Alive + CesiumJS + Geocoder"]
    end

    DEM & GEOID & HYDRO --> T --> DB_T
    VEC & GEOID --> B --> DB_3D
    ORTHO --> I --> DB_I
    STYLE --> V --> DB_V
    DB_T & DB_3D & DB_I & DB_V --> EXP
    DB_T & DB_3D & DB_I & DB_V --> VWR
```

Vector overlays (`build-vector`), 3D buildings (`build3dtiles`), mobile MapsForge maps (`build-mapsforge`), and offline address geocoding (`build-geocoder`) all share the pure-Rust streaming reader in [`cesium-osm`](../crates/cesium-osm/), avoiding `osmium` or PostGIS dependencies while processing country-scale `.osm.pbf` extracts in bounded RAM.

![From regular DEM to adaptive TIN and Cesium pyramid](images/01_dem_vers_tin.png)

---

## 2. Geodesy & 3D Foundations

### 2.1 Geographic Coordinates, ECEF, and the WGS84 Geoid
- **Geodetic (`EPSG:4326`)**: `(longitude, latitude, height)` in degrees and meters — defines the terrain tiling grid.
- **ECEF (*Earth-Centered, Earth-Fixed*)**: 3D Cartesian `(X, Y, Z)` in meters centered at Earth's center of mass (WGS84 ellipsoid: semi-major axis $a = 6\,378\,137\text{ m}$, semi-minor axis $b = 6\,356\,752.314\,245\text{ m}$, $e^2 = 1 - b^2/a^2$).
- **Orthometric height (MSL) vs WGS84 ellipsoidal height**: DEMs typically measure height above Mean Sea Level (the *geoid*), while CesiumJS renders on the *WGS84 ellipsoid*. Their separation $N(\lambda, \varphi)$ reaches **+44 to +55 m across Western Europe** and **−42 m in the Caribbean**.
- **3-Tier Geoid Model ([geoid.rs](../crates/cesium-tiler-core/src/geoid.rs))**:
  1. External GDAL/PROJ raster grids loaded into RAM for $O(1)$ bilinear lookup (sorted finest-first so centimeter-accurate national grids take priority over global `us_nga_egm08_25.tif`).
  2. Automatic discovery in `./geoids/`, `$PROJ_DATA`, `~/.local/share/proj/`, and `/usr/share/proj/`.
  3. Built-in offline analytical fallback model so `--vertical-datum wgs84` always works offline.
- Both terrain AND 3D Tiles apply the exact same formula so buildings sit flush on terrain:
  $$h_{\text{WGS84}} = H_{\text{ortho}} + N(\lambda, \varphi)$$

### 2.2 Cesium Geodetic TMS Tiling (`EPSG:4326`)
Unlike Web Mercator (`1×1` at `z = 0`), Cesium Geodetic TMS splits the globe into **2 root tiles at `z = 0`**:
- `(z=0, x=0, y=0)`: Western hemisphere `[-180°, 0°]` × `[-90°, +90°]`
- `(z=0, x=1, y=0)`: Eastern hemisphere `[0°, +180°]` × `[-90°, +90°]`

At zoom $z$: $n_x(z) = 2^{z+1}$ columns (West → East), $n_y(z) = 2^z$ rows (**South → North**, TMS convention). Each terrain tile samples a **`65×65`** vertex grid (`64` intervals) surrounded by a **2-pixel halo (`69×69` = 4,761 floats)** so boundary curvature filters and central-difference normals have zero edge bias ([tiling.rs](../crates/cesium-tiler-core/src/tiling.rs)).

### 2.3 Winding Order (CCW), Oct-Encoded Normals & Horizon Occlusion Point (H.O.P.)
- **CCW (*Counter-Clockwise*)**: triangles are wound CCW viewed from above so GPU back-face culling keeps them visible.
- **Oct-Encoded Normals ([ellipsoid.rs](../crates/cesium-tiler-core/src/ellipsoid.rs) & `rtin_extract.wgsl`)**: unit ECEF normals `(nx, ny, nz)` are projected onto the $L_1$ octahedron (`(x, y) = (nx, ny) / (|nx|+|ny|+|nz|)`, folded when `nz < 0`) and quantized to **2 bytes (`[u8; 2]`)**, matching `Cesium.AttributeCompression.octDecode`.
- **Horizon Occlusion Point (H.O.P.)**: computed in unit-ellipsoid space (`q = p / [a, a, b]`), clamping $\|q\|^2 \ge 1.0$ for sea-level/coastal vertices ($h \le 0$).
  - **Hemisphere guard (`z = 0..1`)**: when $\cos\alpha\cos\beta - \sin\alpha\sin\beta \le 10^{-4}$, returning `[0, 0, 0]` would cause CesiumJS 3D mode to treat the tile as occluded behind Earth and stop refining. We place the H.O.P. far above the tile center (`1e4 * dir`) instead.
  - **Low-zoom spherical curvature (`z <= 5`)**: `pyramid.rs` always forces perimeter vertices for `z <= 5` even with `--adaptive-borders`, preventing root hemispheres from collapsing into underground chords.

---

## 3. Core Terrain Meshing Algorithms (RTIN / LEB & Curvature Filter)

### 3.1 RTIN / LEB (*Right-Triangulated Irregular Network*) Without T-Junctions
**RTIN** (Evans et al. 2001 / *Martini*) encodes a full adaptive triangulation on a `65×65` grid (`64 = 2^6` → **`2 × 6 = 12` bisection levels**) with **zero graph pointers**:

1. **Root**: 2 right isosceles triangles spanning the tile square: `(64,64) → (0,0)` (apex `(64,0)`) and `(0,0) → (64,64)` (apex `(0,64)`).
2. **Longest-edge bisection**: any right triangle with hypotenuse `(a, b)` and right-angle apex `c` splits at midpoint `m = (a + b) / 2` into two CCW right triangles:
   - **Left child**: hypotenuse `(c, a)`, right-angle apex `m`
   - **Right child**: hypotenuse `(b, c)`, right-angle apex `m`
3. **Crack-free guarantee (no T-junctions)**: every non-corner grid point `m` is the **unique** hypotenuse midpoint of the pair of triangles sharing edge `(a, b)`. Both triangles read the exact same error cell `errors[m]`, so they always split together or not at all.

![RTIN bisection and crack-free mesh hierarchy](images/03_rtin_bisection.png)

### 3.2 Optional 2nd-Order Curvature Breakline Filter + 3×3 NMS
Constant slopes are exact under planar triangles ($d_2 = 0$), whereas ridges, cliffs, and talwegs exhibit high 2nd-order curvature across 4 axes (8 directions: E-W, N-S, NE-SW, NW-SE):

$$d_2(p, \mathbf{u}_k) = \left| H(p) - \frac{H(p + \mathbf{u}_k) + H(p - \mathbf{u}_k)}{2} \right|$$

![1st derivative vs 2nd derivative on a terrain profile](images/02_derivee_1_vs_2.png)

- **Default (`0.0 / 0.0`)**: disabled by default so exact RTIN (`--max-error`) controls the triangle budget cleanly without bloating high-zoom archives.
- **Opt-in (`--feature-d2-abs` / `--feature-d2-slope`)**:
  - `score = max(max_abs / feature_d2_abs, max_slope / feature_d2_slope)`.
  - **Sub-tolerance noise guard**: slope breaks only fire when **`max_abs >= 0.5 * max_error`** (identical in [rtin_cpu.rs](../crates/cesium-tiler-core/src/rtin_cpu.rs) and [features_d2.wgsl](../crates/cesium-tiler-core/shaders/features_d2.wgsl)) so 13 cm LiDAR micro-bumps at `z = 18` never bypass `max_error = 1.0 m`.
  - **Deterministic 3×3 NMS**: suppresses neighbors with strictly lower score, breaking exact ties by lower linear index (`ns > s || (ns == s && nidx < idx)`) to guarantee **bit-exact CPU == GPU parity**.

### 3.3 Locked vs 1D Adaptive Borders (`--adaptive-borders`)
- **Locked (`--force-borders`)**: forces all 256 perimeter vertices (`forced_mask = 1`).
- **1D Adaptive (`--adaptive-borders`, default)**: for `z > 5`, flat tile borders collapse down to 2 vertices (**3×–5× smaller disk archives**). Adjacent same-zoom tiles share identical border heights and therefore make identical split decisions along the shared edge; CesiumJS vertical skirts hide cross-LOD gaps $\le E_{\text{tile}}$.

---

## 4. GPGPU Compute Architecture (`wgpu` & Detailed WGSL Shader Walkthrough)

All four compute shaders in [`crates/cesium-tiler-core/shaders/`](../crates/cesium-tiler-core/shaders/) compile via `wgpu` to **Vulkan**, **DirectX 12**, and **Metal**, and are validated bit-for-bit against [rtin_cpu.rs](../crates/cesium-tiler-core/src/rtin_cpu.rs) by `gpu_vs_cpu_bit_exact_parity_and_vram_reduce`.

![GPGPU-first wgpu architecture and VRAM ping-pong buffers](images/04_webgpu_architecture.png)

### 4.1 4-Shader Compute Pipeline & VRAM Buffer Topology

```mermaid
flowchart TD
    IN_H["VRAM: h_halo_batch\n(B x 4761 f32 = 69x69 halo)"]
    IN_E["VRAM: e_res_batch\n(B x 4225 f32 = sub-grid residual)"]
    IN_P["VRAM: tile_params\n(B x 48 B TileParams)"]

    P1["Pass 1: features_d2.wgsl\nDispatch (B,1,1) · WG (64,1,1)\n8-dir d2 + 0.5*E guard + 3x3 NMS"]
    P2["Pass 2: rtin_propagate.wgsl\nDispatch (B,1,1) · WG (64,1,1)\n16.5 KiB shared err_local\n11 bottom-up barrier levels"]
    P3["Pass 3: rtin_extract.wgsl\nDispatch (B,1,1) · WG (64,1,1)\n12-level BFS (28-bit tri)\nPrefix-sum + Quant + OctNormals"]
    P4["Pass 4: pyramid_reduce.wgsl\nDispatch (B/4,1,1) · WG (64,1,1)\n2x2 children -> 1 parent\nEven decimation + 8-nbr e_res"]

    OUT["VRAM Output Set [cur]\nout_headers + out_vertices + out_triangles\n-> Staging Copy -> Rayon + libdeflate"]

    IN_H & IN_P --> P1
    P1 -- "forced_mask (B x 4225 u32)" --> P2
    IN_H & IN_E & IN_P --> P2
    P2 -- "errors_batch (B x 4225 f32)" --> P3
    IN_H & IN_P --> P3
    P3 --> OUT
    IN_H & IN_E --> P4
    P4 -- "Next coarser zoom (B/4)\n100% in VRAM, zero PCIe!" --> P1
```

### 4.2 Detailed Breakdown of Each WGSL Compute Shader

#### Pass 1 — [`features_d2.wgsl`](../crates/cesium-tiler-core/shaders/features_d2.wgsl)
- **Dispatch**: `(batch_size, 1, 1)` workgroups of **`64` threads** (1 workgroup = 1 tile; each thread loops `idx = lid; idx < 4225; idx += 64`).
- **Bindings**:
  - `@binding(0)` `h_halo_batch`: `B × 4761` `f32` (`69×69` grid, `HALO = 2`)
  - `@binding(1)` `tile_params`: `B × TileParams` (48 bytes: tile geodetic bbox, `dx_m`, `dy_m`, `max_error`, `feature_d2_abs`, `feature_d2_slope`, `error_mode`, `force_borders`)
  - `@binding(2)` `feature_scores`: `B × 4225` `f32` (scratch)
  - `@binding(3)` `forced_mask`: `B × 4225` `u32` (`0` or `1`)
- **Algorithm**:
  1. Computes `d0` (E-W), `d1` (N-S), `d2` (NE-SW), `d3` (NW-SE) using the 2-pixel halo (no boundary clamping needed), derives `max_abs` and `max_slope = 2 * d / step_m`, applies the `max_abs >= 0.5 * max_error` slope guard, and stores normalized `score`.
  2. `storageBarrier()`.
  3. Performs 3×3 NMS (`keep = 1` iff `s >= 1.0` and no 8-neighbor has `ns > s || (ns == s && nidx < idx)`), or forces `1` on borders when `force_borders != 0`.

#### Pass 2 — [`rtin_propagate.wgsl`](../crates/cesium-tiler-core/shaders/rtin_propagate.wgsl)
- **Dispatch**: `(batch_size, 1, 1)` × `workgroup_size(64, 1, 1)`.
- **Workgroup Shared Memory**: `var<workgroup> err_local: array<f32, 4225>` (**16,900 bytes ≈ 16.5 KiB** per workgroup — fits cleanly in L1 shared memory on every Vulkan/Metal/DX12 GPU).
- **Pointer-free hierarchy via trailing zeros (`tz6`)**:
  Every grid point `(x, y) ∈ [0..64]²` determines its exact RTIN level and parent hypotenuse endpoints purely from `tx = tz6(x)` and `ty = tz6(y)` (number of trailing zero bits, capped at 6):
  - **Corners** (`tx == 6 && ty == 6`): `err_local = 0.0`.
  - **Even levels (`tx == ty`)**: `pt_level = 10 - 2 * tx`, diagonal step `s = 1 << tx`; checkerboard parity `((qx + qy) & 1)` selects `/` vs `\` hypotenuse `(x ± s, y ± s)`.
  - **Odd levels (`tx != ty`)**: `pt_level = 11 - 2 * min(tx, ty)`, horizontal (`tx < ty`: `(x ± s, y)`) or vertical (`ty < tx`: `(x, y ± s)`) hypotenuse.
- **Step 1 (Init)**: `err_local[idx] = FORCED_ERROR (1e30)` if `forced_mask != 0`, else `max(|H(m) - 0.5*(H(a)+H(b))|, e_res[idx])`, followed by `workgroupBarrier()`.
- **Step 2 (Bottom-up propagation, levels `10 → 0`)**: 11 strictly uniform loop iterations separated by `workgroupBarrier()`. Each level-`d` point gathers `max_child` from its 4 (interior) or 2 (border) children at level `d + 1`:
  - `error_mode == 0` (*Martini* `max`): `err_local[idx] = max(cur_e, max_child)`.
  - `error_mode == 1` (*Evans* `strict`): `err_local[idx] = cur_e + max_child` (clamped at `FORCED_ERROR`).
- **Step 3**: Flushes `err_local` to VRAM `errors_batch`.

#### Pass 3 — [`rtin_extract.wgsl`](../crates/cesium-tiler-core/shaders/rtin_extract.wgsl)
- **Dispatch**: `(batch_size, 1, 1)` × `workgroup_size(64, 1, 1)`.
- **28-bit Packed Triangle Representation**:
  Because every RTIN triangle is a **right isosceles CCW triangle** on `[0..64]²`, its right-angle apex `c` is **uniquely determined algebraically** from its directed hypotenuse `(a, b)`:
  ```text
  u32 bit layout (28 bits used, 0 heap/struct overhead):
  ┌─────────┬────────────┬────────────┬────────────┬────────────┐
  │ 31..28  │   27..21   │   20..14   │   13..7    │    6..0    │
  │  unused │  by (7 b)  │  bx (7 b)  │  ay (7 b)  │  ax (7 b)  │
  └─────────┴────────────┴────────────┴────────────┴────────────┘
  Midpoint:   mx = (ax + bx) >> 1,         my = (ay + by) >> 1
  Apex (CCW): cx = (ax + bx + ay - by)/2,  cy = (ay + by - ax + bx)/2
  ```
- **Stage 1 — 12-level Parallel BFS (`scratch_tri_a` ↔ `scratch_tri_b`)**:
  Starts with the 2 root triangles in `scratch_tri_a`. For `d = 0..12`, all 64 threads stride across `wg_cur_count`:
  - If `errors_batch[m] > max_error`: atomically pushes 2 child triangles `(c, a)` and `(b, c)` into the opposite ping-pong buffer (`atomicAdd(&wg_next_count, 2)`).
  - Else: emits leaf triangle `(ia, ib, ic)` into `out_triangles` and marks `scratch_used[ia|ib|ic] = 1`.
  - Any triangles surviving to depth 12 are emitted directly as leaves.
- **Stage 2 — 64-Thread Chunked Parallel Prefix-Sum & Min/Max Height Reduction**:
  Each of the 64 threads scans a contiguous chunk of `67` vertices (`64 × 67 = 4288 >= 4225`), counting active vertices and tracking local `(min_h, max_h)`. Thread 0 computes the 64-element exclusive prefix sum (`wg_chunk_offsets`) and writes `TileHeaderOut { vertex_count, triangle_count, min_height, max_height }`.
- **Stage 3 — Vertex Compaction, Quantization & GPU Oct-Normal Encoding**:
  Each active grid vertex `k` receives its compact ID `cur_vid` (written back into `scratch_used[k]`), computes quantized `(u, v, height)` in `[0..32767]`, central-difference surface gradient `(-dz/dx, -dz/dy, 1)` using the 2-pixel halo, transforms ENU → ECEF, oct-encodes the normal into 2 bytes, and writes a 16-byte `CompactVertex`.
- **Stage 4 — Triangle Index Remapping**:
  All 64 threads remap every `CompactTri(v0, v1, v2)` in parallel from grid index `[0..4224]` to compact vertex ID `[0..vertex_count - 1]`.

#### Pass 4 — [`pyramid_reduce.wgsl`](../crates/cesium-tiler-core/shaders/pyramid_reduce.wgsl)
- **Dispatch**: `(num_parents, 1, 1)` × `workgroup_size(64, 1, 1)` — runs **100% inside VRAM** with zero CPU round-trips!
- **Stage 1 — Exact Even-Index Decimation (`4 × 69×69 → 1 × 69×69`)**:
  Maps the 4 children `[SW(0,0), SE(1,0), NW(0,1), NE(1,1)]` into a virtual `129×129` height grid (`[-2..130]` with halo) and decimates strictly at even coordinates: `H_parent[px, py] = H_merged[2*px, 2*py]`.
- **Stage 2 — Sub-Grid Residual Error Propagation (`65×65` `parent_e_res`)**:
  For every parent grid node `(px, py)`, examines all 8 discarded odd-index child neighbors `(2*px ± 1, 2*py ± 1)` in the `129×129` grid:
  1. Inherits their existing `child_e_res` (transitive across all finer levels!).
  2. Computes the exact interpolation discrepancy `|H_actual - H_interp|` (edge midpoint `0.5*(hp + ho)` or cell center `0.25*(hp + h10 + h01 + h11)`).
  3. Stores the maximum into `parent_e_res[px, py]`, which Pass 2 (`rtin_propagate.wgsl`) folds into `max(e_loc, e_res)` at the parent level. Result: **sharp mountain peaks dropped during decimation are mathematically never forgotten at coarser zoom levels**.

### 4.3 Double-Buffered VRAM Ping-Pong & CPU/GPU Overlap ([gpu.rs](../crates/cesium-tiler-core/src/gpu.rs), [pyramid.rs](../crates/cesium-tiler-core/src/pyramid.rs))

`GpuBatchPool` pre-allocates **two** complete output/staging buffer sets (`out_sets[2]`, ~154 MiB VRAM total for `batch_size = 256`) with zero per-batch allocations:

```mermaid
sequenceDiagram
    participant GDAL as GDAL Reader Threads (1..4)
    participant GPU as wgpu Queue (Pass 1..4)
    participant CPU as Rayon + libdeflate Encoders
    participant DB as Async SQLite Writer Thread

    GDAL->>GPU: Upload 16x16 super-tile heights (z_max)
    GPU->>GPU: Pass 1..3 (z_max) -> out_sets[0] + Pass 4 reduce (z_max-1)
    GPU-->>CPU: Async map staging[0] (256 tiles)
    par GPU & CPU Overlap
        GPU->>GPU: Pass 1..3 (z_max-1) -> out_sets[1] + Pass 4 reduce (z_max-2)
        CPU->>CPU: Encode .terrain + Watermask + libdeflate gzip (staging[0])
        CPU->>DB: Zero-copy send Vec<(TileCoord, Vec<u8>)>
    end
    GPU-->>CPU: Async map staging[1] (64 tiles)
    par Next Level Overlap
        GPU->>GPU: Pass 1..3 (z_max-2) -> out_sets[0] + Pass 4 reduce (z_max-3)
        CPU->>CPU: Encode .terrain + libdeflate gzip (staging[1])
        DB->>DB: Sort (z,x,y) + 4096-tile WAL commit
    end
```

> **WGSL portability rules:** never place `workgroupBarrier()` or `storageBarrier()` inside thread-divergent control flow, and never rely on `f32::INFINITY` (always use `FORCED_ERROR = 1.0e30`).

---

## 5. Constant-Memory Streaming Pyramid, Multi-Res VRT & Vector Watermask

### 5.1 Multi-CRS, Flat-Directory & Multi-Resolution Auto-VRT ([vrt.rs](../crates/cesium-tiler-core/src/vrt.rs))
Using native `libgdal` C APIs (`GDALBuildVRT` + `GDALWarp`), `prepare_systematic_vrt` (DEMs) and `prepare_systematic_imagery_vrt` (orthoimagery):
1. Recursively scans inputs and deduplicates overlapping border tiles by canonical filename.
2. Detects CRS in $O(\text{dirs} \times \text{CRS zones})$ time by keying its probe cache on `(parent_dir, filename_crs_hint)` (`LA93` → `EPSG:2154`, `UTM20` → `EPSG:5490`, `UTM22` → `EPSG:2972`, `UTM40S` → `EPSG:2975`, `UTM38S` → `EPSG:4471`, `UTM21` → `EPSG:4467`). This separates Metropolitan France + all DROM zones cleanly even inside a single flat `jp2/` folder.
3. Passes `-allow_projection_difference` + canonical `-a_srs` within each homogeneous CRS group so legacy rasters lacking embedded WKT (e.g. 2012 IGN JP2s) merge seamlessly with newer vintages without GDAL skipping tiles.
4. Sorts resolution tiers **coarsest → finest** inside each CRS (building 500-tile chunk VRTs and recording tight per-chunk `EPSG:4326` bounding boxes to skip empty ocean super-tiles).
5. Emits native-CRS `zone_XX.vrt` files read directly by `MultiZoneDemReader` / `MultiZoneImageryReader` (zero nested `VRTWarpedDataset` → zero GDAL proxy-pool eviction crashes) and attaches `-addalpha` on leaf imagery VRTs.

### 5.2 Morton Z-Order Traversal, $O(\log N)$ FIFO & Checkpointing ([pyramid.rs](../crates/cesium-tiler-core/src/pyramid.rs), [checkpoint.rs](../crates/cesium-tiler-core/src/checkpoint.rs))

![Morton Z-order curve, O(log N) FIFO, and atomic checkpoint](images/05_morton_fifo_pyramide.png)

- Super-tiles (`16×16` leaf tiles for terrain, `8×8` for imagery) are iterated in `morton2d(x, y)` Z-order.
- All 4 children of a parent complete consecutively → parent is reduced and children freed immediately (**measured peak: ~8 FIFO slots = < 300 KiB RAM** at full national 1 m scale).
- On `Ctrl-C`, exact FIFO state + `AvailableTracker` + level stats flush synchronously after SQLite `Flush` to `.tin_checkpoint.bin` (< 1 ms) for zero-recomputation `--resume`.

### 5.3 High-Speed Vector Watermask (`SpatialWaterIndex`, [watermask_vec.rs](../crates/cesium-tiler-core/src/watermask_vec.rs))
1. **Single-pass indexing**: all OGR water polygons intersecting the active bounds are reprojected to `EPSG:4326` and bucketed into a uniform **`0.02° × 0.02°`** spatial hash grid (~4.2 s for 992,259 polygons).
2. **Lock-free $O(E + \text{active})$ scanline rasterizer**: edges are pre-bucketed only into the `256` scanline rows they cross, skipping right-of-tile edges, applying even-odd parity (correctly carving out lake islands), and bitwise-OR merging with `--watermask-below`.

### 5.4 Binary `quantized-mesh-1.0`, SQLite Storage & `libdeflate` ([quantized_mesh.rs](../crates/cesium-tiler-core/src/quantized_mesh.rs), [storage.rs](../crates/cesium-tiler-core/src/storage.rs), [gzip_fast.rs](../crates/cesium-tiler-core/src/gzip_fast.rs))

![Binary quantized-mesh-1.0 anatomy and SQLite serving pipeline](images/06_quantized_mesh_binaire.png)

- **88-byte header** + first-use vertex reordering + Delta/ZigZag `(u, v, height)` + High-Water-Mark triangle index encoding + 4 sorted CCW edge lists + Extensions 1 (`octvertexnormals`), 2 (`watermask`), and 4 (`metadata` subtree JSON).
- **Terrain SQLite (`WITHOUT ROWID` + `page_size = 16384` + WAL + sorted 4,096-tile async commits)**: ideal for compact 600 B–4 KiB `.terrain` blobs (**81 GiB** for full national 1 m France + Corsica + DROM-COM).
- **Thread-local `libdeflate`** (configurable `--gzip-level 1..12`, 3×–5× faster than `flate2`), with automatic pure-Rust `flate2` fallback when built with `--no-default-features`.

---

## 6. Native OGC 3D Tiles 1.1 Engine ([`tiles3d/`](../crates/cesium-tiler-core/src/tiles3d/))

![OGC 3D Tiles 1.1 pipeline](images/07_3dtiles_pipeline.png)

```mermaid
flowchart LR
    OGR["OGR Vectors\nGPKG / GeoParquet / FGB / SHP"] --> MC["Macro-Cells (z = 8)\nStrict Centroid Ownership\n(Zero Boundary Duplicates)"]
    MC --> GEO["WGS84 Geoid Shift\nh = H + N(lon, lat)\n+ Z-Sentinel Filter"]
    GEO --> MESHER["Parallel Rayon Meshing\nEarcut + Courtyard Holes\nHipped/Gabled Roofs\n2.5 m Skirts + Lattice Towers"]
    MESHER --> LOD["Additive Multi-LOD (refine = ADD)\nz=12 Landmarks\nz=13 Major Structures\nz=14 All Buildings"]
    LOD --> GLB["Binary glTF 2.0 (.glb)\nQuantized + Meshopt Attributes/Triangles\n+ ECEF Transform Matrix\n+ EXT_mesh_features / metadata"]
    GLB --> SUB["Root tileset.json (~1.7 KiB)\n+ External sub/10_x_y.json\n+ Gzipped .glb in SQLite/Dir"]
```

- **Zero float32 jitter**: each tile stores vertex coordinates in local meters relative to the tile's ECEF origin (`(dx, dz, -dy)` for glTF Y-up → Cesium Z-up) paired with a double-precision 4×4 `transform` matrix in `tileset.json`.
- **Provider-agnostic schema mapping (`VectorFieldMap`)**: resolves heights, ground/eaves/ridge elevations, usage, materials, levels, and construction year across OpenStreetMap, Overture Maps, CityGML, and national datasets into a uniform `EXT_structural_metadata` binary property table.
- **Why `--min-root-children` drives the zoom level ([`tiles3d/mod.rs`](../crates/cesium-tiler-core/src/tiles3d/mod.rs))**: CesiumJS drapes orthoimagery onto 3D model geometry per tile. The root `tileset.json` children are exactly the external `z_sub` sub-tilesets; with too few of them, each 3D tile covers a large ground area, intersects many ortho textures at once, and exceeds the GPU texture-unit budget (`Draped imagery requires N texture units, truncating` → partial draping). The constraint therefore cannot be a post-build assertion: the zoom must be chosen *before* generation. `resolve_leaf_zoom()` unions the input vector extents (clipped by `--bbox`), counts `tiles_for_bounds(z_sub, bounds)` for each candidate `leaf_zoom`, and raises the zoom (never lowers it) until the target is met, capped at `MAX_LEAF_ZOOM = 18`. More root children → smaller per-tile ground footprints → fewer ortho textures per draw call. See [`subtileset_zoom()` and `estimate_root_children_count()`](../crates/cesium-tiler-core/src/tiles3d/mod.rs) for the exact formulas.

### 6.1 Beginner's Deep Dive: `.glb` Anatomy, Geometry Compression & Texture Extensions

![GLB geometry compression, EXT_meshopt_compression, and roof texture formats](images/09_glb_compression_meshopt_drape.png)

If you are new to 3D graphics or glTF 2.0, here is how `tiles3d/mesh.rs`, `pointcloud.rs`, `meshopt_codec.rs`, and `imagery/codec.rs` shrink city-scale 3D Tiles without sacrificing visual precision:

1. **Inside a `.glb` file:** A `.glb` is a single binary container made of 3 parts back-to-back: a **12-byte header** (`"glTF"`, version `2`, total length), a **JSON chunk** (describing meshes, materials, accessors, and byte ranges), and a **BIN chunk** (all raw arrays: vertex positions, normals, colors, triangle indices, roof textures, and attribute tables).
2. **Why `KHR_mesh_quantization` (`--compression quantize`, default) cuts size almost in half:**
   - A standard 32-bit float (`f32`) covers the entire universe cleanly, which is wasted inside a ~1–2 km city tile: storing `1000.0001 m` at sub-micron precision takes `12 bytes` per vertex (`3 × f32`).
   - Instead, we find the tile bounding box `[pmin, pmax]` and its largest side `max_span`, and map every coordinate `(x, y, z)` onto integers `0..=65535` (`u16` normalized): on a `1 km` tile, `1000 / 65535 ≈ 1.5 cm` resolution — invisible to the eye.
   - To let glTF decoders restore meters, the node stores `"translation": pmin` and a **uniform** `"scale": [max_span, max_span, max_span]` (keeping the 3 axes uniform is essential so lighting normals are not skewed). Each vertex shrinks from `12 B` to `8 B` (`[u16; 4]`, padded to 4-byte glTF stride alignment), normals shrink from `12 B` (`[f32; 3]`) to `4 B` (`[i8; 4]`), roof UVs shrink from `8 B` to `4 B` (`[u16; 2]`), and triangle indices shrink from `u32` (`4 B`) to `u16` (`2 B`) whenever `positions.len() <= 65_534`.
3. **How `EXT_meshopt_compression` goes even further (`--compression meshopt`, [`meshopt_codec.rs`](../crates/cesium-tiler-core/src/meshopt_codec.rs)):**
   - Even after quantization, neighboring vertices of a rectangular wall share almost identical coordinates, and triangle lists count up sequentially (`[0,1,2, 2,3,0]`). Instead of writing raw numbers, `meshopt` predicts each vertex/index from its neighbors, subtracts the prediction, and bit-packs the tiny residuals.
   - **Wire rules enforced by our encoder:**
     - Vertex attributes (`POSITION`, `NORMAL`, `COLOR_0`, `TEXCOORD_0`) use `meshopt` vertex codec **v0** (`meshopt_encodeVertexBufferLevel(..., 2, 0)`, `mode: "ATTRIBUTES"`). Stride must be a multiple of `4` (`4..=256`), which is why `u16` `_FEATURE_ID_0` (stride `2`) intentionally stays uncompressed in `buffers[0]`.
     - Triangle lists use `meshopt` index codec **v1** (`encode_index_version(1)`, `mode: "TRIANGLES"`). Its encoder is allowed to rotate corners `(a, b, c) → (b, c, a)` to improve prediction while strictly preserving CCW triangle winding. Because glTF forbids `byteStride` on element-index `bufferViews`, `byteStride` (`2` or `4`) goes **only** inside `extensions.EXT_meshopt_compression`, never on the parent `bufferView`.
     - **Two-buffer layout:** `buffers[0]` holds the actual compressed `.glb` `BIN` bytes; `buffers[1]` is a virtual placeholder (`{"byteLength": ..., "extensions": {"EXT_meshopt_compression": {"fallback": true}}}`) with no payload bytes on disk — it only tells CesiumJS how much memory to allocate when its WASM decoder expands the geometry on load.
4. **Roof Draping & Texture Compression (`--drape-format jpeg|webp|ktx2`, [`imagery/codec.rs`](../crates/cesium-tiler-core/src/imagery/codec.rs)):**
   - **Single-pass mosaic indexing:** [`tiles3d/mod.rs`](../crates/cesium-tiler-core/src/tiles3d/mod.rs) calls `open_drape_mosaic()` **once** before the macro-cell loop (instead of once per `z=8` macro-cell), eliminating repeated GDAL header probes on multi-hundred-file orthophoto folders.
   - **Network size vs GPU VRAM size:** `JPEG` (`image/jpeg`) and `WebP` (`EXT_texture_webp`, ~25–35% smaller on disk with zero extra dependencies) shrink HTTP downloads, **but the GPU must still decompress them into raw RGBA8 pixels in VRAM** (`2048×2048×4 = 16 MiB` per tile texture). By contrast, **KTX2 / Basis Universal (`KHR_texture_basisu`)** stores GPU block-compressed mipmaps (`ETC1S` / `UASTC`) that remain compressed **inside VRAM** (`4–8×` smaller GPU memory). `is_ktx2_encoder_available()` probes `toktx` or `basisu` on `PATH` once via `OnceLock` and emits an explicit error if missing.
   - In glTF JSON, core JPEG sets `textures[0].source = 0`, while `WebP` and `KTX2` omit `source`, place `{"extensions": {"EXT_texture_webp" | "KHR_texture_basisu": {"source": 0}}}`, and add the extension to `extensionsRequired`.
5. **Dual Metadata Output for Sharded PMTiles (`--unpack-meta-json`, [`cesium-export/src/pmtiles.rs`](../crates/cesium-export/src/pmtiles.rs)):**
   - Dynamic servers (`cesium-pmtiles` PHP/Node/Worker backend) can serve `sub/*.json` from `<stem>_meta.sqlite` using HTTP queries. Static file hosts (GitHub Pages, S3, R2, plain Nginx) cannot query SQLite directly; passing `--unpack-meta-json` extracts plain-JSON `<stem>_meta/tileset.json` + `<stem>_meta/sub/*.json` and records `"meta_dir"` + `"tileset_json"` in `<stem>.shards.json` so zero-backend web viewers can fetch tileset metadata directly alongside Range-requested `.pmtiles` shards.

### 6.2 Beginner's Guide to 3D Gaussian Splatting ([`splats/`](../crates/cesium-tiler-core/src/splats/))

![3D Gaussian Splatting KHR_gaussian_splatting pipeline](images/10_gaussian_splatting_pipeline.png)

What is a **3D Gaussian Splat** (3DGS), and why does [`splats/`](../crates/cesium-tiler-core/src/splats/) convert `.ply` / `.splat` files the way it does?

1. **Instead of triangles, fuzzy 3D glowing clouds:** Each splat is a tiny 3D ellipsoid described by a center `(x, y, z)`, 3 semi-axis radii (`SCALE`), a 3D rotation quaternion (`ROTATION`), a transparency (`OPACITY`), and directional color coefficients (`SH_DEGREE_0..3`, **Spherical Harmonics** so shiny surfaces change tint with camera angle).
2. **Converting raw training `.ply` values to the ratified Khronos `KHR_gaussian_splatting` standard:**
   - **Scales (`scale_0..2`):** INRIA / Nerfstudio `.ply` files store log-scales (`ln(r)`), whereas `KHR_gaussian_splatting:SCALE` requires strictly positive **linear** sizes. [`splats/io.rs`](../crates/cesium-tiler-core/src/splats/io.rs) applies `exp(s)`.
   - **Opacities (`opacity`):** Raw `.ply` files store unbounded logits, whereas `KHR_gaussian_splatting:OPACITY` requires linear `[0.0, 1.0]`. We apply `sigmoid(x) = 1 / (1 + exp(-x))`.
   - **Quaternions (`rot_0..3`):** Standard `.ply` and `.splat` put scalar `w` first `(w, x, y, z)`; glTF `VEC4` puts `w` last `[x, y, z, w]`, normalized to unit length.
   - **Spherical Harmonics (`f_rest_0..44`):** `.ply` files store higher-order bands planarly (all R, then all G, then all B). We dynamically detect `K = f_rest.len() / 3` and interleave RGB triplets into `KHR_gaussian_splatting:SH_DEGREE_{d}_COEF_{m}` for bands `1..=3`, plus emit a linear `COLOR_0` fallback so non-splat glTF viewers still render a point cloud cleanly.
   - **SPZ2 compression ([`splats/spz.rs`](../crates/cesium-tiler-core/src/splats/spz.rs), [`splats/glb.rs`](../crates/cesium-tiler-core/src/splats/glb.rs)):** every tile also embeds a gzip-compressed SPZ v3 blob as its **first `bufferView` (index `0`)**, declared through the nested `KHR_gaussian_splatting.extensions.KHR_gaussian_splatting_compression_spz_2 = {bufferView: 0}` extension. This is the only path CesiumJS rasterizes: CesiumJS 1.140 substitutes the SPZ-decoded arrays for `POSITION`/`SCALE`/`ROTATION`/`COLOR_0`/`SH_DEGREE_*` and ignores raw attribute splats (they only serve as the `POINTS` fallback for other viewers, and `POSITION`'s accessor `count` is read as the splat count). Two load-bearing details verified against the CesiumJS 1.140 bundle: (a) the SPZ loader reads `bufferView` **0** hardcoded, ignoring the declared index, so the blob must be first in the BIN chunk with no accessor and no `target`; (b) the degree-0 DC band travels inside the SPZ `colors` block and must **not** also be emitted as a raw `SH_DEGREE_0_COEF_0` attribute, because CesiumJS's SPZ routing indexes its SH band-offset table by `degree - 1`, which for degree 0 is undefined and paints the splats NaN/invisible without any console error. The encoder packs the tile-local glTF values verbatim (CesiumJS decodes SPZ with `coordinateSystem: "UNSPECIFIED"` = identity), so no LUF↔RUB axis flips are applied. Trade-off: raw attributes are retained for the fallback, so tile size is dominated by the raw arrays (~48 B/splat); the SPZ gain is correct CesiumJS rendering, not archive compaction.
   - **GlTF primitive metadata:** Emits `mode: 0` (`POINTS`), `"extensionsUsed": ["KHR_gaussian_splatting", "KHR_gaussian_splatting_compression_spz_2"]`, `"kernel": "ellipse"`, `"colorSpace": "srgb_rec709_display"`, `"sortingMethod": "cameraDistance"`, `"projection": "perspective"` (supported natively in CesiumJS `1.140+`; older releases ignore the extension and show the `POINTS` fallback).
   - **`.spz` (Niantic SPZ) input:** [`splats/io.rs`](../crates/cesium-tiler-core/src/splats/io.rs) also streams `.spz` (v2/v3) directly into the same `Splat` representation, decompressing the entropy-coded payload and converting quaternions/colors to the same internal conventions, so `.spz` scenes follow the identical LOD + GLB path as `.ply`/`.splat`.
   - **CesiumJS recognition:** [`splats/lod.rs::assemble_tileset_json`](../crates/cesium-tiler-core/src/splats/lod.rs) declares `3DTILES_content_gltf` in both `extensionsUsed` and `extensionsRequired` (alongside `KHR_gaussian_splatting` and `KHR_gaussian_splatting_compression_spz_2`). CesiumJS takes the Gaussian path only when **both** splat extensions are required by the root tileset; without `3DTILES_content_gltf` in `extensionsRequired`, CesiumJS does not switch the GLB primitive to the Gaussian-splatting shader and fails with a `':' : syntax error` in the fragment shader.
3. **Why each tile uses an ENU-aligned glTF Y-up transform (`east, up, -north`) on Earth ([`splats/math.rs`](../crates/cesium-tiler-core/src/splats/math.rs)):**
   - A local scan (`--origin lon,lat,alt`) uses local studio coordinates (e.g. `UpAxis::Y`, `Z`, or COLMAP `NegY`). If we rotated splats directly into raw ECEF axes, `SH_DEGREE_1..3` lobes (which live in tile-local coordinates) would point sideways at mid-latitudes!
   - Instead, each tile sets its 3D Tiles `transform` to `[east, up, -north, center_ecef]` (`det = +1`) at the tile's WGS84 `(lon, lat)` center, and `encode_splats_glb()` conjugates the ellipsoid quaternion into that tangent frame (`ecef_to_tile_yup_quat`). Thus `UpAxis::Y` remains locally upright anywhere on Earth and curves smoothly over wide areas.
4. **Why `REPLACE` LODs merge splats into 3D voxels instead of dropping points:**
   - Gaussian splats are **semi-transparent**; simply keeping 1 in 4 splats when zooming out makes roofs and walls look ghostly/riddled with holes (`--refine add`). In default `--refine replace` mode, [`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs) clusters child splats into adaptive 3D voxels weighted by `opacity * cbrt(volume)`, averages center/SH, merges optical transmittance `1 - Π(1 - α_i)`, and expands scale smoothly across cluster spread so coarse tiles fill silhouettes seamlessly.
5. **Performance & memory optimizations (recent pass):**
   - **Altitude cache in the spill record** ([`splats/spill.rs`](../crates/cesium-tiler-core/src/splats/spill.rs), [`splats/glb.rs`](../crates/cesium-tiler-core/src/splats/glb.rs)): `SplatTileRecord` now carries a cached WGS84 altitude (`alt: f64`) and the spill record grew from `84 + 12*sh_rest` to `92 + 12*sh_rest` bytes. [`encode_splat_tile_job`](../crates/cesium-tiler-core/src/splats/mod.rs) reads `s.alt` instead of calling `ecef_to_geodetic` per Gaussian, removing millions of Bowring conversions on large scenes.
   - **SH degree per LOD level** ([`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs)): coarse parents are encoded with `out_sh_deg - (leaf_z - z)` spherical-harmonics bands instead of the global `--sh-degree`, cutting coarse-tile payload size (~13 % measured on a 4.2 M-splat scene) with negligible visual impact.
   - **Parallel Pass 2 across shards** ([`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs)): the 64 ancestor-aligned spill shards are now encoded concurrently on the Rayon pool (instead of a sequential `for sp in &shard_paths` loop), with results merged sequentially to keep SQLite writes ordered; unnecessary `Vec` clones of splat tiles were removed.
   - **LTO release profile** ([`Cargo.toml`](../Cargo.toml)): `lto = "thin"` + `codegen-units = 1` in `[profile.release]`.
   - **Gzip level 9** ([`gzip_fast.rs`](../crates/cesium-tiler-core/src/gzip_fast.rs), `pointcloud.rs`, `splats/mod.rs`): `DEFAULT_GZIP_LEVEL` raised from 6 to 9 for smaller `.glb`/`.terrain` payloads.
   - **Selective gzip** ([`gzip_fast.rs`](../crates/cesium-tiler-core/src/gzip_fast.rs), `pointcloud/mod.rs`, `splats/pass2.rs`, `tiles3d/mod.rs`): `gzip_compress_if_beneficial` (256-byte minimum + real size gain) skips compression when it would enlarge the payload.
   - **Batched geoid lookup** ([`geoid.rs`](../crates/cesium-tiler-core/src/geoid.rs), `pointcloud/io.rs`, `splats/georef.rs`): `GeoidModel::undulation_batch` replaces per-splat Bowring/undulation calls.
   - **Partial sort / top-k** ([`splats/pass2.rs`](../crates/cesium-tiler-core/src/splats/pass2.rs), [`splats/lod.rs`](../crates/cesium-tiler-core/src/splats/lod.rs)): `select_nth_unstable_by` + `truncate` + final top-k sort instead of full sorting.
   - **Reduced atomic contention** ([`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs)): `global_idx.fetch_add` is batched once per input batch (Add mode) instead of once per Gaussian.
   - **Noise pruning** ([`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs), [`splats/georef.rs`](../crates/cesium-tiler-core/src/splats/georef.rs)): new `SplatConfig::min_importance` (default `0.0`) drops splats whose `opacity * cbrt(volume)` is below the threshold, reducing tile counts on noisy captures.
   - **Spill buffer reuse** ([`splats/mod.rs`](../crates/cesium-tiler-core/src/splats/mod.rs)): per-shard spill buffers are cleared and reused across batches instead of reallocated.
   - **Voxel-cluster HashMap reuse** ([`splats/lod.rs`](../crates/cesium-tiler-core/src/splats/lod.rs)): the 3-resolution voxel clustering loop now reuses a single `HashMap` (cleared per pass) instead of allocating a new one for each resolution.
   - **Non-regression tests**: added `min_importance_filters_low_importance_splats`, `voxel_cluster_respects_cap`, `gzip_compress_if_beneficial_skips_small_and_incompressible`, and `undulation_batch_matches_scalar` to lock in the optimization behavior.
   - **Not applicable / deferred**: rotation quantization is not applied because `KHR_gaussian_splatting:ROTATION` requires `VEC4 f32`; point-cloud has no voxel clustering stage to partial-sort; terrain GPU Phase 3 (workgroup tuning, GPU profiling) remains a future item; a GPU port is not justified below ~50–100 M splats/points.
   - **Measured impact** (release binary, `/usr/bin/time`): 4.24 M splats → 6.73 s / 1.48 GiB RAM / 51.07 MiB output; 17.1 M LiDAR points → 16.18 s / 0.93 GiB RAM. A GPU port is not justified below ~50–100 M splats/points.

---

### 6.3 Beginner's Guide to Photogrammetric Mesh Tiling ([`mesh/`](../crates/cesium-tiler-core/src/mesh/))

What is a **photogrammetric mesh**, and how will [`mesh/`](../crates/cesium-tiler-core/src/mesh/) convert a single huge textured 3D model into a streamable OGC 3D Tiles 1.1 pyramid?

1. **Input formats:** Wavefront `.obj` (+ `.mtl` + texture images) and glTF 2.0 (`.glb`/`.gltf`, including multi-primitive materials and `bufferView`/`data:` URI/external textures), both parsed into `ObjMesh` (`mesh/io.rs`, `mesh/gltf_io.rs`).
2. **Parsing (Increment 3A, done):** [`mesh/io.rs`](../crates/cesium-tiler-core/src/mesh/io.rs) reads `.obj`/`.mtl` line by line via [`BufRead`] so memory stays bounded for multi-gigabyte meshes. Vertices, UVs and normals are stored in flat arrays; polygonal faces are fan-triangulated at parse time; material references (`usemtl`) are resolved against the MTL file.
3. **Spatial subdivision (Increment 3B, done):** an adaptive octree (`mesh/octree.rs`) splits the mesh by triangle density (not a fixed grid), so dense city blocks get deeper subdivision than sparse terrain. Configurable via `OctreeConfig` (`max_triangles_per_node`, `max_depth`, `min_node_size`).
4. **Multi-LOD simplification (Increment 3C, done):** Fast Quadric Mesh Simplification (QEM) (`mesh/qem.rs`) reduces a tile to a target triangle count using per-vertex quadric error metrics and edge contraction. `simplify_lod_levels()` generates multiple LODs at configurable ratios.
5. **Per-tile sub-atlas re-baking (Increment 3D, done):** `mesh/atlas.rs` (`build_submesh_atlas()`, `pack_rects()`, `remap_mesh_uvs()`, `composite_atlas_rgba()`) packs only the materials used by each tile, crops each texture to the tile's `[0, 1]` UV bounding box, 2× downsamples coarse interior LOD textures, composites `RGBA8` pixels via GDAL (`read_image_rgba` / `read_image_rgba_from_bytes`), and encodes JPEG, WebP, or KTX2 directly into each `.glb`.
6. **Emission (Increment 3E, done):** [`mesh/glb.rs`](../crates/cesium-tiler-core/src/mesh/glb.rs) encodes an `ObjMesh` into a glTF 2.0 `.glb` with `POSITION`/`NORMAL`/`TEXCOORD_0`/indices, optional `KHR_mesh_quantization` and `EXT_meshopt_compression`. `tileset.json` emission with `refine: "REPLACE"` follows in Increment 3F.
7. **Geo-referencing (now wired):** `build-mesh` accepts `--origin LON,LAT,ALT` (places the local mesh on the WGS84 tangent plane, mirroring `build-splats`) and `--source-srs EPSG:XXXX` (reprojects already-projected vertices). Vertices are transformed to ECEF in place and tiles emit a `region` bounding volume (radians + meters) instead of a local `box`. See [`mesh/georef.rs`](../crates/cesium-tiler-core/src/mesh/georef.rs).
8. **Per-tile texture sub-atlas (wired end-to-end):** `--atlas` (with `--atlas-format jpeg|webp|ktx2`, `--atlas-quality`, `--atlas-max-size`) crops per-tile UV regions, downsamples interior LODs, composites RGBA pixels, and embeds the encoded texture in each `.glb`.
9. **Validation:** run [`recipes/validation/validate_unreal_unity.sh`](../recipes/validation/validate_unreal_unity.sh) to automatically verify `cesium-native` (Cesium for Unreal / Cesium for Unity) protocol invariants across `cesium-viewer` HTTP endpoints and `cesium-export` static outputs (`layer.json`, `tilemapresource.xml`, 3D Tiles 1.1 `region` volumes in radians/meters, and `.glb` v2 payloads). Both **Cesium for Unity (Unity 6)** and **Cesium for Unreal (UE 5.8)** have been validated end-to-end against `recipes/demos/air_gapped_kit.sh`; when testing in-editor, use georeferenced builds (ECEF vertices + `region` + `--vertical-datum wgs84`) so coordinates and up-axis match the engine.

| Unity 6 (`Cesium for Unity`) | Unreal Engine 5.8 (`Cesium for Unreal`) |
| :---: | :---: |
| ![Zero-ion air-gapped Paris scene rendered in Unity 6 with Cesium for Unity](images/unity_air_gapped_paris.png) | ![Zero-ion air-gapped Paris scene rendered in Unreal Engine 5.8 with Cesium for Unreal](images/unreal_air_gapped_paris.png) |

**Status:** Phase 3 (build-mesh) complete — Increments 3A–3F plus georeferencing (`--origin`/`--source-srs` -> ECEF + `region` BV), per-tile sub-atlas compositing (`--atlas`), multi-primitive glTF 2.0 material/texture import (`.glb`/`.gltf`), default multi-LOD QEM (`0.5`, `--no-qem` opt-out), and SQLite container output for octree nodes.

### Unified 3D Tiles 1.1 Terrain (`terrain_glb.rs`), Implicit Tiling (`implicit_tiling.rs`), and Strict `cesium-native` Validation

- **Why 3D Tiles 1.1 terrain ([`terrain_glb.rs`](../crates/cesium-tiler-core/src/terrain_glb.rs))?** Legacy `quantized-mesh-1.0` uses a separate TMS `.terrain` + `layer.json` stack, whereas 3D Tiles 1.1 unifies terrain into the same glTF 2.0 `.glb` + `tileset.json` model as buildings, LiDAR, and splats. `encode_terrain_glb()` reuses the exact GPU/CPU RTIN `ExtractedTileMesh`, projects vertices into each tile's local ENU glTF Y-up frame (`[east, up, -north]`) with normalized `u16` positions + `node.translation/scale`, emits `TEXCOORD_0` and decoded `NORMAL` vectors, and writes per-tile `ENU -> ECEF` `transform` matrices in `tileset.json`.
- **Why `implicitTiling` ([`implicit_tiling.rs`](../crates/cesium-tiler-core/src/implicit_tiling.rs))?** On national or regional pyramids, an explicit `tileset.json` must list every tile's `boundingVolume`, `transform`, and `content.uri`, growing to tens or hundreds of megabytes of JSON that clients must download and parse up front. OGC 3D Tiles 1.1 `implicitTiling` keeps `tileset.json` under 1 KiB by deriving child bounds mathematically from a quadtree root (`common_quadtree_ancestor()`) and encoding tile/content existence as **2-bit-per-node Morton-ordered bitstreams** inside a compact binary `subtrees/0.0.0.subtree` (`subt` v1 header, 8-byte aligned JSON + binary chunks). Supported across `build --terrain-format 3dtiles`, `build-pointcloud`, and `build-splats` via `--implicit-tiling`.
- **Strict `cesium-native` validation ([`validate.rs`](../script/audit_archives/src/validate.rs)):** Unreal Engine and Unity (`cesium-native`) enforce stricter glTF/3D Tiles invariants than browser CesiumJS. `audit-archives --strict-native` verifies `tileset.json`, `implicitTiling` `.subtree` headers, `bufferView`/`accessor` bounds, `EXT_mesh_features` ↔ `EXT_structural_metadata` consistency, `boundingVolume` containment, and `quantized-mesh-1.0` binary integrity.
- **GPU Instancing, CityGML & IFC ([`instancing.rs`](../crates/cesium-tiler-core/src/instancing.rs), [`citygml.rs`](../crates/cesium-tiler-core/src/citygml.rs), [`ifc/`](../crates/cesium-tiler-core/src/ifc/mod.rs), `semantic_glb.rs`):** `build-instances` shares a single prototype mesh per tile using `EXT_mesh_gpu_instancing` (`TRANSLATION`, `ROTATION`, `SCALE`) + `EXT_instance_features` with optional DEM draping; `build-citygml` parses CityGML XML (`roxmltree`) with GDAL SRS reprojection and emits semantic surfaces; `build-ifc` tokenizes ISO-10303-21 STEP files in pure Rust (`ifc/step.rs`), resolves hierarchical `IFCLOCALPLACEMENT` chains, and shares `semantic_glb.rs` for `EXT_mesh_features` + `EXT_structural_metadata` `.glb` packing. KTX2 texture encoding (`imagery/ktx2.rs`) supports explicit `UASTC` / `ETC1S`, mipmap toggling, `--zcmp`, and automatic multiple-of-4 dimension alignment for WebGL `glCompressedTexImage2D`.
- **Composition, Implicit Conversion, GeoPackage, SPZ Ingestion & Draco ([`combine.rs`](../crates/cesium-tiler-core/src/combine.rs), [`convert_tileset.rs`](../crates/cesium-tiler-core/src/convert_tileset.rs), [`gpkg.rs`](../crates/cesium-tiler-core/src/gpkg.rs), [`splats/spz.rs`](../crates/cesium-tiler-core/src/splats/spz.rs), [`draco_codec.rs`](../crates/cesium-tiler-core/src/draco_codec.rs)):**
  - **Combining heterogeneous scenes (`combine.rs`):** A city scene often comes from separate tools (buildings, trees, BIM pavilion). `combine-tilesets` merges their `tileset.json` indexes into one master `tileset.json` whose bounding box (`region`) covers the union of all children, and optionally converts a local `(lon, lat, height, yaw, pitch, roll, scale)` placement into a 4×4 matrix on the child node so a local model sits upright on the curved Earth.
  - **Converting `implicitTiling` back to explicit trees (`convert_tileset.rs`):** `implicitTiling` replaces huge `tileset.json` files with a compact binary bitmask (`.subtree`, 2 bits per tile telling the viewer whether a tile exists and has a `.glb`). Older engines cannot read `.subtree` bitmasks, so `convert-tileset` walks those bitmasks in memory and writes out a classic explicit `tileset.json` tree (pruning empty nodes).
  - **Reading multi-layer GeoPackages safely (`gpkg.rs`):** A `.gpkg` file is a SQLite database containing multiple GIS layers (e.g. `buildings` + `trees`). Because `cesium-tiler` already compiles its own `bundled` SQLite (`rusqlite`), loading GDAL's in-process SQLite/SpatiaLite driver on Linux can crash on duplicate `sqlite3_*` C symbols. `gpkg.rs` avoids that conflict completely by calling `ogrinfo`/`ogr2ogr` out-of-process to list layers (`--layer`) and export them as temporary FlatGeoBuf (`.fgb`) streams.
  - **Ingesting Niantic `.spz` splat scenes (`splats/spz.rs`):** Instead of only reading uncompressed `.ply` / `.splat` files, `read_spz()` decodes gzip-compressed or raw `NGSP` SPZ v2/v3 binaries (quantized 24-bit fixed-point coordinates, log scales, and compact quaternion rotations) straight into the same voxel-LOD tiler pipeline.
  - **Optional Draco mesh & point-cloud compression (`draco_codec.rs`, `pointcloud/glb.rs`):** When compiled with `--features draco`, `build-mesh --compression draco` and `build-pointcloud --compression draco` use the pure-Rust `draco-core` library (zero C++ toolchain needed). Because CesiumJS's `GltfDracoLoader` rejects `POINT_CLOUD` Draco payloads (`Unsupported draco mesh geometry type`), `encode_draco_pointcloud()` packs points into a `Mesh` (`TRIANGULAR_MESH`) with lightweight sequential dummy triangles covering `0..n` while keeping `mode: 0` (`POINTS`) and omitting `indices` in the glTF primitive.
  - **Extended LAS/LAZ attributes & SPZ precision guard (`pointcloud/`, `splats/mod.rs`):** `pointcloud/io.rs` extracts `return_number`, `number_of_returns`, `point_source_id`, `user_data`, and `gps_time` into 64-byte spill records and retains user-selected wildcard columns (`--attributes "*"`) in `EXT_structural_metadata`. In `build-splats`, `--max-tile-span-m` automatically raises `leaf_zoom` so every tile stays small enough for SPZ's 24-bit fixed-point coordinates to remain sub-millimeter.
  - **Silent-failure diagnostics & static serving (`audit_archives/src/validate.rs`, `cesium-export`):** `audit-archives` warns on `layer.json` missing `z=0` root tiles (`available[0]` empty), large `node.translation` (> 100 km) risking float32 jitter, and 1-mip KTX2 textures; `cesium-export` emits a `Caddyfile` alongside `.htaccess`/`nginx_*.conf` and ships `--serve` with CORS, `.terrain`/`.glb` MIME types, and `Content-Encoding: gzip`.

---

## 7. Streaming Orthoimagery Pyramid Engine ([imagery/mod.rs](../crates/cesium-tiler-core/src/imagery/mod.rs))

![Streaming Orthoimagery MBTiles 1.3 pipeline](images/08_imagery_pipeline.png)

```mermaid
flowchart TD
    SRC["Orthoimagery Inputs\nGeoTIFF / COG / JP2 (Flat or Nested)"] --> IDX["DirectZoneMosaic (Parallel Header Probe)\nMulti-CRS (LA93 + 6 Overseas UTM) + 2D Spatial Grid Index\nExact Per-File EPSG:4326 Footprint Pruning"]
    IDX --> RDR["MultiZoneDirectReader (up to 16 Threads)\nPer-Thread 12-Slot LRU Handle Cache (Zero VRT / Zero GDALProxyPool)\nOPJ_NUM_THREADS=0 + 1:1 Overview-Aware GDALDatasetRasterIO"]
    RDR --> RESAMP{"All Pixels Opaque?\n(~99% of Land)"}
    RESAMP -- "Yes" --> FAST["Fast Bilinear Path\n(Zero Divisions!)"]
    RESAMP -- "No (Coast / Edge)" --> PREMUL["Premultiplied-Alpha Bilinear\n+ Porter-Duff Src-Over Compositing"]
    FAST & PREMUL --> DOWN["8x8 Super-Tile -> Bottom-Up 2x2 Box Filter\n(Integer >> 2 Opaque Fast Path + Premul Alpha)\n+ Morton FIFO above z_st + O(1) .imagery_checkpoint.bin"]
    DOWN --> ENC["Rayon Native Encoder\nlibwebp dlopen (method=1) / GDAL /vsimem/ (JPEG, PNG)"]
    ENC --> MBT["Async SQLite Writer\nMBTiles 1.3 ROWID + 4 KiB Pages\n(~7.5% Overhead, -37% Disk vs WITHOUT ROWID)"]
```

- **Why `DirectZoneMosaic` instead of a 2-level GDAL VRT for imagery**: hierarchical VRTs route concurrent reads through GDAL's global `GDALProxyPoolDataset`, which suffers cross-thread eviction races with `gdal_JP2OpenJPEG` (`openjpeg2`) and generates bloated alphabetical chunk bounding boxes. Probing raster headers in parallel into a per-CRS 2D spatial grid (`DirectZoneMosaic`), opening only the 1–4 intersecting tiles directly inside a bounded per-thread 12-handle LRU cache (`OPJ_NUM_THREADS=0` set via `libc::setenv` because `gdal_JP2OpenJPEG` reads `getenv()` directly), decoding `.jp2` regions on GPU via optional `dlopen`'d `nvJPEG2000` (`nvjpeg2k.rs`, `≤ 4096×4096`) with 1:1 `GDALDatasetRasterIO` fallback (`win.min(dst_span)` for wavelet overviews), and encoding WebP directly via `dlopen`'d `libwebp` (`method = 1`, `WebPPictureImportRGBX`/`RGBA`, zero `/vsimem/` overhead) delivers **5×–9× faster sustained throughput** with zero proxy-pool crashes and exact empty-area pruning.
- **Imagery `--resume` is O(1), not O(N)**: `imagery_checkpoint.rs` snapshots the live Morton FIFO into `<work_dir>/.imagery_checkpoint.bin` (`IMCKPT01`, atomic tmp + rename) every 256 super-tiles or 15 s, **after** flushing pending MBTiles writes. On restart, `build-imagery_pyramid` restores `fifo`, `level_stats` and `next_idx` directly — no re-decode of cached z=14 tiles. Stale/mismatched checkpoints are ignored and fall back to the legacy MBTiles scan, so runs started with older binaries remain resumable (crucial when JPEG2000 crashes force repeated restarts).
- **Why standard ROWID + `page_size = 4096` for imagery MBTiles**: unlike tiny 600 B terrain meshes, `256×256` WebP tiles (`q = 80`) average **~10 KiB**. On `WITHOUT ROWID` with 16 KiB pages, B-tree cell overflow and Morton-order page splits produced ~71% container overhead (`54 MiB` for `31.6 MiB` of WebP). Switching imagery MBTiles to the standard MBTiles 1.3 ROWID table with `page_size = 4096` dropped container overhead to **~7.5%** (`34 MiB` for `31.6 MiB` of WebP — **37% smaller on disk!**) while guaranteeing 100% compatibility with QGIS, GDAL, Martin, and TileServer-GL.

---

## 8. Decoupled Executables (`cesium-tiler`, `cesium-export`, `cesium-viewer`, `cesium-ign-downloader`) & CI/CD

To keep the production tiling binary clean and allow zero-dependency deployment on bare web servers, the workspace builds **four independent binaries** (3 worldwide provider-agnostic core tools + 1 optional France/IGN downloader):
- **`cesium-tiler` (`crates/cesium-tiler`)**: core production CLI (`init`, `build`, `build3dtiles`, `build-imagery`, `build-vector`, `build-mapsforge`, `merge`, `inspect`, `repair-roots`, `generate-test-dem`, `info`) + hardware inspector & didactic `cesium-tiler.toml` generator ([config.rs](../crates/cesium-tiler/src/config.rs)). Zero HTTP/HTML code.
- **`cesium-export` (`crates/cesium-export`)**: standalone SQLite/MBTiles/TAR/SQL → static `{z}/{x}/{y}.{terrain|glb|webp|jpg|png|pbf}`, POSIX `.tar[.gz]`, MariaDB/PostGIS SQL dumps, or sharded **PMTiles v3** exporter with statically bundled SQLite (`rusqlite/bundled`) and pure-Rust `flate2` — **zero GDAL, zero system SQLite, zero `wgpu`, zero `libdeflate`**. Imagery supports `--service tms|wmts|xyz` and never transcodes the declared format. Geocoder archives (`format=cesium-geocoder`) export `geocoder.json` + `addresses.sqlite` and optionally PostGIS/MySQL dumps.
- **`cesium-viewer` (`crates/cesium-viewer`)**: standalone HTTP/1.1 Keep-Alive + `SqlitePool` test & CesiumJS visualization server ([server.rs](../crates/cesium-viewer/src/server.rs), **7,280 req/s**) serving terrain, multiple named 3D Tiles sources (`--tiles3d NAME=PATH`), multiple offline imagery/vector overlays (`--imagery NAME=PATH`), and offline address search/reverse geocoding (`--geocoder`) simultaneously with statically bundled SQLite — **zero GDAL, zero system SQLite, zero `wgpu`**. The embedded UI is [viewer.html](../crates/cesium-viewer/src/viewer.html) (included via `include_str!`).
- **`cesium-ign-downloader` (`crates/cesium-ign-downloader`)**: optional **France / IGN Geoplateforme** companion downloader (`xml.rs`, `api.rs`, `pipeline.rs`, `interactive.rs`, `main.rs`) using the official Atom `gpf_dl` API, 7-day volume cache, anti-429 `aria2c` / `curl` downloads, async `7z` extraction + `--flatten`, parallel ASCII DEM → GeoTIFF conversion, and atomic `.download-session.json` resume — **zero external shared libraries beyond libc**.
- **CI/CD ([`.github/workflows/`](../.github/workflows/))**: `ci.yml` runs `fmt`, `clippy -D warnings`, and default + `--no-default-features` tests across Linux x86_64/ARM64, macOS ARM64, and Windows x86_64; `docs.yml` publishes `cargo doc` HTML API docs to GitHub Pages; `release.yml` packages all 3 binaries across 6 platforms + `SHA256SUMS.txt` on every `v*` tag.

---

## 9. Source Code Map

```text
cesiumjs-gdal-gpu-tiler/
├── Cargo.toml                         # Rust workspace
├── README.md                          # Overview, Quick Start & Complete Parameter Reference
├── .github/workflows/
│   ├── ci.yml                         # CI: fmt, clippy, tests across Linux/macOS/Windows
│   ├── docs.yml                       # CD: Rustdoc HTML API documentation -> GitHub Pages
│   └── release.yml                    # CD: 6-platform release binaries + SHA256SUMS.txt
├── docs/
│   ├── USER_GUIDE.md                  # User guide, cesium-tiler.toml, Rust/HTTP/CesiumJS APIs, Nginx/Apache
│   ├── DEVELOPER_GUIDE.md             # This guide (algorithms, 4 WGSL shaders, Mermaid & PNG diagrams)
│   ├── DATA_CATALOG.md                # Supported GIS formats, geoids, VectorFieldMap, SQLite/MBTiles schemas
│   ├── generate_doc_diagrams.py       # Python generator for the 10 architecture PNGs
│   └── images/                        # 10 high-resolution English pedagogical PNG diagrams + viewer screenshots
└── crates/
    ├── cesium-tiler-core/             # Provider-agnostic reusable core library
    │   ├── build.rs                   # Cross-platform libdeflate linker (Linux/macOS/Windows)
    │   ├── shaders/                   # 4 WGSL compute shaders
    │   │   ├── features_d2.wgsl       # Pass 1: 8-dir 2nd-order filter + 0.5*E guard + 3x3 NMS
    │   │   ├── rtin_propagate.wgsl    # Pass 2: 12-level bottom-up RTIN in 16.5 KiB shared memory
    │   │   ├── rtin_extract.wgsl      # Pass 3: 28-bit BFS + prefix-sum + quant + ECEF oct-normals
    │   │   └── pyramid_reduce.wgsl    # Pass 4: 100% VRAM 2x2 decimation + 8-neighbor e_res
    │   ├── src/
    │   │   ├── lib.rs                 # Public API + cesium_tiler_core::prelude::*
    │   │   ├── tiling.rs              # Geodetic TMS (2×1), GeoBounds, z_max
    │   │   ├── ellipsoid.rs           # WGS84 ECEF, ENU->ECEF, oct-encoding, bounding sphere, HOP
    │   │   ├── flatten_poly.rs        # Multi-zone file + inline CLI zone terrain flattening & cosine blend
    │   │   ├── geoid.rs               # 3-tier WGS84 geoid (external GDAL/PROJ + offline fallback)
    │   │   ├── vrt.rs                 # Multi-CRS, flat-dir, -addalpha & multi-res VRT builder
    │   │   ├── gdal_io.rs             # GDAL 3.8–3.13+ FFI, MultiZoneDemReader, 64x64 PROJ grid
    │   │   ├── gpkg.rs                # Multi-layer GeoPackage (.gpkg) discovery & safe FlatGeoBuf export
    │   │   ├── watermask_vec.rs       # SpatialWaterIndex (0.02°) + active-edge scanline O(E+active)
    │   │   ├── gzip_fast.rs           # Thread-local libdeflate FFI + flate2 fallback
    │   │   ├── progress.rs            # Single-line TTY progress + resume-aware ETA
    │   │   ├── rtin_cpu.rs            # Bit-exact CPU reference oracle (--cpu-only & GPU tests)
    │   │   ├── gpu.rs                 # wgpu context + double-buffered GpuBatchPool
    │   │   ├── quantized_mesh.rs      # .terrain binary encoder/decoder (ext 1, 2, 4)
    │   │   ├── terrain_glb.rs         # Unified 3D Tiles 1.1 terrain .glb + tileset.json encoder
    │   │   ├── implicit_tiling.rs     # OGC 3D Tiles 1.1 QUADTREE/OCTREE .subtree binary encoder
    │   │   ├── meshopt_codec.rs       # MeshCompression enum + EXT_meshopt_compression v0/v1 codecs
    │   │   ├── draco_codec.rs         # Optional pure-Rust KHR_draco_mesh_compression (--features draco)
    │   │   ├── tiles3d_fast_io.rs     # Zero-copy WKB/FlatGeoBuf streaming geometry reader
    │   │   ├── mnh/                   # Canopy Height Model (MNH): 64-shard spill, scanline rasterizer, QM/TerrainRGB
    │   │   │   ├── mod.rs             # Macro-cell sub-pyramid, RTIN/PNG encoding, LayerJson/MBTiles sink
    │   │   │   ├── raster.rs          # Polygon scanline fill (69×69 halo & 256×256) + 2×2 downsampling
    │   │   │   └── tests.rs           # Unit + end-to-end MNH tests
    │   │   ├── tiles3d/               # OGC 3D Tiles 1.1 + draping + quantization + EXT_meshopt_compression
    │   │   │   ├── mod.rs             # Macro-cell streaming, VectorFieldMap, Tiles3dConfig
    │   │   │   ├── ingest.rs          # OGR feature parsing & LOD filtering
    │   │   │   ├── dem.rs             # DEM / quantized-mesh height sampler for terrain draping
    │   │   │   ├── drape_mesh.rs      # 2.5D terrain-conforming Constrained Delaunay Triangulation (CDT: Fibonacci + second-order curvature d²z + spade)
    │   │   │   ├── mesh.rs            # Earcut & 2.5D sloped meshing, skirts, glTF/GLB encoder & extensions
    │   │   │   └── tests.rs           # Unit tests (earcut, quantization, meshopt, WebP/KTX2)
    │   │   ├── imagery/               # Streaming WebP/JPEG/PNG orthoimagery & roof texture encoders
    │   │   │   ├── mod.rs             # Mosaic indexing, reader pool, pyramid loop
    │   │   │   ├── codec.rs           # GDAL / libwebp encoders & sub-tile decoders
    │   │   │   ├── ktx2.rs            # DrapeTextureFormat, Ktx2Options (UASTC/ETC1S, mipmaps, mult-of-4)
    │   │   │   ├── reader.rs          # MultiZoneDirectReader LRU cache
    │   │   │   └── sink.rs            # MBTiles 1.3 ROWID / Dir writer
    │   │   ├── semantic_glb.rs        # Shared EXT_mesh_features + EXT_structural_metadata GLB builder
    │   │   ├── instancing.rs          # EXT_mesh_gpu_instancing + EXT_instance_features (build-instances)
    │   │   ├── citygml.rs             # CityGML 2.0/3.0 LoD2/LoD3 parser + SRS reprojection (build-citygml)
    │   │   ├── ifc/                   # Pure-Rust ISO-10303-21 STEP BIM ingestion (build-ifc)
    │   │   │   ├── mod.rs             # Placement resolver, SweptSolid/Brep triangulator, 3D Tiles emitter
    │   │   │   └── step.rs            # STEP lexical tokenizer & Mat4 helpers
    │   │   ├── combine.rs             # Heterogeneous 3D Tiles 1.1 composer (combine-tilesets)
    │   │   ├── convert_tileset.rs     # implicitTiling (.subtree) -> explicit tileset.json (convert-tileset)
    │   │   ├── temporal.rs            # Multi-epoch 3D Tiles 1.1 temporal linker (build-temporal)
    │   │   ├── voxels.rs              # 3DTILES_content_voxels octree encoder (build-voxels)
    │   │   ├── mesh/                  # Photogrammetric .obj/.glb -> octree + QEM + sub-atlas + Draco (build-mesh)
    │   │   ├── nvjpeg2k.rs            # Optional runtime dlopen NVIDIA nvJPEG2000 GPU decoder
    │   │   ├── pointcloud/            # .las/.laz/.copc.laz/.e57 -> OGC 3D Tiles 1.1 (.glb POINTS + meshopt)
    │   │   ├── splats/                # 3D Gaussian Splatting (.ply/.splat/.spz -> KHR_gaussian_splatting)
    │   │   │   ├── mod.rs             # Orchestrator, SplatConfig, SplatStats & Pass 1/Pass 2 flow
    │   │   │   ├── math.rs            # UpAxis, sigmoid, Bowring ECEF, ENU<->glTF Y-up quaternions
    │   │   │   ├── ply.rs             # Streaming binary/ASCII 3DGS .ply parser (SH 0..3)
    │   │   │   ├── spz.rs             # Niantic SPZ v2/v3 (NGSP) reader/writer for KHR_gaussian_splatting_compression_spz_2
    │   │   │   ├── io.rs              # Format dispatch, file discovery, Antimatter15 .splat & Niantic .spz streaming
    │   │   │   ├── georef.rs          # --origin ENU placement & GDAL/PROJ georeferenced mapper
    │   │   │   ├── spill.rs           # Bounded-RAM 64-shard binary out-of-core spill I/O
    │   │   │   ├── lod.rs             # 3D voxel clustering (REPLACE) & tileset.json tree builder
    │   │   │   ├── glb.rs             # Binary glTF 2.0 encoder (SCALE, ROTATION, OPACITY, SH_DEGREE_*)
    │   │   │   └── tests.rs           # Quaternion roundtrip, PLY/.splat/.spz decoding & LOD integration tests
    │   │   ├── vector_pyramid/        # Mapbox GL Style v8 -> WebP/PNG/MVT pyramid builder
    │   │   ├── mvt.rs                 # Pure-Rust Mapbox Vector Tile v2.1 encoder
    │   │   ├── mapsforge.rs           # Native parallel MapsForge v3 (.map) writer for Locus Map
    │   │   ├── merge.rs               # Multi-delivery border tile merger + overview rebuilder
    │   │   ├── imagery_checkpoint.rs  # Atomic .imagery_checkpoint.bin (O(1) Morton FIFO resume)
    │   │   ├── storage.rs             # Dir/SQLite (16 KiB WAL batched sorted), AvailableTracker, repair
    │   │   ├── checkpoint.rs          # Atomic .tin_checkpoint.bin serialization
    │   │   └── pyramid.rs             # Morton orchestrator + MultiZone reader pool + Ctrl-C handler
    │   └── tests/
    │       └── phase0_validation.rs   # GPU/CPU parity, micro-noise guard, WGS84, Ext 4, SQLite, resume
    ├── cesium-osm/                    # Pure-Rust multi-pass streaming .osm.pbf reader (shared)
    ├── cesium-tiler/                  # Production CLI binary (NO HTTP server)
    │   └── src/
    │       ├── main.rs                # init, build, build3dtiles, build-imagery, build-vector, build-mapsforge, build-mesh, build-pointcloud, build-splats, build-voxels, build-temporal, build-instances, build-citygml, build-ifc, combine-tilesets, convert-tileset, merge, inspect, info
    │       └── config.rs              # Hardware inspector, interactive wizard, didactic cesium-tiler.toml
    ├── cesium-export/                 # Standalone zero-dep static / TAR / SQL / PMTiles v3 exporter
    │   └── src/
    │       ├── main.rs                # CLI & container detection
    │       ├── pmtiles.rs             # PMTiles v3 Hilbert writer
    │       └── sharding.rs            # tile_column % N sharding + .shards.json manifest
    ├── cesium-viewer/                 # Standalone zero-dep HTTP/1.1 test & CesiumJS viewer
    │   └── src/
    │       ├── main.rs                # CLI (--tiles3d NAME=PATH, --imagery, --geocoder) + [server] loader
    │       ├── server.rs              # Keep-Alive server + SqlitePool + /tiles, /tiles3d, /imagery, /api/geocode
    │       └── viewer.html            # Embedded CesiumJS UI (include_str!)
    └── cesium-ign-downloader/         # Optional France/IGN Geoplateforme Atom downloader & --pipeline orchestrator
        └── src/
            ├── main.rs                # CLI + interactive/batch orchestration + async post-processing
            ├── xml.rs                 # Zero-dependency RFC 4287 Atom / gpf_dl XML parser
            ├── api.rs                 # Rate-limited curl API client, facets, 6 categories, 7d volume cache
            ├── pipeline.rs            # aria2c/curl download, 7z extract, --flatten, parallel DEM GeoTIFF
            └── interactive.rs         # Category/zone/facet/layer interactive menus
```

---

### Canopy Height Model (CHM / MNH) Pipeline ([`mnh/`](../crates/cesium-tiler-core/src/mnh/))

A **Canopy Height Model (CHM / MNH — Modèle Numérique de Hauteur)** stores **height above ground** (`0.0 m` on bare ground, `h_veg` inside vegetation polygons) rather than absolute elevation above the ellipsoid. Why? Storing relative canopy height separately lets applications combine it with any **Digital Terrain Model (DTM / MNT)** or compute line-of-sight clearance directly. `build_mnh_pyramid()` streams **OGR** (OpenGIS Simple Features) vector inputs once into 64 hash-partitioned spill files keyed by `macro_zoom = z_max - 4`, rasterizes each active macro-cell in parallel (`69×69` **RTIN** halos for `quantized-mesh-1.0` or `256×256` grids for `TerrainRGB` / `Terrarium`, with optional **VP8L** bit-exact lossless **WebP** for ~20× smaller archives than triangulated vertical cliffs), reduces bottom-up to `z_min`, and writes `layer.json` or **MBTiles** metadata.

### 2.5D Terrain-Conforming Surface Draping ([`tiles3d/drape_mesh.rs`](../crates/cesium-tiler-core/src/tiles3d/drape_mesh.rs))

Why does `--drape-step` exist? A building footprint (~10 m wide) sits on nearly flat ground, so extruding a flat prism from its centroid **Digital Elevation Model (DEM)** height works well. A forest polygon, however, can span 500 m across a steep valley: extruding it at a single centroid height makes the downhill side float hundreds of meters in the air. When `--drape-step` is enabled and a polygon's DEM relief exceeds `--drape-max-dz` (default `2.0 m`), `build_draped_surface()` subdivides long boundary edges, fills the interior with a metric-isotropic **Fibonacci** low-discrepancy point lattice, prunes points on locally planar slopes using second-order vertical curvature (`|d²z| < --drape-curvature`), triangulates boundary constraints + holes + interior points with `spade` **Constrained Delaunay Triangulation (CDT)**, and extrudes indexed sloped roofs with trapezoidal side walls in [`tiles3d/mesh.rs`](../crates/cesium-tiler-core/src/tiles3d/mesh.rs). Flat polygons skip CDT completely (`0` extra bytes).

---

## 10. Testing & Contributing

```bash
# Full test suite (unit + GPU/CPU integration tests)
cargo test --workspace -- --test-threads=1

# Verify pure-Rust flate2 fallback (without libdeflate)
cargo test -p cesium-tiler-core --no-default-features --lib

# Pre-commit checks
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Generate & open browsable HTML API docs (Javadoc equivalent)
cargo doc --workspace --no-deps --document-private-items --open
```

- **Changing any GPU algorithm**: update the CPU reference in [rtin_cpu.rs](../crates/cesium-tiler-core/src/rtin_cpu.rs) first, port identically to `.wgsl`, and verify bit-exact parity via `gpu_vs_cpu_bit_exact_parity_and_vram_reduce`.
- **Adding a new storage backend (e.g. PMTiles, S3)**: implement the 4-method `TileSink` trait in [storage.rs](../crates/cesium-tiler-core/src/storage.rs).
- **Debugging a tile**: `cesium-tiler inspect archive.sqlite --tile 14/16597/12639` or `RUST_LOG=cesium_tiler_core=debug`.

### Beginner's Maintenance Cheatsheet ("Where Do I Edit?")

| If you want to change… | Open this file |
|---|---|
| A CLI flag or subcommand | `crates/cesium-tiler/src/main.rs` (or `crates/cesium-export/src/main.rs`, `crates/cesium-viewer/src/main.rs`) |
| `cesium-tiler.toml` defaults or `init` wizard | `crates/cesium-tiler/src/config.rs` |
| Terrain mesh error, borders, or `.terrain` binary bytes | `crates/cesium-tiler-core/src/rtin_cpu.rs`, `shaders/*.wgsl`, `quantized_mesh.rs` |
| 3D polygon terrain flattening (`--flatten-polygon` multi-zone, `--flatten-zone` single inline CLI zone, per-feature `blend_m`) | `crates/cesium-tiler-core/src/flatten_poly.rs` |
| LiDAR point cloud 3D Tiles (`build-pointcloud`) & meshopt | `crates/cesium-tiler-core/src/pointcloud/{mod.rs, glb.rs}`, `meshopt_codec.rs` |
| 3D Gaussian Splatting (`build-splats`, `.ply`/`.splat`/`.spz`) | `crates/cesium-tiler-core/src/splats/{mod.rs, io.rs, spz.rs, glb.rs, math.rs, lod.rs}` |
| Photogrammetric meshes (`build-mesh`, QEM, sub-atlas, Draco) | `crates/cesium-tiler-core/src/mesh/`, `draco_codec.rs` |
| Composition (`combine-tilesets`) & implicit conversion (`convert-tileset`) | `crates/cesium-tiler-core/src/combine.rs`, `convert_tileset.rs`, `implicit_tiling.rs` |
| GeoPackage (`.gpkg`) multi-layer ingestion | `crates/cesium-tiler-core/src/gpkg.rs` |
| BIM / CityGML / GPU Instancing / Voxels / Temporal | `crates/cesium-tiler-core/src/{citygml.rs, ifc/, instancing.rs, voxels.rs, temporal.rs, semantic_glb.rs}` |
| 3D building extrusion, roofs, quantization & `meshopt` | `crates/cesium-tiler-core/src/tiles3d/{mod.rs, mesh.rs}`, `meshopt_codec.rs` |
| Orthoimagery & 3D roof drape formats (`jpeg`/`webp`/`ktx2`) | `crates/cesium-tiler-core/src/imagery/{mod.rs, codec.rs}`, `nvjpeg2k.rs` |
| `.osm.pbf` parsing or tag filtering | `crates/cesium-osm/src/lib.rs`, `filter.rs`, `decode.rs` |
| Locus Map `.map` (MapsForge v3) output | `crates/cesium-tiler-core/src/mapsforge.rs` |
| PMTiles v3 export, `.shards.json` & `--unpack-meta-json` | `crates/cesium-export/src/pmtiles.rs`, `sharding.rs` |
| Embedded 3D CesiumJS web UI | `crates/cesium-viewer/src/viewer.html` + `server.rs` |
