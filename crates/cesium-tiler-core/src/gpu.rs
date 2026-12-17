//! GPGPU-first `wgpu` compute engine (Vulkan / Metal / DX12) executing batched
//! 2nd-order feature filtering, RTIN/LEB error propagation, mesh extraction,
//! and 100% VRAM bottom-up pyramid reduction with persistent zero-reallocation buffer pools.

use crate::rtin_cpu::{ErrorMode, ExtractedTileMesh, RtinConfig};
use crate::tiling::{GeoBounds, HALO_GRID_SIZE, TILE_TRIANGLES_MAX, TILE_VERTICES_MAX};
use anyhow::{anyhow, Context, Result};
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

pub const HALO_STRIDE: usize = HALO_GRID_SIZE * HALO_GRID_SIZE;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct GpuTileParams {
    pub west_deg: f32,
    pub south_deg: f32,
    pub width_deg: f32,
    pub height_deg: f32,
    pub dx_m: f32,
    pub dy_m: f32,
    pub max_error: f32,
    pub feature_d2_abs: f32,
    pub feature_d2_slope: f32,
    pub error_mode: u32,
    pub force_borders: u32,
    pub _pad: u32,
}

impl GpuTileParams {
    pub fn from_tile(bounds: &GeoBounds, config: &RtinConfig) -> Self {
        let (dx_m, dy_m) = bounds.sample_spacing_meters();
        Self {
            west_deg: bounds.west as f32,
            south_deg: bounds.south as f32,
            width_deg: bounds.width_deg() as f32,
            height_deg: bounds.height_deg() as f32,
            dx_m,
            dy_m,
            max_error: config.max_error,
            feature_d2_abs: config.feature_d2_abs,
            feature_d2_slope: config.feature_d2_slope,
            error_mode: match config.error_mode {
                ErrorMode::Max => 0,
                ErrorMode::Strict => 1,
            },
            force_borders: if config.force_borders { 1 } else { 0 },
            _pad: 0,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct TileHeaderOut {
    vertex_count: u32,
    triangle_count: u32,
    min_height: f32,
    max_height: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct CompactVertex {
    uv_packed: u32,
    hq_oct_packed: u32,
    grid_packed: u32,
    height_m: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct CompactTri {
    v0: u32,
    v1: u32,
    v2: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct GpuReduceJob {
    pub sw_idx: u32,
    pub se_idx: u32,
    pub nw_idx: u32,
    pub ne_idx: u32,
}

/// VRAM-resident batch of tile elevation grids (`69×69` with halo) and residual errors (`65×65`).
pub struct VramTileBatch {
    pub count: usize,
    pub h_halo_buf: wgpu::Buffer,
    pub e_res_buf: wgpu::Buffer,
}

/// Information about an available `wgpu` GPU adapter.
#[derive(Debug, Clone)]
pub struct AdapterSummary {
    pub name: String,
    pub backend: String,
    pub device_type: String,
}

/// List all available `wgpu` GPU adapters on the system.
pub fn list_adapters() -> Vec<AdapterSummary> {
    let instance = wgpu::Instance::default();
    pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
        .into_iter()
        .map(|a| {
            let info = a.get_info();
            AdapterSummary {
                name: info.name,
                backend: format!("{:?}", info.backend),
                device_type: format!("{:?}", info.device_type),
            }
        })
        .collect()
}

/// One complete output + CPU-readback staging buffer set for double-buffered GPU/CPU ping-pong.
struct OutputStagingSet {
    params_buf: wgpu::Buffer,
    out_headers_buf: wgpu::Buffer,
    out_vertices_buf: wgpu::Buffer,
    out_triangles_buf: wgpu::Buffer,
    stg_headers: wgpu::Buffer,
    stg_vertices: wgpu::Buffer,
    stg_triangles: wgpu::Buffer,
}

/// Handle to an asynchronous GPU extract submission currently running in flight.
pub struct PendingGpuExtract {
    out_set: usize,
    count: usize,
    headers_bytes: u64,
    verts_bytes: u64,
    tris_bytes: u64,
    rx_h: std::sync::mpsc::Receiver<std::result::Result<(), wgpu::BufferAsyncError>>,
    rx_v: std::sync::mpsc::Receiver<std::result::Result<(), wgpu::BufferAsyncError>>,
    rx_t: std::sync::mpsc::Receiver<std::result::Result<(), wgpu::BufferAsyncError>>,
}

/// Persistent VRAM + double-buffered staging pool sized to `capacity` tiles.
/// Reused across all super-tiles and zoom levels with zero per-batch GPU allocations,
/// overlapping GPU compute of level `N+1` with CPU Rayon+libdeflate encoding of level `N`.
pub struct GpuBatchPool {
    pub capacity: usize,
    // Ping-pong heightmap/error slots (0 and 1) for 100% VRAM multi-level super-tile reductions
    h_slots: [wgpu::Buffer; 2],
    e_slots: [wgpu::Buffer; 2],
    active_slot: usize,
    active_count: usize,
    jobs_buf: wgpu::Buffer,
    // Double-buffered output & staging sets (0 and 1) for async GPU/CPU ping-pong overlap
    out_sets: [OutputStagingSet; 2],
    stg_h_readback: wgpu::Buffer,
    stg_e_readback: wgpu::Buffer,
    // Pre-built bind groups indexed by [h_slot][out_set]
    bg_features: [[wgpu::BindGroup; 2]; 2],
    bg_propagate: [[wgpu::BindGroup; 2]; 2],
    bg_extract: [[wgpu::BindGroup; 2]; 2],
    // bg_reduce[0] reads slot 0 -> writes slot 1; bg_reduce[1] reads slot 1 -> writes slot 0
    bg_reduce: [wgpu::BindGroup; 2],
}

/// Single-device GPGPU context holding all 4 WGSL compute pipelines.
pub struct GpuContext {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub adapter_info: wgpu::AdapterInfo,
    features_pipeline: wgpu::ComputePipeline,
    propagate_pipeline: wgpu::ComputePipeline,
    extract_pipeline: wgpu::ComputePipeline,
    reduce_pipeline: wgpu::ComputePipeline,
}

impl GpuContext {
    /// Initialize a `wgpu` device, preferring high-performance discrete GPUs unless
    /// `adapter_filter` matches a specific adapter name substring.
    pub fn new(adapter_filter: Option<&str>) -> Result<Self> {
        pollster::block_on(Self::new_async(adapter_filter))
    }

    async fn new_async(adapter_filter: Option<&str>) -> Result<Self> {
        let instance = wgpu::Instance::default();

        let adapter = if let Some(filter) = adapter_filter {
            let filter_lc = filter.to_lowercase();
            instance
                .enumerate_adapters(wgpu::Backends::all())
                .await
                .into_iter()
                .find(|a| a.get_info().name.to_lowercase().contains(&filter_lc))
                .ok_or_else(|| anyhow!("No GPU adapter matching '{filter}' found"))?
        } else {
            instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                })
                .await
                .map_err(|e| anyhow!("No suitable wgpu GPU adapter found: {e}"))?
        };

        let adapter_info = adapter.get_info();
        log::info!(
            "Using GPU adapter: {} ({:?}, {:?})",
            adapter_info.name,
            adapter_info.device_type,
            adapter_info.backend
        );

        let mut limits = wgpu::Limits::default();
        let adapter_limits = adapter.limits();
        limits.max_storage_buffers_per_shader_stage =
            adapter_limits.max_storage_buffers_per_shader_stage.min(16);
        limits.max_storage_buffer_binding_size = adapter_limits
            .max_storage_buffer_binding_size
            .min(512 * 1024 * 1024);
        limits.max_buffer_size = adapter_limits.max_buffer_size.min(512 * 1024 * 1024);
        limits.max_compute_workgroup_storage_size =
            adapter_limits.max_compute_workgroup_storage_size.min(32768);

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("cesium-tiler-core-wgpu-device"),
                required_features: wgpu::Features::empty(),
                required_limits: limits,
                memory_hints: wgpu::MemoryHints::Performance,
                ..Default::default()
            })
            .await
            .context("Failed to create wgpu device")?;

        let features_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("features_d2.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/features_d2.wgsl").into()),
        });
        let propagate_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rtin_propagate.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/rtin_propagate.wgsl").into()),
        });
        let extract_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rtin_extract.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/rtin_extract.wgsl").into()),
        });
        let reduce_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pyramid_reduce.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/pyramid_reduce.wgsl").into()),
        });

        let make_pipeline = |label: &str, module: &wgpu::ShaderModule| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: None,
                module,
                entry_point: Some("main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let features_pipeline = make_pipeline("features_d2_pipeline", &features_shader);
        let propagate_pipeline = make_pipeline("rtin_propagate_pipeline", &propagate_shader);
        let extract_pipeline = make_pipeline("rtin_extract_pipeline", &extract_shader);
        let reduce_pipeline = make_pipeline("pyramid_reduce_pipeline", &reduce_shader);

        Ok(Self {
            device,
            queue,
            adapter_info,
            features_pipeline,
            propagate_pipeline,
            extract_pipeline,
            reduce_pipeline,
        })
    }

    /// Create a persistent zero-reallocation VRAM + staging buffer pool for up to `capacity` tiles.
    pub fn create_pool(&self, capacity: usize) -> GpuBatchPool {
        let cap = capacity.max(4);
        let h_bytes = (cap * HALO_STRIDE * std::mem::size_of::<f32>()) as u64;
        let e_bytes = (cap * TILE_VERTICES_MAX * std::mem::size_of::<f32>()) as u64;
        let grid_u32_bytes = (cap * TILE_VERTICES_MAX * std::mem::size_of::<u32>()) as u64;
        let tri_u32_bytes = (cap * TILE_TRIANGLES_MAX * std::mem::size_of::<u32>()) as u64;
        let params_bytes = (cap * std::mem::size_of::<GpuTileParams>()) as u64;
        let jobs_bytes = (cap * std::mem::size_of::<GpuReduceJob>()) as u64;
        let headers_bytes = (cap * std::mem::size_of::<TileHeaderOut>()) as u64;
        let verts_bytes = (cap * TILE_VERTICES_MAX * std::mem::size_of::<CompactVertex>()) as u64;
        let tris_bytes = (cap * TILE_TRIANGLES_MAX * std::mem::size_of::<CompactTri>()) as u64;

        let mk_buf = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };

        let rw_io = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC;
        let stg = wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST;

        let h_slots = [
            mk_buf("pool_h_0", h_bytes, rw_io),
            mk_buf("pool_h_1", h_bytes, rw_io),
        ];
        let e_slots = [
            mk_buf("pool_e_0", e_bytes, rw_io),
            mk_buf("pool_e_1", e_bytes, rw_io),
        ];
        let jobs_buf = mk_buf(
            "pool_jobs",
            jobs_bytes,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let feature_scores_buf = mk_buf("pool_fscores", e_bytes, wgpu::BufferUsages::STORAGE);
        let forced_mask_buf = mk_buf("pool_fmask", grid_u32_bytes, wgpu::BufferUsages::STORAGE);
        let errors_buf = mk_buf("pool_errors", e_bytes, wgpu::BufferUsages::STORAGE);
        let scratch_tri_a = mk_buf("pool_tri_a", tri_u32_bytes, wgpu::BufferUsages::STORAGE);
        let scratch_tri_b = mk_buf("pool_tri_b", tri_u32_bytes, wgpu::BufferUsages::STORAGE);
        let scratch_used = mk_buf("pool_used", grid_u32_bytes, wgpu::BufferUsages::STORAGE);

        let mk_out_set = |idx: usize| -> OutputStagingSet {
            let pfx = if idx == 0 { "pool_s0" } else { "pool_s1" };
            OutputStagingSet {
                params_buf: mk_buf(
                    &format!("{pfx}_params"),
                    params_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                ),
                out_headers_buf: mk_buf(
                    &format!("{pfx}_out_hdr"),
                    headers_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                ),
                out_vertices_buf: mk_buf(
                    &format!("{pfx}_out_vrt"),
                    verts_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                ),
                out_triangles_buf: mk_buf(
                    &format!("{pfx}_out_tri"),
                    tris_bytes,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                ),
                stg_headers: mk_buf(&format!("{pfx}_stg_hdr"), headers_bytes, stg),
                stg_vertices: mk_buf(&format!("{pfx}_stg_vrt"), verts_bytes, stg),
                stg_triangles: mk_buf(&format!("{pfx}_stg_tri"), tris_bytes, stg),
            }
        };
        let out_sets = [mk_out_set(0), mk_out_set(1)];
        let stg_h_readback = mk_buf("pool_stg_h", h_bytes, stg);
        let stg_e_readback = mk_buf("pool_stg_e", e_bytes, stg);

        let mk_features_bg = |h_slot: usize, out_set: usize| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("pool_bg_features"),
                layout: &self.features_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: h_slots[h_slot].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: out_sets[out_set].params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: feature_scores_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: forced_mask_buf.as_entire_binding(),
                    },
                ],
            })
        };

        let mk_propagate_bg = |h_slot: usize, out_set: usize| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("pool_bg_propagate"),
                layout: &self.propagate_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: h_slots[h_slot].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: e_slots[h_slot].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: forced_mask_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: out_sets[out_set].params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: errors_buf.as_entire_binding(),
                    },
                ],
            })
        };

        let mk_extract_bg = |h_slot: usize, out_set: usize| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("pool_bg_extract"),
                layout: &self.extract_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: h_slots[h_slot].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: errors_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: out_sets[out_set].params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: scratch_tri_a.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: scratch_tri_b.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: scratch_used.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: out_sets[out_set].out_headers_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: out_sets[out_set].out_vertices_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: out_sets[out_set].out_triangles_buf.as_entire_binding(),
                    },
                ],
            })
        };

        let mk_reduce_bg = |src: usize, dst: usize| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("pool_bg_reduce"),
                layout: &self.reduce_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: h_slots[src].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: e_slots[src].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: jobs_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: h_slots[dst].as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: e_slots[dst].as_entire_binding(),
                    },
                ],
            })
        };

        let bg_features = [
            [mk_features_bg(0, 0), mk_features_bg(0, 1)],
            [mk_features_bg(1, 0), mk_features_bg(1, 1)],
        ];
        let bg_propagate = [
            [mk_propagate_bg(0, 0), mk_propagate_bg(0, 1)],
            [mk_propagate_bg(1, 0), mk_propagate_bg(1, 1)],
        ];
        let bg_extract = [
            [mk_extract_bg(0, 0), mk_extract_bg(0, 1)],
            [mk_extract_bg(1, 0), mk_extract_bg(1, 1)],
        ];
        let bg_reduce = [mk_reduce_bg(0, 1), mk_reduce_bg(1, 0)];

        GpuBatchPool {
            capacity: cap,
            h_slots,
            e_slots,
            active_slot: 0,
            active_count: 0,
            jobs_buf,
            out_sets,
            stg_h_readback,
            stg_e_readback,
            bg_features,
            bg_propagate,
            bg_extract,
            bg_reduce,
        }
    }

    /// Upload `count <= pool.capacity` tiles into the persistent pool's slot 0 (zero VRAM allocation).
    pub fn pool_upload(
        &self,
        pool: &mut GpuBatchPool,
        h_halo_flat: &[f32],
        e_res_flat: Option<&[f32]>,
    ) -> Result<()> {
        if h_halo_flat.is_empty() || !h_halo_flat.len().is_multiple_of(HALO_STRIDE) {
            return Err(anyhow!("Invalid h_halo_flat length {}", h_halo_flat.len()));
        }
        let count = h_halo_flat.len() / HALO_STRIDE;
        if count > pool.capacity {
            return Err(anyhow!(
                "Batch count {} exceeds pool capacity {}",
                count,
                pool.capacity
            ));
        }
        pool.active_slot = 0;
        pool.active_count = count;
        self.queue
            .write_buffer(&pool.h_slots[0], 0, bytemuck::cast_slice(h_halo_flat));
        if let Some(e) = e_res_flat {
            self.queue
                .write_buffer(&pool.e_slots[0], 0, bytemuck::cast_slice(e));
        } else {
            let zeros = vec![0.0_f32; count * TILE_VERTICES_MAX];
            self.queue
                .write_buffer(&pool.e_slots[0], 0, bytemuck::cast_slice(&zeros));
        }
        Ok(())
    }

    /// Asynchronously submit the 3-pass RTIN pipeline + DMA staging copy into `out_set` (`0` or `1`)
    /// and initiate non-blocking `map_async` so the CPU can encode the previous batch in parallel!
    pub fn pool_extract_submit(
        &self,
        pool: &GpuBatchPool,
        out_set: usize,
        params: &[GpuTileParams],
    ) -> Result<PendingGpuExtract> {
        let count = pool.active_count;
        if params.len() != count {
            return Err(anyhow!(
                "params len {} != active_count {}",
                params.len(),
                count
            ));
        }
        let h_slot = pool.active_slot;
        let os = &pool.out_sets[out_set];
        self.queue
            .write_buffer(&os.params_buf, 0, bytemuck::cast_slice(params));

        let headers_bytes = (count * std::mem::size_of::<TileHeaderOut>()) as u64;
        let verts_bytes = (count * TILE_VERTICES_MAX * std::mem::size_of::<CompactVertex>()) as u64;
        let tris_bytes = (count * TILE_TRIANGLES_MAX * std::mem::size_of::<CompactTri>()) as u64;

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("pool_extract_encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pool_features"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.features_pipeline);
            pass.set_bind_group(0, &pool.bg_features[h_slot][out_set], &[]);
            pass.dispatch_workgroups(count as u32, 1, 1);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pool_propagate"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.propagate_pipeline);
            pass.set_bind_group(0, &pool.bg_propagate[h_slot][out_set], &[]);
            pass.dispatch_workgroups(count as u32, 1, 1);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pool_extract"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.extract_pipeline);
            pass.set_bind_group(0, &pool.bg_extract[h_slot][out_set], &[]);
            pass.dispatch_workgroups(count as u32, 1, 1);
        }

        encoder.copy_buffer_to_buffer(&os.out_headers_buf, 0, &os.stg_headers, 0, headers_bytes);
        encoder.copy_buffer_to_buffer(&os.out_vertices_buf, 0, &os.stg_vertices, 0, verts_bytes);
        encoder.copy_buffer_to_buffer(&os.out_triangles_buf, 0, &os.stg_triangles, 0, tris_bytes);
        self.queue.submit(std::iter::once(encoder.finish()));

        let (tx_h, rx_h) = std::sync::mpsc::channel();
        let (tx_v, rx_v) = std::sync::mpsc::channel();
        let (tx_t, rx_t) = std::sync::mpsc::channel();

        os.stg_headers
            .slice(0..headers_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx_h.send(r);
            });
        os.stg_vertices
            .slice(0..verts_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx_v.send(r);
            });
        os.stg_triangles
            .slice(0..tris_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx_t.send(r);
            });
        let _ = self.device.poll(wgpu::PollType::Poll);

        Ok(PendingGpuExtract {
            out_set,
            count,
            headers_bytes,
            verts_bytes,
            tris_bytes,
            rx_h,
            rx_v,
            rx_t,
        })
    }

    /// Wait for an in-flight `PendingGpuExtract`, unpack its meshes, and unmap its staging buffers.
    pub fn pool_extract_collect(
        &self,
        pool: &GpuBatchPool,
        pending: PendingGpuExtract,
    ) -> Result<Vec<ExtractedTileMesh>> {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        pending.rx_h.recv()??;
        pending.rx_v.recv()??;
        pending.rx_t.recv()??;

        let os = &pool.out_sets[pending.out_set];
        let meshes = Self::unpack_mapped_staging(
            pending.count,
            &os.stg_headers,
            pending.headers_bytes,
            &os.stg_vertices,
            pending.verts_bytes,
            &os.stg_triangles,
            pending.tris_bytes,
        );
        os.stg_headers.unmap();
        os.stg_vertices.unmap();
        os.stg_triangles.unmap();
        Ok(meshes)
    }

    /// Synchronous convenience wrapper (`pool_extract_submit` + `pool_extract_collect`).
    pub fn pool_extract(
        &self,
        pool: &GpuBatchPool,
        params: &[GpuTileParams],
    ) -> Result<Vec<ExtractedTileMesh>> {
        let pending = self.pool_extract_submit(pool, 0, params)?;
        self.pool_extract_collect(pool, pending)
    }

    /// Reduce the active pool slot into the opposite ping-pong slot completely in VRAM
    /// (zero allocations, zero CPU transfer).
    pub fn pool_reduce_in_vram(
        &self,
        pool: &mut GpuBatchPool,
        jobs: &[GpuReduceJob],
    ) -> Result<()> {
        if jobs.is_empty() || jobs.len() > pool.capacity {
            return Err(anyhow!(
                "Invalid reduce job count {} (capacity {})",
                jobs.len(),
                pool.capacity
            ));
        }
        let src_slot = pool.active_slot;
        self.queue
            .write_buffer(&pool.jobs_buf, 0, bytemuck::cast_slice(jobs));

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("pool_reduce_encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pool_reduce_pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.reduce_pipeline);
            pass.set_bind_group(0, &pool.bg_reduce[src_slot], &[]);
            pass.dispatch_workgroups(jobs.len() as u32, 1, 1);
        }
        self.queue.submit(std::iter::once(encoder.finish()));

        pool.active_slot = 1 - src_slot;
        pool.active_count = jobs.len();
        Ok(())
    }

    /// Read back the active pool slot's `(h_halo, e_res)` (typically 1 tile at super-tile root, 35 KiB).
    pub fn pool_download_active(&self, pool: &GpuBatchPool) -> Result<(Vec<f32>, Vec<f32>)> {
        let count = pool.active_count;
        let slot = pool.active_slot;
        let h_bytes = (count * HALO_STRIDE * std::mem::size_of::<f32>()) as u64;
        let e_bytes = (count * TILE_VERTICES_MAX * std::mem::size_of::<f32>()) as u64;

        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&pool.h_slots[slot], 0, &pool.stg_h_readback, 0, h_bytes);
        enc.copy_buffer_to_buffer(&pool.e_slots[slot], 0, &pool.stg_e_readback, 0, e_bytes);
        self.queue.submit(std::iter::once(enc.finish()));

        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        pool.stg_h_readback
            .slice(0..h_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx1.send(r);
            });
        pool.stg_e_readback
            .slice(0..e_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx2.send(r);
            });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        rx1.recv()??;
        rx2.recv()??;

        let h_vec = bytemuck::cast_slice(
            &pool
                .stg_h_readback
                .slice(0..h_bytes)
                .get_mapped_range()
                .map_err(|e| anyhow!("Failed to map height staging buffer: {e}"))?,
        )
        .to_vec();
        let e_vec = bytemuck::cast_slice(
            &pool
                .stg_e_readback
                .slice(0..e_bytes)
                .get_mapped_range()
                .map_err(|e| anyhow!("Failed to map error staging buffer: {e}"))?,
        )
        .to_vec();
        pool.stg_h_readback.unmap();
        pool.stg_e_readback.unmap();
        Ok((h_vec, e_vec))
    }

    #[allow(clippy::too_many_arguments)]
    fn unpack_mapped_staging(
        count: usize,
        stg_headers: &wgpu::Buffer,
        headers_bytes: u64,
        stg_vertices: &wgpu::Buffer,
        verts_bytes: u64,
        stg_triangles: &wgpu::Buffer,
        tris_bytes: u64,
    ) -> Vec<ExtractedTileMesh> {
        let hdr_view = stg_headers
            .slice(0..headers_bytes)
            .get_mapped_range()
            .expect("mapped header staging buffer");
        let vrt_view = stg_vertices
            .slice(0..verts_bytes)
            .get_mapped_range()
            .expect("mapped vertex staging buffer");
        let tri_view = stg_triangles
            .slice(0..tris_bytes)
            .get_mapped_range()
            .expect("mapped triangle staging buffer");

        let headers: &[TileHeaderOut] = bytemuck::cast_slice(&hdr_view);
        let all_verts: &[CompactVertex] = bytemuck::cast_slice(&vrt_view);
        let all_tris: &[CompactTri] = bytemuck::cast_slice(&tri_view);

        let mut results = Vec::with_capacity(count);
        for b in 0..count {
            let h = headers[b];
            let vc = h.vertex_count as usize;
            let tc = h.triangle_count as usize;

            let v_slice = &all_verts[b * TILE_VERTICES_MAX..b * TILE_VERTICES_MAX + vc];
            let t_slice = &all_tris[b * TILE_TRIANGLES_MAX..b * TILE_TRIANGLES_MAX + tc];

            let mut u = Vec::with_capacity(vc);
            let mut v = Vec::with_capacity(vc);
            let mut height_q = Vec::with_capacity(vc);
            let mut grid_xy = Vec::with_capacity(vc);
            let mut height_m = Vec::with_capacity(vc);
            let mut oct_normals = Vec::with_capacity(vc);

            for cv in v_slice {
                u.push((cv.uv_packed & 0xffff) as u16);
                v.push(((cv.uv_packed >> 16) & 0xffff) as u16);
                height_q.push((cv.hq_oct_packed & 0xffff) as u16);
                let ox = ((cv.hq_oct_packed >> 16) & 0xff) as u8;
                let oy = ((cv.hq_oct_packed >> 24) & 0xff) as u8;
                oct_normals.push([ox, oy]);
                grid_xy.push((
                    (cv.grid_packed & 0xff) as u8,
                    ((cv.grid_packed >> 8) & 0xff) as u8,
                ));
                height_m.push(cv.height_m);
            }

            let mut indices = Vec::with_capacity(tc * 3);
            for ct in t_slice {
                indices.push(ct.v0 as u16);
                indices.push(ct.v1 as u16);
                indices.push(ct.v2 as u16);
            }

            results.push(ExtractedTileMesh {
                u,
                v,
                height_q,
                grid_xy,
                height_m,
                oct_normals,
                indices,
                min_height: h.min_height,
                max_height: h.max_height,
            });
        }

        drop(hdr_view);
        drop(vrt_view);
        drop(tri_view);
        results
    }

    // --- Standalone batch helpers (used in unit tests & ad-hoc library calls) ---

    pub fn upload_batch(
        &self,
        h_halo_flat: &[f32],
        e_res_flat: Option<&[f32]>,
    ) -> Result<VramTileBatch> {
        if h_halo_flat.is_empty() || !h_halo_flat.len().is_multiple_of(HALO_STRIDE) {
            return Err(anyhow!("Invalid h_halo_flat length {}", h_halo_flat.len()));
        }
        let count = h_halo_flat.len() / HALO_STRIDE;

        let h_halo_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("vram_h_halo_batch"),
                contents: bytemuck::cast_slice(h_halo_flat),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            });

        let zeros;
        let e_slice = match e_res_flat {
            Some(s) => s,
            None => {
                zeros = vec![0.0_f32; count * TILE_VERTICES_MAX];
                &zeros
            }
        };

        let e_res_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("vram_e_res_batch"),
                contents: bytemuck::cast_slice(e_slice),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            });

        Ok(VramTileBatch {
            count,
            h_halo_buf,
            e_res_buf,
        })
    }

    pub fn reduce_batch_vram(
        &self,
        children: &VramTileBatch,
        jobs: &[GpuReduceJob],
    ) -> Result<VramTileBatch> {
        let parent_count = jobs.len();
        let jobs_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("reduce_jobs_buf"),
                contents: bytemuck::cast_slice(jobs),
                usage: wgpu::BufferUsages::STORAGE,
            });
        let parent_h_halo = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("parent_h_halo_buf"),
            size: (parent_count * HALO_STRIDE * std::mem::size_of::<f32>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let parent_e_res = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("parent_e_res_buf"),
            size: (parent_count * TILE_VERTICES_MAX * std::mem::size_of::<f32>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("reduce_bg"),
            layout: &self.reduce_pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: children.h_halo_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: children.e_res_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: jobs_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: parent_h_halo.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: parent_e_res.as_entire_binding(),
                },
            ],
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pyramid_reduce_pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.reduce_pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(parent_count as u32, 1, 1);
        }
        self.queue.submit(std::iter::once(encoder.finish()));

        Ok(VramTileBatch {
            count: parent_count,
            h_halo_buf: parent_h_halo,
            e_res_buf: parent_e_res,
        })
    }

    pub fn extract_batch_vram(
        &self,
        batch: &VramTileBatch,
        params: &[GpuTileParams],
    ) -> Result<Vec<ExtractedTileMesh>> {
        let mut pool = self.create_pool(batch.count);
        let (h, e) = self.download_batch_vram(batch)?;
        self.pool_upload(&mut pool, &h, Some(&e))?;
        self.pool_extract(&pool, params)
    }

    pub fn download_batch_vram(&self, batch: &VramTileBatch) -> Result<(Vec<f32>, Vec<f32>)> {
        let h_bytes = (batch.count * HALO_STRIDE * std::mem::size_of::<f32>()) as u64;
        let e_bytes = (batch.count * TILE_VERTICES_MAX * std::mem::size_of::<f32>()) as u64;

        let stg_h = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dl_h"),
            size: h_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let stg_e = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dl_e"),
            size: e_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&batch.h_halo_buf, 0, &stg_h, 0, h_bytes);
        enc.copy_buffer_to_buffer(&batch.e_res_buf, 0, &stg_e, 0, e_bytes);
        self.queue.submit(std::iter::once(enc.finish()));

        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        stg_h.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx1.send(r);
        });
        stg_e.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx2.send(r);
        });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        rx1.recv()??;
        rx2.recv()??;

        let h_vec = bytemuck::cast_slice(
            &stg_h
                .slice(..)
                .get_mapped_range()
                .map_err(|e| anyhow!("Failed to map reduced height staging buffer: {e}"))?,
        )
        .to_vec();
        let e_vec = bytemuck::cast_slice(
            &stg_e
                .slice(..)
                .get_mapped_range()
                .map_err(|e| anyhow!("Failed to map reduced error staging buffer: {e}"))?,
        )
        .to_vec();
        stg_h.unmap();
        stg_e.unmap();
        Ok((h_vec, e_vec))
    }
}
