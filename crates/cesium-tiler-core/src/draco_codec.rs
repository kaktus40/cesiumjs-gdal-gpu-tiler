//! Pure-Rust Draco `.drc` mesh encoder for glTF `KHR_draco_mesh_compression`.
//!
//! Role in the pipeline: enabled via `--features draco` (`draco-core` pure Rust
//! crate, zero C++ dependencies). Encodes triangle mesh attributes (`POSITION`,
//! optional `NORMAL`, optional `TEXCOORD_0`) and triangle connectivity into a
//! single `.drc` payload for `KHR_draco_mesh_compression`.

use anyhow::Result;

/// Quantization and compression parameters for [`encode_draco_mesh`].
#[derive(Debug, Clone, Copy)]
pub struct DracoOptions {
    /// Quantization bits for `POSITION` (default `14`).
    pub position_bits: u32,
    /// Quantization bits for `NORMAL` (default `10`).
    pub normal_bits: u32,
    /// Quantization bits for `TEXCOORD_0` (default `12`).
    pub texcoord_bits: u32,
    /// Draco compression level `0..=10` (default `7`).
    pub compression_level: i32,
}

impl Default for DracoOptions {
    fn default() -> Self {
        Self {
            position_bits: 14,
            normal_bits: 10,
            texcoord_bits: 12,
            compression_level: 7,
        }
    }
}

/// Encoded `.drc` payload and glTF `KHR_draco_mesh_compression` attribute IDs.
#[derive(Debug, Clone)]
pub struct DracoEncodedMesh {
    /// Raw Draco `.drc` bitstream bytes.
    pub drc_bytes: Vec<u8>,
    /// Draco attribute ID for `POSITION` (always `0`).
    pub position_id: i32,
    /// Optional Draco attribute ID for `NORMAL`.
    pub normal_id: Option<i32>,
    /// Optional Draco attribute ID for `TEXCOORD_0`.
    pub texcoord_id: Option<i32>,
}

/// Encoded `.drc` payload and glTF `KHR_draco_mesh_compression` attribute IDs
/// for a `POINTS` point cloud.
#[derive(Debug, Clone)]
pub struct DracoEncodedPointCloud {
    /// Raw Draco `.drc` bitstream bytes.
    pub drc_bytes: Vec<u8>,
    /// Draco attribute ID for `POSITION`.
    pub position_id: i32,
    /// Optional Draco attribute ID for `COLOR_0` (`VEC4` `u8` normalized).
    pub color_id: Option<i32>,
    /// Optional Draco attribute ID for `_FEATURE_ID_0` (`SCALAR` `u32`).
    pub feature_id: Option<i32>,
}

/// Compute Draco `POSITION` quantization bits (`8..=22`) for a desired metric precision.
pub fn quantization_bits_for_precision(span_m: f32, precision_m: f32) -> u32 {
    let steps = (span_m.max(1e-3) / precision_m.max(1e-6)).ceil().max(2.0);
    (steps.log2().ceil() as u32).clamp(8, 22)
}

/// Return `true` when the `draco` Cargo feature is compiled in.
pub const fn is_draco_available() -> bool {
    cfg!(feature = "draco")
}

