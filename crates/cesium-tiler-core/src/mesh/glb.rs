//! # Photogrammetric Mesh `.glb` Encoder
//!
//! This module implements **Increment 3E** of the photogrammetric mesh pipeline:
//! converting an [`ObjMesh`] (vertices, normals, UVs, triangles) into a binary
//! glTF 2.0 (`.glb`) payload suitable for OGC 3D Tiles 1.1, with optional
//! `KHR_mesh_quantization` and `EXT_meshopt_compression`.
//!
//! ## Beginner's Mental Model
//!
//! A `.glb` file is a single binary container holding a JSON description plus a
//! binary blob of vertex/index data. We encode the mesh as one primitive in
//! `TRIANGLES` mode (mode 4), with `POSITION`, `NORMAL`, `TEXCOORD_0` and
//! index accessors. Quantization packs positions/UVs into `u16` and normals into
//! `i8`, shrinking the payload ~4×; meshopt further compresses the buffers.
//!
//! ## Scope
//!
//! This encoder is **geometry only**: it does not perform octree subdivision,
//! QEM simplification or atlas packing (those are separate increments). It also
//! does not emit `tileset.json`; the caller assembles tiles into a tileset.

use crate::imagery::DrapeTextureFormat;
use crate::mesh::types::ObjMesh;
use crate::meshopt_codec::{encode_meshopt_triangles, encode_meshopt_vertices, MeshCompression};
use anyhow::{bail, Result};
use serde_json::json;

/// Encoded texture image ready to be embedded inside a `.glb` asset.
#[derive(Debug, Clone)]
pub struct EmbeddedTexture {
    /// Encoded image payload (JPEG, WebP, or KTX2).
    pub bytes: Vec<u8>,
    /// Image codec & matching glTF extension (`DrapeTextureFormat`).
    pub format: DrapeTextureFormat,
}

/// Encode an [`ObjMesh`] into a binary glTF 2.0 (`.glb`) payload without an embedded texture.
///
/// Convenience wrapper around [`encode_mesh_glb_with_texture`].
pub fn encode_mesh_glb(mesh: &ObjMesh, compression: MeshCompression) -> Result<Vec<u8>> {
    encode_mesh_glb_with_texture(mesh, compression, None)
}

