# GitHub Pages live demo

Static, zero-backend CesiumJS demo published at
<https://kaktus40.github.io/cesiumjs-gdal-gpu-tiler/demo/> by
`.github/workflows/docs.yml`.

| File | Role |
|---|---|
| `index.html` | The static viewer (copy of `viewer/index.html`). |
| `layers.json` | Manifest: quantized-mesh terrain (`data/terrain_mnt`, z0..8), static WebP imagery (`data/imagery`, z0..8), OSM buildings (`data/buildings`). |
| `data/` | Lightweight `cesium-export --gunzip` output of the `ign_full_pipeline` sample (~400 KiB total). |

Regenerate or extend (LiDAR point cloud + SPZ2 splats) with:

```bash
./recipes/build_pages_demo.sh           # lightweight layers
WITH_HEAVY=1 ./recipes/build_pages_demo.sh  # + LiDAR/splats (git-ignored, ~60 MiB)
```

Serve locally: `python3 -m http.server 8099 --directory demo`, then open
<http://localhost:8099/>.
