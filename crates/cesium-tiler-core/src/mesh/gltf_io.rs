//! # glTF 2.0 Importer (`gltf_io`)
//!
//! Reads a glTF 2.0 asset (`.glb` binary container or `.gltf` JSON + external
//! `.bin` / images or base64 data URIs) and converts all `TRIANGLES` mesh
//! primitives into an [`ObjMesh`] (including materials and textures) so it can
//! flow through `build-mesh` and the texture atlas pipeline.
//!
//! ## Scope
//!
//! Dependency-free importer supporting multiple meshes/primitives, `POSITION`,
//! `NORMAL`, `TEXCOORD_0`, index accessors (skipping non-triangle modes),
//! `pbrMetallicRoughness` materials (`baseColorFactor`, `baseColorTexture`,
//! `EXT_texture_webp`), and images stored in `bufferView`s, `data:` URIs, or
//! external files.

use crate::gdal_io::read_image_rgba_from_bytes;
use crate::mesh::types::{MtlMaterial, ObjMesh, ObjNormal, ObjTriangle, ObjUv, ObjVertex};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::fs;
use std::path::Path;

/// Parse a `.glb` or `.gltf` file into an [`ObjMesh`].
pub fn parse_gltf(path: &Path) -> Result<ObjMesh> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let (json, buffers): (Value, Vec<Vec<u8>>) = match ext.as_str() {
        "glb" => read_glb(path)?,
        "gltf" => read_gltf(path)?,
        _ => bail!("Unsupported glTF extension '{}'", ext),
    };
    convert(&json, &buffers, path)
}

fn read_glb(path: &Path) -> Result<(Value, Vec<Vec<u8>>)> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if data.len() < 12 {
        bail!("Truncated GLB");
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != 0x46546C67 {
        bail!("Not a GLB file");
    }
    let _version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let _length = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let mut off = 12usize;
    let mut json_bytes: Option<Vec<u8>> = None;
    let mut bin_bytes: Vec<u8> = Vec::new();
    while off + 8 <= data.len() {
        let chunk_len =
            u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        let chunk_type =
            u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]]);
        off += 8;
        if off + chunk_len > data.len() {
            bail!("Truncated GLB chunk");
        }
        let chunk = &data[off..off + chunk_len];
        match chunk_type {
            0x4E4F534A => json_bytes = Some(chunk.to_vec()),
            0x004E4942 => bin_bytes = chunk.to_vec(),
            _ => {}
        }
        off += chunk_len;
    }
    let jb = json_bytes.context("GLB missing JSON chunk")?;
    let json: Value = serde_json::from_slice(&jb).context("parse GLB JSON")?;
    Ok((json, vec![bin_bytes]))
}

fn read_gltf(path: &Path) -> Result<(Value, Vec<Vec<u8>>)> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let json: Value = serde_json::from_str(&text).context("parse glTF JSON")?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut buffers: Vec<Vec<u8>> = Vec::new();
    if let Some(bufs) = json.get("buffers").and_then(|b| b.as_array()) {
        for b in bufs {
            if let Some(uri) = b.get("uri").and_then(|u| u.as_str()) {
                if uri.starts_with("data:") {
                    buffers.push(decode_data_uri(uri)?.0);
                    continue;
                } else {
                    let full = base.join(uri);
                    buffers.push(
                        fs::read(&full)
                            .with_context(|| format!("read buffer {}", full.display()))?,
                    );
                }
            } else {
                buffers.push(Vec::new());
            }
        }
    }
    Ok((json, buffers))
}

