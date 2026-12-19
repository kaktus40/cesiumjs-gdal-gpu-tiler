//! Streaming constant-memory Morton (Z-order) bottom-up pyramid builder.
//!
//! Features:
//! - Persistent zero-reallocation `GpuBatchPool` (~154 MiB VRAM for 16×16 super-tiles).
//! - Parallel GDAL super-tile reader pool with strict Morton reordering (leaves spare CPU/SSD
//!   headroom via `--workers`, `--gdal-readers`, `--low-priority`, and `--gpu-yield-ms`).
//! - Dual `TileSink` output: directory (`--format dir`) or ACID SQLite/MBTiles (`--format sqlite`).
//! - Exact run-length `available` rectangles in `layer.json` (zero 404 requests over oceans).
//! - Clean `Ctrl-C` cancellation + `< 500 KiB` Morton FIFO checkpointing (`.tin_checkpoint.bin`)
//!   for instant zero-recomputation `--resume`.

use crate::checkpoint::{CheckpointPayload, CheckpointSlot, PyramidCheckpoint};
use crate::flatten_poly::{FlattenDatum, SpatialFlattenIndex};
use crate::gdal_io::{DemMetadata, MultiZoneDemReader, SuperTileGrid, VerticalDatumMode};
use crate::geoid::GeoidModel;
use crate::gpu::{GpuBatchPool, GpuContext, GpuReduceJob, GpuTileParams, HALO_STRIDE};
use crate::gzip_fast::DEFAULT_GZIP_LEVEL;
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::quantized_mesh::{encode_quantized_mesh_with_level, LayerJson, WatermaskPayload};
use crate::rtin_cpu::{
    compute_forced_mask_cpu, pyramid_reduce_cpu, rtin_extract_cpu, rtin_propagate_cpu, ErrorMode,
    ExtractedTileMesh, RtinConfig,
};
use crate::storage::{AvailableTracker, DirectorySink, OutputFormat, SqliteSink, TileSink};
use crate::terrain_glb::{
    build_terrain_tileset_json, encode_terrain_glb_with_options, TerrainTileFormat,
    TerrainTileNodeMeta,
};
use crate::tiling::{
    compute_max_zoom, tiles_for_bounds, GeoBounds, TileCoord, TileRange, TILE_VERTICES_MAX,
};
use crate::vrt::{prepare_systematic_vrt, PreparedVrt};
use crate::watermask_vec::{merge_watermasks, SpatialWaterIndex};
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHECKPOINT_INTERVAL_SUPERTILES: usize = 512;
const CHECKPOINT_INTERVAL_SECS: u64 = 15;

/// Full configuration for building a CesiumJS `quantized-mesh-1.0` terrain pyramid via [`build_pyramid`].
#[derive(Debug, Clone)]
pub struct PyramidConfig {
    /// One or more input paths (files and/or directories scanned recursively into a systematic VRT).
    pub inputs: Vec<PathBuf>,
    /// Systematically build a unified GDAL VRT (default: `true`).
    pub auto_vrt: bool,
    /// Output directory (for `--format dir`) or `.sqlite`/`.mbtiles` file path (for `--format sqlite`).
    pub output_dir: PathBuf,
    /// Output storage container (`OutputFormat::Dir` or `OutputFormat::Sqlite`).
    pub output_format: OutputFormat,
    /// Output tile representation (`QuantizedMesh` `.terrain` or `Tiles3d11` `.glb` + `tileset.json`).
    pub terrain_format: TerrainTileFormat,
    /// Emit `3DTILES_implicit_tiling` (`.subtree`) when `terrain_format == Tiles3d11` and `output_format == Dir` (default: `false`).
    pub implicit_tiling: bool,
    /// Optional CRS override (e.g. `"EPSG:2154"`) for rasters without embedded SRS.
    pub source_srs: Option<String>,
    /// Coarsest TMS zoom level generated (default `0`, required for CesiumJS globe roots).
    pub min_zoom: u8,
    /// Finest TMS zoom level (`None` computes automatically from source DEM resolution).
    pub max_zoom: Option<u8>,
    /// Maximum vertical geometric error in meters at `z_max` (doubles at every coarser level).
    pub max_error_base: f32,
    /// RTIN error propagation rule (`ErrorMode::Max` Martini or `ErrorMode::Strict` Evans bound).
    pub error_mode: ErrorMode,
    /// Optional 2nd-order absolute curvature threshold in meters (`<= 0.0` disables).
    pub feature_d2_abs: f32,
    /// Optional 2nd-order slope breakline threshold in m/m (`<= 0.0` disables; guarded by `0.5 * max_error`).
    pub feature_d2_slope: f32,
    /// Lock all 256 perimeter vertices per tile (`false` enables 1D adaptive borders, 3x–5x smaller).
    pub force_borders: bool,
    /// Vertical datum conversion policy (`VerticalDatumMode::Wgs84` or `Preserve`).
    pub vertical_datum: VerticalDatumMode,
    /// Optional explicit geoid raster file or directory (`RAF20.tif`, `us_nga_egm08_25.tif`, etc.).
    pub geoid_grid: Option<PathBuf>,
    /// Constant vertical offset in meters added to every vertex height.
    pub vertical_shift: f64,
    /// Fallback elevation value (m) used to pad NoData pixels inside partial edge tiles.
    pub nodata_fill: f32,
    /// Embed Cesium Extension 1 (`octvertexnormals`) for realistic solar lighting.
    pub include_normals: bool,
    /// Optional elevation threshold (m) to emit Cesium Extension 2 (`watermask`).
    pub watermask_below: Option<f32>,
    /// Optional OGR vector water polygon layer (`.parquet`, `.fgb`, `.gpkg`, `.shp`) such as
    /// OSM Water, Overture Base/Water, or national hydrography for lakes & rivers watermask.
    pub watermask_vector: Option<PathBuf>,
    /// Optional OGR 3D polygon dataset (`.geojson`, `.gpkg`, `.fgb`, `.shp`) used to flatten or
    /// grade terrain elevations before RTIN tessellation (supports multiple zones).
    pub flatten_polygon: Option<PathBuf>,
    /// Optional single inline 3D flattening zone in EPSG:4326 (`"west,south,east,north,z"`,
    /// `"lon1 lat1 z1, lon2 lat2 z2, ..."`, or WKT `"POLYGON Z ((...))"`).
    pub flatten_zone: Option<String>,
    /// Smooth cosine transition width in meters outside flattening edges (`0.0` = sharp).
    pub flatten_blend_m: f64,
    /// Vertical datum of flattening `Z` coordinates (`Wgs84` ellipsoidal or `Ortho`).
    pub flatten_datum: FlattenDatum,
    /// Optional Cesium `metadataAvailability` cadence (e.g. `Some(10)` embeds Extension 4
    /// subtree availability JSON into every tile at `z % 10 == 0` and keeps `layer.json` tiny).
    pub metadata_availability: Option<u8>,
    /// Compress `.terrain` tiles with gzip (recommended for CesiumJS).
    pub gzip: bool,
    /// Gzip compression level (`1..=12` for `libdeflate`, `1..=9` for `flate2`; default `6`, `9` for max compactness).
    pub gzip_level: i32,
    /// Maximum tiles per GPU batch (`64` => 8×8 super-tiles, `256` => 16×16 super-tiles).
    pub batch_size: usize,
    /// Rayon encoding worker threads (`None` => `max(1, cpu_count - 2)` to keep desktop responsive).
    pub workers: Option<usize>,
    /// Parallel GDAL super-tile reader threads (`None` => `clamp(workers/2, 1, 4)`).
    pub gdal_readers: Option<usize>,
    /// Lower OS CPU & disk I/O priority so interactive workstation apps remain snappy.
    pub low_priority: bool,
    /// Optional pause in milliseconds between super-tiles to keep laptop thermals/GPU quiet.
    pub gpu_yield_ms: u64,
    /// Run the bit-exact CPU reference RTIN engine instead of `wgpu` GPU shaders.
    pub cpu_only: bool,
    /// Optional case-insensitive substring selecting a specific `wgpu` GPU adapter.
    pub gpu_adapter: Option<String>,
    /// Resume an interrupted build from `.tin_checkpoint.bin` with zero recomputation.
    pub resume: bool,
    /// Shared flag set by a `Ctrl-C` handler to trigger a clean checkpointed stop.
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl Default for PyramidConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            auto_vrt: true,
            output_dir: PathBuf::from("./tiles"),
            output_format: OutputFormat::Dir,
            terrain_format: TerrainTileFormat::QuantizedMesh,
            implicit_tiling: false,
            source_srs: None,
            min_zoom: 0,
            max_zoom: None,
            max_error_base: 1.0,
            error_mode: ErrorMode::Max,
            feature_d2_abs: 0.0,
            feature_d2_slope: 0.0,
            force_borders: true,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
            nodata_fill: 0.0,
            include_normals: true,
            watermask_below: None,
            watermask_vector: None,
            flatten_polygon: None,
            flatten_zone: None,
            flatten_blend_m: 0.0,
            flatten_datum: FlattenDatum::Wgs84,
            metadata_availability: None,
            gzip: true,
            gzip_level: DEFAULT_GZIP_LEVEL,
            batch_size: 256,
            workers: None,
            gdal_readers: None,
            low_priority: false,
            gpu_yield_ms: 0,
            cpu_only: false,
            gpu_adapter: None,
            resume: false,
            cancel_flag: None,
        }
    }
}

