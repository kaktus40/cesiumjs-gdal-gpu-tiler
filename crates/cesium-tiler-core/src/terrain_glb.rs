//! Binary glTF 2.0 (`.glb`) and OGC 3D Tiles 1.1 `tileset.json` encoder
//! for terrain meshes produced by the GPU/CPU RTIN pipeline.
//!
//! Role in the pipeline: when `build-terrain` runs with `--format 3dtiles`
//! (or `TerrainTileFormat::Tiles3d11`), each [`ExtractedTileMesh`] is encoded
//! as a quantized glTF 2.0 `.glb` (`KHR_mesh_quantization` / normalized `u16`
//! positions + optional `NORMAL` + `TEXCOORD_0`) in the tile's local ENU
//! Y-up frame `(east, up, -north)`, and the pyramid metadata is written as an
//! OGC 3D Tiles 1.1 `tileset.json` (`refine: "REPLACE"`).

use crate::ellipsoid::{geodetic_to_ecef, oct_decode_normal};
use crate::gzip_fast::{gzip_compress_if_beneficial, GZIP_MIN_SIZE};
use crate::rtin_cpu::ExtractedTileMesh;
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

/// Output tile representation for `build-terrain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerrainTileFormat {
    /// Classic Cesium `quantized-mesh-1.0` `.terrain` tiles + `layer.json`.
    #[default]
    QuantizedMesh,
    /// Unified OGC 3D Tiles 1.1 `.glb` tiles + `tileset.json`.
    Tiles3d11,
    /// Mapbox `TerrainRGB` 256×256 PNG heightmap tiles (decoded as `HeightmapTerrainData`).
    TerrainRgb,
    /// Mapzen `Terrarium` 256×256 PNG heightmap tiles (decoded as `HeightmapTerrainData`).
    Terrarium,
}

/// Summary metadata for a single encoded 3D Tiles 1.1 terrain tile.
#[derive(Debug, Clone)]
pub struct TerrainTileNodeMeta {
    /// Tile coordinate `(z, x, y)`.
    pub coord: TileCoord,
    /// Geographic bounds of the tile (degrees).
    pub bounds: GeoBounds,
    /// Minimum WGS84 height (meters) in the tile.
    pub min_h: f32,
    /// Maximum WGS84 height (meters) in the tile.
    pub max_h: f32,
    /// Geometric error (meters) for this tile zoom level.
    pub geometric_error: f64,
    /// Center longitude (degrees).
    pub center_lon: f64,
    /// Center latitude (degrees).
    pub center_lat: f64,
    /// Center WGS84 ECEF coordinates (meters).
    pub center_ecef: [f64; 3],
}

/// Compute local ENU unit basis vectors `(east, north, up)` in ECEF at `(lon_deg, lat_deg)`.
fn ecef_basis(lon_deg: f64, lat_deg: f64) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let lam = lon_deg.to_radians();
    let phi = lat_deg.to_radians();
    let (sl, cl) = lam.sin_cos();
    let (sp, cp) = phi.sin_cos();
    let east = [-sl, cl, 0.0];
    let north = [-sp * cl, -sp * sl, cp];
    let up = [cp * cl, cp * sl, sp];
    (east, north, up)
}

/// Compute column-major 4x4 ENU-to-ECEF transform matrix for a tile center.
fn enu_to_ecef_mat4(lon_deg: f64, lat_deg: f64, origin_ecef: [f64; 3]) -> [f64; 16] {
    let (east, north, up) = ecef_basis(lon_deg, lat_deg);
    [
        east[0],
        east[1],
        east[2],
        0.0,
        north[0],
        north[1],
        north[2],
        0.0,
        up[0],
        up[1],
        up[2],
        0.0,
        origin_ecef[0],
        origin_ecef[1],
        origin_ecef[2],
        1.0,
    ]
}

/// Encode an [`ExtractedTileMesh`] into a 3D Tiles 1.1 `.glb` payload (and
/// optionally gzip-compress it).
///
/// Positions are stored in the tile's local ENU glTF Y-up frame
/// `(east, up, -north)` relative to `center_ecef = geodetic_to_ecef(clon, clat, mean_h)`.
pub fn encode_terrain_glb(
    mesh: &ExtractedTileMesh,
    bounds: &GeoBounds,
    include_normals: bool,
    gzip: bool,
    gzip_level: i32,
) -> Result<Vec<u8>> {
    encode_terrain_glb_with_options(mesh, bounds, include_normals, false, gzip, gzip_level)
}