fn convert(json: &Value, buffers: &[Vec<u8>], path: &Path) -> Result<ObjMesh> {
    let meshes = json
        .get("meshes")
        .and_then(|m| m.as_array())
        .context("no meshes")?;
    let accessors = json
        .get("accessors")
        .and_then(|a| a.as_array())
        .context("no accessors")?;
    let buffer_views = json
        .get("bufferViews")
        .and_then(|b| b.as_array())
        .context("no bufferViews")?;

    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = ObjMesh {
        materials: extract_materials(json, buffers, buffer_views, base_dir),
        ..Default::default()
    };
    let mut has_any = false;

    for mesh in meshes {
        let prims = match mesh.get("primitives").and_then(|p| p.as_array()) {
            Some(p) => p,
            None => continue,
        };
        for prim in prims {
            let attrs = match prim.get("attributes") {
                Some(a) => a,
                None => continue,
            };
            let pos_acc_idx = attrs
                .get("POSITION")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);
            let nrm_acc_idx = attrs
                .get("NORMAL")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);
            let uv_acc_idx = attrs
                .get("TEXCOORD_0")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);
            let idx_acc_idx = prim
                .get("indices")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);

            let positions: Vec<[f32; 3]> = if let Some(i) = pos_acc_idx {
                read_vec3_f32(json, buffers, buffer_views, accessors, i)?
            } else {
                Vec::new()
            };
            if positions.is_empty() {
                continue;
            }
            let n = positions.len();
            let normals: Vec<[f32; 3]> = if let Some(i) = nrm_acc_idx {
                read_vec3_f32(json, buffers, buffer_views, accessors, i)
                    .unwrap_or_else(|_| vec![[0.0, 0.0, 1.0]; n])
            } else {
                vec![[0.0, 0.0, 1.0]; n]
            };
            let uvs: Vec<[f32; 2]> = if let Some(i) = uv_acc_idx {
                read_vec2_f32(json, buffers, buffer_views, accessors, i)
                    .unwrap_or_else(|_| vec![[0.0, 0.0]; n])
            } else {
                vec![[0.0, 0.0]; n]
            };

            let indices: Vec<u32> = if let Some(i) = idx_acc_idx {
                read_indices(json, buffers, buffer_views, accessors, i)?
            } else {
                (0..n as u32).collect()
            };

            let mode = prim.get("mode").and_then(|v| v.as_u64()).unwrap_or(4);
            if mode != 4 {
                continue; // skip non-triangle primitives
            }

            let mat_idx = prim
                .get("material")
                .and_then(|v| v.as_u64())
                .map(|x| x as i32)
                .filter(|&x| (x as usize) < out.materials.len())
                .unwrap_or(-1);

            let base_v = out.vertices.len() as i32;
            let base_uv = out.uvs.len() as i32;
            let base_n = out.normals.len() as i32;
            let has_uv = uv_acc_idx.is_some();
            let has_nrm = nrm_acc_idx.is_some();

            for (i, p) in positions.iter().enumerate() {
                out.vertices.push(ObjVertex {
                    x: p[0],
                    y: p[1],
                    z: p[2],
                });
                if i < normals.len() {
                    out.normals.push(ObjNormal {
                        x: normals[i][0],
                        y: normals[i][1],
                        z: normals[i][2],
                    });
                }
                if i < uvs.len() {
                    out.uvs.push(ObjUv {
                        u: uvs[i][0],
                        v: uvs[i][1],
                    });
                }
            }
            for chunk in indices.chunks(3) {
                if chunk.len() < 3 {
                    continue;
                }
                out.triangles.push(ObjTriangle {
                    v: [
                        base_v + chunk[0] as i32,
                        base_v + chunk[1] as i32,
                        base_v + chunk[2] as i32,
                    ],
                    vt: if has_uv {
                        [
                            base_uv + chunk[0] as i32,
                            base_uv + chunk[1] as i32,
                            base_uv + chunk[2] as i32,
                        ]
                    } else {
                        [-1, -1, -1]
                    },
                    vn: if has_nrm {
                        [
                            base_n + chunk[0] as i32,
                            base_n + chunk[1] as i32,
                            base_n + chunk[2] as i32,
                        ]
                    } else {
                        [-1, -1, -1]
                    },
                    material: mat_idx,
                });
            }
            has_any = true;
        }
    }

    if !has_any || out.vertices.is_empty() {
        bail!("glTF mesh has no vertices");
    }
    Ok(out)
}

