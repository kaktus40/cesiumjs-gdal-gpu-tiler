//! OSM primitive block decoders (Pass 1, 1b, 2) and Pass 3 geometry resolvers.
//!
//! Responsibilities:
//! - Pass 1 (`parse_ways_and_rels_in_block`): extract matching `Way`s, multipolygon/boundary
//!   `Relation`s, and per-blob presence flags (`BlobKinds`).
//! - Pass 1b (`parse_rel_way_refs_in_block`): fetch node ID sequences for member `Way`s of
//!   matched `Relation`s.
//! - Pass 2 (`parse_nodes_in_block`): collect `(id, lon_e7, lat_e7)` for referenced vertices
//!   and emit matching POI `Point` features.
//! - Pass 3 (`resolve_way_batch`, `resolve_relation_batch`): resolve `Way`s and stitch
//!   `Relation` outer/inner rings into [`OsmFeature`]s via `O(1)` [`PagedCoords`].

use crate::filter::{
    in_bbox, is_polygon_way, is_polygon_way_tags, OsmBbox, OsmFeature, OsmGeom, OsmGeomFilter,
    OsmTagFilter,
};
use crate::index::{PagedBitset, PagedCoords};
use crate::pbf::{read_packed_sint64_into, read_packed_u32_into, zigzag64, ParsedBlock, PbReader};
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;

/// Per-blob primitive presence flags recorded during Pass 1 so Pass 1b and Pass 2 skip
/// irrelevant blobs.
#[derive(Default, Clone, Copy)]
pub(crate) struct BlobKinds {
    pub(crate) has_nodes: bool,
    pub(crate) has_ways: bool,
}

/// Unresolved `Way` matched in Pass 1 awaiting Pass 3 node coordinate lookup.
pub(crate) struct PendingWay {
    pub(crate) id: i64,
    pub(crate) source_layer: String,
    pub(crate) refs: Vec<i64>,
    pub(crate) attrs: Vec<(String, String)>,
}

/// Unresolved multipolygon/boundary `Relation` matched in Pass 1 awaiting Pass 1b member
/// way refs and Pass 3 ring stitching.
pub(crate) struct PendingRelation {
    pub(crate) id: i64,
    pub(crate) source_layer: String,
    pub(crate) outer_way_ids: Vec<i64>,
    pub(crate) inner_way_ids: Vec<i64>,
    pub(crate) attrs: Vec<(String, String)>,
}

