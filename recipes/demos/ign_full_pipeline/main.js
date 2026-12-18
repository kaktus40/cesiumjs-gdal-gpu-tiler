// `cesium-pmtiles` only ships ESM bundles (there is no `*.umd.js` build), so this file is
// loaded as `type="module"`. The package version is pinned: v1.136+ of CesiumJS is required
// to render the `KHR_gaussian_splatting` tiles produced by `cesium-tiler build-splats`.
import {
  ShardedPMTilesSource,
  PMTilesTerrainProvider,
  PMTilesImageryProvider,
} from "https://cdn.jsdelivr.net/npm/cesium-pmtiles@0.5.1/dist/index.js";

const baseUrl = window.location.origin + "/pm";

Cesium.Ion.defaultAccessToken = undefined;

// `infoBox: false` also removes a harmless console warning: Cesium's InfoBox embeds a
// sandboxed `about:blank` iframe without `allow-scripts`, so Chrome reports
// "Blocked script execution in 'about:blank'..." on load.
const viewer = new Cesium.Viewer("cesiumContainer", {
  terrainProvider: new Cesium.EllipsoidTerrainProvider(),
  baseLayer: false,
  baseLayerPicker: false,
  geocoder: false,
  homeButton: true,
  sceneModePicker: true,
  navigationHelpButton: false,
  animation: false,
  timeline: false,
  infoBox: false,
  selectionIndicator: false,
});

const layers = {};
let imageryLayer = null;

/**
 * Install the PMTiles elevation model and orthoimagery.
 *
 * Terrain is always active: the quantized-mesh PMTiles provider is installed when the
 * archive is readable, and the viewer keeps the ellipsoid provider as fallback so the
 * scene always has a surface. PMTiles reads go through HTTP Range requests, which
 * `serve.py` implements for static files.
 */
async function loadPMTiles() {
  const status = document.getElementById("status");
  try {
    const terrainSource = new ShardedPMTilesSource({
      url: `${baseUrl}/terrain.pmtiles`,
      tileFormat: "terrain",
      yScheme: "tms",
    });
    viewer.terrainProvider = new PMTilesTerrainProvider({ source: terrainSource, cesium: Cesium });

    const imagerySource = new ShardedPMTilesSource({
      url: `${baseUrl}/imagery.pmtiles`,
      tileFormat: "webp",
      yScheme: "tms",
    });
    imageryLayer = viewer.imageryLayers.addImageryProvider(
      new PMTilesImageryProvider({ source: imagerySource, cesium: Cesium })
    );
    status.textContent = "Loaded: terrain, imagery.";
  } catch (e) {
    viewer.terrainProvider = new Cesium.EllipsoidTerrainProvider();
    status.textContent = "PMTiles terrain/imagery failed (ellipsoid terrain): " + e.message;
    console.error(e);
  }
}

/**
 * Load the buildings 3D Tiles.
 *
 * `cesium-export --to-pmtiles --unpack-meta-json` also writes a plain static tileset
 * (`pm/tileset.json` + `pm/sub/*.json` + `.glb` leaves), which CesiumJS can refine
 * directly without any PMTiles/3D-Tiles-in-PMTiles shim.
 */
async function loadBuildings() {
  try {
    layers.buildings = viewer.scene.primitives.add(
      await Cesium.Cesium3DTileset.fromUrl(`${baseUrl}/tileset.json`)
    );
  } catch (e) {
    console.warn("buildings tileset failed (is pm/tileset.json present?):", e);
  }
}

/**
 * Load the SQLite-backed 3D Tiles layers (mesh, point cloud, splats) through the local API.
 *
 * `serve.py` exposes `/api/tileset/<archive>` with every `content.uri` rewritten to
 * `/api/tile/<archive>/<uri>`, so CesiumJS requests each `.glb` lazily as it refines:
 * the archive itself never has to be downloaded or decoded in the browser. Opening
 * this page without `serve.py` (plain static hosting) leaves these layers empty.
 */
async function loadSqliteTilesets() {
  const status = document.getElementById("status");
  const apiRoot = window.location.origin + "/api/tileset";
  const load = (archive, options) => Cesium.Cesium3DTileset.fromUrl(apiRoot + "/" + archive, options);
  let failures = 0;
  try {
    layers.mesh = viewer.scene.primitives.add(await load("mesh", { maximumScreenSpaceError: 8 }));
    try { layers.mesh.style = new Cesium.Cesium3DTileStyle({ color: "color('cyan', 0.85)" }); } catch (_) {}
  } catch (e) {
    failures++;
    console.warn("mesh tileset failed (is serve.py running?):", e);
  }
  try {
    layers.pointcloud = viewer.scene.primitives.add(
      await load("pointcloud", { maximumScreenSpaceError: 16 })
    );
    layers.pointcloud.pointCloudShading = new Cesium.PointCloudShading({ attenuation: 0.1 });
  } catch (e) {
    failures++;
    console.warn("point cloud tileset failed (is serve.py running?):", e);
  }
  try {
    layers.splats = viewer.scene.primitives.add(
      await load("splats", { maximumScreenSpaceError: 8 })
    );
  } catch (e) {
    failures++;
    console.warn("splats tileset failed (is serve.py running?):", e);
  }
  if (failures) {
    status.textContent = (status.textContent || "") + " SQLite layers unavailable (start the demo with serve.py).";
  } else {
    status.textContent = (status.textContent || "") + " mesh, point cloud, splats loaded.";
  }
}

/** Toggle a layer's visibility and reflect state on its button. Terrain is always active. */
function toggle(id, btn) {
  if (id === "imagery") { if (imageryLayer) { imageryLayer.show = !imageryLayer.show; btn.classList.toggle("off", !imageryLayer.show); } return; }
  const ts = layers[id];
  if (ts) { ts.show = !ts.show; btn.classList.toggle("off", !ts.show); }
}

document.getElementById("btnImagery").addEventListener("click", (e) => toggle("imagery", e.target));
document.getElementById("btnBuildings").addEventListener("click", (e) => toggle("buildings", e.target));
document.getElementById("btnOsm").addEventListener("click", (e) => toggle("osm", e.target));
document.getElementById("btnMesh").addEventListener("click", (e) => toggle("mesh", e.target));
document.getElementById("btnPointcloud").addEventListener("click", (e) => toggle("pointcloud", e.target));
document.getElementById("btnSplats").addEventListener("click", (e) => toggle("splats", e.target));

// Frame the IGN LiDAR HD tile (Lambert-93 647000..648000 / 6862000..6863000).
// The splats sit at ~50-90 m altitude, so the camera must stay low and steep:
// from 1200 m at pitch -35 degrees they fall below the frustum (verified by
// headless pixel sampling against the rendered page).
viewer.camera.flyTo({
  destination: Cesium.Cartesian3.fromDegrees(2.2800, 48.8535, 550),
  orientation: { heading: 0, pitch: Cesium.Math.toRadians(-48), roll: 0 },
});

await loadPMTiles();
await loadBuildings();
await loadSqliteTilesets();
