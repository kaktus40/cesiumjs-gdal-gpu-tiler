//! Browser-side 3D Tiles loader for cesium-tiler `.sqlite` archives.
//!
//! OGC 3D Tiles produced by `cesium-tiler build-mesh` / `build-pointcloud` store their
//! content either in a `mesh_tiles (key, data)` table (mesh, keyed by node path such as
//! `root/0/0/0.glb`) or in the standard `tiles (zoom_level, tile_column, tile_row,
//! tile_data)` table (point cloud, keyed by `{z}/{x}/{y}.glb`). Because an in-file
//! archive cannot be served over HTTP Range as a z/x/y PMTiles pyramid, this module reads
//! the archive in the browser with `sql.js`, materialises each `.glb` blob as an object
//! URL, and rewrites the `tileset.json` content URIs to those blob URLs before handing the
//! rewritten manifest to CesiumJS.
//
// Usage:
//   const tileset = await loadSqliteTileset("./output/mesh.sqlite");
//   viewer.scene.primitives.add(tileset);

/* global Cesium, initSqlJs */

/**
 * Initialise `sql.js` once, resolving its WASM binary from the pinned CDN.
 * @returns {Promise<any>} Resolves to the `sql.js` module namespace.
 */
let _sqlPromise = null;
function getSql() {
  if (!_sqlPromise) {
    _sqlPromise = initSqlJs({
      locateFile: (file) => `https://cdn.jsdelivr.net/npm/sql.js@1.10.3/dist/${file}`,
    });
  }
  return _sqlPromise;
}

/**
 * Read the list of table names present in an open `sql.js` database.
 * @param {any} db Open `sql.js` database.
 * @returns {Set<string>} Lower-cased table names.
 */
function tableNames(db) {
  const names = new Set();
  const res = db.exec("SELECT name FROM sqlite_master WHERE type='table'");
  if (res.length) {
    for (const row of res[0].values) names.add(String(row[0]));
  }
  return names;
}

/**
 * Fetch a stored blob from the archive for a given content URI.
 * @param {any} db Open `sql.js` database.
 * @param {Set<string>} tables Table names.
 * @param {string} uri Relative content URI from `tileset.json`.
 * @returns {Uint8Array|null} Raw `.glb` bytes, or `null` if absent.
 */
function readBlob(db, tables, uri) {
  if (tables.has("mesh_tiles")) {
    const stmt = db.prepare("SELECT data FROM mesh_tiles WHERE key = ?1");
    try {
      stmt.bind([uri]);
      if (stmt.step()) return stmt.get()[0];
      return null;
    } finally {
      stmt.free();
    }
  }
  if (tables.has("tiles")) {
    // Point-cloud layout: URI is `{z}/{x}/{y}.glb`.
    const m = uri.match(/(\d+)\/(\d+)\/(\d+)\.glb$/);
    if (!m) return null;
    const stmt = db.prepare(
      "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3"
    );
    try {
      stmt.bind([Number(m[1]), Number(m[2]), Number(m[3])]);
      if (stmt.step()) return stmt.get()[0];
      return null;
    } finally {
      stmt.free();
    }
  }
  return null;
}

/**
 * Recursively rewrite `content.uri` values in a tileset tree to blob URLs.
 * @param {any} node Tileset JSON node.
 * @param {(uri: string) => string|null} resolve URI resolver returning a blob URL.
 */
function rewriteContentUris(node, resolve) {
  if (!node || typeof node !== "object") return;
  if (node.content && typeof node.content.uri === "string") {
    const blobUrl = resolve(node.content.uri);
    if (blobUrl) node.content.uri = blobUrl;
  }
  if (Array.isArray(node.children)) {
    for (const child of node.children) rewriteContentUris(child, resolve);
  }
}

/**
 * Load a `cesium-tiler` `.sqlite` 3D Tiles archive into a Cesium 3D Tileset.
 *
 * @param {string} sqliteUrl URL of the `.sqlite` archive (same-origin recommended).
 * @returns {Promise<any>} Cesium 3D Tileset primitive.
 */
async function loadSqliteTileset(sqliteUrl) {
  const [SQL, buf] = await Promise.all([
    getSql(),
    fetch(sqliteUrl).then((r) => {
      if (!r.ok) throw new Error(`HTTP ${r.status} for ${sqliteUrl}`);
      return r.arrayBuffer();
    }),
  ]);

  const db = new SQL.Database(new Uint8Array(buf));
  const tables = tableNames(db);

  // Root manifest.
  let tilesetJson = null;
  {
    const stmt = db.prepare("SELECT value FROM metadata WHERE name = 'tileset.json'");
    try {
      if (stmt.step()) tilesetJson = JSON.parse(String(stmt.get()[0]));
    } finally {
      stmt.free();
    }
  }
  if (!tilesetJson) throw new Error(`No tileset.json metadata in ${sqliteUrl}`);

  // Materialise every referenced .glb as an object URL and rewrite URIs.
  const urlCache = new Map();
  const resolve = (uri) => {
    if (urlCache.has(uri)) return urlCache.get(uri);
    const data = readBlob(db, tables, uri);
    if (!data) {
      console.warn(`sqlite-tiles: missing content '${uri}' in ${sqliteUrl}`);
      urlCache.set(uri, null);
      return null;
    }
    const url = URL.createObjectURL(new Blob([data], { type: "model/gltf-binary" }));
    urlCache.set(uri, url);
    return url;
  };
  rewriteContentUris(tilesetJson.root, resolve);

  // Cesium needs a URL to fetch the (rewritten) manifest. A blob URL keeps it self-contained.
  const manifestUrl = URL.createObjectURL(
    new Blob([JSON.stringify(tilesetJson)], { type: "application/json" })
  );

  const tileset = await Cesium.Cesium3DTileset.fromUrl(manifestUrl, {
    maximumScreenSpaceError: 8,
  });
  // Release object URLs once the tileset is destroyed.
  tileset._sqliteObjectUrls = [manifestUrl, ...urlCache.values()].filter(Boolean);
  return tileset;
}

window.loadSqliteTileset = loadSqliteTileset;
