//! Tag-driven filtering, geometry types, and polygon classification for `cesium-osm`.
//!
//! This module defines the public filter configuration (`OsmTagFilter`, `OsmTagRule`,
//! `OsmGeomFilter`, `OsmBbox`) and output feature types (`OsmFeature`, `OsmGeom`), along
//! with the zero-allocation tag matcher evaluated directly on decoded PBF `StringTable` slices
//! during Pass 1 (ways/relations) and Pass 2 (nodes).

/// Geographic bounding box in WGS84 degrees (`EPSG:4326`).
#[derive(Debug, Clone, Copy)]
pub struct OsmBbox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// Geometry filter for an [`OsmTagRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsmGeomFilter {
    Any,
    Point,
    Line,
    Polygon,
}

/// One extraction rule mapping matching OSM tags to a logical `source_layer`.
#[derive(Debug, Clone)]
pub struct OsmTagRule {
    /// Target `source-layer` name (used by Mapbox styles / 3D Tiles / geocoder).
    pub source_layer: String,
    /// Allowed geometry kind.
    pub geometry: OsmGeomFilter,
    /// Required tags: `(key, None)` means key must exist; `(key, Some(vals))` means key must
    /// equal one of `vals`. All entries in `required_tags` must match (AND).
    pub required_tags: Vec<(String, Option<Vec<String>>)>,
    /// Tag keys to retain in `OsmFeature::attrs` (empty = retain none).
    pub keep_tags: Vec<String>,
}

/// Tag-driven filter passed to [`crate::read_osm_pbf`] and [`crate::read_osm_pbf_batched`].
#[derive(Debug, Clone, Default)]
pub struct OsmTagFilter {
    pub rules: Vec<OsmTagRule>,
}

impl OsmTagFilter {
    /// Build a filter from an explicit list of [`OsmTagRule`]s.
    ///
    /// An empty `rules` vector matches every tagged element and keeps up to 16 tags under
    /// the `"features"` source layer.
    pub fn new(rules: Vec<OsmTagRule>) -> Self {
        Self { rules }
    }

