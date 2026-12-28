//! Terrain-conforming 2.5D polygon draping (`--drape-step`) using an isotropic
//! Fibonacci interior lattice, second-order curvature pruning (`d²z`), and
//! `spade` Constrained Delaunay Triangulation (CDT).
//!
//! When `--dem` is provided and a surface polygon (`Vegetation`, `SportsField`,
//! `Cadastre`) spans more vertical relief than `drape_max_dz_m` (default `2.0 m`),
//! its boundary edges are subdivided at `drape_step_m`, interior Fibonacci points
//! are sampled and pruned on locally planar slopes, and `spade` builds a watertight
//! CDT surface whose canopy (`z_dem + height_m`) and trapezoidal side walls
//! (`z_dem - skirt` -> `z_dem + height_m`) follow steep terrain without floating.

use spade::{ConstrainedDelaunayTriangulation, Point2, Triangulation};
use std::collections::HashMap;

const MAX_INTERIOR_FIB_POINTS: usize = 4096;
const GOLDEN_RATIO_CONJ: f64 = 0.618_033_988_749_894_9;

/// Options controlling terrain-conforming 2.5D polygon draping (`--drape-step`, `--drape-max-dz`,
/// `--drape-curvature`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DrapeSurfaceOptions {
    /// Fibonacci interior point spacing in meters (`None` or `<= 0` disables 2.5D draping).
    pub(crate) step_m: Option<f64>,
    /// Minimum polygon DEM relief (`max_z - min_z`, meters) required to trigger CDT draping.
    pub(crate) max_dz_m: f64,
    /// Second-order curvature threshold (`|d²z|`, meters) below which planar interior points are pruned.
    pub(crate) curvature_m: f64,
}

impl Default for DrapeSurfaceOptions {
    fn default() -> Self {
        Self {
            step_m: None,
            max_dz_m: 2.0,
            curvature_m: 0.5,
        }
    }
}

/// Shared entry point used by both `ingest.rs` (OGR) and `tiles3d_fast_io.rs` (FlatGeobuf/Parquet).
/// Updates `z_bot`/`z_top` to the draped min/max envelope when a `DrapedSurface` is built.
#[allow(clippy::too_many_arguments)]
pub(crate) fn maybe_build_draped_surface(
    kind: super::LayerKind,
    base_ortho: Option<f64>,
    rings: &[Vec<(f64, f64)>],
    lat_c: f64,
    opts: DrapeSurfaceOptions,
    height_m: f64,
    skirt_m: f64,
    geoid_shift_m: f64,
    dem: Option<&super::DemSampler>,
    z_bot: &mut f64,
    z_top: &mut f64,
) -> Option<DrapedSurface> {
    if base_ortho.is_some()
        || !matches!(
            kind,
            super::LayerKind::Vegetation
                | super::LayerKind::SportsField
                | super::LayerKind::Cadastre
        )
    {
        return None;
    }
    let step_m = opts.step_m.filter(|&s| s > 0.0)?;
    let dem_ref = dem?;
    let ds = build_draped_surface(
        rings,
        lat_c,
        step_m,
        opts.max_dz_m,
        opts.curvature_m,
        height_m,
        skirt_m,
        geoid_shift_m,
        |lo, la| dem_ref.sample_lonlat(lo, la),
    )?;
    *z_bot = ds
        .vertices
        .iter()
        .map(|v| v.2)
        .fold(f64::INFINITY, f64::min);
    *z_top = ds
        .vertices
        .iter()
        .map(|v| v.3)
        .fold(f64::NEG_INFINITY, f64::max);
    Some(ds)
}

/// Watertight 2.5D triangulated surface for terrain-conforming extrusion in `tiles3d/mesh.rs`.
#[derive(Debug, Clone)]
pub(crate) struct DrapedSurface {
    /// Vertex positions in `(lon_deg, lat_deg, z_bot_m, z_top_m)`.
    pub(crate) vertices: Vec<(f64, f64, f64, f64)>,
    /// Triangle indices `(i0, i1, i2)` into `vertices` (CCW in `(lon, lat)`).
    pub(crate) triangles: Vec<[usize; 3]>,
    /// Ordered vertex-index rings `[exterior, holes...]` for trapezoidal side-wall extrusion.
    pub(crate) contour_rings: Vec<Vec<usize>>,
}

/// Ray-casting point-in-ring test in `(lon, lat)` degrees.
#[inline]
pub(crate) fn point_in_ring(lon: f64, lat: f64, ring: &[(f64, f64)]) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = ring[i];
        let (xj, yj) = ring[j];
        if ((yi > lat) != (yj > lat))
            && (lon < (xj - xi) * (lat - yi) / (yj - yi + f64::EPSILON) + xi)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Return `true` if `(lon, lat)` lies inside the exterior ring and outside all holes.
#[inline]
fn point_in_polygon(lon: f64, lat: f64, rings: &[Vec<(f64, f64)>]) -> bool {
    if rings.is_empty() || !point_in_ring(lon, lat, &rings[0]) {
        return false;
    }
    !rings[1..].iter().any(|h| point_in_ring(lon, lat, h))
}