fn accessor_bytes<'a>(
    _json: &Value,
    buffers: &'a [Vec<u8>],
    buffer_views: &[Value],
    accessors: &[Value],
    idx: usize,
) -> Result<(&'a [u8], usize, usize, usize, usize)> {
    // returns (slice, component_type, count, type_dim, byte_stride)
    let acc = &accessors[idx];
    let bv_idx = acc
        .get("bufferView")
        .and_then(|v| v.as_u64())
        .map(|x| x as usize);
    let count = acc.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let comp_type = acc
        .get("componentType")
        .and_then(|v| v.as_u64())
        .unwrap_or(5126) as usize;
    let type_str = acc.get("type").and_then(|v| v.as_str()).unwrap_or("SCALAR");
    let dim = match type_str {
        "SCALAR" => 1,
        "VEC2" => 2,
        "VEC3" => 3,
        "VEC4" => 4,
        _ => 1,
    };
    let acc_byte_offset = acc.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

    let (buf_idx, view_byte_offset, view_byte_stride, _view_byte_length) = if let Some(bvi) = bv_idx
    {
        let bv = &buffer_views[bvi];
        let bi = bv.get("buffer").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let voff = bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let vstride = bv
            .get("byteStride")
            .and_then(|v| v.as_u64())
            .map(|x| x as usize);
        let vlen = bv.get("byteLength").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        (bi, voff, vstride, vlen)
    } else {
        (0, 0, None, 0)
    };

    let buf = &buffers[buf_idx];
    let stride = view_byte_stride.unwrap_or(comp_size(comp_type) * dim);
    let start = view_byte_offset + acc_byte_offset;
    let end = start + count * stride;
    if end > buf.len() {
        bail!("accessor out of bounds");
    }
    Ok((&buf[start..end], comp_type, count, dim, stride))
}

fn comp_size(ct: usize) -> usize {
    match ct {
        5120 | 5121 => 1,
        5122 | 5123 => 2,
        5125 | 5126 => 4,
        _ => 4,
    }
}

fn read_f32_at(slice: &[u8], ct: usize, i: usize) -> f32 {
    match ct {
        5126 => f32::from_le_bytes([slice[i], slice[i + 1], slice[i + 2], slice[i + 3]]),
        5123 => u16::from_le_bytes([slice[i], slice[i + 1]]) as f32 / 65535.0,
        5121 => slice[i] as f32 / 255.0,
        _ => 0.0,
    }
}

fn read_vec3_f32(
    json: &Value,
    buffers: &[Vec<u8>],
    buffer_views: &[Value],
    accessors: &[Value],
    idx: usize,
) -> Result<Vec<[f32; 3]>> {
    let (slice, ct, count, dim, stride) =
        accessor_bytes(json, buffers, buffer_views, accessors, idx)?;
    let cs = comp_size(ct);
    let _ = dim;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        let mut v = [0.0f32; 3];
        for (k, slot) in v.iter_mut().enumerate() {
            let off = base + k * cs;
            *slot = read_f32_at(&slice[off..off + cs], ct, 0);
        }
        out.push(v);
    }
    Ok(out)
}

fn read_vec2_f32(
    json: &Value,
    buffers: &[Vec<u8>],
    buffer_views: &[Value],
    accessors: &[Value],
    idx: usize,
) -> Result<Vec<[f32; 2]>> {
    let (slice, ct, count, _dim, stride) =
        accessor_bytes(json, buffers, buffer_views, accessors, idx)?;
    let cs = comp_size(ct);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        let mut v = [0.0f32; 2];
        for (k, slot) in v.iter_mut().enumerate() {
            let off = base + k * cs;
            *slot = read_f32_at(&slice[off..off + cs], ct, 0);
        }
        out.push(v);
    }
    Ok(out)
}

fn read_indices(
    json: &Value,
    buffers: &[Vec<u8>],
    buffer_views: &[Value],
    accessors: &[Value],
    idx: usize,
) -> Result<Vec<u32>> {
    let (slice, ct, count, _dim, stride) =
        accessor_bytes(json, buffers, buffer_views, accessors, idx)?;
    let cs = comp_size(ct);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        let v = match ct {
            5121 => slice[base] as u32,
            5123 => u16::from_le_bytes([slice[base], slice[base + 1]]) as u32,
            5125 => u32::from_le_bytes([
                slice[base],
                slice[base + 1],
                slice[base + 2],
                slice[base + 3],
            ]),
            _ => 0u32,
        };
        let _ = cs;
        out.push(v);
    }
    Ok(out)
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for c in input.bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' || c == b' ' {
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn decode_data_uri(uri: &str) -> Result<(Vec<u8>, Option<&str>)> {
    let comma = uri.find(',').context("malformed data URI")?;
    let (meta, payload) = uri.split_at(comma);
    let payload = &payload[1..];
    let bytes = if meta.ends_with(";base64") {
        base64_decode(payload)?
    } else {
        payload.as_bytes().to_vec()
    };
    let mime = meta
        .strip_prefix("data:")
        .and_then(|s| s.split(';').next())
        .filter(|s| !s.is_empty());
    Ok((bytes, mime))
}

