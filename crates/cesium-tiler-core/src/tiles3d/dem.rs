//! Vector file discovery and DEM elevation sampling (`TerrainSqliteSampler` / `GdalDemSampler`)
//! for ground-clamped OGC 3D Tiles 1.1 generation.

use super::{coord_for_lonlat, LayerKind};
use crate::gdal_io::ensure_gdal_registered;
use crate::tiling::TileCoord;
use anyhow::{anyhow, Result};
use gdal_sys as sys;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};

fn is_vector_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "gpkg" | "parquet" | "fgb" | "geojson" | "shp" | "pbf"
            )
        })
}

pub(super) fn discover_vector_files(
    inputs: &[PathBuf],
    include_extra: bool,
) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for inp in inputs {
        if !inp.exists() {
            return Err(anyhow!("Input path '{}' does not exist", inp.display()));
        }
        if inp.is_dir() {
            collect_vector_recursive(inp, include_extra, &mut files)?;
        } else {
            files.push(inp.clone());
        }
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        return Err(anyhow!(
            "No supported 3D vector files (.gpkg, .parquet, .fgb, .geojson, .shp) found in {:?}",
            inputs
        ));
    }
    Ok(files)
}

fn collect_vector_recursive(dir: &Path, include_extra: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            collect_vector_recursive(&p, include_extra, out)?;
        } else if is_vector_ext(&p) {
            let lc = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Skip known non-3D link/auxiliary tables in multi-layer GIS archives
            let is_non_3d_aux = lc.contains("_lien_")
                || lc.contains("_link_")
                || lc.contains("adresse_ban")
                || lc.contains("bassin_versant")
                || lc.contains("cours_d_eau")
                || lc.contains("plan_d_eau")
                || lc.contains("surface_hydrographique")
                || lc.contains("troncon_hydrographique")
                || lc.contains("limite_terre_mer")
                || lc.contains("cimetiere")
                || lc.contains("cemetery")
                || lc.contains("orographique");
            if is_non_3d_aux {
                continue;
            }
            let kind = LayerKind::from_path(&p);
            if include_extra || matches!(kind, LayerKind::Building | LayerKind::Tank) {
                out.push(p);
            }
        }
    }
    Ok(())
}

