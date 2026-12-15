//! # Photogrammetric Mesh Pipeline (`mesh`)
//!
//! This module implements the **Phase 3** `build-mesh` pipeline: tiling large
//! photogrammetric meshes (`.obj` + `.mtl` + textures, or `.glb`/`.gltf`) into
//! an OGC 3D Tiles 1.1 pyramid.
//!
//! ## Beginner's Mental Model
//!
//! A photogrammetric mesh is a single huge textured 3D model produced by
//! software such as OpenDroneMap, RealityCapture or Meshroom from drone photos.
//! It is too large to load in a browser at once. This pipeline:
//! 1. **Parses** the mesh (vertices, UVs, normals, faces, materials) — [`io`].
//! 2. **Subdivides** it spatially into an adaptive octree of tiles ([`octree`]).
//! 3. **Simplifies** each tile with QEM to produce multi-LOD `REPLACE` levels (default `--qem-ratio 0.5`, opt-out via `--no-qem`).
//! 4. **Re-bakes** textures into per-tile atlases (MaxRects packing, UV remap, and RGBA pixel compositing into JPEG/WebP/KTX2).
//! 5. **Emits** quantized `.glb` 3D Tiles 1.1 (reuses [`crate::tiles3d`]).
//!
//! ## Current Status
//!
//! Increment **3A** (done): OBJ + MTL parsers with unit tests.
//! Increment **3B** (done): adaptive octree subdivision by triangle density.
//! Increment **3C** (done): QEM multi-LOD simplification.
//! Increment **3D** (done): MaxRects texture atlas packing and UV remapping.
//! Increment **3E** (done): generic ObjMesh -> .glb encoder (quantization + meshopt).
//! Increment **3F** (done): `build-mesh` CLI subcommand + orchestration + recipe.
//! Phase 3 (build-mesh) is complete.
//!
//! ## Key Design Decisions
//!
//! - **Streaming-friendly parsing**: OBJ/MTL are line-oriented text formats; we
//!   parse them line by line without loading the whole file into a single
//!   string, keeping memory bounded for multi-gigabyte meshes.
//! - **Zero-copy where possible**: vertex/UV/normal arrays are stored as flat
//!   `Vec` of POD structs; face indices are converted from 1-based (OBJ) to
//!   0-based (Rust) at parse time.
//! - **Triangulation**: polygonal faces (`f` with > 3 vertices) are fan-triangulated
//!   at parse time so downstream code only deals with triangles.

pub mod atlas;
pub mod build;
pub mod georef;
pub mod glb;
pub mod gltf_io;
pub mod io;
pub mod octree;
pub mod qem;
pub mod types;

pub use atlas::{
    build_submesh_atlas, composite_atlas_rgba, pack_for_mesh, pack_rects, remap_mesh_uvs,
    AtlasConfig, AtlasLayout, AtlasRect, SubmeshAtlas,
};
pub use build::{build_mesh, MeshBuildConfig, MeshBuildStats};
pub use glb::{encode_mesh_glb, encode_mesh_glb_with_texture, EmbeddedTexture};
pub use octree::{build_octree, OctreeConfig, OctreeNode};
pub use qem::{simplify, simplify_lod_levels, QemConfig};
pub use types::{Material, MeshBounds, MtlMaterial, ObjMesh, ObjTriangle, ObjVertex, TextureRef};

#[cfg(test)]
mod tests;
