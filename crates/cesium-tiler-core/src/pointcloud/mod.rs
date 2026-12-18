//! Native OGC 3D Tiles 1.1 Point Cloud (`.las` / `.laz` / `.copc.laz` / `.e57` -> `.glb` `POINTS`)
//! generator (`cesium-tiler build-pointcloud`).
//!
//! Split into submodules by responsibility: `io` (LAS/LAZ reader), `math`
//! (coordinate helpers), `glb` (encoder), `lod` (quadtree assembly), `spill`
//! (out-of-core shards).

pub mod glb;
pub mod io;
pub mod lod;
pub mod math;
pub mod spill;

#[cfg(test)]
pub(crate) use glb::encode_pointcloud_glb;

#[cfg(test)]
mod tests;

use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::VerticalDatumMode;
use crate::geoid::GeoidModel;
use crate::gzip_fast::{gzip_compress_if_beneficial, GZIP_MIN_SIZE};
use crate::storage::{OutputFormat, SqliteSink, TileSink};
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const SPILL_REC_BYTES: usize = 64;

/// Selected per-point attributes stored in `EXT_structural_metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointCloudAttributes {
    pub classification: bool,
    pub intensity: bool,
    pub return_number: bool,
    pub number_of_returns: bool,
    pub point_source_id: bool,
    pub user_data: bool,
    pub gps_time: bool,
}

impl Default for PointCloudAttributes {
    fn default() -> Self {
        Self {
            classification: true,
            intensity: true,
            return_number: false,
            number_of_returns: false,
            point_source_id: false,
            user_data: false,
            gps_time: false,
        }
    }
}

fn glob_match(pat: &str, text: &str) -> bool {
    if pat == "*" || pat == "all" {
        return true;
    }
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == text;
    }
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !text.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == parts.len() - 1 {
            return text[pos..].ends_with(part);
        } else if let Some(found) = text[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    true
}

impl PointCloudAttributes {
    /// Parse a comma-separated attribute list supporting `all` and `*` wildcards
    /// (e.g. `"*"`, `"all"`, `"classification,return_*,gps_time"`).
    pub fn from_spec(spec: &str) -> Self {
        let mut out = Self {
            classification: false,
            intensity: false,
            return_number: false,
            number_of_returns: false,
            point_source_id: false,
            user_data: false,
            gps_time: false,
        };
        for raw in spec.split(',') {
            let p = raw.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            if glob_match(&p, "classification") {
                out.classification = true;
            }
            if glob_match(&p, "intensity") {
                out.intensity = true;
            }
            if glob_match(&p, "return_number") {
                out.return_number = true;
            }
            if glob_match(&p, "number_of_returns") {
                out.number_of_returns = true;
            }
            if glob_match(&p, "point_source_id") {
                out.point_source_id = true;
            }
            if glob_match(&p, "user_data") {
                out.user_data = true;
            }
            if glob_match(&p, "gps_time") {
                out.gps_time = true;
            }
        }
        out
    }

    /// Return `true` if at least one attribute is enabled.
    pub fn any_enabled(&self) -> bool {
        self.classification
            || self.intensity
            || self.return_number
            || self.number_of_returns
            || self.point_source_id
            || self.user_data
            || self.gps_time
    }
}

/// Configuration for [`build_pointcloud_pyramid`].
#[derive(Debug, Clone)]
pub struct PointCloudConfig {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub output_format: OutputFormat,
    pub source_srs: Option<String>,
    pub leaf_zoom: u8,
    pub lod_levels: u8,
    pub max_points_per_tile: usize,
    pub vertical_datum: VerticalDatumMode,
    pub geoid_grid: Option<PathBuf>,
    pub vertical_shift: f64,
    pub gzip: bool,
    pub compression: crate::meshopt_codec::MeshCompression,
    /// Desired metric precision (meters) when `--compression draco` is active (default: `0.005`).
    pub draco_precision_meters: f32,
    /// Drop ASPRS `classification` from `EXT_structural_metadata` (default: `false`).
    pub discard_classification: bool,
    /// Drop `intensity` from `EXT_structural_metadata` (default: `false`).
    pub discard_intensity: bool,
    /// Drop vertex `COLOR_0` attribute (default: `false`).
    pub discard_rgb: bool,
    /// Optional attribute selection spec (`"*"`, `"all"`, or comma-separated wildcards like `"return_*,gps_time"`).
    pub attributes_spec: Option<String>,
    /// Emit `3DTILES_implicit_tiling` (`.subtree`) when `output_format == OutputFormat::Dir` (default: `false`).
    pub implicit_tiling: bool,
    pub workers: Option<usize>,
}