/// Pass 1: decode matching `Way`s and multipolygon/boundary `Relation`s in a `PrimitiveBlock`
/// and record whether the blob contains `Node`/`DenseNodes` or `Way` groups.
///
/// `block.decode_strings` is called lazily only when a `Way` or `Relation` is encountered.
///
/// - `block`: decompressed `PrimitiveBlock` header & groups.
/// - `filter`: tag/geometry rules to evaluate.
/// - `need_ways`: `true` if any rule accepts `Line`, `Polygon`, or `Any`.
/// - `need_rels`: `true` if any rule accepts `Polygon` or `Any`.
pub(crate) fn parse_ways_and_rels_in_block(
    block: &ParsedBlock<'_>,
    filter: &OsmTagFilter,
    need_ways: bool,
    need_rels: bool,
) -> Result<(BlobKinds, Vec<PendingWay>, Vec<PendingRelation>)> {
    let mut kinds = BlobKinds::default();
    let mut ways = Vec::new();
    let mut rels = Vec::new();
    let mut strings = Vec::new();
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    let mut refs = Vec::new();
    let mut roles_sid = Vec::new();
    let mut memids = Vec::new();
    let mut types = Vec::new();

    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            match (fld, wt) {
                (1, 2) | (2, 2) => {
                    kinds.has_nodes = true;
                    pb.skip_field(wt)?;
                }
                (3, 2) => {
                    kinds.has_ways = true;
                    if !need_ways {
                        pb.skip_field(wt)?;
                        continue;
                    }
                    block.decode_strings(&mut strings)?;
                    let w_buf = pb.read_bytes()?;
                    let mut wpb = PbReader::new(w_buf);
                    let mut id = 0i64;
                    keys.clear();
                    vals.clear();
                    refs.clear();
                    while !wpb.eof() {
                        let (wf, ww) = wpb.read_key()?;
                        match (wf, ww) {
                            (1, 0) => id = wpb.read_varint()? as i64,
                            (2, 2) => read_packed_u32_into(wpb.read_bytes()?, &mut keys)?,
                            (3, 2) => read_packed_u32_into(wpb.read_bytes()?, &mut vals)?,
                            (8, 2) => read_packed_sint64_into(wpb.read_bytes()?, &mut refs)?,
                            _ => wpb.skip_field(ww)?,
                        }
                    }
                    if refs.len() < 2 || keys.len() != vals.len() {
                        continue;
                    }
                    for i in 1..refs.len() {
                        refs[i] += refs[i - 1];
                    }
                    let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                        Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                    });
                    let poly = is_polygon_way_tags(&refs, tag_iter.clone());
                    let geom_hint = if poly {
                        OsmGeomFilter::Polygon
                    } else {
                        OsmGeomFilter::Line
                    };
                    if let Some((layers, attrs)) = filter.match_tags(geom_hint, tag_iter) {
                        for sl in layers {
                            ways.push(PendingWay {
                                id,
                                source_layer: sl,
                                refs: refs.clone(),
                                attrs: attrs.clone(),
                            });
                        }
                    }
                }
                (4, 2) if need_rels => {
                    block.decode_strings(&mut strings)?;
                    let r_buf = pb.read_bytes()?;
                    let mut rpb = PbReader::new(r_buf);
                    let mut id = 0i64;
                    keys.clear();
                    vals.clear();
                    roles_sid.clear();
                    memids.clear();
                    types.clear();
                    while !rpb.eof() {
                        let (rf, rw) = rpb.read_key()?;
                        match (rf, rw) {
                            (1, 0) => id = rpb.read_varint()? as i64,
                            (2, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut keys)?,
                            (3, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut vals)?,
                            (8, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut roles_sid)?,
                            (9, 2) => read_packed_sint64_into(rpb.read_bytes()?, &mut memids)?,
                            (10, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut types)?,
                            _ => rpb.skip_field(rw)?,
                        }
                    }
                    if keys.len() != vals.len() || memids.is_empty() {
                        continue;
                    }
                    let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                        Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                    });
                    let is_mp = tag_iter
                        .clone()
                        .any(|(k, v)| k == "type" && (v == "multipolygon" || v == "boundary"));
                    if !is_mp {
                        continue;
                    }
                    let Some((layers, attrs)) = filter.match_tags(OsmGeomFilter::Polygon, tag_iter)
                    else {
                        continue;
                    };
                    let mut outer_way_ids = Vec::new();
                    let mut inner_way_ids = Vec::new();
                    let mut cur_mem = 0i64;
                    let n_mems = roles_sid.len().min(memids.len()).min(types.len());
                    for i in 0..n_mems {
                        cur_mem += memids[i];
                        if types[i] != 1 {
                            continue;
                        }
                        let role = strings.get(roles_sid[i] as usize).copied().unwrap_or("");
                        if role == "inner" {
                            inner_way_ids.push(cur_mem);
                        } else if role == "outer" || role.is_empty() {
                            outer_way_ids.push(cur_mem);
                        }
                    }
                    if outer_way_ids.is_empty() {
                        continue;
                    }
                    for sl in layers {
                        rels.push(PendingRelation {
                            id,
                            source_layer: sl,
                            outer_way_ids: outer_way_ids.clone(),
                            inner_way_ids: inner_way_ids.clone(),
                            attrs: attrs.clone(),
                        });
                    }
                }
                _ => pb.skip_field(wt)?,
            }
        }
    }
    Ok((kinds, ways, rels))
}

