//! Pure-Rust ear-clipping polygon triangulation with courtyard holes, procedural roof/tower
//! geometry generation, and binary glTF 2.0 (`.glb`) + `EXT_mesh_features` /
//! `EXT_structural_metadata` serialization.

use super::{geodetic_up, BuildingFeature, LayerKind};
use crate::ellipsoid::geodetic_to_ecef;
use crate::imagery::DrapeTextureFormat;
use crate::meshopt_codec::{encode_meshopt_triangles, encode_meshopt_vertices, MeshCompression};
use anyhow::{anyhow, Result};

#[inline]
pub(crate) fn ring_signed_area(pts: &[(f64, f64)]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut a = 0.0;
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        a += x0 * y1 - x1 * y0;
    }
    0.5 * a
}

#[inline]
fn cross2d(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

#[inline]
fn point_in_tri(p: (f64, f64), a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> bool {
    let c1 = cross2d(a, b, p);
    let c2 = cross2d(b, c, p);
    let c3 = cross2d(c, a, p);
    c1 >= -1e-12 && c2 >= -1e-12 && c3 >= -1e-12
}

/// Bridge one clockwise hole ring into a counter-clockwise outer ring at its rightmost vertex.
fn bridge_hole(outer: &mut Vec<(f64, f64)>, hole: &[(f64, f64)]) {
    if outer.len() < 3 || hole.len() < 3 {
        return;
    }
    // Find rightmost vertex M of hole
    let mut hm_idx = 0usize;
    for i in 1..hole.len() {
        if hole[i].0 > hole[hm_idx].0 || (hole[i].0 == hole[hm_idx].0 && hole[i].1 > hole[hm_idx].1)
        {
            hm_idx = i;
        }
    }
    let m = hole[hm_idx];

    // Cast horizontal ray +X from M to find closest intersection with outer ring edges
    let mut best_x = f64::INFINITY;
    let mut best_edge = 0usize;
    let mut found = false;
    let n = outer.len();
    for i in 0..n {
        let a = outer[i];
        let b = outer[(i + 1) % n];
        if (a.1 <= m.1 && b.1 > m.1) || (b.1 <= m.1 && a.1 > m.1) {
            let t = (m.1 - a.1) / (b.1 - a.1);
            let ix = a.0 + t * (b.0 - a.0);
            if ix >= m.0 - 1e-12 && ix < best_x {
                best_x = ix;
                best_edge = i;
                found = true;
            }
        }
    }

    // Choose bridge vertex on outer ring: closest vertex to M if ray found, else nearest Euclidean vertex
    let bridge_idx = if found {
        let a_idx = best_edge;
        let b_idx = (best_edge + 1) % n;
        let cand_idx = if outer[a_idx].0 >= outer[b_idx].0 {
            a_idx
        } else {
            b_idx
        };
        let p_cand = outer[cand_idx];
        let i_pt = (best_x, m.1);
        // Check if any reflex vertex lies inside triangle (M, I, P)
        let mut chosen = cand_idx;
        let mut best_dist2 = (p_cand.0 - m.0).powi(2) + (p_cand.1 - m.1).powi(2);
        for (vi, &v) in outer.iter().enumerate() {
            if vi == cand_idx || v.0 < m.0 {
                continue;
            }
            let in_t = if cross2d(m, i_pt, p_cand) >= 0.0 {
                point_in_tri(v, m, i_pt, p_cand)
            } else {
                point_in_tri(v, m, p_cand, i_pt)
            };
            if in_t {
                let d2 = (v.0 - m.0).powi(2) + (v.1 - m.1).powi(2);
                if d2 < best_dist2 {
                    best_dist2 = d2;
                    chosen = vi;
                }
            }
        }
        chosen
    } else {
        let mut chosen = 0usize;
        let mut best_d2 = f64::INFINITY;
        for (vi, &v) in outer.iter().enumerate() {
            let d2 = (v.0 - m.0).powi(2) + (v.1 - m.1).powi(2);
            if d2 < best_d2 {
                best_d2 = d2;
                chosen = vi;
            }
        }
        chosen
    };

    // Splice hole into outer ring: ... outer[bridge], hole[hm..], hole[..hm], hole[hm], outer[bridge], ...
    let mut merged = Vec::with_capacity(outer.len() + hole.len() + 2);
    merged.extend_from_slice(&outer[..=bridge_idx]);
    for k in 0..hole.len() {
        merged.push(hole[(hm_idx + k) % hole.len()]);
    }
    merged.push(hole[hm_idx]);
    merged.push(outer[bridge_idx]);
    if bridge_idx + 1 < outer.len() {
        merged.extend_from_slice(&outer[bridge_idx + 1..]);
    }
    *outer = merged;
}

/// Triangulate a 2D polygon with optional holes (returns `(merged_vertices, triangle_indices)`).
pub fn triangulate_polygon_with_holes(
    rings: &[Vec<(f64, f64)>],
) -> (Vec<(f64, f64)>, Vec<[usize; 3]>) {
    if rings.is_empty() || rings[0].len() < 3 {
        return (Vec::new(), Vec::new());
    }
    let mut poly = rings[0].clone();
    if ring_signed_area(&poly) < 0.0 {
        poly.reverse(); // enforce CCW outer ring
    }

    if rings.len() > 1 {
        let mut holes: Vec<Vec<(f64, f64)>> = rings[1..]
            .iter()
            .filter(|h| h.len() >= 3)
            .map(|h| {
                let mut hc = h.clone();
                if ring_signed_area(&hc) > 0.0 {
                    hc.reverse(); // enforce CW hole
                }
                hc
            })
            .collect();
        // Sort holes by rightmost X descending before bridging
        holes.sort_by(|a, b| {
            let max_a = a.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let max_b = b.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            max_b.total_cmp(&max_a)
        });
        for h in &holes {
            bridge_hole(&mut poly, h);
        }
    }

    let n = poly.len();
    if n < 3 {
        return (poly, Vec::new());
    }
    if n == 3 {
        return (poly, vec![[0, 1, 2]]);
    }

    // Ear clipping
    let mut idx_list: Vec<usize> = (0..n).collect();
    let mut tris: Vec<[usize; 3]> = Vec::with_capacity(n - 2);
    let mut guard = n * n;

    while idx_list.len() > 3 && guard > 0 {
        guard -= 1;
        let len = idx_list.len();
        let mut clipped = false;
        for i in 0..len {
            let prev = idx_list[(i + len - 1) % len];
            let curr = idx_list[i];
            let next = idx_list[(i + 1) % len];
            let a = poly[prev];
            let b = poly[curr];
            let c = poly[next];
            if cross2d(a, b, c) <= 1e-16 {
                continue;
            }
            let mut has_inside = false;
            for &other in &idx_list {
                if other == prev || other == curr || other == next {
                    continue;
                }
                let p = poly[other];
                if (p.0 - a.0).abs() < 1e-13 && (p.1 - a.1).abs() < 1e-13 {
                    continue;
                }
                if (p.0 - b.0).abs() < 1e-13 && (p.1 - b.1).abs() < 1e-13 {
                    continue;
                }
                if (p.0 - c.0).abs() < 1e-13 && (p.1 - c.1).abs() < 1e-13 {
                    continue;
                }
                if point_in_tri(p, a, b, c) {
                    has_inside = true;
                    break;
                }
            }
            if !has_inside {
                tris.push([prev, curr, next]);
                idx_list.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            // Degenerate/self-touching vertex fallback: clip vertex with positive area or smallest ear
            let mut fallback_i = 0usize;
            for i in 0..len {
                let prev = idx_list[(i + len - 1) % len];
                let curr = idx_list[i];
                let next = idx_list[(i + 1) % len];
                if cross2d(poly[prev], poly[curr], poly[next]) > 0.0 {
                    fallback_i = i;
                    break;
                }
            }
            let prev = idx_list[(fallback_i + len - 1) % len];
            let curr = idx_list[fallback_i];
            let next = idx_list[(fallback_i + 1) % len];
            if cross2d(poly[prev], poly[curr], poly[next]).abs() > 1e-16 {
                tris.push([prev, curr, next]);
            }
            idx_list.remove(fallback_i);
        }
    }
    if idx_list.len() == 3 {
        tris.push([idx_list[0], idx_list[1], idx_list[2]]);
    }

    (poly, tris)
}

// --- Binary glTF 2.0 (.glb) builder with EXT_mesh_features + EXT_structural_metadata ---

struct FeatureMeta {
    kind: &'static str,
    usage: String,
    nature: String,
    height_m: f32,
    floors: u16,
    wall_mat: String,
    roof_mat: String,
    year: String,
}

pub(super) struct DrapeTexture {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub image_bytes: Vec<u8>,
    pub format: DrapeTextureFormat,
}

struct MeshBinBuilder {
    bin: Vec<u8>,
    buffer_views: Vec<serde_json::Value>,
    fallback_bytes: usize,
    use_meshopt: bool,
}

impl MeshBinBuilder {
    fn new(capacity: usize, use_meshopt: bool) -> Self {
        Self {
            bin: Vec::with_capacity(capacity),
            buffer_views: Vec::with_capacity(28),
            fallback_bytes: 0,
            use_meshopt,
        }
    }

    fn alloc_fallback(&mut self, byte_len: usize) -> usize {
        while !self.fallback_bytes.is_multiple_of(4) {
            self.fallback_bytes += 1;
        }
        let off = self.fallback_bytes;
        self.fallback_bytes += byte_len;
        off
    }

    fn push_raw(&mut self, bytes: &[u8], target: Option<u32>, byte_stride: Option<u32>) -> usize {
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        let off = self.bin.len();
        self.bin.extend_from_slice(bytes);
        let idx = self.buffer_views.len();
        let mut bv = serde_json::json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": bytes.len()
        });
        if let Some(t) = target {
            bv["target"] = serde_json::json!(t);
        }
        if let Some(stride) = byte_stride {
            bv["byteStride"] = serde_json::json!(stride);
        }
        self.buffer_views.push(bv);
        idx
    }

    fn push_attr(
        &mut self,
        raw_bytes: &[u8],
        count: usize,
        meshopt_stride: u32,
        raw_stride: Option<u32>,
    ) -> Result<usize> {
        if !self.use_meshopt || count == 0 {
            return Ok(self.push_raw(raw_bytes, Some(34962), raw_stride));
        }
        let compressed = encode_meshopt_vertices(raw_bytes, count, meshopt_stride as usize)?;
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        let comp_off = self.bin.len();
        self.bin.extend_from_slice(&compressed);
        let fb_off = self.alloc_fallback(raw_bytes.len());
        let idx = self.buffer_views.len();
        self.buffer_views.push(serde_json::json!({
            "buffer": 1,
            "byteOffset": fb_off,
            "byteLength": raw_bytes.len(),
            "byteStride": meshopt_stride,
            "target": 34962,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": comp_off,
                    "byteLength": compressed.len(),
                    "byteStride": meshopt_stride,
                    "count": count,
                    "mode": "ATTRIBUTES"
                }
            }
        }));
        Ok(idx)
    }

    fn push_indices(&mut self, indices: &[u32], positions_len: usize) -> Result<(usize, u32)> {
        let (raw_bytes, comp_type) = pack_indices_bytes(indices, positions_len);
        if !self.use_meshopt || indices.is_empty() || !indices.len().is_multiple_of(3) {
            return Ok((self.push_raw(&raw_bytes, Some(34963), None), comp_type));
        }
        let idx_stride: u32 = if comp_type == 5123 { 2 } else { 4 };
        let compressed = encode_meshopt_triangles(indices, positions_len)?;
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        let comp_off = self.bin.len();
        self.bin.extend_from_slice(&compressed);
        let fb_off = self.alloc_fallback(raw_bytes.len());
        let idx = self.buffer_views.len();
        self.buffer_views.push(serde_json::json!({
            "buffer": 1,
            "byteOffset": fb_off,
            "byteLength": raw_bytes.len(),
            "target": 34963,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": comp_off,
                    "byteLength": compressed.len(),
                    "byteStride": idx_stride,
                    "count": indices.len(),
                    "mode": "TRIANGLES"
                }
            }
        }));
        Ok((idx, comp_type))
    }
}

