//! Standalone, memory-frugal `.osm.pbf` reader (`Node` / `DenseNodes` / `Way` / `Relation`).
//!
//! ## How `.osm.pbf` Works (For Beginners)
//! OpenStreetMap PBF files store **Nodes** (lat/lon points), **Ways** (ordered lists of node IDs
//! forming roads or building polygons), and **Relations** (groups of ways forming multipolygons with
//! outer/inner rings). Because a Way only references node IDs (not coordinates), this crate reads
//! the file in 3 fast parallel passes instead of loading billions of nodes into RAM:
//! 1. **Pass 1 (+ 1b):** Find matching Ways and Relations, and record which node IDs they actually need.
//! 2. **Pass 2:** Scan Node blocks and store *only* the needed coordinates in `PagedCoords` (`O(1)` lookup).
//! 3. **Pass 3:** Replace node IDs with `(lon, lat)` coordinates and stitch Relation rings into polygons.
//!
//! Designed to be shared across pipelines (`build-vector`, `build3dtiles`, `build-mapsforge`, and `build-geocoder`):
//! - `pbf`: sequential `BlobHeader` offset scan, lock-free positional reads (`PbfFile`),
//!   per-thread decompression (`libdeflate` when enabled, reusable `flate2::Decompress`
//!   otherwise), and lazy `StringTable` decoding.
//! - `filter`: [`OsmTagFilter`] rule evaluation directly on borrowed `StringTable` slices
//!   before allocating attribute strings.
//! - `index`: sparse `O(1)` `PagedBitset` and `PagedCoords` tables so planet/country
//!   extracts do not keep all nodes in a `HashMap`.
//! - `decode`: Pass 1/1b/2 block decoders and Pass 3 `Way`/`Relation` ring stitching.

mod decode;
mod filter;
mod index;
mod pbf;
#[cfg(test)]
mod tests;

pub use filter::{OsmBbox, OsmFeature, OsmGeom, OsmGeomFilter, OsmTagFilter, OsmTagRule};

use anyhow::{Context, Result};
use decode::{
    parse_nodes_in_block, parse_rel_way_refs_in_block, parse_ways_and_rels_in_block,
    resolve_relation_batch, resolve_way_batch, BlobKinds, PendingRelation, PendingWay,
};
use index::{PagedBitset, PagedCoords};
use pbf::{
    parse_primitive_block, read_decompress_blob_into, scan_osm_data_blobs, BlobIndex, BlobScratch,
    PbfFile,
};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::time::Instant;

