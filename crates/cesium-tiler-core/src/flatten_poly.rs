//! 3D Polygon Terrain Flattening / Grading (`SpatialFlattenIndex`) for `cesium-tiler build`.
//!
//! Reads any OGR vector polygon dataset (`.geojson`, `.gpkg`, `.fgb`, `.shp`, `.parquet`)
//! whose vertices carry 3D `Z` coordinates (e.g. WGS84 ellipsoidal height per vertex, or
//! orthometric height with `--flatten-datum ortho`, plus optional `elevation`/`height`/`z`
//! attribute fallback for 2D polygons).
//!
//! Each polygon is triangulated with `earcutr` so any sloped or flat 3D grading pad
//! (airport runway, road embankment, dam crest, construction site) interpolates `Z`
//! smoothly via exact barycentric coordinates, with an optional cosine boundary blend
//! (`--flatten-blend <METERS>`) into the surrounding DEM.

use crate::gdal_io::ensure_gdal_registered;
use crate::geoid::GeoidModel;
use crate::tiles3d::triangulate_polygon_with_holes;
use crate::tiling::GeoBounds;
use anyhow::{anyhow, Result};
use gdal_sys as sys;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

const CELL_DEG: f64 = 0.05;
const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;

/// A single 3D polygon defined by its rings of `(lon_deg, lat_deg, z_m)` vertices.
pub type PolygonRings3D = Vec<Vec<(f64, f64, f64)>>;

/// Vertical datum of the `Z` values stored in `--flatten-polygon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlattenDatum {
    /// Polygon `Z` values are WGS84 ellipsoidal heights (default, matches CesiumJS).
    #[default]
    Wgs84,
    /// Polygon `Z` values are orthometric (MSL) heights and will be shifted by `GeoidModel`.
    Ortho,
}

#[derive(Debug, Clone, Copy)]
struct Tri3D {
    ax: f64,
    ay: f64,
    az: f64,
    bx: f64,
    by: f64,
    bz: f64,
    cx: f64,
    cy: f64,
    cz: f64,
}

#[derive(Debug, Clone, Copy)]
struct Seg3D {
    ax: f64,
    ay: f64,
    az: f64,
    bx: f64,
    by: f64,
    bz: f64,
}

struct IndexedFlattenPoly {
    bounds: GeoBounds,
    blend_meters: f64,
    tris: Vec<Tri3D>,
    segs: Vec<Seg3D>,
}

/// Thread-safe (`Sync + Send`) spatial index of 3D flattening polygons.
pub struct SpatialFlattenIndex {
    polys: Vec<IndexedFlattenPoly>,
    grid: HashMap<(i32, i32), Vec<u32>>,
    max_blend_meters: f64,
    datum: FlattenDatum,
}

impl SpatialFlattenIndex {
    /// Load all 3D polygons from `path` intersecting `active_bounds_4326`.
    pub fn load(
        path: &Path,
        active_bounds_4326: &[GeoBounds],
        blend_meters: f64,
        datum: FlattenDatum,
    ) -> Result<Arc<Self>> {
        Self::load_combined(Some(path), None, active_bounds_4326, blend_meters, datum)
    }

    /// Load 3D flattening zones from an optional multi-zone OGR vector file (`polygon_path`)
    /// and/or an optional single inline CLI zone (`inline_zone`), filtered to `active_bounds_4326`.
    pub fn load_combined(
        polygon_path: Option<&Path>,
        inline_zone: Option<&str>,
        active_bounds_4326: &[GeoBounds],
        blend_meters: f64,
        datum: FlattenDatum,
    ) -> Result<Arc<Self>> {
        let t0 = Instant::now();
        let default_blend = blend_meters.max(0.0);
        let mut polys: Vec<IndexedFlattenPoly> = Vec::new();
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut max_blend_meters = default_blend;

        if let Some(path) = polygon_path {
            load_ogr_polygons(
                path,
                active_bounds_4326,
                default_blend,
                &mut polys,
                &mut grid,
                &mut max_blend_meters,
            )?;
        }

        if let Some(zone_spec) = inline_zone {
            let rings = parse_flatten_zone(zone_spec)?;
            insert_poly_into_index(
                &mut polys,
                &mut grid,
                &mut max_blend_meters,
                &rings,
                default_blend,
                active_bounds_4326,
            );
        }

        log::info!(
            "[flatten-polygon] Loaded {} 3D polygon(s) (file={}, inline_zone={}, max_blend={:.1} m, datum={:?}) in {:.2}s",
            polys.len(),
            polygon_path.map_or_else(|| "none".to_string(), |p| p.display().to_string()),
            inline_zone.is_some(),
            max_blend_meters,
            datum,
            t0.elapsed().as_secs_f64()
        );

        Ok(Arc::new(Self {
            polys,
            grid,
            max_blend_meters,
            datum,
        }))
    }

