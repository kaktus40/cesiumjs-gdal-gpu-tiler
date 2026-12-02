//! CPU reference implementation of 2nd-order 8-direction feature filtering,
//! RTIN/LEB bottom-up error propagation, extraction, and 2×2 pyramid reduction.
//!
//! Serves both as a `--cpu-only` fallback and as a bit-exact oracle to validate
//! the WGSL compute shaders.

use crate::ellipsoid::{enu_to_ecef_normal, oct_encode_normal};
use crate::tiling::{
    GeoBounds, HALO_GRID_SIZE, TILE_CELLS, TILE_GRID_SIZE, TILE_HALO, TILE_TRIANGLES_MAX,
    TILE_VERTICES_MAX,
};

/// Sentinel error value forcing a vertex to be preserved (border or strong feature).
/// Uses a large finite float instead of `+inf` for full WGSL portability across drivers.
pub const FORCED_ERROR: f32 = 1.0e30;

/// Error propagation rule in the RTIN hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorMode {
    /// Standard Martini rule: `err[m] = max(err[m], child_errs...)`.
    Max = 0,
    /// Strict additive bound (Evans et al.): `err[m] = e_loc + max(child_errs...)`.
    Strict = 1,
}

/// Configuration for RTIN + 2nd-order feature pre-filtering.
#[derive(Debug, Clone, Copy)]
pub struct RtinConfig {
    /// Maximum vertical error threshold in meters for this tile.
    pub max_error: f32,
    pub error_mode: ErrorMode,
    /// 2nd-order absolute vertical break threshold in meters (<= 0 disables).
    pub feature_d2_abs: f32,
    /// 2nd-order slope break threshold in m/m (<= 0 disables).
    pub feature_d2_slope: f32,
    /// Force all 256 perimeter points of the 65×65 grid to exist as vertices.
    pub force_borders: bool,
}

impl Default for RtinConfig {
    fn default() -> Self {
        Self {
            max_error: 1.0,
            error_mode: ErrorMode::Max,
            feature_d2_abs: 0.0,
            feature_d2_slope: 0.0,
            force_borders: true,
        }
    }
}

/// Compact extracted TIN mesh for one 65×65 tile (ready for quantized-mesh encoding).
#[derive(Debug, Clone)]
pub struct ExtractedTileMesh {
    /// Quantized U coordinates (`0..=32767`).
    pub u: Vec<u16>,
    /// Quantized V coordinates (`0..=32767`).
    pub v: Vec<u16>,
    /// Quantized height coordinates (`0..=32767`).
    pub height_q: Vec<u16>,
    /// Original grid `(x, y)` in `0..=64` for each compact vertex.
    pub grid_xy: Vec<(u8, u8)>,
    /// Original elevation in meters for each compact vertex.
    pub height_m: Vec<f32>,
    /// Oct-encoded ECEF vertex normals `(oct_x, oct_y)` per vertex.
    pub oct_normals: Vec<[u8; 2]>,
    /// Triangle indices (CCW, length = `3 * triangle_count`).
    pub indices: Vec<u16>,
    pub min_height: f32,
    pub max_height: f32,
}

/// Pack an RTIN triangle `(a, b)` into a single `u32` (28 bits).
/// Apex `c` is uniquely determined by CCW right-angle geometry.
#[inline]
pub fn pack_tri(ax: u32, ay: u32, bx: u32, by: u32) -> u32 {
    ax | (ay << 7) | (bx << 14) | (by << 21)
}

#[inline]
pub fn unpack_tri(packed: u32) -> (u32, u32, u32, u32) {
    (
        packed & 0x7f,
        (packed >> 7) & 0x7f,
        (packed >> 14) & 0x7f,
        (packed >> 21) & 0x7f,
    )
}

#[inline]
pub fn right_angle_apex(ax: u32, ay: u32, bx: u32, by: u32) -> (u32, u32) {
    let cx = ((ax as i32 + bx as i32 + ay as i32 - by as i32) / 2) as u32;
    let cy = ((ay as i32 + by as i32 - ax as i32 + bx as i32) / 2) as u32;
    (cx, cy)
}

#[inline]
pub fn grid_idx(x: usize, y: usize) -> usize {
    y * TILE_GRID_SIZE + x
}

