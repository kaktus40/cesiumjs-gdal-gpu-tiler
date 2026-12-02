// Pass 1: 2nd-order directional derivatives (8 directions / 4 axes) + 3x3 NMS + border lock.
// Dispatch: (batch_size, 1, 1), workgroup_size(64, 1, 1).

const GRID: u32 = 65u;
const CELLS: u32 = 64u;
const HALO: u32 = 2u;
const HALO_GRID: u32 = 69u;
const VERTICES_MAX: u32 = 4225u;
const HALO_STRIDE: u32 = 4761u;

struct TileParams {
    west_deg: f32,
    south_deg: f32,
    width_deg: f32,
    height_deg: f32,
    dx_m: f32,
    dy_m: f32,
    max_error: f32,
    feature_d2_abs: f32,
    feature_d2_slope: f32,
    error_mode: u32,
    force_borders: u32,
    _pad: u32,
};

@group(0) @binding(0) var<storage, read> h_halo_batch: array<f32>;
@group(0) @binding(1) var<storage, read> tile_params: array<TileParams>;
@group(0) @binding(2) var<storage, read_write> feature_scores: array<f32>;
@group(0) @binding(3) var<storage, read_write> forced_mask: array<u32>;

fn h_at(tile_base: u32, x: i32, y: i32) -> f32 {
    let hx = u32(x + i32(HALO));
    let hy = u32(y + i32(HALO));
    return h_halo_batch[tile_base + hy * HALO_GRID + hx];
}

@compute @workgroup_size(64, 1, 1)
fn main(
    @builtin(workgroup_id) wg_id: vec3<u32>,
    @builtin(local_invocation_id) local_id: vec3<u32>,
) {
    let b = wg_id.x;
    let lid = local_id.x;
    let params = tile_params[b];

    let h_base = b * HALO_STRIDE;
    let g_base = b * VERTICES_MAX;

    let dx_safe = max(params.dx_m, 1e-6);
    let dy_safe = max(params.dy_m, 1e-6);
    let diag_l = max(sqrt(dx_safe * dx_safe + dy_safe * dy_safe), 1e-6);
    let use_abs = params.feature_d2_abs > 0.0;
    let use_slope = params.feature_d2_slope > 0.0;

    // 1. Compute 2nd-order directional score for all 4225 points
    var idx = lid;
    while (idx < VERTICES_MAX) {
        let x = i32(idx % GRID);
        let y = i32(idx / GRID);
        var score: f32 = 0.0;

        if (use_abs || use_slope) {
            let hc = h_at(h_base, x, y);
            let d0 = abs(hc - 0.5 * (h_at(h_base, x + 1, y) + h_at(h_base, x - 1, y)));
            let d1 = abs(hc - 0.5 * (h_at(h_base, x, y + 1) + h_at(h_base, x, y - 1)));
            let d2 = abs(hc - 0.5 * (h_at(h_base, x + 1, y + 1) + h_at(h_base, x - 1, y - 1)));
            let d3 = abs(hc - 0.5 * (h_at(h_base, x + 1, y - 1) + h_at(h_base, x - 1, y + 1)));

            let max_abs = max(max(d0, d1), max(d2, d3));
            let max_slope = max(
                max(2.0 * d0 / dx_safe, 2.0 * d1 / dy_safe),
                max(2.0 * d2 / diag_l, 2.0 * d3 / diag_l)
            );

            if (use_abs) {
                score = max(score, max_abs / params.feature_d2_abs);
            }
            // Guard slope breaks by half the vertical error tolerance so sub-tolerance
            // micro-noise at high zoom (e.g. 13 cm bumps at z=18) never bypasses max_error.
            if (use_slope && max_abs >= 0.5 * params.max_error) {
                score = max(score, max_slope / params.feature_d2_slope);
            }
        }
        feature_scores[g_base + idx] = score;
        idx += 64u;
    }

    storageBarrier();

    // 2. Deterministic 3x3 NMS + border lock
    idx = lid;
    while (idx < VERTICES_MAX) {
        let x = idx % GRID;
        let y = idx / GRID;
        let is_border = (x == 0u || x == CELLS || y == 0u || y == CELLS);

        if (is_border && params.force_borders != 0u) {
            forced_mask[g_base + idx] = 1u;
        } else {
            let s = feature_scores[g_base + idx];
            var keep = 0u;
            if (s >= 1.0) {
                keep = 1u;
                for (var dy: i32 = -1; dy <= 1; dy += 1) {
                    for (var dx: i32 = -1; dx <= 1; dx += 1) {
                        if (dx == 0 && dy == 0) {
                            continue;
                        }
                        let nx = i32(x) + dx;
                        let ny = i32(y) + dy;
                        if (nx >= 0 && nx < i32(GRID) && ny >= 0 && ny < i32(GRID)) {
                            let nidx = u32(ny) * GRID + u32(nx);
                            let ns = feature_scores[g_base + nidx];
                            if (ns > s || (ns == s && nidx < idx)) {
                                keep = 0u;
                            }
                        }
                    }
                }
            }
            forced_mask[g_base + idx] = keep;
        }
        idx += 64u;
    }
}
