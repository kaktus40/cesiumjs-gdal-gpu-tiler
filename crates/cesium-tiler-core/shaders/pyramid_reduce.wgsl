// Pass 4: 100% VRAM bottom-up pyramid reduction (4 children 69x69 -> 1 parent 69x69 + residual error 65x65).
// Dispatch: (num_parents, 1, 1), workgroup_size(64, 1, 1).

const GRID: u32 = 65u;
const HALO: i32 = 2;
const HALO_GRID: u32 = 69u;
const VERTICES_MAX: u32 = 4225u;
const HALO_STRIDE: u32 = 4761u;

// Indices into the child batch buffers for [SW(0,0), SE(1,0), NW(0,1), NE(1,1)]
struct ReduceJob {
    sw_idx: u32,
    se_idx: u32,
    nw_idx: u32,
    ne_idx: u32,
};

@group(0) @binding(0) var<storage, read> child_h_halo: array<f32>;
@group(0) @binding(1) var<storage, read> child_e_res: array<f32>;
@group(0) @binding(2) var<storage, read> jobs: array<ReduceJob>;
@group(0) @binding(3) var<storage, read_write> parent_h_halo: array<f32>;
@group(0) @binding(4) var<storage, read_write> parent_e_res: array<f32>;

fn child_slot(job: ReduceJob, qx: i32, qy: i32) -> u32 {
    if (qy == 0) {
        return select(job.sw_idx, job.se_idx, qx != 0);
    }
    return select(job.nw_idx, job.ne_idx, qx != 0);
}

fn sample_merged_h(job: ReduceJob, mx: i32, my: i32) -> f32 {
    let cx = clamp(mx, -2, 130);
    let cy = clamp(my, -2, 130);
    let qx = select(0, 1, cx >= 64);
    let qy = select(0, 1, cy >= 64);
    let lx = cx - qx * 64;
    let ly = cy - qy * 64;
    let slot = child_slot(job, qx, qy);
    return child_h_halo[slot * HALO_STRIDE + u32(ly + HALO) * HALO_GRID + u32(lx + HALO)];
}

fn sample_merged_eres(job: ReduceJob, mx: i32, my: i32) -> f32 {
    let qx = select(0, 1, mx >= 64);
    let qy = select(0, 1, my >= 64);
    let lx = u32(mx - qx * 64);
    let ly = u32(my - qy * 64);
    let slot = child_slot(job, qx, qy);
    return child_e_res[slot * VERTICES_MAX + ly * GRID + lx];
}

@compute @workgroup_size(64, 1, 1)
fn main(
    @builtin(workgroup_id) wg_id: vec3<u32>,
    @builtin(local_invocation_id) local_id: vec3<u32>,
) {
    let p = wg_id.x;
    let lid = local_id.x;
    let job = jobs[p];
    let ph_base = p * HALO_STRIDE;
    let pe_base = p * VERTICES_MAX;

    // 1. Exact even-index decimation into parent 69x69 halo grid
    var idx = lid;
    while (idx < HALO_STRIDE) {
        let px = i32(idx % HALO_GRID) - HALO;
        let py = i32(idx / HALO_GRID) - HALO;
        parent_h_halo[ph_base + idx] = sample_merged_h(job, px * 2, py * 2);
        idx += 64u;
    }

    storageBarrier();

    // 2. Sub-grid residual error for all 65x65 parent points
    idx = lid;
    while (idx < VERTICES_MAX) {
        let px = i32(idx % GRID);
        let py = i32(idx / GRID);
        let mx = px * 2;
        let my = py * 2;
        let hp = parent_h_halo[ph_base + u32(py + HALO) * HALO_GRID + u32(px + HALO)];

        var max_err = sample_merged_eres(job, mx, my);

        for (var dy: i32 = -1; dy <= 1; dy += 1) {
            for (var dx: i32 = -1; dx <= 1; dx += 1) {
                if (dx == 0 && dy == 0) {
                    continue;
                }
                let nx = mx + dx;
                let ny = my + dy;
                if (nx >= 0 && nx <= 128 && ny >= 0 && ny <= 128) {
                    max_err = max(max_err, sample_merged_eres(job, nx, ny));
                    let h_actual = sample_merged_h(job, nx, ny);
                    var h_interp: f32;
                    if (dx != 0 && dy == 0) {
                        let ox = clamp(px + dx, 0, 64);
                        let ho = parent_h_halo[ph_base + u32(py + HALO) * HALO_GRID + u32(ox + HALO)];
                        h_interp = 0.5 * (hp + ho);
                    } else if (dx == 0 && dy != 0) {
                        let oy = clamp(py + dy, 0, 64);
                        let ho = parent_h_halo[ph_base + u32(oy + HALO) * HALO_GRID + u32(px + HALO)];
                        h_interp = 0.5 * (hp + ho);
                    } else {
                        let ox = clamp(px + dx, 0, 64);
                        let oy = clamp(py + dy, 0, 64);
                        let h10 = parent_h_halo[ph_base + u32(py + HALO) * HALO_GRID + u32(ox + HALO)];
                        let h01 = parent_h_halo[ph_base + u32(oy + HALO) * HALO_GRID + u32(px + HALO)];
                        let h11 = parent_h_halo[ph_base + u32(oy + HALO) * HALO_GRID + u32(ox + HALO)];
                        h_interp = 0.25 * (hp + h10 + h01 + h11);
                    }
                    max_err = max(max_err, abs(h_actual - h_interp));
                }
            }
        }
        parent_e_res[pe_base + idx] = max_err;
        idx += 64u;
    }
}