#[inline]
pub fn halo_idx(x: isize, y: isize) -> usize {
    let hx = (x + TILE_HALO as isize) as usize;
    let hy = (y + TILE_HALO as isize) as usize;
    hy * HALO_GRID_SIZE + hx
}

/// Trailing zeros of `v` clamped to 6 (with `0 -> 6`).
#[inline]
pub fn tz6(v: u32) -> u32 {
    if v == 0 {
        6
    } else {
        v.trailing_zeros().min(6)
    }
}

/// Return RTIN level `0..=11` and hypotenuse endpoints `(ax, ay, bx, by)` for any non-corner `(x, y)`.
/// Returns `None` for the 4 corners `(0,0), (64,0), (0,64), (64,64)`.
pub fn point_rtin_info(x: u32, y: u32) -> Option<(u32, u32, u32, u32, u32)> {
    let tx = tz6(x);
    let ty = tz6(y);
    if tx == 6 && ty == 6 {
        return None;
    }
    if tx == ty {
        // Even level: d = 10 - 2*tx, step s = 1 << tx
        let s = 1u32 << tx;
        let d = 10 - 2 * tx;
        let qx = (x - s) / (2 * s);
        let qy = (y - s) / (2 * s);
        if (qx + qy).is_multiple_of(2) {
            // SW - NE diagonal
            Some((d, x - s, y - s, x + s, y + s))
        } else {
            // NW - SE diagonal
            Some((d, x - s, y + s, x + s, y - s))
        }
    } else if tx < ty {
        // Odd level, horizontal hypotenuse: d = 11 - 2*tx, step s = 1 << tx
        let s = 1u32 << tx;
        let d = 11 - 2 * tx;
        Some((d, x - s, y, x + s, y))
    } else {
        // Odd level, vertical hypotenuse: d = 11 - 2*ty, step s = 1 << ty
        let s = 1u32 << ty;
        let d = 11 - 2 * ty;
        Some((d, x, y - s, x, y + s))
    }
}

/// Compute 2nd-order directional feature mask (8 directions / 4 axes + 3×3 NMS + border lock).
pub fn compute_forced_mask_cpu(
    h_halo: &[f32],
    dx_m: f32,
    dy_m: f32,
    config: &RtinConfig,
) -> Vec<u32> {
    assert_eq!(h_halo.len(), HALO_GRID_SIZE * HALO_GRID_SIZE);
    let mut scores = vec![0.0_f32; TILE_VERTICES_MAX];
    let diag_l = (dx_m * dx_m + dy_m * dy_m).sqrt().max(1e-6);
    let dx_safe = dx_m.max(1e-6);
    let dy_safe = dy_m.max(1e-6);

    let use_abs = config.feature_d2_abs > 0.0 && config.feature_d2_abs.is_finite();
    let use_slope = config.feature_d2_slope > 0.0 && config.feature_d2_slope.is_finite();

    if use_abs || use_slope {
        for y in 0..TILE_GRID_SIZE {
            for x in 0..TILE_GRID_SIZE {
                let ix = x as isize;
                let iy = y as isize;
                let hc = h_halo[halo_idx(ix, iy)];

                // 4 axes = 8 directions
                let d0 = (hc - 0.5 * (h_halo[halo_idx(ix + 1, iy)] + h_halo[halo_idx(ix - 1, iy)]))
                    .abs();
                let d1 = (hc - 0.5 * (h_halo[halo_idx(ix, iy + 1)] + h_halo[halo_idx(ix, iy - 1)]))
                    .abs();
                let d2 = (hc
                    - 0.5 * (h_halo[halo_idx(ix + 1, iy + 1)] + h_halo[halo_idx(ix - 1, iy - 1)]))
                .abs();
                let d3 = (hc
                    - 0.5 * (h_halo[halo_idx(ix + 1, iy - 1)] + h_halo[halo_idx(ix - 1, iy + 1)]))
                .abs();

                let max_abs = d0.max(d1).max(d2).max(d3);
                let max_slope = (2.0 * d0 / dx_safe)
                    .max(2.0 * d1 / dy_safe)
                    .max(2.0 * d2 / diag_l)
                    .max(2.0 * d3 / diag_l);

                let mut score = 0.0_f32;
                if use_abs {
                    score = score.max(max_abs / config.feature_d2_abs);
                }
                // Guard slope breaks by half the vertical error tolerance so sub-tolerance
                // micro-noise at high zoom (e.g. 13 cm bumps at z=18) never bypasses max_error.
                if use_slope && max_abs >= 0.5 * config.max_error {
                    score = score.max(max_slope / config.feature_d2_slope);
                }
                scores[grid_idx(x, y)] = score;
            }
        }
    }

    let mut mask = vec![0u32; TILE_VERTICES_MAX];
    for y in 0..TILE_GRID_SIZE {
        for x in 0..TILE_GRID_SIZE {
            let is_border = x == 0 || x == TILE_CELLS || y == 0 || y == TILE_CELLS;
            if is_border && config.force_borders {
                mask[grid_idx(x, y)] = 1;
                continue;
            }
            let idx = grid_idx(x, y);
            let s = scores[idx];
            if s < 1.0 {
                continue;
            }
            // Deterministic 3×3 NMS
            let mut is_max = true;
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as isize + dx;
                    let ny = y as isize + dy;
                    if nx >= 0
                        && nx < TILE_GRID_SIZE as isize
                        && ny >= 0
                        && ny < TILE_GRID_SIZE as isize
                    {
                        let nidx = grid_idx(nx as usize, ny as usize);
                        let ns = scores[nidx];
                        if ns > s || (ns == s && nidx < idx) {
                            is_max = false;
                        }
                    }
                }
            }
            if is_max {
                mask[idx] = 1;
            }
        }
    }

    mask
}

