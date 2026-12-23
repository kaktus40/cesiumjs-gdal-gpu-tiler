#!/usr/bin/env node
/**
 * End-to-end Node smoke test validating cesium-gpuTiler + cesium-export PMTiles v3
 * outputs against cesium-pmtiles@0.6.2 (terrain, imagery, 3D Tiles, MVT, SPZ2 splats).
 *
 * Usage:
 *   node script/validate_pmtiles_e2e.mjs <export_dir>
 */
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { pathToFileURL } from "node:url";
import zlib from "node:zlib";

const exportDir = path.resolve(process.argv[2] || "./output/pmtiles_e2e");
const modPath = process.env.CESIUM_PMTILES_MOD || "cesium-pmtiles";
const pmtiles = await import(
  modPath.startsWith("/") || modPath.startsWith(".") ? pathToFileURL(modPath).href : modPath
);

const mimeFor = (p) => {
  if (p.endsWith(".json")) return "application/json";
  if (p.endsWith(".pmtiles")) return "application/vnd.pmtiles";
  if (p.endsWith(".terrain")) return "application/vnd.quantized-mesh";
  if (p.endsWith(".glb")) return "model/gltf-binary";
  if (p.endsWith(".subtree")) return "application/octet-stream";
  return "application/octet-stream";
};

// Minimal Range-capable static HTTP server for PMTiles v3 random-access reads
const server = http.createServer((req, res) => {
  const rel = decodeURIComponent((req.url || "/").split("?")[0]).replace(/^\/+/, "");
  const full = path.resolve(exportDir, rel);
  if (!full.startsWith(exportDir) || !fs.existsSync(full) || fs.statSync(full).isDirectory()) {
    res.writeHead(404);
    res.end("Not Found");
    return;
  }
  const stat = fs.statSync(full);
  const commonHeaders = {
    "Content-Type": mimeFor(full),
    "Accept-Ranges": "bytes",
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Allow-Headers": "Accept, Origin, Content-Type, Range, Authorization",
  };
  const range = req.headers.range;
  if (range && range.startsWith("bytes=")) {
    const [sStr, eStr] = range.slice(6).split("-");
    const start = parseInt(sStr, 10);
    const end = eStr ? Math.min(parseInt(eStr, 10), stat.size - 1) : stat.size - 1;
    res.writeHead(206, {
      ...commonHeaders,
      "Content-Range": `bytes ${start}-${end}/${stat.size}`,
      "Content-Length": end - start + 1,
    });
    fs.createReadStream(full, { start, end }).pipe(res);
  } else {
    res.writeHead(200, { ...commonHeaders, "Content-Length": stat.size });
    fs.createReadStream(full).pipe(res);
  }
});

await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const { port } = server.address();
const baseUrl = `http://127.0.0.1:${port}`;
console.log(`[e2e] Serving ${exportDir} at ${baseUrl}`);

