//! Binary glTF 2.0 (`.glb` `mode: 0` `POINTS`) encoder implementing the Khronos
//! `KHR_gaussian_splatting` extension for CesiumJS and OGC 3D Tiles 1.1.

use super::math::{ecef_to_tile_yup_quat, enu_to_ecef_basis, quat_mul, srgb_to_linear, SH_C0};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

/// Fully resolved splat ready for tile aggregation and `.glb` serialization.
#[derive(Debug, Clone)]
pub struct SplatTileRecord {
    /// Center coordinates `(X, Y, Z)` in WGS84 ECEF meters.
    pub ecef: [f64; 3],
    /// Cached WGS84 ellipsoid altitude (meters) of `ecef`, avoiding repeated ECEF->geodetic conversions.
    pub alt: f64,
    /// Strictly positive linear semi-axis radii `(sx, sy, sz)` in meters.
    pub scale: [f32; 3],
    /// Unit quaternion `[x, y, z, w]` oriented in WGS84 ECEF.
    pub rot_ecef: [f32; 4],
    /// Linear alpha opacity clamped to `[0.0, 1.0]`.
    pub opacity: f32,
    /// Degree-0 DC spherical harmonic RGB coefficients.
    pub sh_dc: [f32; 3],
    /// Interleaved higher-order SH RGB triplets (`0`, `3`, `8`, or `15`).
    pub sh_rest: Vec<[f32; 3]>,
    /// Visual importance rank `opacity * cbrt(volume)` used during LOD decimation/merging.
    pub importance: f32,
}

