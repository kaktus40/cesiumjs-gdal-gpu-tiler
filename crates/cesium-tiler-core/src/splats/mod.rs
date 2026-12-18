//! Native 3D Gaussian Splatting (`.ply` / `.splat` -> OGC 3D Tiles 1.1 `KHR_gaussian_splatting`)
//! tiler (`cesium-tiler build-splats`).
//!
//! Architecture & data flow:
//! - [`io`] / [`ply`]: Streaming readers for binary little-endian / ASCII 3DGS `.ply`
//!   (spherical harmonic degrees `0..=3`) and Antimatter15 32-byte `.splat` files.
//! - [`georef`]: Places local studio coordinates via `--origin lon,lat,alt` + [`UpAxis`]
//!   or batch-reprojects CRS inputs via `--source-srs` + optional [`crate::geoid::GeoidModel`] WGS84 shift.
//! - [`spill`]: Streams points into 64 ancestor-aligned disk spill shards so massive
//!   captures tile cleanly under bounded host RAM.
//! - [`lod`]: Aggregates coarse LOD tiles via 3D voxel clustering (`SplatRefineMode::Replace`)
//!   or distributes importance-ranked slices (`SplatRefineMode::Add`), emitting `tileset.json`.
//! - `pass2`: Reads spill shards, encodes tiles in parallel, merges per-shard results.
//! - [`glb`]: Encodes tile payloads as valid binary glTF 2.0 (`.glb` `POINTS` +
//!   `KHR_gaussian_splatting`) in each tile's ENU-aligned glTF Y-up tangent frame.
//! - [`spz`]: Packs the same Gaussians into a gzip-compressed SPZ v3 blob
//!   embedded as the first `bufferView` of the `glb` payload, satisfying
//!   `KHR_gaussian_splatting_compression_spz_2` (the only path CesiumJS renders
//!   as true Gaussian splats; raw attributes remain as a POINTS fallback).

pub mod georef;
pub mod glb;
pub mod io;
pub mod lod;
pub mod math;
mod pass2;
pub mod ply;
pub mod spill;
pub mod spz;
#[cfg(test)]
mod tests;

use self::georef::GeoMapper;
use self::io::{collect_splat_files, sh_coeffs_per_channel, stream_splat_file_dispatch};
use self::lod::assemble_tileset_json;
pub use self::math::UpAxis;
use self::spill::{
    ancestor_shard_index, tile_coord_for_lonlat, write_spill_record, SpillDirGuard, NUM_SHARDS,
};
use crate::gdal_io::VerticalDatumMode;
use crate::storage::{OutputFormat, SqliteSink, TileSink};
use crate::tiling::TileCoord;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// 3D Tiles refinement strategy used by [`build_splats_pyramid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplatRefineMode {
    /// Coarse parents hold voxel-merged replacement splats and child tiles replace parents
    /// (`refine = "REPLACE"`, preventing translucent alpha double-blending).
    #[default]
    Replace,
    /// Disjoint importance-ranked splat slices distributed additively (`refine = "ADD"`).
    Add,
}

/// Configuration for [`build_splats_pyramid`].
#[derive(Debug, Clone)]
pub struct SplatConfig {
    /// One or more `.ply` / `.splat` input files or directories (scanned recursively).
    pub inputs: Vec<PathBuf>,
    /// Output `.sqlite` / `.mbtiles` database path or static directory root.
    pub output: PathBuf,
    /// Container format ([`OutputFormat::Sqlite`] or [`OutputFormat::Dir`]).
    pub output_format: OutputFormat,
    /// Optional local placement `[lon_deg, lat_deg, alt_m]` for un-georeferenced studio scenes.
    pub origin: Option<[f64; 3]>,
    /// Input up-axis convention used when placing local coordinates via `origin`.
    pub up_axis: UpAxis,
    /// Optional GDAL/PROJ CRS string (e.g. `"EPSG:2154"`) for already-georeferenced splats.
    pub source_srs: Option<String>,
    /// Vertical datum conversion applied to input altitudes ([`VerticalDatumMode::Wgs84`] default).
    pub vertical_datum: VerticalDatumMode,
    /// Optional geoid raster grid file or folder overriding built-in geoid lookup.
    pub geoid_grid: Option<PathBuf>,
    /// Constant vertical shift in meters added after geoid conversion.
    pub vertical_shift: f64,
    /// Cesium `EPSG:4326` quadtree zoom level for finest detail leaf tiles (default: `18`).
    pub leaf_zoom: u8,
    /// Number of hierarchical LOD levels ending at `leaf_zoom` (clamped `1..=6`, default: `4`).
    pub lod_levels: u8,
    /// Hard upper bound on Gaussians emitted inside any single `.glb` tile (default: `65_536`).
    pub max_splats_per_tile: usize,
    /// Output spherical harmonics degree (`0..=3`, default: `0`).
    pub sh_degree: u8,
    /// Hierarchical LOD refinement policy ([`SplatRefineMode::Replace`] default).
    pub refine: SplatRefineMode,
    /// Discard ultra-transparent splats below this linear alpha `[0, 1]` (default: `0.01`).
    pub min_opacity: f32,
    /// Discard splats whose visual importance (`opacity * cbrt(volume)`) is below this threshold (default: `0.0`).
    /// Useful to prune noise and reduce tile counts on noisy captures; `0.0` keeps all splats above `min_opacity`.
    pub min_importance: f32,
    /// Omit raw uncompressed `POINTS` fallback attributes from emitted `.glb`
    /// tiles and write only the compressed SPZ v3 `bufferView` (default: `false`).
    pub spz_only: bool,
    /// Emit `3DTILES_implicit_tiling` (`.subtree`) when `output_format == OutputFormat::Dir` (default: `false`).
    pub implicit_tiling: bool,
    /// Optional maximum tile span in meters for SPZ 24-bit fixed-point precision;
    /// when set, raises `leaf_zoom` automatically so each leaf tile stays within this span.
    pub max_tile_span_m: Option<f64>,
    /// Gzip-compress emitted `.glb` tile payloads in SQLite/directory output (default: `true`).
    pub gzip: bool,
    /// Optional Rayon worker thread count (`None` defaults to `cores - 2`).
    pub workers: Option<usize>,
}

