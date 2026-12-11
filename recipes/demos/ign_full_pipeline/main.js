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

function makeTileset(url) { return new Cesium.Cesium3DTileset({ url }); }

async function loadPMTiles() {
  const status = document.getElementById("status");
  const CP = window.CesiumPMTiles;
  if (!CP) { status.textContent = "cesium-pmtiles not loaded; using ellipsoid terrain."; return; }
  try {
    viewer.terrainProvider = new CP.PMTilesTerrainProvider({ url: baseUrl + "/terrain.pmtiles" });
    imageryLayer = viewer.imageryLayers.addImageryProvider(new CP.PMTilesImageryProvider({ url: baseUrl + "/imagery.pmtiles" }));
    layers.buildings = viewer.scene.primitives.add(makeTileset(baseUrl + "/buildings.pmtiles"));
    if (false) { layers.mesh = viewer.scene.primitives.add(makeTileset(baseUrl + "/mesh.pmtiles")); }
    layers.osm = viewer.scene.primitives.add(makeTileset(baseUrl + "/osm_buildings.pmtiles"));
    status.textContent = "Loaded: terrain, imagery, buildings, OSM buildings.";
  } catch (e) {
    status.textContent = "cesium-pmtiles load failed: " + e.message;
    console.error(e);
  }
}

function toggle(id, btn) {
  if (id === "terrain") { viewer.terrainProvider = viewer.terrainProvider ? new Cesium.EllipsoidTerrainProvider() : new (window.CesiumPMTiles?.PMTilesTerrainProvider || Cesium.EllipsoidTerrainProvider)({ url: baseUrl + "/terrain.pmtiles" }); return; }
  if (id === "imagery") { if (imageryLayer) { imageryLayer.show = !imageryLayer.show; btn.classList.toggle("off", !imageryLayer.show); } return; }
  const ts = layers[id];
  if (ts) { ts.show = !ts.show; btn.classList.toggle("off", !ts.show); }
}
document.getElementById("btnTerrain").addEventListener("click", (e) => toggle("terrain", e.target));
document.getElementById("btnImagery").addEventListener("click", (e) => toggle("imagery", e.target));
document.getElementById("btnBuildings").addEventListener("click", (e) => toggle("buildings", e.target));
document.getElementById("btnOsm").addEventListener("click", (e) => toggle("osm", e.target));

viewer.camera.flyTo({
  destination: Cesium.Cartesian3.fromDegrees(2.35, 48.85, 1500),
  orientation: { heading: 0, pitch: Cesium.Math.toRadians(-45), roll: 0 },
});

loadPMTiles();