/// Aggregated mesh & storage metrics for a single TMS zoom level.
#[derive(Debug, Clone)]
pub struct LevelStats {
    /// TMS zoom level (`0..=max_zoom`).
    pub zoom: u8,
    /// Number of tiles written at this zoom level.
    pub tiles_written: u64,
    /// Total compact vertices across all tiles at this zoom level.
    pub total_vertices: u64,
    /// Total triangles across all tiles at this zoom level.
    pub total_triangles: u64,
    /// Total encoded (usually gzipped) payload bytes written at this zoom level.
    pub total_bytes: u64,
    /// Geometric vertical error threshold (meters) applied at this zoom level.
    pub error_threshold: f32,
}

/// Summary statistics returned by [`build_pyramid`] upon completion or clean interruption.
#[derive(Debug, Clone)]
pub struct PyramidStats {
    /// Coarsest zoom level generated.
    pub min_zoom: u8,
    /// Finest zoom level generated.
    pub max_zoom: u8,
    /// Overall geographic bounds (`EPSG:4326`) of the input dataset.
    pub bounds: GeoBounds,
    /// Human-readable compute backend description (e.g. `wgpu (RTX 5060 / Vulkan)` or CPU).
    pub backend: String,
    /// Active WGS84 geoid undulation model summary, if vertical conversion was enabled.
    pub geoid_info: Option<String>,
    /// Active Cesium Extension 4 `metadataAvailability` cadence, if enabled.
    pub metadata_availability: Option<u8>,
    /// Wall-clock duration of this build run in seconds.
    pub elapsed_secs: f64,
    /// Peak Morton FIFO occupancy (waiting parent slots in RAM).
    pub peak_fifo_tiles: usize,
    /// `true` if the build stopped cleanly via `cancel_flag` (`Ctrl-C`) and saved a checkpoint.
    pub interrupted: bool,
    /// Number of Morton super-tiles completed so far.
    pub completed_supertiles: usize,
    /// Total Morton super-tiles scheduled for this pyramid.
    pub total_supertiles: usize,
    /// Details of the prepared GDAL VRT.
    pub vrt: PreparedVrt,
    /// Per-level statistics ordered from `max_zoom` down to `min_zoom`.
    pub levels: Vec<LevelStats>,
}

/// Lower OS CPU priority (`nice +15`) and Linux best-effort/idle I/O priority (`ioprio_set`)
/// so the workstation stays completely responsive during multi-hour 1 m runs.
pub fn apply_low_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 15);
        // IOPRIO_CLASS_IDLE = 3, IOPRIO_WHO_PROCESS = 1 (pid 0 = calling process/thread)
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3;
        const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
        let ioprio = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
        let _ = libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, ioprio);
    }
}

