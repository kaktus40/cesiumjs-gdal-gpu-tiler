# Static Multi-Layer Viewer (`viewer/index.html`)

A single self-contained HTML page that displays everything `cesium-export` can write to a static
directory: `quantized-mesh-1.0` terrain, TMS/XYZ orthoimagery, transparent draped overlays, and
OGC 3D Tiles 1.1 buildings, LiDAR point clouds, and 3D Gaussian Splats. It has **no build step and
no backend**, so it runs unchanged on GitHub Pages, Apache, Nginx, S3/R2 or any static file server.
CesiumJS itself is loaded from the Cesium CDN, so the page needs network access the first time it is
opened.

![Static viewer showing IGN LiDAR HD + ORTHO HR + 0.50 m terrain](../docs/images/viewer_ign_lidar_rgb_paris.png)

> **Source of truth.** This directory holds the viewer source. `recipes/build_pages_demo.sh` copies
> `viewer/index.html` to `demo/index.html` (the live GitHub Pages demo, see [`demo/README.md`](../demo/README.md)),
> so edit the page here and never in `demo/`.

## Files

| File | Role |
|---|---|
| `index.html` | The viewer. Reads its configuration from a manifest (below) and/or query-string parameters. |
| `layers.json` | Default manifest served when the page is opened without arguments. Ships empty on purpose. |
| `layers.example.json` | Fully documented manifest covering terrain, imagery, overlays, and the three 3D Tiles kinds. |

`viewer/data/` is not committed (it is listed in `.gitignore`): it is where you export the tiles you
want to preview locally.

## Quick start

1. **Export static tiles.** Export each layer of your pyramid into its own directory, using
   `--gunzip`:

   ```bash
   ./target/release/cesium-export -i ./output/terrain.sqlite        -o ./viewer/data/terrain_mnt --gunzip
   ./target/release/cesium-export -i ./output/imagery.mbtiles       -o ./viewer/data/ortho       --gunzip
   ./target/release/cesium-export -i ./output/buildings_3dtiles.sqlite -o ./viewer/data/buildings --gunzip
   ```

   > **Why `--gunzip` matters.** `cesium-export` keeps the tiles gzip-compressed by default, which is
   > ideal for Apache/Nginx because they can send `Content-Encoding: gzip`. A simple static server
   > such as `python3 -m http.server` does **not** add that header, so CesiumJS would receive gzip
   > bytes it cannot parse and the globe stays empty. Either export with `--gunzip`, or configure
   > your server to add `Content-Encoding: gzip` for `.terrain`, `.glb`, `.json`, and `.pbf` files.

2. **Describe the layers.** Copy the example manifest and point the URLs at your exports:

   ```bash
   cp viewer/layers.example.json viewer/layers.json
   # edit viewer/layers.json
   ```

3. **Serve the folder and open the page.** Any static server works; the page and the exports must be
   reachable over HTTP (a `file://` URL cannot fetch the manifest or the tiles):

   ```bash
   python3 -m http.server 8099 --directory viewer
   # then open http://localhost:8099/index.html
   ```

## Manifest format (`layers.json`)

All URLs are resolved relative to `viewer/index.html`.

| Key | Type | Meaning |
|---|---|---|
| `title` | string | Shown in the viewer header. |
| `defaultImagery` | string | Base imagery selected on load: an `online.*` key (`ign_ortho`, `ign_plan`, `eox_s2`, `esri`, `osm`) or `static:<index>`. Ignored when `imagery` is non-empty (the first static layer is used). |
| `camera` | object | Initial view: `lon`, `lat` (degrees, WGS84) and `height` (meters above the ellipsoid), plus optional `heading` (degrees clockwise from north) and `pitch` (degrees, negative looks down). |
| `terrain` | object | `{ "url": "<dir-or-pmtiles>", "geoidOffsetMeters": 0 }` pointing to a `cesium-export` terrain directory (`layer.json`), `.pmtiles`, or `.shards.json` (streamed via `cesium-pmtiles@0.6.2` with `persistentCache: true`). |
| `imagery` | array | Static pyramids: `name`, `url` (directory template, `.pmtiles`, `.shards.json`, or `.cog.tif`), optional `kind` (`"cog"` / `"mvt"`), `demRender` (`"hillshade"` \| `"colormap"` \| `"slope"` \| `"aspect"` \| `"contour"`, or `{ mode, ... }`), `bandMath` (`"ndvi"` \| `"ndwi"` \| `"ndbi"`, or `{ preset, ... }`), `geoidOffsetMeters`, `scheme` (`tms` default, or `xyz`), `ext` (`webp` default), `projection` (`EPSG:4326` selects the geodetic grid, anything else Web Mercator), `minzoom`, `maxzoom`, `bounds` (`[west, south, east, north]`, degrees), `credit`. |
| `overlays` | array | Same fields as `imagery`, plus `opacity` (`0..1`, default `0.85`). Set `kind: "mvt"` with a `.pmtiles` URL and optional `style` object to stream MVT vector tiles with `pickFeatures()` click inspection. |
| `tilesets` | array | 3D Tiles layers: `name`, `url` (to `tileset.json`, `.pmtiles`, or `.shards.json` via `installPMTilesResourceHook`), `kind`, and optional `styleUrl` (a `Cesium3DTileStyle` JSON, only for `kind: "buildings"`). |

`kind` selects how the tileset is registered with CesiumJS:

| `kind` | Expected content | Extra behavior |
|---|---|---|
| `buildings` *(default)* | `EXT_mesh_features` / `EXT_structural_metadata` `.glb` buildings | Feature picking (click a building to list its attributes) and `styleUrl`. |
| `pointcloud` | `.glb` `POINTS` LiDAR tiles | Point size, color-by-class, and Eye-Dome Lighting controls. |
| `splats` | `KHR_gaussian_splatting` tiles | Native CesiumJS `1.139+` splat rendering. |

## Query-string overrides

Parameters take precedence over the manifest, so you can preview a fresh export without editing it:

| Parameter | Effect |
|---|---|
| `?manifest=<url>` | Load a different manifest (default `./layers.json`). |
| `?terrain=<dir>` / `?tiles=<dir>` | Use a terrain directory instead of the manifest one. |
| `?imagery=<dir>` | Prepend a static imagery layer. |
| `?buildings=`, `?pointcloud=`, `?splats=` | Prepend a 3D Tiles layer of that kind (each takes a `tileset.json` URL). |

Example — preview a fresh export without touching `layers.json`:

```text
http://localhost:8099/index.html?terrain=./data/terrain_mnt&splats=./data/splats/tileset.json
```

## Good to know

- **Terrain should match the 3D Tiles vertical datum.** `build3dtiles --vertical-datum wgs84` (the
  default) builds for WGS84 terrain; a `preserve` pyramid sits at the source datum and will float or
  sink on a WGS84 terrain.
- **`octvertexnormals` enables globe lighting.** The viewer mirrors `layer.json`: terrain exported
  with normals gets sun lighting, terrain without keeps flat shading.
- **`viewer/index.html` and `crates/cesium-viewer/src/viewer.html` are separate files.** The embedded
  viewer of the `cesium-viewer` test server and this static page share the same layer types; keep
  both in sync when adding a new layer kind.
