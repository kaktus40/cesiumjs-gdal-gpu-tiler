//! Shared semantic glTF 2.0 (`.glb`) encoder with `EXT_mesh_features` and
//! `EXT_structural_metadata` for BIM/CityGML pipelines (`citygml`, `ifc`).
//!
//! Eliminates duplicated vertex/index/metadata buffer packing and glTF header
//! assembly across semantic 3D Tiles emitters while reusing
//! [`crate::splats::math::enu_to_ecef_basis`] for local ENU-to-ECEF matrices.

use crate::splats::math::enu_to_ecef_basis;
use anyhow::{bail, Result};
use serde_json::json;

/// Column definition packed into an `EXT_structural_metadata` property table.
pub(crate) enum MetadataColumn<'a> {
    /// UTF-8 string column backed by `values` + `UINT32` `stringOffsets` buffer views.
    Strings {
        /// Property identifier inside the metadata class schema.
        name: &'static str,
        /// Per-feature string values (`len == feature_count`).
        values: &'a [String],
    },
    /// Scalar `FLOAT32` column (`len == feature_count`).
    Floats {
        /// Property identifier inside the metadata class schema.
        name: &'static str,
        /// Per-feature 32-bit floating-point values.
        values: &'a [f32],
    },
}

/// Input buffers for [`encode_semantic_glb`] (all attributes in glTF Y-up coordinates).
pub(crate) struct SemanticGlbInput<'a> {
    /// Generator string written into `asset.generator`.
    pub generator: &'static str,
    /// Schema identifier for `EXT_structural_metadata`.
    pub schema_id: &'static str,
    /// Class identifier inside the schema.
    pub class_name: &'static str,
    /// Property table name.
    pub table_name: &'static str,
    /// Vertex positions in tile-local glTF Y-up meters.
    pub positions: &'a [[f32; 3]],
    /// Unit vertex normals in tile-local glTF Y-up space.
    pub normals: &'a [[f32; 3]],
    /// Per-vertex RGBA8 colors.
    pub colors: &'a [[u8; 4]],
    /// Per-vertex feature ID (`_FEATURE_ID_0`).
    pub feature_ids: &'a [u16],
    /// Triangle indices (`mode = 4`).
    pub indices: &'a [u32],
    /// Metadata columns stored in the property table.
    pub columns: &'a [MetadataColumn<'a>],
    /// Metallic factor for the PBR material.
    pub metallic_factor: f32,
    /// Roughness factor for the PBR material.
    pub roughness_factor: f32,
}

