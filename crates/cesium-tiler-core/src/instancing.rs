//! GPU Instancing (`EXT_mesh_gpu_instancing`) OGC 3D Tiles 1.1 generator
//! (`build-instances`).
//!
//! Role in the pipeline: places thousands of repeated 3D assets (trees,
//! streetlamps, pylons, urban furniture) from georeferenced point inputs
//! (GeoJSON `Point` / `MultiPoint`) into `.glb` tiles that store the prototype
//! mesh **once** and pack per-instance `TRANSLATION`, `ROTATION`, and `SCALE`
//! attributes in `EXT_mesh_gpu_instancing` (reducing archive size and VRAM by
//! 10–50x compared to duplicating geometry).

use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::{DemMetadata, VerticalDatumMode};
use crate::geoid::GeoidModel;
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Procedural prototype preset when no external mesh is supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrototypePreset {
    /// Stylized low-poly tree (trunk + canopy).
    #[default]
    Tree,
    /// Stylized streetlamp pole + luminaire head.
    Lamp,
}

/// One georeferenced instance placement.
#[derive(Debug, Clone)]
pub struct InstanceRecord {
    /// Longitude in WGS84 degrees.
    pub lon_deg: f64,
    /// Latitude in WGS84 degrees.
    pub lat_deg: f64,
    /// Base elevation in WGS84 meters.
    pub alt_m: f64,
    /// Heading/yaw rotation around local Up in degrees.
    pub yaw_deg: f32,
    /// Uniform scale factor (`> 0.0`).
    pub scale: f32,
}

/// Configuration for [`build_instances_tileset`].
#[derive(Debug, Clone)]
pub struct InstanceConfig {
    /// Input GeoJSON point file (`Point` or `MultiPoint`).
    pub input: PathBuf,
    /// Output static directory (`tileset.json` + `{z}/{x}/{y}.glb`).
    pub output: PathBuf,
    /// Procedural prototype preset (`Tree` or `Lamp`).
    pub preset: PrototypePreset,
    /// Quadtree zoom level used to partition instance tiles (default: `17`).
    pub leaf_zoom: u8,
    /// Default elevation in WGS84 meters when point coordinates are 2D (default: `35.0`).
    pub default_alt_m: f64,
    /// Default uniform scale factor when feature lacks `scale`/`height` (default: `1.0`).
    pub default_scale: f32,
    /// Optional DEM raster used to drape instance elevations onto terrain.
    pub dem: Option<PathBuf>,
    /// Vertical datum applied when draping on `dem` ([`VerticalDatumMode::Wgs84`] default).
    pub vertical_datum: VerticalDatumMode,
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            input: PathBuf::new(),
            output: PathBuf::from("./output/instances"),
            preset: PrototypePreset::Tree,
            leaf_zoom: 17,
            default_alt_m: 35.0,
            default_scale: 1.0,
            dem: None,
            vertical_datum: VerticalDatumMode::Wgs84,
        }
    }
}

/// Summary metrics returned by [`build_instances_tileset`].
#[derive(Debug, Clone)]
pub struct InstanceStats {
    /// Total number of placed instances across all tiles.
    pub instance_count: usize,
    /// Number of `.glb` tiles emitted.
    pub tiles_written: usize,
    /// Total `.glb` bytes written across all tiles.
    pub total_glb_bytes: usize,
}

fn enu_basis(lon_deg: f64, lat_deg: f64) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let lam = lon_deg.to_radians();
    let phi = lat_deg.to_radians();
    let (sl, cl) = lam.sin_cos();
    let (sp, cp) = phi.sin_cos();
    (
        [-sl, cl, 0.0],
        [-sp * cl, -sp * sl, cp],
        [cp * cl, cp * sl, sp],
    )
}