fn pack_indices_bytes(idx_slice: &[u32], positions_len: usize) -> (Vec<u8>, u32) {
    if positions_len <= 65_534 {
        let u16_idx: Vec<u16> = idx_slice.iter().map(|&i| i as u16).collect();
        (bytemuck::cast_slice(&u16_idx).to_vec(), 5123)
    } else {
        (bytemuck::cast_slice(idx_slice).to_vec(), 5125)
    }
}

pub(super) struct TileMeshBuilder {
    center_ecef: [f64; 3],
    track_uvs: bool,
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    colors: Vec<[u8; 4]>,
    feature_ids: Vec<u32>,
    lonlats: Vec<[f64; 2]>,
    pub(super) indices: Vec<u32>,
    pub(super) roof_indices: Vec<u32>,
    features: Vec<FeatureMeta>,
}

impl TileMeshBuilder {
    pub(super) fn new(center_ecef: [f64; 3], track_uvs: bool) -> Self {
        Self {
            center_ecef,
            track_uvs,
            positions: Vec::new(),
            normals: Vec::new(),
            colors: Vec::new(),
            feature_ids: Vec::new(),
            lonlats: Vec::new(),
            indices: Vec::new(),
            roof_indices: Vec::new(),
            features: Vec::new(),
        }
    }