/// Stream an `.osm.pbf` file in batches of up to `batch_size` [`OsmFeature`]s.
///
/// Pipeline stages:
/// 1. Sequential `BlobHeader` scan (`scan_osm_data_blobs`).
/// 2. **Pass 1** (parallel): scan matching `Way`s, multipolygon/boundary `Relation`s, and
///    per-blob presence flags (`BlobKinds`).
/// 3. **Pass 1b** (parallel, only if relations matched): fetch member `Way` node-ID lists.
/// 4. **Pass 2** (parallel, node-bearing blobs only): populate `PagedCoords` and emit matching
///    POI `Point` batches to `on_batch`.
/// 5. **Pass 3** (parallel): resolve `Way`s and stitch `Relation` rings in batches of
///    `batch_size` and invoke `on_batch`.
///
/// Parameters:
/// - `path`: path to the input `.osm.pbf` file.
/// - `filter`: tag and geometry extraction rules (`OsmTagFilter`).
/// - `bbox`: optional WGS84 bounding box filter.
/// - `batch_size`: maximum number of features passed to each `on_batch` invocation (clamped ≥ 1).
/// - `on_batch`: consumer callback receiving resolved `Vec<OsmFeature>` batches.
pub fn read_osm_pbf_batched<F>(
    path: &Path,
    filter: &OsmTagFilter,
    bbox: Option<OsmBbox>,
    batch_size: usize,
    mut on_batch: F,
) -> Result<()>
where
    F: FnMut(Vec<OsmFeature>) -> Result<()>,
{
    let t_total = Instant::now();
    let file = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let blobs = scan_osm_data_blobs(&file)?;
    log::info!(
        "[cesium-osm] '{}': {} data blobs scanned ({:.1}s)",
        path.display(),
        blobs.len(),
        t_total.elapsed().as_secs_f64()
    );
    if blobs.is_empty() {
        return Ok(());
    }
    let pbf = PbfFile::new(&file);
    let batch_size = batch_size.max(1);

    let need_ways = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| r.geometry != OsmGeomFilter::Point);
    let need_rels = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Polygon));
    let has_point_rules = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Point));

    // Pass 1: parallel scan of matching ways & multipolygon relations + per-blob kind mask.
    let mut pending_ways: Vec<PendingWay> = Vec::new();
    let mut pending_rels: Vec<PendingRelation> = Vec::new();
    let mut blob_kinds: Vec<BlobKinds> = Vec::new();
    if need_ways || need_rels {
        log::info!(
            "[cesium-osm] Pass 1/3 (ways & relations): scanning {} blobs...",
            blobs.len()
        );
        let t_p1 = Instant::now();
        let pass1 = blobs
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_ways_and_rels_in_block(&blk, filter, need_ways, need_rels)
            })
            .collect::<Result<Vec<_>>>()?;
        blob_kinds.reserve(pass1.len());
        for (kinds, ways, rels) in pass1 {
            blob_kinds.push(kinds);
            pending_ways.extend(ways);
            pending_rels.extend(rels);
        }
        log::info!(
            "[cesium-osm] Pass 1/3 done in {:.1}s: {} ways, {} relations",
            t_p1.elapsed().as_secs_f64(),
            pending_ways.len(),
            pending_rels.len()
        );
    }

    // Pass 1b (only if multipolygon relations matched): fetch node refs of member ways.
    let mut rel_way_refs: HashMap<i64, Vec<i64>> = HashMap::new();
    if !pending_rels.is_empty() {
        let mut needed_rel_ways = PagedBitset::default();
        for r in &pending_rels {
            for &wid in r.outer_way_ids.iter().chain(&r.inner_way_ids) {
                if wid >= 0 {
                    needed_rel_ways.insert(wid as u64);
                }
            }
        }
        let way_blobs: Vec<&BlobIndex> = blobs
            .iter()
            .zip(&blob_kinds)
            .filter_map(|(b, k)| if k.has_ways { Some(b) } else { None })
            .collect();
        log::info!(
            "[cesium-osm] Pass 1b/3 (relation member ways): scanning {} way blobs...",
            way_blobs.len()
        );
        let t_p1b = Instant::now();
        let rel_way_chunks = way_blobs
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_rel_way_refs_in_block(&blk, &needed_rel_ways)
            })
            .collect::<Result<Vec<_>>>()?;
        for chunk in rel_way_chunks {
            for (wid, refs) in chunk {
                rel_way_refs.insert(wid, refs);
            }
        }
        log::info!(
            "[cesium-osm] Pass 1b/3 done in {:.1}s: {} member ways resolved",
            t_p1b.elapsed().as_secs_f64(),
            rel_way_refs.len()
        );
    }

    let mut needed_nodes = PagedBitset::default();
    for w in &pending_ways {
        for &r in &w.refs {
            if r >= 0 {
                needed_nodes.insert(r as u64);
            }
        }
    }
    for refs in rel_way_refs.values() {
        for &r in refs {
            if r >= 0 {
                needed_nodes.insert(r as u64);
            }
        }
    }

    if !has_point_rules && needed_nodes.is_empty() {
        return Ok(());
    }

    // Pass 2: parallel scan of node-bearing blobs into O(1) PagedCoords + streaming POI batches.
    let node_blobs: Vec<&BlobIndex> = if blob_kinds.is_empty() {
        blobs.iter().collect()
    } else {
        blobs
            .iter()
            .zip(&blob_kinds)
            .filter_map(|(b, k)| if k.has_nodes { Some(b) } else { None })
            .collect()
    };
    log::info!(
        "[cesium-osm] Pass 2/3 (nodes): scanning {} node blobs...",
        node_blobs.len()
    );
    let t_p2 = Instant::now();
    let mut last_p2_log = Instant::now();
    let mut scanned_node_blobs = 0usize;
    let mut coords = PagedCoords::default();
    let mut point_buf: Vec<OsmFeature> = Vec::new();
    for blob_chunk in node_blobs.chunks(256) {
        let node_results = blob_chunk
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_nodes_in_block(&blk, filter, &needed_nodes, bbox)
            })
            .collect::<Result<Vec<_>>>()?;

        for (c, pts) in node_results {
            for (id, lon_e7, lat_e7) in c {
                coords.insert(id, lon_e7, lat_e7);
            }
            if !pts.is_empty() {
                point_buf.extend(pts);
                while point_buf.len() >= batch_size {
                    let rest = point_buf.split_off(batch_size);
                    let emit = std::mem::replace(&mut point_buf, rest);
                    on_batch(emit)?;
                }
            }
        }
        scanned_node_blobs += blob_chunk.len();
        if last_p2_log.elapsed().as_secs() >= 5 && scanned_node_blobs < node_blobs.len() {
            log::info!(
                "[cesium-osm] Pass 2/3: {}/{} node blobs ({:.0}%)",
                scanned_node_blobs,
                node_blobs.len(),
                100.0 * scanned_node_blobs as f64 / node_blobs.len().max(1) as f64
            );
            last_p2_log = Instant::now();
        }
    }
    if !point_buf.is_empty() {
        on_batch(point_buf)?;
    }
    drop(needed_nodes);
    log::info!(
        "[cesium-osm] Pass 2/3 done in {:.1}s",
        t_p2.elapsed().as_secs_f64()
    );

    // Pass 3: resolve ways and multipolygon relations in batches via O(1) PagedCoords.
    log::info!(
        "[cesium-osm] Pass 3/3 (geometry resolution): {} ways, {} relations...",
        pending_ways.len(),
        pending_rels.len()
    );
    let t_p3 = Instant::now();
    while !pending_ways.is_empty() {
        let take = pending_ways.len().min(batch_size);
        let tail = pending_ways.split_off(pending_ways.len() - take);
        let resolved = resolve_way_batch(tail, &coords, bbox);
        if !resolved.is_empty() {
            on_batch(resolved)?;
        }
    }
    while !pending_rels.is_empty() {
        let take = pending_rels.len().min(batch_size);
        let tail = pending_rels.split_off(pending_rels.len() - take);
        let resolved = resolve_relation_batch(tail, &rel_way_refs, &coords, bbox);
        if !resolved.is_empty() {
            on_batch(resolved)?;
        }
    }
    log::info!(
        "[cesium-osm] Pass 3/3 done in {:.1}s (total PBF read: {:.1}s)",
        t_p3.elapsed().as_secs_f64(),
        t_total.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Read an entire `.osm.pbf` file into memory using [`OsmTagFilter`] and an optional WGS84
/// `bbox`.
///
/// Convenience wrapper over [`read_osm_pbf_batched`] for pipelines (`build-vector`,
/// `build3dtiles`) that process all extracted features together.
pub fn read_osm_pbf(
    path: &Path,
    filter: &OsmTagFilter,
    bbox: Option<OsmBbox>,
) -> Result<Vec<OsmFeature>> {
    let mut all = Vec::new();
    read_osm_pbf_batched(path, filter, bbox, usize::MAX, |batch| {
        all.extend(batch);
        Ok(())
    })?;
    Ok(all)
}
