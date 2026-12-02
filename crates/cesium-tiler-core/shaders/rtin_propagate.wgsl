// Pass 2: RTIN/LEB bottom-up error propagation across 12 levels in workgroup shared memory.
// Dispatch: (batch_size, 1, 1), workgroup_size(64, 1, 1).

const GRID: u32 = 65u;
const CELLS: u32 = 64u;
const HALO: u32 = 2u;
const HALO_GRID: u32 = 69u;
const VERTICES_MAX: u32 = 4225u;
const HALO_STRIDE: u32 = 4761u;
const FORCED_ERROR: f32 = 1.0e30;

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
@group(0) @binding(1) var<storage, read> e_res_batch: array<f32>;
@group(0) @binding(2) var<storage, read> forced_mask: array<u32>;
@group(0) @binding(3) var<storage, read> tile_params: array<TileParams>;
@group(0) @binding(4) var<storage, read_write> errors_batch: array<f32>;

// 4225 * 4 bytes = 16,900 bytes (~16.5 KiB) in fast workgroup shared memory
var<workgroup> err_local: array<f32, 4225>;

fn tz6(v: u32) -> u32 {
    if (v == 0u) {
        return 6u;
    }
    var n: u32 = 0u;
    var x = v;
    if ((x & 1u) == 0u) {
        if ((x & 31u) == 0u) {
            return select(5u, 6u, (x & 63u) == 0u);
        }
        if ((x & 15u) == 0u) { return 4u; }
        if ((x & 7u) == 0u) { return 3u; }
        if ((x & 3u) == 0u) { return 2u; }
        n = 1u;
    }
    return n;
}

fn h_at(h_base: u32, x: u32, y: u32) -> f32 {
    return h_halo_batch[h_base + (y + HALO) * HALO_GRID + (x + HALO)];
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

    // Step 1: initialize local interpolation errors + residual + forced mask in shared memory
    for (var step: u32 = 0u; step < 67u; step += 1u) {
        let idx = step * 64u + lid;
        if (idx < VERTICES_MAX) {
            let x = idx % GRID;
            let y = idx / GRID;
            let tx = tz6(x);
            let ty = tz6(y);

            if (tx == 6u && ty == 6u) {
                err_local[idx] = 0.0;
            } else if (forced_mask[g_base + idx] != 0u) {
                err_local[idx] = FORCED_ERROR;
            } else {
                var ax: u32 = 0u;
                var ay: u32 = 0u;
                var bx: u32 = 0u;
                var by: u32 = 0u;

                if (tx == ty) {
                    let s = 1u << tx;
                    let qx = (x - s) / (2u * s);
                    let qy = (y - s) / (2u * s);
                    if (((qx + qy) & 1u) == 0u) {
                        ax = x - s; ay = y - s;
                        bx = x + s; by = y + s;
                    } else {
                        ax = x - s; ay = y + s;
                        bx = x + s; by = y - s;
                    }
                } else if (tx < ty) {
                    let s = 1u << tx;
                    ax = x - s; ay = y;
                    bx = x + s; by = y;
                } else {
                    let s = 1u << ty;
                    ax = x; ay = y - s;
                    bx = x; by = y + s;
                }

                let hm = h_at(h_base, x, y);
                let ha = h_at(h_base, ax, ay);
                let hb = h_at(h_base, bx, by);
                let e_loc = abs(hm - 0.5 * (ha + hb));
                err_local[idx] = max(e_loc, e_res_batch[g_base + idx]);
            }
        }
    }

    workgroupBarrier();

    // Step 2: bottom-up propagation from level 10 down to level 0 in shared memory
    for (var rev: u32 = 0u; rev < 11u; rev += 1u) {
        let d = 10u - rev;
        let is_even = (d & 1u) == 0u;

        for (var step: u32 = 0u; step < 67u; step += 1u) {
            let idx = step * 64u + lid;
            if (idx < VERTICES_MAX) {
                let x = idx % GRID;
                let y = idx / GRID;
                let tx = tz6(x);
                let ty = tz6(y);

                if (!(tx == 6u && ty == 6u)) {
                    var pt_level: u32;
                    if (tx == ty) {
                        pt_level = 10u - 2u * tx;
                    } else {
                        pt_level = 11u - 2u * min(tx, ty);
                    }

                    if (pt_level == d) {
                        var max_child: f32 = 0.0;
                        if (is_even) {
                            let s = 1u << ((10u - d) / 2u);
                            max_child = max(max_child, err_local[y * GRID + (x - s)]);
                            max_child = max(max_child, err_local[y * GRID + (x + s)]);
                            max_child = max(max_child, err_local[(y - s) * GRID + x]);
                            max_child = max(max_child, err_local[(y + s) * GRID + x]);
                        } else {
                            let s = 1u << ((11u - d) / 2u);
                            let h = s / 2u;
                            if (tx < ty) {
                                if (y >= h) {
                                    max_child = max(max_child, err_local[(y - h) * GRID + (x - h)]);
                                    max_child = max(max_child, err_local[(y - h) * GRID + (x + h)]);
                                }
                                if (y + h <= CELLS) {
                                    max_child = max(max_child, err_local[(y + h) * GRID + (x - h)]);
                                    max_child = max(max_child, err_local[(y + h) * GRID + (x + h)]);
                                }
                            } else {
                                if (x >= h) {
                                    max_child = max(max_child, err_local[(y - h) * GRID + (x - h)]);
                                    max_child = max(max_child, err_local[(y + h) * GRID + (x - h)]);
                                }
                                if (x + h <= CELLS) {
                                    max_child = max(max_child, err_local[(y - h) * GRID + (x + h)]);
                                    max_child = max(max_child, err_local[(y + h) * GRID + (x + h)]);
                                }
                            }
                        }

                        let cur_e = err_local[idx];
                        if (params.error_mode == 1u) {
                            if (cur_e >= FORCED_ERROR || max_child >= FORCED_ERROR) {
                                err_local[idx] = FORCED_ERROR;
                            } else {
                                err_local[idx] = cur_e + max_child;
                            }
                        } else {
                            err_local[idx] = max(cur_e, max_child);
                        }
                    }
                }
            }
        }
        workgroupBarrier();
    }

    // Step 3: write propagated errors to VRAM
    for (var step: u32 = 0u; step < 67u; step += 1u) {
        let idx = step * 64u + lid;
        if (idx < VERTICES_MAX) {
            errors_batch[g_base + idx] = err_local[idx];
        }
    }
}