/// Encode `splats` into a valid `.glb` payload with `KHR_gaussian_splatting` attributes
/// (`POSITION`, `COLOR_0` fallback, `SCALE`, `ROTATION`, `OPACITY`, and `SH_DEGREE_*_COEF_*`),
/// expressed in the tile's ENU-aligned glTF Y-up frame `(east, up, -north)`.
pub fn encode_splats_glb(
    splats: &[SplatTileRecord],
    center_lon: f64,
    center_lat: f64,
    center_ecef: [f64; 3],
    sh_degree: u8,
) -> Result<Vec<u8>> {
    if splats.is_empty() {
        bail!("Cannot encode empty splat GLB tile");
    }
    let n = splats.len();
    let deg_clamped = sh_degree.min(3);
    let needed_rest = match deg_clamped {
        0 => 0,
        1 => 3,
        2 => 8,
        _ => 15,
    };

    let mut bin: Vec<u8> = Vec::with_capacity(n * (56 + needed_rest * 12));
    let mut buffer_views: Vec<Value> = Vec::with_capacity(8 + needed_rest);
    let mut accessors: Vec<Value> = Vec::with_capacity(8 + needed_rest);

    let mut push_attr = |bytes: &[u8],
                         comp_type: u32,
                         normalized: bool,
                         acc_type: &str,
                         min_max: Option<([f32; 3], [f32; 3])>|
     -> usize {
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let off = bin.len();
        bin.extend_from_slice(bytes);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": bytes.len(),
            "target": 34962
        }));
        let mut acc = Map::new();
        acc.insert("bufferView".into(), json!(bv_idx));
        acc.insert("componentType".into(), json!(comp_type));
        if normalized {
            acc.insert("normalized".into(), json!(true));
        }
        acc.insert("count".into(), json!(n));
        acc.insert("type".into(), json!(acc_type));
        if let Some((amin, amax)) = min_max {
            acc.insert("min".into(), json!(amin));
            acc.insert("max".into(), json!(amax));
        }
        let acc_idx = accessors.len();
        accessors.push(Value::Object(acc));
        acc_idx
    };

    // 1. POSITION (VEC3 f32 in tile-local ENU-aligned glTF Y-up: [east, up, -north])
    let (east, north, up) = enu_to_ecef_basis(center_lon, center_lat);
    let q_ecef_to_yup = ecef_to_tile_yup_quat(center_lon, center_lat);
    let mut pos_bytes = Vec::with_capacity(n * 12);
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    for s in splats {
        let dx = s.ecef[0] - center_ecef[0];
        let dy = s.ecef[1] - center_ecef[1];
        let dz = s.ecef[2] - center_ecef[2];
        let gx = (dx * east[0] + dy * east[1] + dz * east[2]) as f32;
        let gy = (dx * up[0] + dy * up[1] + dz * up[2]) as f32;
        let gz = -(dx * north[0] + dy * north[1] + dz * north[2]) as f32;
        pmin[0] = pmin[0].min(gx);
        pmin[1] = pmin[1].min(gy);
        pmin[2] = pmin[2].min(gz);
        pmax[0] = pmax[0].max(gx);
        pmax[1] = pmax[1].max(gy);
        pmax[2] = pmax[2].max(gz);
        pos_bytes.extend_from_slice(&gx.to_le_bytes());
        pos_bytes.extend_from_slice(&gy.to_le_bytes());
        pos_bytes.extend_from_slice(&gz.to_le_bytes());
    }
    let acc_pos = push_attr(&pos_bytes, 5126, false, "VEC3", Some((pmin, pmax)));

    // 2. COLOR_0 fallback (VEC4 u8 normalized linear, for standard glTF POINTS fallback)
    let mut col_bytes = Vec::with_capacity(n * 4);
    for s in splats {
        let r = (srgb_to_linear(0.5 + SH_C0 * s.sh_dc[0]) * 255.0).round() as u8;
        let g = (srgb_to_linear(0.5 + SH_C0 * s.sh_dc[1]) * 255.0).round() as u8;
        let b = (srgb_to_linear(0.5 + SH_C0 * s.sh_dc[2]) * 255.0).round() as u8;
        let a = (s.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        col_bytes.extend_from_slice(&[r, g, b, a]);
    }
    let acc_col = push_attr(&col_bytes, 5121, true, "VEC4", None);

    // 3. KHR_gaussian_splatting:SCALE (VEC3 f32 linear positive radii)
    let mut scale_bytes = Vec::with_capacity(n * 12);
    for s in splats {
        for &v in &s.scale {
            scale_bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    let acc_scale = push_attr(&scale_bytes, 5126, false, "VEC3", None);

    // 4. KHR_gaussian_splatting:ROTATION (VEC4 f32 unit quaternion [x, y, z, w] in tile-local glTF Y-up)
    let mut rot_bytes = Vec::with_capacity(n * 16);
    for s in splats {
        let rot_local = quat_mul(q_ecef_to_yup, s.rot_ecef);
        for &v in &rot_local {
            rot_bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    let acc_rot = push_attr(&rot_bytes, 5126, false, "VEC4", None);

    // 5. KHR_gaussian_splatting:OPACITY (SCALAR f32 linear [0, 1])
    let mut op_bytes = Vec::with_capacity(n * 4);
    for s in splats {
        op_bytes.extend_from_slice(&s.opacity.to_le_bytes());
    }
    let acc_op = push_attr(&op_bytes, 5126, false, "SCALAR", None);

    // 6. KHR_gaussian_splatting:SH_DEGREE_0_COEF_0 (VEC3 f32)
    let mut sh0_bytes = Vec::with_capacity(n * 12);
    for s in splats {
        for &v in &s.sh_dc {
            sh0_bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    let acc_sh0 = push_attr(&sh0_bytes, 5126, false, "VEC3", None);

    let mut attrs = Map::new();
    attrs.insert("POSITION".into(), json!(acc_pos));
    attrs.insert("COLOR_0".into(), json!(acc_col));
    attrs.insert("KHR_gaussian_splatting:SCALE".into(), json!(acc_scale));
    attrs.insert("KHR_gaussian_splatting:ROTATION".into(), json!(acc_rot));
    attrs.insert("KHR_gaussian_splatting:OPACITY".into(), json!(acc_op));
    attrs.insert(
        "KHR_gaussian_splatting:SH_DEGREE_0_COEF_0".into(),
        json!(acc_sh0),
    );

    // 7. Higher-order Spherical Harmonics bands SH_DEGREE_{1..=3}_COEF_{m}
    let mut band_start = 0usize;
    for deg in 1..=deg_clamped {
        let band_len = 2 * usize::from(deg) + 1;
        for m in 0..band_len {
            let coef_idx = band_start + m;
            let mut coef_bytes = Vec::with_capacity(n * 12);
            for s in splats {
                let triplet = s.sh_rest.get(coef_idx).copied().unwrap_or([0.0; 3]);
                for &v in &triplet {
                    coef_bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            let acc_sh = push_attr(&coef_bytes, 5126, false, "VEC3", None);
            attrs.insert(
                format!("KHR_gaussian_splatting:SH_DEGREE_{deg}_COEF_{m}"),
                json!(acc_sh),
            );
        }
        band_start += band_len;
    }

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let json_val = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-splats" },
        "extensionsUsed": ["KHR_gaussian_splatting"],
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{
            "primitives": [{
                "mode": 0,
                "attributes": Value::Object(attrs),
                "extensions": {
                    "KHR_gaussian_splatting": {
                        "kernel": "ellipse",
                        "colorSpace": "srgb_rec709_display",
                        "sortingMethod": "cameraDistance",
                        "projection": "perspective"
                    }
                }
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": buffer_views,
        "accessors": accessors
    });

    let mut json_bytes = serde_json::to_vec(&json_val)?;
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