/// Bottom-up RTIN error propagation (matches `rtin_propagate.wgsl` bit-for-bit).
pub fn rtin_propagate_cpu(
    h_halo: &[f32],
    e_res: &[f32],
    forced_mask: &[u32],
    error_mode: ErrorMode,
) -> Vec<f32> {
    assert_eq!(h_halo.len(), HALO_GRID_SIZE * HALO_GRID_SIZE);
    assert_eq!(e_res.len(), TILE_VERTICES_MAX);
    assert_eq!(forced_mask.len(), TILE_VERTICES_MAX);

    let mut errors = vec![0.0_f32; TILE_VERTICES_MAX];

    // Step 1: initialize local interpolation error + residual + forced mask
    for y in 0..TILE_GRID_SIZE {
        for x in 0..TILE_GRID_SIZE {
            let idx = grid_idx(x, y);
            let Some((_d, ax, ay, bx, by)) = point_rtin_info(x as u32, y as u32) else {
                errors[idx] = 0.0;
                continue;
            };
            if forced_mask[idx] != 0 {
                errors[idx] = FORCED_ERROR;
            } else {
                let hm = h_halo[halo_idx(x as isize, y as isize)];
                let ha = h_halo[halo_idx(ax as isize, ay as isize)];
                let hb = h_halo[halo_idx(bx as isize, by as isize)];
                let e_loc = (hm - 0.5 * (ha + hb)).abs();
                errors[idx] = e_loc.max(e_res[idx]);
            }
        }
    }

    // Step 2: propagate bottom-up from level 10 down to level 0
    for d in (0u32..=10).rev() {
        for y in 0..TILE_GRID_SIZE as u32 {
            for x in 0..TILE_GRID_SIZE as u32 {
                let tx = tz6(x);
                let ty = tz6(y);
                if tx == 6 && ty == 6 {
                    continue;
                }
                let pt_level = if tx == ty {
                    10 - 2 * tx
                } else {
                    11 - 2 * tx.min(ty)
                };
                if pt_level != d {
                    continue;
                }

                let mut max_child = 0.0_f32;
                if d % 2 == 0 {
                    // Even level: 4 cardinal neighbors at distance s
                    let s = 1u32 << ((10 - d) / 2);
                    max_child = max_child.max(errors[grid_idx((x - s) as usize, y as usize)]);
                    max_child = max_child.max(errors[grid_idx((x + s) as usize, y as usize)]);
                    max_child = max_child.max(errors[grid_idx(x as usize, (y - s) as usize)]);
                    max_child = max_child.max(errors[grid_idx(x as usize, (y + s) as usize)]);
                } else {
                    // Odd level: diagonal neighbors at distance h = s/2
                    let s = 1u32 << ((11 - d) / 2);
                    let h = s / 2;
                    if tx < ty {
                        // Horizontal hypotenuse
                        if y >= h {
                            max_child =
                                max_child.max(errors[grid_idx((x - h) as usize, (y - h) as usize)]);
                            max_child =
                                max_child.max(errors[grid_idx((x + h) as usize, (y - h) as usize)]);
                        }
                        if y + h <= TILE_CELLS as u32 {
                            max_child =
                                max_child.max(errors[grid_idx((x - h) as usize, (y + h) as usize)]);
                            max_child =
                                max_child.max(errors[grid_idx((x + h) as usize, (y + h) as usize)]);
                        }
                    } else {
                        // Vertical hypotenuse
                        if x >= h {
                            max_child =
                                max_child.max(errors[grid_idx((x - h) as usize, (y - h) as usize)]);
                            max_child =
                                max_child.max(errors[grid_idx((x - h) as usize, (y + h) as usize)]);
                        }
                        if x + h <= TILE_CELLS as u32 {
                            max_child =
                                max_child.max(errors[grid_idx((x + h) as usize, (y - h) as usize)]);
                            max_child =
                                max_child.max(errors[grid_idx((x + h) as usize, (y + h) as usize)]);
                        }
                    }
                }

                let idx = grid_idx(x as usize, y as usize);
                errors[idx] = match error_mode {
                    ErrorMode::Max => errors[idx].max(max_child),
                    ErrorMode::Strict => {
                        if errors[idx] >= FORCED_ERROR || max_child >= FORCED_ERROR {
                            FORCED_ERROR
                        } else {
                            errors[idx] + max_child
                        }
                    }
                };
            }
        }
    }

    errors
}

