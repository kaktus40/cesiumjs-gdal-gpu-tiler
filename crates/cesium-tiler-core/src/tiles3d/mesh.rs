//! Pure-Rust ear-clipping polygon triangulation with courtyard holes, procedural roof/tower
//! geometry generation, and binary glTF 2.0 (`.glb`) + `EXT_mesh_features` /
//! `EXT_structural_metadata` serialization.

use super::{geodetic_up, BuildingFeature, LayerKind};
use crate::ellipsoid::geodetic_to_ecef;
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

pub(super) struct TileMeshBuilder {
    center_ecef: [f64; 3],
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    colors: Vec<[u8; 4]>,
    feature_ids: Vec<u32>,
    pub(super) indices: Vec<u32>,
    features: Vec<FeatureMeta>,
}

impl TileMeshBuilder {
    pub(super) fn new(center_ecef: [f64; 3]) -> Self {
        Self {
            center_ecef,
            positions: Vec::new(),
            normals: Vec::new(),
            colors: Vec::new(),
            feature_ids: Vec::new(),
            indices: Vec::new(),
            features: Vec::new(),
        }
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
    fn push_tri_flat(&mut self, a: [f64; 3], b: [f64; 3], c: [f64; 3], rgba: [u8; 4], fid: u32) {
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
        for p in [a, b, c] {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
        }
        self.indices.extend_from_slice(&[base, base + 1, base + 2]);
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
        for p in [p0, p1, p2, p3] {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
        }
        self.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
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

        let p0 = geodetic_to_ecef(q[0].0, q[0].1, b.z_eaves);
        let p1 = geodetic_to_ecef(q[1].0, q[1].1, b.z_eaves);
        let p2 = geodetic_to_ecef(q[2].0, q[2].1, b.z_eaves);
        let p3 = geodetic_to_ecef(q[3].0, q[3].1, b.z_eaves);
        let r0 = geodetic_to_ecef(r0_ll.0, r0_ll.1, b.z_top);
        let r1 = geodetic_to_ecef(r1_ll.0, r1_ll.1, b.z_top);

        // 2 main sloped faces + 2 hipped end triangles
        self.push_quad_flat(p0, p1, r1, r0, b.roof_rgba, fid);
        self.push_tri_flat(p1, p2, r1, b.roof_rgba, fid);
        self.push_quad_flat(p2, p3, r0, r1, b.roof_rgba, fid);
        self.push_tri_flat(p3, p0, r0, b.roof_rgba, fid);
        true
    }

    pub(super) fn add_building(&mut self, b: &BuildingFeature) {
        let start_tris = self.indices.len();
        let fid = self.features.len() as u32;

        if b.layer_kind == LayerKind::Tower {
            self.add_pylon(b, fid);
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
                }
                for [i0, i1, i2] in roof_tris {
                    self.indices.push(roof_base + i0 as u32);
                    self.indices.push(roof_base + i1 as u32);
                    self.indices.push(roof_base + i2 as u32);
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

        if self.indices.len() > start_tris {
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

    pub(super) fn encode_glb(&self) -> Result<Vec<u8>> {
        if self.positions.is_empty() || self.indices.is_empty() || self.features.is_empty() {
            return Err(anyhow!("Cannot encode empty GLB mesh"));
        }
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

        let mut bin = Vec::with_capacity(
            self.positions.len() * 32 + self.indices.len() * 4 + self.features.len() * 48,
        );
        let mut buffer_views: Vec<serde_json::Value> = Vec::with_capacity(24);
        let mut push_bv = |bytes: &[u8], target: Option<u32>| -> usize {
            while bin.len() % 4 != 0 {
                bin.push(0);
            }
            let off = bin.len();
            bin.extend_from_slice(bytes);
            let idx = buffer_views.len();
            let mut bv = serde_json::json!({
                "buffer": 0,
                "byteOffset": off,
                "byteLength": bytes.len()
            });
            if let Some(t) = target {
                bv["target"] = serde_json::json!(t);
            }
            buffer_views.push(bv);
            idx
        };

        let bv_pos = push_bv(bytemuck::cast_slice(&self.positions), Some(34962));
        let bv_nrm = push_bv(bytemuck::cast_slice(&self.normals), Some(34962));
        let bv_col = push_bv(bytemuck::cast_slice(&self.colors), Some(34962));
        let bv_idx = push_bv(bytemuck::cast_slice(&self.indices), Some(34963));

        // _FEATURE_ID_0 vertex attribute (UNSIGNED_SHORT when <= 65535 features, else FLOAT)
        let use_u16_fid = self.features.len() <= u16::MAX as usize;
        let (bv_fid, fid_comp_type) = if use_u16_fid {
            let fids_u16: Vec<u16> = self.feature_ids.iter().map(|&id| id as u16).collect();
            (
                push_bv(bytemuck::cast_slice(&fids_u16), Some(34962)),
                5123u32,
            )
        } else {
            let fids_f32: Vec<f32> = self.feature_ids.iter().map(|&id| id as f32).collect();
            (
                push_bv(bytemuck::cast_slice(&fids_f32), Some(34962)),
                5126u32,
            )
        };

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
            let bv_vals = push_bv(&raw, None);
            let bv_offs = push_bv(bytemuck::cast_slice(&offs), None);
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
        let bv_hauteur = push_bv(bytemuck::cast_slice(&hauteurs), None);
        let etages: Vec<u16> = self.features.iter().map(|f| f.floors).collect();
        let bv_etages = push_bv(bytemuck::cast_slice(&etages), None);

        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let bin_len = bin.len();

        let json_val = serde_json::json!({
            "asset": { "version": "2.0", "generator": "cesium-tiler 3D Tiles 1.1" },
            "extensionsUsed": ["EXT_mesh_features", "EXT_structural_metadata"],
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
            "nodes": [{ "mesh": 0 }],
            "materials": [{
                "pbrMetallicRoughness": {
                    "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
                    "metallicFactor": 0.05,
                    "roughnessFactor": 0.85
                },
                "doubleSided": false
            }],
            "meshes": [{
                "primitives": [{
                    "attributes": {
                        "POSITION": 0,
                        "NORMAL": 1,
                        "COLOR_0": 2,
                        "_FEATURE_ID_0": 4
                    },
                    "indices": 3,
                    "material": 0,
                    "extensions": {
                        "EXT_mesh_features": {
                            "featureIds": [{
                                "featureCount": self.features.len(),
                                "attribute": 0,
                                "propertyTable": 0
                            }]
                        }
                    }
                }]
            }],
            "buffers": [{ "byteLength": bin_len }],
            "bufferViews": buffer_views,
            "accessors": [
                {
                    "bufferView": bv_pos, "componentType": 5126, "count": self.positions.len(), "type": "VEC3",
                    "min": [pmin[0], pmin[1], pmin[2]], "max": [pmax[0], pmax[1], pmax[2]]
                },
                { "bufferView": bv_nrm, "componentType": 5126, "count": self.normals.len(), "type": "VEC3" },
                { "bufferView": bv_col, "componentType": 5121, "normalized": true, "count": self.colors.len(), "type": "VEC4" },
                { "bufferView": bv_idx, "componentType": 5125, "count": self.indices.len(), "type": "SCALAR" },
                { "bufferView": bv_fid, "componentType": fid_comp_type, "count": self.feature_ids.len(), "type": "SCALAR" }
            ]
        });

        let mut json_bytes = serde_json::to_vec(&json_val)?;
        while json_bytes.len() % 4 != 0 {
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
        glb.extend_from_slice(&bin);

        debug_assert_eq!(glb.len(), total_len);
        Ok(glb)
    }
}
