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
//! - [`glb`]: Encodes tile payloads as valid binary glTF 2.0 (`.glb` `POINTS` +
//!   `KHR_gaussian_splatting`) in each tile's ENU-aligned glTF Y-up tangent frame.

pub mod georef;
pub mod glb;
pub mod io;
pub mod lod;
pub mod math;
pub mod ply;
pub mod spill;
#[cfg(test)]
mod tests;

use self::georef::GeoMapper;
use self::glb::{encode_splats_glb, SplatTileRecord};
use self::io::{collect_splat_files, sh_coeffs_per_channel, stream_splat_file_dispatch};
use self::lod::{
    assemble_tileset_json, bounds_to_region, voxel_cluster_splats, EncodedMeta, SplatContent,
    SplatRegion, SplatTileNode,
};
use self::math::tile_enu_to_ecef_transform;
pub use self::math::UpAxis;
use self::spill::{
    ancestor_shard_index, read_spill_record, spill_record_byte_len, tile_coord_for_lonlat,
    write_spill_record, SpillDirGuard, NUM_SHARDS,
};
use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::VerticalDatumMode;
use crate::gzip_fast::gzip_compress;
use crate::storage::{OutputFormat, SqliteSink, TileSink};
use crate::tiling::TileCoord;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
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

/// Internal result produced by parallel `.glb` tile encoding in Pass 2.
struct EncodedSplatTile {
    /// Tile coordinate `(z, x, y)`.
    coord: TileCoord,
    /// Tile center longitude (degrees).
    center_lon: f64,
    /// Tile center latitude (degrees).
    center_lat: f64,
    /// Tile center WGS84 ECEF position `(X, Y, Z)` meters.
    center: [f64; 3],
    /// ECEF bounding-box diagonal in meters.
    diag_m: f64,
    /// Minimum WGS84 height among splats in the tile.
    min_alt: f64,
    /// Maximum WGS84 height among splats in the tile.
    max_alt: f64,
    /// Ready-to-write `.glb` bytes (gzipped when `cfg.gzip` is true).
    payload: Vec<u8>,
    /// Direct child tile coordinates used when constructing `REPLACE` hierarchies.
    children_coords: Vec<TileCoord>,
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

/// Stream all input files into 64 ancestor-aligned spill shards on disk and return global bounds.
fn spill_splats_to_shards(
    files: &[PathBuf],
    cfg: &SplatConfig,
    mapper: &GeoMapper,
    shard_paths: &[PathBuf],
) -> Result<Pass1Bounds> {
    let leaf_z = cfg.leaf_zoom.max(4);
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
        stream_splat_file_dispatch(path, cfg.sh_degree, |batch| {
            mapper.transform_batch(batch, cfg.min_opacity, &mut transformed);
            if transformed.is_empty() {
                return Ok(());
            }

            let mut lb = [180.0_f64, 90.0, -180.0, -90.0];
            let mut l_min_z = f64::INFINITY;
            let mut l_max_z = f64::NEG_INFINITY;
            let mut per_shard: Vec<Vec<u8>> = vec![Vec::new(); NUM_SHARDS];

            for (lon, lat, alt, rec) in &transformed {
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
                        let id = global_idx.fetch_add(1, Ordering::Relaxed);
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

            for (s, buf) in per_shard.into_iter().enumerate() {
                if !buf.is_empty() {
                    shard_writers[s].lock().unwrap().write_all(&buf)?;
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

/// Encode a single tile's Gaussians into a `.glb` (and optional gzip) payload with tight spatial metadata.
fn encode_splat_tile_job(
    coord: TileCoord,
    splats: &[SplatTileRecord],
    children_coords: Vec<TileCoord>,
    out_sh_deg: u8,
    gzip: bool,
) -> Result<EncodedSplatTile> {
    let b = coord.bounds();
    let (clon, clat) = b.center();
    let mut min_alt = f64::INFINITY;
    let mut max_alt = f64::NEG_INFINITY;
    let mut sum_z = 0.0f64;
    let mut e_min = [f64::INFINITY; 3];
    let mut e_max = [f64::NEG_INFINITY; 3];
    for s in splats {
        let alt = s.alt;
        min_alt = min_alt.min(alt);
        max_alt = max_alt.max(alt);
        sum_z += alt;
        for k in 0..3 {
            e_min[k] = e_min[k].min(s.ecef[k]);
            e_max[k] = e_max[k].max(s.ecef[k]);
        }
    }
    let dx = e_max[0] - e_min[0];
    let dy = e_max[1] - e_min[1];
    let dz = e_max[2] - e_min[2];
    let diag_m = (dx * dx + dy * dy + dz * dz).sqrt().max(1.0);
    let mean_alt = sum_z / (splats.len() as f64).max(1.0);
    let center = geodetic_to_ecef(clon, clat, mean_alt);
    let glb = encode_splats_glb(splats, clon, clat, center, out_sh_deg)?;
    let payload = if gzip { gzip_compress(&glb, 9)? } else { glb };
    Ok(EncodedSplatTile {
        coord,
        center_lon: clon,
        center_lat: clat,
        center,
        diag_m,
        min_alt,
        max_alt,
        payload,
        children_coords,
    })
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
    let sh_rest_len = sh_coeffs_per_channel(cfg.sh_degree);
    let spill_rec_bytes = spill_record_byte_len(sh_rest_len);
    let workers = cfg.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(2).max(1))
            .unwrap_or(4)
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("Failed to create Rayon thread pool")?;

    let leaf_z = cfg.leaf_zoom.max(4);
    let lods = cfg.lod_levels.clamp(1, 6);
    let min_z = leaf_z.saturating_sub(lods - 1);

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let spill_base = cfg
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

    let bounds = spill_splats_to_shards(&files, cfg, &mapper, &shard_paths)?;
    if bounds.splats_total == 0 {
        bail!("No valid Gaussian splats remained after filtering");
    }

    let mut sqlite_sink = match cfg.output_format {
        OutputFormat::Sqlite => Some(SqliteSink::open(&cfg.output)?),
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output)?;
            None
        }
    };

    let max_cap = cfg.max_splats_per_tile.max(64);
    let out_sh_deg = cfg.sh_degree.min(3);

    // Pass 2: Process each ancestor shard. Encoding is parallelised across shards and
    // within each shard; results are merged sequentially to keep SQLite writes ordered.
    /// Per-shard Pass 2 output collected in parallel, then merged sequentially.
    struct ShardOut {
        /// GLB payload bytes written by this shard.
        total_bytes: u64,
        /// Number of tiles written by this shard.
        tiles_written: u64,
        /// Encoded tile payloads pending the SQLite sink.
        sink_batch: Vec<(TileCoord, Vec<u8>)>,
        /// REPLACE-mode tile metadata keyed by tile coordinate.
        replace_meta: BTreeMap<TileCoord, EncodedMeta>,
        /// ADD-mode parent nodes discovered by this shard.
        add_nodes: Vec<SplatTileNode>,
    }

    let shard_outputs: Vec<ShardOut> = pool.install(|| {
        shard_paths
            .par_iter()
            .filter_map(|sp| -> Option<ShardOut> {
                let meta = std::fs::metadata(sp).ok()?;
                if meta.len() == 0 {
                    let _ = std::fs::remove_file(sp);
                    return None;
                }
                let rec_count = (meta.len() as usize) / spill_rec_bytes;
                let mut tiles_by_coord: BTreeMap<TileCoord, Vec<SplatTileRecord>> = BTreeMap::new();
                {
                    let mut r = BufReader::with_capacity(512 * 1024, File::open(sp).ok()?);
                    let mut raw = vec![0u8; spill_rec_bytes];
                    for _ in 0..rec_count {
                        if r.read_exact(&mut raw).is_err() {
                            break;
                        }
                        let (coord, sp_rec) = read_spill_record(&raw, sh_rest_len);
                        tiles_by_coord.entry(coord).or_default().push(sp_rec);
                    }
                }
                let _ = std::fs::remove_file(sp);

                let encoded: Vec<EncodedSplatTile> = match cfg.refine {
                    SplatRefineMode::Add => tiles_by_coord
                        .into_par_iter()
                        .map(|(coord, mut splats)| {
                            if splats.len() > max_cap {
                                splats.sort_by(|a, b| b.importance.total_cmp(&a.importance));
                                splats.truncate(max_cap);
                            }
                            encode_splat_tile_job(coord, &splats, Vec::new(), out_sh_deg, cfg.gzip)
                        })
                        .collect::<Result<Vec<_>>>()
                        .ok()?,
                    SplatRefineMode::Replace => {
                        let mut level_tiles: BTreeMap<TileCoord, Vec<SplatTileRecord>> =
                            tiles_by_coord
                                .into_iter()
                                .map(|(coord, mut splats)| {
                                    if splats.len() > max_cap {
                                        splats
                                            .sort_by(|a, b| b.importance.total_cmp(&a.importance));
                                        splats.truncate(max_cap);
                                    }
                                    (coord, splats)
                                })
                                .collect();

                        let mut encoded: Vec<EncodedSplatTile> = Vec::new();
                        let leaf_coords: Vec<TileCoord> = level_tiles.keys().copied().collect();
                        let leaf_encoded: Vec<EncodedSplatTile> = leaf_coords
                            .par_iter()
                            .map(|&c| {
                                let s = level_tiles.get(&c).unwrap();
                                encode_splat_tile_job(c, s, Vec::new(), out_sh_deg, cfg.gzip)
                            })
                            .collect::<Result<Vec<_>>>()
                            .ok()?;
                        encoded.extend(leaf_encoded);

                        for z in (min_z..leaf_z).rev() {
                            let mut grouped: BTreeMap<
                                TileCoord,
                                (Vec<TileCoord>, Vec<SplatTileRecord>),
                            > = BTreeMap::new();
                            for (child_coord, child_splats) in std::mem::take(&mut level_tiles) {
                                let parent_coord =
                                    TileCoord::new(z, child_coord.x >> 1, child_coord.y >> 1);
                                let entry = grouped.entry(parent_coord).or_default();
                                entry.0.push(child_coord);
                                entry.1.extend(child_splats);
                            }
                            let (next_level, level_encoded): (
                                BTreeMap<TileCoord, Vec<SplatTileRecord>>,
                                Vec<EncodedSplatTile>,
                            ) = grouped
                                .into_par_iter()
                                .map(|(pcoord, (children_coords, pooled))| {
                                    let clustered = voxel_cluster_splats(pooled, max_cap);
                                    let level_sh =
                                        out_sh_deg.saturating_sub(leaf_z.saturating_sub(pcoord.z));
                                    let job = encode_splat_tile_job(
                                        pcoord,
                                        &clustered,
                                        children_coords,
                                        level_sh,
                                        cfg.gzip,
                                    )?;
                                    Ok((pcoord, clustered, job))
                                })
                                .collect::<Result<Vec<_>>>()
                                .ok()?
                                .into_iter()
                                .fold(
                                    (BTreeMap::new(), Vec::new()),
                                    |(mut m, mut v), (pcoord, clustered, job)| {
                                        m.insert(pcoord, clustered);
                                        v.push(job);
                                        (m, v)
                                    },
                                );
                            encoded.extend(level_encoded);
                            level_tiles = next_level;
                        }

                        encoded
                    }
                };

                let mut sink_batch: Vec<(TileCoord, Vec<u8>)> = Vec::with_capacity(encoded.len());
                let mut replace_meta: BTreeMap<TileCoord, EncodedMeta> = BTreeMap::new();
                let mut add_nodes: Vec<SplatTileNode> = Vec::new();
                let mut total_bytes = 0u64;
                let mut tiles_written = 0u64;
                for t in encoded {
                    let rel_uri = format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y);
                    total_bytes += t.payload.len() as u64;
                    tiles_written += 1;

                    if sqlite_sink.is_some() {
                        sink_batch.push((t.coord, t.payload));
                    } else {
                        let p = cfg.output.join(&rel_uri);
                        if let Some(parent) = p.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(p, &t.payload);
                    }

                    match cfg.refine {
                        SplatRefineMode::Replace => {
                            replace_meta.insert(
                                t.coord,
                                EncodedMeta {
                                    center_lon: t.center_lon,
                                    center_lat: t.center_lat,
                                    center: t.center,
                                    diag_m: t.diag_m,
                                    min_alt: t.min_alt,
                                    max_alt: t.max_alt,
                                    rel_uri,
                                    children_coords: t.children_coords,
                                },
                            );
                        }
                        SplatRefineMode::Add => {
                            let b = t.coord.bounds();
                            add_nodes.push(SplatTileNode {
                                bounding_volume: SplatRegion {
                                    region: bounds_to_region(&b, t.min_alt - 1.0, t.max_alt + 1.0),
                                },
                                geometric_error: (t.diag_m / 16.0).max(1.0),
                                refine: Some("ADD"),
                                transform: Some(tile_enu_to_ecef_transform(
                                    t.center_lon,
                                    t.center_lat,
                                    t.center,
                                )),
                                content: Some(SplatContent { uri: rel_uri }),
                                children: Vec::new(),
                            });
                        }
                    }
                }

                Some(ShardOut {
                    total_bytes,
                    tiles_written,
                    sink_batch,
                    replace_meta,
                    add_nodes,
                })
            })
            .collect()
    });

    let mut total_bytes = 0u64;
    let mut tiles_written = 0u64;
    let mut sink_batch: Vec<(TileCoord, Vec<u8>)> = Vec::new();
    let mut replace_meta: BTreeMap<TileCoord, EncodedMeta> = BTreeMap::new();
    let mut add_nodes: Vec<SplatTileNode> = Vec::new();
    for out in shard_outputs {
        total_bytes += out.total_bytes;
        tiles_written += out.tiles_written;
        sink_batch.extend(out.sink_batch);
        replace_meta.extend(out.replace_meta);
        add_nodes.extend(out.add_nodes);
    }
    if let Some(ref mut sink) = sqlite_sink {
        sink.write_batch(sink_batch)?;
    }

    let tileset_json =
        assemble_tileset_json(cfg.refine, &bounds, min_z, leaf_z, &replace_meta, add_nodes);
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