/// Encode an [`ExtractedTileMesh`] into a 3D Tiles 1.1 `.glb` payload.
///
/// When `embed_ecef_transform` is `true` (required for `implicitTiling`
/// where `tileset.json` has no per-tile `transform`), a root glTF node carries
/// the exact `ENU -> ECEF` transform in glTF Y-up coordinates so each `.glb`
/// is self-georeferenced.
pub fn encode_terrain_glb_with_options(
    mesh: &ExtractedTileMesh,
    bounds: &GeoBounds,
    include_normals: bool,
    embed_ecef_transform: bool,
    gzip: bool,
    gzip_level: i32,
) -> Result<Vec<u8>> {
    let n = mesh.u.len();
    let (clon, clat) = bounds.center();
    let mean_h = 0.5 * (mesh.min_height as f64 + mesh.max_height as f64);
    let center_ecef = geodetic_to_ecef(clon, clat, mean_h);
    let (east, north, up) = ecef_basis(clon, clat);

    let lon_span = bounds.east - bounds.west;
    let lat_span = bounds.north - bounds.south;
    let h_span = (mesh.max_height - mesh.min_height) as f64;

    let mut local_pos: Vec<[f32; 3]> = Vec::with_capacity(n);
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    for i in 0..n {
        let lon = bounds.west + (mesh.u[i] as f64 / 32767.0) * lon_span;
        let lat = bounds.south + (mesh.v[i] as f64 / 32767.0) * lat_span;
        let alt = mesh.min_height as f64 + (mesh.height_q[i] as f64 / 32767.0) * h_span;
        let p = geodetic_to_ecef(lon, lat, alt);
        let dx = p[0] - center_ecef[0];
        let dy = p[1] - center_ecef[1];
        let dz = p[2] - center_ecef[2];
        let gx = (dx * east[0] + dy * east[1] + dz * east[2]) as f32;
        let gy = (dx * up[0] + dy * up[1] + dz * up[2]) as f32;
        let gz = -(dx * north[0] + dy * north[1] + dz * north[2]) as f32;
        let v = [gx, gy, gz];
        for c in 0..3 {
            pmin[c] = pmin[c].min(v[c]);
            pmax[c] = pmax[c].max(v[c]);
        }
        local_pos.push(v);
    }

    let mut bin: Vec<u8> = Vec::with_capacity(n * 24 + mesh.indices.len() * 4);
    let mut buffer_views: Vec<Value> = Vec::new();
    let mut accessors: Vec<Value> = Vec::new();

    // 1. POSITION (normalized u16 VEC3 + node translation/scale for compact precision)
    let span = [
        (pmax[0] - pmin[0]).max(1e-6),
        (pmax[1] - pmin[1]).max(1e-6),
        (pmax[2] - pmin[2]).max(1e-6),
    ];
    let max_span = span[0].max(span[1]).max(span[2]);
    let inv_span = 65535.0 / max_span;
    let off_pos = bin.len();
    for &[gx, gy, gz] in &local_pos {
        let qx = ((gx - pmin[0]) * inv_span).round().clamp(0.0, 65535.0) as u16;
        let qy = ((gy - pmin[1]) * inv_span).round().clamp(0.0, 65535.0) as u16;
        let qz = ((gz - pmin[2]) * inv_span).round().clamp(0.0, 65535.0) as u16;
        bin.extend_from_slice(&qx.to_le_bytes());
        bin.extend_from_slice(&qy.to_le_bytes());
        bin.extend_from_slice(&qz.to_le_bytes());
        bin.extend_from_slice(&[0u8; 2]); // 4-byte stride alignment
    }
    let bv_pos = buffer_views.len();
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": off_pos,
        "byteLength": bin.len() - off_pos,
        "byteStride": 8,
        "target": 34962
    }));
    let acc_pos = accessors.len();
    accessors.push(json!({
        "bufferView": bv_pos,
        "componentType": 5123,
        "normalized": true,
        "count": n,
        "type": "VEC3",
        "min": [0.0, 0.0, 0.0],
        "max": [span[0] / max_span, span[1] / max_span, span[2] / max_span]
    }));

    let mut attrs = Map::new();
    attrs.insert("POSITION".into(), json!(acc_pos));

    // 2. TEXCOORD_0 (VEC2 f32 in [0, 1])
    let off_uv = bin.len();
    for i in 0..n {
        let u = mesh.u[i] as f32 / 32767.0;
        let v = 1.0 - (mesh.v[i] as f32 / 32767.0);
        bin.extend_from_slice(&u.to_le_bytes());
        bin.extend_from_slice(&v.to_le_bytes());
    }
    let bv_uv = buffer_views.len();
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": off_uv,
        "byteLength": bin.len() - off_uv,
        "target": 34962
    }));
    let acc_uv = accessors.len();
    accessors.push(json!({
        "bufferView": bv_uv,
        "componentType": 5126,
        "count": n,
        "type": "VEC2"
    }));
    attrs.insert("TEXCOORD_0".into(), json!(acc_uv));

    // 3. Optional NORMAL (VEC3 f32 in local glTF Y-up: [e, u, -n])
    if include_normals && mesh.oct_normals.len() == n {
        let off_norm = bin.len();
        for &oct in &mesh.oct_normals {
            let n_ecef = oct_decode_normal(oct);
            let ne = (n_ecef[0] as f64 * east[0]
                + n_ecef[1] as f64 * east[1]
                + n_ecef[2] as f64 * east[2]) as f32;
            let nn = (n_ecef[0] as f64 * north[0]
                + n_ecef[1] as f64 * north[1]
                + n_ecef[2] as f64 * north[2]) as f32;
            let nu = (n_ecef[0] as f64 * up[0]
                + n_ecef[1] as f64 * up[1]
                + n_ecef[2] as f64 * up[2]) as f32;
            bin.extend_from_slice(&ne.to_le_bytes());
            bin.extend_from_slice(&nu.to_le_bytes());
            bin.extend_from_slice(&(-nn).to_le_bytes());
        }
        let bv_norm = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off_norm,
            "byteLength": bin.len() - off_norm,
            "target": 34962
        }));
        let acc_norm = accessors.len();
        accessors.push(json!({
            "bufferView": bv_norm,
            "componentType": 5126,
            "count": n,
            "type": "VEC3"
        }));
        attrs.insert("NORMAL".into(), json!(acc_norm));
    }

    // 4. Triangle indices (u16)
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let off_idx = bin.len();
    for &idx in &mesh.indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    let bv_idx = buffer_views.len();
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": off_idx,
        "byteLength": bin.len() - off_idx,
        "target": 34963
    }));
    let acc_idx = accessors.len();
    accessors.push(json!({
        "bufferView": bv_idx,
        "componentType": 5123,
        "count": mesh.indices.len(),
        "type": "SCALAR"
    }));

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let nodes = if embed_ecef_transform {
        let m_yup_ecef = [
            east[0],
            east[2],
            -east[1],
            0.0,
            up[0],
            up[2],
            -up[1],
            0.0,
            -north[0],
            -north[2],
            north[1],
            0.0,
            center_ecef[0],
            center_ecef[2],
            -center_ecef[1],
            1.0,
        ];
        json!([
            {
                "matrix": m_yup_ecef,
                "children": [1]
            },
            {
                "mesh": 0,
                "translation": [pmin[0], pmin[1], pmin[2]],
                "scale": [max_span, max_span, max_span]
            }
        ])
    } else {
        json!([{
            "mesh": 0,
            "translation": [pmin[0], pmin[1], pmin[2]],
            "scale": [max_span, max_span, max_span]
        }])
    };

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-terrain" },
        "extensionsUsed": ["KHR_mesh_quantization"],
        "extensionsRequired": ["KHR_mesh_quantization"],
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": nodes,
        "materials": [{
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.85, 0.85, 0.85, 1.0],
                "metallicFactor": 0.0,
                "roughnessFactor": 0.9
            }
        }],
        "meshes": [{
            "primitives": [{
                "mode": 4,
                "attributes": Value::Object(attrs),
                "indices": acc_idx,
                "material": 0
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": buffer_views,
        "accessors": accessors
    });

    let mut json_bytes = serde_json::to_vec(&gltf)?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(&0x46546C67u32.to_le_bytes());
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);

    if gzip {
        gzip_compress_if_beneficial(&glb, gzip_level, GZIP_MIN_SIZE)
    } else {
        Ok(glb)
    }
}