impl Default for SplatConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./output/splats.sqlite"),
            output_format: OutputFormat::Sqlite,
            origin: None,
            up_axis: UpAxis::Y,
            source_srs: None,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
            leaf_zoom: 18,
            lod_levels: 4,
            max_splats_per_tile: 65_536,
            sh_degree: 0,
            refine: SplatRefineMode::Replace,
            min_opacity: 0.01,
            min_importance: 0.0,
            spz_only: false,
            implicit_tiling: false,
            max_tile_span_m: None,
            gzip: true,
            workers: None,
        }
    }
}

/// Summary metrics returned by [`build_splats_pyramid`].
#[derive(Debug, Clone)]
pub struct SplatStats {
    /// Number of `.ply` / `.splat` input files processed.
    pub files_processed: usize,
    /// Total valid Gaussian splats retained after `min_opacity` filtering.
    pub splats_total: u64,
    /// Total `.glb` tiles written across all LOD zoom levels.
    pub tiles_written: u64,
    /// Total compressed/uncompressed `.glb` payload bytes written.
    pub total_bytes: u64,
    /// Coarsest LOD zoom level generated.
    pub min_zoom: u8,
    /// Finest leaf zoom level generated.
    pub max_zoom: u8,
    /// Total wall-clock elapsed time in seconds.
    pub elapsed_secs: f64,
}

/// Global dataset bounds and splat counter accumulated during Pass 1 ingestion.
pub(super) struct Pass1Bounds {
    /// Geographic extent `[west, south, east, north]` in WGS84 degrees.
    pub(super) gb: [f64; 4],
    /// Minimum ellipsoid altitude in meters.
    pub(super) min_z: f64,
    /// Maximum ellipsoid altitude in meters.
    pub(super) max_z: f64,
    /// Total retained splats spilled to disk.
    pub(super) splats_total: u64,
}

/// Resolve effective `leaf_zoom`, automatically subdividing when `max_tile_span_m`
/// is set and warning if coarse zoom tiles exceed 500 m (SPZ 24-bit precision guard).
pub(crate) fn resolve_leaf_zoom_with_span_guard(
    leaf_zoom: u8,
    max_tile_span_m: Option<f64>,
    ref_lat_deg: f64,
) -> u8 {
    let mut z = leaf_zoom.clamp(4, 22);
    let cos_lat = ref_lat_deg.to_radians().cos().abs().max(0.2);
    let span_at = |zoom: u8| -> f64 { (180.0 / (1u64 << zoom) as f64) * 111_320.0 * cos_lat };
    if let Some(cap) = max_tile_span_m.filter(|c| *c > 0.0) {
        while z < 22 && span_at(z) > cap {
            z += 1;
        }
        if z != leaf_zoom.clamp(4, 22) {
            log::info!(
                "Raised splats leaf_zoom {} -> {} to satisfy --max-tile-span-m {:.1} m (span {:.1} m)",
                leaf_zoom,
                z,
                cap,
                span_at(z)
            );
        }
    } else if span_at(z) > 500.0 {
        log::warn!(
            "Splats leaf_zoom={} has tile span ~{:.0} m (> 500 m), which may reduce SPZ 24-bit fixed-point precision; consider higher --leaf-zoom or --max-tile-span-m 500",
            z,
            span_at(z)
        );
    }
    z
}

