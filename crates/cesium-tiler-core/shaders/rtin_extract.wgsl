// Pass 3: Parallel 12-level BFS RTIN extraction, vertex compaction, quantization,
// smooth ECEF oct-normal computation, and triangle re-indexing.
// Dispatch: (batch_size, 1, 1), workgroup_size(64, 1, 1).

const GRID: u32 = 65u;
const CELLS: u32 = 64u;
const HALO: u32 = 2u;
const HALO_GRID: u32 = 69u;
const VERTICES_MAX: u32 = 4225u;
const HALO_STRIDE: u32 = 4761u;
const TRIS_MAX: u32 = 8192u;
const PI: f32 = 3.14159265358979323846;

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

struct TileHeaderOut {
    vertex_count: u32,
    triangle_count: u32,
    min_height: f32,
    max_height: f32,
};

// Packed compact vertex (16 bytes):
// uv_packed: u | (v << 16)
// hq_oct_packed: height_q | (oct_x << 16) | (oct_y << 24)
// grid_packed: gx | (gy << 8)
// height_m: f32
struct CompactVertex {
    uv_packed: u32,
    hq_oct_packed: u32,
    grid_packed: u32,
    height_m: f32,
};

// Packed compact triangle (16 bytes, aligned for storage array)
struct CompactTri {
    v0: u32,
    v1: u32,
    v2: u32,
    _pad: u32,
};

@group(0) @binding(0) var<storage, read> h_halo_batch: array<f32>;
@group(0) @binding(1) var<storage, read> errors_batch: array<f32>;
@group(0) @binding(2) var<storage, read> tile_params: array<TileParams>;
@group(0) @binding(3) var<storage, read_write> scratch_tri_a: array<u32>;
@group(0) @binding(4) var<storage, read_write> scratch_tri_b: array<u32>;
@group(0) @binding(5) var<storage, read_write> scratch_used: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> out_headers: array<TileHeaderOut>;
@group(0) @binding(7) var<storage, read_write> out_vertices: array<CompactVertex>;
@group(0) @binding(8) var<storage, read_write> out_triangles: array<CompactTri>;

var<workgroup> wg_cur_count: atomic<u32>;
var<workgroup> wg_next_count: atomic<u32>;
var<workgroup> wg_leaf_count: atomic<u32>;
var<workgroup> wg_chunk_sums: array<u32, 64>;
var<workgroup> wg_chunk_offsets: array<u32, 64>;
var<workgroup> wg_min_h: array<f32, 64>;
var<workgroup> wg_max_h: array<f32, 64>;
var<workgroup> wg_total_verts: u32;
var<workgroup> wg_tile_min_h: f32;
var<workgroup> wg_tile_max_h: f32;

fn pack_tri(ax: u32, ay: u32, bx: u32, by: u32) -> u32 {
    return ax | (ay << 7u) | (bx << 14u) | (by << 21u);
}

fn h_at(h_base: u32, x: i32, y: i32) -> f32 {
    return h_halo_batch[h_base + u32(y + i32(HALO)) * HALO_GRID + u32(x + i32(HALO))];
}

fn oct_encode(n: vec3<f32>) -> vec2<u32> {
    let l1 = abs(n.x) + abs(n.y) + abs(n.z);
    var x: f32 = 0.0;
    var y: f32 = 0.0;
    if (l1 > 1e-12) {
        x = n.x / l1;
        y = n.y / l1;
    }
    if (n.z < 0.0) {
        let ox = x;
        let oy = y;
        let sx = select(-1.0, 1.0, ox >= 0.0);
        let sy = select(-1.0, 1.0, oy >= 0.0);
        x = (1.0 - abs(oy)) * sx;
        y = (1.0 - abs(ox)) * sy;
    }
    let bx = u32(round((clamp(x, -1.0, 1.0) * 0.5 + 0.5) * 255.0));
    let by = u32(round((clamp(y, -1.0, 1.0) * 0.5 + 0.5) * 255.0));
    return vec2<u32>(bx, by);
}

