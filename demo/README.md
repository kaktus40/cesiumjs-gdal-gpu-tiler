# GitHub Pages live demo

Static, zero-backend CesiumJS demo published at
<https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/demo/> by
`.github/workflows/docs.yml`.

`demo/index.html` is a **generated copy** of [`viewer/index.html`](../viewer/README.md) (the viewer
source, manifest format and query-string options are documented there); edit `viewer/index.html`,
then rerun `recipes/build_pages_demo.sh`. `demo/layers.json` is the manifest of this demo.

Paris Seine / Trocadero / Eiffel Tower window
(`2.2810..2.2970E, 48.8525..48.8660N`):

| Layer | Content | Size |
|---|---|---:|
| Terrain | `quantized-mesh-1.0` z0..8 (`data/terrain_mnt`) | 180 KiB |
| Imagery | IGN ORTHO HR 15 cm WebP subset z10..17 (`data/imagery_hr`) | ~2.3 MiB |
| Buildings | IGN BD TOPO `batiment` 3D Tiles 1.1, meshopt, z<=17 (`data/buildings`) | ~2.4 MiB |
| Point cloud | IGN LiDAR HD RGB, full leaves z<=16 (`data/lidar`) | ~16 MiB |
| Splats | SPZ2 Gaussian splats, full leaves z<=16 (`data/splats`) | ~44 MiB |
| Tower splats | Dedicated Eiffel Tower SPZ2 splats, z<=17 (`data/tower_splats`) | ~15 MiB |

Toggle layers in the viewer panel: Buildings / LiDAR HD RGB / Splats SPZ2 /
Eiffel Tower splats (SPZ2). The LiDAR and splat layers overlap on purpose so
you can compare the raw point cloud against the SPZ-compressed splat
rendering of the same area.

Regenerate everything with [`recipes/build_pages_demo.sh`](../recipes/build_pages_demo.sh)
(requires the `run.sh` sample archives plus the D075 ORTHO HR mbtiles and the BD TOPO
`batiment` layer; both are produced by `recipes/terrain/build_pmtiles_dept_demo.sh`).
The recipe also downloads the adjacent IGN LiDAR HD tile `LHD_0648-6863` from the
Geoplateforme when it is not cached locally (see below).

The buildings are the real IGN BD TOPO volumes (official footprint, heights and roof
shapes) clipped to the demo window — not generic extruded footprints. The four solid
BD TOPO volumes of the Eiffel Tower itself are excluded from this layer: the tower
is rendered instead by the dedicated `Eiffel Tower splats (SPZ2)` layer, a dense SPZ2
splat built from the LiDAR returns of the adjacent tile on the tower footprint
(step-2 decimation, `leaf-zoom 17`), which reconstructs the lattice far better than a
flat solid mass. Keeping both would double-render the tower.

Why a dedicated tower layer: the LiDAR tile behind the general point cloud / splats
archives (`LHD_0647-6863`, Lambert-93 647000..648000 E) stops about 230 m west of the
Eiffel Tower (648235 E), so those archives contain no tower returns at all. The
adjacent tile `LHD_0648-6863` (648000..649000 E) covers the tower; the recipe
colorizes it with the IGN ortho (true RGB, like the 0647 tile) and crops the tower
footprint for the splat build.

Serve locally: `python3 -m http.server 8099 --directory demo`, then open
<http://localhost:8099/>.
