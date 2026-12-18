//! Binary glTF 2.0 (`.glb` `mode: 0` `POINTS`) encoder implementing the Khronos
//! `KHR_gaussian_splatting` extension for CesiumJS and OGC 3D Tiles 1.1.
//!
//! Each tile carries the raw `KHR_gaussian_splatting` attributes
//! (`POSITION`, `COLOR_0`, `SCALE`, `ROTATION`, `OPACITY`, and
//! `SH_DEGREE_{1..3}` for higher bands) **and**, as the first `bufferView` of
//! the binary chunk, a gzip-compressed SPZ v3 blob declared through the nested
//! `KHR_gaussian_splatting_compression_spz_2` primitive extension. CesiumJS
//! 1.140 only rasterizes Gaussian splats from the SPZ payload (it substitutes
//! the decoded arrays for `POSITION`/`SCALE`/`ROTATION`/`COLOR_0`/`SH_DEGREE_*`),
//! while viewers without the extension fall back to rendering the raw
//! attributes as `POINTS`. The SPZ blob must occupy `bufferView` 0 because
//! CesiumJS's SPZ loader hardcodes that index; see [`super::spz`] for the
//! codec and its coordinate invariants.

use super::math::{ecef_to_tile_yup_quat, enu_to_ecef_basis, quat_mul, srgb_to_linear, SH_C0};
use super::spz::{encode_spz_v3, SpzSplat};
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

/// Convert a linear opacity in `[0, 1]` to its SPZ logit domain value.
///
/// The value is clamped away from the `0`/`1` poles so the logarithm stays
/// finite; the SPZ wrapper applies the sigmoid on decode.
fn opacity_to_logit(opacity: f32) -> f32 {
    let a = opacity.clamp(1e-4, 1.0 - 1e-4);
    (a / (1.0 - a)).ln()
}

/// Encode `splats` into a valid `.glb` payload with `KHR_gaussian_splatting`
/// attributes (`POSITION`, `COLOR_0`, `SCALE`, `ROTATION`, `OPACITY`, and
/// `SH_DEGREE_{1..3}_COEF_*` when `sh_degree >= 1`), expressed in the
/// tile's ENU-aligned glTF Y-up frame `(east, up, -north)`, plus a nested
/// `KHR_gaussian_splatting_compression_spz_2` extension whose `bufferView`
/// (index `0`, the first bytes of the binary chunk) holds the SPZ v3 blob
/// produced by [`super::spz::encode_spz_v3`].
///
/// The spec-required degree-0 `SH_DEGREE_0_COEF_0` attribute is deliberately
/// omitted while the SPZ blob is present: the DC coefficients travel inside
/// the SPZ `colors` block, and CesiumJS 1.140's SPZ attribute routing
/// (`processSpz`/`kOe`) misroutes a degree-0 SH attribute decoded from SPZ
/// (its band-offset table is indexed by `degree - 1`, so degree 0 yields an
/// undefined offset and NaN colours), which renders the splats invisible
/// without raising an error. `COLOR_0` remains as the decoded-colour fallback
/// for viewers without the SPZ extension. This loader workaround is verified
/// against CesiumJS 1.140 headless captures (see module tests).
pub fn encode_splats_glb(
    splats: &[SplatTileRecord],
    center_lon: f64,
    center_lat: f64,
    center_ecef: [f64; 3],
    sh_degree: u8,
) -> Result<Vec<u8>> {
    encode_splats_glb_with_options(
        splats,
        center_lon,
        center_lat,
        center_ecef,
        sh_degree,
        false,
    )
}