/// Choose realistic PBR roof & wall colors from generic (English/French/OSM) attributes.
pub(crate) fn classify_colors(
    kind: LayerKind,
    usage: &str,
    nature: &str,
    roof_mat: &str,
    wall_mat: &str,
) -> ([u8; 4], [u8; 4]) {
    let u = usage.to_ascii_lowercase();
    let n = nature.to_ascii_lowercase();
    let rm = roof_mat.to_ascii_lowercase();
    let wm = wall_mat.to_ascii_lowercase();

    match kind {
        LayerKind::Tank => return ([155, 178, 195, 255], [190, 200, 208, 255]),
        LayerKind::Tower => return ([148, 158, 170, 255], [134, 144, 156, 255]),
        LayerKind::Structure => {
            if n.contains("dam")
                || n.contains("barrage")
                || n.contains("dike")
                || n.contains("digue")
                || n.contains("lock")
            {
                return ([172, 170, 164, 255], [154, 152, 146, 255]);
            }
            return ([160, 164, 168, 255], [146, 148, 152, 255]);
        }
        LayerKind::SportsField => {
            if n.contains("pool")
                || n.contains("swim")
                || n.contains("bassin")
                || n.contains("piscine")
            {
                return ([68, 148, 206, 255], [190, 198, 206, 255]);
            } else if n.contains("tennis")
                || n.contains("track")
                || n.contains("athl")
                || n.contains("piste")
            {
                return ([184, 102, 68, 255], [160, 90, 62, 255]);
            } else if n.contains("football")
                || n.contains("soccer")
                || n.contains("rugby")
                || n.contains("grand terrain")
            {
                return ([72, 146, 76, 255], [60, 120, 64, 255]);
            }
            return ([112, 142, 118, 255], [96, 122, 100, 255]);
        }
        LayerKind::PointConstruction => {
            if n.contains("eolienne") || n.contains("éolienne") || n.contains("wind") {
                return ([242, 244, 248, 255], [232, 236, 240, 255]);
            } else if n.contains("phare") || n.contains("lighthouse") {
                return ([215, 72, 62, 255], [238, 240, 244, 255]);
            } else if n.contains("clocher") || n.contains("minaret") || n.contains("spire") {
                return ([105, 118, 134, 255], [214, 206, 190, 255]);
            } else if n.contains("chemin") || n.contains("torch") {
                return ([178, 96, 74, 255], [148, 136, 126, 255]);
            } else if n.contains("croix") || n.contains("calvaire") {
                return ([196, 190, 178, 255], [182, 176, 164, 255]);
            }
            return ([162, 170, 180, 255], [148, 156, 166, 255]);
        }
        LayerKind::LinearConstruction => {
            if n.contains("pont") || n.contains("viaduc") || n.contains("bridge") {
                return ([172, 176, 182, 255], [154, 158, 164, 255]);
            } else if n.contains("portique") {
                return ([196, 86, 62, 255], [176, 76, 54, 255]);
            } else if n.contains("barrage") || n.contains("quai") {
                return ([162, 164, 168, 255], [144, 146, 150, 255]);
            } else if n.contains("clôture") || n.contains("cloture") {
                return ([122, 126, 118, 255], [108, 112, 104, 255]);
            }
            return ([202, 194, 178, 255], [188, 180, 164, 255]);
        }
        LayerKind::PowerLine => return ([168, 176, 186, 255], [150, 158, 168, 255]),
        LayerKind::Cadastre => return ([218, 196, 140, 255], [186, 164, 114, 255]),
        LayerKind::Vegetation => {
            if n.contains("conif")
                || n.contains("résineux")
                || n.contains("resineux")
                || n.contains("pin")
                || n.contains("sapin")
                || n.contains("épicéa")
                || n.contains("epicea")
                || n.contains("douglas")
                || n.contains("mélèze")
                || n.contains("meleze")
            {
                return ([42, 88, 48, 255], [34, 72, 40, 255]);
            } else if n.contains("haie") || n.contains("hedge") || n.contains("arbust") {
                return ([72, 124, 58, 255], [58, 102, 46, 255]);
            }
            return ([58, 112, 52, 255], [46, 92, 42, 255]);
        }
        LayerKind::Building => {}
    }

    let roof = if n.contains("church")
        || n.contains("cathedral")
        || n.contains("castle")
        || n.contains("eglise")
        || n.contains("église")
        || n.contains("chapelle")
        || n.contains("château")
        || n.contains("chateau")
    {
        [105, 118, 134, 255] // heritage slate
    } else if rm.contains("tile") || rm.contains("tuile") || rm.contains("terracotta") {
        [176, 92, 68, 255] // terracotta tiles
    } else if rm.contains("slate") || rm.contains("ardoise") {
        [88, 98, 112, 255] // slate grey-blue
    } else if rm.contains("zinc")
        || rm.contains("metal")
        || rm.contains("métal")
        || rm.contains("steel")
        || rm.contains("tôle")
    {
        [148, 156, 165, 255] // metallic grey
    } else if rm.contains("concrete") || rm.contains("béton") || rm.contains("beton") {
        [162, 160, 155, 255] // flat concrete roof
    } else if u.contains("industrial")
        || u.contains("industriel")
        || u.contains("warehouse")
        || u.contains("commercial")
        || u.contains("agricultural")
        || u.contains("agricole")
    {
        [142, 148, 156, 255] // industrial/commercial metal roof
    } else if u.contains("religious")
        || u.contains("religieux")
        || u.contains("sport")
        || u.contains("public")
    {
        [120, 132, 146, 255]
    } else {
        [164, 98, 76, 255] // warm roof default
    };

    let wall = if wm.contains("stone") || wm.contains("pierre") {
        [218, 208, 188, 255]
    } else if wm.contains("brick") || wm.contains("brique") {
        [204, 158, 134, 255]
    } else if wm.contains("wood") || wm.contains("timber") || wm.contains("bois") {
        [176, 142, 108, 255]
    } else if wm.contains("metal")
        || wm.contains("métal")
        || wm.contains("glass")
        || u.contains("industrial")
        || u.contains("industriel")
    {
        [204, 208, 214, 255]
    } else {
        [232, 226, 214, 255] // warm plaster/concrete facade
    };

    (roof, wall)
}