    /// Build a `SpatialFlattenIndex` directly from in-memory 3D polygon rings `(lon, lat, z)`
    /// (primarily for unit tests and library callers).
    pub fn from_rings(
        polygons: &[PolygonRings3D],
        blend_meters: f64,
        datum: FlattenDatum,
    ) -> Arc<Self> {
        let default_blend = blend_meters.max(0.0);
        let mut polys = Vec::new();
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut max_blend_meters = default_blend;

        for rings in polygons {
            insert_poly_into_index(
                &mut polys,
                &mut grid,
                &mut max_blend_meters,
                rings,
                default_blend,
                &[],
            );
        }

        Arc::new(Self {
            polys,
            grid,
            max_blend_meters,
            datum,
        })
    }

    /// Apply 3D polygon flattening/grading in-place on a `SuperTileGrid` (`side_samples × side_samples`,
    /// row-major South→North, West→East, with a 2-sample halo around `bounds`).
    pub fn apply_to_grid(
        &self,
        heights: &mut [f32],
        mut valid: Option<&mut [u8]>,
        side_samples: usize,
        bounds: &GeoBounds,
        geoid_model: Option<&GeoidModel>,
        vertical_shift: f64,
    ) {
        if self.polys.is_empty() || side_samples < 6 {
            return;
        }
        let core_steps = (side_samples - 5) as f64;
        let lon_span = bounds.east - bounds.west;
        let lat_span = bounds.north - bounds.south;
        let halo_lon = 2.0 * lon_span / core_steps;
        let halo_lat = 2.0 * lat_span / core_steps;
        let max_blend_deg = (self.max_blend_meters / 111_320.0) * 1.5;

        let cx0 = ((bounds.west - halo_lon - max_blend_deg) / CELL_DEG).floor() as i32;
        let cx1 = ((bounds.east + halo_lon + max_blend_deg) / CELL_DEG).floor() as i32;
        let cy0 = ((bounds.south - halo_lat - max_blend_deg) / CELL_DEG).floor() as i32;
        let cy1 = ((bounds.north + halo_lat + max_blend_deg) / CELL_DEG).floor() as i32;

        let mut candidates: Vec<u32> = Vec::new();
        if self.polys.len() == 1 {
            candidates.push(0);
        } else {
            for cy in cy0..=cy1 {
                for cx in cx0..=cx1 {
                    if let Some(list) = self.grid.get(&(cx, cy)) {
                        candidates.extend_from_slice(list);
                    }
                }
            }
            if candidates.is_empty() {
                return;
            }
            // Sort + dedup preserves deterministic input polygon order without HashSet allocation.
            candidates.sort_unstable();
            candidates.dedup();
        }

        let mid_lat_rad = 0.5 * (bounds.south + bounds.north).to_radians();
        let m_per_deg_lat = 111_320.0_f64;
        let m_per_deg_lon = (111_320.0_f64 * mid_lat_rad.cos()).max(1.0);

        for &pid in &candidates {
            let poly = &self.polys[pid as usize];
            let poly_blend_m = poly.blend_meters;
            let blend_deg = (poly_blend_m / 111_320.0) * 1.5;
            let pb = &poly.bounds;
            if pb.east + blend_deg < bounds.west - halo_lon
                || pb.west - blend_deg > bounds.east + halo_lon
                || pb.north + blend_deg < bounds.south - halo_lat
                || pb.south - blend_deg > bounds.north + halo_lat
            {
                continue;
            }

            let col0 = (((pb.west - blend_deg - bounds.west) / lon_span) * core_steps + 2.0)
                .floor()
                .clamp(0.0, (side_samples - 1) as f64) as usize;
            let col1 = (((pb.east + blend_deg - bounds.west) / lon_span) * core_steps + 2.0)
                .ceil()
                .clamp(0.0, (side_samples - 1) as f64) as usize;
            let row0 = (((pb.south - blend_deg - bounds.south) / lat_span) * core_steps + 2.0)
                .floor()
                .clamp(0.0, (side_samples - 1) as f64) as usize;
            let row1 = (((pb.north + blend_deg - bounds.south) / lat_span) * core_steps + 2.0)
                .ceil()
                .clamp(0.0, (side_samples - 1) as f64) as usize;

            for row in row0..=row1 {
                let lat = bounds.south + ((row as f64 - 2.0) / core_steps) * lat_span;
                for col in col0..=col1 {
                    let lon = bounds.west + ((col as f64 - 2.0) / core_steps) * lon_span;
                    let idx = row * side_samples + col;

                    if let Some(z_poly) = sample_poly_z(poly, lon, lat) {
                        let target_z =
                            self.to_target_z(z_poly, lon, lat, geoid_model, vertical_shift);
                        heights[idx] = target_z as f32;
                        if let Some(ref mut v) = valid {
                            v[idx] = 1;
                        }
                    } else if poly_blend_m > 0.0 {
                        if let Some((dist_m, edge_z)) = nearest_edge_z(
                            poly,
                            lon,
                            lat,
                            m_per_deg_lon,
                            m_per_deg_lat,
                            poly_blend_m * poly_blend_m,
                        ) {
                            let t = dist_m / poly_blend_m;
                            let w = 0.5 * (1.0 + (std::f64::consts::PI * t).cos());
                            let target_z =
                                self.to_target_z(edge_z, lon, lat, geoid_model, vertical_shift);
                            let orig = heights[idx] as f64;
                            if orig.is_finite() {
                                heights[idx] = (w * target_z + (1.0 - w) * orig) as f32;
                            }
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn to_target_z(
        &self,
        z: f64,
        lon: f64,
        lat: f64,
        geoid_model: Option<&GeoidModel>,
        vertical_shift: f64,
    ) -> f64 {
        match self.datum {
            FlattenDatum::Wgs84 => z,
            FlattenDatum::Ortho => {
                z + geoid_model.map_or(0.0, |g| g.undulation_m(lon, lat)) + vertical_shift
            }
        }
    }
}

/// Find the first OGR field index whose lowercase name matches one of `candidates`.
fn find_ogr_field_index(layer: sys::OGRLayerH, candidates: &[&str]) -> Option<i32> {
    let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
    if defn.is_null() {
        return None;
    }
    let count = unsafe { sys::OGR_FD_GetFieldCount(defn) };
    for i in 0..count {
        let fdefn = unsafe { sys::OGR_FD_GetFieldDefn(defn, i) };
        if fdefn.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(sys::OGR_Fld_GetNameRef(fdefn)) }
            .to_string_lossy()
            .to_ascii_lowercase();
        if candidates.contains(&name.as_str()) {
            return Some(i);
        }
    }
    None
}

/// Insert a single 3D polygon into `polys` + `grid` if it intersects `active_bounds_4326`.
fn insert_poly_into_index(
    polys: &mut Vec<IndexedFlattenPoly>,
    grid: &mut HashMap<(i32, i32), Vec<u32>>,
    max_blend_meters: &mut f64,
    rings: &[Vec<(f64, f64, f64)>],
    blend_meters: f64,
    active_bounds_4326: &[GeoBounds],
) {
    let blend = blend_meters.max(0.0);
    if let Some(indexed) = build_indexed_poly(rings, blend) {
        let blend_deg = (blend / 111_320.0) * 1.5;
        let pb = GeoBounds::new(
            indexed.bounds.west - blend_deg,
            indexed.bounds.south - blend_deg,
            indexed.bounds.east + blend_deg,
            indexed.bounds.north + blend_deg,
        );
        if !active_bounds_4326.is_empty() && !active_bounds_4326.iter().any(|ab| ab.intersects(&pb))
        {
            return;
        }
        *max_blend_meters = max_blend_meters.max(blend);
        let id = polys.len() as u32;
        let cx0 = (pb.west / CELL_DEG).floor() as i32;
        let cx1 = (pb.east / CELL_DEG).floor() as i32;
        let cy0 = (pb.south / CELL_DEG).floor() as i32;
        let cy1 = (pb.north / CELL_DEG).floor() as i32;
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                grid.entry((cx, cy)).or_default().push(id);
            }
        }
        polys.push(indexed);
    }
}

/// Load all 3D polygons from an OGR vector file (`path`), reading optional per-feature
/// elevation (`elevation`/`elev`/`height`/`z`/`alt`) and blend width (`blend_m`/`blend`/`flatten_blend`).
fn load_ogr_polygons(
    path: &Path,
    active_bounds_4326: &[GeoBounds],
    default_blend: f64,
    polys: &mut Vec<IndexedFlattenPoly>,
    grid: &mut HashMap<(i32, i32), Vec<u32>>,
    max_blend_meters: &mut f64,
) -> Result<()> {
    ensure_gdal_registered();
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 flatten polygon path '{}'", path.display()))?;
    let c_path = CString::new(path_str)?;

    let ds = unsafe {
        sys::GDALOpenEx(
            c_path.as_ptr(),
            GDAL_OF_VECTOR | GDAL_OF_READONLY,
            ptr::null(),
            ptr::null(),
            ptr::null(),
        )
    };
    if ds.is_null() {
        return Err(anyhow!(
            "GDALOpenEx failed to open flatten polygon file '{}'",
            path.display()
        ));
    }

    let layer_count = unsafe { sys::GDALDatasetGetLayerCount(ds) };
    for li in 0..layer_count {
        let layer = unsafe { sys::GDALDatasetGetLayer(ds, li) };
        if layer.is_null() {
            continue;
        }
        let src_srs = unsafe { sys::OGR_L_GetSpatialRef(layer) };
        let wgs84_srs = unsafe {
            let s = sys::OSRNewSpatialReference(ptr::null());
            sys::OSRImportFromEPSG(s, 4326);
            sys::OSRSetAxisMappingStrategy(
                s,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
            s
        };
        let to_wgs84_ct = if !src_srs.is_null() {
            let is_same = unsafe { sys::OSRIsSame(src_srs, wgs84_srs) };
            if is_same != 0 {
                ptr::null_mut()
            } else {
                let src_copy = unsafe { sys::OSRClone(src_srs) };
                unsafe {
                    sys::OSRSetAxisMappingStrategy(
                        src_copy,
                        sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                    );
                }
                let ct = unsafe { sys::OCTNewCoordinateTransformation(src_copy, wgs84_srs) };
                unsafe { sys::OSRDestroySpatialReference(src_copy) };
                ct
            }
        } else {
            ptr::null_mut()
        };

        let elev_idx = find_ogr_field_index(layer, &["elevation", "elev", "height", "z", "alt"]);
        let blend_idx = find_ogr_field_index(layer, &["blend_m", "blend", "flatten_blend"]);
        let mut tmp_polys: Vec<PolygonRings3D> = Vec::new();

        unsafe {
            sys::OGR_L_ResetReading(layer);
            loop {
                let feat = sys::OGR_L_GetNextFeature(layer);
                if feat.is_null() {
                    break;
                }
                let fallback_z = elev_idx
                    .and_then(|idx| {
                        if sys::OGR_F_IsFieldSetAndNotNull(feat, idx) != 0 {
                            Some(sys::OGR_F_GetFieldAsDouble(feat, idx))
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0.0);
                let feat_blend = blend_idx
                    .and_then(|idx| {
                        if sys::OGR_F_IsFieldSetAndNotNull(feat, idx) != 0 {
                            let v = sys::OGR_F_GetFieldAsDouble(feat, idx);
                            if v.is_finite() {
                                Some(v.max(0.0))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .unwrap_or(default_blend);

                let geom = sys::OGR_F_GetGeometryRef(feat);
                if !geom.is_null() {
                    tmp_polys.clear();
                    if !to_wgs84_ct.is_null() {
                        let cloned = sys::OGR_G_Clone(geom);
                        if !cloned.is_null() {
                            if sys::OGR_G_Transform(cloned, to_wgs84_ct) == 0 {
                                collect_polygons_3d(cloned, fallback_z, &mut tmp_polys);
                            }
                            sys::OGR_G_DestroyGeometry(cloned);
                        }
                    } else {
                        collect_polygons_3d(geom, fallback_z, &mut tmp_polys);
                    }

                    for rings in tmp_polys.drain(..) {
                        insert_poly_into_index(
                            polys,
                            grid,
                            max_blend_meters,
                            &rings,
                            feat_blend,
                            active_bounds_4326,
                        );
                    }
                }
                sys::OGR_F_Destroy(feat);
            }

            if !to_wgs84_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(to_wgs84_ct);
            }
            sys::OSRDestroySpatialReference(wgs84_srs);
        }
    }

    unsafe {
        sys::GDALClose(ds);
    }
    Ok(())
}

/// Parse a single inline CLI flattening zone (`--flatten-zone`) in EPSG:4326 degrees + height (m).
///
/// Supported formats:
/// - `"west,south,east,north,z"` (axis-aligned rectangle at constant elevation `z`)
/// - `"lon1 lat1 z1, lon2 lat2 z2, lon3 lat3 z3[, ...]"` (3D vertex list, >= 3 vertices)
/// - WKT `"POLYGON Z ((lon1 lat1 z1, ...))"` (single polygon with 3D `Z` coordinates)
pub fn parse_flatten_zone(spec: &str) -> Result<PolygonRings3D> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("--flatten-zone cannot be empty"));
    }

    if trimmed.to_ascii_uppercase().starts_with("POLYGON") {
        ensure_gdal_registered();
        let c_wkt = CString::new(trimmed)
            .map_err(|e| anyhow!("Invalid NUL byte in --flatten-zone WKT: {e}"))?;
        let mut raw_ptr = c_wkt.as_ptr() as *mut std::os::raw::c_char;
        let mut geom: sys::OGRGeometryH = ptr::null_mut();
        let err = unsafe { sys::OGR_G_CreateFromWkt(&mut raw_ptr, ptr::null_mut(), &mut geom) };
        if err != 0 || geom.is_null() {
            return Err(anyhow!(
                "Invalid WKT in --flatten-zone: expected e.g. 'POLYGON Z ((lon1 lat1 z1, ...))'"
            ));
        }
        let has_z = unsafe { sys::OGR_G_CoordinateDimension(geom) } >= 3;
        let mut out = Vec::new();
        if has_z {
            unsafe { collect_polygons_3d(geom, 0.0, &mut out) };
        }
        unsafe { sys::OGR_G_DestroyGeometry(geom) };
        if !has_z {
            return Err(anyhow!(
                "--flatten-zone WKT polygon must include Z coordinates (e.g. 'POLYGON Z ((...))')"
            ));
        }
        return out
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("--flatten-zone WKT did not produce a valid 3D polygon"));
    }

    let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
    // 5 single-float parts => "west,south,east,north,z"
    if parts.len() == 5 && parts.iter().all(|p| !p.contains(char::is_whitespace)) {
        let vals: Vec<f64> = parts
            .iter()
            .map(|p| {
                p.parse::<f64>().map_err(|e| {
                    anyhow!(
                        "Invalid float '{p}' in --flatten-zone bbox 'west,south,east,north,z': {e}"
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let (w, s, e, n, z) = (vals[0], vals[1], vals[2], vals[3], vals[4]);
        if !w.is_finite() || !s.is_finite() || !e.is_finite() || !n.is_finite() || !z.is_finite() {
            return Err(anyhow!("--flatten-zone bbox values must be finite numbers"));
        }
        if w >= e || s >= n {
            return Err(anyhow!(
                "--flatten-zone bbox requires west < east and south < north (got {w},{s},{e},{n})"
            ));
        }
        return Ok(vec![vec![(w, s, z), (e, s, z), (e, n, z), (w, n, z)]]);
    }

    // Comma-separated 3D vertices: "lon1 lat1 z1, lon2 lat2 z2, ..."
    let mut ring: Vec<(f64, f64, f64)> = Vec::with_capacity(parts.len());
    for (idx, part) in parts.iter().enumerate() {
        let coords: Vec<f64> = part
            .split_whitespace()
            .map(|tok| tok.parse::<f64>())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| {
                anyhow!(
                    "Invalid coordinate at vertex {} in --flatten-zone ('{part}'): {e}. Expected 'west,south,east,north,z' or 'lon1 lat1 z1, lon2 lat2 z2, ...'",
                    idx + 1
                )
            })?;
        if coords.len() != 3 || coords.iter().any(|v| !v.is_finite()) {
            return Err(anyhow!(
                "Vertex {} in --flatten-zone ('{part}') must have 3 finite numbers 'lon lat z'",
                idx + 1
            ));
        }
        ring.push((coords[0], coords[1], coords[2]));
    }
    if ring.len() < 3 {
        return Err(anyhow!(
            "--flatten-zone polygon requires at least 3 vertices (or 5 values 'west,south,east,north,z')"
        ));
    }
    Ok(vec![ring])
}

unsafe fn collect_polygons_3d(
    geom: sys::OGRGeometryH,
    fallback_z: f64,
    out: &mut Vec<PolygonRings3D>,
) {
    let gtype = sys::OGR_G_GetGeometryType(geom) & 0xFF;
    let has_z = sys::OGR_G_CoordinateDimension(geom) >= 3;
    match gtype {
        3 => {
            // wkbPolygon
            let n_rings = sys::OGR_G_GetGeometryCount(geom);
            let mut rings = Vec::with_capacity(n_rings as usize);
            for ri in 0..n_rings {
                let ring = sys::OGR_G_GetGeometryRef(geom, ri);
                let n_pts = sys::OGR_G_GetPointCount(ring);
                let mut pts = Vec::with_capacity(n_pts as usize);
                for pi in 0..n_pts {
                    let x = sys::OGR_G_GetX(ring, pi);
                    let y = sys::OGR_G_GetY(ring, pi);
                    let z = if has_z {
                        sys::OGR_G_GetZ(ring, pi)
                    } else {
                        fallback_z
                    };
                    pts.push((x, y, z));
                }
                if pts.len() >= 3 {
                    rings.push(pts);
                }
            }
            if !rings.is_empty() {
                out.push(rings);
            }
        }
        6 | 7 => {
            // wkbMultiPolygon | wkbGeometryCollection
            let n = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n {
                let child = sys::OGR_G_GetGeometryRef(geom, i);
                if !child.is_null() {
                    collect_polygons_3d(child, fallback_z, out);
                }
            }
        }
        _ => {}
    }
}

fn build_indexed_poly(
    rings: &[Vec<(f64, f64, f64)>],
    blend_meters: f64,
) -> Option<IndexedFlattenPoly> {
    if rings.is_empty() || rings[0].len() < 3 {
        return None;
    }

    let mut rings_2d: Vec<Vec<(f64, f64)>> = Vec::with_capacity(rings.len());
    let mut verts_3d: Vec<(f64, f64, f64)> = Vec::new();
    let mut segs: Vec<Seg3D> = Vec::new();

    let mut w = f64::INFINITY;
    let mut s = f64::INFINITY;
    let mut e = f64::NEG_INFINITY;
    let mut n = f64::NEG_INFINITY;

    for (ri, ring) in rings.iter().enumerate() {
        let mut len = ring.len();
        if len >= 2
            && (ring[0].0 - ring[len - 1].0).abs() < 1e-11
            && (ring[0].1 - ring[len - 1].1).abs() < 1e-11
        {
            len -= 1;
        }
        if len < 3 {
            if ri == 0 {
                return None;
            }
            continue;
        }
        let mut r2d = Vec::with_capacity(len);
        for i in 0..len {
            let (x, y, z) = ring[i];
            let (nx, ny, nz) = ring[(i + 1) % len];
            if ri == 0 {
                w = w.min(x);
                e = e.max(x);
                s = s.min(y);
                n = n.max(y);
            }
            r2d.push((x, y));
            verts_3d.push((x, y, z));
            segs.push(Seg3D {
                ax: x,
                ay: y,
                az: z,
                bx: nx,
                by: ny,
                bz: nz,
            });
        }
        rings_2d.push(r2d);
    }

    let (merged_2d, tri_indices) = triangulate_polygon_with_holes(&rings_2d);
    let lookup_z = |x: f64, y: f64| -> f64 {
        let mut best_d2 = f64::INFINITY;
        let mut best_z = 0.0;
        for &(vx, vy, vz) in &verts_3d {
            let dx = x - vx;
            let dy = y - vy;
            let d2 = dx * dx + dy * dy;
            if d2 < best_d2 {
                best_d2 = d2;
                best_z = vz;
                if d2 < 1e-22 {
                    break;
                }
            }
        }
        best_z
    };
    let merged_3d: Vec<(f64, f64, f64)> = merged_2d
        .iter()
        .map(|&(x, y)| (x, y, lookup_z(x, y)))
        .collect();

    let mut tris = Vec::with_capacity(tri_indices.len());
    for [i0, i1, i2] in tri_indices {
        let a = merged_3d[i0];
        let b = merged_3d[i1];
        let c = merged_3d[i2];
        tris.push(Tri3D {
            ax: a.0,
            ay: a.1,
            az: a.2,
            bx: b.0,
            by: b.1,
            bz: b.2,
            cx: c.0,
            cy: c.1,
            cz: c.2,
        });
    }
    if tris.is_empty() {
        return None;
    }

    Some(IndexedFlattenPoly {
        bounds: GeoBounds::new(w, s, e, n),
        blend_meters: blend_meters.max(0.0),
        tris,
        segs,
    })
}

#[inline]
fn sample_poly_z(poly: &IndexedFlattenPoly, x: f64, y: f64) -> Option<f64> {
    if x < poly.bounds.west
        || x > poly.bounds.east
        || y < poly.bounds.south
        || y > poly.bounds.north
    {
        return None;
    }
    for t in &poly.tris {
        let denom = (t.by - t.cy) * (t.ax - t.cx) + (t.cx - t.bx) * (t.ay - t.cy);
        if denom.abs() < 1e-20 {
            continue;
        }
        let u = ((t.by - t.cy) * (x - t.cx) + (t.cx - t.bx) * (y - t.cy)) / denom;
        let v = ((t.cy - t.ay) * (x - t.cx) + (t.ax - t.cx) * (y - t.cy)) / denom;
        let w = 1.0 - u - v;
        if u >= -1e-6 && v >= -1e-6 && w >= -1e-6 {
            return Some(u * t.az + v * t.bz + w * t.cz);
        }
    }
    None
}

#[inline]
fn nearest_edge_z(
    poly: &IndexedFlattenPoly,
    x: f64,
    y: f64,
    m_per_deg_lon: f64,
    m_per_deg_lat: f64,
    max_d2: f64,
) -> Option<(f64, f64)> {
    let mut best_d2 = max_d2;
    let mut best_z = 0.0;
    let mut found = false;
    for seg in &poly.segs {
        let dx = (seg.bx - seg.ax) * m_per_deg_lon;
        let dy = (seg.by - seg.ay) * m_per_deg_lat;
        let px = (x - seg.ax) * m_per_deg_lon;
        let py = (y - seg.ay) * m_per_deg_lat;
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 1e-12 {
            ((px * dx + py * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let rx = px - t * dx;
        let ry = py - t * dy;
        let d2 = rx * rx + ry * ry;
        if d2 < best_d2 {
            best_d2 = d2;
            best_z = seg.az + t * (seg.bz - seg.az);
            found = true;
        }
    }
    if found {
        Some((best_d2.sqrt(), best_z))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_and_interpolates_sloped_3d_polygon() {
        // Sloped ramp from z=100 at west (0.0) to z=200 at east (0.01)
        let poly = vec![vec![
            (0.0, 0.0, 100.0),
            (0.01, 0.0, 200.0),
            (0.01, 0.01, 200.0),
            (0.0, 0.01, 100.0),
        ]];
        let idx = SpatialFlattenIndex::from_rings(&[poly], 0.0, FlattenDatum::Wgs84);
        let bounds = GeoBounds::new(0.0, 0.0, 0.01, 0.01);
        // side_samples = 1*64 + 5 = 69 (core [2..=66], center col=34, row=34)
        let side = 69usize;
        let mut grid = vec![500.0_f32; side * side];
        let mut valid = vec![0_u8; side * side];
        idx.apply_to_grid(&mut grid, Some(&mut valid), side, &bounds, None, 0.0);

        assert!(
            (grid[34 * side + 34] - 150.0).abs() < 1e-3,
            "got {}",
            grid[34 * side + 34]
        );
        assert!((grid[34 * side + 2] - 100.0).abs() < 1e-3);
        assert!((grid[34 * side + 66] - 200.0).abs() < 1e-3);
        assert_eq!(valid[34 * side + 34], 1);
    }

    #[test]
    fn parses_inline_bbox_zone_and_flattens() {
        let idx = SpatialFlattenIndex::load_combined(
            None,
            Some("0.002,0.002,0.008,0.008,123.5"),
            &[],
            0.0,
            FlattenDatum::Wgs84,
        )
        .expect("inline bbox zone should parse");
        let bounds = GeoBounds::new(0.0, 0.0, 0.01, 0.01);
        let side = 69usize;
        let mut grid = vec![500.0_f32; side * side];
        idx.apply_to_grid(&mut grid, None, side, &bounds, None, 0.0);

        assert!((grid[34 * side + 34] - 123.5).abs() < 1e-3);
        // Outside zone stays untouched when blend=0
        assert!((grid[2 * side + 2] - 500.0).abs() < 1e-3);
    }

    #[test]
    fn parses_inline_vertex_list_and_wkt_polygon_z() {
        let verts = parse_flatten_zone("0.0 0.0 100, 0.01 0.0 200, 0.01 0.01 200, 0.0 0.01 100")
            .expect("vertex list should parse");
        assert_eq!(verts.len(), 1);
        assert_eq!(verts[0].len(), 4);

        let wkt = parse_flatten_zone(
            "POLYGON Z ((0.0 0.0 100, 0.01 0.0 200, 0.01 0.01 200, 0.0 0.01 100, 0.0 0.0 100))",
        )
        .expect("WKT POLYGON Z should parse");
        assert_eq!(wkt.len(), 1);
        assert!(wkt[0].len() >= 4);
    }

    #[test]
    fn rejects_invalid_inline_zone_specs() {
        assert!(parse_flatten_zone("").is_err());
        assert!(parse_flatten_zone("0.02,0.0,0.01,0.01,100.0").is_err());
        assert!(parse_flatten_zone("0.0 0.0 100, 0.01 0.0 200").is_err());
        assert!(parse_flatten_zone("POLYGON ((0 0, 1 0, 1 1, 0 0))").is_err());
    }

    #[test]
    fn per_polygon_blend_overrides_global_blend() {
        let dir = std::env::temp_dir().join(format!(
            "cesium_tiler_flatten_blend_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let geojson_path = dir.join("multi_zone.geojson");
        let geojson = r#"{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "elevation": 100.0, "blend_m": 0.0 },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[
          [0.001, 0.001], [0.003, 0.001], [0.003, 0.003], [0.001, 0.003], [0.001, 0.001]
        ]]
      }
    },
    {
      "type": "Feature",
      "properties": { "elevation": 200.0 },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[
          [0.006, 0.006], [0.008, 0.006], [0.008, 0.008], [0.006, 0.008], [0.006, 0.006]
        ]]
      }
    }
  ]
}"#;
        std::fs::write(&geojson_path, geojson).unwrap();

        let idx = SpatialFlattenIndex::load(&geojson_path, &[], 200.0, FlattenDatum::Wgs84)
            .expect("multi-zone GeoJSON should load");
        assert_eq!(idx.polys.len(), 2);
        assert!((idx.polys[0].blend_meters - 0.0).abs() < 1e-6);
        assert!((idx.polys[1].blend_meters - 200.0).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
