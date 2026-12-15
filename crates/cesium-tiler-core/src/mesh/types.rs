//! # Mesh Data Types
//!
//! Plain data structures produced by the OBJ/MTL parsers in [`crate::mesh::io`].
//! They are intentionally simple POD-like structs so they can be passed between
//! pipeline stages without hidden state.

use std::path::PathBuf;

/// A 3D vertex position in the mesh's local coordinate frame (meters).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjVertex {
    /// X coordinate (meters, local frame).
    pub x: f32,
    /// Y coordinate (meters, local frame).
    pub y: f32,
    /// Z coordinate (meters, local frame).
    pub z: f32,
}

/// A 2D texture coordinate (UV), in `[0, 1]` range typically.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjUv {
    /// U coordinate.
    pub u: f32,
    /// V coordinate.
    pub v: f32,
}

/// A 3D vertex normal (unit vector, local frame).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjNormal {
    /// X component.
    pub x: f32,
    /// Y component.
    pub y: f32,
    /// Z component.
    pub z: f32,
}

/// A single triangle face referencing vertex/UV/normal indices.
///
/// Indices are **0-based** (converted from OBJ's 1-based at parse time).
/// A value of `-1` means "not present" (e.g. a face without UVs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjTriangle {
    /// Vertex indices (3 entries).
    pub v: [i32; 3],
    /// UV indices (3 entries), `-1` if absent.
    pub vt: [i32; 3],
    /// Normal indices (3 entries), `-1` if absent.
    pub vn: [i32; 3],
    /// Index into [`ObjMesh::materials`] for this triangle's material, or `-1`.
    pub material: i32,
}

/// A parsed material from an MTL file.
#[derive(Debug, Clone, PartialEq)]
pub struct MtlMaterial {
    /// Material name (from `newmtl`).
    pub name: String,
    /// Ambient color (RGB, 0..=1).
    pub ka: [f32; 3],
    /// Diffuse color (RGB, 0..=1).
    pub kd: [f32; 3],
    /// Specular color (RGB, 0..=1).
    pub ks: [f32; 3],
    /// Specular exponent.
    pub ns: f32,
    /// Dissolve (1.0 = opaque, 0.0 = fully transparent).
    pub d: f32,
    /// Diffuse texture path (from `map_Kd` or external glTF image URI), if any.
    pub map_kd: Option<PathBuf>,
    /// Pre-decoded embedded RGBA8 texture `(width, height, rgba_bytes)` from
    /// glTF `bufferView` or `data:` URI images, if any.
    pub embedded_rgba: Option<(u32, u32, Vec<u8>)>,
}

impl Default for MtlMaterial {
    fn default() -> Self {
        Self {
            name: String::new(),
            ka: [0.0, 0.0, 0.0],
            kd: [1.0, 1.0, 1.0],
            ks: [0.0, 0.0, 0.0],
            ns: 1.0,
            d: 1.0,
            map_kd: None,
            embedded_rgba: None,
        }
    }
}

/// A parsed OBJ mesh.
#[derive(Debug, Clone, Default)]
pub struct ObjMesh {
    /// Vertex positions.
    pub vertices: Vec<ObjVertex>,
    /// Texture coordinates.
    pub uvs: Vec<ObjUv>,
    /// Vertex normals.
    pub normals: Vec<ObjNormal>,
    /// Triangulated faces.
    pub triangles: Vec<ObjTriangle>,
    /// Materials referenced by this mesh (in order of first use).
    pub materials: Vec<MtlMaterial>,
    /// Name of the mesh (from `o` / `g` directive), if any.
    pub name: Option<String>,
    /// Source `.mtl` file path referenced by `mtllib`, if any.
    pub mtllib: Option<PathBuf>,
}

impl ObjMesh {
    /// Total number of triangles.
    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }

    /// Total number of vertices.
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    /// Axis-aligned bounding box of the mesh vertices (min, max).
    ///
    /// Returns `None` if the mesh has no vertices.
    pub fn bounds(&self) -> Option<MeshBounds> {
        if self.vertices.is_empty() {
            return None;
        }
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        for v in &self.vertices {
            min[0] = min[0].min(v.x);
            min[1] = min[1].min(v.y);
            min[2] = min[2].min(v.z);
            max[0] = max[0].max(v.x);
            max[1] = max[1].max(v.y);
            max[2] = max[2].max(v.z);
        }
        Some(MeshBounds {
            min: [min[0], min[1], min[2]],
            max: [max[0], max[1], max[2]],
        })
    }
}

/// Axis-aligned bounding box of a mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeshBounds {
    /// Minimum corner (x, y, z) in meters.
    pub min: [f32; 3],
    /// Maximum corner (x, y, z) in meters.
    pub max: [f32; 3],
}

impl MeshBounds {
    /// Longest edge length of the bounding box (meters).
    pub fn longest_edge(&self) -> f32 {
        let dx = self.max[0] - self.min[0];
        let dy = self.max[1] - self.min[1];
        let dz = self.max[2] - self.min[2];
        dx.max(dy).max(dz)
    }

    /// Center of the bounding box.
    pub fn center(&self) -> [f32; 3] {
        [
            (self.min[0] + self.max[0]) * 0.5,
            (self.min[1] + self.max[1]) * 0.5,
            (self.min[2] + self.max[2]) * 0.5,
        ]
    }
}

/// A reference to a texture file (relative path from the MTL/MTL directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureRef {
    /// Relative path to the texture file.
    pub path: PathBuf,
}

/// Convenience alias for a material with its texture.
pub type Material = MtlMaterial;