/// Build an OGC 3D Tiles 1.1 `tileset.json` hierarchy (`refine: "REPLACE"`)
/// from the emitted terrain tiles.
pub fn build_terrain_tileset_json(
    nodes: &BTreeMap<TileCoord, TerrainTileNodeMeta>,
    z_min: u8,
    global_bounds: &GeoBounds,
) -> Value {
    let mut children_by_parent: HashMap<TileCoord, Vec<TileCoord>> = HashMap::new();
    let mut root_coords = Vec::new();
    let mut min_h = f32::INFINITY;
    let mut max_h = f32::NEG_INFINITY;

    for (&coord, meta) in nodes {
        min_h = min_h.min(meta.min_h);
        max_h = max_h.max(meta.max_h);
        if coord.z == z_min {
            root_coords.push(coord);
        } else {
            let parent = TileCoord::new(coord.z - 1, coord.x >> 1, coord.y >> 1);
            if nodes.contains_key(&parent) {
                children_by_parent.entry(parent).or_default().push(coord);
            } else {
                root_coords.push(coord);
            }
        }
    }
    if !min_h.is_finite() {
        min_h = 0.0;
        max_h = 100.0;
    }

    let root_ge = root_coords
        .iter()
        .filter_map(|c| nodes.get(c))
        .map(|m| m.geometric_error * 2.0)
        .fold(1000.0f64, f64::max);

    let root_children: Vec<Value> = root_coords
        .iter()
        .filter_map(|c| build_tile_json(*c, nodes, &children_by_parent))
        .collect();

    json!({
        "asset": {
            "version": "1.1",
            "generator": "cesium-tiler build-terrain (3D Tiles 1.1)"
        },
        "geometricError": root_ge,
        "root": {
            "boundingVolume": {
                "region": [
                    global_bounds.west.to_radians(),
                    global_bounds.south.to_radians(),
                    global_bounds.east.to_radians(),
                    global_bounds.north.to_radians(),
                    min_h as f64 - 1.0,
                    max_h as f64 + 1.0
                ]
            },
            "geometricError": root_ge,
            "refine": "REPLACE",
            "children": root_children
        }
    })
}

