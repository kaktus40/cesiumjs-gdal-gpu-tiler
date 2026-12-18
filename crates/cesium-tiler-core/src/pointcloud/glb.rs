//! glTF 2.0 `.glb` encoder for point-cloud tiles (`mode: 0` POINTS).

use super::{LasPoint, PointCloudAttributes};
use crate::ellipsoid::geodetic_to_ecef;
use crate::meshopt_codec::{encode_meshopt_vertices, MeshCompression};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Encoding options for a point-cloud `.glb` tile.
#[derive(Debug, Clone)]
pub(crate) struct PointCloudGlbOptions {
    /// Geometry compression mode (`None`, `Quantize`, `Meshopt`, or `Draco`).
    pub compression: MeshCompression,
    /// Metric precision target (meters) for Draco `POSITION` quantization.
    pub draco_precision_meters: f32,
    /// Selected per-point attributes for `EXT_structural_metadata`.
    pub attributes: PointCloudAttributes,
    /// Omit `COLOR_0` vertex attribute.
    pub discard_rgb: bool,
}

impl Default for PointCloudGlbOptions {
    fn default() -> Self {
        Self {
            compression: MeshCompression::Quantize,
            draco_precision_meters: 0.005,
            attributes: PointCloudAttributes::default(),
            discard_rgb: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MetaRowKey {
    classification: u8,
    intensity: u16,
    return_number: u8,
    number_of_returns: u8,
    point_source_id: u16,
    user_data: u8,
    gps_time_bits: u64,
}

/// Encode a point-cloud tile with default attribute retention.
#[cfg(test)]
pub(crate) fn encode_pointcloud_glb(
    pts: &[LasPoint],
    center_ecef: [f64; 3],
    compression: MeshCompression,
) -> Result<Vec<u8>> {
    encode_pointcloud_glb_with_options(
        pts,
        center_ecef,
        &PointCloudGlbOptions {
            compression,
            ..PointCloudGlbOptions::default()
        },
    )
}

/// Encode a point-cloud tile with explicit compression and attribute-pruning options.
pub(crate) fn encode_pointcloud_glb_with_options(
    pts: &[LasPoint],
    center_ecef: [f64; 3],
    opts: &PointCloudGlbOptions,
) -> Result<Vec<u8>> {
    let n = pts.len();
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut local_pos: Vec<[f32; 3]> = Vec::with_capacity(n);

    for p in pts {
        let [ex, ey, ez] = geodetic_to_ecef(p.lon, p.lat, p.z_m);
        let gx = (ex - center_ecef[0]) as f32;
        let gy = (ez - center_ecef[2]) as f32;
        let gz = -(ey - center_ecef[1]) as f32;
        for (c, v) in [gx, gy, gz].into_iter().enumerate() {
            pmin[c] = pmin[c].min(v);
            pmax[c] = pmax[c].max(v);
        }
        local_pos.push([gx, gy, gz]);
    }

    let colors: Option<Vec<[u8; 4]>> = if opts.discard_rgb {
        None
    } else {
        Some(
            pts.iter()
                .map(|p| {
                    let lr = (crate::splats::math::srgb_to_linear(p.rgb[0] as f32 / 255.0) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let lg = (crate::splats::math::srgb_to_linear(p.rgb[1] as f32 / 255.0) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let lb = (crate::splats::math::srgb_to_linear(p.rgb[2] as f32 / 255.0) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    [lr, lg, lb, 255]
                })
                .collect(),
        )
    };

    let attr_sel = opts.attributes;
    let has_meta = attr_sel.any_enabled();

    let (fids, pairs): (Vec<u32>, Vec<MetaRowKey>) = if has_meta {
        let mut pair_map: HashMap<MetaRowKey, u32> = HashMap::new();
        let mut pairs = Vec::new();
        let mut fids = Vec::with_capacity(n);
        for p in pts {
            let key = MetaRowKey {
                classification: if attr_sel.classification {
                    p.classification
                } else {
                    0
                },
                intensity: if attr_sel.intensity { p.intensity } else { 0 },
                return_number: if attr_sel.return_number {
                    p.return_number
                } else {
                    0
                },
                number_of_returns: if attr_sel.number_of_returns {
                    p.number_of_returns
                } else {
                    0
                },
                point_source_id: if attr_sel.point_source_id {
                    p.point_source_id
                } else {
                    0
                },
                user_data: if attr_sel.user_data { p.user_data } else { 0 },
                gps_time_bits: if attr_sel.gps_time {
                    p.gps_time.to_bits()
                } else {
                    0
                },
            };
            let id = if let Some(&id) = pair_map.get(&key) {
                id
            } else {
                let id = pairs.len() as u32;
                pair_map.insert(key, id);
                pairs.push(key);
                id
            };
            fids.push(id);
        }
        (fids, pairs)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut bin: Vec<u8> = Vec::with_capacity(n * 16);
    let mut buffer_views: Vec<Value> = Vec::new();
    let mut accessors: Vec<Value> = Vec::new();
    let mut prim_attrs = Map::new();
    let mut fallback_bytes = 0usize;
    let use_meshopt = opts.compression == MeshCompression::Meshopt;
    let use_draco = opts.compression == MeshCompression::Draco;
    let quantize = matches!(
        opts.compression,
        MeshCompression::Quantize | MeshCompression::Meshopt
    );

    if use_draco {
        let span = (pmax[0] - pmin[0])
            .max(pmax[1] - pmin[1])
            .max(pmax[2] - pmin[2])
            .max(1e-3);
        let pos_bits =
            crate::draco_codec::quantization_bits_for_precision(span, opts.draco_precision_meters);
        let enc = crate::draco_codec::encode_draco_pointcloud(
            &local_pos,
            colors.as_deref(),
            if has_meta { Some(&fids) } else { None },
            pos_bits,
            7,
        )?;
        let drc_len = enc.drc_bytes.len();
        bin.extend_from_slice(&enc.drc_bytes);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let bv_drc = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": 0,
            "byteLength": drc_len
        }));

        let acc_pos = accessors.len();
        accessors.push(json!({
            "componentType": 5126,
            "count": n,
            "type": "VEC3",
            "min": pmin,
            "max": pmax
        }));
        prim_attrs.insert("POSITION".into(), json!(acc_pos));

        let mut draco_attrs = Map::new();
        draco_attrs.insert("POSITION".into(), json!(enc.position_id));

        if let Some(cid) = enc.color_id {
            let acc_col = accessors.len();
            accessors.push(json!({
                "componentType": 5121,
                "normalized": true,
                "count": n,
                "type": "VEC4"
            }));
            prim_attrs.insert("COLOR_0".into(), json!(acc_col));
            draco_attrs.insert("COLOR_0".into(), json!(cid));
        }
        if let Some(fid_draco) = enc.feature_id {
            let acc_fid = accessors.len();
            accessors.push(json!({
                "componentType": 5125,
                "count": n,
                "type": "SCALAR"
            }));
            prim_attrs.insert("_FEATURE_ID_0".into(), json!(acc_fid));
            draco_attrs.insert("_FEATURE_ID_0".into(), json!(fid_draco));
        }

        finalize_pointcloud_glb(
            json!({ "mesh": 0 }),
            Some((bv_drc, draco_attrs)),
            prim_attrs,
            accessors,
            buffer_views,
            bin,
            0,
            false,
            false,
            &pairs,
            attr_sel,
        )
    } else {
        let node = if quantize {
            let max_span = (pmax[0] - pmin[0])
                .max(pmax[1] - pmin[1])
                .max(pmax[2] - pmin[2])
                .max(1e-6);
            let inv_span = 1.0 / max_span;
            let mut qmin = [u16::MAX; 3];
            let mut qmax = [0u16; 3];
            let mut qpos_bytes = Vec::with_capacity(n * 8);
            for &[gx, gy, gz] in &local_pos {
                let qx = (((gx - pmin[0]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                let qy = (((gy - pmin[1]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                let qz = (((gz - pmin[2]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                for (c, q) in [qx, qy, qz].into_iter().enumerate() {
                    qmin[c] = qmin[c].min(q);
                    qmax[c] = qmax[c].max(q);
                }
                qpos_bytes.extend_from_slice(&qx.to_le_bytes());
                qpos_bytes.extend_from_slice(&qy.to_le_bytes());
                qpos_bytes.extend_from_slice(&qz.to_le_bytes());
                qpos_bytes.extend_from_slice(&0u16.to_le_bytes());
            }
            let bv_pos = push_vertex_bv(
                &qpos_bytes,
                n,
                8,
                use_meshopt,
                &mut bin,
                &mut fallback_bytes,
                &mut buffer_views,
            )?;
            let acc_pos = accessors.len();
            accessors.push(json!({
                "bufferView": bv_pos,
                "componentType": 5123,
                "normalized": true,
                "count": n,
                "type": "VEC3",
                "min": qmin,
                "max": qmax
            }));
            prim_attrs.insert("POSITION".into(), json!(acc_pos));
            json!({ "mesh": 0, "translation": pmin, "scale": [max_span, max_span, max_span] })
        } else {
            let off_pos = bin.len();
            for &[gx, gy, gz] in &local_pos {
                bin.extend_from_slice(&gx.to_le_bytes());
                bin.extend_from_slice(&gy.to_le_bytes());
                bin.extend_from_slice(&gz.to_le_bytes());
            }
            let bv_pos = buffer_views.len();
            buffer_views.push(json!({
                "buffer": 0,
                "byteOffset": off_pos,
                "byteLength": bin.len() - off_pos,
                "target": 34962
            }));
            let acc_pos = accessors.len();
            accessors.push(json!({
                "bufferView": bv_pos,
                "componentType": 5126,
                "count": n,
                "type": "VEC3",
                "min": pmin,
                "max": pmax
            }));
            prim_attrs.insert("POSITION".into(), json!(acc_pos));
            json!({ "mesh": 0 })
        };

        if let Some(cols) = &colors {
            let col_bytes: Vec<u8> = cols.iter().flat_map(|c| *c).collect();
            let bv_col = push_vertex_bv(
                &col_bytes,
                n,
                4,
                use_meshopt,
                &mut bin,
                &mut fallback_bytes,
                &mut buffer_views,
            )?;
            let acc_col = accessors.len();
            accessors.push(json!({
                "bufferView": bv_col,
                "componentType": 5121,
                "normalized": true,
                "count": n,
                "type": "VEC4"
            }));
            prim_attrs.insert("COLOR_0".into(), json!(acc_col));
        }

        if has_meta {
            let use_u16 = pairs.len() <= 65_535;
            let off_fid = bin.len();
            if use_u16 {
                for &fid in &fids {
                    bin.extend_from_slice(&(fid as u16).to_le_bytes());
                }
            } else {
                for &fid in &fids {
                    bin.extend_from_slice(&fid.to_le_bytes());
                }
            }
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let bv_fid = buffer_views.len();
            buffer_views.push(json!({
                "buffer": 0,
                "byteOffset": off_fid,
                "byteLength": bin.len() - off_fid,
                "target": 34962
            }));
            let acc_fid = accessors.len();
            accessors.push(json!({
                "bufferView": bv_fid,
                "componentType": if use_u16 { 5123 } else { 5125 },
                "count": n,
                "type": "SCALAR"
            }));
            prim_attrs.insert("_FEATURE_ID_0".into(), json!(acc_fid));
        }

        finalize_pointcloud_glb(
            node,
            None,
            prim_attrs,
            accessors,
            buffer_views,
            bin,
            fallback_bytes,
            use_meshopt,
            quantize,
            &pairs,
            attr_sel,
        )
    }
}

fn push_vertex_bv(
    raw_bytes: &[u8],
    count: usize,
    stride: usize,
    use_meshopt: bool,
    bin: &mut Vec<u8>,
    fallback_bytes: &mut usize,
    buffer_views: &mut Vec<Value>,
) -> Result<usize> {
    let idx = buffer_views.len();
    if use_meshopt && count > 0 {
        let compressed = encode_meshopt_vertices(raw_bytes, count, stride)?;
        let comp_off = bin.len();
        bin.extend_from_slice(&compressed);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let fb_off = *fallback_bytes;
        *fallback_bytes += raw_bytes.len();
        buffer_views.push(json!({
            "buffer": 1,
            "byteOffset": fb_off,
            "byteLength": raw_bytes.len(),
            "byteStride": stride,
            "target": 34962,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": comp_off,
                    "byteLength": compressed.len(),
                    "byteStride": stride,
                    "count": count,
                    "mode": "ATTRIBUTES"
                }
            }
        }));
    } else {
        let off = bin.len();
        bin.extend_from_slice(raw_bytes);
        let mut bv = Map::new();
        bv.insert("buffer".into(), json!(0));
        bv.insert("byteOffset".into(), json!(off));
        bv.insert("byteLength".into(), json!(raw_bytes.len()));
        bv.insert("target".into(), json!(34962));
        if stride == 8 {
            bv.insert("byteStride".into(), json!(8));
        }
        buffer_views.push(Value::Object(bv));
    }
    Ok(idx)
}

#[allow(clippy::too_many_arguments)]
fn finalize_pointcloud_glb(
    node_val: Value,
    draco: Option<(usize, Map<String, Value>)>,
    prim_attrs: Map<String, Value>,
    accessors: Vec<Value>,
    mut buffer_views: Vec<Value>,
    mut bin: Vec<u8>,
    fallback_bytes: usize,
    use_meshopt: bool,
    quantize: bool,
    pairs: &[MetaRowKey],
    attr_sel: PointCloudAttributes,
) -> Result<Vec<u8>> {
    let has_meta = attr_sel.any_enabled();
    let mut schema_props = Map::new();
    let mut table_props = Map::new();

    if has_meta {
        let mut push_col = |name: &str, comp_type: &str, bytes: &[u8]| {
            let off = bin.len();
            bin.extend_from_slice(bytes);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let bv = buffer_views.len();
            buffer_views.push(json!({
                "buffer": 0,
                "byteOffset": off,
                "byteLength": bytes.len()
            }));
            schema_props.insert(
                name.into(),
                json!({ "type": "SCALAR", "componentType": comp_type }),
            );
            table_props.insert(name.into(), json!({ "values": bv }));
        };

        if attr_sel.classification {
            let col: Vec<u8> = pairs.iter().map(|r| r.classification).collect();
            push_col("classification", "UINT8", &col);
        }
        if attr_sel.intensity {
            let mut col = Vec::with_capacity(pairs.len() * 2);
            for r in pairs {
                col.extend_from_slice(&r.intensity.to_le_bytes());
            }
            push_col("intensity", "UINT16", &col);
        }
        if attr_sel.return_number {
            let col: Vec<u8> = pairs.iter().map(|r| r.return_number).collect();
            push_col("return_number", "UINT8", &col);
        }
        if attr_sel.number_of_returns {
            let col: Vec<u8> = pairs.iter().map(|r| r.number_of_returns).collect();
            push_col("number_of_returns", "UINT8", &col);
        }
        if attr_sel.point_source_id {
            let mut col = Vec::with_capacity(pairs.len() * 2);
            for r in pairs {
                col.extend_from_slice(&r.point_source_id.to_le_bytes());
            }
            push_col("point_source_id", "UINT16", &col);
        }
        if attr_sel.user_data {
            let col: Vec<u8> = pairs.iter().map(|r| r.user_data).collect();
            push_col("user_data", "UINT8", &col);
        }
        if attr_sel.gps_time {
            let mut col = Vec::with_capacity(pairs.len() * 8);
            for r in pairs {
                col.extend_from_slice(&r.gps_time_bits.to_le_bytes());
            }
            push_col("gps_time", "FLOAT64", &col);
        }
    }

    let mut extensions_used: Vec<&str> = Vec::new();
    let mut extensions_required: Vec<&str> = Vec::new();
    if draco.is_some() {
        extensions_used.push("KHR_draco_mesh_compression");
        extensions_required.push("KHR_draco_mesh_compression");
    } else if use_meshopt {
        extensions_used.push("KHR_mesh_quantization");
        extensions_used.push("EXT_meshopt_compression");
        extensions_required.push("KHR_mesh_quantization");
        extensions_required.push("EXT_meshopt_compression");
    } else if quantize {
        extensions_used.push("KHR_mesh_quantization");
        extensions_required.push("KHR_mesh_quantization");
    }
    extensions_used.push("KHR_materials_unlit");
    if has_meta {
        extensions_used.push("EXT_mesh_features");
        extensions_used.push("EXT_structural_metadata");
    }

    let buffers = if use_meshopt {
        json!([
            { "byteLength": bin.len() },
            {
                "byteLength": fallback_bytes.max(4),
                "extensions": { "EXT_meshopt_compression": { "fallback": true } }
            }
        ])
    } else {
        json!([{ "byteLength": bin.len() }])
    };

    let mut prim_exts = Map::new();
    if let Some((bv_drc, draco_attrs)) = draco {
        prim_exts.insert(
            "KHR_draco_mesh_compression".into(),
            json!({ "bufferView": bv_drc, "attributes": Value::Object(draco_attrs) }),
        );
    }
    if has_meta {
        prim_exts.insert(
            "EXT_mesh_features".into(),
            json!({
                "featureIds": [{
                    "featureCount": pairs.len(),
                    "attribute": 0,
                    "propertyTable": 0
                }]
            }),
        );
    }

    let mut prim = Map::new();
    prim.insert("mode".into(), json!(0));
    prim.insert("material".into(), json!(0));
    prim.insert("attributes".into(), Value::Object(prim_attrs));
    if !prim_exts.is_empty() {
        prim.insert("extensions".into(), Value::Object(prim_exts));
    }

    let mut root = Map::new();
    root.insert(
        "asset".into(),
        json!({ "version": "2.0", "generator": "cesium-tiler build-pointcloud" }),
    );
    root.insert("extensionsUsed".into(), json!(extensions_used));
    if !extensions_required.is_empty() {
        root.insert("extensionsRequired".into(), json!(extensions_required));
    }
    if has_meta {
        root.insert(
            "extensions".into(),
            json!({
                "EXT_structural_metadata": {
                    "schema": {
                        "id": "pointcloud_schema",
                        "classes": { "point": { "properties": Value::Object(schema_props) } }
                    },
                    "propertyTables": [{
                        "class": "point",
                        "count": pairs.len(),
                        "properties": Value::Object(table_props)
                    }]
                }
            }),
        );
    }
    root.insert("scene".into(), json!(0));
    root.insert("scenes".into(), json!([{ "nodes": [0] }]));
    root.insert("nodes".into(), json!([node_val]));
    root.insert(
        "materials".into(),
        json!([{
            "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] },
            "extensions": { "KHR_materials_unlit": {} }
        }]),
    );
    root.insert(
        "meshes".into(),
        json!([{ "primitives": [Value::Object(prim)] }]),
    );
    root.insert("buffers".into(), buffers);
    root.insert("bufferViews".into(), Value::Array(buffer_views));
    root.insert("accessors".into(), Value::Array(accessors));

    let mut json_bytes = serde_json::to_vec(&Value::Object(root))?;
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