/// Encode a triangle mesh into a Draco `.drc` bitstream for `KHR_draco_mesh_compression`.
#[cfg(feature = "draco")]
pub fn encode_draco_mesh(
    positions: &[[f32; 3]],
    normals: Option<&[[f32; 3]]>,
    uvs: Option<&[[f32; 2]]>,
    indices: &[u32],
    opts: DracoOptions,
) -> Result<DracoEncodedMesh> {
    use anyhow::bail;
    use draco_core::{
        DataType, EncoderBuffer, EncoderOptions, GeometryAttributeType, Mesh, MeshEncoder,
        PointAttribute, PointIndex,
    };

    if positions.is_empty() || indices.is_empty() || !indices.len().is_multiple_of(3) {
        bail!("Draco encoder requires non-empty positions and triangle indices (multiple of 3)");
    }

    let mut mesh = Mesh::new();
    let mut enc_opts = EncoderOptions::new();
    enc_opts.set_compression_level(opts.compression_level.clamp(0, 10));

    let mut pos_attr = PointAttribute::new();
    pos_attr.init(
        GeometryAttributeType::Position,
        3,
        DataType::Float32,
        false,
        positions.len(),
    );
    let pos_flat: Vec<f32> = positions.iter().flat_map(|p| *p).collect();
    pos_attr.buffer_mut().update_f32s_le(0, &pos_flat);
    pos_attr.set_identity_mapping();
    let position_id = mesh.add_attribute(pos_attr);
    enc_opts.set_attribute_quantization(position_id, opts.position_bits.clamp(2, 30) as i32);

    let normal_id = if let Some(norms) = normals {
        if norms.len() == positions.len() {
            let mut norm_attr = PointAttribute::new();
            norm_attr.init(
                GeometryAttributeType::Normal,
                3,
                DataType::Float32,
                true,
                norms.len(),
            );
            let norm_flat: Vec<f32> = norms.iter().flat_map(|n| *n).collect();
            norm_attr.buffer_mut().update_f32s_le(0, &norm_flat);
            norm_attr.set_identity_mapping();
            let id = mesh.add_attribute(norm_attr);
            enc_opts.set_attribute_quantization(id, opts.normal_bits.clamp(2, 30) as i32);
            Some(id)
        } else {
            None
        }
    } else {
        None
    };

    let texcoord_id = if let Some(tex) = uvs {
        if tex.len() == positions.len() {
            let mut uv_attr = PointAttribute::new();
            uv_attr.init(
                GeometryAttributeType::TexCoord,
                2,
                DataType::Float32,
                false,
                tex.len(),
            );
            let uv_flat: Vec<f32> = tex.iter().flat_map(|t| *t).collect();
            uv_attr.buffer_mut().update_f32s_le(0, &uv_flat);
            uv_attr.set_identity_mapping();
            let id = mesh.add_attribute(uv_attr);
            enc_opts.set_attribute_quantization(id, opts.texcoord_bits.clamp(2, 30) as i32);
            Some(id)
        } else {
            None
        }
    } else {
        None
    };

    for tri in indices.as_chunks::<3>().0 {
        mesh.add_face([PointIndex(tri[0]), PointIndex(tri[1]), PointIndex(tri[2])]);
    }

    let mut encoder = MeshEncoder::new();
    encoder.set_mesh(mesh);
    let mut buffer = EncoderBuffer::new();
    encoder
        .encode(&enc_opts, &mut buffer)
        .map_err(|e| anyhow::anyhow!("Draco mesh encode failed: {e}"))?;

    Ok(DracoEncodedMesh {
        drc_bytes: buffer.data().to_vec(),
        position_id,
        normal_id,
        texcoord_id,
    })
}

/// Stub when compiled without `--features draco`.
#[cfg(not(feature = "draco"))]
pub fn encode_draco_mesh(
    _positions: &[[f32; 3]],
    _normals: Option<&[[f32; 3]]>,
    _uvs: Option<&[[f32; 2]]>,
    _indices: &[u32],
    _opts: DracoOptions,
) -> Result<DracoEncodedMesh> {
    anyhow::bail!(
        "KHR_draco_mesh_compression requested, but this binary was built without `--features draco` (rebuild with `cargo build --release --features draco`)"
    )
}

