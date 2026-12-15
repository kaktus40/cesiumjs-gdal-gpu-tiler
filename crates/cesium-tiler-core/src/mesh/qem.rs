//! # Fast Quadric Mesh Simplification (QEM)
//!
//! Implements the classic Garland & Heckbert (1997) quadric-error-metric
//! algorithm to reduce a triangle mesh to a target triangle count while
//! preserving its overall shape. Used to generate the multi-LOD levels of a
//! photogrammetric mesh tile.
//!
//! ## Algorithm (high level)
//!
//! 1. For every vertex, build a 4×4 **quadric matrix** `Q` that sums the
//!    squared distance to the planes of all incident triangles.
//! 2. For every edge `(u, v)`, compute the contraction cost
//!    `v_opt^T (Q_u + Q_v) v_opt`, where `v_opt` is the point minimizing the
//!    combined quadric (solved analytically; falls back to midpoint if the
//!    system is singular).
//! 3. Push all edges into a min-heap keyed by cost.
//! 4. Repeatedly pop the cheapest edge, contract it (merge `v` into `u`),
//!    update incident faces and quadrics, and refresh affected edges' costs.
//!    Stop when the triangle count reaches the target.
//!
//! ## Limitations (pragmatic scope)
//!
//! - UVs and normals are **carried from the surviving vertex** (no
//!   interpolation). Per-tile atlas re-baking (Increment 3D) will regenerate
//!   them.
//! - Boundary edges are not specially weighted (uniform quadrics). Good enough
//!   for photogrammetry where boundary artifacts are minor.
//! - Self-intersections are not prevented.

use super::types::{ObjMesh, ObjTriangle, ObjUv, ObjVertex};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

/// 4×4 symmetric quadric matrix stored as 10 unique floats (row-major upper
/// triangle): [a00, a01, a02, a03, a11, a12, a13, a22, a23, a33].
#[derive(Debug, Clone, Copy)]
struct Quadric([f64; 10]);

impl Quadric {
    fn zero() -> Self {
        Quadric([0.0; 10])
    }

    /// Add another quadric in place.
    fn add(&mut self, other: &Quadric) {
        for i in 0..10 {
            self.0[i] += other.0[i];
        }
    }

    /// Build the quadric for a single triangle plane.
    fn from_plane(nx: f64, ny: f64, nz: f64, d: f64) -> Self {
        // Q = [nx*nx, nx*ny, nx*nz, nx*d, ny*ny, ny*nz, ny*d, nz*nz, nz*d, d*d]
        Quadric([
            nx * nx,
            nx * ny,
            nx * nz,
            nx * d,
            ny * ny,
            ny * nz,
            ny * d,
            nz * nz,
            nz * d,
            d * d,
        ])
    }

    /// Evaluate the quadric error at a point.
    fn evaluate(&self, x: f64, y: f64, z: f64) -> f64 {
        let q = &self.0;
        // v^T Q v with v = [x,y,z,1]
        q[0] * x * x
            + 2.0 * q[1] * x * y
            + 2.0 * q[2] * x * z
            + 2.0 * q[3] * x
            + q[4] * y * y
            + 2.0 * q[5] * y * z
            + 2.0 * q[6] * y
            + q[7] * z * z
            + 2.0 * q[8] * z
            + q[9]
    }

    /// Solve for the optimal contraction point. Returns None if singular.
    fn optimal_point(&self) -> Option<[f64; 3]> {
        let q = &self.0;
        // Matrix (3x3) of the quadratic part:
        // [[q0, q1, q2],[q1, q4, q5],[q2, q5, q7]] * [x,y,z] = -[q3, q6, q8]
        let a = q[0];
        let b = q[1];
        let c = q[2];
        let d = q[4];
        let e = q[5];
        let f = q[7];
        let rhs_x = -q[3];
        let rhs_y = -q[6];
        let rhs_z = -q[8];

        let det = a * (d * f - e * e) - b * (b * f - c * e) + c * (b * e - c * d);
        if det.abs() < 1e-12 {
            return None;
        }
        let x = (rhs_x * (d * f - e * e) - b * (rhs_y * f - e * rhs_z)
            + c * (rhs_y * e - d * rhs_z))
            / det;
        let y = (a * (rhs_y * f - e * rhs_z) - rhs_x * (b * f - c * e)
            + c * (b * rhs_z - rhs_y * c))
            / det;
        let z = (a * (d * rhs_z - rhs_y * e) - b * (b * rhs_z - rhs_y * c)
            + rhs_x * (b * e - c * d))
            / det;
        Some([x, y, z])
    }
}