/// Extract compact TIN mesh (vertices, quantized coords, ECEF oct-normals, CCW triangles).
pub fn rtin_extract_cpu(
    h_halo: &[f32],
    errors: &[f32],
    bounds: &GeoBounds,
    max_error: f32,
) -> ExtractedTileMesh {
    let mut cur = Vec::with_capacity(TILE_TRIANGLES_MAX);
    let mut next = Vec::with_capacity(TILE_TRIANGLES_MAX);
    let mut leaf_tris = Vec::with_capacity(TILE_TRIANGLES_MAX);

    // 2 CCW root triangles (SW-NE diagonal)
    cur.push(pack_tri(64, 64, 0, 0));
    cur.push(pack_tri(0, 0, 64, 64));

    for _d in 0..12 {
        next.clear();
        for &tri in &cur {
            let (ax, ay, bx, by) = unpack_tri(tri);
            let mx = (ax + bx) / 2;
            let my = (ay + by) / 2;
            let (cx, cy) = right_angle_apex(ax, ay, bx, by);
            if errors[grid_idx(mx as usize, my as usize)] > max_error {
                next.push(pack_tri(cx, cy, ax, ay));
                next.push(pack_tri(bx, by, cx, cy));
            } else {
                leaf_tris.push((ax, ay, bx, by, cx, cy));
            }
        }
        std::mem::swap(&mut cur, &mut next);
        if cur.is_empty() {
            break;
        }
    }
    for &tri in &cur {
        let (ax, ay, bx, by) = unpack_tri(tri);
        let (cx, cy) = right_angle_apex(ax, ay, bx, by);
        leaf_tris.push((ax, ay, bx, by, cx, cy));
    }

    // Mark used vertices and build compact remap
    let mut used = vec![false; TILE_VERTICES_MAX];
    for &(ax, ay, bx, by, cx, cy) in &leaf_tris {
        used[grid_idx(ax as usize, ay as usize)] = true;
        used[grid_idx(bx as usize, by as usize)] = true;
        used[grid_idx(cx as usize, cy as usize)] = true;
    }

    let mut remap = vec![u16::MAX; TILE_VERTICES_MAX];
    let mut grid_xy = Vec::new();
    let mut height_m = Vec::new();
    let mut min_h = f32::INFINITY;
    let mut max_h = f32::NEG_INFINITY;

    for y in 0..TILE_GRID_SIZE {
        for x in 0..TILE_GRID_SIZE {
            let idx = grid_idx(x, y);
            if used[idx] {
                let vid = grid_xy.len() as u16;
                remap[idx] = vid;
                let h = h_halo[halo_idx(x as isize, y as isize)];
                if h < min_h {
                    min_h = h;
                }
                if h > max_h {
                    max_h = h;
                }
                grid_xy.push((x as u8, y as u8));
                height_m.push(h);
            }
        }
    }

    let v_count = grid_xy.len();
    let mut u = Vec::with_capacity(v_count);
    let mut v = Vec::with_capacity(v_count);
    let mut height_q = Vec::with_capacity(v_count);
    let mut oct_normals = Vec::with_capacity(v_count);

    let (dx_m, dy_m) = bounds.sample_spacing_meters();
    let dx2 = (2.0 * dx_m).max(1e-6) as f64;
    let dy2 = (2.0 * dy_m).max(1e-6) as f64;
    let h_span = max_h - min_h;

    for i in 0..v_count {
        let (gx, gy) = grid_xy[i];
        let uq = ((gx as u32 * 32767 + 32) / 64) as u16;
        let vq = ((gy as u32 * 32767 + 32) / 64) as u16;
        let hq = if h_span > 1e-6 {
            (((height_m[i] - min_h) / h_span).clamp(0.0, 1.0) * 32767.0).round_ties_even() as u16
        } else {
            0
        };
        u.push(uq);
        v.push(vq);
        height_q.push(hq);

        // Smooth normal from 69×69 halo in local ENU, rotated into WGS84 ECEF
        let ix = gx as isize;
        let iy = gy as isize;
        let dz_dx = (h_halo[halo_idx(ix + 1, iy)] - h_halo[halo_idx(ix - 1, iy)]) as f64 / dx2;
        let dz_dy = (h_halo[halo_idx(ix, iy + 1)] - h_halo[halo_idx(ix, iy - 1)]) as f64 / dy2;
        let lon = bounds.west + (gx as f64 / TILE_CELLS as f64) * bounds.width_deg();
        let lat = bounds.south + (gy as f64 / TILE_CELLS as f64) * bounds.height_deg();
        let ecef_n = enu_to_ecef_normal(lon, lat, [-dz_dx, -dz_dy, 1.0]);
        oct_normals.push(oct_encode_normal(ecef_n));
    }

    let mut indices = Vec::with_capacity(leaf_tris.len() * 3);
    for (ax, ay, bx, by, cx, cy) in leaf_tris {
        indices.push(remap[grid_idx(ax as usize, ay as usize)]);
        indices.push(remap[grid_idx(bx as usize, by as usize)]);
        indices.push(remap[grid_idx(cx as usize, cy as usize)]);
    }

    ExtractedTileMesh {
        u,
        v,
        height_q,
        grid_xy,
        height_m,
        oct_normals,
        indices,
        min_height: min_h,
        max_height: max_h,
    }
}