/// Encode an [`ObjMesh`] into a binary glTF 2.0 (`.glb`) payload, optionally
/// embedding a packed atlas texture (`baseColorTexture`) in the binary chunk.
pub fn encode_mesh_glb_with_texture(
    mesh: &ObjMesh,
    compression: MeshCompression,
    texture: Option<&EmbeddedTexture>,
) -> Result<Vec<u8>> {
    if mesh.vertices.is_empty() || mesh.triangles.is_empty() {
        bail!("Cannot encode empty mesh GLB");
    }

    if compression == MeshCompression::Draco {
        return encode_mesh_glb_draco(mesh, texture);
    }

    let quantize = compression != MeshCompression::None;
    let use_meshopt = compression == MeshCompression::Meshopt;

    // Flatten positions.
    let n = mesh.vertices.len();
    let mut positions: Vec<[f32; 3]> = Vec::with_capacity(n);
    for v in &mesh.vertices {
        positions.push([v.x, v.y, v.z]);
    }

    // Bounds.
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    for p in &positions {
        for k in 0..3 {
            pmin[k] = pmin[k].min(p[k]);
            pmax[k] = pmax[k].max(p[k]);
        }
    }

    let has_uvs = !mesh.uvs.is_empty()
        && mesh
            .triangles
            .iter()
            .any(|t| t.vt[0] >= 0 || t.vt[1] >= 0 || t.vt[2] >= 0);

    let mut bin: Vec<u8> = Vec::with_capacity(n * 32);
    let mut fallback_bytes = 0usize;

    // --- POSITION ---
    let (pos_bv, pos_acc, node_val) = if quantize {
        let max_span = (pmax[0] - pmin[0])
            .max(pmax[1] - pmin[1])
            .max(pmax[2] - pmin[2])
            .max(1e-6);
        let inv_span = 1.0 / max_span;
        let mut qmin = [u16::MAX; 3];
        let mut qmax = [0u16; 3];
        let mut qpos_bytes = Vec::with_capacity(n * 8);
        for p in &positions {
            let qx = (((p[0] - pmin[0]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
            let qy = (((p[1] - pmin[1]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
            let qz = (((p[2] - pmin[2]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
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
            let off = bin.len();
            bin.extend_from_slice(&qpos_bytes);
            json!({ "buffer": 0, "byteOffset": off, "byteLength": qpos_bytes.len(), "target": 34962, "byteStride": 8 })
        };
        (
            pos_bv,
            json!({ "bufferView": 0, "componentType": 5123, "normalized": true, "count": n, "type": "VEC3", "min": qmin, "max": qmax }),
            json!({ "mesh": 0, "translation": pmin, "scale": [max_span, max_span, max_span] }),
        )
    } else {
        let off = bin.len();
        for p in &positions {
            for &c in p {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        let len = bin.len() - off;
        (
            json!({ "buffer": 0, "byteOffset": off, "byteLength": len, "target": 34962 }),
            json!({ "bufferView": 0, "componentType": 5126, "count": n, "type": "VEC3", "min": pmin, "max": pmax }),
            json!({ "mesh": 0 }),
        )
    };

    // --- NORMAL ---
    let mut normals: Vec<[f32; 3]> = Vec::with_capacity(n);
    if mesh.normals.len() == n {
        for nm in &mesh.normals {
            normals.push([nm.x, nm.y, nm.z]);
        }
    } else {
        // Compute flat normals per vertex (accumulate).
        normals = vec![[0.0f32; 3]; n];
        for tri in &mesh.triangles {
            let i0 = tri.v[0] as usize;
            let i1 = tri.v[1] as usize;
            let i2 = tri.v[2] as usize;
            if i0 >= n || i1 >= n || i2 >= n {
                continue;
            }
            let a = positions[i0];
            let b = positions[i1];
            let c = positions[i2];
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let nx = e1[1] * e2[2] - e1[2] * e2[1];
            let ny = e1[2] * e2[0] - e1[0] * e2[2];
            let nz = e1[0] * e2[1] - e1[1] * e2[0];
            for &i in &[i0, i1, i2] {
                normals[i][0] += nx;
                normals[i][1] += ny;
                normals[i][2] += nz;
            }
        }
        for nm in &mut normals {
            let len = (nm[0] * nm[0] + nm[1] * nm[1] + nm[2] * nm[2]).sqrt();
            if len > 1e-8 {
                nm[0] /= len;
                nm[1] /= len;
                nm[2] /= len;
            } else {
                nm[2] = 1.0;
            }
        }
    }

    let nrm_bv = if quantize {
        let mut qnrm_bytes = Vec::with_capacity(n * 4);
        for nm in &normals {
            qnrm_bytes.push((nm[0].clamp(-1.0, 1.0) * 127.0).round() as i8 as u8);
            qnrm_bytes.push((nm[1].clamp(-1.0, 1.0) * 127.0).round() as i8 as u8);
            qnrm_bytes.push((nm[2].clamp(-1.0, 1.0) * 127.0).round() as i8 as u8);
            qnrm_bytes.push(0);
        }
        if use_meshopt && n > 0 {
            let compressed = encode_meshopt_vertices(&qnrm_bytes, n, 4)?;
            let comp_off = bin.len();
            bin.extend_from_slice(&compressed);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let fb_off = fallback_bytes;
            fallback_bytes += qnrm_bytes.len();
            json!({
                "buffer": 1,
                "byteOffset": fb_off,
                "byteLength": qnrm_bytes.len(),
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
            let off = bin.len();
            bin.extend_from_slice(&qnrm_bytes);
            json!({ "buffer": 0, "byteOffset": off, "byteLength": qnrm_bytes.len(), "target": 34962, "byteStride": 4 })
        }
    } else {
        let off = bin.len();
        for nm in &normals {
            for &c in nm {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        let len = bin.len() - off;
        json!({ "buffer": 0, "byteOffset": off, "byteLength": len, "target": 34962 })
    };

    // --- TEXCOORD_0 (if UVs) ---
    let mut bv_uv_val: Option<serde_json::Value> = None;
    if has_uvs {
        // Build per-vertex UV array (first UV per vertex; default [0,0]).
        let mut vertex_uvs: Vec<[f32; 2]> = vec![[0.0, 0.0]; n];
        // We need to map: for each triangle vertex, vt index -> uvs. But vt is per-corner.
        // Simpler: average? Instead, build from first occurrence.
        // Use a direct approach: for each vertex index, find first triangle corner referencing it.
        let mut filled = vec![false; n];
        for tri in &mesh.triangles {
            for k in 0..3 {
                let vi = tri.v[k] as usize;
                if vi >= n || filled[vi] {
                    continue;
                }
                let vti = tri.vt[k];
                if vti >= 0 && (vti as usize) < mesh.uvs.len() {
                    let u = mesh.uvs[vti as usize];
                    vertex_uvs[vi] = [u.u, u.v];
                    filled[vi] = true;
                }
            }
        }
        let uv_bv = if quantize {
            let mut quv_bytes = Vec::with_capacity(n * 4);
            for uv in &vertex_uvs {
                let u = (uv[0].clamp(0.0, 1.0) * 65535.0).round() as u16;
                let v = (uv[1].clamp(0.0, 1.0) * 65535.0).round() as u16;
                quv_bytes.extend_from_slice(&u.to_le_bytes());
                quv_bytes.extend_from_slice(&v.to_le_bytes());
            }
            if use_meshopt && n > 0 {
                let compressed = encode_meshopt_vertices(&quv_bytes, n, 4)?;
                let comp_off = bin.len();
                bin.extend_from_slice(&compressed);
                while !bin.len().is_multiple_of(4) {
                    bin.push(0);
                }
                let fb_off = fallback_bytes;
                fallback_bytes += quv_bytes.len();
                json!({
                    "buffer": 1,
                    "byteOffset": fb_off,
                    "byteLength": quv_bytes.len(),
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
                let off = bin.len();
                bin.extend_from_slice(&quv_bytes);
                json!({ "buffer": 0, "byteOffset": off, "byteLength": quv_bytes.len(), "target": 34962, "byteStride": 4 })
            }
        } else {
            let mut uv_bytes = Vec::with_capacity(n * 8);
            for uv in &vertex_uvs {
                uv_bytes.extend_from_slice(&uv[0].to_le_bytes());
                uv_bytes.extend_from_slice(&uv[1].to_le_bytes());
            }
            let off = bin.len();
            bin.extend_from_slice(&uv_bytes);
            json!({ "buffer": 0, "byteOffset": off, "byteLength": uv_bytes.len(), "target": 34962 })
        };
        bv_uv_val = Some(uv_bv);
    }

    // --- INDICES ---
    // Build index list from triangles.
    let mut indices: Vec<u32> = Vec::with_capacity(mesh.triangles.len() * 3);
    for tri in &mesh.triangles {
        for &vi in &tri.v {
            if vi >= 0 && (vi as usize) < n {
                indices.push(vi as u32);
            } else {
                indices.push(0);
            }
        }
    }
    // Filter out degenerate (all same) triangles? Keep simple.

    let idx_count = indices.len();
    let use_u16_idx = n <= 65_534;
    let (idx_bv, idx_comp) = if use_u16_idx {
        let u16_idx: Vec<u16> = indices.iter().map(|&i| i as u16).collect();
        let raw_bytes = bytemuck::cast_slice(&u16_idx).to_vec();
        if use_meshopt && !indices.is_empty() {
            let compressed = encode_meshopt_triangles(&indices, n)?;
            let comp_off = bin.len();
            bin.extend_from_slice(&compressed);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let fb_off = fallback_bytes;
            fallback_bytes += raw_bytes.len();
            (
                json!({
                    "buffer": 1,
                    "byteOffset": fb_off,
                    "byteLength": raw_bytes.len(),
                    "target": 34963,
                    "extensions": {
                        "EXT_meshopt_compression": {
                            "buffer": 0,
                            "byteOffset": comp_off,
                            "byteLength": compressed.len(),
                            "byteStride": 2,
                            "count": idx_count,
                            "mode": "TRIANGLES"
                        }
                    }
                }),
                5123u32,
            )
        } else {
            let off = bin.len();
            bin.extend_from_slice(&raw_bytes);
            (
                json!({ "buffer": 0, "byteOffset": off, "byteLength": raw_bytes.len(), "target": 34963 }),
                5123u32,
            )
        }
    } else {
        let raw_bytes = bytemuck::cast_slice(&indices).to_vec();
        if use_meshopt && !indices.is_empty() {
            let compressed = encode_meshopt_triangles(&indices, n)?;
            let comp_off = bin.len();
            bin.extend_from_slice(&compressed);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let fb_off = fallback_bytes;
            fallback_bytes += raw_bytes.len();
            (
                json!({
                    "buffer": 1,
                    "byteOffset": fb_off,
                    "byteLength": raw_bytes.len(),
                    "target": 34963,
                    "extensions": {
                        "EXT_meshopt_compression": {
                            "buffer": 0,
                            "byteOffset": comp_off,
                            "byteLength": compressed.len(),
                            "byteStride": 4,
                            "count": idx_count,
                            "mode": "TRIANGLES"
                        }
                    }
                }),
                5125u32,
            )
        } else {
            let off = bin.len();
            bin.extend_from_slice(&raw_bytes);
            (
                json!({ "buffer": 0, "byteOffset": off, "byteLength": raw_bytes.len(), "target": 34963 }),
                5125u32,
            )
        }
    };

    // --- Assemble JSON ---
    // Assemble buffer views in order: pos, nrm, (uv), idx.
    //
    // We need to map: we used json! with "bufferView": 0 for pos_acc, but buffer_views vec must align.
    // Simpler: rebuild buffer_views list in order: pos, nrm, uv?, idx.
    // But we already embedded byte offsets in bin. We need indices into buffer_views.
    // Let's instead track indices.
    // Re-approach: we stored bv as json values with byteOffset in bin, but didn't push to buffer_views.
    // We'll push now in order and fix accessor bufferView numbers.

    // This is getting complicated with the inline approach. Let's instead collect buffer views as we go.
    // Given complexity, simplify: we already have pos_bv/nrm_bv/etc as buffer view objects with correct offsets.
    // We need to assign them indices. Let's push in order: pos, nrm, (uv), idx.
    let mut views: Vec<serde_json::Value> = Vec::new();
    views.push(pos_bv.clone());
    views.push(nrm_bv.clone());
    let nrm_vi = 1usize;
    let uv_vi = if has_uvs {
        let i = views.len();
        views.push(bv_uv_val.clone().unwrap());
        Some(i)
    } else {
        None
    };
    views.push(idx_bv.clone());
    let idx_vi = views.len() - 1;
    let img_vi = texture.map(|tex| {
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let off = bin.len();
        bin.extend_from_slice(&tex.bytes);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let vi = views.len();
        views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": tex.bytes.len()
        }));
        vi
    });

    // Fix accessors to reference correct bufferView indices.
    // pos_acc currently "bufferView": 0 (correct, pos_vi=0).
    // nrm accessor we constructed inline as? We didn't create nrm accessor value earlier; create now.
    // (normals not normalized flag needed for i8; add normalized for quantize)
    let nrm_acc = if quantize {
        json!({ "bufferView": nrm_vi, "componentType": 5120, "normalized": true, "count": n, "type": "VEC3" })
    } else {
        json!({ "bufferView": nrm_vi, "componentType": 5126, "count": n, "type": "VEC3" })
    };

    let mut accessors: Vec<serde_json::Value> = Vec::new();
    // accessor 0: position
    let pos_acc_fixed = if quantize {
        // pos_acc already has bufferView 0
        pos_acc.clone()
    } else {
        pos_acc.clone()
    };
    accessors.push(pos_acc_fixed);
    // accessor 1: normal
    accessors.push(nrm_acc);
    // accessor 2: texcoord (if uv)
    if has_uvs {
        let uv_acc = if quantize {
            json!({ "bufferView": uv_vi.unwrap(), "componentType": 5123, "normalized": true, "count": n, "type": "VEC2" })
        } else {
            json!({ "bufferView": uv_vi.unwrap(), "componentType": 5126, "count": n, "type": "VEC2" })
        };
        accessors.push(uv_acc);
    }
    // accessor for indices
    let idx_acc_index = accessors.len();
    accessors.push(json!({ "bufferView": idx_vi, "componentType": idx_comp, "count": idx_count, "type": "SCALAR" }));

    let acc_pos = 0usize;
    let acc_nrm = 1usize;
    let acc_uv = if has_uvs { Some(2usize) } else { None };
    let acc_idx = idx_acc_index;

    // Build primitive attributes.
    let mut attrs = json!({
        "POSITION": acc_pos,
        "NORMAL": acc_nrm,
    });
    if let Some(uv) = acc_uv {
        attrs["TEXCOORD_0"] = json!(uv);
    }
    let primitive = json!({
        "attributes": attrs,
        "indices": acc_idx,
        "mode": 4,
        "material": 0
    });

    let mut pbr = json!({
        "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
        "metallicFactor": 0.1,
        "roughnessFactor": 0.8
    });
    if texture.is_some() {
        pbr["baseColorTexture"] = json!({ "index": 0 });
    }
    let materials = json!([{
        "pbrMetallicRoughness": pbr,
        "doubleSided": false
    }]);

    let mut extensions_used: Vec<&str> = Vec::new();
    let mut extensions_required: Vec<&str> = Vec::new();
    if quantize {
        extensions_used.push("KHR_mesh_quantization");
        extensions_required.push("KHR_mesh_quantization");
    }
    if use_meshopt {
        extensions_used.push("EXT_meshopt_compression");
        extensions_required.push("EXT_meshopt_compression");
    }
    if let Some(tex) = texture {
        match tex.format {
            DrapeTextureFormat::Jpeg => {}
            DrapeTextureFormat::Webp => {
                extensions_used.push("EXT_texture_webp");
                extensions_required.push("EXT_texture_webp");
            }
            DrapeTextureFormat::Ktx2 => {
                extensions_used.push("KHR_texture_basisu");
                extensions_required.push("KHR_texture_basisu");
            }
        }
    }

    let buffers = if use_meshopt {
        json!([
            { "byteLength": bin.len() },
            { "byteLength": fallback_bytes.max(4), "extensions": { "EXT_meshopt_compression": { "fallback": true } } }
        ])
    } else {
        json!([{ "byteLength": bin.len() }])
    };

    let mut json_val = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-mesh" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [node_val],
        "meshes": [{ "primitives": [primitive] }],
        "materials": materials,
        "buffers": buffers,
        "bufferViews": views,
        "accessors": accessors
    });

    if !extensions_used.is_empty() {
        json_val["extensionsUsed"] = json!(extensions_used);
    }
    if !extensions_required.is_empty() {
        json_val["extensionsRequired"] = json!(extensions_required);
    }
    if let (Some(tex), Some(ivi)) = (texture, img_vi) {
        json_val["images"] = json!([{
            "bufferView": ivi,
            "mimeType": tex.format.mime_type()
        }]);
        json_val["samplers"] = json!([{
            "magFilter": 9729,
            "minFilter": 9987,
            "wrapS": 33071,
            "wrapT": 33071
        }]);
        let tex_obj = match tex.format {
            DrapeTextureFormat::Jpeg => json!({ "sampler": 0, "source": 0 }),
            DrapeTextureFormat::Webp => json!({
                "sampler": 0,
                "extensions": { "EXT_texture_webp": { "source": 0 } }
            }),
            DrapeTextureFormat::Ktx2 => json!({
                "sampler": 0,
                "extensions": { "KHR_texture_basisu": { "source": 0 } }
            }),
        };
        json_val["textures"] = json!([tex_obj]);
    }

    // Pad bin to 4.
    pack_glb_from_json_and_bin(&json_val, bin)
}

fn pack_glb_from_json_and_bin(json_val: &serde_json::Value, mut bin: Vec<u8>) -> Result<Vec<u8>> {
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let mut json_bytes = serde_json::to_vec(json_val)?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(&0x46546C67u32.to_le_bytes()); // glTF
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // JSON
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // BIN
    glb.extend_from_slice(&bin);

    Ok(glb)
}

fn encode_mesh_glb_draco(mesh: &ObjMesh, texture: Option<&EmbeddedTexture>) -> Result<Vec<u8>> {
    use crate::draco_codec::{encode_draco_mesh, DracoOptions};

    let n = mesh.vertices.len();
    let mut positions: Vec<[f32; 3]> = Vec::with_capacity(n);
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    for v in &mesh.vertices {
        let p = [v.x, v.y, v.z];
        for k in 0..3 {
            pmin[k] = pmin[k].min(p[k]);
            pmax[k] = pmax[k].max(p[k]);
        }
        positions.push(p);
    }

    let mut normals: Vec<[f32; 3]> = if mesh.normals.len() == n {
        mesh.normals.iter().map(|nm| [nm.x, nm.y, nm.z]).collect()
    } else {
        let mut acc = vec![[0.0f32; 3]; n];
        for tri in &mesh.triangles {
            let (i0, i1, i2) = (tri.v[0] as usize, tri.v[1] as usize, tri.v[2] as usize);
            if i0 >= n || i1 >= n || i2 >= n {
                continue;
            }
            let (a, b, c) = (positions[i0], positions[i1], positions[i2]);
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let nx = e1[1] * e2[2] - e1[2] * e2[1];
            let ny = e1[2] * e2[0] - e1[0] * e2[2];
            let nz = e1[0] * e2[1] - e1[1] * e2[0];
            for i in [i0, i1, i2] {
                acc[i][0] += nx;
                acc[i][1] += ny;
                acc[i][2] += nz;
            }
        }
        for nm in &mut acc {
            let l = (nm[0] * nm[0] + nm[1] * nm[1] + nm[2] * nm[2]).sqrt();
            if l > 1e-12 {
                nm[0] /= l;
                nm[1] /= l;
                nm[2] /= l;
            } else {
                *nm = [0.0, 1.0, 0.0];
            }
        }
        acc
    };
    let _ = &mut normals;

    let has_uvs = !mesh.uvs.is_empty()
        && mesh
            .triangles
            .iter()
            .any(|t| t.vt[0] >= 0 || t.vt[1] >= 0 || t.vt[2] >= 0);
    let vertex_uvs = if has_uvs {
        let mut uvs = vec![[0.0f32; 2]; n];
        let mut filled = vec![false; n];
        for tri in &mesh.triangles {
            for k in 0..3 {
                let vi = tri.v[k] as usize;
                let vti = tri.vt[k];
                if vi < n && !filled[vi] && vti >= 0 && (vti as usize) < mesh.uvs.len() {
                    let u = mesh.uvs[vti as usize];
                    uvs[vi] = [u.u, u.v];
                    filled[vi] = true;
                }
            }
        }
        Some(uvs)
    } else {
        None
    };

    let mut indices: Vec<u32> = Vec::with_capacity(mesh.triangles.len() * 3);
    for tri in &mesh.triangles {
        indices.push(tri.v[0] as u32);
        indices.push(tri.v[1] as u32);
        indices.push(tri.v[2] as u32);
    }

    let enc = encode_draco_mesh(
        &positions,
        Some(&normals),
        vertex_uvs.as_deref(),
        &indices,
        DracoOptions::default(),
    )?;

    let mut bin = Vec::with_capacity(enc.drc_bytes.len() + 64);
    bin.extend_from_slice(&enc.drc_bytes);
    let drc_len = enc.drc_bytes.len();
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let mut views = vec![json!({ "buffer": 0, "byteOffset": 0, "byteLength": drc_len })];
    let mut img_vi: Option<usize> = None;
    if let Some(tex) = texture {
        let off = bin.len();
        bin.extend_from_slice(&tex.bytes);
        img_vi = Some(views.len());
        views.push(json!({ "buffer": 0, "byteOffset": off, "byteLength": tex.bytes.len() }));
    }

    let mut accessors = vec![
        json!({ "componentType": 5126, "count": n, "type": "VEC3", "min": pmin, "max": pmax }),
        json!({ "componentType": 5126, "count": n, "type": "VEC3" }),
    ];
    let mut prim_attrs = json!({ "POSITION": 0, "NORMAL": 1 });
    let mut draco_attrs = json!({ "POSITION": enc.position_id });
    if let Some(nid) = enc.normal_id {
        draco_attrs["NORMAL"] = json!(nid);
    }
    if has_uvs {
        let uv_acc = accessors.len();
        accessors.push(json!({ "componentType": 5126, "count": n, "type": "VEC2" }));
        prim_attrs["TEXCOORD_0"] = json!(uv_acc);
        if let Some(tid) = enc.texcoord_id {
            draco_attrs["TEXCOORD_0"] = json!(tid);
        }
    }
    let idx_acc = accessors.len();
    let idx_comp = if n <= 65_535 { 5123 } else { 5125 };
    accessors.push(json!({ "componentType": idx_comp, "count": indices.len(), "type": "SCALAR" }));

    let primitive = json!({
        "attributes": prim_attrs,
        "indices": idx_acc,
        "mode": 4,
        "material": 0,
        "extensions": {
            "KHR_draco_mesh_compression": {
                "bufferView": 0,
                "attributes": draco_attrs
            }
        }
    });

    let mut pbr = json!({
        "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
        "metallicFactor": 0.1,
        "roughnessFactor": 0.8
    });
    if texture.is_some() {
        pbr["baseColorTexture"] = json!({ "index": 0 });
    }
    let mut extensions_used = vec!["KHR_draco_mesh_compression"];
    let mut extensions_required = vec!["KHR_draco_mesh_compression"];
    if let Some(tex) = texture {
        match tex.format {
            DrapeTextureFormat::Jpeg => {}
            DrapeTextureFormat::Webp => {
                extensions_used.push("EXT_texture_webp");
                extensions_required.push("EXT_texture_webp");
            }
            DrapeTextureFormat::Ktx2 => {
                extensions_used.push("KHR_texture_basisu");
                extensions_required.push("KHR_texture_basisu");
            }
        }
    }

    let mut json_val = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-mesh" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": [primitive] }],
        "materials": [{ "pbrMetallicRoughness": pbr, "doubleSided": false }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": views,
        "accessors": accessors,
        "extensionsUsed": extensions_used,
        "extensionsRequired": extensions_required
    });
    if let (Some(tex), Some(ivi)) = (texture, img_vi) {
        json_val["images"] = json!([{ "bufferView": ivi, "mimeType": tex.format.mime_type() }]);
        json_val["samplers"] =
            json!([{ "magFilter": 9729, "minFilter": 9987, "wrapS": 33071, "wrapT": 33071 }]);
        let tex_obj = match tex.format {
            DrapeTextureFormat::Jpeg => json!({ "sampler": 0, "source": 0 }),
            DrapeTextureFormat::Webp => {
                json!({ "sampler": 0, "extensions": { "EXT_texture_webp": { "source": 0 } } })
            }
            DrapeTextureFormat::Ktx2 => {
                json!({ "sampler": 0, "extensions": { "KHR_texture_basisu": { "source": 0 } } })
            }
        };
        json_val["textures"] = json!([tex_obj]);
    }

    pack_glb_from_json_and_bin(&json_val, bin)
}
