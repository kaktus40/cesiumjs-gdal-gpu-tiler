//! # Minimal glTF 2.0 Importer (`gltf_io`)
//!
//! Reads a glTF 2.0 asset (`.glb` binary container or `.gltf` JSON + external
//! `.bin`) and converts its first mesh primitive into an [`ObjMesh`] so it can
//! flow through the same `build-mesh` pipeline as Wavefront OBJ.
//!
//! ## Scope
//!
//! This is a **minimal, dependency-free** importer: it handles a single mesh
//! with a single primitive, reading `POSITION`, `NORMAL`, `TEXCOORD_0` and
//! index accessors. Images/textures and animations are ignored; materials are
//! reduced to a single default material. It is sufficient to tile glTF meshes
//! produced by common photogrammetry exporters.

use crate::mesh::types::{ObjMesh, ObjNormal, ObjTriangle, ObjUv, ObjVertex};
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
                    let comma = uri.find(',').context("malformed data URI")?;
                    let (meta, payload) = uri.split_at(comma);
                    let payload = &payload[1..];
                    let bytes = if meta.ends_with(";base64") {
                        base64_decode(payload)?
                    } else {
                        payload.as_bytes().to_vec()
                    };
                    buffers.push(bytes);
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

fn convert(json: &Value, buffers: &[Vec<u8>], _path: &Path) -> Result<ObjMesh> {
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

    let mut out = ObjMesh::default();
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
                    material: -1,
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