impl Default for PointCloudConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./output/pointcloud.sqlite"),
            output_format: OutputFormat::Sqlite,
            source_srs: None,
            leaf_zoom: 16,
            lod_levels: 4,
            max_points_per_tile: 65_536,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
            gzip: true,
            compression: crate::meshopt_codec::MeshCompression::Quantize,
            draco_precision_meters: 0.005,
            discard_classification: false,
            discard_intensity: false,
            discard_rgb: false,
            attributes_spec: None,
            implicit_tiling: false,
            workers: None,
        }
    }
}

/// Summary metrics returned by [`build_pointcloud_pyramid`].
#[derive(Debug, Clone)]
pub struct PointCloudStats {
    pub files_processed: usize,
    pub points_total: u64,
    pub tiles_written: u64,
    pub total_bytes: u64,
    pub bounds: [f64; 4],
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LasPoint {
    pub lon: f64,
    pub lat: f64,
    pub z_m: f64,
    pub rgb: [u8; 3],
    pub classification: u8,
    pub intensity: u16,
    pub return_number: u8,
    pub number_of_returns: u8,
    pub user_data: u8,
    pub point_source_id: u16,
    pub gps_time: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct LasHeader {
    pub version_minor: u8,
    pub point_offset: u64,
    pub point_format: u8,
    pub is_laszip: bool,
    pub point_record_len: u16,
    pub point_count: u64,
    pub scale: [f64; 3],
    pub offset: [f64; 3],
    pub vlr_wkt: Option<String>,
    pub laz_vlr: Option<Vec<u8>>,
}

/// Build an OGC 3D Tiles 1.1 point cloud pyramid (`.glb` `POINTS` + `EXT_structural_metadata`)
/// from one or more `.las` / `.laz` / `.copc.laz` / `.e57` files using bounded-RAM out-of-core streaming.
pub fn build_pointcloud_pyramid(cfg: &PointCloudConfig) -> Result<PointCloudStats> {
    let t0 = Instant::now();
    if cfg.inputs.is_empty() {
        bail!("build-pointcloud requires at least one .las/.laz/.e57 input");
    }
    let files = io::collect_pointcloud_files(&cfg.inputs)?;
    if files.is_empty() {
        bail!("No .las/.laz/.e57 files found in provided inputs");
    }

    let geoid = if cfg.vertical_datum == VerticalDatumMode::Wgs84 || cfg.geoid_grid.is_some() {
        Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
    } else {
        None
    };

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

    // Out-of-core spill directory next to output (auto-removed on drop)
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
    let spill_dir = spill_base.join(format!(".pc_spill_{}_{}", std::process::id(), stamp));
    std::fs::create_dir_all(&spill_dir)?;
    let _spill_guard = spill::SpillDirGuard(spill_dir.clone());

    let mut shard_paths = Vec::with_capacity(spill::NUM_SHARDS);
    let mut shard_writers = Vec::with_capacity(spill::NUM_SHARDS);
    for s in 0..spill::NUM_SHARDS {
        let sp = spill_dir.join(format!("shard_{s:02}.bin"));
        let f = File::create(&sp)?;
        shard_paths.push(sp);
        shard_writers.push(Mutex::new(BufWriter::with_capacity(64 * 1024, f)));
    }

    let global_idx = AtomicU64::new(0);
    let global_stats = Mutex::new((
        [180.0_f64, 90.0, -180.0, -90.0],
        f64::INFINITY,
        f64::NEG_INFINITY,
        0u64,
    ));

    // Pass 1: Stream all .las/.laz files in parallel into 64 ancestor-aligned disk spill shards
    pool.install(|| {
        files.par_iter().try_for_each(|f| -> Result<()> {
            let mut local_bufs: Vec<Vec<u8>> = (0..spill::NUM_SHARDS)
                .map(|_| Vec::with_capacity(64 * SPILL_REC_BYTES))
                .collect();
            let mut l_bounds = [180.0_f64, 90.0, -180.0, -90.0];
            let mut l_min_z = f64::INFINITY;
            let mut l_max_z = f64::NEG_INFINITY;
            let mut l_count = 0u64;

            io::stream_points(
                f,
                cfg.source_srs.as_deref(),
                geoid.as_deref(),
                cfg.vertical_shift,
                |batch| {
                    let base_idx = global_idx.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    for (offset, p) in batch.iter().enumerate() {
                        let idx = (base_idx + offset as u64) as usize;
                        l_bounds[0] = l_bounds[0].min(p.lon);
                        l_bounds[1] = l_bounds[1].min(p.lat);
                        l_bounds[2] = l_bounds[2].max(p.lon);
                        l_bounds[3] = l_bounds[3].max(p.lat);
                        l_min_z = l_min_z.min(p.z_m);
                        l_max_z = l_max_z.max(p.z_m);
                        l_count += 1;

                        let mut assigned_z = leaf_z;
                        for step in 0..(lods - 1) {
                            let stride = 1usize << ((lods - 1 - step) * 2);
                            if idx.is_multiple_of(stride) {
                                assigned_z = min_z + step;
                                break;
                            }
                        }
                        let (tx, ty) = math::lon_lat_to_tile_xy(p.lon, p.lat, assigned_z);
                        let coord = TileCoord::new(assigned_z, tx, ty);
                        let shard = spill::ancestor_shard_index(coord, min_z);
                        let buf = &mut local_bufs[shard];
                        spill::encode_spill_record(buf, coord, p);
                        if buf.len() >= 128 * SPILL_REC_BYTES {
                            let mut w = shard_writers[shard].lock().unwrap();
                            w.write_all(buf)?;
                            buf.clear();
                        }
                    }
                    Ok(())
                },
            )?;

            for (shard, buf) in local_bufs.iter_mut().enumerate() {
                if !buf.is_empty() {
                    let mut w = shard_writers[shard].lock().unwrap();
                    w.write_all(buf)?;
                    buf.clear();
                }
            }
            if l_count > 0 {
                let mut gs = global_stats.lock().unwrap();
                gs.0[0] = gs.0[0].min(l_bounds[0]);
                gs.0[1] = gs.0[1].min(l_bounds[1]);
                gs.0[2] = gs.0[2].max(l_bounds[2]);
                gs.0[3] = gs.0[3].max(l_bounds[3]);
                gs.1 = gs.1.min(l_min_z);
                gs.2 = gs.2.max(l_max_z);
                gs.3 += l_count;
            }
            Ok(())
        })
    })?;

    for w in &shard_writers {
        w.lock().unwrap().flush()?;
    }
    drop(shard_writers);

    let (g_bounds, g_min_z, g_max_z, points_total) = *global_stats.lock().unwrap();
    if points_total == 0 {
        bail!("No valid points loaded from point cloud inputs");
    }

    struct EncodedPcTile {
        coord: TileCoord,
        center: [f64; 3],
        min_z: f64,
        max_z: f64,
        payload: Vec<u8>,
    }

    let mut sqlite_sink = match cfg.output_format {
        OutputFormat::Sqlite => Some(SqliteSink::open(&cfg.output)?),
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output)?;
            None
        }
    };