    pub(super) fn tri_count(&self) -> u64 {
        ((self.indices.len() + self.roof_indices.len()) / 3) as u64
    }

    #[inline]
    fn ecef_to_gltf_pos(&self, ecef: [f64; 3]) -> [f32; 3] {
        let dx = (ecef[0] - self.center_ecef[0]) as f32;
        let dy = (ecef[1] - self.center_ecef[1]) as f32;
        let dz = (ecef[2] - self.center_ecef[2]) as f32;
        // Inverse of CesiumJS Y_UP_TO_Z_UP ((gx, gy, gz) -> (gx, -gz, gy)):
        [dx, dz, -dy]
    }

    #[inline]
    fn ecef_to_gltf_norm(n: [f64; 3]) -> [f32; 3] {
        [n[0] as f32, n[2] as f32, -n[1] as f32]
    }

    #[inline]
    fn push_roof_tri(
        &mut self,
        a_llz: (f64, f64, f64),
        b_llz: (f64, f64, f64),
        c_llz: (f64, f64, f64),
        rgba: [u8; 4],
        fid: u32,
    ) {
        let a = geodetic_to_ecef(a_llz.0, a_llz.1, a_llz.2);
        let b = geodetic_to_ecef(b_llz.0, b_llz.1, b_llz.2);
        let c = geodetic_to_ecef(c_llz.0, c_llz.1, c_llz.2);
        self.push_tri_inner(
            a,
            b,
            c,
            [[a_llz.0, a_llz.1], [b_llz.0, b_llz.1], [c_llz.0, c_llz.1]],
            rgba,
            fid,
            true,
        );
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn push_tri_inner(
        &mut self,
        a: [f64; 3],
        b: [f64; 3],
        c: [f64; 3],
        lls: [[f64; 2]; 3],
        rgba: [u8; 4],
        fid: u32,
        is_roof: bool,
    ) {
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let nx = e1[1] * e2[2] - e1[2] * e2[1];
        let ny = e1[2] * e2[0] - e1[0] * e2[2];
        let nz = e1[0] * e2[1] - e1[1] * e2[0];
        let len = (nx * nx + ny * ny + nz * nz).sqrt();
        if len < 1e-8 {
            return;
        }
        let n_gltf = Self::ecef_to_gltf_norm([nx / len, ny / len, nz / len]);
        let base = self.positions.len() as u32;
        for (i, p) in [a, b, c].into_iter().enumerate() {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
            if self.track_uvs {
                self.lonlats.push(lls[i]);
            }
        }
        let dst = if is_roof && self.track_uvs {
            &mut self.roof_indices
        } else {
            &mut self.indices
        };
        dst.extend_from_slice(&[base, base + 1, base + 2]);
    }

    #[inline]
    fn push_quad_flat(
        &mut self,
        p0: [f64; 3],
        p1: [f64; 3],
        p2: [f64; 3],
        p3: [f64; 3],
        rgba: [u8; 4],
        fid: u32,
    ) {
        self.push_quad_inner(p0, p1, p2, p3, [[0.0, 0.0]; 4], rgba, fid, false);
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn push_roof_quad(
        &mut self,
        ll0: (f64, f64),
        z0: f64,
        ll1: (f64, f64),
        z1: f64,
        ll2: (f64, f64),
        z2: f64,
        ll3: (f64, f64),
        z3: f64,
        rgba: [u8; 4],
        fid: u32,
    ) {
        let p0 = geodetic_to_ecef(ll0.0, ll0.1, z0);
        let p1 = geodetic_to_ecef(ll1.0, ll1.1, z1);
        let p2 = geodetic_to_ecef(ll2.0, ll2.1, z2);
        let p3 = geodetic_to_ecef(ll3.0, ll3.1, z3);
        self.push_quad_inner(
            p0,
            p1,
            p2,
            p3,
            [
                [ll0.0, ll0.1],
                [ll1.0, ll1.1],
                [ll2.0, ll2.1],
                [ll3.0, ll3.1],
            ],
            rgba,
            fid,
            true,
        );
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn push_quad_inner(
        &mut self,
        p0: [f64; 3],
        p1: [f64; 3],
        p2: [f64; 3],
        p3: [f64; 3],
        lls: [[f64; 2]; 4],
        rgba: [u8; 4],
        fid: u32,
        is_roof: bool,
    ) {
        let e1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let e2 = [p3[0] - p0[0], p3[1] - p0[1], p3[2] - p0[2]];
        let nx = e1[1] * e2[2] - e1[2] * e2[1];
        let ny = e1[2] * e2[0] - e1[0] * e2[2];
        let nz = e1[0] * e2[1] - e1[1] * e2[0];
        let len = (nx * nx + ny * ny + nz * nz).sqrt();
        if len < 1e-8 {
            return;
        }
        let n_gltf = Self::ecef_to_gltf_norm([nx / len, ny / len, nz / len]);
        let base = self.positions.len() as u32;
        for (i, p) in [p0, p1, p2, p3].into_iter().enumerate() {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
            if self.track_uvs {
                self.lonlats.push(lls[i]);
            }
        }
        let dst = if is_roof && self.track_uvs {
            &mut self.roof_indices
        } else {
            &mut self.indices
        };
        dst.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    /// Emit a crisp 3D tapered lattice steel pylon with two horizontal cross-arms.
    fn add_pylon(&mut self, b: &BuildingFeature, fid: u32) {
        let h = (b.z_top - b.z_bot).max(4.0);
        let z0 = b.z_bot;
        let z1 = b.z_bot + 0.65 * h;
        let z2 = b.z_top;
        let m_lat = 1.0 / 111_320.0;
        let m_lon = 1.0 / (111_320.0 * b.lat_c.to_radians().cos().abs().max(0.1));

        let ring_at = |half_m: f64, z: f64| -> [[f64; 3]; 4] {
            let dl = half_m * m_lon;
            let da = half_m * m_lat;
            [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, z),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, z),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, z),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, z),
            ]
        };

        let r0 = ring_at(2.1, z0);
        let r1 = ring_at(1.05, z1);
        let r2 = ring_at(0.55, z2);
        for i in 0..4 {
            let j = (i + 1) % 4;
            self.push_quad_flat(r0[i], r0[j], r1[j], r1[i], b.wall_rgba, fid);
            self.push_quad_flat(r1[i], r1[j], r2[j], r2[i], b.wall_rgba, fid);
        }
        // Top cap
        self.push_quad_flat(r2[0], r2[1], r2[2], r2[3], b.roof_rgba, fid);

        // Two horizontal cross-arms near the top
        for (frac, half_w) in [(0.78, 4.8_f64), (0.93, 3.6_f64)] {
            let za = b.z_bot + frac * h;
            let zb = za + 0.65;
            let dl = half_w * m_lon;
            let da = 0.45 * m_lat;
            let bot = [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, za),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, za),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, za),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, za),
            ];
            let top = [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, zb),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, zb),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, zb),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, zb),
            ];
            for i in 0..4 {
                let j = (i + 1) % 4;
                self.push_quad_flat(bot[i], bot[j], top[j], top[i], b.roof_rgba, fid);
            }
            self.push_quad_flat(top[0], top[1], top[2], top[3], b.roof_rgba, fid);
        }
    }

    /// Try emitting a true hipped/gabled roof for convex 4-vertex houses when `z_top > z_eaves + 0.8`.
    fn try_add_hipped_roof(&mut self, b: &BuildingFeature, fid: u32) -> bool {
        if b.layer_kind != LayerKind::Building
            || b.rings.len() != 1
            || b.rings[0].len() != 4
            || b.z_top <= b.z_eaves + 0.8
            || (b.z_top - b.z_eaves) > 12.0
        {
            return false;
        }
        let mut q = b.rings[0].clone();
        if ring_signed_area(&q) < 0.0 {
            q.reverse();
        }
        // Verify strict convexity
        for i in 0..4 {
            if cross2d(q[i], q[(i + 1) % 4], q[(i + 2) % 4]) <= 1e-14 {
                return false;
            }
        }
        let cos_lat = b.lat_c.to_radians().cos().abs().max(0.1);
        let dist2 = |a: (f64, f64), c: (f64, f64)| -> f64 {
            let dx = (c.0 - a.0) * cos_lat;
            let dy = c.1 - a.1;
            dx * dx + dy * dy
        };
        let d01 = dist2(q[0], q[1]) + dist2(q[2], q[3]);
        let d12 = dist2(q[1], q[2]) + dist2(q[3], q[0]);
        // Rotate quad so edges (0,1) and (2,3) are the LONGER sides (ridge runs parallel to them)
        if d12 > d01 {
            q.rotate_left(1);
        }
        let m_w = (0.5 * (q[3].0 + q[0].0), 0.5 * (q[3].1 + q[0].1));
        let m_e = (0.5 * (q[1].0 + q[2].0), 0.5 * (q[1].1 + q[2].1));
        let r0_ll = (
            m_w.0 + 0.15 * (m_e.0 - m_w.0),
            m_w.1 + 0.15 * (m_e.1 - m_w.1),
        );
        let r1_ll = (
            m_w.0 + 0.85 * (m_e.0 - m_w.0),
            m_w.1 + 0.85 * (m_e.1 - m_w.1),
        );

        // 2 main sloped faces + 2 hipped end triangles
        self.push_roof_quad(
            q[0],
            b.z_eaves,
            q[1],
            b.z_eaves,
            r1_ll,
            b.z_top,
            r0_ll,
            b.z_top,
            b.roof_rgba,
            fid,
        );
        self.push_roof_tri(
            (q[1].0, q[1].1, b.z_eaves),
            (q[2].0, q[2].1, b.z_eaves),
            (r1_ll.0, r1_ll.1, b.z_top),
            b.roof_rgba,
            fid,
        );
        self.push_roof_quad(
            q[2],
            b.z_eaves,
            q[3],
            b.z_eaves,
            r0_ll,
            b.z_top,
            r1_ll,
            b.z_top,
            b.roof_rgba,
            fid,
        );
        self.push_roof_tri(
            (q[3].0, q[3].1, b.z_eaves),
            (q[0].0, q[0].1, b.z_eaves),
            (r0_ll.0, r0_ll.1, b.z_top),
            b.roof_rgba,
            fid,
        );
        true
    }

    pub(super) fn add_building(&mut self, b: &BuildingFeature) {
        let start_tris = self.indices.len() + self.roof_indices.len();
        let fid = self.features.len() as u32;

        if b.layer_kind == LayerKind::Tower {
            self.add_pylon(b, fid);
        } else if let Some(ref ds) = b.draped_surface {
            // 1. Indexed sloped 2.5D CDT canopy/surface roof (~3x fewer vertices than unindexed)
            let vn = ds.vertices.len();
            let mut ecef_top: Vec<[f64; 3]> = Vec::with_capacity(vn);
            let mut norm_acc: Vec<[f64; 3]> = vec![[0.0; 3]; vn];
            for &(lon, lat, _zb, zt) in &ds.vertices {
                ecef_top.push(geodetic_to_ecef(lon, lat, zt));
            }
            for &[i0, i1, i2] in &ds.triangles {
                let a = ecef_top[i0];
                let b_pt = ecef_top[i1];
                let c = ecef_top[i2];
                let u = [b_pt[0] - a[0], b_pt[1] - a[1], b_pt[2] - a[2]];
                let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                let n = [
                    u[1] * v[2] - u[2] * v[1],
                    u[2] * v[0] - u[0] * v[2],
                    u[0] * v[1] - u[1] * v[0],
                ];
                for &idx in &[i0, i1, i2] {
                    norm_acc[idx][0] += n[0];
                    norm_acc[idx][1] += n[1];
                    norm_acc[idx][2] += n[2];
                }
            }
            let roof_base = self.positions.len() as u32;
            for i in 0..vn {
                let (lon, lat, _zb, _zt) = ds.vertices[i];
                let mut n = norm_acc[i];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len > 1e-12 {
                    n[0] /= len;
                    n[1] /= len;
                    n[2] /= len;
                } else {
                    n = geodetic_up(lon, lat);
                }
                self.positions.push(self.ecef_to_gltf_pos(ecef_top[i]));
                self.normals.push(Self::ecef_to_gltf_norm(n));
                self.colors.push(b.roof_rgba);
                self.feature_ids.push(fid);
                if self.track_uvs {
                    self.lonlats.push([lon, lat]);
                }
            }
            let dst = if self.track_uvs {
                &mut self.roof_indices
            } else {
                &mut self.indices
            };
            for &[i0, i1, i2] in &ds.triangles {
                dst.push(roof_base + i0 as u32);
                dst.push(roof_base + i1 as u32);
                dst.push(roof_base + i2 as u32);
            }
            // 2. Trapezoidal side walls following local terrain along exterior + hole rings
            for (ri, raw_indices) in ds.contour_rings.iter().enumerate() {
                if raw_indices.len() < 3 {
                    continue;
                }
                let mut ring_idx = raw_indices.clone();
                let ring_pts: Vec<(f64, f64)> = ring_idx
                    .iter()
                    .map(|&idx| (ds.vertices[idx].0, ds.vertices[idx].1))
                    .collect();
                let area = ring_signed_area(&ring_pts);
                if (ri == 0 && area < 0.0) || (ri > 0 && area > 0.0) {
                    ring_idx.reverse();
                }
                let rn = ring_idx.len();
                for i in 0..rn {
                    let v0 = ds.vertices[ring_idx[i]];
                    let v1 = ds.vertices[ring_idx[(i + 1) % rn]];
                    let p0b = geodetic_to_ecef(v0.0, v0.1, v0.2);
                    let p1b = geodetic_to_ecef(v1.0, v1.1, v1.2);
                    let p1t = geodetic_to_ecef(v1.0, v1.1, v1.3);
                    let p0t = geodetic_to_ecef(v0.0, v0.1, v0.3);
                    self.push_quad_flat(p0b, p1b, p1t, p0t, b.wall_rgba, fid);
                }
            }
        } else {
            let pitched = self.try_add_hipped_roof(b, fid);
            let wall_top_z = if pitched { b.z_eaves } else { b.z_top };

            if !pitched {
                // 1. Flat roof (triangulated polygon with holes)
                let (roof_pts, roof_tris) = triangulate_polygon_with_holes(&b.rings);
                if roof_tris.is_empty() {
                    return;
                }
                let up_ecef = geodetic_up(b.lon_c, b.lat_c);
                let up_gltf = Self::ecef_to_gltf_norm(up_ecef);

                let roof_base = self.positions.len() as u32;
                for &(lon, lat) in &roof_pts {
                    let ecef = geodetic_to_ecef(lon, lat, b.z_top);
                    self.positions.push(self.ecef_to_gltf_pos(ecef));
                    self.normals.push(up_gltf);
                    self.colors.push(b.roof_rgba);
                    self.feature_ids.push(fid);
                    if self.track_uvs {
                        self.lonlats.push([lon, lat]);
                    }
                }
                let dst = if self.track_uvs {
                    &mut self.roof_indices
                } else {
                    &mut self.indices
                };
                for [i0, i1, i2] in roof_tris {
                    dst.push(roof_base + i0 as u32);
                    dst.push(roof_base + i1 as u32);
                    dst.push(roof_base + i2 as u32);
                }
            }

            // 2. Walls (all rings: exterior CCW -> outward normals, interior holes CW -> inward courtyard normals)
            for (ri, raw_ring) in b.rings.iter().enumerate() {
                if raw_ring.len() < 3 {
                    continue;
                }
                let mut ring = raw_ring.clone();
                let area = ring_signed_area(&ring);
                if ri == 0 && area < 0.0 {
                    ring.reverse(); // exterior CCW
                } else if ri > 0 && area > 0.0 {
                    ring.reverse(); // hole CW
                }
                let rn = ring.len();
                for i in 0..rn {
                    let (lon0, lat0) = ring[i];
                    let (lon1, lat1) = ring[(i + 1) % rn];

                    let p0b = geodetic_to_ecef(lon0, lat0, b.z_bot);
                    let p1b = geodetic_to_ecef(lon1, lat1, b.z_bot);
                    let p1t = geodetic_to_ecef(lon1, lat1, wall_top_z);
                    let p0t = geodetic_to_ecef(lon0, lat0, wall_top_z);
                    self.push_quad_flat(p0b, p1b, p1t, p0t, b.wall_rgba, fid);
                }
            }
        }

        if self.indices.len() + self.roof_indices.len() > start_tris {
            self.features.push(FeatureMeta {
                kind: b.layer_kind.label(),
                usage: b.usage.clone(),
                nature: b.nature.clone(),
                height_m: b.height_m,
                floors: b.floors,
                wall_mat: b.wall_mat.clone(),
                roof_mat: b.roof_mat.clone(),
                year: b.year.clone(),
            });
        }
    }

    #[allow(dead_code)]
    pub(super) fn encode_glb(&self) -> Result<Vec<u8>> {
        self.encode_glb_with_drape(None, MeshCompression::None)
    }

    pub(super) fn encode_glb_with_drape(
        &self,
        drape: Option<&DrapeTexture>,
        compression: MeshCompression,
    ) -> Result<Vec<u8>> {
        let total_idx_len = self.indices.len() + self.roof_indices.len();
        if self.positions.is_empty() || total_idx_len == 0 || self.features.is_empty() {
            return Err(anyhow!("Cannot encode empty GLB mesh"));
        }
        let quantize = compression != MeshCompression::None;
        let use_meshopt = compression == MeshCompression::Meshopt;
        let mut pmin = [f32::INFINITY; 3];
        let mut pmax = [f32::NEG_INFINITY; 3];
        for p in &self.positions {
            for k in 0..3 {
                if p[k] < pmin[k] {
                    pmin[k] = p[k];
                }
                if p[k] > pmax[k] {
                    pmax[k] = p[k];
                }
            }
        }

        let has_drape = drape.is_some()
            && !self.roof_indices.is_empty()
            && self.lonlats.len() == self.positions.len();

        let cap = self.positions.len() * (if quantize { 16 } else { 32 })
            + total_idx_len * (if self.positions.len() <= 65_534 { 2 } else { 4 })
            + self.features.len() * 48
            + drape.map_or(0, |d| d.image_bytes.len());
        let mut builder = MeshBinBuilder::new(cap, use_meshopt);
        let pos_len = self.positions.len();

        let (pos_accessor, nrm_accessor, node_val) = if quantize {
            let max_span = (pmax[0] - pmin[0])
                .max(pmax[1] - pmin[1])
                .max(pmax[2] - pmin[2])
                .max(1e-6);
            let inv_span = 1.0 / max_span;
            let mut qpos: Vec<[u16; 4]> = Vec::with_capacity(self.positions.len());
            let mut qmin = [u16::MAX; 3];
            let mut qmax = [0u16; 3];
            for p in &self.positions {
                let qx = (((p[0] - pmin[0]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                let qy = (((p[1] - pmin[1]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                let qz = (((p[2] - pmin[2]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
                qmin[0] = qmin[0].min(qx);
                qmin[1] = qmin[1].min(qy);
                qmin[2] = qmin[2].min(qz);
                qmax[0] = qmax[0].max(qx);
                qmax[1] = qmax[1].max(qy);
                qmax[2] = qmax[2].max(qz);
                qpos.push([qx, qy, qz, 0]);
            }
            let bv_pos = builder.push_attr(
                bytemuck::cast_slice(&qpos),
                self.positions.len(),
                8,
                Some(8),
            )?;

            let qnrm: Vec<[i8; 4]> = self
                .normals
                .iter()
                .map(|n| {
                    [
                        (n[0].clamp(-1.0, 1.0) * 127.0).round() as i8,
                        (n[1].clamp(-1.0, 1.0) * 127.0).round() as i8,
                        (n[2].clamp(-1.0, 1.0) * 127.0).round() as i8,
                        0,
                    ]
                })
                .collect();
            let bv_nrm =
                builder.push_attr(bytemuck::cast_slice(&qnrm), self.normals.len(), 4, Some(4))?;

            (
                serde_json::json!({
                    "bufferView": bv_pos, "componentType": 5123, "normalized": true,
                    "count": self.positions.len(), "type": "VEC3",
                    "min": [qmin[0], qmin[1], qmin[2]], "max": [qmax[0], qmax[1], qmax[2]]
                }),
                serde_json::json!({
                    "bufferView": bv_nrm, "componentType": 5120, "normalized": true,
                    "count": self.normals.len(), "type": "VEC3"
                }),
                serde_json::json!({
                    "mesh": 0,
                    "translation": [pmin[0], pmin[1], pmin[2]],
                    "scale": [max_span, max_span, max_span]
                }),
            )
        } else {
            let bv_pos = builder.push_raw(bytemuck::cast_slice(&self.positions), Some(34962), None);
            let bv_nrm = builder.push_raw(bytemuck::cast_slice(&self.normals), Some(34962), None);
            (
                serde_json::json!({
                    "bufferView": bv_pos, "componentType": 5126, "count": self.positions.len(), "type": "VEC3",
                    "min": [pmin[0], pmin[1], pmin[2]], "max": [pmax[0], pmax[1], pmax[2]]
                }),
                serde_json::json!({ "bufferView": bv_nrm, "componentType": 5126, "count": self.normals.len(), "type": "VEC3" }),
                serde_json::json!({ "mesh": 0 }),
            )
        };

        let bv_col = builder.push_attr(
            bytemuck::cast_slice(&self.colors),
            self.colors.len(),
            4,
            None,
        )?;

        // _FEATURE_ID_0 vertex attribute (UNSIGNED_SHORT when <= 65535 features, else FLOAT)
        // Kept uncompressed in buffers[0] because u16 stride=2 is invalid for meshopt ATTRIBUTES.
        let use_u16_fid = self.features.len() <= u16::MAX as usize;
        let (bv_fid, fid_comp_type) = if use_u16_fid {
            let fids_u16: Vec<u16> = self.feature_ids.iter().map(|&id| id as u16).collect();
            (
                builder.push_raw(bytemuck::cast_slice(&fids_u16), Some(34962), None),
                5123u32,
            )
        } else {
            let fids_f32: Vec<f32> = self.feature_ids.iter().map(|&id| id as f32).collect();
            (
                builder.push_raw(bytemuck::cast_slice(&fids_f32), Some(34962), None),
                5126u32,
            )
        };

        let mut accessors = vec![
            pos_accessor,
            nrm_accessor,
            serde_json::json!({ "bufferView": bv_col, "componentType": 5121, "normalized": true, "count": self.colors.len(), "type": "VEC4" }),
            serde_json::json!({ "bufferView": bv_fid, "componentType": fid_comp_type, "count": self.feature_ids.len(), "type": "SCALAR" }),
        ];
        let acc_pos = 0usize;
        let acc_nrm = 1usize;
        let acc_col = 2usize;
        let acc_fid = 3usize;

        let mut materials = vec![serde_json::json!({
            "pbrMetallicRoughness": {
                "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
                "metallicFactor": 0.05,
                "roughnessFactor": 0.85
            },
            "doubleSided": false
        })];

        let mesh_ext = serde_json::json!({
            "EXT_mesh_features": {
                "featureIds": [{
                    "featureCount": self.features.len(),
                    "attribute": 0,
                    "propertyTable": 0
                }]
            }
        });

        let mut primitives = Vec::with_capacity(2);
        let mut bv_img_opt: Option<usize> = None;

        if has_drape {
            let tex = drape.unwrap();
            let inv_w = 1.0 / (tex.east - tex.west).max(1e-12);
            let inv_h = 1.0 / (tex.north - tex.south).max(1e-12);
            let acc_uv = accessors.len();
            if quantize {
                let quvs: Vec<[u16; 2]> = self
                    .lonlats
                    .iter()
                    .map(|&[lon, lat]| {
                        let u = ((lon - tex.west) * inv_w).clamp(0.0, 1.0);
                        let v = ((tex.north - lat) * inv_h).clamp(0.0, 1.0);
                        [(u * 65535.0).round() as u16, (v * 65535.0).round() as u16]
                    })
                    .collect();
                let bv_uv = builder.push_attr(bytemuck::cast_slice(&quvs), quvs.len(), 4, None)?;
                accessors.push(serde_json::json!({
                    "bufferView": bv_uv, "componentType": 5123, "normalized": true, "count": quvs.len(), "type": "VEC2"
                }));
            } else {
                let uvs: Vec<[f32; 2]> = self
                    .lonlats
                    .iter()
                    .map(|&[lon, lat]| {
                        let u = ((lon - tex.west) * inv_w).clamp(0.0, 1.0) as f32;
                        let v = ((tex.north - lat) * inv_h).clamp(0.0, 1.0) as f32;
                        [u, v]
                    })
                    .collect();
                let bv_uv = builder.push_raw(bytemuck::cast_slice(&uvs), Some(34962), None);
                accessors.push(serde_json::json!({
                    "bufferView": bv_uv, "componentType": 5126, "count": uvs.len(), "type": "VEC2"
                }));
            }

            if !self.indices.is_empty() {
                let (bv_wall_idx, wall_idx_comp) = builder.push_indices(&self.indices, pos_len)?;
                let acc_wall_idx = accessors.len();
                accessors.push(serde_json::json!({
                    "bufferView": bv_wall_idx, "componentType": wall_idx_comp, "count": self.indices.len(), "type": "SCALAR"
                }));
                primitives.push(serde_json::json!({
                    "attributes": {
                        "POSITION": acc_pos,
                        "NORMAL": acc_nrm,
                        "COLOR_0": acc_col,
                        "_FEATURE_ID_0": acc_fid
                    },
                    "indices": acc_wall_idx,
                    "material": 0,
                    "extensions": mesh_ext
                }));
            }

            let (bv_roof_idx, roof_idx_comp) = builder.push_indices(&self.roof_indices, pos_len)?;
            let acc_roof_idx = accessors.len();
            accessors.push(serde_json::json!({
                "bufferView": bv_roof_idx, "componentType": roof_idx_comp, "count": self.roof_indices.len(), "type": "SCALAR"
            }));
            bv_img_opt = Some(builder.push_raw(&tex.image_bytes, None, None));
            materials.push(serde_json::json!({
                "pbrMetallicRoughness": {
                    "baseColorTexture": { "index": 0 },
                    "metallicFactor": 0.0,
                    "roughnessFactor": 0.9
                },
                "doubleSided": false
            }));
            primitives.push(serde_json::json!({
                "attributes": {
                    "POSITION": acc_pos,
                    "NORMAL": acc_nrm,
                    "TEXCOORD_0": acc_uv,
                    "_FEATURE_ID_0": acc_fid
                },
                "indices": acc_roof_idx,
                "material": 1,
                "extensions": mesh_ext
            }));
        } else {
            let combined: Vec<u32>;
            let idx_slice: &[u32] = if self.roof_indices.is_empty() {
                &self.indices
            } else if self.indices.is_empty() {
                &self.roof_indices
            } else {
                combined = [self.indices.as_slice(), self.roof_indices.as_slice()].concat();
                &combined
            };
            let (bv_idx, idx_comp) = builder.push_indices(idx_slice, pos_len)?;
            let acc_idx = accessors.len();
            accessors.push(serde_json::json!({
                "bufferView": bv_idx, "componentType": idx_comp, "count": idx_slice.len(), "type": "SCALAR"
            }));
            primitives.push(serde_json::json!({
                "attributes": {
                    "POSITION": acc_pos,
                    "NORMAL": acc_nrm,
                    "COLOR_0": acc_col,
                    "_FEATURE_ID_0": acc_fid
                },
                "indices": acc_idx,
                "material": 0,
                "extensions": mesh_ext
            }));
        }

        // Helper to pack a STRING column for EXT_structural_metadata
        let mut pack_str_col = |vals: Vec<&str>| -> (usize, usize) {
            let mut raw = Vec::new();
            let mut offs: Vec<u32> = Vec::with_capacity(vals.len() + 1);
            offs.push(0);
            for s in vals {
                raw.extend_from_slice(s.as_bytes());
                offs.push(raw.len() as u32);
            }
            if raw.is_empty() {
                raw.push(0);
            }
            let bv_vals = builder.push_raw(&raw, None, None);
            let bv_offs = builder.push_raw(bytemuck::cast_slice(&offs), None, None);
            (bv_vals, bv_offs)
        };

        let (bv_type_v, bv_type_o) = pack_str_col(self.features.iter().map(|f| f.kind).collect());
        let (bv_usage_v, bv_usage_o) =
            pack_str_col(self.features.iter().map(|f| f.usage.as_str()).collect());
        let (bv_nature_v, bv_nature_o) =
            pack_str_col(self.features.iter().map(|f| f.nature.as_str()).collect());
        let (bv_murs_v, bv_murs_o) =
            pack_str_col(self.features.iter().map(|f| f.wall_mat.as_str()).collect());
        let (bv_toit_v, bv_toit_o) =
            pack_str_col(self.features.iter().map(|f| f.roof_mat.as_str()).collect());
        let (bv_annee_v, bv_annee_o) =
            pack_str_col(self.features.iter().map(|f| f.year.as_str()).collect());

        let hauteurs: Vec<f32> = self.features.iter().map(|f| f.height_m).collect();
        let bv_hauteur = builder.push_raw(bytemuck::cast_slice(&hauteurs), None, None);
        let etages: Vec<u16> = self.features.iter().map(|f| f.floors).collect();
        let bv_etages = builder.push_raw(bytemuck::cast_slice(&etages), None, None);

        while !builder.bin.len().is_multiple_of(4) {
            builder.bin.push(0);
        }
        let bin_len = builder.bin.len();
        let buffers = if use_meshopt {
            serde_json::json!([
                { "byteLength": bin_len },
                {
                    "byteLength": builder.fallback_bytes.max(4),
                    "extensions": {
                        "EXT_meshopt_compression": {
                            "fallback": true
                        }
                    }
                }
            ])
        } else {
            serde_json::json!([{ "byteLength": bin_len }])
        };

        let mut extensions_used: Vec<&'static str> = Vec::with_capacity(5);
        let mut extensions_required: Vec<&'static str> = Vec::with_capacity(3);
        if quantize {
            extensions_used.push("KHR_mesh_quantization");
            extensions_required.push("KHR_mesh_quantization");
        }
        if use_meshopt {
            extensions_used.push("EXT_meshopt_compression");
            extensions_required.push("EXT_meshopt_compression");
        }
        if let Some(ext) = drape
            .filter(|_| has_drape)
            .and_then(|d| d.format.extension_name())
        {
            extensions_used.push(ext);
            extensions_required.push(ext);
        }
        extensions_used.push("EXT_mesh_features");
        extensions_used.push("EXT_structural_metadata");

        let mut json_val = serde_json::json!({
            "asset": { "version": "2.0", "generator": "cesium-tiler 3D Tiles 1.1" },
            "extensionsUsed": extensions_used,
            "extensions": {
                "EXT_structural_metadata": {
                    "schema": {
                        "id": "features_schema",
                        "classes": {
                            "feature": {
                                "properties": {
                                    "category": { "type": "STRING" },
                                    "usage": { "type": "STRING" },
                                    "nature": { "type": "STRING" },
                                    "height": { "type": "SCALAR", "componentType": "FLOAT32" },
                                    "levels": { "type": "SCALAR", "componentType": "UINT16" },
                                    "wall_material": { "type": "STRING" },
                                    "roof_material": { "type": "STRING" },
                                    "year": { "type": "STRING" }
                                }
                            }
                        }
                    },
                    "propertyTables": [{
                        "name": "Features",
                        "class": "feature",
                        "count": self.features.len(),
                        "properties": {
                            "category": { "values": bv_type_v, "stringOffsets": bv_type_o },
                            "usage": { "values": bv_usage_v, "stringOffsets": bv_usage_o },
                            "nature": { "values": bv_nature_v, "stringOffsets": bv_nature_o },
                            "height": { "values": bv_hauteur },
                            "levels": { "values": bv_etages },
                            "wall_material": { "values": bv_murs_v, "stringOffsets": bv_murs_o },
                            "roof_material": { "values": bv_toit_v, "stringOffsets": bv_toit_o },
                            "year": { "values": bv_annee_v, "stringOffsets": bv_annee_o }
                        }
                    }]
                }
            },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [node_val],
            "materials": materials,
            "meshes": [{ "primitives": primitives }],
            "buffers": buffers,
            "bufferViews": builder.buffer_views,
            "accessors": accessors
        });

        if !extensions_required.is_empty() {
            json_val.as_object_mut().unwrap().insert(
                "extensionsRequired".to_string(),
                serde_json::json!(extensions_required),
            );
        }

        if let (Some(bv_img), Some(tex)) = (bv_img_opt, drape) {
            let obj = json_val.as_object_mut().unwrap();
            obj.insert(
                "samplers".to_string(),
                serde_json::json!([{
                    "magFilter": 9729,
                    "minFilter": 9987,
                    "wrapS": 33071,
                    "wrapT": 33071
                }]),
            );
            obj.insert(
                "images".to_string(),
                serde_json::json!([{
                    "bufferView": bv_img,
                    "mimeType": tex.format.mime_type()
                }]),
            );
            let tex_obj = match tex.format {
                DrapeTextureFormat::Jpeg => serde_json::json!({
                    "sampler": 0,
                    "source": 0
                }),
                DrapeTextureFormat::Webp => serde_json::json!({
                    "sampler": 0,
                    "extensions": {
                        "EXT_texture_webp": { "source": 0 }
                    }
                }),
                DrapeTextureFormat::Ktx2 => serde_json::json!({
                    "sampler": 0,
                    "extensions": {
                        "KHR_texture_basisu": { "source": 0 }
                    }
                }),
            };
            obj.insert("textures".to_string(), serde_json::json!([tex_obj]));
        }

        let mut json_bytes = serde_json::to_vec(&json_val)?;
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }

        let total_len = 12 + 8 + json_bytes.len() + 8 + bin_len;
        let mut glb = Vec::with_capacity(total_len);

        // GLB Header (12 bytes)
        glb.extend_from_slice(&0x46546C67u32.to_le_bytes()); // "glTF"
        glb.extend_from_slice(&2u32.to_le_bytes()); // version 2
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());

        // Chunk 0: JSON
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // "JSON"
        glb.extend_from_slice(&json_bytes);

        // Chunk 1: BIN
        glb.extend_from_slice(&(bin_len as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // "BIN\0"
        glb.extend_from_slice(&builder.bin);

        debug_assert_eq!(glb.len(), total_len);
        Ok(glb)
    }
}