/// CPU reference of 2×2 child reduction -> parent `(h_halo_69x69, e_res_65x65)`.
/// Children order: `[SW(0,0), SE(1,0), NW(0,1), NE(1,1)]`.
pub fn pyramid_reduce_cpu(
    children_h: &[&[f32]; 4],
    children_e_res: &[&[f32]; 4],
) -> (Vec<f32>, Vec<f32>) {
    // Helper to sample the merged 129×129 grid with halo `mx, my ∈ [-2, 130]`.
    let sample_merged = |mx: isize, my: isize| -> f32 {
        let cx = mx.clamp(-2, 130);
        let cy = my.clamp(-2, 130);
        let qx = if cx >= 64 { 1 } else { 0 };
        let qy = if cy >= 64 { 1 } else { 0 };
        let lx = cx - qx * 64;
        let ly = cy - qy * 64;
        children_h[(qy * 2 + qx) as usize][halo_idx(lx, ly)]
    };

    let sample_child_eres = |mx: usize, my: usize| -> f32 {
        let qx = if mx >= 64 { 1 } else { 0 };
        let qy = if my >= 64 { 1 } else { 0 };
        let lx = mx - qx * 64;
        let ly = my - qy * 64;
        children_e_res[qy * 2 + qx][grid_idx(lx, ly)]
    };

    // 1. Exact even-index decimation for parent 69×69 halo grid
    let mut parent_h = vec![0.0_f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
    for py in -2isize..=66 {
        for px in -2isize..=66 {
            parent_h[halo_idx(px, py)] = sample_merged(px * 2, py * 2);
        }
    }

    // 2. Sub-grid residual error around each parent point (propagates child error + odd-sample error)
    let mut parent_e = vec![0.0_f32; TILE_VERTICES_MAX];
    for py in 0..TILE_GRID_SIZE {
        for px in 0..TILE_GRID_SIZE {
            let mx = px * 2;
            let my = py * 2;
            let mut max_err = sample_child_eres(mx, my);

            // Check odd neighbors within ±1 in merged 129×129 grid
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = mx as isize + dx;
                    let ny = my as isize + dy;
                    if (0..=128).contains(&nx) && (0..=128).contains(&ny) {
                        let c_err = sample_child_eres(nx as usize, ny as usize);
                        max_err = max_err.max(c_err);

                        // Vertical error of odd merged sample relative to parent bilinear interp
                        let h_actual = sample_merged(nx, ny);
                        let h_interp = if dx != 0 && dy == 0 {
                            let ox = (px as isize + dx).clamp(0, 64);
                            0.5 * (parent_h[halo_idx(px as isize, py as isize)]
                                + parent_h[halo_idx(ox, py as isize)])
                        } else if dx == 0 && dy != 0 {
                            let oy = (py as isize + dy).clamp(0, 64);
                            0.5 * (parent_h[halo_idx(px as isize, py as isize)]
                                + parent_h[halo_idx(px as isize, oy)])
                        } else {
                            let ox = (px as isize + dx).clamp(0, 64);
                            let oy = (py as isize + dy).clamp(0, 64);
                            0.25 * (parent_h[halo_idx(px as isize, py as isize)]
                                + parent_h[halo_idx(ox, py as isize)]
                                + parent_h[halo_idx(px as isize, oy)]
                                + parent_h[halo_idx(ox, oy)])
                        };
                        max_err = max_err.max((h_actual - h_interp).abs());
                    }
                }
            }
            parent_e[grid_idx(px, py)] = max_err;
        }
    }

    (parent_h, parent_e)
}