    let mut tile_map: BTreeMap<TileCoord, lod::PcTileMeta> = BTreeMap::new();
    let mut needed_nodes: BTreeSet<TileCoord> = BTreeSet::new();
    let mut total_bytes = 0u64;
    let mut tiles_written = 0u64;

    // Pass 2: Process one shard at a time (bounded RAM) -> parallel GLB encoding -> stream to sink
    for sp in &shard_paths {
        let meta = std::fs::metadata(sp)?;
        if meta.len() == 0 {
            let _ = std::fs::remove_file(sp);
            continue;
        }
        let mut tiles: BTreeMap<TileCoord, Vec<LasPoint>> = BTreeMap::new();
        {
            let f = File::open(sp)?;
            let mut r = BufReader::with_capacity(512 * 1024, f);
            let mut rec = [0u8; SPILL_REC_BYTES];
            loop {
                match r.read_exact(&mut rec) {
                    Ok(()) => {
                        let (coord, p) = spill::decode_spill_record(&rec);
                        let can_keep = coord.z == leaf_z
                            || tiles
                                .get(&coord)
                                .is_none_or(|v| v.len() < cfg.max_points_per_tile);
                        if can_keep {
                            tiles.entry(coord).or_default().push(p);
                        } else {
                            let (ltx, lty) = math::lon_lat_to_tile_xy(p.lon, p.lat, leaf_z);
                            tiles
                                .entry(TileCoord::new(leaf_z, ltx, lty))
                                .or_default()
                                .push(p);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let _ = std::fs::remove_file(sp);

        let tile_list: Vec<(TileCoord, Vec<LasPoint>)> = tiles.into_iter().collect();
        let encoded: Vec<EncodedPcTile> = pool.install(|| {
            tile_list
                .par_iter()
                .map(|(coord, pts)| {
                    let b = coord.bounds();
                    let (clon, clat) = b.center();
                    let mut t_min_z = f64::INFINITY;
                    let mut t_max_z = f64::NEG_INFINITY;
                    for p in pts {
                        t_min_z = t_min_z.min(p.z_m);
                        t_max_z = t_max_z.max(p.z_m);
                    }
                    let center = geodetic_to_ecef(clon, clat, 0.5 * (t_min_z + t_max_z));
                    let mut attrs = cfg
                        .attributes_spec
                        .as_deref()
                        .map(PointCloudAttributes::from_spec)
                        .unwrap_or_default();
                    if cfg.discard_classification {
                        attrs.classification = false;
                    }
                    if cfg.discard_intensity {
                        attrs.intensity = false;
                    }
                    let glb = glb::encode_pointcloud_glb_with_options(
                        pts,
                        center,
                        &glb::PointCloudGlbOptions {
                            compression: cfg.compression,
                            draco_precision_meters: cfg.draco_precision_meters,
                            attributes: attrs,
                            discard_rgb: cfg.discard_rgb,
                        },
                    )?;
                    let payload = if cfg.gzip {
                        gzip_compress_if_beneficial(&glb, 9, GZIP_MIN_SIZE)?
                    } else {
                        glb
                    };
                    Ok(EncodedPcTile {
                        coord: *coord,
                        center,
                        min_z: t_min_z,
                        max_z: t_max_z,
                        payload,
                    })
                })
                .collect::<Result<Vec<_>>>()
        })?;

        let mut sink_batch: Vec<(TileCoord, Vec<u8>)> = Vec::with_capacity(encoded.len());
        for t in encoded {
            let rel_uri = format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y);
            total_bytes += t.payload.len() as u64;
            tiles_written += 1;
            let b = t.coord.bounds();
            tile_map.insert(
                t.coord,
                lod::PcTileMeta {
                    center: t.center,
                    region: math::bounds_to_region(&b, t.min_z, t.max_z),
                    rel_uri,
                },
            );
            let mut cur = t.coord;
            needed_nodes.insert(cur);
            while cur.z > min_z {
                cur = TileCoord::new(cur.z - 1, cur.x / 2, cur.y / 2);
                if !needed_nodes.insert(cur) {
                    break;
                }
            }
            if sqlite_sink.is_some() {
                sink_batch.push((t.coord, t.payload));
            } else {
                let p = cfg
                    .output
                    .join(format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y));
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(p, &t.payload)?;
            }
        }
        if let Some(ref mut sink) = sqlite_sink {
            sink.write_batch(sink_batch)?;
        }
    }

    let root_children: Vec<lod::PcTileNode> = needed_nodes
        .iter()
        .copied()
        .filter(|c| c.z == min_z)
        .map(|c| lod::build_pc_node(c, min_z, &needed_nodes, &tile_map))
        .collect();

    let root = if cfg.implicit_tiling && cfg.output_format == OutputFormat::Dir {
        let coords: Vec<TileCoord> = tile_map.keys().copied().collect();
        crate::implicit_tiling::write_implicit_quadtree_dir(
            &cfg.output,
            &coords,
            g_min_z - 1.0,
            g_max_z + 1.0,
            1024.0,
        )?
    } else {
        json!({
            "asset": { "version": "1.1", "gltfUpAxis": "Y" },
            "geometricError": 2048.0,
            "root": {
                "boundingVolume": {
                    "region": math::bounds_to_region(&GeoBounds::new(g_bounds[0], g_bounds[1], g_bounds[2], g_bounds[3]), g_min_z, g_max_z)
                },
                "geometricError": 1024.0,
                "refine": "ADD",
                "children": root_children
            }
        })
    };
    let tileset_str = serde_json::to_string_pretty(&root)?;

    match cfg.output_format {
        OutputFormat::Dir => {
            std::fs::write(cfg.output.join("tileset.json"), &tileset_str)?;
        }
        OutputFormat::Sqlite => {
            if let Some(mut sink) = sqlite_sink {
                sink.flush()?;
                drop(sink);
            }
            let conn = Connection::open(&cfg.output)?;
            let bounds_csv = format!(
                "{},{},{},{}",
                g_bounds[0], g_bounds[1], g_bounds[2], g_bounds[3]
            );
            for (k, v) in [
                ("name", "tin-3dtiles-pointcloud"),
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
        }
    }

    Ok(PointCloudStats {
        files_processed: files.len(),
        points_total,
        tiles_written,
        total_bytes,
        bounds: g_bounds,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}