fn build_tile_json(
    coord: TileCoord,
    nodes: &BTreeMap<TileCoord, TerrainTileNodeMeta>,
    children_by_parent: &HashMap<TileCoord, Vec<TileCoord>>,
) -> Option<Value> {
    let m = nodes.get(&coord)?;
    let child_vals: Vec<Value> = children_by_parent
        .get(&coord)
        .map(|list| {
            list.iter()
                .filter_map(|&c| build_tile_json(c, nodes, children_by_parent))
                .collect()
        })
        .unwrap_or_default();

    let mut obj = Map::new();
    obj.insert(
        "boundingVolume".into(),
        json!({
            "region": [
                m.bounds.west.to_radians(),
                m.bounds.south.to_radians(),
                m.bounds.east.to_radians(),
                m.bounds.north.to_radians(),
                m.min_h as f64 - 1.0,
                m.max_h as f64 + 1.0
            ]
        }),
    );
    obj.insert("geometricError".into(), json!(m.geometric_error));
    obj.insert("refine".into(), json!("REPLACE"));
    obj.insert(
        "transform".into(),
        json!(enu_to_ecef_mat4(m.center_lon, m.center_lat, m.center_ecef)),
    );
    obj.insert(
        "content".into(),
        json!({ "uri": format!("{}/{}/{}.glb", coord.z, coord.x, coord.y) }),
    );
    if !child_vals.is_empty() {
        obj.insert("children".into(), Value::Array(child_vals));
    }
    Some(Value::Object(obj))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_terrain_glb_and_tileset_json() {
        let mesh = ExtractedTileMesh {
            u: vec![0, 32767, 0],
            v: vec![0, 0, 32767],
            height_q: vec![0, 16384, 32767],
            grid_xy: vec![(0, 0), (64, 0), (0, 64)],
            height_m: vec![10.0, 30.0, 50.0],
            oct_normals: vec![[128, 128]; 3],
            indices: vec![0, 1, 2],
            min_height: 10.0,
            max_height: 50.0,
        };
        let bounds = GeoBounds {
            west: 2.28,
            south: 48.85,
            east: 2.30,
            north: 48.87,
        };
        let glb = encode_terrain_glb(&mesh, &bounds, true, false, 6).unwrap();
        assert_eq!(&glb[..4], b"glTF");
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        assert_eq!(doc["extensionsUsed"], json!(["KHR_mesh_quantization"]));
        assert_eq!(doc["extensionsRequired"], json!(["KHR_mesh_quantization"]));
        assert!(doc["meshes"][0]["primitives"][0]["attributes"]["NORMAL"].is_u64());
        assert!(doc["meshes"][0]["primitives"][0]["attributes"]["TEXCOORD_0"].is_u64());

        let coord = TileCoord::new(12, 4122, 1080);
        let (clon, clat) = bounds.center();
        let mut nodes = BTreeMap::new();
        nodes.insert(
            coord,
            TerrainTileNodeMeta {
                coord,
                bounds,
                min_h: 10.0,
                max_h: 50.0,
                geometric_error: 25.0,
                center_lon: clon,
                center_lat: clat,
                center_ecef: geodetic_to_ecef(clon, clat, 30.0),
            },
        );
        let ts = build_terrain_tileset_json(&nodes, 12, &bounds);
        assert_eq!(ts["asset"]["version"], "1.1");
        assert_eq!(
            ts["root"]["children"][0]["content"]["uri"],
            "12/4122/1080.glb"
        );
    }
}