fn mime_to_ext(mime: Option<&str>) -> &'static str {
    match mime.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("image/png") => "png",
        Some("image/jpeg") | Some("image/jpg") => "jpg",
        Some("image/webp") => "webp",
        Some("image/tiff") => "tif",
        _ => "img",
    }
}

/// Extract glTF materials and their baseColor textures (from `bufferView`,
/// `data:` URI, or external file URI) into [`MtlMaterial`] entries.
fn extract_materials(
    json: &Value,
    buffers: &[Vec<u8>],
    buffer_views: &[Value],
    base_dir: &Path,
) -> Vec<MtlMaterial> {
    let mats = match json.get("materials").and_then(|v| v.as_array()) {
        Some(m) if !m.is_empty() => m,
        _ => return Vec::new(),
    };
    let textures = json
        .get("textures")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    let images = json
        .get("images")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    mats.iter()
        .enumerate()
        .map(|(idx, m)| {
            let mut out = MtlMaterial {
                name: m
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("gltf_mat_{idx}")),
                ..Default::default()
            };
            let pbr = m.get("pbrMetallicRoughness");
            if let Some(factor) = pbr
                .and_then(|p| p.get("baseColorFactor"))
                .and_then(|v| v.as_array())
            {
                if factor.len() >= 3 {
                    out.kd = [
                        factor[0].as_f64().unwrap_or(1.0) as f32,
                        factor[1].as_f64().unwrap_or(1.0) as f32,
                        factor[2].as_f64().unwrap_or(1.0) as f32,
                    ];
                }
                if factor.len() >= 4 {
                    out.d = factor[3].as_f64().unwrap_or(1.0) as f32;
                }
            }

            let tex_idx = pbr
                .and_then(|p| p.get("baseColorTexture"))
                .and_then(|t| t.get("index"))
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);

            if let Some(tex) = tex_idx.and_then(|ti| textures.get(ti)) {
                let img_idx = tex
                    .get("source")
                    .and_then(|v| v.as_u64())
                    .or_else(|| {
                        tex.get("extensions")
                            .and_then(|e| e.get("EXT_texture_webp"))
                            .and_then(|w| w.get("source"))
                            .and_then(|v| v.as_u64())
                    })
                    .map(|x| x as usize);

                if let Some(img) = img_idx.and_then(|ii| images.get(ii)) {
                    if let Some(bv_idx) = img.get("bufferView").and_then(|v| v.as_u64()) {
                        if let Some(bv) = buffer_views.get(bv_idx as usize) {
                            let buf_idx =
                                bv.get("buffer").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            let byte_off =
                                bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            let byte_len =
                                bv.get("byteLength").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            if let Some(buf) = buffers.get(buf_idx) {
                                if byte_off + byte_len <= buf.len() {
                                    let ext_hint =
                                        mime_to_ext(img.get("mimeType").and_then(|v| v.as_str()));
                                    out.embedded_rgba = read_image_rgba_from_bytes(
                                        &buf[byte_off..byte_off + byte_len],
                                        ext_hint,
                                    );
                                }
                            }
                        }
                    } else if let Some(uri) = img.get("uri").and_then(|v| v.as_str()) {
                        if uri.starts_with("data:") {
                            if let Ok((bytes, mime)) = decode_data_uri(uri) {
                                out.embedded_rgba =
                                    read_image_rgba_from_bytes(&bytes, mime_to_ext(mime));
                            }
                        } else {
                            out.map_kd = Some(base_dir.join(uri));
                        }
                    }
                }
            }
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imagery::{encode_drape_texture, DrapeTextureFormat};

    #[test]
    fn parse_gltf_reads_multi_primitive_materials_and_embedded_textures() {
        let dir = std::env::temp_dir().join(format!("ct_gltf_mat_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let glb_path = dir.join("multi.glb");

        // Two 4x4 JPEG textures: red (mat 0) and green (mat 1).
        let red_rgba = [255, 0, 0, 255].repeat(16);
        let green_rgba = [0, 255, 0, 255].repeat(16);
        let tex0 = encode_drape_texture(&red_rgba, 4, 4, DrapeTextureFormat::Jpeg, 95).unwrap();
        let tex1 = encode_drape_texture(&green_rgba, 4, 4, DrapeTextureFormat::Jpeg, 95).unwrap();

        let positions: [[f32; 3]; 6] = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [2.0, 0.0, 0.0],
            [3.0, 0.0, 0.0],
            [2.0, 1.0, 0.0],
        ];
        let uvs: [[f32; 2]; 6] = [
            [0.0, 0.0],
            [1.0, 0.0],
            [0.0, 1.0],
            [0.0, 0.0],
            [1.0, 0.0],
            [0.0, 1.0],
        ];

        let mut bin = Vec::new();
        let pos_off = bin.len();
        for p in &positions {
            for f in p {
                bin.extend_from_slice(&f.to_le_bytes());
            }
        }
        let pos_len = bin.len() - pos_off;

        let uv_off = bin.len();
        for u in &uvs {
            for f in u {
                bin.extend_from_slice(&f.to_le_bytes());
            }
        }
        let uv_len = bin.len() - uv_off;

        let idx0_off = bin.len();
        for i in [0u16, 1, 2] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        let idx0_len = bin.len() - idx0_off;
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }

        let idx1_off = bin.len();
        for i in [3u16, 4, 5] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        let idx1_len = bin.len() - idx1_off;
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }

        let t0_off = bin.len();
        bin.extend_from_slice(&tex0);
        let t0_len = tex0.len();
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }

        let t1_off = bin.len();
        bin.extend_from_slice(&tex1);
        let t1_len = tex1.len();
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }

        let json_val = serde_json::json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": pos_off, "byteLength": pos_len },
                { "buffer": 0, "byteOffset": uv_off, "byteLength": uv_len },
                { "buffer": 0, "byteOffset": idx0_off, "byteLength": idx0_len },
                { "buffer": 0, "byteOffset": idx1_off, "byteLength": idx1_len },
                { "buffer": 0, "byteOffset": t0_off, "byteLength": t0_len },
                { "buffer": 0, "byteOffset": t1_off, "byteLength": t1_len }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5126, "count": 6, "type": "VEC2" },
                { "bufferView": 2, "componentType": 5123, "count": 3, "type": "SCALAR" },
                { "bufferView": 3, "componentType": 5123, "count": 3, "type": "SCALAR" }
            ],
            "images": [
                { "bufferView": 4, "mimeType": "image/jpeg" },
                { "bufferView": 5, "mimeType": "image/jpeg" }
            ],
            "textures": [
                { "source": 0 },
                { "source": 1 }
            ],
            "materials": [
                { "name": "red_mat", "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } },
                { "name": "green_mat", "pbrMetallicRoughness": { "baseColorTexture": { "index": 1 } } }
            ],
            "meshes": [{
                "primitives": [
                    { "attributes": { "POSITION": 0, "TEXCOORD_0": 1 }, "indices": 2, "material": 0 },
                    { "attributes": { "POSITION": 0, "TEXCOORD_0": 1 }, "indices": 3, "material": 1 }
                ]
            }]
        });

        let mut json_bytes = serde_json::to_vec(&json_val).unwrap();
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
        fs::write(&glb_path, &glb).unwrap();

        let parsed = parse_gltf(&glb_path).unwrap();
        assert_eq!(parsed.triangles.len(), 2);
        assert_eq!(parsed.materials.len(), 2);
        assert_eq!(parsed.triangles[0].material, 0);
        assert_eq!(parsed.triangles[1].material, 1);
        assert!(parsed.materials[0].embedded_rgba.is_some());
        assert!(parsed.materials[1].embedded_rgba.is_some());
        let (w0, h0, _) = parsed.materials[0].embedded_rgba.as_ref().unwrap();
        assert_eq!((*w0, *h0), (4, 4));

        let _ = fs::remove_dir_all(&dir);
    }
}