/// Stream all input files into 64 ancestor-aligned spill shards on disk and return global bounds.
fn spill_splats_to_shards(
    files: &[PathBuf],
    cfg: &SplatConfig,
    mapper: &GeoMapper,
    shard_paths: &[PathBuf],
    leaf_z: u8,
) -> Result<Pass1Bounds> {
    let lods = cfg.lod_levels.clamp(1, 6);
    let min_z = leaf_z.saturating_sub(lods - 1);
    let sh_rest_len = sh_coeffs_per_channel(cfg.sh_degree);
    let mut shard_writers = Vec::with_capacity(NUM_SHARDS);
    for sp in shard_paths {
        shard_writers.push(Mutex::new(BufWriter::with_capacity(
            64 * 1024,
            File::create(sp)?,
        )));
    }

    let global_idx = AtomicU64::new(0);
    let global_bounds = Mutex::new(Pass1Bounds {
        gb: [180.0, 90.0, -180.0, -90.0],
        min_z: f64::INFINITY,
        max_z: f64::NEG_INFINITY,
        splats_total: 0,
    });

    for path in files {
        let mut transformed = Vec::new();
        // Reuse one spill buffer per shard across batches to avoid repeated allocations.
        let mut per_shard: Vec<Vec<u8>> = vec![Vec::new(); NUM_SHARDS];
        stream_splat_file_dispatch(path, cfg.sh_degree, |batch| {
            mapper.transform_batch(batch, cfg.min_opacity, cfg.min_importance, &mut transformed);
            if transformed.is_empty() {
                return Ok(());
            }

            let mut lb = [180.0_f64, 90.0, -180.0, -90.0];
            let mut l_min_z = f64::INFINITY;
            let mut l_max_z = f64::NEG_INFINITY;
            for buf in &mut per_shard {
                buf.clear();
            }

            // Batch the global counter once per input batch (was: one fetch_add per splat).
            let base_id = if matches!(cfg.refine, SplatRefineMode::Add) {
                global_idx.fetch_add(transformed.len() as u64, Ordering::Relaxed)
            } else {
                0
            };

            for (i, (lon, lat, alt, rec)) in transformed.iter().enumerate() {
                lb[0] = lb[0].min(*lon);
                lb[1] = lb[1].min(*lat);
                lb[2] = lb[2].max(*lon);
                lb[3] = lb[3].max(*lat);
                l_min_z = l_min_z.min(*alt);
                l_max_z = l_max_z.max(*alt);

                let (lx, ly) = tile_coord_for_lonlat(*lon, *lat, leaf_z);
                let target_coord = match cfg.refine {
                    SplatRefineMode::Replace => TileCoord::new(leaf_z, lx, ly),
                    SplatRefineMode::Add => {
                        let id = base_id + i as u64;
                        let mut chosen_z = leaf_z;
                        for (lvl_idx, z) in (min_z..leaf_z).enumerate() {
                            let step = 1u64 << ((lods - 1 - lvl_idx as u8) * 2).min(12);
                            if id.is_multiple_of(step) {
                                chosen_z = z;
                                break;
                            }
                        }
                        let dz = leaf_z - chosen_z;
                        TileCoord::new(chosen_z, lx >> dz, ly >> dz)
                    }
                };
                let shard = ancestor_shard_index(target_coord, min_z);
                write_spill_record(&mut per_shard[shard], target_coord, rec, sh_rest_len);
            }

            {
                let mut g = global_bounds.lock().unwrap();
                g.gb[0] = g.gb[0].min(lb[0]);
                g.gb[1] = g.gb[1].min(lb[1]);
                g.gb[2] = g.gb[2].max(lb[2]);
                g.gb[3] = g.gb[3].max(lb[3]);
                g.min_z = g.min_z.min(l_min_z);
                g.max_z = g.max_z.max(l_max_z);
                g.splats_total += transformed.len() as u64;
            }

            for (s, buf) in per_shard.iter().enumerate() {
                if !buf.is_empty() {
                    shard_writers[s].lock().unwrap().write_all(buf)?;
                }
            }
            Ok(())
        })?;
    }

    for sw in &shard_writers {
        sw.lock().unwrap().flush()?;
    }
    let bounds = global_bounds.into_inner().unwrap();
    Ok(bounds)
}