/// Subdivide ring edges longer than `step_deg_lon`/`step_deg_lat` so boundary walls hug ridges/valleys.
fn subdivide_ring(
    ring: &[(f64, f64)],
    m_per_deg_lon: f64,
    m_per_deg_lat: f64,
    step_m: f64,
) -> Vec<(f64, f64)> {
    let n = ring.len();
    if n < 3 || step_m <= 0.0 {
        return ring.to_vec();
    }
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let (x0, y0) = ring[i];
        let (x1, y1) = ring[(i + 1) % n];
        out.push((x0, y0));
        let dx_m = (x1 - x0) * m_per_deg_lon;
        let dy_m = (y1 - y0) * m_per_deg_lat;
        let len_m = (dx_m * dx_m + dy_m * dy_m).sqrt();
        if len_m > step_m * 1.25 {
            let segs = (len_m / step_m).ceil().min(64.0) as usize;
            for k in 1..segs {
                let t = k as f64 / segs as f64;
                out.push((x0 + t * (x1 - x0), y0 + t * (y1 - y0)));
            }
        }
    }
    out
}

/// Generate metric-isotropic Fibonacci lattice candidate points inside `[min_lon..max_lon, min_lat..max_lat]`.
fn generate_fibonacci_candidates(
    min_lon: f64,
    max_lon: f64,
    min_lat: f64,
    max_lat: f64,
    m_per_deg_lon: f64,
    m_per_deg_lat: f64,
    step_m: f64,
) -> Vec<(f64, f64)> {
    let width_m = (max_lon - min_lon) * m_per_deg_lon;
    let height_m = (max_lat - min_lat) * m_per_deg_lat;
    if width_m <= step_m || height_m <= step_m {
        return Vec::new();
    }
    let area_m2 = width_m * height_m;
    let raw_count = (area_m2 / (step_m * step_m)).ceil() as usize;
    let n = raw_count.clamp(1, MAX_INTERIOR_FIB_POINTS);
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let u = (i as f64 + 0.5) / n as f64;
        let v = ((i as f64) * GOLDEN_RATIO_CONJ).fract();
        let lon = min_lon + u * (max_lon - min_lon);
        let lat = min_lat + v * (max_lat - min_lat);
        pts.push((lon, lat));
    }
    pts
}

