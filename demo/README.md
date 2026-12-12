# GitHub Pages live demo

Static, zero-backend CesiumJS demo published at
<https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/demo/> by
`.github/workflows/docs.yml`.

Paris Seine / Trocadero / Eiffel Tower window
(`2.2810..2.2970E, 48.8525..48.8660N`):

| Layer | Content | Size |
|---|---|---:|
| Terrain | `quantized-mesh-1.0` z0..8 (`data/terrain_mnt`) | 180 KiB |
| Imagery | IGN ORTHO HR 15 cm WebP subset z10..17 (`data/imagery_hr`) | ~2.3 MiB |
| Buildings | IGN BD TOPO `batiment` 3D Tiles 1.1, meshopt, z<=17 (`data/buildings`) | ~2.4 MiB |
| Point cloud | IGN LiDAR HD RGB, pruned z<=15 (`data/lidar`) | ~3.5 MiB |
| Splats | SPZ2 Gaussian splats, pruned z<=15 (`data/splats`) | ~8.9 MiB |

Toggle layers in the viewer panel: Buildings / LiDAR HD RGB / Splats SPZ2.
The LiDAR and splat layers overlap on purpose so you can compare the raw
point cloud against the SPZ-compressed splat rendering of the same area.

Regenerate everything with [`recipes/build_pages_demo.sh`](../recipes/build_pages_demo.sh)
(requires the `run.sh` sample archives plus the D075 ORTHO HR mbtiles and the BD TOPO
`batiment` layer; both are produced by `recipes/terrain/build_pmtiles_dept_demo.sh`).

The buildings are the real IGN BD TOPO volumes (official footprint, heights and roof
shapes, including the Eiffel Tower `Tour, donjon` features) clipped to the demo window
— not generic extruded footprints. They are displayed as solid masses: BD TOPO provides
no facade/roof textures, so the tower appears as its BD TOPO volume rather than a
textured lattice model.

Serve locally: `python3 -m http.server 8099 --directory demo`, then open
<http://localhost:8099/>.
