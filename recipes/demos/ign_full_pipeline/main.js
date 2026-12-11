const VIEWER = "http://127.0.0.1:8080";

Cesium.Ion.defaultAccessToken = undefined;

const viewer = new Cesium.Viewer("cesiumContainer", {
  terrainProvider: new Cesium.CesiumTerrainProvider({
    url: VIEWER + "/tiles",
  }),
  imageryProvider: false,
  baseLayerPicker: false,
  geocoder: false,
  homeButton: true,
  sceneModePicker: true,
  navigationHelpButton: false,
  animation: false,
  timeline: false,
});

// Imagery overlay
const imageryLayer = viewer.imageryLayers.addImageryProvider(
  new Cesium.UrlTemplateImageryProvider({
    url: VIEWER + "/imagery/imagery/{z}/{x}/{y}.webp",
    maximumLevel: 18,
  })
);

// 3D Tiles layers
function makeTileset(url) {
  return new Cesium.Cesium3DTileset({ url });
}
const layers = {
  buildings: makeTileset(VIEWER + "/tiles3d/buildings/tileset.json"),
  mesh_obj: makeTileset(VIEWER + "/tiles3d/mesh_obj/tileset.json"),
  mesh_gltf: makeTileset(VIEWER + "/tiles3d/mesh_gltf/tileset.json"),
  splats: makeTileset(VIEWER + "/tiles3d/splats/tileset.json"),
};
for (const [name, ts] of Object.entries(layers)) {
  viewer.scene.primitives.add(ts);
}

viewer.camera.flyTo({
  destination: Cesium.Cartesian3.fromDegrees(2.35, 48.85, 1500),
  orientation: { heading: 0, pitch: Cesium.Math.toRadians(-45), roll: 0 },
});

const status = document.getElementById("status");
status.textContent = "Connected. Terrain + imagery + 3D Tiles loaded.";

function toggle(name, btn) {
  const ts = layers[name];
  if (ts) { ts.show = !ts.show; btn.classList.toggle("off", !ts.show); return; }
  if (name === "terrain") { viewer.terrainProvider = viewer.terrainProvider ? null : new Cesium.CesiumTerrainProvider({ url: VIEWER + "/tiles" }); }
  if (name === "imagery") { imageryLayer.show = !imageryLayer.show; btn.classList.toggle("off", !imageryLayer.show); }
}
document.getElementById("btnTerrain").addEventListener("click", (e) => toggle("terrain", e.target));
document.getElementById("btnImagery").addEventListener("click", (e) => toggle("imagery", e.target));
document.getElementById("btnBuildings").addEventListener("click", (e) => toggle("buildings", e.target));
document.getElementById("btnMesh").addEventListener("click", (e) => { toggle("mesh_obj", e.target); toggle("mesh_gltf", e.target); });
document.getElementById("btnSplats").addEventListener("click", (e) => toggle("splats", e.target));