/// Encode `splats` into a `.glb` payload with `KHR_gaussian_splatting` and
/// `KHR_gaussian_splatting_compression_spz_2`.
///
/// When `spz_only` is `false` (default), raw `POINTS` attributes (`POSITION`,
/// `COLOR_0`, `SCALE`, `ROTATION`, `OPACITY`, `SH_DEGREE_*`) are emitted alongside
/// the SPZ v3 `bufferView` 0 fallback. When `spz_only` is `true`, only the
/// compact SPZ v3 `bufferView` 0 is written into the binary chunk (with
/// `extensionsRequired` set), reducing `.glb` payload size by ~5–10x for
/// SPZ-capable viewers (CesiumJS 1.140+, Cesium for Unreal/Unity).
pub fn encode_splats_glb_with_options(
    splats: &[SplatTileRecord],
    center_lon: f64,
    center_lat: f64,
    center_ecef: [f64; 3],
    sh_degree: u8,
    spz_only: bool,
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

    // Resolve every splat once into the tile-local glTF Y-up frame; both the
    // raw attributes and the SPZ blob consume these exact same values.
    let (east, north, up) = enu_to_ecef_basis(center_lon, center_lat);
    let q_ecef_to_yup = ecef_to_tile_yup_quat(center_lon, center_lat);
    let mut positions_local: Vec<[f32; 3]> = Vec::with_capacity(n);
    let mut rotations_local: Vec<[f32; 4]> = Vec::with_capacity(n);
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    for s in splats {
        let dx = s.ecef[0] - center_ecef[0];
        let dy = s.ecef[1] - center_ecef[1];
        let dz = s.ecef[2] - center_ecef[2];
        let gx = (dx * east[0] + dy * east[1] + dz * east[2]) as f32;
        let gy = (dx * up[0] + dy * up[1] + dz * up[2]) as f32;
        let gz = -(dx * north[0] + dy * north[1] + dz * north[2]) as f32;
        for c in 0..3 {
            pmin[c] = pmin[c].min([gx, gy, gz][c]);
            pmax[c] = pmax[c].max([gx, gy, gz][c]);
        }
        positions_local.push([gx, gy, gz]);
        rotations_local.push(quat_mul(q_ecef_to_yup, s.rot_ecef));
    }

    let spz_splats: Vec<SpzSplat<'_>> = splats
        .iter()
        .zip(&positions_local)
        .zip(&rotations_local)
        .map(|((s, &position), &rotation)| SpzSplat {
            position,
            scale_log: s.scale.map(|v| v.max(1e-9).ln()),
            rotation,
            opacity_logit: opacity_to_logit(s.opacity),
            sh_dc: s.sh_dc,
            sh_rest: &s.sh_rest,
        })
        .collect();
    let spz_blob = encode_spz_v3(&spz_splats, deg_clamped)?;

    let mut bin: Vec<u8> = if spz_only {
        Vec::with_capacity(spz_blob.len() + 4)
    } else {
        Vec::with_capacity(spz_blob.len() + n * (56 + needed_rest * 12))
    };
    let mut buffer_views: Vec<Value> =
        Vec::with_capacity(if spz_only { 1 } else { 9 + needed_rest });
    let mut accessors: Vec<Value> = Vec::with_capacity(if spz_only { 1 } else { 9 + needed_rest });

    // bufferView 0: the SPZ blob. CesiumJS's SPZ loader reads bufferView 0
    // directly (ignoring the declared index), so no accessor and no
    // `target` may precede or reference it here.
    bin.extend_from_slice(&spz_blob);
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": 0,
        "byteLength": spz_blob.len()
    }));

    let mut attrs = Map::new();
    if spz_only {
        // CesiumJS 1.145 `GltfSpzLoader` (`getSpzInfoFromGltf`) requires the
        // splat attributes (`POSITION`, `COLOR_0`, `SCALE`, `ROTATION`,
        // `OPACITY`, and `SH_DEGREE_{1..=deg}_COEF_{m}`) to be declared on the
        // primitive so it can resolve `numPoints` and `shDegree`, while
        // omitting `bufferView` keeps the BIN chunk strictly SPZ-only.
        let mut push_bufferless = |comp_type: u32,
                                   normalized: bool,
                                   acc_type: &str,
                                   min_max: Option<([f32; 3], [f32; 3])>|
         -> usize {
            let mut acc = Map::new();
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
            let idx = accessors.len();
            accessors.push(Value::Object(acc));
            idx
        };
        let acc_pos = push_bufferless(5126, false, "VEC3", Some((pmin, pmax)));
        let acc_col = push_bufferless(5121, true, "VEC4", None);
        let acc_scale = push_bufferless(5126, false, "VEC3", None);
        let acc_rot = push_bufferless(5126, false, "VEC4", None);
        let acc_op = push_bufferless(5126, false, "SCALAR", None);
        attrs.insert("POSITION".into(), json!(acc_pos));
        attrs.insert("COLOR_0".into(), json!(acc_col));
        attrs.insert("KHR_gaussian_splatting:SCALE".into(), json!(acc_scale));
        attrs.insert("KHR_gaussian_splatting:ROTATION".into(), json!(acc_rot));
        attrs.insert("KHR_gaussian_splatting:OPACITY".into(), json!(acc_op));
        for deg in 1..=deg_clamped {
            let band_len = 2 * usize::from(deg) + 1;
            for m in 0..band_len {
                let acc_sh = push_bufferless(5126, false, "VEC3", None);
                attrs.insert(
                    format!("KHR_gaussian_splatting:SH_DEGREE_{deg}_COEF_{m}"),
                    json!(acc_sh),
                );
            }
        }
    } else {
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
        let mut pos_bytes = Vec::with_capacity(n * 12);
        for p in &positions_local {
            for &v in p {
                pos_bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        let acc_pos = push_attr(&pos_bytes, 5126, false, "VEC3", Some((pmin, pmax)));

        // 2. COLOR_0 (VEC4 u8 normalized linear): POINTS-rendering fallback derived
        //    from the degree-0 (DC) colour.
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
        for q in &rotations_local {
            for &v in q {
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

        // 6. The degree-0 (DC) coefficients are carried by the SPZ `colors` block
        //    (and by the derived `COLOR_0` fallback above); the raw
        //    `SH_DEGREE_0_COEF_0` attribute is omitted in SPZ mode because
        //    CesiumJS 1.140 misroutes degree-0 SH decoded from SPZ (see the
        //    `encode_splats_glb` docs). Higher bands below stay raw attributes.

        attrs.insert("POSITION".into(), json!(acc_pos));
        attrs.insert("COLOR_0".into(), json!(acc_col));
        attrs.insert("KHR_gaussian_splatting:SCALE".into(), json!(acc_scale));
        attrs.insert("KHR_gaussian_splatting:ROTATION".into(), json!(acc_rot));
        attrs.insert("KHR_gaussian_splatting:OPACITY".into(), json!(acc_op));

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
    }

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let mut root_map = Map::new();
    root_map.insert(
        "asset".into(),
        json!({ "version": "2.0", "generator": "cesium-tiler build-splats" }),
    );
    root_map.insert(
        "extensionsUsed".into(),
        json!([
            "KHR_gaussian_splatting",
            "KHR_gaussian_splatting_compression_spz_2"
        ]),
    );
    if spz_only {
        root_map.insert(
            "extensionsRequired".into(),
            json!([
                "KHR_gaussian_splatting",
                "KHR_gaussian_splatting_compression_spz_2"
            ]),
        );
    }
    root_map.insert("scene".into(), json!(0));
    root_map.insert("scenes".into(), json!([{ "nodes": [0] }]));
    root_map.insert("nodes".into(), json!([{ "mesh": 0 }]));
    root_map.insert(
        "meshes".into(),
        json!([{
            "primitives": [{
                "mode": 0,
                "attributes": Value::Object(attrs),
                "extensions": {
                    "KHR_gaussian_splatting": {
                        "kernel": "ellipse",
                        "colorSpace": "srgb_rec709_display",
                        "sortingMethod": "cameraDistance",
                        "projection": "perspective",
                        "extensions": {
                            "KHR_gaussian_splatting_compression_spz_2": { "bufferView": 0 }
                        }
                    }
                }
            }]
        }]),
    );
    root_map.insert("buffers".into(), json!([{ "byteLength": bin.len() }]));
    root_map.insert("bufferViews".into(), Value::Array(buffer_views));
    root_map.insert("accessors".into(), Value::Array(accessors));
    let json_val = Value::Object(root_map);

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