/// Compute a column-major 4x4 ENU-to-ECEF tile transform matrix at `(lon_deg, lat_deg, origin_ecef)`.
pub(crate) fn enu_to_ecef_transform(
    lon_deg: f64,
    lat_deg: f64,
    origin_ecef: [f64; 3],
) -> [f64; 16] {
    let (east, north, up) = enu_to_ecef_basis(lon_deg, lat_deg);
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

fn pad4(bin: &mut Vec<u8>) {
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
}

/// Encode a semantic `.glb` payload carrying `EXT_mesh_features` and `EXT_structural_metadata`.
pub(crate) fn encode_semantic_glb(input: &SemanticGlbInput<'_>) -> Result<Vec<u8>> {
    let n_verts = input.positions.len();
    if n_verts == 0 || input.indices.is_empty() {
        bail!("Cannot encode empty semantic GLB");
    }
    let n_rows = match input.columns.first() {
        Some(MetadataColumn::Strings { values, .. }) => values.len(),
        Some(MetadataColumn::Floats { values, .. }) => values.len(),
        None => 0,
    };

    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut bin = Vec::with_capacity(n_verts * 34 + input.indices.len() * 4 + n_rows * 48);

    let off_pos = bin.len();
    for &p in input.positions {
        for c in 0..3 {
            pmin[c] = pmin[c].min(p[c]);
            pmax[c] = pmax[c].max(p[c]);
            bin.extend_from_slice(&p[c].to_le_bytes());
        }
    }
    let len_pos = bin.len() - off_pos;

    let off_nrm = bin.len();
    for &n in input.normals {
        for v in n {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    let len_nrm = bin.len() - off_nrm;

    let off_col = bin.len();
    for &c in input.colors {
        bin.extend_from_slice(&c);
    }
    let len_col = bin.len() - off_col;

    let off_fid = bin.len();
    for &f in input.feature_ids {
        bin.extend_from_slice(&f.to_le_bytes());
    }
    let len_fid = bin.len() - off_fid;
    pad4(&mut bin);

    let off_idx = bin.len();
    for &idx in input.indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    let len_idx = bin.len() - off_idx;

    let mut buffer_views = vec![
        json!({ "buffer": 0, "byteOffset": off_pos, "byteLength": len_pos, "target": 34962 }),
        json!({ "buffer": 0, "byteOffset": off_nrm, "byteLength": len_nrm, "target": 34962 }),
        json!({ "buffer": 0, "byteOffset": off_col, "byteLength": len_col, "target": 34962 }),
        json!({ "buffer": 0, "byteOffset": off_fid, "byteLength": len_fid, "target": 34962 }),
        json!({ "buffer": 0, "byteOffset": off_idx, "byteLength": len_idx, "target": 34963 }),
    ];

    let mut schema_props = serde_json::Map::new();
    let mut table_props = serde_json::Map::new();
    for col in input.columns {
        match col {
            MetadataColumn::Strings { name, values } => {
                let off_str = bin.len();
                let mut offsets = Vec::with_capacity(values.len() + 1);
                offsets.push(0u32);
                for s in *values {
                    bin.extend_from_slice(s.as_bytes());
                    offsets.push((bin.len() - off_str) as u32);
                }
                let len_str = bin.len() - off_str;
                pad4(&mut bin);
                let off_o = bin.len();
                for o in &offsets {
                    bin.extend_from_slice(&o.to_le_bytes());
                }
                let len_o = bin.len() - off_o;
                let bv_val = buffer_views.len();
                buffer_views
                    .push(json!({ "buffer": 0, "byteOffset": off_str, "byteLength": len_str }));
                let bv_off = buffer_views.len();
                buffer_views.push(json!({ "buffer": 0, "byteOffset": off_o, "byteLength": len_o }));
                schema_props.insert((*name).to_string(), json!({ "type": "STRING" }));
                table_props.insert(
                    (*name).to_string(),
                    json!({ "values": bv_val, "stringOffsets": bv_off }),
                );
            }
            MetadataColumn::Floats { name, values } => {
                let off_f = bin.len();
                for &v in *values {
                    bin.extend_from_slice(&v.to_le_bytes());
                }
                let len_f = bin.len() - off_f;
                let bv_val = buffer_views.len();
                buffer_views.push(json!({ "buffer": 0, "byteOffset": off_f, "byteLength": len_f }));
                schema_props.insert(
                    (*name).to_string(),
                    json!({ "type": "SCALAR", "componentType": "FLOAT32" }),
                );
                table_props.insert((*name).to_string(), json!({ "values": bv_val }));
            }
        }
    }
    pad4(&mut bin);

    let gltf = json!({
        "asset": { "version": "2.0", "generator": input.generator },
        "extensionsUsed": ["EXT_mesh_features", "EXT_structural_metadata"],
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": input.schema_id,
                    "classes": {
                        input.class_name: {
                            "properties": schema_props
                        }
                    }
                },
                "propertyTables": [{
                    "name": input.table_name,
                    "class": input.class_name,
                    "count": n_rows,
                    "properties": table_props
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "materials": [{
            "pbrMetallicRoughness": {
                "metallicFactor": input.metallic_factor,
                "roughnessFactor": input.roughness_factor
            },
            "doubleSided": true
        }],
        "meshes": [{
            "primitives": [{
                "mode": 4,
                "attributes": {
                    "POSITION": 0,
                    "NORMAL": 1,
                    "COLOR_0": 2,
                    "_FEATURE_ID_0": 3
                },
                "indices": 4,
                "material": 0,
                "extensions": {
                    "EXT_mesh_features": {
                        "featureIds": [{
                            "featureCount": n_rows,
                            "attribute": 0,
                            "propertyTable": 0
                        }]
                    }
                }
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": buffer_views,
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": n_verts, "type": "VEC3", "min": pmin, "max": pmax },
            { "bufferView": 1, "componentType": 5126, "count": n_verts, "type": "VEC3" },
            { "bufferView": 2, "componentType": 5121, "normalized": true, "count": n_verts, "type": "VEC4" },
            { "bufferView": 3, "componentType": 5123, "count": n_verts, "type": "SCALAR" },
            { "bufferView": 4, "componentType": 5125, "count": input.indices.len(), "type": "SCALAR" }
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