/// Configuration for QEM simplification.
#[derive(Debug, Clone, Copy)]
pub struct QemConfig {
    /// Target number of triangles in the simplified mesh.
    pub target_triangles: usize,
}

impl Default for QemConfig {
    fn default() -> Self {
        Self {
            target_triangles: 1000,
        }
    }
}

/// Simplify a mesh to approximately `target_triangles` triangles.
///
/// Returns a new mesh. If the input already has fewer triangles than the
/// target, the input is cloned unchanged.
pub fn simplify(mesh: &ObjMesh, config: &QemConfig) -> ObjMesh {
    if mesh.triangles.len() <= config.target_triangles {
        return mesh.clone();
    }

    let n_verts = mesh.vertices.len();
    let n_tris = mesh.triangles.len();

    // Per-vertex quadrics.
    let mut quadrics: Vec<Quadric> = vec![Quadric::zero(); n_verts];

    // Build face list with current validity. We'll track faces as Vec of triangles.
    // Use a Vec<Option<ObjTriangle>> for easy removal.
    let mut faces: Vec<Option<ObjTriangle>> = mesh.triangles.iter().copied().map(Some).collect();

    // Compute quadrics from initial faces.
    for tri in mesh.triangles.iter() {
        let v0 = tri.v[0] as usize;
        let v1 = tri.v[1] as usize;
        let v2 = tri.v[2] as usize;
        if v0 >= n_verts || v1 >= n_verts || v2 >= n_verts {
            continue;
        }
        let p0 = &mesh.vertices[v0];
        let p1 = &mesh.vertices[v1];
        let p2 = &mesh.vertices[v2];
        // Plane normal.
        let e1 = [p1.x - p0.x, p1.y - p0.y, p1.z - p0.z];
        let e2 = [p2.x - p0.x, p2.y - p0.y, p2.z - p0.z];
        let nx = e1[1] * e2[2] - e1[2] * e2[1];
        let ny = e1[2] * e2[0] - e1[0] * e2[2];
        let nz = e1[0] * e2[1] - e1[1] * e2[0];
        let len = (nx * nx + ny * ny + nz * nz).sqrt() as f64;
        if len < 1e-12 {
            continue;
        }
        let nx = nx as f64 / len;
        let ny = ny as f64 / len;
        let nz = nz as f64 / len;
        let d = -(nx * p0.x as f64 + ny * p0.y as f64 + nz * p0.z as f64);
        let q = Quadric::from_plane(nx, ny, nz, d);
        quadrics[v0].add(&q);
        quadrics[v1].add(&q);
        quadrics[v2].add(&q);
    }

    // Vertex validity and position (mutable during contraction).
    let mut vertex_pos: Vec<[f64; 3]> = mesh
        .vertices
        .iter()
        .map(|v| [v.x as f64, v.y as f64, v.z as f64])
        .collect();
    let mut vertex_alive: Vec<bool> = vec![true; n_verts];

    // Map from vertex index to its replacement (union-find style).
    let mut parent: Vec<usize> = (0..n_verts).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    // Build edge set (u < v) and per-vertex incident face lists for O(1) local updates.
    let mut edges: HashMap<(usize, usize), ()> = HashMap::new();
    let mut vert_faces: Vec<Vec<usize>> = vec![Vec::new(); n_verts];
    for (fi, tri) in mesh.triangles.iter().enumerate() {
        let vs = [tri.v[0] as usize, tri.v[1] as usize, tri.v[2] as usize];
        for k in 0..3 {
            let a = vs[k];
            if a < n_verts {
                vert_faces[a].push(fi);
            }
            let b = vs[(k + 1) % 3];
            if a == b {
                continue;
            }
            let key = if a < b { (a, b) } else { (b, a) };
            edges.insert(key, ());
        }
    }

    // Priority queue of edges by cost.
    #[derive(Clone)]
    struct EdgeEntry {
        cost: f64,
        u: usize,
        v: usize,
    }
    impl PartialEq for EdgeEntry {
        fn eq(&self, other: &Self) -> bool {
            self.cost == other.cost && self.u == other.u && self.v == other.v
        }
    }
    impl Eq for EdgeEntry {}
    impl PartialOrd for EdgeEntry {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for EdgeEntry {
        fn cmp(&self, other: &Self) -> Ordering {
            // Min-heap: reverse ordering by cost.
            other
                .cost
                .partial_cmp(&self.cost)
                .unwrap_or(Ordering::Equal)
        }
    }

    // Function to compute cost of contracting edge (u, v).
    let compute_cost =
        |u: usize, v: usize, quadrics: &[Quadric], vertex_pos: &[[f64; 3]]| -> (f64, [f64; 3]) {
            let qu = &quadrics[u];
            let qv = &quadrics[v];
            let mut qsum = *qu;
            qsum.add(qv);
            // Optimal point.
            let opt = qsum.optimal_point().unwrap_or_else(|| {
                // Midpoint fallback.
                [
                    (vertex_pos[u][0] + vertex_pos[v][0]) * 0.5,
                    (vertex_pos[u][1] + vertex_pos[v][1]) * 0.5,
                    (vertex_pos[u][2] + vertex_pos[v][2]) * 0.5,
                ]
            });
            let cost = qsum.evaluate(opt[0], opt[1], opt[2]);
            (cost, opt)
        };

    // Initial heap.
    let mut heap: BinaryHeap<EdgeEntry> = BinaryHeap::new();
    for &(u, v) in edges.keys() {
        let (cost, _) = compute_cost(u, v, &quadrics, &vertex_pos);
        heap.push(EdgeEntry { cost, u, v });
    }

    let mut current_tris = n_tris;
    // Track which edges are stale (will be skipped).
    // We'll use a simple approach: pop, check if both vertices alive and edge still valid.

    while current_tris > config.target_triangles {
        // Pop cheapest valid edge.
        let entry = match heap.pop() {
            Some(e) => e,
            None => break,
        };
        let u = find(&mut parent, entry.u);
        let v = find(&mut parent, entry.v);
        if u == v {
            continue;
        }
        if !vertex_alive[u] || !vertex_alive[v] {
            continue;
        }

        // Recompute cost to validate (stale check).
        let (cost, opt) = compute_cost(u, v, &quadrics, &vertex_pos);
        // Allow some staleness (cost changed); if significantly different, re-push and skip.
        if (cost - entry.cost).abs() > 1e-9 * (1.0 + cost.abs()) {
            heap.push(EdgeEntry { cost, u, v });
            continue;
        }

        // Contract: merge v into u.
        vertex_pos[u] = opt;
        // Add quadrics[v] into quadrics[u] without aliasing.
        let (left, right) = if u < v {
            let (a, b) = quadrics.split_at_mut(v);
            (&mut a[u], &b[0])
        } else {
            let (a, b) = quadrics.split_at_mut(u);
            (&mut b[0], &a[v])
        };
        left.add(right);
        vertex_alive[v] = false;
        parent[v] = u;

        // Update only faces incident to `v` (and prune dead/degenerate faces from `u`).
        let v_faces = std::mem::take(&mut vert_faces[v]);
        for fi in v_faces {
            if let Some(f) = faces[fi].as_mut() {
                for vi in f.v.iter_mut() {
                    let r = find(&mut parent, *vi as usize);
                    *vi = r as i32;
                }
                if f.v[0] == f.v[1] || f.v[1] == f.v[2] || f.v[0] == f.v[2] {
                    faces[fi] = None;
                    current_tris -= 1;
                } else {
                    vert_faces[u].push(fi);
                }
            }
        }
        // Compact `vert_faces[u]` and collect edges incident to `u`.
        let mut affected: Vec<(usize, usize)> = Vec::new();
        vert_faces[u].retain(|&fi| {
            let Some(f) = faces[fi].as_mut() else {
                return false;
            };
            for vi in f.v.iter_mut() {
                *vi = find(&mut parent, *vi as usize) as i32;
            }
            if f.v[0] == f.v[1] || f.v[1] == f.v[2] || f.v[0] == f.v[2] {
                faces[fi] = None;
                current_tris -= 1;
                return false;
            }
            let vs = [f.v[0] as usize, f.v[1] as usize, f.v[2] as usize];
            for k in 0..3 {
                let a = vs[k];
                let b = vs[(k + 1) % 3];
                if a != b {
                    affected.push(if a < b { (a, b) } else { (b, a) });
                }
            }
            true
        });
        affected.sort_unstable();
        affected.dedup();
        // Re-push affected edges with updated costs.
        for (a, b) in affected {
            if vertex_alive[a] && vertex_alive[b] {
                let (c, _) = compute_cost(a, b, &quadrics, &vertex_pos);
                heap.push(EdgeEntry {
                    cost: c,
                    u: a,
                    v: b,
                });
            }
        }
    }

    // Build output mesh from surviving faces and vertices.
    // Map old vertex indices to new compact indices.
    let mut new_index: HashMap<usize, usize> = HashMap::new();
    let mut new_vertices: Vec<ObjVertex> = Vec::new();
    let mut new_uvs: Vec<ObjUv> = Vec::new();
    let mut new_normals: Vec<super::types::ObjNormal> = Vec::new();

    // Collect surviving vertex indices (alive roots).
    let mut alive_roots: Vec<usize> = Vec::new();
    for (i, alive) in vertex_alive.iter().enumerate() {
        if *alive && parent[i] == i {
            alive_roots.push(i);
        }
    }
    // Also include vertices that are alive but whose parent changed (shouldn't happen for roots).
    for (i, alive) in vertex_alive.iter().enumerate() {
        if *alive && !alive_roots.contains(&i) {
            let r = find(&mut parent, i);
            if !alive_roots.contains(&r) {
                alive_roots.push(r);
            }
        }
    }

    for &vi in &alive_roots {
        new_index.insert(vi, new_vertices.len());
        let pos = vertex_pos[vi];
        new_vertices.push(ObjVertex {
            x: pos[0] as f32,
            y: pos[1] as f32,
            z: pos[2] as f32,
        });
        // Carry UV from original vertex if available.
        if vi < mesh.uvs.len() {
            new_uvs.push(mesh.uvs[vi]);
        } else {
            new_uvs.push(ObjUv { u: 0.0, v: 0.0 });
        }
        if vi < mesh.normals.len() {
            new_normals.push(mesh.normals[vi]);
        } else {
            new_normals.push(super::types::ObjNormal {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            });
        }
    }

    let mut new_triangles: Vec<ObjTriangle> = Vec::new();
    for f in faces.iter().flatten() {
        let v0 = find(&mut parent, f.v[0] as usize);
        let v1 = find(&mut parent, f.v[1] as usize);
        let v2 = find(&mut parent, f.v[2] as usize);
        if v0 == v1 || v1 == v2 || v0 == v2 {
            continue;
        }
        let ni0 = match new_index.get(&v0) {
            Some(&i) => i as i32,
            None => continue,
        };
        let ni1 = match new_index.get(&v1) {
            Some(&i) => i as i32,
            None => continue,
        };
        let ni2 = match new_index.get(&v2) {
            Some(&i) => i as i32,
            None => continue,
        };
        new_triangles.push(ObjTriangle {
            v: [ni0, ni1, ni2],
            vt: f.vt,
            vn: f.vn,
            material: f.material,
        });
    }

    ObjMesh {
        vertices: new_vertices,
        uvs: new_uvs,
        normals: new_normals,
        triangles: new_triangles,
        materials: mesh.materials.clone(),
        name: mesh.name.clone(),
        mtllib: mesh.mtllib.clone(),
    }
}

/// Generate multiple LOD levels by simplifying to decreasing triangle counts.
///
/// `ratios` are fractions of the original triangle count (e.g. `[1.0, 0.5, 0.25, 0.1]`).
/// Returns one mesh per ratio (including the original at ratio 1.0).
pub fn simplify_lod_levels(mesh: &ObjMesh, ratios: &[f32]) -> Vec<ObjMesh> {
    let mut result = Vec::with_capacity(ratios.len());
    let original_tris = mesh.triangles.len();
    for &r in ratios {
        if r >= 1.0 {
            result.push(mesh.clone());
        } else {
            let target = ((original_tris as f32 * r).round() as usize).max(4);
            let cfg = QemConfig {
                target_triangles: target,
            };
            result.push(simplify(mesh, &cfg));
        }
    }
    result
}
