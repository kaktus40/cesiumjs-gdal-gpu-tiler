//! Pass 2 of the splat pipeline: read each spill shard, encode tiles (parallel
//! across shards and within shards), and merge per-shard results.
//!
//! Extracted from `mod.rs` to keep that orchestrator under the AGENTS.md 600-line
//! target. Public surface is `run_pass2` plus the helpers it needs.

use super::glb::{encode_splats_glb_with_options, SplatTileRecord};
use super::io::sh_coeffs_per_channel;
use super::lod::{
    bounds_to_region, voxel_cluster_splats, EncodedMeta, SplatContent, SplatRegion, SplatTileNode,
};
use super::math::tile_enu_to_ecef_transform;
use super::spill::{read_spill_record, spill_record_byte_len};
use super::{SplatConfig, SplatRefineMode};
use crate::ellipsoid::geodetic_to_ecef;
use crate::gzip_fast::{gzip_compress_if_beneficial, GZIP_MIN_SIZE};
use crate::storage::OutputFormat;
use crate::tiling::TileCoord;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::PathBuf;

/// Ready-to-write tile payload produced by parallel `.glb` encoding in Pass 2.
pub(super) struct EncodedSplatTile {
    /// Tile coordinate `(z, x, y)`.
    pub(super) coord: TileCoord,
    /// Tile center longitude (degrees).
    pub(super) center_lon: f64,
    /// Tile center latitude (degrees).
    pub(super) center_lat: f64,
    /// Tile center WGS84 ECEF position `(X, Y, Z)` meters.
    pub(super) center: [f64; 3],
    /// ECEF bounding-box diagonal in meters.
    pub(super) diag_m: f64,
    /// Minimum WGS84 height among splats in the tile.
    pub(super) min_alt: f64,
    /// Maximum WGS84 height among splats in the tile.
    pub(super) max_alt: f64,
    /// Ready-to-write `.glb` bytes (gzipped when `cfg.gzip` is true).
    pub(super) payload: Vec<u8>,
    /// Direct child tile coordinates used when constructing `REPLACE` hierarchies.
    pub(super) children_coords: Vec<TileCoord>,
}

/// Encode a single tile's Gaussians into a `.glb` (and optional gzip) payload with tight spatial metadata.
pub(super) fn encode_splat_tile_job(
    coord: TileCoord,
    splats: &[SplatTileRecord],
    children_coords: Vec<TileCoord>,
    out_sh_deg: u8,
    spz_only: bool,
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
    let glb = encode_splats_glb_with_options(splats, clon, clat, center, out_sh_deg, spz_only)?;
    let payload = if gzip {
        gzip_compress_if_beneficial(&glb, 9, GZIP_MIN_SIZE)?
    } else {
        glb
    };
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

/// Merged Pass 2 result handed back to the orchestrator.
pub(super) struct Pass2Result {
    /// Total compressed/uncompressed `.glb` payload bytes written.
    pub(super) total_bytes: u64,
    /// Total `.glb` tiles written across all shards.
    pub(super) tiles_written: u64,
    /// Encoded tile payloads pending the SQLite sink.
    pub(super) sink_batch: Vec<(TileCoord, Vec<u8>)>,
    /// REPLACE-mode tile metadata keyed by tile coordinate.
    pub(super) replace_meta: BTreeMap<TileCoord, EncodedMeta>,
    /// ADD-mode parent nodes discovered across shards.
    pub(super) add_nodes: Vec<SplatTileNode>,
}

/// Run Pass 2: parallel shard encoding + sequential merge.
pub(super) fn run_pass2(
    cfg: &SplatConfig,
    pool: &rayon::ThreadPool,
    shard_paths: &[PathBuf],
) -> Result<Pass2Result> {
    let leaf_z = cfg.leaf_zoom.max(4);
    let lods = cfg.lod_levels.clamp(1, 6);
    let min_z = leaf_z.saturating_sub(lods - 1);
    let max_cap = cfg.max_splats_per_tile.max(64);
    let out_sh_deg = cfg.sh_degree.min(3);
    let sh_rest_len = sh_coeffs_per_channel(cfg.sh_degree);
    let spill_rec_bytes = spill_record_byte_len(sh_rest_len);
    let use_sqlite_sink = matches!(cfg.output_format, OutputFormat::Sqlite);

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
                                splats.select_nth_unstable_by(max_cap, |a, b| {
                                    b.importance.total_cmp(&a.importance)
                                });
                                splats.truncate(max_cap);
                                splats.sort_by(|a, b| b.importance.total_cmp(&a.importance));
                            }
                            encode_splat_tile_job(
                                coord,
                                &splats,
                                Vec::new(),
                                out_sh_deg,
                                cfg.spz_only,
                                cfg.gzip,
                            )
                        })
                        .collect::<Result<Vec<_>>>()
                        .ok()?,
                    SplatRefineMode::Replace => {
                        let mut level_tiles: BTreeMap<TileCoord, Vec<SplatTileRecord>> =
                            tiles_by_coord
                                .into_iter()
                                .map(|(coord, mut splats)| {
                                    if splats.len() > max_cap {
                                        splats.select_nth_unstable_by(max_cap, |a, b| {
                                            b.importance.total_cmp(&a.importance)
                                        });
                                        splats.truncate(max_cap);
                                        splats
                                            .sort_by(|a, b| b.importance.total_cmp(&a.importance));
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
                                encode_splat_tile_job(
                                    c,
                                    s,
                                    Vec::new(),
                                    out_sh_deg,
                                    cfg.spz_only,
                                    cfg.gzip,
                                )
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
                                        cfg.spz_only,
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

                    if use_sqlite_sink {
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

    Ok(Pass2Result {
        total_bytes,
        tiles_written,
        sink_batch,
        replace_meta,
        add_nodes,
    })
}