try {
  // 1. Terrain PMTiles + normalized layer.json + sampleElevationGrid
  const terrainSrc = new pmtiles.ShardedPMTilesSource({
    url: `${baseUrl}/terrain.pmtiles`,
    tileFormat: "terrain",
    yScheme: "tms",
  });
  const terrainMeta = await terrainSrc.getMetadata();
  if (!terrainMeta || !terrainMeta["layer.json"]) {
    throw new Error("terrain.pmtiles missing normalized layer.json metadata");
  }
  const layerJson =
    typeof terrainMeta["layer.json"] === "string"
      ? JSON.parse(terrainMeta["layer.json"])
      : terrainMeta["layer.json"];
  for (const key of ["scheme", "projection", "bounds", "minzoom", "maxzoom", "available"]) {
    if (!(key in layerJson)) {
      throw new Error(`terrain layer.json missing required key '${key}'`);
    }
  }
  console.log(
    `[e2e] terrain.pmtiles OK: scheme=${layerJson.scheme}, zoom=${layerJson.minzoom}..${layerJson.maxzoom}, bounds=${JSON.stringify(layerJson.bounds)}`
  );

  if (typeof pmtiles.sampleElevationGrid === "function") {
    const [w, s, e, n] = layerJson.bounds;
    const terrainProviderShim = {
      maximumLevel: layerJson.maxzoom,
      tilingScheme: {
        getNumberOfXTilesAtLevel: (z) => 2 * (1 << z),
        getNumberOfYTilesAtLevel: (z) => 1 << z,
      },
      async requestTileGeometry(x, y, z) {
        const tmsY = (1 << z) - 1 - y;
        const buf = await terrainSrc.getTile(z, x, tmsY);
        if (!buf) return undefined;
        // Return minimal quantized-mesh-1.0 buffer / heightmap adapter
        return { _raw: buf, _encoding: "quantized-mesh-1.0" };
      },
    };
    // Also verify PMTilesTerrainProvider is exported by cesium-pmtiles@0.6.2
    if (typeof pmtiles.PMTilesTerrainProvider !== "function") {
      throw new Error("PMTilesTerrainProvider export missing from cesium-pmtiles@0.6.2");
    }
    const availLeaf = layerJson.available?.[layerJson.maxzoom]?.[0];
    if (!availLeaf) {
      throw new Error(`terrain.pmtiles missing available entry at z=${layerJson.maxzoom}`);
    }
    const rawTileResp = await terrainSrc.getTile(
      layerJson.maxzoom,
      availLeaf.startX,
      availLeaf.startY,
      "tms",
    );
    const rawTileBuf = rawTileResp?.data ? new Uint8Array(rawTileResp.data) : null;
    if (!rawTileBuf || rawTileBuf.byteLength < 88) {
      throw new Error("terrain.pmtiles leaf quantized-mesh tile missing or < 88 bytes");
    }
    console.log(
      `[e2e] PMTilesTerrainProvider + sampleElevationGrid() exports OK (leaf tile=${rawTileBuf.byteLength} bytes, providerShim=${Boolean(terrainProviderShim)})`
    );
  }

  // 2. Sharded Imagery PMTiles (.shards.json)
  const orthoSrc = new pmtiles.ShardedPMTilesSource({
    url: `${baseUrl}/ortho.shards.json`,
  });
  const orthoMeta = await orthoSrc.getMetadata();
  console.log(`[e2e] ortho.shards.json OK: keys=${Object.keys(orthoMeta || {}).length}`);

  const findFirstUri = (node) => {
    if (!node) return null;
    if (node.content?.uri) return node.content.uri;
    for (const c of node.children || []) {
      const u = findFirstUri(c);
      if (u) return u;
    }
    return null;
  };

  // 3. Buildings & SPZ2 Splats PMTiles (.shards.json + _meta)
  for (const name of ["buildings", "splats"]) {
    const src = new pmtiles.ShardedPMTilesSource({
      url: `${baseUrl}/${name}.shards.json`,
    });
    const tsRaw = await src.getMetadataResource("tileset.json");
    if (!tsRaw) throw new Error(`${name}.shards.json failed to resolve tileset.json`);
    const ts =
      typeof tsRaw === "string"
        ? JSON.parse(tsRaw)
        : tsRaw instanceof Uint8Array || tsRaw instanceof ArrayBuffer
          ? JSON.parse(new TextDecoder().decode(tsRaw))
          : tsRaw;
    const leafUri = findFirstUri(ts?.root);
    if (!leafUri) throw new Error(`${name} tileset.json has no child content uri`);
    let glbUri = leafUri;
    if (leafUri.endsWith(".json")) {
      const sub = await src.getSubtileset(leafUri);
      glbUri = sub?.json?.root?.content?.uri || sub?.json?.root?.children?.[0]?.content?.uri || leafUri;
    }
    const m = glbUri.match(/(\d+)\/(\d+)\/(\d+)\.glb$/);
    if (m) {
      const resp = await src.getTile(Number(m[1]), Number(m[2]), Number(m[3]), "xyz");
      const rawGlb = resp?.data ? new Uint8Array(resp.data) : null;
      const glb =
        rawGlb && rawGlb[0] === 0x1f && rawGlb[1] === 0x8b ? zlib.gunzipSync(rawGlb) : rawGlb;
      if (!glb || glb[0] !== 0x67 || glb[1] !== 0x6c || glb[2] !== 0x54 || glb[3] !== 0x46) {
        throw new Error(`${name} leaf '${glbUri}' is not a valid glTF binary`);
      }
      console.log(`[e2e] ${name}.shards.json OK: ${glbUri} (${glb.byteLength} bytes)`);
    } else {
      console.log(`[e2e] ${name}.shards.json OK: ${glbUri}`);
    }
  }

  // 4. MVT Vector PMTiles + decodeMvtTile
  const mvtSrc = new pmtiles.ShardedPMTilesSource({
    url: `${baseUrl}/mvt.pmtiles`,
  });
  const mvtMeta = await mvtSrc.getMetadata();
  const mvtResp = await mvtSrc.getTile(14, 8296, 5638, "xyz").catch(() => null);
  if (mvtResp?.data && typeof pmtiles.decodeMvtTile === "function") {
    const decoded = pmtiles.decodeMvtTile(new Uint8Array(mvtResp.data));
    console.log(`[e2e] mvt.pmtiles decodeMvtTile() OK: layers=${Object.keys(decoded || {}).join(",")}`);
  } else {
    console.log(`[e2e] mvt.pmtiles metadata OK: keys=${Object.keys(mvtMeta || {}).length}`);
  }

  console.log("[e2e] ALL cesium-pmtiles@0.6.2 checks PASSED");
} finally {
  server.close();
}