fn enu_to_ecef_mat4(lon_deg: f64, lat_deg: f64, origin_ecef: [f64; 3]) -> [f64; 16] {
    let (east, north, up) = enu_basis(lon_deg, lat_deg);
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

struct ProtoMesh {
    positions: Vec<[f32; 3]>,
    colors: Vec<[u8; 4]>,
    indices: Vec<u16>,
}

fn add_box(mesh: &mut ProtoMesh, min: [f32; 3], max: [f32; 3], rgba: [u8; 4]) {
    let base = mesh.positions.len() as u16;
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    let verts = [
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    for v in verts {
        mesh.positions.push(v);
        mesh.colors.push(rgba);
    }
    let tris: [u16; 36] = [
        0, 2, 1, 0, 3, 2, // back (-Z)
        4, 5, 6, 4, 6, 7, // front (+Z)
        0, 1, 5, 0, 5, 4, // bottom (-Y)
        3, 7, 6, 3, 6, 2, // top (+Y)
        0, 4, 7, 0, 7, 3, // left (-X)
        1, 2, 6, 1, 6, 5, // right (+X)
    ];
    for idx in tris {
        mesh.indices.push(base + idx);
    }
}

fn build_prototype(preset: PrototypePreset) -> ProtoMesh {
    let mut m = ProtoMesh {
        positions: Vec::new(),
        colors: Vec::new(),
        indices: Vec::new(),
    };
    match preset {
        PrototypePreset::Tree => {
            add_box(
                &mut m,
                [-0.25, 0.0, -0.25],
                [0.25, 2.5, 0.25],
                [110, 72, 42, 255],
            );
            add_box(
                &mut m,
                [-1.6, 2.2, -1.6],
                [1.6, 5.2, 1.6],
                [46, 138, 62, 255],
            );
            add_box(
                &mut m,
                [-1.1, 5.0, -1.1],
                [1.1, 6.8, 1.1],
                [66, 168, 82, 255],
            );
        }
        PrototypePreset::Lamp => {
            add_box(
                &mut m,
                [-0.12, 0.0, -0.12],
                [0.12, 5.5, 0.12],
                [75, 85, 95, 255],
            );
            add_box(
                &mut m,
                [-0.12, 5.3, -0.12],
                [1.2, 5.55, 0.12],
                [75, 85, 95, 255],
            );
            add_box(
                &mut m,
                [0.7, 5.15, -0.22],
                [1.25, 5.32, 0.22],
                [255, 232, 145, 255],
            );
        }
    }
    m
}

/// Encode a tile of `instances` sharing a single prototype mesh via
/// `EXT_mesh_gpu_instancing`.
pub fn encode_instanced_glb(
    instances: &[InstanceRecord],
    center_lon: f64,
    center_lat: f64,
    center_ecef: [f64; 3],
    preset: PrototypePreset,
) -> Result<Vec<u8>> {
    if instances.is_empty() {
        bail!("Cannot encode empty instanced GLB");
    }
    let proto = build_prototype(preset);
    let (east, north, up) = enu_basis(center_lon, center_lat);

    let mut bin = Vec::with_capacity(
        proto.positions.len() * 16 + proto.indices.len() * 2 + instances.len() * 40,
    );

    // 1. Prototype POSITION (VEC3 f32)
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let off_pos = bin.len();
    for &p in &proto.positions {
        for c in 0..3 {
            pmin[c] = pmin[c].min(p[c]);
            pmax[c] = pmax[c].max(p[c]);
            bin.extend_from_slice(&p[c].to_le_bytes());
        }
    }
    let len_pos = bin.len() - off_pos;

    // 2. Prototype COLOR_0 (VEC4 u8 normalized)
    let off_col = bin.len();
    for &c in &proto.colors {
        bin.extend_from_slice(&c);
    }
    let len_col = bin.len() - off_col;

    // 3. Prototype indices (SCALAR u16)
    let off_idx = bin.len();
    for &idx in &proto.indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    let len_idx = bin.len() - off_idx;
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    // 4. Instance TRANSLATION (VEC3 f32 in tile-local glTF Y-up)
    let off_tr = bin.len();
    let mut tmin = [f32::INFINITY; 3];
    let mut tmax = [f32::NEG_INFINITY; 3];
    for inst in instances {
        let p = geodetic_to_ecef(inst.lon_deg, inst.lat_deg, inst.alt_m);
        let dx = p[0] - center_ecef[0];
        let dy = p[1] - center_ecef[1];
        let dz = p[2] - center_ecef[2];
        let gx = (dx * east[0] + dy * east[1] + dz * east[2]) as f32;
        let gy = (dx * up[0] + dy * up[1] + dz * up[2]) as f32;
        let gz = -(dx * north[0] + dy * north[1] + dz * north[2]) as f32;
        for (c, &val) in [gx, gy, gz].iter().enumerate() {
            tmin[c] = tmin[c].min(val);
            tmax[c] = tmax[c].max(val);
            bin.extend_from_slice(&val.to_le_bytes());
        }
    }
    let len_tr = bin.len() - off_tr;

    // 5. Instance ROTATION (VEC4 f32 quaternion around Y-up)
    let off_rot = bin.len();
    for inst in instances {
        let half = (inst.yaw_deg.to_radians()) * 0.5;
        let (s, c) = half.sin_cos();
        for v in [0.0f32, s, 0.0f32, c] {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    let len_rot = bin.len() - off_rot;

    // 6. Instance SCALE (VEC3 f32)
    let off_sc = bin.len();
    for inst in instances {
        let s = inst.scale.max(0.05);
        for _ in 0..3 {
            bin.extend_from_slice(&s.to_le_bytes());
        }
    }
    let len_sc = bin.len() - off_sc;
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let n_inst = instances.len();
    let gltf = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-instances" },
        "extensionsUsed": ["EXT_mesh_gpu_instancing"],
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{
            "mesh": 0,
            "extensions": {
                "EXT_mesh_gpu_instancing": {
                    "attributes": {
                        "TRANSLATION": 3,
                        "ROTATION": 4,
                        "SCALE": 5
                    }
                }
            }
        }],
        "materials": [{
            "pbrMetallicRoughness": {
                "metallicFactor": 0.0,
                "roughnessFactor": 0.85
            }
        }],
        "meshes": [{
            "primitives": [{
                "mode": 4,
                "attributes": { "POSITION": 0, "COLOR_0": 1 },
                "indices": 2,
                "material": 0
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": off_pos, "byteLength": len_pos, "target": 34962 },
            { "buffer": 0, "byteOffset": off_col, "byteLength": len_col, "target": 34962 },
            { "buffer": 0, "byteOffset": off_idx, "byteLength": len_idx, "target": 34963 },
            { "buffer": 0, "byteOffset": off_tr, "byteLength": len_tr },
            { "buffer": 0, "byteOffset": off_rot, "byteLength": len_rot },
            { "buffer": 0, "byteOffset": off_sc, "byteLength": len_sc }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": proto.positions.len(), "type": "VEC3", "min": pmin, "max": pmax },
            { "bufferView": 1, "componentType": 5121, "normalized": true, "count": proto.colors.len(), "type": "VEC4" },
            { "bufferView": 2, "componentType": 5123, "count": proto.indices.len(), "type": "SCALAR" },
            { "bufferView": 3, "componentType": 5126, "count": n_inst, "type": "VEC3", "min": tmin, "max": tmax },
            { "bufferView": 4, "componentType": 5126, "count": n_inst, "type": "VEC4" },
            { "bufferView": 5, "componentType": 5126, "count": n_inst, "type": "VEC3" }
        ]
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
    Ok(glb)
}

fn load_geojson_instances(
    path: &Path,
    default_alt_m: f64,
    default_scale: f32,
) -> Result<Vec<InstanceRecord>> {
    let raw = std::fs::read(path).with_context(|| format!("Cannot read '{}'", path.display()))?;
    let doc: Value = serde_json::from_slice(&raw)
        .with_context(|| format!("Invalid GeoJSON '{}'", path.display()))?;
    let features = doc
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("GeoJSON '{}' missing features array", path.display()))?;
    let mut out = Vec::new();
    for feat in features {
        let props = feat.get("properties");
        let yaw = props
            .and_then(|p| p.get("yaw").or_else(|| p.get("heading")))
            .and_then(Value::as_f64)
            .unwrap_or(0.0) as f32;
        let scale = props
            .and_then(|p| p.get("scale"))
            .and_then(Value::as_f64)
            .unwrap_or(default_scale as f64) as f32;
        let Some(geom) = feat.get("geometry") else {
            continue;
        };
        let gtype = geom.get("type").and_then(Value::as_str).unwrap_or("");
        let coords = geom.get("coordinates");
        match gtype {
            "Point" => {
                if let Some(arr) = coords.and_then(Value::as_array) {
                    if arr.len() >= 2 {
                        out.push(InstanceRecord {
                            lon_deg: arr[0].as_f64().unwrap_or(0.0),
                            lat_deg: arr[1].as_f64().unwrap_or(0.0),
                            alt_m: arr.get(2).and_then(Value::as_f64).unwrap_or(default_alt_m),
                            yaw_deg: yaw,
                            scale,
                        });
                    }
                }
            }
            "MultiPoint" => {
                if let Some(pts) = coords.and_then(Value::as_array) {
                    for pt in pts {
                        if let Some(arr) = pt.as_array() {
                            if arr.len() >= 2 {
                                out.push(InstanceRecord {
                                    lon_deg: arr[0].as_f64().unwrap_or(0.0),
                                    lat_deg: arr[1].as_f64().unwrap_or(0.0),
                                    alt_m: arr
                                        .get(2)
                                        .and_then(Value::as_f64)
                                        .unwrap_or(default_alt_m),
                                    yaw_deg: yaw,
                                    scale,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

struct DemGridSampler {
    bounds: GeoBounds,
    w: usize,
    h: usize,
    data: Vec<f32>,
    geoid: Option<std::sync::Arc<GeoidModel>>,
}

impl DemGridSampler {
    fn load(path: &Path, vertical_datum: VerticalDatumMode) -> Result<Self> {
        let w = 512usize;
        let h = 512usize;
        let (bounds, nodata_opt, bands) = DemMetadata::read_multiband_f32(path, w, h)?;
        let nodata = nodata_opt.unwrap_or(f64::NAN);
        let data: Vec<f32> = bands[0]
            .iter()
            .map(|&v| {
                if !v.is_finite() || (nodata.is_finite() && (v as f64 - nodata).abs() < 1e-6) {
                    f32::NAN
                } else {
                    v
                }
            })
            .collect();
        let geoid = match vertical_datum {
            VerticalDatumMode::Wgs84 => Some(GeoidModel::load(None)?),
            VerticalDatumMode::Preserve => None,
        };
        Ok(Self {
            bounds,
            w,
            h,
            data,
            geoid,
        })
    }

    fn sample(&self, lon: f64, lat: f64) -> Option<f64> {
        if lon < self.bounds.west
            || lon > self.bounds.east
            || lat < self.bounds.south
            || lat > self.bounds.north
        {
            return None;
        }
        let u = ((lon - self.bounds.west) / (self.bounds.east - self.bounds.west)).clamp(0.0, 1.0);
        let v =
            ((self.bounds.north - lat) / (self.bounds.north - self.bounds.south)).clamp(0.0, 1.0);
        let fx = u * (self.w - 1) as f64;
        let fy = v * (self.h - 1) as f64;
        let x0 = (fx.floor() as usize).min(self.w - 1);
        let y0 = (fy.floor() as usize).min(self.h - 1);
        let x1 = (x0 + 1).min(self.w - 1);
        let y1 = (y0 + 1).min(self.h - 1);
        let tx = fx - x0 as f64;
        let ty = fy - y0 as f64;
        let s00 = self.data[y0 * self.w + x0] as f64;
        let s10 = self.data[y0 * self.w + x1] as f64;
        let s01 = self.data[y1 * self.w + x0] as f64;
        let s11 = self.data[y1 * self.w + x1] as f64;
        if !s00.is_finite() || !s10.is_finite() || !s01.is_finite() || !s11.is_finite() {
            return None;
        }
        let top = s00 * (1.0 - tx) + s10 * tx;
        let bot = s01 * (1.0 - tx) + s11 * tx;
        let ortho = top * (1.0 - ty) + bot * ty;
        let und = self
            .geoid
            .as_ref()
            .map(|g| g.undulation_m(lon, lat))
            .unwrap_or(0.0);
        Some(ortho + und)
    }
}

/// Build an OGC 3D Tiles 1.1 `EXT_mesh_gpu_instancing` directory from a
/// GeoJSON point input.
pub fn build_instances_tileset(cfg: &InstanceConfig) -> Result<InstanceStats> {
    let mut records = load_geojson_instances(&cfg.input, cfg.default_alt_m, cfg.default_scale)?;
    if records.is_empty() {
        bail!(
            "No Point/MultiPoint geometries found in '{}'",
            cfg.input.display()
        );
    }
    if let Some(ref dem_path) = cfg.dem {
        let sampler = DemGridSampler::load(dem_path, cfg.vertical_datum)?;
        for r in &mut records {
            if let Some(h) = sampler.sample(r.lon_deg, r.lat_deg) {
                r.alt_m = h;
            }
        }
    }

    let z = cfg.leaf_zoom.clamp(10, 20);
    let mut by_tile: BTreeMap<TileCoord, Vec<InstanceRecord>> = BTreeMap::new();
    let mut g_bounds = GeoBounds {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };
    let mut g_min_h = f64::INFINITY;
    let mut g_max_h = f64::NEG_INFINITY;

    for r in &records {
        g_bounds.west = g_bounds.west.min(r.lon_deg);
        g_bounds.south = g_bounds.south.min(r.lat_deg);
        g_bounds.east = g_bounds.east.max(r.lon_deg);
        g_bounds.north = g_bounds.north.max(r.lat_deg);
        g_min_h = g_min_h.min(r.alt_m);
        g_max_h = g_max_h.max(r.alt_m + 10.0 * r.scale as f64);
        let deg = TileCoord::tile_deg(z);
        let x = ((r.lon_deg + 180.0) / deg)
            .floor()
            .clamp(0.0, (TileCoord::nx(z) - 1) as f64) as u32;
        let y = ((r.lat_deg + 90.0) / deg)
            .floor()
            .clamp(0.0, (TileCoord::ny(z) - 1) as f64) as u32;
        let coord = TileCoord::new(z, x, y);
        by_tile.entry(coord).or_default().push(r.clone());
    }

    std::fs::create_dir_all(&cfg.output)?;
    let mut children = Vec::with_capacity(by_tile.len());
    let mut total_bytes = 0usize;

    for (coord, list) in &by_tile {
        let tb = coord.bounds();
        let (clon, clat) = tb.center();
        let mean_alt = list.iter().map(|r| r.alt_m).sum::<f64>() / list.len() as f64;
        let center_ecef = geodetic_to_ecef(clon, clat, mean_alt);
        let glb = encode_instanced_glb(list, clon, clat, center_ecef, cfg.preset)?;
        total_bytes += glb.len();

        let rel = format!("{}/{}/{}.glb", coord.z, coord.x, coord.y);
        let dst = cfg.output.join(&rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(&dst, &glb)?;

        let min_h = list.iter().map(|r| r.alt_m).fold(f64::INFINITY, f64::min) - 1.0;
        let max_h = list
            .iter()
            .map(|r| r.alt_m + 10.0 * r.scale as f64)
            .fold(f64::NEG_INFINITY, f64::max)
            + 1.0;
        children.push(json!({
            "boundingVolume": {
                "region": [
                    tb.west.to_radians(),
                    tb.south.to_radians(),
                    tb.east.to_radians(),
                    tb.north.to_radians(),
                    min_h,
                    max_h
                ]
            },
            "geometricError": 0.0,
            "refine": "ADD",
            "transform": enu_to_ecef_mat4(clon, clat, center_ecef),
            "content": { "uri": rel }
        }));
    }

    let ts = json!({
        "asset": { "version": "1.1", "generator": "cesium-tiler build-instances" },
        "geometricError": 256.0,
        "root": {
            "boundingVolume": {
                "region": [
                    g_bounds.west.to_radians(),
                    g_bounds.south.to_radians(),
                    g_bounds.east.to_radians(),
                    g_bounds.north.to_radians(),
                    g_min_h - 1.0,
                    g_max_h + 1.0
                ]
            },
            "geometricError": 256.0,
            "refine": "ADD",
            "children": children
        }
    });
    std::fs::write(
        cfg.output.join("tileset.json"),
        serde_json::to_string_pretty(&ts)?,
    )?;

    Ok(InstanceStats {
        instance_count: records.len(),
        tiles_written: by_tile.len(),
        total_glb_bytes: total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_ext_mesh_gpu_instancing_glb() {
        let recs: Vec<InstanceRecord> = (0..200)
            .map(|i| InstanceRecord {
                lon_deg: 2.29 + (i as f64) * 1e-5,
                lat_deg: 48.858 + ((i % 10) as f64) * 1e-5,
                alt_m: 35.0,
                yaw_deg: (i as f32) * 15.0,
                scale: 1.0,
            })
            .collect();
        let center = geodetic_to_ecef(2.29, 48.858, 35.0);
        let glb = encode_instanced_glb(&recs, 2.29, 48.858, center, PrototypePreset::Tree).unwrap();
        assert_eq!(&glb[..4], b"glTF");
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        assert_eq!(doc["extensionsUsed"], json!(["EXT_mesh_gpu_instancing"]));
        assert_eq!(doc["accessors"][3]["count"], 200);
        // 200 trees in a single GLB should stay tiny (~10 KiB vs >200 KiB duplicated)
        assert!(glb.len() < 16_000, "glb len = {}", glb.len());
    }
}