    /// Preset for 3D Tiles building extrusion (`building=*` polygons and multipolygons).
    pub fn buildings_3d() -> Self {
        Self::new(vec![OsmTagRule {
            source_layer: "building".to_string(),
            geometry: OsmGeomFilter::Polygon,
            required_tags: vec![("building".to_string(), None)],
            keep_tags: [
                "building",
                "height",
                "building:levels",
                "roof:shape",
                "roof:colour",
                "building:colour",
                "name",
                "addr:housenumber",
                "addr:street",
                "addr:postcode",
                "addr:city",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }])
    }

    /// Preset for offline geocoder POI & address ingestion (`name` or `addr:housenumber`).
    pub fn geocoder_poi() -> Self {
        let keep: Vec<String> = [
            "name",
            "amenity",
            "shop",
            "tourism",
            "leisure",
            "railway",
            "addr:housenumber",
            "addr:street",
            "addr:place",
            "addr:postcode",
            "addr:city",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        Self::new(vec![
            OsmTagRule {
                source_layer: "poi".to_string(),
                geometry: OsmGeomFilter::Any,
                required_tags: vec![("name".to_string(), None)],
                keep_tags: keep.clone(),
            },
            OsmTagRule {
                source_layer: "address".to_string(),
                geometry: OsmGeomFilter::Any,
                required_tags: vec![("addr:housenumber".to_string(), None)],
                keep_tags: keep,
            },
        ])
    }

    /// Evaluate matching rules against an iterator of `(key, value)` tag pairs.
    ///
    /// Called during Pass 1 (`Way` / `Relation`) and Pass 2 (`Node` / `DenseNodes`) directly
    /// on borrowed `StringTable` slices.
    ///
    /// - `geom`: geometry kind hint (`Point`, `Line`, or `Polygon`).
    /// - `tags`: borrowed `(key, value)` iterator for the current OSM element.
    ///
    /// Returns `Some((matched_source_layers, kept_attrs))` on match, or `None` without
    /// allocating attribute `String`s when no rule matches.
    #[allow(clippy::type_complexity)]
    pub(crate) fn match_tags<'a, I>(
        &self,
        geom: OsmGeomFilter,
        tags: I,
    ) -> Option<(Vec<String>, Vec<(String, String)>)>
    where
        I: Iterator<Item = (&'a str, &'a str)> + Clone,
    {
        if self.rules.is_empty() {
            let attrs = tags
                .take(16)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            return Some((vec!["features".to_string()], attrs));
        }
        let mut layers: Vec<String> = Vec::new();
        let mut keep_keys: Vec<&str> = Vec::new();
        for rule in &self.rules {
            if rule.geometry != OsmGeomFilter::Any && rule.geometry != geom {
                continue;
            }
            let ok = rule.required_tags.iter().all(|(rk, rvals)| {
                tags.clone().any(|(k, v)| {
                    k == rk
                        && match rvals {
                            None => true,
                            Some(vs) => vs.iter().any(|allowed| allowed == v),
                        }
                })
            });
            if ok {
                if !layers.iter().any(|l| l == &rule.source_layer) {
                    layers.push(rule.source_layer.clone());
                }
                for k in &rule.keep_tags {
                    let ks = k.as_str();
                    if !keep_keys.contains(&ks) {
                        keep_keys.push(ks);
                    }
                }
            }
        }
        if layers.is_empty() {
            return None;
        }
        let attrs = if keep_keys.is_empty() {
            Vec::new()
        } else {
            tags.filter(|(k, _)| keep_keys.contains(k))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        Some((layers, attrs))
    }
}

/// Decoded OSM geometry in WGS84 `[lon, lat]` degrees.
#[derive(Debug, Clone)]
pub enum OsmGeom {
    Point([f64; 2]),
    Line(Vec<[f64; 2]>),
    Polygon(Vec<[f64; 2]>),
    MultiPolygon(Vec<Vec<Vec<[f64; 2]>>>),
}

/// One extracted OSM feature ready for `build-vector`, `build3dtiles`, or `build-geocoder`.
#[derive(Debug, Clone)]
pub struct OsmFeature {
    pub id: i64,
    pub source_layer: String,
    pub geom: OsmGeom,
    pub attrs: Vec<(String, String)>,
}

/// Check whether a WGS84 `(lon, lat)` coordinate falls inside an optional [`OsmBbox`].
#[inline]
pub(crate) fn in_bbox(lon: f64, lat: f64, bbox: Option<OsmBbox>) -> bool {
    match bbox {
        None => true,
        Some(b) => lon >= b.west && lon <= b.east && lat >= b.south && lat <= b.north,
    }
}

/// Determine whether a closed OSM `Way` should be treated as a polygon rather than a line.
///
/// Used in Pass 1 (before node resolution) to select the [`OsmGeomFilter`] hint for rule
/// matching, and again in Pass 3 when constructing the final [`OsmGeom`].
///
/// - `refs`: resolved node ID sequence of the way (must have at least 4 nodes and close).
/// - `tags`: `(key, value)` tag iterator.
#[inline]
pub(crate) fn is_polygon_way_tags<'a, I>(refs: &[i64], tags: I) -> bool
where
    I: Iterator<Item = (&'a str, &'a str)> + Clone,
{
    if refs.len() < 4 || refs.first() != refs.last() {
        return false;
    }
    if tags.clone().any(|(k, v)| k == "area" && v == "no") {
        return false;
    }
    tags.clone().any(|(k, v)| {
        matches!(
            k,
            "building" | "landuse" | "natural" | "leisure" | "amenity" | "boundary"
        ) || (k == "area" && v == "yes")
            || (k == "waterway" && v == "riverbank")
    })
}

/// Convenience wrapper over [`is_polygon_way_tags`] for owned `(String, String)` attribute pairs
/// during Pass 3 way resolution.
#[inline]
pub(crate) fn is_polygon_way(refs: &[i64], tags: &[(String, String)]) -> bool {
    is_polygon_way_tags(refs, tags.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}