/// Evaluate the extracted TIN at every point of the 65×65 grid and return `max |H - H_TIN|`.
pub fn validate_mesh_max_error(h_halo: &[f32], mesh: &ExtractedTileMesh) -> f32 {
    let mut max_err = 0.0_f32;
    let mut covered = vec![false; TILE_VERTICES_MAX];

    for tri in mesh.indices.as_chunks::<3>().0 {
        let (ax, ay) = mesh.grid_xy[tri[0] as usize];
        let (bx, by) = mesh.grid_xy[tri[1] as usize];
        let (cx, cy) = mesh.grid_xy[tri[2] as usize];
        let za = mesh.height_m[tri[0] as usize];
        let zb = mesh.height_m[tri[1] as usize];
        let zc = mesh.height_m[tri[2] as usize];

        let min_x = ax.min(bx).min(cx) as i32;
        let max_x = ax.max(bx).max(cx) as i32;
        let min_y = ay.min(by).min(cy) as i32;
        let max_y = ay.max(by).max(cy) as i32;

        let denom = ((by as i32 - cy as i32) * (ax as i32 - cx as i32)
            + (cx as i32 - bx as i32) * (ay as i32 - cy as i32)) as f32;
        if denom.abs() < 1e-6 {
            continue;
        }

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let w0 = ((by as i32 - cy as i32) * (px - cx as i32)
                    + (cx as i32 - bx as i32) * (py - cy as i32)) as f32
                    / denom;
                let w1 = ((cy as i32 - ay as i32) * (px - cx as i32)
                    + (ax as i32 - cx as i32) * (py - cy as i32)) as f32
                    / denom;
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-5 && w1 >= -1e-5 && w2 >= -1e-5 {
                    let z_tin = w0 * za + w1 * zb + w2 * zc;
                    let z_ref = h_halo[halo_idx(px as isize, py as isize)];
                    let err = (z_ref - z_tin).abs();
                    if err > max_err {
                        max_err = err;
                    }
                    covered[grid_idx(px as usize, py as usize)] = true;
                }
            }
        }
    }

    assert!(
        covered.iter().all(|&c| c),
        "RTIN mesh did not cover all 65×65 grid points!"
    );
    max_err
}