/// Build a terrain-conforming [`DrapedSurface`] if the polygon's DEM relief exceeds `max_dz_m`.
///
/// Returns `Ok(None)` when the polygon is locally flat (`max_z - min_z <= max_dz_m`), or if CDT
/// cannot be constructed (e.g. self-intersecting GIS ring), allowing the caller to use the fast
/// flat-prism earcut path with zero overhead.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_draped_surface(
    rings: &[Vec<(f64, f64)>],
    lat_c: f64,
    step_m: f64,
    max_dz_m: f64,
    curvature_m: f64,
    height_m: f64,
    skirt_m: f64,
    geoid_shift_m: f64,
    mut sample_dem: impl FnMut(f64, f64) -> Option<f64>,
) -> Option<DrapedSurface> {
    if rings.is_empty() || rings[0].len() < 3 || step_m <= 0.0 {
        return None;
    }

    // 1. Probe contour vertices, edge midpoints, and bbox center so a polygon spanning a valley
    // or ridge between equal-elevation corners is still detected as non-flat.
    let mut min_z = f64::INFINITY;
    let mut max_z = f64::NEG_INFINITY;
    let mut sum_lon = 0.0;
    let mut sum_lat = 0.0;
    let ext = &rings[0];
    for (i, &(lon, lat)) in ext.iter().enumerate() {
        sum_lon += lon;
        sum_lat += lat;
        if let Some(z) = sample_dem(lon, lat) {
            min_z = min_z.min(z);
            max_z = max_z.max(z);
        }
        let (nx, ny) = ext[(i + 1) % ext.len()];
        if let Some(z) = sample_dem(0.5 * (lon + nx), 0.5 * (lat + ny)) {
            min_z = min_z.min(z);
            max_z = max_z.max(z);
        }
    }
    let c_lon = sum_lon / ext.len() as f64;
    let c_lat = sum_lat / ext.len() as f64;
    if let Some(z) = sample_dem(c_lon, c_lat) {
        min_z = min_z.min(z);
        max_z = max_z.max(z);
    }
    if !min_z.is_finite() || (max_z - min_z) <= max_dz_m {
        return None;
    }

    let m_per_deg_lat = 111_320.0;
    let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);

    let mut raw_min_lon = f64::INFINITY;
    let mut raw_max_lon = f64::NEG_INFINITY;
    let mut raw_min_lat = f64::INFINITY;
    let mut raw_max_lat = f64::NEG_INFINITY;
    for &(lon, lat) in &rings[0] {
        raw_min_lon = raw_min_lon.min(lon);
        raw_max_lon = raw_max_lon.max(lon);
        raw_min_lat = raw_min_lat.min(lat);
        raw_max_lat = raw_max_lat.max(lat);
    }
    let bbox_area_m2 = ((raw_max_lon - raw_min_lon) * m_per_deg_lon)
        * ((raw_max_lat - raw_min_lat) * m_per_deg_lat);
    let eff_step_m = (bbox_area_m2 / MAX_INTERIOR_FIB_POINTS as f64)
        .sqrt()
        .max(step_m);

    // 2. Subdivide long boundary edges so side walls follow terrain ridges/valleys.
    let sub_rings: Vec<Vec<(f64, f64)>> = rings
        .iter()
        .map(|r| subdivide_ring(r, m_per_deg_lon, m_per_deg_lat, eff_step_m))
        .collect();

    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for &(lon, lat) in &sub_rings[0] {
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
    }

    // 3. Insert boundary vertices & constrained edges into spade CDT.
    let mut cdt: ConstrainedDelaunayTriangulation<Point2<f64>> =
        ConstrainedDelaunayTriangulation::new();
    let mut vertices: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut handle_to_idx: HashMap<spade::handles::FixedVertexHandle, usize> = HashMap::new();
    let mut contour_rings: Vec<Vec<usize>> = Vec::with_capacity(sub_rings.len());

    let fallback_z = 0.5 * (min_z + max_z);
    for ring in &sub_rings {
        let mut ring_indices = Vec::with_capacity(ring.len());
        let mut ring_handles = Vec::with_capacity(ring.len());
        for &(lon, lat) in ring {
            let z_dem = sample_dem(lon, lat).unwrap_or(fallback_z);
            let h = cdt.insert(Point2::new(lon, lat)).ok()?;
            let idx = *handle_to_idx.entry(h).or_insert_with(|| {
                let i = vertices.len();
                let z = z_dem + geoid_shift_m;
                vertices.push((lon, lat, z - skirt_m, z + height_m));
                i
            });
            ring_indices.push(idx);
            ring_handles.push(h);
        }
        for i in 0..ring_handles.len() {
            let h0 = ring_handles[i];
            let h1 = ring_handles[(i + 1) % ring_handles.len()];
            if h0 != h1 && cdt.can_add_constraint(h0, h1) {
                let _ = cdt.add_constraint(h0, h1);
            } else if h0 != h1 {
                // Self-intersecting GIS contour: gracefully fall back to earcut.
                return None;
            }
        }
        contour_rings.push(ring_indices);
    }

    // 4. Generate Fibonacci interior points + second-order curvature pruning (d²z).
    let d_lon = (eff_step_m * 0.5) / m_per_deg_lon;
    let d_lat = (eff_step_m * 0.5) / m_per_deg_lat;
    let candidates = generate_fibonacci_candidates(
        min_lon,
        max_lon,
        min_lat,
        max_lat,
        m_per_deg_lon,
        m_per_deg_lat,
        eff_step_m,
    );
    for (lon, lat) in candidates {
        if !point_in_polygon(lon, lat, &sub_rings) {
            continue;
        }
        let Some(zc) = sample_dem(lon, lat) else {
            continue;
        };
        if curvature_m > 0.0 {
            let zx0 = sample_dem(lon - d_lon, lat).unwrap_or(zc);
            let zx1 = sample_dem(lon + d_lon, lat).unwrap_or(zc);
            let zy0 = sample_dem(lon, lat - d_lat).unwrap_or(zc);
            let zy1 = sample_dem(lon, lat + d_lat).unwrap_or(zc);
            let d2x = (zx1 - 2.0 * zc + zx0).abs();
            let d2y = (zy1 - 2.0 * zc + zy0).abs();
            if d2x.max(d2y) < curvature_m {
                continue;
            }
        }
        if let Ok(h) = cdt.insert(Point2::new(lon, lat)) {
            handle_to_idx.entry(h).or_insert_with(|| {
                let i = vertices.len();
                let z = zc + geoid_shift_m;
                vertices.push((lon, lat, z - skirt_m, z + height_m));
                i
            });
        }
    }

    // 5. Extract inner CDT triangles (excluding exterior/hole triangles via centroid test).
    let mut triangles = Vec::new();
    for face in cdt.inner_faces() {
        let [v0, v1, v2] = face.vertices();
        let p0 = v0.position();
        let p1 = v1.position();
        let p2 = v2.position();
        let cx = (p0.x + p1.x + p2.x) / 3.0;
        let cy = (p0.y + p1.y + p2.y) / 3.0;
        if !point_in_polygon(cx, cy, &sub_rings) {
            continue;
        }
        let Some(&i0) = handle_to_idx.get(&v0.fix()) else {
            continue;
        };
        let Some(&i1) = handle_to_idx.get(&v1.fix()) else {
            continue;
        };
        let Some(&i2) = handle_to_idx.get(&v2.fix()) else {
            continue;
        };
        // Ensure CCW winding in (lon, lat) so roof normals point +Up.
        let cross = (p1.x - p0.x) * (p2.y - p0.y) - (p1.y - p0.y) * (p2.x - p0.x);
        if cross > 0.0 {
            triangles.push([i0, i1, i2]);
        } else if cross < 0.0 {
            triangles.push([i0, i2, i1]);
        }
    }

    if triangles.is_empty() {
        return None;
    }

    Some(DrapedSurface {
        vertices,
        triangles,
        contour_rings,
    })
}