fn enu_to_ecef_normal(lon_deg: f32, lat_deg: f32, enu: vec3<f32>) -> vec3<f32> {
    let lon = lon_deg * (PI / 180.0);
    let lat = lat_deg * (PI / 180.0);
    let sin_lon = sin(lon);
    let cos_lon = cos(lon);
    let sin_lat = sin(lat);
    let cos_lat = cos(lat);

    let east = vec3<f32>(-sin_lon, cos_lon, 0.0);
    let north = vec3<f32>(-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat);
    let up = vec3<f32>(cos_lat * cos_lon, cos_lat * sin_lon, sin_lat);

    let v = enu.x * east + enu.y * north + enu.z * up;
    let len = length(v);
    if (len > 1e-12) {
        return v / len;
    }
    return up;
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
    let t_base = b * TRIS_MAX;

    // Clear used_mask
    var i = lid;
    while (i < VERTICES_MAX) {
        atomicStore(&scratch_used[g_base + i], 0u);
        i += 64u;
    }

    if (lid == 0u) {
        scratch_tri_a[t_base + 0u] = pack_tri(64u, 64u, 0u, 0u);
        scratch_tri_a[t_base + 1u] = pack_tri(0u, 0u, 64u, 64u);
        atomicStore(&wg_cur_count, 2u);
        atomicStore(&wg_next_count, 0u);
        atomicStore(&wg_leaf_count, 0u);
    }

    storageBarrier();
    workgroupBarrier();

    // 12-level parallel BFS extraction (fixed 12 iterations, strictly uniform control flow)
    for (var d: u32 = 0u; d < 12u; d += 1u) {
        let count = atomicLoad(&wg_cur_count);
        let read_from_a = (d & 1u) == 0u;

        var ti = lid;
        while (ti < count) {
            var packed: u32;
            if (read_from_a) {
                packed = scratch_tri_a[t_base + ti];
            } else {
                packed = scratch_tri_b[t_base + ti];
            }

            let ax = packed & 0x7fu;
            let ay = (packed >> 7u) & 0x7fu;
            let bx = (packed >> 14u) & 0x7fu;
            let by = (packed >> 21u) & 0x7fu;
            let mx = (ax + bx) >> 1u;
            let my = (ay + by) >> 1u;
            let cx = u32((i32(ax) + i32(bx) + i32(ay) - i32(by)) / 2);
            let cy = u32((i32(ay) + i32(by) - i32(ax) + i32(bx)) / 2);

            let err = errors_batch[g_base + my * GRID + mx];
            if (err > params.max_error) {
                let dst = atomicAdd(&wg_next_count, 2u);
                let left_tri = pack_tri(cx, cy, ax, ay);
                let right_tri = pack_tri(bx, by, cx, cy);
                if (read_from_a) {
                    scratch_tri_b[t_base + dst] = left_tri;
                    scratch_tri_b[t_base + dst + 1u] = right_tri;
                } else {
                    scratch_tri_a[t_base + dst] = left_tri;
                    scratch_tri_a[t_base + dst + 1u] = right_tri;
                }
            } else {
                let ldst = atomicAdd(&wg_leaf_count, 1u);
                let ia = ay * GRID + ax;
                let ib = by * GRID + bx;
                let ic = cy * GRID + cx;
                out_triangles[t_base + ldst] = CompactTri(ia, ib, ic, 0u);
                atomicStore(&scratch_used[g_base + ia], 1u);
                atomicStore(&scratch_used[g_base + ib], 1u);
                atomicStore(&scratch_used[g_base + ic], 1u);
            }
            ti += 64u;
        }

        storageBarrier();
        workgroupBarrier();

        if (lid == 0u) {
            atomicStore(&wg_cur_count, atomicLoad(&wg_next_count));
            atomicStore(&wg_next_count, 0u);
        }
        workgroupBarrier();
    }

    // Emit any remaining depth-12 leaf triangles (read from scratch_tri_a because 12 is even)
    let rem_count = atomicLoad(&wg_cur_count);
    var rti = lid;
    while (rti < rem_count) {
        let packed = scratch_tri_a[t_base + rti];
        let ax = packed & 0x7fu;
        let ay = (packed >> 7u) & 0x7fu;
        let bx = (packed >> 14u) & 0x7fu;
        let by = (packed >> 21u) & 0x7fu;
        let cx = u32((i32(ax) + i32(bx) + i32(ay) - i32(by)) / 2);
        let cy = u32((i32(ay) + i32(by) - i32(ax) + i32(bx)) / 2);

        let ldst = atomicAdd(&wg_leaf_count, 1u);
        let ia = ay * GRID + ax;
        let ib = by * GRID + bx;
        let ic = cy * GRID + cx;
        out_triangles[t_base + ldst] = CompactTri(ia, ib, ic, 0u);
        atomicStore(&scratch_used[g_base + ia], 1u);
        atomicStore(&scratch_used[g_base + ib], 1u);
        atomicStore(&scratch_used[g_base + ic], 1u);
        rti += 64u;
    }

    storageBarrier();
    workgroupBarrier();

    // Parallel prefix-sum over scratch_used[0..4225] + min/max height reduction
    // 64 threads, each handles a contiguous chunk of 67 elements (64 * 67 = 4288 >= 4225)
    let chunk_size: u32 = 67u;
    let c_start = lid * chunk_size;
    let c_end = min(c_start + chunk_size, VERTICES_MAX);

    var local_sum: u32 = 0u;
    var local_min: f32 = 1.0e30;
    var local_max: f32 = -1.0e30;

    for (var k = c_start; k < c_end; k += 1u) {
        if (atomicLoad(&scratch_used[g_base + k]) != 0u) {
            local_sum += 1u;
            let gx = i32(k % GRID);
            let gy = i32(k / GRID);
            let h = h_at(h_base, gx, gy);
            local_min = min(local_min, h);
            local_max = max(local_max, h);
        }
    }

    wg_chunk_sums[lid] = local_sum;
    wg_min_h[lid] = local_min;
    wg_max_h[lid] = local_max;
    workgroupBarrier();

    if (lid == 0u) {
        var running: u32 = 0u;
        var gmin: f32 = 1.0e30;
        var gmax: f32 = -1.0e30;
        for (var t: u32 = 0u; t < 64u; t += 1u) {
            wg_chunk_offsets[t] = running;
            running += wg_chunk_sums[t];
            gmin = min(gmin, wg_min_h[t]);
            gmax = max(gmax, wg_max_h[t]);
        }
        wg_total_verts = running;
        wg_tile_min_h = gmin;
        wg_tile_max_h = gmax;
        out_headers[b] = TileHeaderOut(running, atomicLoad(&wg_leaf_count), gmin, gmax);
    }
    workgroupBarrier();

    // Write compact vertex IDs into scratch_used + emit compact vertices with quantized coords & oct-normals
    let min_h = wg_tile_min_h;
    let max_h = wg_tile_max_h;
    let h_span = max_h - min_h;
    let dx2 = max(2.0 * params.dx_m, 1e-6);
    let dy2 = max(2.0 * params.dy_m, 1e-6);

    var cur_vid = wg_chunk_offsets[lid];
    for (var k = c_start; k < c_end; k += 1u) {
        if (atomicLoad(&scratch_used[g_base + k]) != 0u) {
            atomicStore(&scratch_used[g_base + k], cur_vid);
            let gx = k % GRID;
            let gy = k / GRID;
            let ix = i32(gx);
            let iy = i32(gy);
            let h = h_at(h_base, ix, iy);

            let uq = (gx * 32767u + 32u) / 64u;
            let vq = (gy * 32767u + 32u) / 64u;
            var hq: u32 = 0u;
            if (h_span > 1e-6) {
                hq = u32(round(clamp((h - min_h) / h_span, 0.0, 1.0) * 32767.0));
            }

            let dz_dx = (h_at(h_base, ix + 1, iy) - h_at(h_base, ix - 1, iy)) / dx2;
            let dz_dy = (h_at(h_base, ix, iy + 1) - h_at(h_base, ix, iy - 1)) / dy2;
            let lon = params.west_deg + (f32(gx) / 64.0) * params.width_deg;
            let lat = params.south_deg + (f32(gy) / 64.0) * params.height_deg;
            let n_ecef = enu_to_ecef_normal(lon, lat, vec3<f32>(-dz_dx, -dz_dy, 1.0));
            let oct = oct_encode(n_ecef);

            out_vertices[g_base + cur_vid] = CompactVertex(
                uq | (vq << 16u),
                hq | (oct.x << 16u) | (oct.y << 24u),
                gx | (gy << 8u),
                h,
            );
            cur_vid += 1u;
        }
    }

    storageBarrier();
    workgroupBarrier();

    // Remap triangle indices from grid_idx -> compact vertex_id
    let total_tris = atomicLoad(&wg_leaf_count);
    var ti = lid;
    while (ti < total_tris) {
        let tri = out_triangles[t_base + ti];
        out_triangles[t_base + ti] = CompactTri(
            atomicLoad(&scratch_used[g_base + tri.v0]),
            atomicLoad(&scratch_used[g_base + tri.v1]),
            atomicLoad(&scratch_used[g_base + tri.v2]),
            0u,
        );
        ti += 64u;
    }
}