/// Encode a `POINTS` point cloud into a Draco `.drc` bitstream for `KHR_draco_mesh_compression`.
///
/// Uses `draco_core::Mesh` (`TRIANGULAR_MESH`) with sequential dummy faces covering
/// all `0..positions.len()` points because `KHR_draco_mesh_compression` and
/// CesiumJS `DracoLoader.decodeBufferView` reject `POINT_CLOUD` Draco geometry;
/// the glTF primitive omits `indices` and sets `mode: 0` (`POINTS`).
#[cfg(feature = "draco")]
pub fn encode_draco_pointcloud(
    positions: &[[f32; 3]],
    colors: Option<&[[u8; 4]]>,
    feature_ids: Option<&[u32]>,
    position_bits: u32,
    compression_level: i32,
) -> Result<DracoEncodedPointCloud> {
    use anyhow::bail;
    use draco_core::{
        DataType, EncoderBuffer, EncoderOptions, GeometryAttributeType, Mesh, MeshEncoder,
        PointAttribute, PointIndex,
    };

    let n = positions.len();
    if n == 0 {
        bail!("Draco point-cloud encoder requires non-empty positions");
    }

    let mut mesh = Mesh::new();
    let mut enc_opts = EncoderOptions::new();
    enc_opts.set_compression_level(compression_level.clamp(0, 10));

    let mut pos_attr = PointAttribute::new();
    pos_attr.init(
        GeometryAttributeType::Position,
        3,
        DataType::Float32,
        false,
        n,
    );
    let pos_flat: Vec<f32> = positions.iter().flat_map(|p| *p).collect();
    pos_attr.buffer_mut().update_f32s_le(0, &pos_flat);
    pos_attr.set_identity_mapping();
    let position_id = mesh.add_attribute(pos_attr);
    enc_opts.set_attribute_quantization(position_id, position_bits.clamp(2, 30) as i32);

    let color_id = if let Some(cols) = colors {
        if cols.len() == n {
            let mut col_attr = PointAttribute::new();
            col_attr.init(GeometryAttributeType::Color, 4, DataType::Uint8, true, n);
            let col_flat: Vec<u8> = cols.iter().flat_map(|c| *c).collect();
            col_attr.buffer_mut().write(0, &col_flat);
            col_attr.set_identity_mapping();
            Some(mesh.add_attribute(col_attr))
        } else {
            None
        }
    } else {
        None
    };

    let feature_id = if let Some(fids) = feature_ids {
        if fids.len() == n {
            let mut fid_attr = PointAttribute::new();
            fid_attr.init(
                GeometryAttributeType::Generic,
                1,
                DataType::Uint32,
                false,
                n,
            );
            let fid_bytes: Vec<u8> = fids.iter().flat_map(|f| f.to_le_bytes()).collect();
            fid_attr.buffer_mut().write(0, &fid_bytes);
            fid_attr.set_identity_mapping();
            Some(mesh.add_attribute(fid_attr))
        } else {
            None
        }
    } else {
        None
    };

    // Cover every vertex 0..n with dummy triangles so MeshEncoder retains all points.
    if n < 3 {
        let b = (n - 1) as u32;
        mesh.add_face([PointIndex(0), PointIndex(b.min(1)), PointIndex(b)]);
    } else {
        let mut i = 0usize;
        while i + 2 < n {
            mesh.add_face([
                PointIndex(i as u32),
                PointIndex((i + 1) as u32),
                PointIndex((i + 2) as u32),
            ]);
            i += 3;
        }
        if i < n {
            mesh.add_face([
                PointIndex((n - 3) as u32),
                PointIndex((n - 2) as u32),
                PointIndex((n - 1) as u32),
            ]);
        }
    }

    let mut encoder = MeshEncoder::new();
    encoder.set_mesh(mesh);
    let mut buffer = EncoderBuffer::new();
    encoder
        .encode(&enc_opts, &mut buffer)
        .map_err(|e| anyhow::anyhow!("Draco point-cloud encode failed: {e}"))?;

    Ok(DracoEncodedPointCloud {
        drc_bytes: buffer.data().to_vec(),
        position_id,
        color_id,
        feature_id,
    })
}

/// Stub when compiled without `--features draco`.
#[cfg(not(feature = "draco"))]
pub fn encode_draco_pointcloud(
    _positions: &[[f32; 3]],
    _colors: Option<&[[u8; 4]]>,
    _feature_ids: Option<&[u32]>,
    _position_bits: u32,
    _compression_level: i32,
) -> Result<DracoEncodedPointCloud> {
    anyhow::bail!(
        "KHR_draco_mesh_compression requested, but this binary was built without `--features draco` (rebuild with `cargo build --release --features draco`)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "draco")]
    #[test]
    fn draco_roundtrip_encodes_and_decodes_triangle_mesh() {
        let positions = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]];
        let normals = [[0.0, 0.0, 1.0]; 3];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let indices = [0, 1, 2];
        let enc = encode_draco_mesh(
            &positions,
            Some(&normals),
            Some(&uvs),
            &indices,
            DracoOptions::default(),
        )
        .unwrap();
        assert!(enc.drc_bytes.starts_with(b"DRACO"));

        let mut decoded = draco_core::Mesh::new();
        draco_core::MeshDecoder::new()
            .decode(
                &mut draco_core::DecoderBuffer::new(&enc.drc_bytes),
                &mut decoded,
            )
            .unwrap();
        assert_eq!(decoded.num_faces(), 1);
    }

    #[cfg(not(feature = "draco"))]
    #[test]
    fn draco_stub_returns_clear_error_without_feature() {
        let err = encode_draco_mesh(
            &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            None,
            None,
            &[0, 1, 2],
            DracoOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--features draco"));
    }
}
