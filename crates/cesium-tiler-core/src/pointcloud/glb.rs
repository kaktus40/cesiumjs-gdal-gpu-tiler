//! glTF 2.0 `.glb` encoder for point-cloud tiles (`mode: 0` POINTS).

use super::LasPoint;
use crate::ellipsoid::geodetic_to_ecef;
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;

pub(crate) fn encode_pointcloud_glb(
    pts: &[LasPoint],
    center_ecef: [f64; 3],
    compression: crate::meshopt_codec::MeshCompression,
) -> Result<Vec<u8>> {
    use crate::meshopt_codec::{encode_meshopt_vertices, MeshCompression};

    let n = pts.len();
    let quantize = compression != MeshCompression::None;
    let use_meshopt = compression == MeshCompression::Meshopt;
    let mut bin: Vec<u8> = Vec::with_capacity(n * if quantize { 16 } else { 20 });
    let mut fallback_bytes = 0usize;

    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut local_pos: Vec<[f32; 3]> = Vec::with_capacity(n);

    for p in pts {
        let [ex, ey, ez] = geodetic_to_ecef(p.lon, p.lat, p.z_m);
        let gx = (ex - center_ecef[0]) as f32;
        let gy = (ez - center_ecef[2]) as f32;
        let gz = -(ey - center_ecef[1]) as f32;
        pmin[0] = pmin[0].min(gx);
        pmin[1] = pmin[1].min(gy);
        pmin[2] = pmin[2].min(gz);
        pmax[0] = pmax[0].max(gx);
        pmax[1] = pmax[1].max(gy);
        pmax[2] = pmax[2].max(gz);
        local_pos.push([gx, gy, gz]);
    }

    // BufferView 0: POSITION (KHR_mesh_quantization u16x4 normalized or VEC3 f32)
    let (pos_bv_val, pos_acc_val, node_val) = if quantize {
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
            qmin[0] = qmin[0].min(qx);
            qmin[1] = qmin[1].min(qy);
            qmin[2] = qmin[2].min(qz);
            qmax[0] = qmax[0].max(qx);
            qmax[1] = qmax[1].max(qy);
            qmax[2] = qmax[2].max(qz);
            qpos_bytes.extend_from_slice(&qx.to_le_bytes());
            qpos_bytes.extend_from_slice(&qy.to_le_bytes());
            qpos_bytes.extend_from_slice(&qz.to_le_bytes());
            qpos_bytes.extend_from_slice(&0u16.to_le_bytes());
        }
        let pos_bv = if use_meshopt && n > 0 {
            let compressed = encode_meshopt_vertices(&qpos_bytes, n, 8)?;
            let comp_off = bin.len();
            bin.extend_from_slice(&compressed);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let fb_off = fallback_bytes;
            fallback_bytes += qpos_bytes.len();
            json!({
                "buffer": 1,
                "byteOffset": fb_off,
                "byteLength": qpos_bytes.len(),
                "byteStride": 8,
                "target": 34962,
                "extensions": {
                    "EXT_meshopt_compression": {
                        "buffer": 0,
                        "byteOffset": comp_off,
                        "byteLength": compressed.len(),
                        "byteStride": 8,
                        "count": n,
                        "mode": "ATTRIBUTES"
                    }
                }
            })
        } else {
            let off_pos = bin.len();
            bin.extend_from_slice(&qpos_bytes);
            json!({ "buffer": 0, "byteOffset": off_pos, "byteLength": qpos_bytes.len(), "target": 34962, "byteStride": 8 })
        };
        (
            pos_bv,
            json!({ "bufferView": 0, "componentType": 5123, "normalized": true, "count": n, "type": "VEC3", "min": qmin, "max": qmax }),
            json!({ "mesh": 0, "translation": pmin, "scale": [max_span, max_span, max_span] }),
        )
    } else {
        let off_pos = bin.len();
        for &[gx, gy, gz] in &local_pos {
            bin.extend_from_slice(&gx.to_le_bytes());
            bin.extend_from_slice(&gy.to_le_bytes());
            bin.extend_from_slice(&gz.to_le_bytes());
        }
        let len_pos = bin.len() - off_pos;
        (
            json!({ "buffer": 0, "byteOffset": off_pos, "byteLength": len_pos, "target": 34962 }),
            json!({ "bufferView": 0, "componentType": 5126, "count": n, "type": "VEC3", "min": pmin, "max": pmax }),
            json!({ "mesh": 0 }),
        )
    };

    // BufferView 1: COLOR_0 (VEC4 u8 normalized linear RGB per glTF 2.0 spec)
    let mut col_bytes = Vec::with_capacity(n * 4);
    for p in pts {
        let lr = (crate::splats::math::srgb_to_linear(p.rgb[0] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        let lg = (crate::splats::math::srgb_to_linear(p.rgb[1] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        let lb = (crate::splats::math::srgb_to_linear(p.rgb[2] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        col_bytes.extend_from_slice(&[lr, lg, lb, 255]);
    }
    let col_bv_val = if use_meshopt && n > 0 {
        let compressed = encode_meshopt_vertices(&col_bytes, n, 4)?;
        let comp_off = bin.len();
        bin.extend_from_slice(&compressed);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        while !fallback_bytes.is_multiple_of(4) {
            fallback_bytes += 1;
        }
        let fb_off = fallback_bytes;
        fallback_bytes += col_bytes.len();
        json!({
            "buffer": 1,
            "byteOffset": fb_off,
            "byteLength": col_bytes.len(),
            "byteStride": 4,
            "target": 34962,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": comp_off,
                    "byteLength": compressed.len(),
                    "byteStride": 4,
                    "count": n,
                    "mode": "ATTRIBUTES"
                }
            }
        })
    } else {
        let off_col = bin.len();
        bin.extend_from_slice(&col_bytes);
        json!({ "buffer": 0, "byteOffset": off_col, "byteLength": col_bytes.len(), "target": 34962 })
    };

    // Group metadata by unique (classification, intensity_bucket) for compact EXT_structural_metadata
    let mut pair_map: HashMap<(u8, u16), u32> = HashMap::new();
    let mut pairs: Vec<(u8, u16)> = Vec::new();
    let mut fids: Vec<u32> = Vec::with_capacity(n);
    for p in pts {
        let key = (p.classification, p.intensity);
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
    let len_fid = bin.len() - off_fid;

    let off_cls = bin.len();
    for &(cls, _) in &pairs {
        bin.push(cls);
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_cls = pairs.len();

    let off_int = bin.len();
    for &(_, inten) in &pairs {
        bin.extend_from_slice(&inten.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_int = pairs.len() * 2;

    let fid_comp = if use_u16 { 5123 } else { 5125 };
    let extensions_used = if use_meshopt {
        json!([
            "KHR_mesh_quantization",
            "EXT_meshopt_compression",
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    } else if quantize {
        json!([
            "KHR_mesh_quantization",
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    } else {
        json!([
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    };
    let buffers = if use_meshopt {
        json!([
            { "byteLength": bin.len() },
            {
                "byteLength": fallback_bytes.max(4),
                "extensions": {
                    "EXT_meshopt_compression": { "fallback": true }
                }
            }
        ])
    } else {
        json!([{ "byteLength": bin.len() }])
    };
    let mut json_val = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-pointcloud" },
        "extensionsUsed": extensions_used,
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": "pointcloud_schema",
                    "classes": {
                        "point": {
                            "properties": {
                                "classification": { "type": "SCALAR", "componentType": "UINT8" },
                                "intensity": { "type": "SCALAR", "componentType": "UINT16" }
                            }
                        }
                    }
                },
                "propertyTables": [{
                    "class": "point",
                    "count": pairs.len(),
                    "properties": {
                        "classification": { "values": 3 },
                        "intensity": { "values": 4 }
                    }
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [node_val],
        "materials": [{
            "pbrMetallicRoughness": {
                "baseColorFactor": [1.0, 1.0, 1.0, 1.0]
            },
            "extensions": {
                "KHR_materials_unlit": {}
            }
        }],
        "meshes": [{
            "primitives": [{
                "mode": 0,
                "material": 0,
                "attributes": {
                    "POSITION": 0,
                    "COLOR_0": 1,
                    "_FEATURE_ID_0": 2
                },
                "extensions": {
                    "EXT_mesh_features": {
                        "featureIds": [{
                            "featureCount": pairs.len(),
                            "attribute": 0,
                            "propertyTable": 0
                        }]
                    }
                }
            }]
        }],
        "buffers": buffers,
        "bufferViews": [
            pos_bv_val,
            col_bv_val,
            { "buffer": 0, "byteOffset": off_fid, "byteLength": len_fid, "target": 34962 },
            { "buffer": 0, "byteOffset": off_cls, "byteLength": len_cls },
            { "buffer": 0, "byteOffset": off_int, "byteLength": len_int }
        ],
        "accessors": [
            pos_acc_val,
            { "bufferView": 1, "componentType": 5121, "normalized": true, "count": n, "type": "VEC4" },
            { "bufferView": 2, "componentType": fid_comp, "count": n, "type": "SCALAR" }
        ]
    });
    if use_meshopt {
        json_val.as_object_mut().unwrap().insert(
            "extensionsRequired".to_string(),
            json!(["KHR_mesh_quantization", "EXT_meshopt_compression"]),
        );
    } else if quantize {
        json_val.as_object_mut().unwrap().insert(
            "extensionsRequired".to_string(),
            json!(["KHR_mesh_quantization"]),
        );
    }

    let mut json_bytes = serde_json::to_vec(&json_val)?;
    while json_bytes.len() % 4 != 0 {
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
