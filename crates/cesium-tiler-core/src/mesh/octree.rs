//! # Adaptive Octree Subdivision
//!
//! Splits a textured mesh into an octree of spatial tiles driven by **triangle
//! density** (not a fixed grid), so dense city blocks get deeper subdivision
//! than sparse terrain. This mirrors the approach used by Cesium's Reality Tiler
//! and the Mesh2Tile pipeline.
//!
//! ## Algorithm (high level)
//!
//! 1. Compute the axis-aligned bounding box (AABB) of all mesh vertices → root.
//! 2. If the number of triangles whose AABB intersects the node is below
//!    `max_triangles_per_node`, stop (leaf).
//! 3. Otherwise split the node's AABB into 8 octants along its center and
//!    redistribute triangles to every octant whose AABB intersects the
//!    triangle's AABB.
//! 4. Recurse, up to `max_depth`.
//!
//! A triangle may belong to several sibling octants (overlap) — this is
//! intentional and keeps the subdivision lossless. Deduplication happens at
//! emission time.
//!
//! ## Geometric Error
//!
//! Each node carries a `geometric_error` (meters) estimated as half the
//! longest edge of its AABB. This is a simple, conservative estimate suitable
//! for `tileset.json` LOD selection; a more precise value can be computed from
//! the QEM simplification error in Increment 3C.

use super::types::{MeshBounds, ObjMesh};

/// A node in the adaptive octree.
#[derive(Debug, Clone)]
pub struct OctreeNode {
    /// Axis-aligned bounding box of this node (meters, local frame).
    pub bounds: MeshBounds,
    /// Indices into [`ObjMesh::triangles`] contained in (or overlapping) this node.
    pub triangle_indices: Vec<usize>,
    /// Child nodes (empty for leaves).
    pub children: Vec<OctreeNode>,
    /// Depth in the tree (root = 0).
    pub depth: u32,
    /// Conservative geometric error estimate (meters).
    pub geometric_error: f32,
    /// Whether this node is a leaf.
    pub is_leaf: bool,
}

impl OctreeNode {
    /// Number of triangles in this node (including children's, for leaves only the local set).
    pub fn triangle_count(&self) -> usize {
        self.triangle_indices.len()
    }

    /// Total number of leaf nodes in this subtree.
    pub fn leaf_count(&self) -> usize {
        if self.is_leaf {
            return 1;
        }
        self.children.iter().map(|c| c.leaf_count()).sum()
    }

    /// Total number of nodes in this subtree (including self).
    pub fn node_count(&self) -> usize {
        1 + self.children.iter().map(|c| c.node_count()).sum::<usize>()
    }

    /// Maximum depth of this subtree.
    pub fn max_depth(&self) -> u32 {
        if self.children.is_empty() {
            self.depth
        } else {
            self.children
                .iter()
                .map(|c| c.max_depth())
                .max()
                .unwrap_or(self.depth)
        }
    }
}

/// Configuration for octree subdivision.
#[derive(Debug, Clone, Copy)]
pub struct OctreeConfig {
    /// Maximum triangles per leaf node before subdivision.
    pub max_triangles_per_node: usize,
    /// Maximum subdivision depth (root = 0).
    pub max_depth: u32,
    /// Minimum node size (meters) below which subdivision stops.
    pub min_node_size: f32,
}

impl Default for OctreeConfig {
    fn default() -> Self {
        Self {
            max_triangles_per_node: 5000,
            max_depth: 8,
            min_node_size: 1.0,
        }
    }
}

/// Build an adaptive octree over a mesh.
pub fn build_octree(mesh: &ObjMesh, config: &OctreeConfig) -> OctreeNode {
    // Compute root bounds from all vertices.
    let root_bounds = mesh.bounds().unwrap_or(MeshBounds {
        min: [0.0, 0.0, 0.0],
        max: [1.0, 1.0, 1.0],
    });

    // All triangles belong to the root initially.
    let all_indices: Vec<usize> = (0..mesh.triangles.len()).collect();

    subdivide(mesh, root_bounds, all_indices, 0, config)
}

/// Recursive subdivision.
fn subdivide(
    mesh: &ObjMesh,
    bounds: MeshBounds,
    triangle_indices: Vec<usize>,
    depth: u32,
    config: &OctreeConfig,
) -> OctreeNode {
    let longest = bounds.longest_edge();
    let is_leaf = triangle_indices.len() <= config.max_triangles_per_node
        || depth >= config.max_depth
        || longest < config.min_node_size
        || triangle_indices.is_empty();

    let geometric_error = longest * 0.5;

    if is_leaf {
        return OctreeNode {
            bounds,
            triangle_indices,
            children: Vec::new(),
            depth,
            geometric_error,
            is_leaf: true,
        };
    }

    // Split into 8 octants.
    let center = bounds.center();
    let mut children_bounds = Vec::with_capacity(8);
    for xi in 0..2u8 {
        for yi in 0..2u8 {
            for zi in 0..2u8 {
                let min = [
                    if xi == 0 { bounds.min[0] } else { center[0] },
                    if yi == 0 { bounds.min[1] } else { center[1] },
                    if zi == 0 { bounds.min[2] } else { center[2] },
                ];
                let max = [
                    if xi == 0 { center[0] } else { bounds.max[0] },
                    if yi == 0 { center[1] } else { bounds.max[1] },
                    if zi == 0 { center[2] } else { bounds.max[2] },
                ];
                children_bounds.push(MeshBounds { min, max });
            }
        }
    }

    // Redistribute triangles to octants whose AABB intersects the triangle AABB.
    let mut child_tris: Vec<Vec<usize>> = vec![Vec::new(); 8];
    for &ti in &triangle_indices {
        let tri = &mesh.triangles[ti];
        let tri_bounds = triangle_aabb(mesh, tri);
        for (ci, cb) in children_bounds.iter().enumerate() {
            if aabb_intersect(cb, &tri_bounds) {
                child_tris[ci].push(ti);
            }
        }
    }

    // Recurse on non-empty children.
    let mut children = Vec::new();
    for (cb, tris) in children_bounds.into_iter().zip(child_tris) {
        if tris.is_empty() {
            continue;
        }
        children.push(subdivide(mesh, cb, tris, depth + 1, config));
    }

    OctreeNode {
        bounds,
        triangle_indices: Vec::new(), // interior nodes don't hold triangles
        children,
        depth,
        geometric_error,
        is_leaf: false,
    }
}

/// Compute the AABB of a triangle's three vertices.
fn triangle_aabb(mesh: &ObjMesh, tri: &super::types::ObjTriangle) -> MeshBounds {
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for &vi in &tri.v {
        if vi < 0 {
            continue;
        }
        let vi = vi as usize;
        if vi >= mesh.vertices.len() {
            continue;
        }
        let v = &mesh.vertices[vi];
        min[0] = min[0].min(v.x);
        min[1] = min[1].min(v.y);
        min[2] = min[2].min(v.z);
        max[0] = max[0].max(v.x);
        max[1] = max[1].max(v.y);
        max[2] = max[2].max(v.z);
    }
    MeshBounds { min, max }
}

/// AABB intersection test.
fn aabb_intersect(a: &MeshBounds, b: &MeshBounds) -> bool {
    a.min[0] <= b.max[0]
        && a.max[0] >= b.min[0]
        && a.min[1] <= b.max[1]
        && a.max[1] >= b.min[1]
        && a.min[2] <= b.max[2]
        && a.max[2] >= b.min[2]
}
