//! Pure-Rust wrapper over `meshopt` implementing the wire formats mandated by
//! glTF `EXT_meshopt_compression` (vertex codec v0 and triangle index codec v1).

use anyhow::{bail, Result};
use std::sync::Once;

/// Geometry compression mode for OGC 3D Tiles 1.1 `.glb` output (`build3dtiles` and `build-pointcloud`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MeshCompression {
    /// Raw IEEE-754 `f32` vertex attributes (with `u16` indices when <= 65,534 vertices).
    None,
    /// `KHR_mesh_quantization` (`u16` normalized positions/UVs, `i8` normals, `u16` indices).
    #[default]
    Quantize,
    /// `KHR_mesh_quantization` + `EXT_meshopt_compression` (`ATTRIBUTES` v0 / `TRIANGLES` v1).
    Meshopt,
    /// `KHR_draco_mesh_compression` pure-Rust Draco geometry compression (requires `--features draco`).
    Draco,
}

/// One-time initializer configuring `meshopt`'s thread-global index codec version to v1.
static MESHOPT_IDX_V1_INIT: Once = Once::new();

/// Ensure `meshopt::encoding::encode_index_buffer` emits `EXT_meshopt_compression` index codec v1.
#[inline]
fn ensure_index_version_v1() {
    MESHOPT_IDX_V1_INIT.call_once(|| unsafe {
        meshopt::encoding::encode_index_version(1);
    });
}

/// Encode an interleaved vertex attribute buffer using `meshopt` vertex codec **v0**
/// (required by the glTF `EXT_meshopt_compression` specification).
///
/// `stride` must be a multiple of 4 in `4..=256`, and `bytes.len() == count * stride`.
pub fn encode_meshopt_vertices(bytes: &[u8], count: usize, stride: usize) -> Result<Vec<u8>> {
    if !(4..=256).contains(&stride) || !stride.is_multiple_of(4) {
        bail!("EXT_meshopt_compression vertex stride must be a multiple of 4 in 4..=256, got {stride}");
    }
    if bytes.len() != count * stride {
        bail!(
            "Vertex buffer byte length {} does not match count ({}) * stride ({})",
            bytes.len(),
            count,
            stride
        );
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let bounds = unsafe { meshopt::ffi::meshopt_encodeVertexBufferBound(count, stride) };
    let mut out = vec![0u8; bounds];
    let size = unsafe {
        meshopt::ffi::meshopt_encodeVertexBufferLevel(
            out.as_mut_ptr(),
            out.len(),
            bytes.as_ptr().cast(),
            count,
            stride,
            2, // default compression level
            0, // EXT_meshopt_compression requires vertex codec v0
        )
    };
    if size == 0 {
        bail!("meshopt_encodeVertexBufferLevel failed (stride={stride}, count={count})");
    }
    out.resize(size, 0);
    Ok(out)
}

/// Encode a triangle index list using `meshopt` index codec **v1**
/// (`EXT_meshopt_compression` `TRIANGLES` mode).
pub fn encode_meshopt_triangles(indices: &[u32], vertex_count: usize) -> Result<Vec<u8>> {
    if !indices.len().is_multiple_of(3) {
        bail!(
            "TRIANGLES index count ({}) must be a multiple of 3",
            indices.len()
        );
    }
    if indices.is_empty() {
        return Ok(Vec::new());
    }
    ensure_index_version_v1();
    meshopt::encoding::encode_index_buffer(indices, vertex_count)
        .map_err(|e| anyhow::anyhow!("meshopt encode_index_buffer failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that vertex encoding emits codec v0 and index encoding emits codec v1
    /// with intact winding order.
    #[test]
    fn meshopt_vertex_v0_and_triangle_v1_roundtrip() {
        let verts: Vec<[u16; 4]> = (0..120u16).map(|i| [i * 10, i * 20, i * 30, 0]).collect();
        let bytes = bytemuck::cast_slice(&verts);
        let enc_v = encode_meshopt_vertices(bytes, verts.len(), 8).unwrap();
        assert_eq!(meshopt::encoding::decode_vertex_version(&enc_v), Some(0));
        let dec_v: Vec<[u16; 4]> =
            meshopt::encoding::decode_vertex_buffer(&enc_v, verts.len()).unwrap();
        assert_eq!(dec_v, verts);

        let mut indices = Vec::new();
        for i in 0..100u32 {
            indices.extend_from_slice(&[i, i + 1, i + 2]);
        }
        let enc_i = encode_meshopt_triangles(&indices, 120).unwrap();
        assert_eq!(meshopt::encoding::decode_index_version(&enc_i), Some(1));
        let dec_i_u16: Vec<u16> =
            meshopt::encoding::decode_index_buffer(&enc_i, indices.len()).unwrap();
        let dec_i: Vec<u32> = dec_i_u16.into_iter().map(u32::from).collect();
        assert_eq!(dec_i.len(), indices.len());
        // meshopt TRIANGLES codec rotates vertices within a triangle to optimize delta coding
        // while preserving winding order: (a,b,c) -> (a,b,c) | (b,c,a) | (c,a,b).
        for (d, o) in dec_i
            .as_chunks::<3>()
            .0
            .iter()
            .zip(indices.as_chunks::<3>().0.iter())
        {
            let valid = (d[0] == o[0] && d[1] == o[1] && d[2] == o[2])
                || (d[0] == o[1] && d[1] == o[2] && d[2] == o[0])
                || (d[0] == o[2] && d[1] == o[0] && d[2] == o[1]);
            assert!(valid, "decoded triangle {d:?} broke winding of {o:?}");
        }
    }
}
