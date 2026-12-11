const baseUrl = window.location.origin + "/pm";

Cesium.Ion.defaultAccessToken = undefined;

const viewer = new Cesium.Viewer("cesiumContainer", {
  terrainProvider: new Cesium.EllipsoidTerrainProvider(),
  imageryProvider: false,
  baseLayerPicker: false,
  geocoder: false,
  homeButton: true,
  sceneModePicker: true,
  navigationHelpButton: false,
  animation: false,
  timeline: false,
});

const layers = {};
let imageryLayer = null;

/** Create a 3D Tiles primitive from a tileset.json URL. */
function makeTileset(url) { return new Cesium.Cesium3DTileset({ url }); }

/** Load the PMTiles-backed layers (terrain, imagery, buildings, OSM). */
async function loadPMTiles() {
  const status = document.getElementById("status");
  const CP = window.CesiumPMTiles;
  if (!CP) { status.textContent = "cesium-pmtiles not loaded; using ellipsoid terrain."; return; }
  try {
    viewer.terrainProvider = new CP.PMTilesTerrainProvider({ url: baseUrl + "/terrain.pmtiles" });
    imageryLayer = viewer.imageryLayers.addImageryProvider(new CP.PMTilesImageryProvider({ url: baseUrl + "/imagery.pmtiles" }));
    layers.buildings = viewer.scene.primitives.add(makeTileset(baseUrl + "/buildings.pmtiles"));
    layers.osm = viewer.scene.primitives.add(makeTileset(baseUrl + "/osm_buildings.pmtiles"));
    status.textContent = "Loaded: terrain, imagery, buildings, OSM buildings.";
  } catch (e) {
    status.textContent = "cesium-pmtiles load failed: " + e.message;
    console.error(e);
  }
}

/**
 * Load the `.sqlite` 3D Tiles archives (mesh, point cloud) directly in the browser via
 * sql.js. `loadSqliteTileset` (sqlite-tiles.js) reads each archive, materialises the
 * `.glb` content as blob URLs, and rewrites the tileset manifest for CesiumJS.
 */
async function loadSqliteTilesets() {
  const status = document.getElementById("status");
  const sqliteRoot = window.location.origin + "/sqlite";
  if (typeof window.loadSqliteTileset !== "function") {
    console.warn("sqlite-tiles.js not loaded; mesh/point cloud unavailable.");
    return;
  }
  try {
    layers.mesh = viewer.scene.primitives.add(await window.loadSqliteTileset(sqliteRoot + "/mesh.sqlite"));
    try { layers.mesh.style = new Cesium.Cesium3DTileStyle({ color: "color('cyan', 0.85)" }); } catch (_) {}
  } catch (e) {
    console.warn("mesh sqlite tileset failed:", e);
    status.textContent = (status.textContent || "") + " Mesh unavailable.";
  }
  try {
    layers.pointcloud = viewer.scene.primitives.add(await window.loadSqliteTileset(sqliteRoot + "/pointcloud.sqlite"));
    layers.pointcloud.pointCloudShading = new Cesium.PointCloudShading({ attenuation: 0.1 });
  } catch (e) {
    console.warn("point cloud sqlite tileset failed:", e);
  }
}

/** Toggle a layer's visibility and reflect state on its button. */
function toggle(id, btn) {
  if (id === "terrain") {
    viewer.terrainProvider = viewer.terrainProvider instanceof Cesium.EllipsoidTerrainProvider
      ? new (window.CesiumPMTiles?.PMTilesTerrainProvider || Cesium.EllipsoidTerrainProvider)({ url: baseUrl + "/terrain.pmtiles" })
      : new Cesium.EllipsoidTerrainProvider();
    return;
  }
  if (id === "imagery") { if (imageryLayer) { imageryLayer.show = !imageryLayer.show; btn.classList.toggle("off", !imageryLayer.show); } return; }
  const ts = layers[id];
  if (ts) { ts.show = !ts.show; btn.classList.toggle("off", !ts.show); }
}

document.getElementById("btnTerrain").addEventListener("click", (e) => toggle("terrain", e.target));
document.getElementById("btnImagery").addEventListener("click", (e) => toggle("imagery", e.target));
document.getElementById("btnBuildings").addEventListener("click", (e) => toggle("buildings", e.target));
document.getElementById("btnOsm").addEventListener("click", (e) => toggle("osm", e.target));
document.getElementById("btnMesh").addEventListener("click", (e) => toggle("mesh", e.target));
document.getElementById("btnPointcloud").addEventListener("click", (e) => toggle("pointcloud", e.target));

viewer.camera.flyTo({
  destination: Cesium.Cartesian3.fromDegrees(2.35, 48.85, 1500),
  orientation: { heading: 0, pitch: Cesium.Math.toRadians(-45), roll: 0 },
});

loadPMTiles();
loadSqliteTilesets();