pub(crate) unsafe fn get_opt_double(feat: sys::OGRFeatureH, idx: i32) -> Option<f64> {
    if idx < 0 || sys::OGR_F_IsFieldSetAndNotNull(feat, idx) == 0 {
        return None;
    }
    let v = sys::OGR_F_GetFieldAsDouble(feat, idx);
    if v.is_finite() && v > -9000.0 && v < 9000.0 {
        Some(v)
    } else {
        None
    }
}

pub(crate) unsafe fn get_opt_string(feat: sys::OGRFeatureH, idx: i32) -> String {
    if idx < 0 || sys::OGR_F_IsFieldSetAndNotNull(feat, idx) == 0 {
        return String::new();
    }
    let p = sys::OGR_F_GetFieldAsString(feat, idx);
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

pub(super) unsafe fn get_opt_int(feat: sys::OGRFeatureH, idx: i32) -> u16 {
    if idx < 0 || sys::OGR_F_IsFieldSetAndNotNull(feat, idx) == 0 {
        return 0;
    }
    let v = sys::OGR_F_GetFieldAsInteger(feat, idx);
    v.clamp(0, u16::MAX as i32) as u16
}

pub(super) unsafe fn extract_valid_z_mean(geom: sys::OGRGeometryH, sum: &mut f64, cnt: &mut usize) {
    if sys::OGR_G_Is3D(geom) == 0 {
        return;
    }
    let raw_type = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match raw_type {
        1 | 2 => {
            let n_pts = sys::OGR_G_GetPointCount(geom);
            for i in 0..n_pts {
                let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                sys::OGR_G_GetPoint(geom, i, &mut x, &mut y, &mut z);
                if z.is_finite() && z > -500.0 && z < 9000.0 {
                    *sum += z;
                    *cnt += 1;
                }
            }
        }
        3..=7 => {
            let n_sub = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n_sub {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    extract_valid_z_mean(sub, sum, cnt);
                }
            }
        }
        _ => {}
    }
}

pub(super) unsafe fn extract_points_with_z(
    geom: sys::OGRGeometryH,
    to_wgs84_ct: sys::OGRCoordinateTransformationH,
    out: &mut Vec<(f64, f64, f64)>,
) {
    let raw_type = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match raw_type {
        1 => {
            if sys::OGR_G_GetPointCount(geom) > 0 {
                let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                sys::OGR_G_GetPoint(geom, 0, &mut x, &mut y, &mut z);
                if z.is_finite() && z > -500.0 && z < 9000.0 {
                    let z_orig = z;
                    if !to_wgs84_ct.is_null() {
                        let mut dummy_z = 0.0;
                        sys::OCTTransform(to_wgs84_ct, 1, &mut x, &mut y, &mut dummy_z);
                    }
                    out.push((x, y, z_orig));
                }
            }
        }
        4 | 7 => {
            let n_sub = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n_sub {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    extract_points_with_z(sub, to_wgs84_ct, out);
                }
            }
        }
        _ => {}
    }
}