/// 2D Morton code (Z-order curve) interleaving bits of `x` and `y`.
#[inline]
pub fn morton2d(x: u32, y: u32) -> u64 {
    fn split_by_1(v: u32) -> u64 {
        let mut x = v as u64;
        x = (x | (x << 16)) & 0x0000_FFFF_0000_FFFF;
        x = (x | (x << 8)) & 0x00FF_00FF_00FF_00FF;
        x = (x | (x << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
        x = (x | (x << 2)) & 0x3333_3333_3333_3333;
        x = (x | (x << 1)) & 0x5555_5555_5555_5555;
        x
    }
    split_by_1(x) | (split_by_1(y) << 1)
}

struct LevelAccumulator {
    stats: LevelStats,
    available: AvailableTracker,
    tiles3d_nodes: Vec<TerrainTileNodeMeta>,
}

impl LevelAccumulator {
    fn new(zoom: u8, error_threshold: f32) -> Self {
        Self {
            stats: LevelStats {
                zoom,
                tiles_written: 0,
                total_vertices: 0,
                total_triangles: 0,
                total_bytes: 0,
                error_threshold,
            },
            available: AvailableTracker::default(),
            tiles3d_nodes: Vec::new(),
        }
    }

    fn record(&mut self, coord: TileCoord, verts: u64, tris: u64, bytes: u64) {
        self.stats.tiles_written += 1;
        self.stats.total_vertices += verts;
        self.stats.total_triangles += tris;
        self.stats.total_bytes += bytes;
        self.available.insert(coord.x, coord.y);
    }

    fn record_3dtiles_node(&mut self, coord: TileCoord, min_h: f32, max_h: f32) {
        let bounds = coord.bounds();
        let (clon, clat) = bounds.center();
        let mean_h = 0.5 * (min_h as f64 + max_h as f64);
        self.tiles3d_nodes.push(TerrainTileNodeMeta {
            coord,
            bounds,
            min_h,
            max_h,
            geometric_error: self.stats.error_threshold as f64,
            center_lon: clon,
            center_lat: clat,
            center_ecef: crate::ellipsoid::geodetic_to_ecef(clon, clat, mean_h),
        });
    }
}

fn build_metadata_json(
    coord: TileCoord,
    z_max: u8,
    metadata_availability: Option<u8>,
    accumulators: &[LevelAccumulator],
) -> Option<String> {
    let m = metadata_availability?;
    if m == 0 || !coord.z.is_multiple_of(m) || coord.z >= z_max {
        return None;
    }
    let end_z = coord.z.saturating_add(m).min(z_max);
    let mut sub_avail: Vec<Vec<TileRange>> = Vec::with_capacity((end_z - coord.z) as usize);
    for child_z in (coord.z + 1)..=end_z {
        let shift = (child_z - coord.z) as u32;
        let min_x = ((coord.x as u64) << shift).min(u32::MAX as u64) as u32;
        let max_x = ((((coord.x as u64) + 1) << shift) - 1).min(u32::MAX as u64) as u32;
        let min_y = ((coord.y as u64) << shift).min(u32::MAX as u64) as u32;
        let max_y = ((((coord.y as u64) + 1) << shift) - 1).min(u32::MAX as u64) as u32;
        sub_avail.push(
            accumulators[child_z as usize]
                .available
                .to_ranges_clipped(min_x, min_y, max_x, max_y),
        );
    }
    #[derive(serde::Serialize)]
    struct MetaPayload<'a> {
        available: &'a [Vec<TileRange>],
    }
    serde_json::to_string(&MetaPayload {
        available: &sub_avail,
    })
    .ok()
}

struct Engine {
    gpu: Option<(GpuContext, GpuBatchPool)>,
    rayon_pool: rayon::ThreadPool,
}

impl Engine {
    fn new(
        cfg: &PyramidConfig,
        pool_capacity: usize,
        worker_threads: usize,
    ) -> Result<(Self, String)> {
        let rayon_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_threads)
            .build()?;

        if cfg.cpu_only {
            Ok((
                Self {
                    gpu: None,
                    rayon_pool,
                },
                format!("CPU reference (Rayon, {worker_threads} threads)"),
            ))
        } else {
            let ctx = GpuContext::new(cfg.gpu_adapter.as_deref())?;
            let name = format!(
                "wgpu ({} / {:?})",
                ctx.adapter_info.name, ctx.adapter_info.backend
            );
            let pool = ctx.create_pool(pool_capacity);
            Ok((
                Self {
                    gpu: Some((ctx, pool)),
                    rayon_pool,
                },
                name,
            ))
        }
    }

    fn make_rtin_cfg(cfg: &PyramidConfig, z_max: u8, z: u8) -> RtinConfig {
        let scale = (1u64 << (z_max - z) as u64) as f32;
        RtinConfig {
            max_error: cfg.max_error_base * scale,
            error_mode: cfg.error_mode,
            feature_d2_abs: cfg.feature_d2_abs * scale,
            feature_d2_slope: cfg.feature_d2_slope,
            // Always force perimeter tessellation on low zoom levels (z <= 5) so curved
            // Earth hemispheres/continents never degenerate into flat underground pole chords!
            force_borders: cfg.force_borders || z <= 5,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_and_write_batch(
        &self,
        cfg: &PyramidConfig,
        z: u8,
        z_max: u8,
        eff_meta_avail: Option<u8>,
        geoid_model: Option<&GeoidModel>,
        water_index: Option<&SpatialWaterIndex>,
        coords: &[TileCoord],
        valid_flags: &[bool],
        meshes: &[ExtractedTileMesh],
        h_halos_for_watermask: Option<&[f32]>,
        sink: &mut dyn TileSink,
        accumulators: &mut [LevelAccumulator],
    ) -> Result<()> {
        let indices_to_write: Vec<usize> = (0..coords.len()).filter(|&i| valid_flags[i]).collect();
        if indices_to_write.is_empty() {
            return Ok(());
        }

        // Precompute Extension 4 metadata JSON for tiles at `z % metadataAvailability == 0`
        // (all descendant levels > z are already recorded in `accumulators`!).
        let emit_meta = eff_meta_avail.is_some_and(|m| m > 0 && z.is_multiple_of(m) && z < z_max);
        let meta_jsons: Vec<Option<String>> = if emit_meta {
            indices_to_write
                .iter()
                .map(|&i| build_metadata_json(coords[i], z_max, eff_meta_avail, accumulators))
                .collect()
        } else {
            Vec::new()
        };

        // Parallel encoding + libdeflate gzip on bounded Rayon pool (leaves spare CPU cores for the user!)
        type EncodedTileItem = (TileCoord, Vec<u8>, u64, u64, f32, f32);
        let encoded_batch: Result<Vec<EncodedTileItem>> = self.rayon_pool.install(|| {
            indices_to_write
                .par_iter()
                .enumerate()
                .map(|(pos, &i)| -> Result<EncodedTileItem> {
                    let coord = coords[i];
                    let bounds = coord.bounds();
                    let wm_elev = match (cfg.watermask_below, h_halos_for_watermask) {
                        (Some(thresh), Some(h_all)) => {
                            // Threshold is expressed in source orthometric meters (e.g. 0 m MSL);
                            // shift by local geoid undulation when heights were converted to WGS84.
                            let eff_thresh = thresh
                                + geoid_model.map_or(0.0, |g| {
                                    let (lon, lat) = bounds.center();
                                    g.undulation_m(lon, lat) as f32
                                })
                                + cfg.vertical_shift as f32;
                            Some(WatermaskPayload::from_height_halo(
                                &h_all[i * HALO_STRIDE..(i + 1) * HALO_STRIDE],
                                eff_thresh,
                            ))
                        }
                        _ => None,
                    };
                    let wm_vec = water_index.map(|idx| idx.rasterize_tile(&bounds));
                    let wm = match (wm_elev, wm_vec) {
                        (Some(a), Some(b)) => Some(merge_watermasks(a, b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    let meta_ref = if emit_meta {
                        meta_jsons[pos].as_deref()
                    } else {
                        None
                    };
                    let encoded = match cfg.terrain_format {
                        TerrainTileFormat::QuantizedMesh => encode_quantized_mesh_with_level(
                            &meshes[i],
                            &bounds,
                            cfg.include_normals,
                            wm.as_ref(),
                            meta_ref,
                            cfg.gzip,
                            cfg.gzip_level,
                        )?,
                        TerrainTileFormat::Tiles3d11 => encode_terrain_glb_with_options(
                            &meshes[i],
                            &bounds,
                            cfg.include_normals,
                            cfg.implicit_tiling && cfg.output_format == OutputFormat::Dir,
                            cfg.gzip,
                            cfg.gzip_level,
                        )?,
                        TerrainTileFormat::TerrainRgb | TerrainTileFormat::Terrarium => {
                            unreachable!("dispatched in build_pyramid")
                        }
                    };
                    Ok((
                        coord,
                        encoded,
                        meshes[i].u.len() as u64,
                        (meshes[i].indices.len() / 3) as u64,
                        meshes[i].min_height,
                        meshes[i].max_height,
                    ))
                })
                .collect()
        });

        let encoded_batch = encoded_batch?;
        let mut to_sink = Vec::with_capacity(encoded_batch.len());
        let acc = &mut accumulators[z as usize];
        for (coord, data, v, t, min_h, max_h) in encoded_batch {
            let b = data.len() as u64;
            acc.record(coord, v, t, b);
            if cfg.terrain_format == TerrainTileFormat::Tiles3d11 {
                acc.record_3dtiles_node(coord, min_h, max_h);
            }
            to_sink.push((coord, data));
        }
        sink.write_batch(to_sink)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn process_supertile(
        &mut self,
        cfg: &PyramidConfig,
        z_max: u8,
        st_depth: usize,
        eff_meta_avail: Option<u8>,
        geoid_model: Option<&GeoidModel>,
        water_index: Option<&SpatialWaterIndex>,
        st_coord: TileCoord,
        grid: &SuperTileGrid,
        need_root_payload: bool,
        sink: &mut dyn TileSink,
        accumulators: &mut [LevelAccumulator],
    ) -> Result<Option<CheckpointPayload>> {
        let side = 1usize << st_depth;
        let base_x0 = st_coord.x << st_depth;
        let base_y0 = st_coord.y << st_depth;
        let n_base = side * side;

        let mut base_coords = Vec::with_capacity(n_base);
        let mut base_valid = Vec::with_capacity(n_base);
        let mut cur_h_flat = Vec::with_capacity(n_base * HALO_STRIDE);

        let mut any_valid_base = false;
        for ty in 0..side {
            for tx in 0..side {
                base_coords.push(TileCoord::new(
                    z_max,
                    base_x0 + tx as u32,
                    base_y0 + ty as u32,
                ));
                if let Some(sub) = grid.extract_subtile(tx, ty) {
                    base_valid.push(true);
                    cur_h_flat.extend_from_slice(&sub);
                    any_valid_base = true;
                } else {
                    base_valid.push(false);
                    cur_h_flat.extend(std::iter::repeat_n(cfg.nodata_fill, HALO_STRIDE));
                }
            }
        }

        if !any_valid_base {
            return Ok(None);
        }

        if self.gpu.is_some() {
            // Precompute metadata for every level inside this super-tile (<50 µs on CPU)
            // so we can pipeline GPU level N+1 while CPU encodes level N in parallel!
            let mut level_coords: Vec<Vec<TileCoord>> = Vec::with_capacity(st_depth + 1);
            let mut level_valid: Vec<Vec<bool>> = Vec::with_capacity(st_depth + 1);
            let mut level_params: Vec<Vec<GpuTileParams>> = Vec::with_capacity(st_depth + 1);
            let mut level_jobs: Vec<Vec<GpuReduceJob>> = Vec::with_capacity(st_depth);

            level_coords.push(base_coords);
            level_valid.push(base_valid);
            let mut cur_side = side;
            for level in 0..=st_depth {
                let z = z_max - level as u8;
                let rtin_cfg = Self::make_rtin_cfg(cfg, z_max, z);
                let params: Vec<GpuTileParams> = level_coords[level]
                    .iter()
                    .map(|c| GpuTileParams::from_tile(&c.bounds(), &rtin_cfg))
                    .collect();
                level_params.push(params);

                if level < st_depth {
                    let next_side = cur_side / 2;
                    let mut jobs = Vec::with_capacity(next_side * next_side);
                    let mut next_coords = Vec::with_capacity(next_side * next_side);
                    let mut next_valid = Vec::with_capacity(next_side * next_side);
                    for py in 0..next_side {
                        for px in 0..next_side {
                            let sw = (2 * py) * cur_side + (2 * px);
                            let se = sw + 1;
                            let nw = (2 * py + 1) * cur_side + (2 * px);
                            let ne = nw + 1;
                            jobs.push(GpuReduceJob {
                                sw_idx: sw as u32,
                                se_idx: se as u32,
                                nw_idx: nw as u32,
                                ne_idx: ne as u32,
                            });
                            next_coords.push(level_coords[level][sw].parent().unwrap());
                            next_valid.push(
                                level_valid[level][sw]
                                    || level_valid[level][se]
                                    || level_valid[level][nw]
                                    || level_valid[level][ne],
                            );
                        }
                    }
                    level_jobs.push(jobs);
                    level_coords.push(next_coords);
                    level_valid.push(next_valid);
                    cur_side = next_side;
                }
            }

            let need_wm = cfg.watermask_below.is_some();
            if let Some((ref ctx, ref mut pool)) = self.gpu {
                ctx.pool_upload(pool, &cur_h_flat, None)?;
            }
            let mut wm_h_opt: Option<Vec<f32>> = if need_wm {
                Some(cur_h_flat)
            } else {
                drop(cur_h_flat);
                None
            };

            // Kick off Level 0 asynchronously (+ immediate VRAM reduce to Level 1 when no watermask readback needed)
            let mut pending = if let Some((ref ctx, ref mut pool)) = self.gpu {
                let p = ctx.pool_extract_submit(pool, 0, &level_params[0])?;
                if !need_wm && st_depth > 0 {
                    ctx.pool_reduce_in_vram(pool, &level_jobs[0])?;
                }
                Some(p)
            } else {
                unreachable!()
            };

            for level in 0..=st_depth {
                let z = z_max - level as u8;
                let meshes = if let Some((ref ctx, ref mut pool)) = self.gpu {
                    let m = ctx.pool_extract_collect(pool, pending.take().unwrap())?;
                    if need_wm && level > 0 {
                        let (h_dl, _) = ctx.pool_download_active(pool)?;
                        wm_h_opt = Some(h_dl);
                    }
                    if need_wm && level < st_depth {
                        ctx.pool_reduce_in_vram(pool, &level_jobs[level])?;
                    }
                    // Ping-pong overlap: launch GPU level+1 (and reduce level+2) BEFORE CPU encodes level!
                    if level < st_depth {
                        let next_out_set = (level + 1) % 2;
                        pending = Some(ctx.pool_extract_submit(
                            pool,
                            next_out_set,
                            &level_params[level + 1],
                        )?);
                        if !need_wm && level + 1 < st_depth {
                            ctx.pool_reduce_in_vram(pool, &level_jobs[level + 1])?;
                        }
                    }
                    m
                } else {
                    unreachable!()
                };

                // Runs on CPU (Rayon + libdeflate + SQLite) in parallel with GPU crunching level+1!
                self.encode_and_write_batch(
                    cfg,
                    z,
                    z_max,
                    eff_meta_avail,
                    geoid_model,
                    water_index,
                    &level_coords[level],
                    &level_valid[level],
                    &meshes,
                    wm_h_opt.as_deref(),
                    sink,
                    accumulators,
                )?;
            }

            if need_root_payload {
                if let Some((ref ctx, ref pool)) = self.gpu {
                    let (h_root, e_root) = ctx.pool_download_active(pool)?;
                    Ok(Some(CheckpointPayload {
                        h_halo: h_root,
                        e_res: e_root,
                    }))
                } else {
                    unreachable!()
                }
            } else {
                Ok(None)
            }
        } else {
            let mut cur_coords = base_coords;
            let mut cur_valid = base_valid;
            let mut cur_e_flat = vec![0.0_f32; n_base * TILE_VERTICES_MAX];
            let mut cur_side = side;

            for level in 0..=st_depth {
                let z = z_max - level as u8;
                let rtin_cfg = Self::make_rtin_cfg(cfg, z_max, z);

                let meshes: Vec<ExtractedTileMesh> = self.rayon_pool.install(|| {
                    cur_coords
                        .par_iter()
                        .enumerate()
                        .map(|(i, coord)| {
                            let h = &cur_h_flat[i * HALO_STRIDE..(i + 1) * HALO_STRIDE];
                            let e_res =
                                &cur_e_flat[i * TILE_VERTICES_MAX..(i + 1) * TILE_VERTICES_MAX];
                            let bounds = coord.bounds();
                            let (dx_m, dy_m) = bounds.sample_spacing_meters();
                            let forced = compute_forced_mask_cpu(h, dx_m, dy_m, &rtin_cfg);
                            let errs = rtin_propagate_cpu(h, e_res, &forced, rtin_cfg.error_mode);
                            rtin_extract_cpu(h, &errs, &bounds, rtin_cfg.max_error)
                        })
                        .collect()
                });

                self.encode_and_write_batch(
                    cfg,
                    z,
                    z_max,
                    eff_meta_avail,
                    geoid_model,
                    water_index,
                    &cur_coords,
                    &cur_valid,
                    &meshes,
                    cfg.watermask_below.map(|_| cur_h_flat.as_slice()),
                    sink,
                    accumulators,
                )?;

                if level < st_depth {
                    let next_side = cur_side / 2;
                    let mut next_coords = Vec::with_capacity(next_side * next_side);
                    let mut next_valid = Vec::with_capacity(next_side * next_side);
                    let mut jobs = Vec::with_capacity(next_side * next_side);

                    for py in 0..next_side {
                        for px in 0..next_side {
                            let sw = (2 * py) * cur_side + (2 * px);
                            let se = sw + 1;
                            let nw = (2 * py + 1) * cur_side + (2 * px);
                            let ne = nw + 1;
                            jobs.push((sw, se, nw, ne));
                            next_coords.push(cur_coords[sw].parent().unwrap());
                            next_valid.push(
                                cur_valid[sw] || cur_valid[se] || cur_valid[nw] || cur_valid[ne],
                            );
                        }
                    }

                    let reduced: Vec<(Vec<f32>, Vec<f32>)> = self.rayon_pool.install(|| {
                        jobs.par_iter()
                            .map(|&(sw, se, nw, ne)| {
                                let hs = [
                                    &cur_h_flat[sw * HALO_STRIDE..(sw + 1) * HALO_STRIDE],
                                    &cur_h_flat[se * HALO_STRIDE..(se + 1) * HALO_STRIDE],
                                    &cur_h_flat[nw * HALO_STRIDE..(nw + 1) * HALO_STRIDE],
                                    &cur_h_flat[ne * HALO_STRIDE..(ne + 1) * HALO_STRIDE],
                                ];
                                let es = [
                                    &cur_e_flat
                                        [sw * TILE_VERTICES_MAX..(sw + 1) * TILE_VERTICES_MAX],
                                    &cur_e_flat
                                        [se * TILE_VERTICES_MAX..(se + 1) * TILE_VERTICES_MAX],
                                    &cur_e_flat
                                        [nw * TILE_VERTICES_MAX..(nw + 1) * TILE_VERTICES_MAX],
                                    &cur_e_flat
                                        [ne * TILE_VERTICES_MAX..(ne + 1) * TILE_VERTICES_MAX],
                                ];
                                pyramid_reduce_cpu(&hs, &es)
                            })
                            .collect()
                    });

                    cur_h_flat.clear();
                    cur_e_flat.clear();
                    for (ph, pe) in reduced {
                        cur_h_flat.extend_from_slice(&ph);
                        cur_e_flat.extend_from_slice(&pe);
                    }
                    cur_side = next_side;
                    cur_coords = next_coords;
                    cur_valid = next_valid;
                }
            }

            if need_root_payload {
                Ok(Some(CheckpointPayload {
                    h_halo: cur_h_flat,
                    e_res: cur_e_flat,
                }))
            } else {
                Ok(None)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reduce_and_emit_single_parent(
        &mut self,
        cfg: &PyramidConfig,
        z_max: u8,
        eff_meta_avail: Option<u8>,
        geoid_model: Option<&GeoidModel>,
        water_index: Option<&SpatialWaterIndex>,
        parent_coord: TileCoord,
        quads: [Option<CheckpointPayload>; 4],
        sink: &mut dyn TileSink,
        accumulators: &mut [LevelAccumulator],
    ) -> Result<Option<CheckpointPayload>> {
        if quads.iter().all(|q| q.is_none()) {
            return Ok(None);
        }

        let mut h4 = Vec::with_capacity(4 * HALO_STRIDE);
        let mut e4 = Vec::with_capacity(4 * TILE_VERTICES_MAX);
        for q in quads {
            match q {
                Some(p) => {
                    h4.extend_from_slice(&p.h_halo);
                    e4.extend_from_slice(&p.e_res);
                }
                None => {
                    h4.extend(std::iter::repeat_n(cfg.nodata_fill, HALO_STRIDE));
                    e4.extend(std::iter::repeat_n(0.0_f32, TILE_VERTICES_MAX));
                }
            }
        }

        let rtin_cfg = Self::make_rtin_cfg(cfg, z_max, parent_coord.z);
        let (mesh, parent_payload) = if let Some((ref ctx, ref mut pool)) = self.gpu {
            ctx.pool_upload(pool, &h4, Some(&e4))?;
            ctx.pool_reduce_in_vram(
                pool,
                &[GpuReduceJob {
                    sw_idx: 0,
                    se_idx: 1,
                    nw_idx: 2,
                    ne_idx: 3,
                }],
            )?;
            let params = [GpuTileParams::from_tile(&parent_coord.bounds(), &rtin_cfg)];
            let mut meshes = ctx.pool_extract(pool, &params)?;
            let (ph, pe) = ctx.pool_download_active(pool)?;
            (
                meshes.pop().unwrap(),
                CheckpointPayload {
                    h_halo: ph,
                    e_res: pe,
                },
            )
        } else {
            let hs = [
                &h4[0..HALO_STRIDE],
                &h4[HALO_STRIDE..2 * HALO_STRIDE],
                &h4[2 * HALO_STRIDE..3 * HALO_STRIDE],
                &h4[3 * HALO_STRIDE..4 * HALO_STRIDE],
            ];
            let es = [
                &e4[0..TILE_VERTICES_MAX],
                &e4[TILE_VERTICES_MAX..2 * TILE_VERTICES_MAX],
                &e4[2 * TILE_VERTICES_MAX..3 * TILE_VERTICES_MAX],
                &e4[3 * TILE_VERTICES_MAX..4 * TILE_VERTICES_MAX],
            ];
            let (ph, pe) = pyramid_reduce_cpu(&hs, &es);
            let bounds = parent_coord.bounds();
            let (dx_m, dy_m) = bounds.sample_spacing_meters();
            let forced = compute_forced_mask_cpu(&ph, dx_m, dy_m, &rtin_cfg);
            let errs = rtin_propagate_cpu(&ph, &pe, &forced, rtin_cfg.error_mode);
            let mesh = rtin_extract_cpu(&ph, &errs, &bounds, rtin_cfg.max_error);
            (
                mesh,
                CheckpointPayload {
                    h_halo: ph,
                    e_res: pe,
                },
            )
        };

        let parent_bounds = parent_coord.bounds();
        let wm_elev = cfg.watermask_below.map(|t| {
            let eff_t =
                t + geoid_model.map_or(0.0, |g| {
                    let (lon, lat) = parent_bounds.center();
                    g.undulation_m(lon, lat) as f32
                }) + cfg.vertical_shift as f32;
            WatermaskPayload::from_height_halo(&parent_payload.h_halo, eff_t)
        });
        let wm_vec = water_index.map(|idx| idx.rasterize_tile(&parent_bounds));
        let wm = match (wm_elev, wm_vec) {
            (Some(a), Some(b)) => Some(merge_watermasks(a, b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let meta_json = build_metadata_json(parent_coord, z_max, eff_meta_avail, accumulators);
        let encoded = match cfg.terrain_format {
            TerrainTileFormat::QuantizedMesh => encode_quantized_mesh_with_level(
                &mesh,
                &parent_bounds,
                cfg.include_normals,
                wm.as_ref(),
                meta_json.as_deref(),
                cfg.gzip,
                cfg.gzip_level,
            )?,
            TerrainTileFormat::Tiles3d11 => encode_terrain_glb_with_options(
                &mesh,
                &parent_bounds,
                cfg.include_normals,
                cfg.implicit_tiling && cfg.output_format == OutputFormat::Dir,
                cfg.gzip,
                cfg.gzip_level,
            )?,
            TerrainTileFormat::TerrainRgb | TerrainTileFormat::Terrarium => {
                unreachable!("dispatched in build_pyramid")
            }
        };
        let bytes = encoded.len() as u64;
        let acc = &mut accumulators[parent_coord.z as usize];
        acc.record(
            parent_coord,
            mesh.u.len() as u64,
            (mesh.indices.len() / 3) as u64,
            bytes,
        );
        if cfg.terrain_format == TerrainTileFormat::Tiles3d11 {
            acc.record_3dtiles_node(parent_coord, mesh.min_height, mesh.max_height);
        }
        sink.write_batch(vec![(parent_coord, encoded)])?;

        Ok(Some(parent_payload))
    }
}

fn compute_expected_children_map(
    st_coords: &[TileCoord],
    z_st: u8,
    z_min: u8,
) -> Vec<HashMap<TileCoord, u8>> {
    let mut maps: Vec<HashMap<TileCoord, u8>> = (0..=z_st).map(|_| HashMap::new()).collect();
    if z_st <= z_min {
        return maps;
    }

    let mut cur: Vec<TileCoord> = st_coords.to_vec();
    for z in (z_min..z_st).rev() {
        let mut next_set: HashSet<TileCoord> = HashSet::new();
        for c in &cur {
            let p = c.parent().unwrap();
            *maps[z as usize].entry(p).or_insert(0) += 1;
            next_set.insert(p);
        }
        cur = next_set.into_iter().collect();
    }
    maps
}

#[allow(clippy::too_many_arguments)]
fn save_checkpoint_now(
    path: &std::path::Path,
    z_min: u8,
    z_max: u8,
    st_depth: usize,
    total_supertiles: usize,
    next_supertile_idx: usize,
    peak_fifo_tiles: usize,
    accumulators: &[LevelAccumulator],
    fifo: &[HashMap<TileCoord, CheckpointSlot>],
) -> Result<()> {
    // Borrow-free serialization via temporary snapshot
    let mut fifo_clone: Vec<HashMap<TileCoord, CheckpointSlot>> = Vec::with_capacity(fifo.len());
    for m in fifo {
        let mut nm = HashMap::with_capacity(m.len());
        for (&k, v) in m {
            let mut quads: [Option<CheckpointPayload>; 4] = [None, None, None, None];
            for i in 0..4 {
                if let Some(ref p) = v.quads[i] {
                    quads[i] = Some(CheckpointPayload {
                        h_halo: p.h_halo.clone(),
                        e_res: p.e_res.clone(),
                    });
                }
            }
            nm.insert(
                k,
                CheckpointSlot {
                    quads,
                    arrived: v.arrived,
                },
            );
        }
        fifo_clone.push(nm);
    }

    let ckpt = PyramidCheckpoint {
        z_min,
        z_max,
        st_depth: st_depth as u8,
        total_supertiles: total_supertiles as u64,
        next_supertile_idx,
        peak_fifo_tiles,
        level_stats: accumulators.iter().map(|a| a.stats.clone()).collect(),
        available: accumulators.iter().map(|a| a.available.clone()).collect(),
        fifo: fifo_clone,
    };
    ckpt.save_atomic(path)
}

/// Build a full bottom-up `quantized-mesh-1.0` pyramid in constant memory (Morton super-tile FIFO).
pub fn build_pyramid(cfg: &PyramidConfig) -> Result<PyramidStats> {
    let t0 = Instant::now();
    if cfg.low_priority {
        apply_low_priority();
    }

    // Leave 2 CPU cores free by default so the desktop/IDE stays responsive
    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let worker_threads = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let gdal_reader_threads = cfg
        .gdal_readers
        .unwrap_or_else(|| (worker_threads / 2).clamp(1, 4))
        .max(1);

    match cfg.terrain_format {
        TerrainTileFormat::TerrainRgb => {
            return crate::terrain_rgb::build_terrain_rgb_pyramid(
                cfg,
                crate::terrain_rgb::HeightmapEncoding::TerrainRgb,
            );
        }
        TerrainTileFormat::Terrarium => {
            return crate::terrain_rgb::build_terrain_rgb_pyramid(
                cfg,
                crate::terrain_rgb::HeightmapEncoding::Terrarium,
            );
        }
        TerrainTileFormat::QuantizedMesh | TerrainTileFormat::Tiles3d11 => {}
    }

    let tile_ext = match cfg.terrain_format {
        TerrainTileFormat::QuantizedMesh => "terrain",
        TerrainTileFormat::Tiles3d11 => "glb",
        TerrainTileFormat::TerrainRgb | TerrainTileFormat::Terrarium => "png",
    };
    let mut sink: Box<dyn TileSink> = match cfg.output_format {
        OutputFormat::Dir => Box::new(DirectorySink::new_with_ext(
            cfg.output_dir.clone(),
            tile_ext,
        )?),
        OutputFormat::Sqlite => Box::new(SqliteSink::open(&cfg.output_dir)?),
    };
    let work_dir = sink.work_dir();

    let (prepared_vrt, meta) = if cfg.auto_vrt {
        let vrt_dir = work_dir.join(".tin_vrt");
        let pv = prepare_systematic_vrt(&cfg.inputs, &vrt_dir, cfg.source_srs.as_deref())?;
        let m = DemMetadata::open_with_srs(&pv.vrt_path, pv.effective_srs.as_deref())?;
        (pv, m)
    } else {
        if cfg.inputs.len() != 1 || cfg.inputs[0].is_dir() {
            anyhow::bail!(
                "--no-auto-vrt requires exactly one input file (file or .vrt), got {:?}",
                cfg.inputs
            );
        }
        let path = cfg.inputs[0].clone();
        let m = DemMetadata::open_with_srs(&path, cfg.source_srs.as_deref())?;
        let pv = PreparedVrt {
            vrt_path: path,
            discovered_files: 1,
            unique_files: 1,
            srs_groups: vec![cfg.source_srs.clone().unwrap_or_else(|| {
                if m.is_epsg_4326 {
                    "EPSG:4326".to_string()
                } else {
                    "embedded".to_string()
                }
            })],
            active_bounds_4326: vec![m.bounds_4326],
            zone_vrts: vec![(cfg.inputs[0].clone(), m.bounds_4326)],
            effective_srs: cfg.source_srs.clone(),
        };
        (pv, m)
    };

    // Open lightweight metadata for each native-CRS zone so reader threads bypass
    // nested VRTWarpedDataset proxy-pool eviction in GDAL!
    let zone_metas: Vec<DemMetadata> = if prepared_vrt.zone_vrts.len() > 1 {
        prepared_vrt
            .zone_vrts
            .iter()
            .map(|(zp, _)| DemMetadata::open(zp))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![meta.clone()]
    };
    let zone_metas_arc = Arc::new(zone_metas);

    let z_max = cfg
        .max_zoom
        .unwrap_or_else(|| compute_max_zoom(meta.pixel_size_deg));
    let z_min = cfg.min_zoom.min(z_max);

    let eff_meta_avail = match cfg.metadata_availability {
        Some(m) if m > 0 && z_min == 0 => Some(m),
        Some(m) if m > 0 => {
            log::warn!(
                "--metadata-availability {} requires --min-zoom 0 (got {}); disabling Extension 4",
                m,
                z_min
            );
            None
        }
        _ => None,
    };

    let water_index: Option<Arc<SpatialWaterIndex>> = match cfg.watermask_vector.as_deref() {
        Some(wm_vec_path) => Some(SpatialWaterIndex::load(
            wm_vec_path,
            &prepared_vrt.active_bounds_4326,
        )?),
        None => None,
    };

    let geoid_model: Option<Arc<GeoidModel>> =
        if cfg.vertical_datum == VerticalDatumMode::Wgs84 || cfg.geoid_grid.is_some() {
            Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
        } else {
            None
        };
    let geoid_info = geoid_model.as_ref().map(|g| g.summary().to_string());
    let flatten_index: Option<Arc<SpatialFlattenIndex>> =
        if cfg.flatten_polygon.is_some() || cfg.flatten_zone.is_some() {
            Some(SpatialFlattenIndex::load_combined(
                cfg.flatten_polygon.as_deref(),
                cfg.flatten_zone.as_deref(),
                &prepared_vrt.active_bounds_4326,
                cfg.flatten_blend_m,
                cfg.flatten_datum,
            )?)
        } else {
            None
        };

    let max_st_depth: usize = if cfg.batch_size >= 256 {
        4
    } else if cfg.batch_size >= 64 {
        3
    } else if cfg.batch_size >= 16 {
        2
    } else if cfg.batch_size >= 4 {
        1
    } else {
        0
    };
    let st_depth = max_st_depth.min((z_max - z_min) as usize);
    let z_st = z_max - st_depth as u8;
    let side_tiles = 1usize << st_depth;
    let pool_capacity = (side_tiles * side_tiles).max(4);

    let (mut engine, backend_name) = Engine::new(cfg, pool_capacity, worker_threads)?;

    // Build deterministic Morton-sorted super-tile list covering only active zones (skips empty oceans)
    let mut st_set: HashSet<TileCoord> = HashSet::new();
    for zb in &prepared_vrt.active_bounds_4326 {
        let r = tiles_for_bounds(z_st, zb);
        for c in r.iter(z_st) {
            st_set.insert(c);
        }
    }
    let mut st_coords: Vec<TileCoord> = st_set.into_iter().collect();
    st_coords.sort_unstable_by_key(|c| morton2d(c.x, c.y));
    let total_supertiles = st_coords.len();
    let expected_maps = compute_expected_children_map(&st_coords, z_st, z_min);

    let ckpt_path = work_dir.join(".tin_checkpoint.bin");
    let mut start_idx: usize = 0;
    let mut peak_fifo_tiles: usize = 0;
    let mut accumulators: Vec<LevelAccumulator> = (0..=z_max)
        .map(|z| {
            let e_tile = cfg.max_error_base * (1u64 << (z_max - z) as u64) as f32;
            LevelAccumulator::new(z, e_tile)
        })
        .collect();
    let mut fifo: Vec<HashMap<TileCoord, CheckpointSlot>> =
        (0..=z_max).map(|_| HashMap::new()).collect();

    if cfg.resume && ckpt_path.exists() {
        let ckpt = PyramidCheckpoint::load(&ckpt_path)?;
        if ckpt.z_min != z_min
            || ckpt.z_max != z_max
            || ckpt.st_depth as usize != st_depth
            || ckpt.total_supertiles as usize != total_supertiles
        {
            anyhow::bail!(
                "Checkpoint '{}' does not match current pyramid parameters (ckpt z={}..{}, st_depth={}, count={} vs current z={}..{}, st_depth={}, count={}). Delete checkpoint or match flags.",
                ckpt_path.display(),
                ckpt.z_min,
                ckpt.z_max,
                ckpt.st_depth,
                ckpt.total_supertiles,
                z_min,
                z_max,
                st_depth,
                total_supertiles
            );
        }
        start_idx = ckpt.next_supertile_idx;
        peak_fifo_tiles = ckpt.peak_fifo_tiles;
        for z in 0..=z_max as usize {
            accumulators[z].stats = ckpt.level_stats[z].clone();
            accumulators[z].available = ckpt.available[z].clone();
        }
        fifo = ckpt.fifo;
        log::info!(
            "Resuming from checkpoint at super-tile {}/{} ({:.1}% already done, {} FIFO slots restored)",
            start_idx,
            total_supertiles,
            100.0 * start_idx as f64 / total_supertiles.max(1) as f64,
            fifo.iter().map(|m| m.len()).sum::<usize>()
        );
    }

    log::info!(
        "VRT {} ({} unique files, CRS={:?}), z={}..={}, super-tiles={}..{}/{} ({}x{} at z_st={}), workers={}, gdal_readers={}",
        prepared_vrt.vrt_path.display(),
        prepared_vrt.unique_files,
        prepared_vrt.srs_groups,
        z_min,
        z_max,
        start_idx,
        total_supertiles,
        total_supertiles,
        side_tiles,
        side_tiles,
        z_st,
        worker_threads,
        gdal_reader_threads
    );

    // Parallel GDAL super-tile reader pool with strict Morton reordering!
    let cancel_flag = cfg
        .cancel_flag
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let st_coords_arc = Arc::new(st_coords);
    let next_read_idx = Arc::new(AtomicUsize::new(start_idx));
    let reader_count = gdal_reader_threads.min(total_supertiles.saturating_sub(start_idx).max(1));
    let (tx, rx) = sync_channel::<Result<(usize, TileCoord, Option<SuperTileGrid>)>>(
        (reader_count * 2).max(2),
    );

    let mut reader_handles = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        let tx_c = tx.clone();
        let zones_c = Arc::clone(&zone_metas_arc);
        let coords_c = Arc::clone(&st_coords_arc);
        let cursor_c = Arc::clone(&next_read_idx);
        let cancel_c = Arc::clone(&cancel_flag);
        let geoid_c = geoid_model.clone();
        let v_shift = cfg.vertical_shift;
        let nd_fill = cfg.nodata_fill;
        let low_prio = cfg.low_priority;

        reader_handles.push(std::thread::spawn(move || {
            if low_prio {
                apply_low_priority();
            }
            let mut reader = MultiZoneDemReader::new(&zones_c, geoid_c, v_shift, nd_fill);
            loop {
                if cancel_c.load(Ordering::Relaxed) {
                    break;
                }
                let idx = cursor_c.fetch_add(1, Ordering::Relaxed);
                if idx >= coords_c.len() {
                    break;
                }
                let st = coords_c[idx];
                let base_x0 = st.x << st_depth;
                let base_y0 = st.y << st_depth;
                let res = reader
                    .read_supertile_grid(z_max, base_x0, base_y0, side_tiles)
                    .map(|opt| (idx, st, opt));
                if tx_c.send(res).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    // Reorder buffer ensures super-tiles ALWAYS enter the GPU & Morton FIFO in exact Morton order
    let mut reorder_buf: BTreeMap<usize, (TileCoord, Option<SuperTileGrid>)> = BTreeMap::new();
    let mut expected_idx = start_idx;
    let initial_tiles_written: u64 = accumulators.iter().map(|a| a.stats.tiles_written).sum();
    let mut progress = ProgressReporter::new(t0);
    let mut last_checkpoint = Instant::now();
    let mut interrupted = false;

    while expected_idx < total_supertiles {
        if cancel_flag.load(Ordering::Relaxed) {
            interrupted = true;
            break;
        }

        // Wait until `expected_idx` arrives in the reorder buffer
        while !reorder_buf.contains_key(&expected_idx) {
            match rx.recv() {
                Ok(Ok((idx, coord, grid_opt))) => {
                    reorder_buf.insert(idx, (coord, grid_opt));
                }
                Ok(Err(e)) => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    for h in reader_handles {
                        let _ = h.join();
                    }
                    return Err(e);
                }
                Err(_) => {
                    interrupted = true;
                    break;
                }
            }
        }
        if interrupted {
            break;
        }

        while let Some((st_coord, grid_opt)) = reorder_buf.remove(&expected_idx) {
            let root_payload = if let Some(mut grid) = grid_opt {
                if let Some(ref fl) = flatten_index {
                    fl.apply_to_grid(
                        &mut grid.heights,
                        Some(&mut grid.valid),
                        grid.side_samples,
                        &st_coord.bounds(),
                        geoid_model.as_deref(),
                        cfg.vertical_shift,
                    );
                }
                engine.process_supertile(
                    cfg,
                    z_max,
                    st_depth,
                    eff_meta_avail,
                    geoid_model.as_deref(),
                    water_index.as_deref(),
                    st_coord,
                    &grid,
                    z_st > z_min,
                    sink.as_mut(),
                    &mut accumulators,
                )?
            } else {
                None
            };

            let mut cur_coord = st_coord;
            let mut cur_payload = root_payload;
            while cur_coord.z > z_min {
                let parent = cur_coord.parent().unwrap();
                let qx = (cur_coord.x & 1) as usize;
                let qy = (cur_coord.y & 1) as usize;
                let q_idx = qy * 2 + qx;

                let expected = *expected_maps[parent.z as usize].get(&parent).unwrap_or(&4);
                let arrived = {
                    let slot =
                        fifo[parent.z as usize]
                            .entry(parent)
                            .or_insert_with(|| CheckpointSlot {
                                quads: [None, None, None, None],
                                arrived: 0,
                            });
                    slot.quads[q_idx] = cur_payload;
                    slot.arrived += 1;
                    slot.arrived
                };

                let cur_fifo_count: usize = fifo.iter().map(|m| m.len()).sum();
                if cur_fifo_count > peak_fifo_tiles {
                    peak_fifo_tiles = cur_fifo_count;
                }

                if arrived < expected {
                    break;
                }

                let completed = fifo[parent.z as usize].remove(&parent).unwrap();
                cur_payload = engine.reduce_and_emit_single_parent(
                    cfg,
                    z_max,
                    eff_meta_avail,
                    geoid_model.as_deref(),
                    water_index.as_deref(),
                    parent,
                    completed.quads,
                    sink.as_mut(),
                    &mut accumulators,
                )?;
                cur_coord = parent;
            }

            expected_idx += 1;

            if expected_idx < total_supertiles
                && (expected_idx.is_multiple_of(CHECKPOINT_INTERVAL_SUPERTILES)
                    || last_checkpoint.elapsed() >= Duration::from_secs(CHECKPOINT_INTERVAL_SECS))
            {
                // Flush pending SQLite batch BEFORE advancing checkpoint so --resume is 100% ACID
                sink.flush()?;
                save_checkpoint_now(
                    &ckpt_path,
                    z_min,
                    z_max,
                    st_depth,
                    total_supertiles,
                    expected_idx,
                    peak_fifo_tiles,
                    &accumulators,
                    &fifo,
                )?;
                last_checkpoint = Instant::now();
            }

            if expected_idx.is_multiple_of(16) || expected_idx == total_supertiles {
                let total_written: u64 = accumulators.iter().map(|a| a.stats.tiles_written).sum();
                let tiles_this_run = total_written.saturating_sub(initial_tiles_written);
                let dt = progress.elapsed_secs();
                let eta_str = estimate_eta_secs(
                    expected_idx as u64,
                    total_supertiles as u64,
                    start_idx as u64,
                    dt,
                )
                .map(format_duration_hms)
                .unwrap_or_else(|| "--".to_string());
                let line = format!(
                    "Progress: {}/{} super-tiles ({:.2}%) | {} tiles ({:.0} tiles/s) | elapsed {} | ETA {} | FIFO peak={}",
                    expected_idx,
                    total_supertiles,
                    100.0 * expected_idx as f64 / total_supertiles.max(1) as f64,
                    total_written,
                    tiles_this_run as f64 / dt,
                    format_duration_hms(dt),
                    eta_str,
                    peak_fifo_tiles
                );
                progress.update(&line, expected_idx == total_supertiles);
            }

            if cfg.gpu_yield_ms > 0 {
                std::thread::sleep(Duration::from_millis(cfg.gpu_yield_ms));
            }

            if cancel_flag.load(Ordering::Relaxed) {
                interrupted = true;
                break;
            }
        }
    }
    progress.finish();

    // Stop any remaining reader threads cleanly
    cancel_flag.store(true, Ordering::Relaxed);
    drop(rx);
    for h in reader_handles {
        let _ = h.join();
    }

    if interrupted && expected_idx < total_supertiles {
        sink.flush()?;
        save_checkpoint_now(
            &ckpt_path,
            z_min,
            z_max,
            st_depth,
            total_supertiles,
            expected_idx,
            peak_fifo_tiles,
            &accumulators,
            &fifo,
        )?;
        log::warn!(
            "Interrupted cleanly at super-tile {}/{}. Checkpoint saved to '{}'. Re-run with --resume to continue.",
            expected_idx,
            total_supertiles,
            ckpt_path.display()
        );
    } else {
        debug_assert!(
            fifo.iter().all(|m| m.is_empty()),
            "Morton FIFO was not empty at completion!"
        );

        let mut available_by_zoom: Vec<Vec<TileRange>> = vec![Vec::new(); (z_max as usize) + 1];
        for z in (z_min..=z_max).rev() {
            available_by_zoom[z as usize] = accumulators[z as usize].available.to_ranges();
        }

        let bounds_csv = format!(
            "{},{},{},{}",
            meta.bounds_4326.west,
            meta.bounds_4326.south,
            meta.bounds_4326.east,
            meta.bounds_4326.north
        );
        match cfg.terrain_format {
            TerrainTileFormat::QuantizedMesh => {
                let (vdatum_label, geoid_off) = match cfg.vertical_datum {
                    VerticalDatumMode::Wgs84 => ("WGS84", Some(0.0)),
                    VerticalDatumMode::Preserve => {
                        let mid_lon = 0.5 * (meta.bounds_4326.west + meta.bounds_4326.east);
                        let mid_lat = 0.5 * (meta.bounds_4326.south + meta.bounds_4326.north);
                        let n_m = geoid_model
                            .as_ref()
                            .map(|g| g.undulation_m(mid_lon, mid_lat))
                            .or_else(|| {
                                GeoidModel::load(cfg.geoid_grid.as_deref())
                                    .ok()
                                    .map(|g| g.undulation_m(mid_lon, mid_lat))
                            })
                            .map(|u| ((u + cfg.vertical_shift) * 1000.0).round() / 1000.0);
                        ("orthometric", n_m)
                    }
                };
                let layer_json = LayerJson::new(
                    meta.bounds_4326,
                    z_min,
                    z_max,
                    available_by_zoom,
                    cfg.include_normals,
                    cfg.watermask_below.is_some() || cfg.watermask_vector.is_some(),
                    eff_meta_avail,
                )
                .with_vertical_datum(vdatum_label, geoid_off);
                let json_str = serde_json::to_string_pretty(&layer_json)?;
                sink.write_layer_json(&json_str, &bounds_csv, z_min, z_max)?;
            }
            TerrainTileFormat::Tiles3d11 => {
                let mut nodes_map = std::collections::BTreeMap::new();
                for acc in &accumulators {
                    for node in &acc.tiles3d_nodes {
                        nodes_map.insert(node.coord, node.clone());
                    }
                }
                let ts_json = if cfg.implicit_tiling && cfg.output_format == OutputFormat::Dir {
                    let coords: Vec<TileCoord> = nodes_map.keys().copied().collect();
                    let min_h = nodes_map
                        .values()
                        .map(|n| n.min_h as f64)
                        .fold(f64::INFINITY, f64::min);
                    let max_h = nodes_map
                        .values()
                        .map(|n| n.max_h as f64)
                        .fold(f64::NEG_INFINITY, f64::max);
                    let root_ge = nodes_map
                        .values()
                        .map(|n| n.geometric_error * 2.0)
                        .fold(1000.0f64, f64::max);
                    crate::implicit_tiling::write_implicit_quadtree_dir(
                        &cfg.output_dir,
                        &coords,
                        if min_h.is_finite() { min_h - 1.0 } else { 0.0 },
                        if max_h.is_finite() {
                            max_h + 1.0
                        } else {
                            100.0
                        },
                        root_ge,
                    )?
                } else {
                    build_terrain_tileset_json(&nodes_map, z_min, &meta.bounds_4326)
                };
                let json_str = serde_json::to_string_pretty(&ts_json)?;
                sink.write_tileset_json(&json_str, &bounds_csv, z_min, z_max)?;
            }
            TerrainTileFormat::TerrainRgb | TerrainTileFormat::Terrarium => {
                unreachable!("dispatched in build_pyramid")
            }
        }
        sink.flush()?;

        // Clean up checkpoint once pyramid is 100% finished
        if ckpt_path.exists() {
            let _ = std::fs::remove_file(&ckpt_path);
        }
    }

    let level_stats = (z_min..=z_max)
        .rev()
        .map(|z| accumulators[z as usize].stats.clone())
        .collect();

    Ok(PyramidStats {
        min_zoom: z_min,
        max_zoom: z_max,
        bounds: meta.bounds_4326,
        backend: backend_name,
        geoid_info,
        metadata_availability: eff_meta_avail,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        peak_fifo_tiles,
        interrupted,
        completed_supertiles: expected_idx,
        total_supertiles,
        vrt: prepared_vrt,
        levels: level_stats,
    })
}