/// Pass 1b (executed only when multipolygon relations matched): extract node ID sequences for
/// member ways listed in `needed_rel_ways` without decoding `StringTable` or tags.
pub(crate) fn parse_rel_way_refs_in_block(
    block: &ParsedBlock<'_>,
    needed_rel_ways: &PagedBitset,
) -> Result<Vec<(i64, Vec<i64>)>> {
    let mut out = Vec::new();
    let mut refs = Vec::new();
    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            if fld == 3 && wt == 2 {
                let w_buf = pb.read_bytes()?;
                let mut wpb = PbReader::new(w_buf);
                let mut id = 0i64;
                refs.clear();
                while !wpb.eof() {
                    let (wf, ww) = wpb.read_key()?;
                    match (wf, ww) {
                        (1, 0) => id = wpb.read_varint()? as i64,
                        (8, 2) => read_packed_sint64_into(wpb.read_bytes()?, &mut refs)?,
                        _ => wpb.skip_field(ww)?,
                    }
                }
                if id >= 0 && refs.len() >= 2 && needed_rel_ways.contains(id as u64) {
                    for i in 1..refs.len() {
                        refs[i] += refs[i - 1];
                    }
                    out.push((id, refs.clone()));
                }
            } else {
                pb.skip_field(wt)?;
            }
        }
    }
    Ok(out)
}

