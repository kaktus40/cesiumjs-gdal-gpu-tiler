//! Native `.osm.pbf` ingestion adapter for `vector_pyramid` backed by `cesium_osm`.
//!
//! Responsibilities:
//! - Derive an [`OsmTagFilter`] directly from Mapbox GL Style v8 `layers` (`osm_filter_from_style`).
//! - Convert decoded [`OsmFeature`] records into WebMercator `VectorFeature`s (`osm_feature_to_vector`).

use super::ingest::collect_style_attr_keys;
use super::{GeomKind, VectorFeature, VectorStyleSpec};
use crate::mvt::{lat_to_merc_y, lon_to_merc_x};
use crate::tiling::GeoBounds;
use cesium_osm::{OsmFeature, OsmGeom, OsmGeomFilter, OsmTagFilter, OsmTagRule};
use std::path::Path;

pub(super) fn is_osm_pbf(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pbf"))
}

fn extract_osm_req_tags(v: &serde_json::Value, out: &mut Vec<(String, Option<Vec<String>>)>) {
    let Some(arr) = v.as_array() else {
        return;
    };
    let Some(op) = arr.first().and_then(|x| x.as_str()) else {
        return;
    };
    match op {
        "all" => {
            for sub in &arr[1..] {
                extract_osm_req_tags(sub, out);
            }
        }
        "==" if arr.len() >= 3 => {
            if let (Some(k), Some(val)) = (arr[1].as_str(), json_atom_str(&arr[2])) {
                out.push((k.to_string(), Some(vec![val])));
            }
        }
        "in" if arr.len() >= 3 => {
            if let Some(k) = arr[1].as_str() {
                let vals: Vec<String> = arr[2..].iter().filter_map(json_atom_str).collect();
                if !vals.is_empty() {
                    out.push((k.to_string(), Some(vals)));
                }
            }
        }
        "has" if arr.len() >= 2 => {
            if let Some(k) = arr[1].as_str() {
                out.push((k.to_string(), None));
            }
        }
        _ => {}
    }
}

fn json_atom_str(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub(super) fn osm_filter_from_style(
    style: &VectorStyleSpec,
    fallback_layer: &str,
    min_zoom: u8,
    max_zoom: u8,
) -> OsmTagFilter {
    let mut rules = Vec::new();
    for l in &style.layers {
        let lmin = l.minzoom.unwrap_or(0);
        let lmax = l.maxzoom.unwrap_or(24);
        if lmin > max_zoom || lmax < min_zoom {
            continue;
        }
        let sl = l
            .source_layer
            .clone()
            .unwrap_or_else(|| fallback_layer.to_string());
        let geometry = match l.layer_type.as_str() {
            "fill" => OsmGeomFilter::Polygon,
            "circle" => OsmGeomFilter::Point,
            "line" => OsmGeomFilter::Line,
            _ => OsmGeomFilter::Any,
        };
        let mut required_tags = Vec::new();
        if let Some(ref flt) = l.filter {
            extract_osm_req_tags(flt, &mut required_tags);
        }
        let keep_tags: Vec<String> = collect_style_attr_keys(std::slice::from_ref(l), &sl)
            .into_iter()
            .collect();
        rules.push(OsmTagRule {
            source_layer: sl,
            geometry,
            required_tags,
            keep_tags,
        });
    }
    OsmTagFilter::new(rules)
}

pub(super) fn osm_feature_to_vector(
    f: OsmFeature,
    id: u64,
    bounds: &mut GeoBounds,
) -> Option<VectorFeature> {
    let mut points_merc = Vec::new();
    let mut lines_merc = Vec::new();
    let mut polygons_merc = Vec::new();
    let (mut min_mx, mut max_mx) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_my, mut max_my) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut push_pt = |[lon, lat]: [f64; 2]| -> [f64; 2] {
        bounds.west = bounds.west.min(lon);
        bounds.east = bounds.east.max(lon);
        bounds.south = bounds.south.min(lat);
        bounds.north = bounds.north.max(lat);
        let mx = lon_to_merc_x(lon);
        let my = lat_to_merc_y(lat);
        min_mx = min_mx.min(mx);
        max_mx = max_mx.max(mx);
        min_my = min_my.min(my);
        max_my = max_my.max(my);
        [mx, my]
    };
    let kind = match f.geom {
        OsmGeom::Point(p) => {
            points_merc.push(push_pt(p));
            GeomKind::Point
        }
        OsmGeom::Line(pts) => {
            let line: Vec<[f64; 2]> = pts.into_iter().map(push_pt).collect();
            if line.len() < 2 {
                return None;
            }
            lines_merc.push(line);
            GeomKind::Line
        }
        OsmGeom::Polygon(pts) => {
            let ring: Vec<[f64; 2]> = pts.into_iter().map(push_pt).collect();
            if ring.len() < 3 {
                return None;
            }
            polygons_merc.push(vec![ring]);
            GeomKind::Polygon
        }
        OsmGeom::MultiPolygon(polys) => {
            for poly in polys {
                let mut rings_merc = Vec::with_capacity(poly.len());
                for ring in poly {
                    let mr: Vec<[f64; 2]> = ring.into_iter().map(&mut push_pt).collect();
                    if mr.len() >= 3 {
                        rings_merc.push(mr);
                    }
                }
                if !rings_merc.is_empty() {
                    polygons_merc.push(rings_merc);
                }
            }
            if polygons_merc.is_empty() {
                return None;
            }
            GeomKind::Polygon
        }
    };
    Some(VectorFeature {
        id,
        source_layer: f.source_layer,
        kind,
        points_merc,
        lines_merc,
        polygons_merc,
        min_mx,
        min_my,
        max_mx,
        max_my,
        attrs: f.attrs,
    })
}