pub(super) unsafe fn extract_linestrings_with_z(
    geom: sys::OGRGeometryH,
    to_wgs84_ct: sys::OGRCoordinateTransformationH,
    out: &mut Vec<Vec<(f64, f64, f64)>>,
) {
    let raw_type = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match raw_type {
        2 => {
            let n_pts = sys::OGR_G_GetPointCount(geom);
            if n_pts >= 2 {
                let mut line: Vec<(f64, f64, f64)> = Vec::with_capacity(n_pts as usize);
                for i in 0..n_pts {
                    let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                    sys::OGR_G_GetPoint(geom, i, &mut x, &mut y, &mut z);
                    if !z.is_finite() || z <= -500.0 || z >= 9000.0 {
                        continue;
                    }
                    let z_orig = z;
                    if !to_wgs84_ct.is_null() {
                        let mut dummy_z = 0.0;
                        sys::OCTTransform(to_wgs84_ct, 1, &mut x, &mut y, &mut dummy_z);
                    }
                    if let Some(&(lx, ly, _)) = line.last() {
                        if (lx - x).abs() < 1e-9 && (ly - y).abs() < 1e-9 {
                            continue;
                        }
                    }
                    line.push((x, y, z_orig));
                }
                if line.len() >= 2 {
                    out.push(line);
                }
            }
        }
        5 | 7 => {
            let n_sub = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n_sub {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    extract_linestrings_with_z(sub, to_wgs84_ct, out);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn build_regular_polygon(
    lon_c: f64,
    lat_c: f64,
    radius_m: f64,
    sides: usize,
) -> Vec<(f64, f64)> {
    let n = sides.max(4);
    let m_per_deg_lat = 111_320.0;
    let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
    let mut ring = Vec::with_capacity(n);
    for i in 0..n {
        let ang = (i as f64) * std::f64::consts::TAU / (n as f64) + std::f64::consts::FRAC_PI_4;
        ring.push((
            lon_c + (radius_m * ang.cos()) / m_per_deg_lon,
            lat_c + (radius_m * ang.sin()) / m_per_deg_lat,
        ));
    }
    ring
}

pub(crate) fn build_ribbon_polygon(
    pts: &[(f64, f64)],
    half_width_m: f64,
) -> Option<Vec<(f64, f64)>> {
    if pts.len() < 2 {
        return None;
    }
    let lat_mid = pts[pts.len() / 2].1;
    let m_per_deg_lat = 111_320.0;
    let m_per_deg_lon = 111_320.0 * lat_mid.to_radians().cos().abs().max(0.1);
    let mut left = Vec::with_capacity(pts.len());
    let mut right = Vec::with_capacity(pts.len());

    for i in 0..pts.len() {
        let (p_prev, p_next) = if i == 0 {
            (pts[0], pts[1])
        } else if i + 1 == pts.len() {
            (pts[i - 1], pts[i])
        } else {
            (pts[i - 1], pts[i + 1])
        };
        let dx = (p_next.0 - p_prev.0) * m_per_deg_lon;
        let dy = (p_next.1 - p_prev.1) * m_per_deg_lat;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-6 {
            continue;
        }
        let nx = -dy / len;
        let ny = dx / len;
        let dlon = (nx * half_width_m) / m_per_deg_lon;
        let dlat = (ny * half_width_m) / m_per_deg_lat;
        left.push((pts[i].0 + dlon, pts[i].1 + dlat));
        right.push((pts[i].0 - dlon, pts[i].1 - dlat));
    }
    if left.len() < 2 {
        return None;
    }
    left.extend(right.into_iter().rev());
    Some(left)
}

/// Return `(radius_m, sides, default_height_m, eaves_ratio, is_wind_turbine)` for BD TOPO point constructions.
pub(crate) fn point_construction_spec(
    nature: &str,
    hauteur: Option<f64>,
) -> (f64, usize, f64, f64, bool) {
    let n = nature.to_ascii_lowercase();
    if n.contains("eolienne") || n.contains("éolienne") || n.contains("wind") {
        let h = hauteur.filter(|&v| v >= 10.0).unwrap_or(80.0);
        (2.4, 8, h, 1.0, true)
    } else if n.contains("phare") || n.contains("lighthouse") {
        let h = hauteur.filter(|&v| v >= 3.0).unwrap_or(25.0);
        (3.0, 8, h, 0.85, false)
    } else if n.contains("clocher") || n.contains("minaret") || n.contains("spire") {
        let h = hauteur.filter(|&v| v >= 3.0).unwrap_or(25.0);
        (2.6, 4, h, 0.72, false)
    } else if n.contains("chemin") || n.contains("torch") {
        let h = hauteur.filter(|&v| v >= 3.0).unwrap_or(30.0);
        (1.8, 8, h, 1.0, false)
    } else if n.contains("antenne") {
        let h = hauteur.filter(|&v| v >= 3.0).unwrap_or(30.0);
        (1.0, 4, h, 1.0, false)
    } else if n.contains("transformateur") {
        let h = hauteur.filter(|&v| v >= 1.5).unwrap_or(3.2);
        (1.8, 4, h, 1.0, false)
    } else if n.contains("puits") {
        let h = hauteur.filter(|&v| v >= 1.5).unwrap_or(5.0);
        (2.0, 4, h, 1.0, false)
    } else if n.contains("croix") || n.contains("calvaire") {
        let h = hauteur.filter(|&v| v >= 1.5).unwrap_or(3.5);
        (0.6, 4, h, 1.0, false)
    } else {
        let h = hauteur.filter(|&v| v >= 1.5).unwrap_or(15.0);
        (2.2, 6, h, 1.0, false)
    }
}

/// Return `Some((half_width_m, height_m))` for linear constructions / hedges (`None` skips underground tunnels).
pub(crate) fn linear_construction_spec(kind: LayerKind, nature: &str) -> Option<(f64, f64)> {
    let n = nature.to_ascii_lowercase();
    if n.contains("tunnel") {
        return None;
    }
    if kind == LayerKind::Vegetation {
        return Some((1.2, 3.0));
    }
    if n.contains("pont") || n.contains("viaduc") || n.contains("bridge") {
        Some((3.0, 1.8))
    } else if n.contains("barrage") || n.contains("dam") {
        Some((2.0, 8.0))
    } else if n.contains("quai") {
        Some((1.5, 2.5))
    } else if n.contains("portique") {
        Some((1.2, 18.0))
    } else if n.contains("fronton") {
        Some((0.6, 10.0))
    } else if n.contains("anti-bruit") {
        Some((0.35, 3.5))
    } else if n.contains("mur") {
        Some((0.35, 2.5))
    } else if n.contains("ruine") {
        Some((0.45, 1.5))
    } else if n.contains("clôture") || n.contains("cloture") {
        Some((0.18, 1.5))
    } else {
        Some((0.4, 2.0))
    }
}

pub(crate) fn vegetation_height_m(nature: &str, hauteur: Option<f64>) -> f64 {
    if let Some(h) = hauteur.filter(|&v| v >= 1.5) {
        return h;
    }
    let n = nature.to_ascii_lowercase();
    if n.contains("conif")
        || n.contains("résineux")
        || n.contains("resineux")
        || n.contains("pin")
        || n.contains("sapin")
        || n.contains("épicéa")
        || n.contains("epicea")
        || n.contains("douglas")
    {
        18.0
    } else if n.contains("taillis")
        || n.contains("lande")
        || n.contains("fourré")
        || n.contains("haie")
    {
        5.5
    } else {
        14.0
    }
}

pub(crate) unsafe fn extract_polygons_from_geom(
    geom: sys::OGRGeometryH,
    out_polys: &mut Vec<Vec<Vec<(f64, f64)>>>,
) {
    let raw_type = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match raw_type {
        3 => {
            // wkbPolygon
            let n_rings = sys::OGR_G_GetGeometryCount(geom);
            if n_rings <= 0 {
                return;
            }
            let mut rings = Vec::with_capacity(n_rings as usize);
            for r in 0..n_rings {
                let ring = sys::OGR_G_GetGeometryRef(geom, r);
                if ring.is_null() {
                    continue;
                }
                let n_pts = sys::OGR_G_GetPointCount(ring);
                if n_pts < 3 {
                    continue;
                }
                let mut pts: Vec<(f64, f64)> = Vec::with_capacity(n_pts as usize);
                for i in 0..n_pts {
                    let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                    sys::OGR_G_GetPoint(ring, i, &mut x, &mut y, &mut z);
                    if let Some(&(lx, ly)) = pts.last() {
                        if (lx - x).abs() < 1e-11 && (ly - y).abs() < 1e-11 {
                            continue;
                        }
                    }
                    pts.push((x, y));
                }
                // Remove closing duplicate equal to first point
                if pts.len() >= 2 {
                    let first = pts[0];
                    let last = *pts.last().unwrap();
                    if (first.0 - last.0).abs() < 1e-11 && (first.1 - last.1).abs() < 1e-11 {
                        pts.pop();
                    }
                }
                if pts.len() >= 3 {
                    rings.push(pts);
                }
            }
            if !rings.is_empty() {
                out_polys.push(rings);
            }
        }
        6 | 7 => {
            let n_sub = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n_sub {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    extract_polygons_from_geom(sub, out_polys);
                }
            }
        }
        _ => {}
    }
}

pub(crate) enum DemSampler {
    Gdal(GdalDemSampler),
    TerrainSqlite(TerrainSqliteSampler),
    TerrainPmtiles(super::pmtiles_dem::TerrainPmtilesSampler),
}

impl DemSampler {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let name_lc = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name_lc.ends_with(".sqlite") || name_lc.ends_with(".mbtiles") {
            Ok(Self::TerrainSqlite(TerrainSqliteSampler::open(path)?))
        } else if name_lc.ends_with(".pmtiles") || name_lc.ends_with(".shards.json") {
            Ok(Self::TerrainPmtiles(
                super::pmtiles_dem::TerrainPmtilesSampler::open(path)?,
            ))
        } else {
            Ok(Self::Gdal(GdalDemSampler::open(path)?))
        }
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Gdal(g) => &g.path,
            Self::TerrainSqlite(s) => &s.path,
            Self::TerrainPmtiles(p) => &p.path,
        }
    }

    pub(crate) fn is_wgs84_ellipsoidal(&self) -> bool {
        matches!(self, Self::TerrainSqlite(_) | Self::TerrainPmtiles(_))
    }

    pub(crate) fn sample_lonlat(&self, lon: f64, lat: f64) -> Option<f64> {
        match self {
            Self::Gdal(g) => g.sample_lonlat(lon, lat),
            Self::TerrainSqlite(s) => s.sample_lonlat(lon, lat),
            Self::TerrainPmtiles(p) => p.sample_lonlat(lon, lat),
        }
    }
}

/// Interpolate WGS84 ellipsoidal height at `(lon, lat)` inside a decoded `quantized-mesh-1.0` tile.
pub(crate) fn sample_quantized_mesh_lonlat(
    mesh: &crate::quantized_mesh::DecodedQuantizedMesh,
    b: crate::tiling::GeoBounds,
    lon: f64,
    lat: f64,
) -> Option<f64> {
    let u_q = ((lon - b.west) / (b.east - b.west).max(1e-12)).clamp(0.0, 1.0) * 32767.0;
    let v_q = ((lat - b.south) / (b.north - b.south).max(1e-12)).clamp(0.0, 1.0) * 32767.0;

    let mut h_q_opt = None;
    for tri in mesh.indices.as_chunks::<3>().0 {
        let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        let (x0, y0) = (mesh.u[i0] as f64, mesh.v[i0] as f64);
        let (x1, y1) = (mesh.u[i1] as f64, mesh.v[i1] as f64);
        let (x2, y2) = (mesh.u[i2] as f64, mesh.v[i2] as f64);
        let det = (y1 - y2) * (x0 - x2) + (x2 - x1) * (y0 - y2);
        if det.abs() < 1e-6 {
            continue;
        }
        let l0 = ((y1 - y2) * (u_q - x2) + (x2 - x1) * (v_q - y2)) / det;
        let l1 = ((y2 - y0) * (u_q - x2) + (x0 - x2) * (v_q - y2)) / det;
        let l2 = 1.0 - l0 - l1;
        if l0 >= -1e-4 && l1 >= -1e-4 && l2 >= -1e-4 {
            h_q_opt = Some(
                l0 * mesh.height[i0] as f64
                    + l1 * mesh.height[i1] as f64
                    + l2 * mesh.height[i2] as f64,
            );
            break;
        }
    }
    let h_q = h_q_opt.or_else(|| {
        mesh.u
            .iter()
            .zip(mesh.v.iter())
            .zip(mesh.height.iter())
            .min_by(|((au, av), _), ((bu, bv), _)| {
                let da = (**au as f64 - u_q).powi(2) + (**av as f64 - v_q).powi(2);
                let db = (**bu as f64 - u_q).powi(2) + (**bv as f64 - v_q).powi(2);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|((_, _), &h)| h as f64)
    })?;
    let h_min = mesh.header.minimum_height as f64;
    let h_max = mesh.header.maximum_height as f64;
    Some(h_min + (h_q / 32767.0) * (h_max - h_min))
}

pub(crate) struct TerrainSqliteSampler {
    path: PathBuf,
    reader: crate::storage::SqliteTileReader,
    sample_zoom: u8,
    cache: std::cell::RefCell<Vec<(TileCoord, crate::quantized_mesh::DecodedQuantizedMesh)>>,
}

impl TerrainSqliteSampler {
    fn open(path: &Path) -> Result<Self> {
        let reader = crate::storage::SqliteTileReader::open(path)?;
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let max_z: i64 = conn
            .query_row("SELECT COALESCE(MAX(zoom_level), 14) FROM tiles", [], |r| {
                r.get(0)
            })
            .unwrap_or(14);
        let sample_zoom = (max_z as u8).clamp(4, 15);
        Ok(Self {
            path: path.to_path_buf(),
            reader,
            sample_zoom,
            cache: std::cell::RefCell::new(Vec::with_capacity(64)),
        })
    }

    fn sample_lonlat(&self, lon: f64, lat: f64) -> Option<f64> {
        let coord = coord_for_lonlat(self.sample_zoom, lon, lat);
        let mut cache = self.cache.borrow_mut();
        let pos = if let Some(p) = cache.iter().position(|(c, _)| *c == coord) {
            p
        } else {
            let bytes = self.reader.get_tile(coord.z, coord.x, coord.y)?;
            let mesh = crate::quantized_mesh::decode_quantized_mesh(&bytes).ok()?;
            if cache.len() >= 64 {
                cache.remove(0);
            }
            cache.push((coord, mesh));
            cache.len() - 1
        };
        let (_, mesh) = &cache[pos];
        sample_quantized_mesh_lonlat(mesh, coord.bounds(), lon, lat)
    }
}

/// Lightweight GDAL raster sampler used to drape 2D layers (e.g. cadastral parcels, 2D forests).
pub(crate) struct GdalDemSampler {
    path: PathBuf,
    ds: sys::GDALDatasetH,
    band: sys::GDALRasterBandH,
    width: i32,
    height: i32,
    inv_gt: [f64; 6],
    to_dem_ct: sys::OGRCoordinateTransformationH,
}

impl GdalDemSampler {
    fn open(path: &Path) -> Result<Self> {
        ensure_gdal_registered();
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 DEM path '{}'", path.display()))?;
        let c_path = CString::new(path_str)?;
        let ds = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
        if ds.is_null() {
            return Err(anyhow!("Failed to open DEM raster '{}'", path.display()));
        }
        let width = unsafe { sys::GDALGetRasterXSize(ds) };
        let height = unsafe { sys::GDALGetRasterYSize(ds) };
        let band = unsafe { sys::GDALGetRasterBand(ds, 1) };
        if band.is_null() || width <= 0 || height <= 0 {
            unsafe { sys::GDALClose(ds) };
            return Err(anyhow!(
                "DEM '{}' has no valid raster band 1",
                path.display()
            ));
        }
        let mut gt = [0.0_f64; 6];
        let mut inv_gt = [0.0_f64; 6];
        if unsafe { sys::GDALGetGeoTransform(ds, gt.as_mut_ptr()) } != sys::CPLErr::CE_None
            || unsafe { sys::GDALInvGeoTransform(gt.as_mut_ptr(), inv_gt.as_mut_ptr()) } == 0
        {
            unsafe { sys::GDALClose(ds) };
            return Err(anyhow!(
                "DEM '{}' has no invertible GeoTransform",
                path.display()
            ));
        }
        let mut to_dem_ct: sys::OGRCoordinateTransformationH = std::ptr::null_mut();
        let dem_srs = unsafe { sys::GDALGetSpatialRef(ds) };
        if !dem_srs.is_null() {
            let srs_4326 = unsafe { sys::OSRNewSpatialReference(std::ptr::null()) };
            if !srs_4326.is_null() {
                unsafe {
                    sys::OSRImportFromEPSG(srs_4326, 4326);
                    sys::OSRSetAxisMappingStrategy(
                        srs_4326,
                        sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                    );
                    let dem_clone = sys::OSRClone(dem_srs);
                    if !dem_clone.is_null() {
                        sys::OSRSetAxisMappingStrategy(
                            dem_clone,
                            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                        );
                        if sys::OSRIsSame(srs_4326, dem_clone) == 0 {
                            to_dem_ct = sys::OCTNewCoordinateTransformation(srs_4326, dem_clone);
                        }
                        sys::OSRDestroySpatialReference(dem_clone);
                    }
                    sys::OSRDestroySpatialReference(srs_4326);
                }
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            ds,
            band,
            width,
            height,
            inv_gt,
            to_dem_ct,
        })
    }

    fn sample_lonlat(&self, lon: f64, lat: f64) -> Option<f64> {
        let (mut x, mut y, mut z) = (lon, lat, 0.0);
        if !self.to_dem_ct.is_null()
            && unsafe { sys::OCTTransform(self.to_dem_ct, 1, &mut x, &mut y, &mut z) } == 0
        {
            return None;
        }
        let px = (self.inv_gt[0] + self.inv_gt[1] * x + self.inv_gt[2] * y).floor() as i32;
        let py = (self.inv_gt[3] + self.inv_gt[4] * x + self.inv_gt[5] * y).floor() as i32;
        if px < 0 || py < 0 || px >= self.width || py >= self.height {
            return None;
        }
        let mut val = 0.0_f64;
        let err = unsafe {
            sys::GDALRasterIO(
                self.band,
                sys::GDALRWFlag::GF_Read,
                px,
                py,
                1,
                1,
                (&mut val as *mut f64) as *mut std::ffi::c_void,
                1,
                1,
                sys::GDALDataType::GDT_Float64,
                0,
                0,
            )
        };
        if err == sys::CPLErr::CE_None && val.is_finite() && val > -500.0 && val < 9000.0 {
            Some(val)
        } else {
            None
        }
    }
}

impl Drop for GdalDemSampler {
    fn drop(&mut self) {
        unsafe {
            if !self.to_dem_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_dem_ct);
            }
            if !self.ds.is_null() {
                sys::GDALClose(self.ds);
            }
        }
    }
}