/// Pass 2: decode `Node` and `DenseNodes` in `block`, returning:
/// 1. `(id, lon_e7, lat_e7)` for every node marked in `needed_nodes`, and
/// 2. [`OsmFeature`] points matching `filter` inside `bbox`.
///
/// Tag decoding is skipped completely when no rule accepts points, and skipped per-node when
/// outside `bbox`.
#[allow(clippy::type_complexity)]
pub(crate) fn parse_nodes_in_block(
    block: &ParsedBlock<'_>,
    filter: &OsmTagFilter,
    needed_nodes: &PagedBitset,
    bbox: Option<OsmBbox>,
) -> Result<(Vec<(i64, i32, i32)>, Vec<OsmFeature>)> {
    let mut coords = Vec::new();
    let mut points = Vec::new();
    let has_point_rules = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Point));

    let to_e7 = |raw: i64, off: i64| -> (i32, f64) {
        let nano = off + block.granularity * raw;
        ((nano / 100) as i32, nano as f64 * 1e-9)
    };

    let mut strings = Vec::new();
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    let mut ids = Vec::new();
    let mut lats = Vec::new();
    let mut lons = Vec::new();
    let mut kvs: Vec<i32> = Vec::new();
    let mut tag_pairs: Vec<(&str, &str)> = Vec::new();

    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            match (fld, wt) {
                (1, 2) => {
                    // Single Node
                    let n_buf = pb.read_bytes()?;
                    let mut npb = PbReader::new(n_buf);
                    let mut id = 0i64;
                    let mut lat_r = 0i64;
                    let mut lon_r = 0i64;
                    keys.clear();
                    vals.clear();
                    while !npb.eof() {
                        let (nf, nw) = npb.read_key()?;
                        match (nf, nw) {
                            (1, 0) => id = zigzag64(npb.read_varint()?),
                            (2, 2) if has_point_rules => {
                                read_packed_u32_into(npb.read_bytes()?, &mut keys)?
                            }
                            (3, 2) if has_point_rules => {
                                read_packed_u32_into(npb.read_bytes()?, &mut vals)?
                            }
                            (8, 0) => lat_r = zigzag64(npb.read_varint()?),
                            (9, 0) => lon_r = zigzag64(npb.read_varint()?),
                            _ => npb.skip_field(nw)?,
                        }
                    }
                    let (lon_e7, lon) = to_e7(lon_r, block.lon_offset);
                    let (lat_e7, lat) = to_e7(lat_r, block.lat_offset);
                    if id >= 0 && needed_nodes.contains(id as u64) {
                        coords.push((id, lon_e7, lat_e7));
                    }
                    if has_point_rules
                        && !keys.is_empty()
                        && keys.len() == vals.len()
                        && in_bbox(lon, lat, bbox)
                    {
                        block.decode_strings(&mut strings)?;
                        let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                            Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                        });
                        if let Some((layers, attrs)) =
                            filter.match_tags(OsmGeomFilter::Point, tag_iter)
                        {
                            for sl in layers {
                                points.push(OsmFeature {
                                    id,
                                    source_layer: sl,
                                    geom: OsmGeom::Point([lon, lat]),
                                    attrs: attrs.clone(),
                                });
                            }
                        }
                    }
                }
                (2, 2) => {
                    // DenseNodes
                    let d_buf = pb.read_bytes()?;
                    let mut dpb = PbReader::new(d_buf);
                    ids.clear();
                    lats.clear();
                    lons.clear();
                    kvs.clear();
                    while !dpb.eof() {
                        let (df, dw) = dpb.read_key()?;
                        match (df, dw) {
                            (1, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut ids)?,
                            (8, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut lats)?,
                            (9, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut lons)?,
                            (10, 2) if has_point_rules => {
                                let mut kpb = PbReader::new(dpb.read_bytes()?);
                                while !kpb.eof() {
                                    kvs.push(kpb.read_varint()? as i32);
                                }
                            }
                            _ => dpb.skip_field(dw)?,
                        }
                    }
                    if has_point_rules && !kvs.is_empty() {
                        block.decode_strings(&mut strings)?;
                    }
                    let (mut cur_id, mut cur_lat, mut cur_lon) = (0i64, 0i64, 0i64);
                    let mut kv_idx = 0usize;
                    for i in 0..ids.len().min(lats.len()).min(lons.len()) {
                        cur_id += ids[i];
                        cur_lat += lats[i];
                        cur_lon += lons[i];
                        let (lon_e7, lon) = to_e7(cur_lon, block.lon_offset);
                        let (lat_e7, lat) = to_e7(cur_lat, block.lat_offset);
                        if cur_id >= 0 && needed_nodes.contains(cur_id as u64) {
                            coords.push((cur_id, lon_e7, lat_e7));
                        }
                        if !has_point_rules || kvs.is_empty() {
                            continue;
                        }
                        if !in_bbox(lon, lat, bbox) {
                            while kv_idx < kvs.len() {
                                let k = kvs[kv_idx];
                                kv_idx += 1;
                                if k == 0 {
                                    break;
                                }
                                if kv_idx < kvs.len() {
                                    kv_idx += 1;
                                }
                            }
                            continue;
                        }
                        tag_pairs.clear();
                        while kv_idx < kvs.len() {
                            let k = kvs[kv_idx];
                            kv_idx += 1;
                            if k == 0 {
                                break;
                            }
                            if kv_idx < kvs.len() {
                                let v = kvs[kv_idx];
                                kv_idx += 1;
                                if let (Some(&ks), Some(&vs)) =
                                    (strings.get(k as usize), strings.get(v as usize))
                                {
                                    tag_pairs.push((ks, vs));
                                }
                            }
                        }
                        if !tag_pairs.is_empty() {
                            if let Some((layers, attrs)) =
                                filter.match_tags(OsmGeomFilter::Point, tag_pairs.iter().copied())
                            {
                                for sl in layers {
                                    points.push(OsmFeature {
                                        id: cur_id,
                                        source_layer: sl,
                                        geom: OsmGeom::Point([lon, lat]),
                                        attrs: attrs.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
                _ => pb.skip_field(wt)?,
            }
        }
    }
    Ok((coords, points))
}

/// Pass 3: resolve a batch of [`PendingWay`]s into [`OsmFeature`]s in parallel using `O(1)`
/// lookups against `coords`, applying `bbox` intersection filtering.
pub(crate) fn resolve_way_batch(
    ways: Vec<PendingWay>,
    coords: &PagedCoords,
    bbox: Option<OsmBbox>,
) -> Vec<OsmFeature> {
    ways.into_par_iter()
        .filter_map(|w| {
            let mut pts = Vec::with_capacity(w.refs.len());
            let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
            for &r in &w.refs {
                let (lon_e7, lat_e7) = coords.get(r)?;
                let lon = lon_e7 as f64 * 1e-7;
                let lat = lat_e7 as f64 * 1e-7;
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                pts.push([lon, lat]);
            }
            if let Some(bb) = bbox {
                if max_lon < bb.west
                    || min_lon > bb.east
                    || max_lat < bb.south
                    || min_lat > bb.north
                {
                    return None;
                }
            }
            let geom = if is_polygon_way(&w.refs, &w.attrs) {
                OsmGeom::Polygon(pts)
            } else {
                OsmGeom::Line(pts)
            };
            Some(OsmFeature {
                id: w.id,
                source_layer: w.source_layer,
                geom,
                attrs: w.attrs,
            })
        })
        .collect()
}

/// Stitch open OSM member `Way` node-ID chains (`way_ids`) into closed rings using endpoint
/// matching (reversing segments when needed).
fn stitch_rings(way_ids: &[i64], rel_way_refs: &HashMap<i64, Vec<i64>>) -> Vec<Vec<i64>> {
    let mut segments: Vec<Vec<i64>> = way_ids
        .iter()
        .filter_map(|wid| rel_way_refs.get(wid).cloned())
        .filter(|r| r.len() >= 2)
        .collect();
    let mut rings = Vec::new();
    while let Some(mut cur) = segments.pop() {
        while cur.first() != cur.last() {
            let tail = *cur.last().unwrap();
            if let Some(pos) = segments.iter().position(|s| s.first() == Some(&tail)) {
                let next = segments.swap_remove(pos);
                cur.extend_from_slice(&next[1..]);
            } else if let Some(pos) = segments.iter().position(|s| s.last() == Some(&tail)) {
                let mut next = segments.swap_remove(pos);
                next.reverse();
                cur.extend_from_slice(&next[1..]);
            } else {
                break;
            }
        }
        if cur.len() >= 4 && cur.first() == cur.last() {
            rings.push(cur);
        }
    }
    rings
}

/// Even-odd ray-casting test used in Pass 3 to assign inner hole rings to their enclosing outer
/// ring in a multipolygon relation.
fn ring_contains_point(ring: &[[f64; 2]], pt: [f64; 2]) -> bool {
    let mut inside = false;
    let mut j = ring.len().saturating_sub(1);
    for (i, &[xi, yi]) in ring.iter().enumerate() {
        let [xj, yj] = ring[j];
        if ((yi > pt[1]) != (yj > pt[1]))
            && (pt[0] < (xj - xi) * (pt[1] - yi) / (yj - yi + f64::EPSILON) + xi)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Pass 3: resolve a batch of [`PendingRelation`]s into [`OsmGeom::Polygon`] (1 outer, 0 holes)
/// or [`OsmGeom::MultiPolygon`] features in parallel.
pub(crate) fn resolve_relation_batch(
    rels: Vec<PendingRelation>,
    rel_way_refs: &HashMap<i64, Vec<i64>>,
    coords: &PagedCoords,
    bbox: Option<OsmBbox>,
) -> Vec<OsmFeature> {
    rels.into_par_iter()
        .filter_map(|rel| {
            let outer_id_rings = stitch_rings(&rel.outer_way_ids, rel_way_refs);
            if outer_id_rings.is_empty() {
                return None;
            }
            let inner_id_rings = stitch_rings(&rel.inner_way_ids, rel_way_refs);
            let resolve_ring = |node_ids: &[i64]| -> Option<Vec<[f64; 2]>> {
                let mut pts = Vec::with_capacity(node_ids.len());
                for &nid in node_ids {
                    let (lon_e7, lat_e7) = coords.get(nid)?;
                    pts.push([lon_e7 as f64 * 1e-7, lat_e7 as f64 * 1e-7]);
                }
                Some(pts)
            };

            let mut polys: Vec<Vec<Vec<[f64; 2]>>> = Vec::with_capacity(outer_id_rings.len());
            let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
            for r in outer_id_rings {
                let pts = resolve_ring(&r)?;
                for &[lon, lat] in &pts {
                    min_lon = min_lon.min(lon);
                    max_lon = max_lon.max(lon);
                    min_lat = min_lat.min(lat);
                    max_lat = max_lat.max(lat);
                }
                polys.push(vec![pts]);
            }
            if let Some(bb) = bbox {
                if max_lon < bb.west
                    || min_lon > bb.east
                    || max_lat < bb.south
                    || min_lat > bb.north
                {
                    return None;
                }
            }
            for r in inner_id_rings {
                if let Some(pts) = resolve_ring(&r) {
                    if let Some(&first_pt) = pts.first() {
                        if let Some(poly) = polys
                            .iter_mut()
                            .find(|p| ring_contains_point(&p[0], first_pt))
                        {
                            poly.push(pts);
                        }
                    }
                }
            }
            let geom = if polys.len() == 1 && polys[0].len() == 1 {
                OsmGeom::Polygon(
                    polys
                        .into_iter()
                        .next()
                        .unwrap()
                        .into_iter()
                        .next()
                        .unwrap(),
                )
            } else {
                OsmGeom::MultiPolygon(polys)
            };
            Some(OsmFeature {
                id: rel.id,
                source_layer: rel.source_layer,
                geom,
                attrs: rel.attrs,
            })
        })
        .collect()
}