/// Build an OGC 3D Tiles 1.1 Gaussian Splatting pyramid (`.glb` `POINTS` + `KHR_gaussian_splatting`)
/// from `.ply` or `.splat` inputs.
pub fn build_splats_pyramid(cfg: &SplatConfig) -> Result<SplatStats> {
    let t0 = Instant::now();
    if cfg.inputs.is_empty() {
        bail!("build-splats requires at least one .ply or .splat input");
    }
    if cfg.sh_degree > 3 {
        bail!("--sh-degree must be in 0..=3, got {}", cfg.sh_degree);
    }
    let files = collect_splat_files(&cfg.inputs)?;
    if files.is_empty() {
        bail!("No .ply or .splat files found in provided inputs");
    }

    let mapper = GeoMapper::build(cfg)?;
    let workers = cfg.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(2).max(1))
            .unwrap_or(4)
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("Failed to create Rayon thread pool")?;

    let ref_lat = cfg.origin.map_or(45.0, |o| o[1]);
    let leaf_z = resolve_leaf_zoom_with_span_guard(cfg.leaf_zoom, cfg.max_tile_span_m, ref_lat);
    let mut effective_cfg = cfg.clone();
    effective_cfg.leaf_zoom = leaf_z;
    let lods = effective_cfg.lod_levels.clamp(1, 6);
    let min_z = leaf_z.saturating_sub(lods - 1);

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let spill_base = effective_cfg
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(spill_base)?;
    let spill_dir = spill_base.join(format!(".splat_spill_{}_{}", std::process::id(), stamp));
    std::fs::create_dir_all(&spill_dir)?;
    let _spill_guard = SpillDirGuard(spill_dir.clone());
    let shard_paths: Vec<PathBuf> = (0..NUM_SHARDS)
        .map(|s| spill_dir.join(format!("shard_{s:02}.bin")))
        .collect();

    let bounds = spill_splats_to_shards(&files, &effective_cfg, &mapper, &shard_paths, leaf_z)?;
    if bounds.splats_total == 0 {
        bail!("No valid Gaussian splats remained after filtering");
    }

    let mut sqlite_sink = match effective_cfg.output_format {
        OutputFormat::Sqlite => Some(SqliteSink::open(&effective_cfg.output)?),
        OutputFormat::Dir => {
            std::fs::create_dir_all(&effective_cfg.output)?;
            None
        }
    };

    // Pass 2: Process each ancestor shard. Encoding is parallelised across shards and
    // within each shard; results are merged sequentially to keep SQLite writes ordered.
    let pass2 = pass2::run_pass2(&effective_cfg, &pool, &shard_paths)?;
    let total_bytes = pass2.total_bytes;
    let tiles_written = pass2.tiles_written;
    let sink_batch = pass2.sink_batch;
    let replace_meta = pass2.replace_meta;
    let add_nodes = pass2.add_nodes;

    if let Some(ref mut sink) = sqlite_sink {
        sink.write_batch(sink_batch)?;
    }

    let tileset_json = if cfg.implicit_tiling && cfg.output_format == OutputFormat::Dir {
        let coords: Vec<TileCoord> = replace_meta.keys().copied().collect();
        if !coords.is_empty() {
            crate::implicit_tiling::write_implicit_quadtree_dir(
                &cfg.output,
                &coords,
                bounds.min_z - 1.0,
                bounds.max_z + 1.0,
                1024.0,
            )?
        } else {
            serde_json::to_value(assemble_tileset_json(
                cfg.refine,
                &bounds,
                min_z,
                leaf_z,
                &replace_meta,
                add_nodes,
            ))?
        }
    } else {
        serde_json::to_value(assemble_tileset_json(
            cfg.refine,
            &bounds,
            min_z,
            leaf_z,
            &replace_meta,
            add_nodes,
        ))?
    };
    let tileset_str = serde_json::to_string(&tileset_json)?;

    if let Some(mut sink) = sqlite_sink {
        sink.flush()?;
        drop(sink);
        let conn = Connection::open(&cfg.output)?;
        let bounds_csv = format!(
            "{:.6},{:.6},{:.6},{:.6}",
            bounds.gb[0], bounds.gb[1], bounds.gb[2], bounds.gb[3]
        );
        for (k, v) in [
            ("name", "tin-3dtiles-splats"),
            ("format", "3dtiles-1.1-glb"),
            ("bounds", bounds_csv.as_str()),
            ("minzoom", &min_z.to_string()),
            ("maxzoom", &leaf_z.to_string()),
            ("tileset.json", tileset_str.as_str()),
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    } else {
        std::fs::write(cfg.output.join("tileset.json"), tileset_str.as_bytes())?;
    }

    Ok(SplatStats {
        files_processed: files.len(),
        splats_total: bounds.splats_total,
        tiles_written,
        total_bytes,
        min_zoom: min_z,
        max_zoom: leaf_z,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}
