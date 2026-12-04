//! Native OGC 3D Tiles 1.1 (`tileset.json` + binary glTF 2.0 `.glb`) generator
//! for any OGR-readable 3D vector dataset (GeoPackage, GeoParquet, FlatGeobuf, GeoJSON, Shapefile —
//! e.g. OpenStreetMap, Overture Maps, CityGML exports, national mapping agencies).
//!
//! Key properties:
//! - Applies the exact same `GeoidModel` WGS84 (`h_WGS84 = H_ortho + N(lon, lat)`) as our TIN
//!   terrain builder so 3D objects sit flush on high-resolution terrain without floating or sinking.
//! - Multi-LOD quadtree with `refine: "ADD"` (zero geometry duplication across LOD levels:
//!   landmarks appear far away, medium blocks closer, individual houses up close).
//! - Pure-Rust ear-clipping polygon triangulation with courtyard holes, hipped/gabled roofs on
//!   convex 4-vertex houses, tapered 3D lattice towers, and foundation skirts.
//! - Embeds OGC `EXT_mesh_features` + `EXT_structural_metadata` property tables for interactive picking.
//! - Dual storage: `--format dir` (static files) or `--format sqlite` (single ACID container
//!   directly servable by `cesium-viewer --tiles3d` or unpackable via `cesium-export`).

use crate::ellipsoid::geodetic_to_ecef;

const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;

#[inline]
fn geodetic_up(lon_deg: f64, lat_deg: f64) -> [f64; 3] {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();
    [lat.cos() * lon.cos(), lat.cos() * lon.sin(), lat.sin()]
}
use crate::gdal_io::ensure_gdal_registered;
use crate::geoid::GeoidModel;
use crate::gzip_fast::{gzip_compress, DEFAULT_GZIP_LEVEL};
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::pyramid::morton2d;
use crate::storage::OutputFormat;
use crate::tiling::{tiles_for_bounds, GeoBounds, TileCoord};
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

/// Ordered attribute-name fallback lists used to read height, elevation, and semantic metadata
/// from any GIS vector schema (OpenStreetMap, Overture Maps, CityGML, national cadastres, etc.).
#[derive(Debug, Clone)]
pub struct VectorFieldMap {
    pub height: Vec<String>,
    pub ground_min: Vec<String>,
    pub ground_max: Vec<String>,
    pub roof_min: Vec<String>,
    pub roof_max: Vec<String>,
    pub usage: Vec<String>,
    pub nature: Vec<String>,
    pub nature_detail: Vec<String>,
    pub name: Vec<String>,
    pub roof_material: Vec<String>,
    pub wall_material: Vec<String>,
    pub floors: Vec<String>,
    pub year: Vec<String>,
}

impl Default for VectorFieldMap {
    fn default() -> Self {
        let s = |list: &[&str]| list.iter().map(|v| (*v).to_string()).collect();
        Self {
            height: s(&["height", "building_height", "rel_height", "hauteur"]),
            ground_min: s(&[
                "ground_elevation",
                "base_elevation",
                "z_min",
                "min_height",
                "elevation",
                "altitude_minimale_sol",
            ]),
            ground_max: s(&["ground_elevation_max", "altitude_maximale_sol"]),
            roof_min: s(&["eaves_height", "roof_min_z", "altitude_minimale_toit"]),
            roof_max: s(&[
                "roof_height",
                "roof_max_z",
                "z_max",
                "altitude_maximale_toit",
            ]),
            usage: s(&[
                "usage", "class", "building", "subtype", "function", "usage_1",
            ]),
            nature: s(&["nature", "type", "category", "tfv", "essence", "lib_fv"]),
            nature_detail: s(&["subcategory", "nature_detaillee"]),
            name: s(&["name", "toponyme", "idu"]),
            roof_material: s(&["roof_material", "roof:material", "materiaux_de_la_toiture"]),
            wall_material: s(&[
                "wall_material",
                "facade_material",
                "building:material",
                "materiaux_des_murs",
            ]),
            floors: s(&[
                "levels",
                "floors",
                "num_floors",
                "building:levels",
                "nombre_d_etages",
            ]),
            year: s(&[
                "year",
                "start_date",
                "construction_year",
                "date_d_apparition",
            ]),
        }
    }
}

/// Configuration for building a 3D Tiles 1.1 pyramid from any OGR vector files/directories.
#[derive(Debug, Clone)]
pub struct Tiles3dConfig {
    /// Input `.gpkg` / `.parquet` / `.fgb` / `.geojson` / `.shp` files or directories.
    pub inputs: Vec<PathBuf>,
    /// Output directory (for `--format dir`) or `.sqlite` path (for `--format sqlite`).
    pub output: PathBuf,
    pub output_format: OutputFormat,
    /// Optional geographic clip box `(west, south, east, north)` in EPSG:4326 degrees.
    pub bbox: Option<GeoBounds>,
    /// Leaf quadtree zoom level (default `14` => ~2.2 km × 1.6 km tiles at mid-latitudes).
    pub leaf_zoom: u8,
    /// Number of LOD levels with `refine: "ADD"` (default `3` => `z-2` landmarks, `z-1` medium, `z` houses).
    pub lod_levels: u8,
    /// Foundation skirt depth (meters below ground elevation) to prevent floating on steep slopes.
    pub skirt_depth_m: f64,
    /// Apply WGS84 geoid undulation (default: true, matching our TIN terrain datum!).
    pub apply_wgs84_geoid: bool,
    /// Optional GDAL geoid grid file or directory (`geoid_grid`).
    pub geoid_grid: Option<PathBuf>,
    /// Optional GDAL DEM raster/VRT used to drape 2D layers (e.g. cadastral parcels, 2D forests).
    pub dem: Option<PathBuf>,
    pub vertical_shift: f64,
    /// Gzip-compress `.glb` tiles (default: true for SQLite / Apache / Nginx).
    pub gzip: bool,
    /// Include secondary 3D layers (towers/pylons, bridges/dams, sports pitches) when scanning directories.
    pub include_extra: bool,
    /// Configurable OGR attribute name aliases (defaults to OSM / Overture / generic / European schemas).
    pub field_map: VectorFieldMap,
    pub workers: Option<usize>,
}

impl Default for Tiles3dConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./tiles3d"),
            output_format: OutputFormat::Dir,
            bbox: None,
            leaf_zoom: 14,
            lod_levels: 3,
            skirt_depth_m: 2.5,
            apply_wgs84_geoid: true,
            geoid_grid: None,
            dem: None,
            vertical_shift: 0.0,
            gzip: true,
            include_extra: true,
            field_map: VectorFieldMap::default(),
            workers: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Tiles3dStats {
    pub files_read: usize,
    pub buildings_processed: u64,
    pub tiles_written: u64,
    pub total_triangles: u64,
    pub total_bytes: u64,
    pub bounds: GeoBounds,
    pub elapsed_secs: f64,
    pub geoid_info: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayerKind {
    Building,
    Tank,
    Structure,
    Tower,
    SportsField,
    PointConstruction,
    LinearConstruction,
    PowerLine,
    Vegetation,
    Cadastre,
}

impl LayerKind {
    pub(crate) fn from_path(path: &Path) -> Self {
        let lc = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if lc.contains("tank") || lc.contains("silo") || lc.contains("reservoir") {
            LayerKind::Tank
        } else if lc.contains("bridge")
            || lc.contains("dam")
            || lc.contains("structure")
            || lc.contains("construction_surfacique")
        {
            LayerKind::Structure
        } else if lc.contains("ponctuelle") {
            LayerKind::PointConstruction
        } else if lc.contains("lineaire") {
            LayerKind::LinearConstruction
        } else if lc.contains("ligne_electrique")
            || lc.contains("power_line")
            || lc.contains("powerline")
        {
            LayerKind::PowerLine
        } else if lc.contains("bdforet")
            || lc.contains("foret")
            || lc.contains("forest")
            || lc.contains("haie")
            || lc.contains("hedge")
            || lc.contains("vegetation")
            || lc.contains("boisement")
        {
            LayerKind::Vegetation
        } else if lc.contains("parcelle") || lc.contains("cadastre") {
            LayerKind::Cadastre
        } else if lc.contains("tower") || lc.contains("pylon") || lc.contains("mast") {
            LayerKind::Tower
        } else if lc.contains("sport") || lc.contains("pitch") || lc.contains("stadium") {
            LayerKind::SportsField
        } else {
            LayerKind::Building
        }
    }

    fn label(self) -> &'static str {
        match self {
            LayerKind::Building => "Building",
            LayerKind::Tank => "Tank",
            LayerKind::Structure => "Structure",
            LayerKind::Tower => "Tower",
            LayerKind::SportsField => "SportsField",
            LayerKind::PointConstruction => "PointConstruction",
            LayerKind::LinearConstruction => "LinearConstruction",
            LayerKind::PowerLine => "PowerLine",
            LayerKind::Vegetation => "Vegetation",
            LayerKind::Cadastre => "Cadastre",
        }
    }
}

/// Extracted 3D footprint + semantic metadata ready for triangulation & glTF encoding.
#[derive(Debug, Clone)]
pub(crate) struct BuildingFeature {
    /// Rings in `(lon_deg, lat_deg)`: `[0]` = exterior, `[1..]` = holes.
    pub(crate) rings: Vec<Vec<(f64, f64)>>,
    pub(crate) lon_c: f64,
    pub(crate) lat_c: f64,
    pub(crate) z_bot: f64,
    /// Eaves elevation (for pitched roofs on convex 4-vertex houses); equals `z_top` for flat roofs.
    pub(crate) z_eaves: f64,
    pub(crate) z_top: f64,
    pub(crate) approx_area_m2: f64,
    pub(crate) roof_rgba: [u8; 4],
    pub(crate) wall_rgba: [u8; 4],
    pub(crate) layer_kind: LayerKind,
    pub(crate) usage: String,
    pub(crate) nature: String,
    pub(crate) height_m: f32,
    pub(crate) floors: u16,
    pub(crate) wall_mat: String,
    pub(crate) roof_mat: String,
    pub(crate) year: String,
}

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

fn discover_vector_files(inputs: &[PathBuf], include_extra: bool) -> Result<Vec<PathBuf>> {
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

unsafe fn get_opt_double(feat: sys::OGRFeatureH, idx: i32) -> Option<f64> {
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

unsafe fn get_opt_string(feat: sys::OGRFeatureH, idx: i32) -> String {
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

unsafe fn get_opt_int(feat: sys::OGRFeatureH, idx: i32) -> u16 {
    if idx < 0 || sys::OGR_F_IsFieldSetAndNotNull(feat, idx) == 0 {
        return 0;
    }
    let v = sys::OGR_F_GetFieldAsInteger(feat, idx);
    v.clamp(0, u16::MAX as i32) as u16
}

unsafe fn extract_valid_z_mean(geom: sys::OGRGeometryH, sum: &mut f64, cnt: &mut usize) {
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

unsafe fn extract_points_with_z(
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

unsafe fn extract_linestrings_with_z(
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

unsafe fn extract_polygons_from_geom(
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
}

impl DemSampler {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let is_sqlite = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("mbtiles"));
        if is_sqlite {
            Ok(Self::TerrainSqlite(TerrainSqliteSampler::open(path)?))
        } else {
            Ok(Self::Gdal(GdalDemSampler::open(path)?))
        }
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Gdal(g) => &g.path,
            Self::TerrainSqlite(s) => &s.path,
        }
    }

    pub(crate) fn is_wgs84_ellipsoidal(&self) -> bool {
        matches!(self, Self::TerrainSqlite(_))
    }

    pub(crate) fn sample_lonlat(&self, lon: f64, lat: f64) -> Option<f64> {
        match self {
            Self::Gdal(g) => g.sample_lonlat(lon, lat),
            Self::TerrainSqlite(s) => s.sample_lonlat(lon, lat),
        }
    }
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
        let b = coord.bounds();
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

/// Reusable open OGR handle for one BDTOPO vector file (keeps SQLite/GPKG R-tree cache hot across macro-cells!).
struct OpenedBatiFile {
    path: PathBuf,
    kind: LayerKind,
    bounds_4326: GeoBounds,
    ds: sys::GDALDatasetH,
    layer: sys::OGRLayerH,
    to_layer_ct: sys::OGRCoordinateTransformationH,
    to_wgs84_ct: sys::OGRCoordinateTransformationH,
}

impl OpenedBatiFile {
    fn open(path: &Path) -> Result<Option<Self>> {
        ensure_gdal_registered();
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
        let c_path = CString::new(path_str)?;
        let kind = LayerKind::from_path(path);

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
            return Err(anyhow!("GDALOpenEx failed on '{}'", path.display()));
        }

        let layer = unsafe { sys::GDALDatasetGetLayer(ds, 0) };
        if layer.is_null() {
            unsafe { sys::GDALClose(ds) };
            return Ok(None);
        }

        let mut to_layer_ct = ptr::null_mut();
        let mut to_wgs84_ct = ptr::null_mut();
        unsafe {
            let layer_srs = sys::OGR_L_GetSpatialRef(layer);
            if !layer_srs.is_null() {
                let wgs84 = sys::OSRNewSpatialReference(ptr::null());
                sys::OSRImportFromEPSG(wgs84, 4326);
                sys::OSRSetAxisMappingStrategy(
                    wgs84,
                    sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                );
                let lclone = sys::OSRClone(layer_srs);
                sys::OSRSetAxisMappingStrategy(
                    lclone,
                    sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                );
                if sys::OSRIsSame(lclone, wgs84) == 0 {
                    to_layer_ct = sys::OCTNewCoordinateTransformation(wgs84, lclone);
                    to_wgs84_ct = sys::OCTNewCoordinateTransformation(lclone, wgs84);
                }
                sys::OSRDestroySpatialReference(lclone);
                sys::OSRDestroySpatialReference(wgs84);
            }
        }

        // Read fast metadata extent (bForce=0 first, fallback bForce=1)
        let mut env = sys::OGREnvelope {
            MinX: 0.0,
            MaxX: 0.0,
            MinY: 0.0,
            MaxY: 0.0,
        };
        let got_ext = unsafe {
            sys::OGR_L_GetExtent(layer, &mut env, 0) == 0
                || sys::OGR_L_GetExtent(layer, &mut env, 1) == 0
        };
        let bounds_4326 = if got_ext && env.MaxX > env.MinX && env.MaxY > env.MinY {
            let mut xs = [env.MinX, env.MaxX, env.MinX, env.MaxX];
            let mut ys = [env.MinY, env.MinY, env.MaxY, env.MaxY];
            let mut zs = [0.0_f64; 4];
            if !to_wgs84_ct.is_null() {
                unsafe {
                    sys::OCTTransform(
                        to_wgs84_ct,
                        4,
                        xs.as_mut_ptr(),
                        ys.as_mut_ptr(),
                        zs.as_mut_ptr(),
                    );
                }
            }
            let w = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let e = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let s = ys.iter().copied().fold(f64::INFINITY, f64::min);
            let n = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            GeoBounds::new(w, s, e, n).clamp_global()
        } else {
            GeoBounds::new(-180.0, -90.0, 180.0, 90.0)
        };

        Ok(Some(Self {
            path: path.to_path_buf(),
            kind,
            bounds_4326,
            ds,
            layer,
            to_layer_ct,
            to_wgs84_ct,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_macro_cell(
        &self,
        mc: TileCoord,
        clip_bbox: Option<GeoBounds>,
        geoid: Option<&GeoidModel>,
        vertical_shift: f64,
        skirt_depth_m: f64,
        field_map: &VectorFieldMap,
        dem: Option<&DemSampler>,
        out: &mut Vec<BuildingFeature>,
    ) -> Result<()> {
        let mc_b = mc.bounds();
        let query_b = if let Some(cb) = clip_bbox {
            let w = mc_b.west.max(cb.west);
            let s = mc_b.south.max(cb.south);
            let e = mc_b.east.min(cb.east);
            let n = mc_b.north.min(cb.north);
            if w >= e || s >= n {
                return Ok(());
            }
            GeoBounds::new(w, s, e, n)
        } else {
            mc_b
        };

        if !self.bounds_4326.intersects(&query_b) {
            return Ok(());
        }

        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (query_b.west, query_b.south, query_b.east, query_b.north);
        if !self.to_layer_ct.is_null() {
            let mut xs = [query_b.west, query_b.east, query_b.west, query_b.east];
            let mut ys = [query_b.south, query_b.south, query_b.north, query_b.north];
            let mut zs = [0.0_f64; 4];
            unsafe {
                sys::OCTTransform(
                    self.to_layer_ct,
                    4,
                    xs.as_mut_ptr(),
                    ys.as_mut_ptr(),
                    zs.as_mut_ptr(),
                );
            }
            min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
            max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
            max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        }

        let find_first_field = |feat: sys::OGRFeatureH, names: &[String]| -> i32 {
            for name in names {
                if let Ok(cs) = CString::new(name.as_str()) {
                    let idx = unsafe { sys::OGR_F_GetFieldIndex(feat, cs.as_ptr()) };
                    if idx >= 0 {
                        return idx;
                    }
                }
            }
            -1
        };

        let mut field_indices_init = false;
        let mut idx_hauteur = -1;
        let mut idx_alt_sol_min = -1;
        let mut idx_alt_sol_max = -1;
        let mut idx_alt_toit_min = -1;
        let mut idx_alt_toit_max = -1;
        let mut idx_usage = -1;
        let mut idx_nature = -1;
        let mut idx_nature_det = -1;
        let mut idx_name = -1;
        let mut idx_roof_mat = -1;
        let mut idx_wall_mat = -1;
        let mut idx_etages = -1;
        let mut idx_date = -1;

        unsafe {
            sys::OGR_L_SetSpatialFilterRect(self.layer, min_x, min_y, max_x, max_y);
            sys::OGR_L_ResetReading(self.layer);
            let mut polys: Vec<Vec<Vec<(f64, f64)>>> = Vec::new();
            let mut pts_z: Vec<(f64, f64, f64)> = Vec::new();
            let mut lines_z: Vec<Vec<(f64, f64, f64)>> = Vec::new();
            loop {
                let feat = sys::OGR_L_GetNextFeature(self.layer);
                if feat.is_null() {
                    break;
                }
                if !field_indices_init {
                    idx_hauteur = find_first_field(feat, &field_map.height);
                    idx_alt_sol_min = find_first_field(feat, &field_map.ground_min);
                    idx_alt_sol_max = find_first_field(feat, &field_map.ground_max);
                    idx_alt_toit_min = find_first_field(feat, &field_map.roof_min);
                    idx_alt_toit_max = find_first_field(feat, &field_map.roof_max);
                    idx_usage = find_first_field(feat, &field_map.usage);
                    idx_nature = find_first_field(feat, &field_map.nature);
                    idx_nature_det = find_first_field(feat, &field_map.nature_detail);
                    idx_name = find_first_field(feat, &field_map.name);
                    idx_roof_mat = find_first_field(feat, &field_map.roof_material);
                    idx_wall_mat = find_first_field(feat, &field_map.wall_material);
                    idx_etages = find_first_field(feat, &field_map.floors);
                    idx_date = find_first_field(feat, &field_map.year);
                    field_indices_init = true;
                }

                let geom = sys::OGR_F_GetGeometryRef(feat);
                if !geom.is_null() {
                    let raw_date = get_opt_string(feat, idx_date);
                    let year = if raw_date.len() >= 4 {
                        raw_date[..4].to_string()
                    } else {
                        String::new()
                    };

                    if matches!(self.kind, LayerKind::Tower | LayerKind::PointConstruction) {
                        pts_z.clear();
                        extract_points_with_z(geom, self.to_wgs84_ct, &mut pts_z);
                        let nature_raw = get_opt_string(feat, idx_nature);
                        let nature_det = get_opt_string(feat, idx_nature_det);
                        let nature = if !nature_det.is_empty() {
                            nature_det
                        } else if !nature_raw.is_empty() {
                            nature_raw
                        } else if self.kind == LayerKind::Tower {
                            "Tower".to_string()
                        } else {
                            "Construction".to_string()
                        };
                        let hauteur_opt = get_opt_double(feat, idx_hauteur);
                        let (radius_m, sides, h_pt, eaves_ratio, is_wind_turbine) =
                            if self.kind == LayerKind::Tower {
                                (
                                    3.0,
                                    4,
                                    hauteur_opt
                                        .filter(|&h| (3.0..=350.0).contains(&h))
                                        .unwrap_or(25.0),
                                    1.0,
                                    false,
                                )
                            } else {
                                point_construction_spec(&nature, hauteur_opt)
                            };
                        let (roof_rgba, wall_rgba) =
                            classify_colors(self.kind, "", &nature, "", "");
                        for (lon_c, lat_c, z_base_o) in pts_z.drain(..) {
                            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                continue;
                            }
                            if let Some(b) = clip_bbox {
                                if lon_c < b.west
                                    || lon_c > b.east
                                    || lat_c < b.south
                                    || lat_c > b.north
                                {
                                    continue;
                                }
                            }
                            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                            let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                            let z_top = z_base_o + h_pt + geoid_n + vertical_shift;
                            let z_eaves = z_base_o + h_pt * eaves_ratio + geoid_n + vertical_shift;
                            let footprint =
                                vec![build_regular_polygon(lon_c, lat_c, radius_m, sides)];
                            out.push(BuildingFeature {
                                rings: footprint,
                                lon_c,
                                lat_c,
                                z_bot,
                                z_eaves,
                                z_top,
                                approx_area_m2: std::f64::consts::PI * radius_m * radius_m,
                                roof_rgba,
                                wall_rgba,
                                layer_kind: self.kind,
                                usage: "Utility".to_string(),
                                nature: nature.clone(),
                                height_m: h_pt as f32,
                                floors: 0,
                                wall_mat: "Steel".to_string(),
                                roof_mat: String::new(),
                                year: year.clone(),
                            });
                            if is_wind_turbine {
                                let m_per_deg_lat = 111_320.0;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let rx = 14.0 / m_per_deg_lon;
                                let ry = 1.2 / m_per_deg_lat;
                                out.push(BuildingFeature {
                                    rings: vec![vec![
                                        (lon_c - rx, lat_c - ry),
                                        (lon_c + rx, lat_c - ry),
                                        (lon_c + rx, lat_c + ry),
                                        (lon_c - rx, lat_c + ry),
                                    ]],
                                    lon_c,
                                    lat_c,
                                    z_bot: z_top - 1.4,
                                    z_eaves: z_top + 1.4,
                                    z_top: z_top + 1.4,
                                    approx_area_m2: 67.2,
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: "Energy".to_string(),
                                    nature: nature.clone(),
                                    height_m: 2.8,
                                    floors: 0,
                                    wall_mat: "Composite".to_string(),
                                    roof_mat: String::new(),
                                    year: year.clone(),
                                });
                            }
                        }
                    } else if self.kind == LayerKind::PowerLine {
                        let nature = get_opt_string(feat, idx_nature);
                        lines_z.clear();
                        extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                        let (roof_rgba, wall_rgba) =
                            classify_colors(self.kind, "PowerLine", &nature, "", "");
                        for line in lines_z.drain(..) {
                            let z_mean_o =
                                line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
                            let pts_2d: Vec<(f64, f64)> =
                                line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                            let Some(ring) = build_ribbon_polygon(&pts_2d, 0.25) else {
                                continue;
                            };
                            let lon_c = ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
                            let lat_c = ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
                            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                continue;
                            }
                            if let Some(b) = clip_bbox {
                                if lon_c < b.west
                                    || lon_c > b.east
                                    || lat_c < b.south
                                    || lat_c > b.north
                                {
                                    continue;
                                }
                            }
                            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                            let z_mid = z_mean_o + geoid_n + vertical_shift;
                            let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                            let approx_area_m2 =
                                ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
                            out.push(BuildingFeature {
                                rings: vec![ring],
                                lon_c,
                                lat_c,
                                z_bot: z_mid - 0.15,
                                z_eaves: z_mid + 0.15,
                                z_top: z_mid + 0.15,
                                approx_area_m2: approx_area_m2.max(1.0),
                                roof_rgba,
                                wall_rgba,
                                layer_kind: self.kind,
                                usage: "PowerLine".to_string(),
                                nature: nature.clone(),
                                height_m: 0.3,
                                floors: 0,
                                wall_mat: "Steel".to_string(),
                                roof_mat: String::new(),
                                year: year.clone(),
                            });
                        }
                    } else if self.kind == LayerKind::LinearConstruction {
                        let nature_raw = get_opt_string(feat, idx_nature);
                        let nature_det = get_opt_string(feat, idx_nature_det);
                        let nature = if !nature_det.is_empty() {
                            nature_det
                        } else {
                            nature_raw
                        };
                        if let Some((half_w, h_lin)) = linear_construction_spec(self.kind, &nature)
                        {
                            lines_z.clear();
                            extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                            let (roof_rgba, wall_rgba) =
                                classify_colors(self.kind, "", &nature, "", "");
                            for line in lines_z.drain(..) {
                                let z_base_o =
                                    line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
                                let pts_2d: Vec<(f64, f64)> =
                                    line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                                let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) else {
                                    continue;
                                };
                                let lon_c =
                                    ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
                                let lat_c =
                                    ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
                                if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                    continue;
                                }
                                if let Some(b) = clip_bbox {
                                    if lon_c < b.west
                                        || lon_c > b.east
                                        || lat_c < b.south
                                        || lat_c > b.north
                                    {
                                        continue;
                                    }
                                }
                                let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                                let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                                let z_top = z_base_o + h_lin + geoid_n + vertical_shift;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let approx_area_m2 =
                                    ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
                                out.push(BuildingFeature {
                                    rings: vec![ring],
                                    lon_c,
                                    lat_c,
                                    z_bot,
                                    z_eaves: z_top,
                                    z_top,
                                    approx_area_m2: approx_area_m2.max(1.0),
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: "Infrastructure".to_string(),
                                    nature: nature.clone(),
                                    height_m: h_lin as f32,
                                    floors: 0,
                                    wall_mat: String::new(),
                                    roof_mat: String::new(),
                                    year: year.clone(),
                                });
                            }
                        }
                    } else {
                        let floors = get_opt_int(feat, idx_etages);
                        let hauteur = get_opt_double(feat, idx_hauteur).filter(|&h| h >= 1.5).or(
                            if floors > 0 {
                                Some(floors as f64 * 3.0)
                            } else {
                                None
                            },
                        );
                        let sol_min = get_opt_double(feat, idx_alt_sol_min);
                        let sol_max = get_opt_double(feat, idx_alt_sol_max);
                        let toit_min = get_opt_double(feat, idx_alt_toit_min);
                        let toit_max = get_opt_double(feat, idx_alt_toit_max);

                        let base_ortho = if matches!(
                            self.kind,
                            LayerKind::Structure
                                | LayerKind::SportsField
                                | LayerKind::Vegetation
                                | LayerKind::Cadastre
                        ) {
                            let (mut z_sum, mut z_cnt) = (0.0, 0usize);
                            extract_valid_z_mean(geom, &mut z_sum, &mut z_cnt);
                            if z_cnt > 0 {
                                Some(z_sum / z_cnt as f64)
                            } else {
                                None
                            }
                        } else {
                            sol_min.or(sol_max).or_else(|| {
                                match (toit_min.or(toit_max), hauteur) {
                                    (Some(t), Some(h)) => Some(t - h),
                                    _ => {
                                        // Fallback to 3D geometry vertex Z (e.g. CityGML / 3D GeoJSON)
                                        let (mut z_sum, mut z_cnt) = (0.0, 0usize);
                                        extract_valid_z_mean(geom, &mut z_sum, &mut z_cnt);
                                        if z_cnt > 0 {
                                            Some(z_sum / z_cnt as f64)
                                        } else {
                                            None
                                        }
                                    }
                                }
                            })
                        };

                        let can_sample_dem = dem.is_some()
                            && matches!(
                                self.kind,
                                LayerKind::Cadastre
                                    | LayerKind::Vegetation
                                    | LayerKind::SportsField
                            );
                        if base_ortho.is_some() || can_sample_dem {
                            let nature_raw = get_opt_string(feat, idx_nature);
                            let nature_det = get_opt_string(feat, idx_nature_det);
                            let nature = if !nature_det.is_empty() {
                                nature_det
                            } else {
                                nature_raw
                            };
                            let usage = {
                                let u = get_opt_string(feat, idx_usage);
                                if !u.is_empty() {
                                    u
                                } else {
                                    get_opt_string(feat, idx_name)
                                }
                            };

                            let roof_mat = get_opt_string(feat, idx_roof_mat);
                            let wall_mat = get_opt_string(feat, idx_wall_mat);
                            let (roof_rgba, wall_rgba) =
                                classify_colors(self.kind, &usage, &nature, &roof_mat, &wall_mat);

                            polys.clear();
                            if !self.to_wgs84_ct.is_null() {
                                let cloned = sys::OGR_G_Clone(geom);
                                if !cloned.is_null() {
                                    if sys::OGR_G_Transform(cloned, self.to_wgs84_ct) == 0 {
                                        extract_polygons_from_geom(cloned, &mut polys);
                                    }
                                    sys::OGR_G_DestroyGeometry(cloned);
                                }
                            } else {
                                extract_polygons_from_geom(geom, &mut polys);
                            }
                            if polys.is_empty() && self.kind == LayerKind::Vegetation {
                                lines_z.clear();
                                extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                                if let Some((half_w, _)) =
                                    linear_construction_spec(self.kind, &nature)
                                {
                                    for line in lines_z.drain(..) {
                                        let pts_2d: Vec<(f64, f64)> =
                                            line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                                        if let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) {
                                            polys.push(vec![ring]);
                                        }
                                    }
                                }
                            }

                            for rings in polys.drain(..) {
                                let ext = &rings[0];
                                let mut sum_lon = 0.0;
                                let mut sum_lat = 0.0;
                                for &(lo, la) in ext {
                                    sum_lon += lo;
                                    sum_lat += la;
                                }
                                let lon_c = sum_lon / ext.len() as f64;
                                let lat_c = sum_lat / ext.len() as f64;

                                // Strict ownership check: guarantees ZERO duplicate objects across macro-cells!
                                if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                    continue;
                                }
                                if let Some(b) = clip_bbox {
                                    if lon_c < b.west
                                        || lon_c > b.east
                                        || lat_c < b.south
                                        || lat_c > b.north
                                    {
                                        continue;
                                    }
                                }

                                let Some(z_base_o) = base_ortho
                                    .or_else(|| dem.and_then(|d| d.sample_lonlat(lon_c, lat_c)))
                                else {
                                    continue;
                                };

                                let (z_eaves_o, z_top_o) = match self.kind {
                                    LayerKind::SportsField => (z_base_o + 0.45, z_base_o + 0.45),
                                    LayerKind::Cadastre => (z_base_o + 0.35, z_base_o + 0.35),
                                    LayerKind::Vegetation => {
                                        let h_veg = vegetation_height_m(&nature, hauteur);
                                        (z_base_o + h_veg, z_base_o + h_veg)
                                    }
                                    LayerKind::Structure => {
                                        let nl = nature.to_ascii_lowercase();
                                        let thick = if nl.contains("dam")
                                            || nl.contains("barrage")
                                            || nl.contains("dike")
                                            || nl.contains("digue")
                                        {
                                            4.0
                                        } else if nl.contains("bridge")
                                            || nl.contains("pont")
                                            || nl.contains("viaduc")
                                        {
                                            2.2
                                        } else {
                                            1.5
                                        };
                                        (z_base_o + thick, z_base_o + thick)
                                    }
                                    _ => {
                                        let top_o = match (toit_max.or(toit_min), hauteur) {
                                            (Some(t), Some(h)) => t.max(z_base_o + h.min(3.0)),
                                            (Some(t), None) => t.max(z_base_o + 3.0),
                                            (None, Some(h)) => z_base_o + h,
                                            (None, None) => z_base_o + 4.5,
                                        };
                                        let eaves_o = match (toit_min, toit_max) {
                                            (Some(tmin), Some(tmax))
                                                if tmax > tmin + 0.8 && tmin > z_base_o + 1.8 =>
                                            {
                                                tmin
                                            }
                                            _ => top_o,
                                        };
                                        (eaves_o, top_o)
                                    }
                                };
                                if z_top_o <= z_base_o + 0.3 {
                                    continue;
                                }

                                let area_deg2 = ring_signed_area(ext).abs();
                                let m_per_deg_lat = 111_320.0;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let approx_area_m2 = area_deg2 * m_per_deg_lat * m_per_deg_lon;
                                let min_area = if matches!(
                                    self.kind,
                                    LayerKind::Vegetation | LayerKind::Cadastre
                                ) {
                                    0.5
                                } else {
                                    4.0
                                };
                                if approx_area_m2 < min_area {
                                    continue;
                                }

                                let geoid_n = if base_ortho.is_none()
                                    && dem.is_some_and(|d| d.is_wgs84_ellipsoidal())
                                {
                                    0.0
                                } else {
                                    geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c))
                                };
                                let skirt = match self.kind {
                                    LayerKind::SportsField => 0.8,
                                    LayerKind::Cadastre => 0.6,
                                    _ => skirt_depth_m,
                                };
                                let z_bot = z_base_o + geoid_n + vertical_shift - skirt;
                                let z_eaves = z_eaves_o + geoid_n + vertical_shift;
                                let z_top = z_top_o + geoid_n + vertical_shift;
                                let height_m = (z_top_o - z_base_o) as f32;

                                out.push(BuildingFeature {
                                    rings,
                                    lon_c,
                                    lat_c,
                                    z_bot,
                                    z_eaves,
                                    z_top,
                                    approx_area_m2,
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: usage.clone(),
                                    nature: nature.clone(),
                                    height_m,
                                    floors,
                                    wall_mat: wall_mat.clone(),
                                    roof_mat: roof_mat.clone(),
                                    year: year.clone(),
                                });
                            }
                        }
                    }
                }
                sys::OGR_F_Destroy(feat);
            }
        }
        Ok(())
    }
}

impl Drop for OpenedBatiFile {
    fn drop(&mut self) {
        unsafe {
            if !self.to_layer_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_layer_ct);
            }
            if !self.to_wgs84_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_wgs84_ct);
            }
            if !self.ds.is_null() {
                sys::GDALClose(self.ds);
            }
        }
    }
}

// --- Pure-Rust 2D polygon-with-holes ear-clipping triangulator ---

#[inline]
pub(crate) fn ring_signed_area(pts: &[(f64, f64)]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut a = 0.0;
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        a += x0 * y1 - x1 * y0;
    }
    0.5 * a
}

#[inline]
fn cross2d(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

#[inline]
fn point_in_tri(p: (f64, f64), a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> bool {
    let c1 = cross2d(a, b, p);
    let c2 = cross2d(b, c, p);
    let c3 = cross2d(c, a, p);
    c1 >= -1e-12 && c2 >= -1e-12 && c3 >= -1e-12
}

/// Bridge one clockwise hole ring into a counter-clockwise outer ring at its rightmost vertex.
fn bridge_hole(outer: &mut Vec<(f64, f64)>, hole: &[(f64, f64)]) {
    if outer.len() < 3 || hole.len() < 3 {
        return;
    }
    // Find rightmost vertex M of hole
    let mut hm_idx = 0usize;
    for i in 1..hole.len() {
        if hole[i].0 > hole[hm_idx].0 || (hole[i].0 == hole[hm_idx].0 && hole[i].1 > hole[hm_idx].1)
        {
            hm_idx = i;
        }
    }
    let m = hole[hm_idx];

    // Cast horizontal ray +X from M to find closest intersection with outer ring edges
    let mut best_x = f64::INFINITY;
    let mut best_edge = 0usize;
    let mut found = false;
    let n = outer.len();
    for i in 0..n {
        let a = outer[i];
        let b = outer[(i + 1) % n];
        if (a.1 <= m.1 && b.1 > m.1) || (b.1 <= m.1 && a.1 > m.1) {
            let t = (m.1 - a.1) / (b.1 - a.1);
            let ix = a.0 + t * (b.0 - a.0);
            if ix >= m.0 - 1e-12 && ix < best_x {
                best_x = ix;
                best_edge = i;
                found = true;
            }
        }
    }

    // Choose bridge vertex on outer ring: closest vertex to M if ray found, else nearest Euclidean vertex
    let bridge_idx = if found {
        let a_idx = best_edge;
        let b_idx = (best_edge + 1) % n;
        let cand_idx = if outer[a_idx].0 >= outer[b_idx].0 {
            a_idx
        } else {
            b_idx
        };
        let p_cand = outer[cand_idx];
        let i_pt = (best_x, m.1);
        // Check if any reflex vertex lies inside triangle (M, I, P)
        let mut chosen = cand_idx;
        let mut best_dist2 = (p_cand.0 - m.0).powi(2) + (p_cand.1 - m.1).powi(2);
        for (vi, &v) in outer.iter().enumerate() {
            if vi == cand_idx || v.0 < m.0 {
                continue;
            }
            let in_t = if cross2d(m, i_pt, p_cand) >= 0.0 {
                point_in_tri(v, m, i_pt, p_cand)
            } else {
                point_in_tri(v, m, p_cand, i_pt)
            };
            if in_t {
                let d2 = (v.0 - m.0).powi(2) + (v.1 - m.1).powi(2);
                if d2 < best_dist2 {
                    best_dist2 = d2;
                    chosen = vi;
                }
            }
        }
        chosen
    } else {
        let mut chosen = 0usize;
        let mut best_d2 = f64::INFINITY;
        for (vi, &v) in outer.iter().enumerate() {
            let d2 = (v.0 - m.0).powi(2) + (v.1 - m.1).powi(2);
            if d2 < best_d2 {
                best_d2 = d2;
                chosen = vi;
            }
        }
        chosen
    };

    // Splice hole into outer ring: ... outer[bridge], hole[hm..], hole[..hm], hole[hm], outer[bridge], ...
    let mut merged = Vec::with_capacity(outer.len() + hole.len() + 2);
    merged.extend_from_slice(&outer[..=bridge_idx]);
    for k in 0..hole.len() {
        merged.push(hole[(hm_idx + k) % hole.len()]);
    }
    merged.push(hole[hm_idx]);
    merged.push(outer[bridge_idx]);
    if bridge_idx + 1 < outer.len() {
        merged.extend_from_slice(&outer[bridge_idx + 1..]);
    }
    *outer = merged;
}

/// Triangulate a 2D polygon with optional holes (returns `(merged_vertices, triangle_indices)`).
pub fn triangulate_polygon_with_holes(
    rings: &[Vec<(f64, f64)>],
) -> (Vec<(f64, f64)>, Vec<[usize; 3]>) {
    if rings.is_empty() || rings[0].len() < 3 {
        return (Vec::new(), Vec::new());
    }
    let mut poly = rings[0].clone();
    if ring_signed_area(&poly) < 0.0 {
        poly.reverse(); // enforce CCW outer ring
    }

    if rings.len() > 1 {
        let mut holes: Vec<Vec<(f64, f64)>> = rings[1..]
            .iter()
            .filter(|h| h.len() >= 3)
            .map(|h| {
                let mut hc = h.clone();
                if ring_signed_area(&hc) > 0.0 {
                    hc.reverse(); // enforce CW hole
                }
                hc
            })
            .collect();
        // Sort holes by rightmost X descending before bridging
        holes.sort_by(|a, b| {
            let max_a = a.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let max_b = b.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            max_b.total_cmp(&max_a)
        });
        for h in &holes {
            bridge_hole(&mut poly, h);
        }
    }

    let n = poly.len();
    if n < 3 {
        return (poly, Vec::new());
    }
    if n == 3 {
        return (poly, vec![[0, 1, 2]]);
    }

    // Ear clipping
    let mut idx_list: Vec<usize> = (0..n).collect();
    let mut tris: Vec<[usize; 3]> = Vec::with_capacity(n - 2);
    let mut guard = n * n;

    while idx_list.len() > 3 && guard > 0 {
        guard -= 1;
        let len = idx_list.len();
        let mut clipped = false;
        for i in 0..len {
            let prev = idx_list[(i + len - 1) % len];
            let curr = idx_list[i];
            let next = idx_list[(i + 1) % len];
            let a = poly[prev];
            let b = poly[curr];
            let c = poly[next];
            if cross2d(a, b, c) <= 1e-16 {
                continue;
            }
            let mut has_inside = false;
            for &other in &idx_list {
                if other == prev || other == curr || other == next {
                    continue;
                }
                let p = poly[other];
                if (p.0 - a.0).abs() < 1e-13 && (p.1 - a.1).abs() < 1e-13 {
                    continue;
                }
                if (p.0 - b.0).abs() < 1e-13 && (p.1 - b.1).abs() < 1e-13 {
                    continue;
                }
                if (p.0 - c.0).abs() < 1e-13 && (p.1 - c.1).abs() < 1e-13 {
                    continue;
                }
                if point_in_tri(p, a, b, c) {
                    has_inside = true;
                    break;
                }
            }
            if !has_inside {
                tris.push([prev, curr, next]);
                idx_list.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            // Degenerate/self-touching vertex fallback: clip vertex with positive area or smallest ear
            let mut fallback_i = 0usize;
            for i in 0..len {
                let prev = idx_list[(i + len - 1) % len];
                let curr = idx_list[i];
                let next = idx_list[(i + 1) % len];
                if cross2d(poly[prev], poly[curr], poly[next]) > 0.0 {
                    fallback_i = i;
                    break;
                }
            }
            let prev = idx_list[(fallback_i + len - 1) % len];
            let curr = idx_list[fallback_i];
            let next = idx_list[(fallback_i + 1) % len];
            if cross2d(poly[prev], poly[curr], poly[next]).abs() > 1e-16 {
                tris.push([prev, curr, next]);
            }
            idx_list.remove(fallback_i);
        }
    }
    if idx_list.len() == 3 {
        tris.push([idx_list[0], idx_list[1], idx_list[2]]);
    }

    (poly, tris)
}

// --- Binary glTF 2.0 (.glb) builder with EXT_mesh_features + EXT_structural_metadata ---

struct FeatureMeta {
    kind: &'static str,
    usage: String,
    nature: String,
    height_m: f32,
    floors: u16,
    wall_mat: String,
    roof_mat: String,
    year: String,
}

struct TileMeshBuilder {
    center_ecef: [f64; 3],
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    colors: Vec<[u8; 4]>,
    feature_ids: Vec<u32>,
    indices: Vec<u32>,
    features: Vec<FeatureMeta>,
}

impl TileMeshBuilder {
    fn new(center_ecef: [f64; 3]) -> Self {
        Self {
            center_ecef,
            positions: Vec::new(),
            normals: Vec::new(),
            colors: Vec::new(),
            feature_ids: Vec::new(),
            indices: Vec::new(),
            features: Vec::new(),
        }
    }

    #[inline]
    fn ecef_to_gltf_pos(&self, ecef: [f64; 3]) -> [f32; 3] {
        let dx = (ecef[0] - self.center_ecef[0]) as f32;
        let dy = (ecef[1] - self.center_ecef[1]) as f32;
        let dz = (ecef[2] - self.center_ecef[2]) as f32;
        // Inverse of CesiumJS Y_UP_TO_Z_UP ((gx, gy, gz) -> (gx, -gz, gy)):
        [dx, dz, -dy]
    }

    #[inline]
    fn ecef_to_gltf_norm(n: [f64; 3]) -> [f32; 3] {
        [n[0] as f32, n[2] as f32, -n[1] as f32]
    }

    #[inline]
    fn push_tri_flat(&mut self, a: [f64; 3], b: [f64; 3], c: [f64; 3], rgba: [u8; 4], fid: u32) {
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let nx = e1[1] * e2[2] - e1[2] * e2[1];
        let ny = e1[2] * e2[0] - e1[0] * e2[2];
        let nz = e1[0] * e2[1] - e1[1] * e2[0];
        let len = (nx * nx + ny * ny + nz * nz).sqrt();
        if len < 1e-8 {
            return;
        }
        let n_gltf = Self::ecef_to_gltf_norm([nx / len, ny / len, nz / len]);
        let base = self.positions.len() as u32;
        for p in [a, b, c] {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
        }
        self.indices.extend_from_slice(&[base, base + 1, base + 2]);
    }

    #[inline]
    fn push_quad_flat(
        &mut self,
        p0: [f64; 3],
        p1: [f64; 3],
        p2: [f64; 3],
        p3: [f64; 3],
        rgba: [u8; 4],
        fid: u32,
    ) {
        let e1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let e2 = [p3[0] - p0[0], p3[1] - p0[1], p3[2] - p0[2]];
        let nx = e1[1] * e2[2] - e1[2] * e2[1];
        let ny = e1[2] * e2[0] - e1[0] * e2[2];
        let nz = e1[0] * e2[1] - e1[1] * e2[0];
        let len = (nx * nx + ny * ny + nz * nz).sqrt();
        if len < 1e-8 {
            return;
        }
        let n_gltf = Self::ecef_to_gltf_norm([nx / len, ny / len, nz / len]);
        let base = self.positions.len() as u32;
        for p in [p0, p1, p2, p3] {
            self.positions.push(self.ecef_to_gltf_pos(p));
            self.normals.push(n_gltf);
            self.colors.push(rgba);
            self.feature_ids.push(fid);
        }
        self.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    /// Emit a crisp 3D tapered lattice steel pylon with two horizontal cross-arms.
    fn add_pylon(&mut self, b: &BuildingFeature, fid: u32) {
        let h = (b.z_top - b.z_bot).max(4.0);
        let z0 = b.z_bot;
        let z1 = b.z_bot + 0.65 * h;
        let z2 = b.z_top;
        let m_lat = 1.0 / 111_320.0;
        let m_lon = 1.0 / (111_320.0 * b.lat_c.to_radians().cos().abs().max(0.1));

        let ring_at = |half_m: f64, z: f64| -> [[f64; 3]; 4] {
            let dl = half_m * m_lon;
            let da = half_m * m_lat;
            [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, z),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, z),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, z),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, z),
            ]
        };

        let r0 = ring_at(2.1, z0);
        let r1 = ring_at(1.05, z1);
        let r2 = ring_at(0.55, z2);
        for i in 0..4 {
            let j = (i + 1) % 4;
            self.push_quad_flat(r0[i], r0[j], r1[j], r1[i], b.wall_rgba, fid);
            self.push_quad_flat(r1[i], r1[j], r2[j], r2[i], b.wall_rgba, fid);
        }
        // Top cap
        self.push_quad_flat(r2[0], r2[1], r2[2], r2[3], b.roof_rgba, fid);

        // Two horizontal cross-arms near the top
        for (frac, half_w) in [(0.78, 4.8_f64), (0.93, 3.6_f64)] {
            let za = b.z_bot + frac * h;
            let zb = za + 0.65;
            let dl = half_w * m_lon;
            let da = 0.45 * m_lat;
            let bot = [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, za),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, za),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, za),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, za),
            ];
            let top = [
                geodetic_to_ecef(b.lon_c - dl, b.lat_c - da, zb),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c - da, zb),
                geodetic_to_ecef(b.lon_c + dl, b.lat_c + da, zb),
                geodetic_to_ecef(b.lon_c - dl, b.lat_c + da, zb),
            ];
            for i in 0..4 {
                let j = (i + 1) % 4;
                self.push_quad_flat(bot[i], bot[j], top[j], top[i], b.roof_rgba, fid);
            }
            self.push_quad_flat(top[0], top[1], top[2], top[3], b.roof_rgba, fid);
        }
    }

    /// Try emitting a true hipped/gabled roof for convex 4-vertex houses when `z_top > z_eaves + 0.8`.
    fn try_add_hipped_roof(&mut self, b: &BuildingFeature, fid: u32) -> bool {
        if b.layer_kind != LayerKind::Building
            || b.rings.len() != 1
            || b.rings[0].len() != 4
            || b.z_top <= b.z_eaves + 0.8
            || (b.z_top - b.z_eaves) > 12.0
        {
            return false;
        }
        let mut q = b.rings[0].clone();
        if ring_signed_area(&q) < 0.0 {
            q.reverse();
        }
        // Verify strict convexity
        for i in 0..4 {
            if cross2d(q[i], q[(i + 1) % 4], q[(i + 2) % 4]) <= 1e-14 {
                return false;
            }
        }
        let cos_lat = b.lat_c.to_radians().cos().abs().max(0.1);
        let dist2 = |a: (f64, f64), c: (f64, f64)| -> f64 {
            let dx = (c.0 - a.0) * cos_lat;
            let dy = c.1 - a.1;
            dx * dx + dy * dy
        };
        let d01 = dist2(q[0], q[1]) + dist2(q[2], q[3]);
        let d12 = dist2(q[1], q[2]) + dist2(q[3], q[0]);
        // Rotate quad so edges (0,1) and (2,3) are the LONGER sides (ridge runs parallel to them)
        if d12 > d01 {
            q.rotate_left(1);
        }
        let m_w = (0.5 * (q[3].0 + q[0].0), 0.5 * (q[3].1 + q[0].1));
        let m_e = (0.5 * (q[1].0 + q[2].0), 0.5 * (q[1].1 + q[2].1));
        let r0_ll = (
            m_w.0 + 0.15 * (m_e.0 - m_w.0),
            m_w.1 + 0.15 * (m_e.1 - m_w.1),
        );
        let r1_ll = (
            m_w.0 + 0.85 * (m_e.0 - m_w.0),
            m_w.1 + 0.85 * (m_e.1 - m_w.1),
        );

        let p0 = geodetic_to_ecef(q[0].0, q[0].1, b.z_eaves);
        let p1 = geodetic_to_ecef(q[1].0, q[1].1, b.z_eaves);
        let p2 = geodetic_to_ecef(q[2].0, q[2].1, b.z_eaves);
        let p3 = geodetic_to_ecef(q[3].0, q[3].1, b.z_eaves);
        let r0 = geodetic_to_ecef(r0_ll.0, r0_ll.1, b.z_top);
        let r1 = geodetic_to_ecef(r1_ll.0, r1_ll.1, b.z_top);

        // 2 main sloped faces + 2 hipped end triangles
        self.push_quad_flat(p0, p1, r1, r0, b.roof_rgba, fid);
        self.push_tri_flat(p1, p2, r1, b.roof_rgba, fid);
        self.push_quad_flat(p2, p3, r0, r1, b.roof_rgba, fid);
        self.push_tri_flat(p3, p0, r0, b.roof_rgba, fid);
        true
    }

    fn add_building(&mut self, b: &BuildingFeature) {
        let start_tris = self.indices.len();
        let fid = self.features.len() as u32;

        if b.layer_kind == LayerKind::Tower {
            self.add_pylon(b, fid);
        } else {
            let pitched = self.try_add_hipped_roof(b, fid);
            let wall_top_z = if pitched { b.z_eaves } else { b.z_top };

            if !pitched {
                // 1. Flat roof (triangulated polygon with holes)
                let (roof_pts, roof_tris) = triangulate_polygon_with_holes(&b.rings);
                if roof_tris.is_empty() {
                    return;
                }
                let up_ecef = geodetic_up(b.lon_c, b.lat_c);
                let up_gltf = Self::ecef_to_gltf_norm(up_ecef);

                let roof_base = self.positions.len() as u32;
                for &(lon, lat) in &roof_pts {
                    let ecef = geodetic_to_ecef(lon, lat, b.z_top);
                    self.positions.push(self.ecef_to_gltf_pos(ecef));
                    self.normals.push(up_gltf);
                    self.colors.push(b.roof_rgba);
                    self.feature_ids.push(fid);
                }
                for [i0, i1, i2] in roof_tris {
                    self.indices.push(roof_base + i0 as u32);
                    self.indices.push(roof_base + i1 as u32);
                    self.indices.push(roof_base + i2 as u32);
                }
            }

            // 2. Walls (all rings: exterior CCW -> outward normals, interior holes CW -> inward courtyard normals)
            for (ri, raw_ring) in b.rings.iter().enumerate() {
                if raw_ring.len() < 3 {
                    continue;
                }
                let mut ring = raw_ring.clone();
                let area = ring_signed_area(&ring);
                if ri == 0 && area < 0.0 {
                    ring.reverse(); // exterior CCW
                } else if ri > 0 && area > 0.0 {
                    ring.reverse(); // hole CW
                }
                let rn = ring.len();
                for i in 0..rn {
                    let (lon0, lat0) = ring[i];
                    let (lon1, lat1) = ring[(i + 1) % rn];

                    let p0b = geodetic_to_ecef(lon0, lat0, b.z_bot);
                    let p1b = geodetic_to_ecef(lon1, lat1, b.z_bot);
                    let p1t = geodetic_to_ecef(lon1, lat1, wall_top_z);
                    let p0t = geodetic_to_ecef(lon0, lat0, wall_top_z);
                    self.push_quad_flat(p0b, p1b, p1t, p0t, b.wall_rgba, fid);
                }
            }
        }

        if self.indices.len() > start_tris {
            self.features.push(FeatureMeta {
                kind: b.layer_kind.label(),
                usage: b.usage.clone(),
                nature: b.nature.clone(),
                height_m: b.height_m,
                floors: b.floors,
                wall_mat: b.wall_mat.clone(),
                roof_mat: b.roof_mat.clone(),
                year: b.year.clone(),
            });
        }
    }

    fn encode_glb(&self) -> Result<Vec<u8>> {
        if self.positions.is_empty() || self.indices.is_empty() || self.features.is_empty() {
            return Err(anyhow!("Cannot encode empty GLB mesh"));
        }
        let mut pmin = [f32::INFINITY; 3];
        let mut pmax = [f32::NEG_INFINITY; 3];
        for p in &self.positions {
            for k in 0..3 {
                if p[k] < pmin[k] {
                    pmin[k] = p[k];
                }
                if p[k] > pmax[k] {
                    pmax[k] = p[k];
                }
            }
        }

        let mut bin = Vec::with_capacity(
            self.positions.len() * 32 + self.indices.len() * 4 + self.features.len() * 48,
        );
        let mut buffer_views: Vec<serde_json::Value> = Vec::with_capacity(24);
        let mut push_bv = |bytes: &[u8], target: Option<u32>| -> usize {
            while bin.len() % 4 != 0 {
                bin.push(0);
            }
            let off = bin.len();
            bin.extend_from_slice(bytes);
            let idx = buffer_views.len();
            let mut bv = serde_json::json!({
                "buffer": 0,
                "byteOffset": off,
                "byteLength": bytes.len()
            });
            if let Some(t) = target {
                bv["target"] = serde_json::json!(t);
            }
            buffer_views.push(bv);
            idx
        };

        let bv_pos = push_bv(bytemuck::cast_slice(&self.positions), Some(34962));
        let bv_nrm = push_bv(bytemuck::cast_slice(&self.normals), Some(34962));
        let bv_col = push_bv(bytemuck::cast_slice(&self.colors), Some(34962));
        let bv_idx = push_bv(bytemuck::cast_slice(&self.indices), Some(34963));

        // _FEATURE_ID_0 vertex attribute (UNSIGNED_SHORT when <= 65535 features, else FLOAT)
        let use_u16_fid = self.features.len() <= u16::MAX as usize;
        let (bv_fid, fid_comp_type) = if use_u16_fid {
            let fids_u16: Vec<u16> = self.feature_ids.iter().map(|&id| id as u16).collect();
            (
                push_bv(bytemuck::cast_slice(&fids_u16), Some(34962)),
                5123u32,
            )
        } else {
            let fids_f32: Vec<f32> = self.feature_ids.iter().map(|&id| id as f32).collect();
            (
                push_bv(bytemuck::cast_slice(&fids_f32), Some(34962)),
                5126u32,
            )
        };

        // Helper to pack a STRING column for EXT_structural_metadata
        let mut pack_str_col = |vals: Vec<&str>| -> (usize, usize) {
            let mut raw = Vec::new();
            let mut offs: Vec<u32> = Vec::with_capacity(vals.len() + 1);
            offs.push(0);
            for s in vals {
                raw.extend_from_slice(s.as_bytes());
                offs.push(raw.len() as u32);
            }
            if raw.is_empty() {
                raw.push(0);
            }
            let bv_vals = push_bv(&raw, None);
            let bv_offs = push_bv(bytemuck::cast_slice(&offs), None);
            (bv_vals, bv_offs)
        };

        let (bv_type_v, bv_type_o) = pack_str_col(self.features.iter().map(|f| f.kind).collect());
        let (bv_usage_v, bv_usage_o) =
            pack_str_col(self.features.iter().map(|f| f.usage.as_str()).collect());
        let (bv_nature_v, bv_nature_o) =
            pack_str_col(self.features.iter().map(|f| f.nature.as_str()).collect());
        let (bv_murs_v, bv_murs_o) =
            pack_str_col(self.features.iter().map(|f| f.wall_mat.as_str()).collect());
        let (bv_toit_v, bv_toit_o) =
            pack_str_col(self.features.iter().map(|f| f.roof_mat.as_str()).collect());
        let (bv_annee_v, bv_annee_o) =
            pack_str_col(self.features.iter().map(|f| f.year.as_str()).collect());

        let hauteurs: Vec<f32> = self.features.iter().map(|f| f.height_m).collect();
        let bv_hauteur = push_bv(bytemuck::cast_slice(&hauteurs), None);
        let etages: Vec<u16> = self.features.iter().map(|f| f.floors).collect();
        let bv_etages = push_bv(bytemuck::cast_slice(&etages), None);

        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let bin_len = bin.len();

        let json_val = serde_json::json!({
            "asset": { "version": "2.0", "generator": "cesium-tiler 3D Tiles 1.1" },
            "extensionsUsed": ["EXT_mesh_features", "EXT_structural_metadata"],
            "extensions": {
                "EXT_structural_metadata": {
                    "schema": {
                        "id": "features_schema",
                        "classes": {
                            "feature": {
                                "properties": {
                                    "category": { "type": "STRING" },
                                    "usage": { "type": "STRING" },
                                    "nature": { "type": "STRING" },
                                    "height": { "type": "SCALAR", "componentType": "FLOAT32" },
                                    "levels": { "type": "SCALAR", "componentType": "UINT16" },
                                    "wall_material": { "type": "STRING" },
                                    "roof_material": { "type": "STRING" },
                                    "year": { "type": "STRING" }
                                }
                            }
                        }
                    },
                    "propertyTables": [{
                        "name": "Features",
                        "class": "feature",
                        "count": self.features.len(),
                        "properties": {
                            "category": { "values": bv_type_v, "stringOffsets": bv_type_o },
                            "usage": { "values": bv_usage_v, "stringOffsets": bv_usage_o },
                            "nature": { "values": bv_nature_v, "stringOffsets": bv_nature_o },
                            "height": { "values": bv_hauteur },
                            "levels": { "values": bv_etages },
                            "wall_material": { "values": bv_murs_v, "stringOffsets": bv_murs_o },
                            "roof_material": { "values": bv_toit_v, "stringOffsets": bv_toit_o },
                            "year": { "values": bv_annee_v, "stringOffsets": bv_annee_o }
                        }
                    }]
                }
            },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0 }],
            "materials": [{
                "pbrMetallicRoughness": {
                    "baseColorFactor": [1.0, 1.0, 1.0, 1.0],
                    "metallicFactor": 0.05,
                    "roughnessFactor": 0.85
                },
                "doubleSided": false
            }],
            "meshes": [{
                "primitives": [{
                    "attributes": {
                        "POSITION": 0,
                        "NORMAL": 1,
                        "COLOR_0": 2,
                        "_FEATURE_ID_0": 4
                    },
                    "indices": 3,
                    "material": 0,
                    "extensions": {
                        "EXT_mesh_features": {
                            "featureIds": [{
                                "featureCount": self.features.len(),
                                "attribute": 0,
                                "propertyTable": 0
                            }]
                        }
                    }
                }]
            }],
            "buffers": [{ "byteLength": bin_len }],
            "bufferViews": buffer_views,
            "accessors": [
                {
                    "bufferView": bv_pos, "componentType": 5126, "count": self.positions.len(), "type": "VEC3",
                    "min": [pmin[0], pmin[1], pmin[2]], "max": [pmax[0], pmax[1], pmax[2]]
                },
                { "bufferView": bv_nrm, "componentType": 5126, "count": self.normals.len(), "type": "VEC3" },
                { "bufferView": bv_col, "componentType": 5121, "normalized": true, "count": self.colors.len(), "type": "VEC4" },
                { "bufferView": bv_idx, "componentType": 5125, "count": self.indices.len(), "type": "SCALAR" },
                { "bufferView": bv_fid, "componentType": fid_comp_type, "count": self.feature_ids.len(), "type": "SCALAR" }
            ]
        });

        let mut json_bytes = serde_json::to_vec(&json_val)?;
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }

        let total_len = 12 + 8 + json_bytes.len() + 8 + bin_len;
        let mut glb = Vec::with_capacity(total_len);

        // GLB Header (12 bytes)
        glb.extend_from_slice(&0x46546C67u32.to_le_bytes()); // "glTF"
        glb.extend_from_slice(&2u32.to_le_bytes()); // version 2
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());

        // Chunk 0: JSON
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // "JSON"
        glb.extend_from_slice(&json_bytes);

        // Chunk 1: BIN
        glb.extend_from_slice(&(bin_len as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // "BIN\0"
        glb.extend_from_slice(&bin);

        debug_assert_eq!(glb.len(), total_len);
        Ok(glb)
    }
}

// --- 3D Tiles 1.1 tileset.json structures ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TilesetJson {
    asset: TilesetAsset,
    geometric_error: f64,
    root: TileNodeJson,
}

#[derive(Serialize)]
struct TilesetAsset {
    version: String,
    #[serde(rename = "tilesetVersion")]
    tileset_version: String,
}

#[derive(Serialize)]
struct BoundingVolumeRegion {
    region: [f64; 6],
}

#[derive(Serialize)]
struct TileContentJson {
    uri: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TileNodeJson {
    bounding_volume: BoundingVolumeRegion,
    geometric_error: f64,
    refine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    transform: Option<[f64; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<TileContentJson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<TileNodeJson>,
}

/// Assign a feature to its LOD zoom level (`refine: "ADD"` -> each object appears ONCE!).
fn assign_building_zoom(b: &BuildingFeature, leaf_zoom: u8, min_lod_zoom: u8) -> u8 {
    let h = b.height_m as f64;
    if leaf_zoom >= min_lod_zoom + 2
        && b.layer_kind != LayerKind::Tower
        && (b.approx_area_m2 >= 1200.0 || h >= 22.0)
    {
        leaf_zoom - 2 // Landmarks / towers / industrial complexes / cathedrals (visible far away!)
    } else if leaf_zoom > min_lod_zoom
        && (b.approx_area_m2 >= 280.0 || h >= 12.0 || b.layer_kind == LayerKind::Tower)
    {
        leaf_zoom - 1 // Medium apartment blocks / public buildings / utility towers
    } else {
        leaf_zoom // Individual houses, sheds & sports fields
    }
}

pub(crate) fn coord_for_lonlat(z: u8, lon: f64, lat: f64) -> TileCoord {
    let deg = TileCoord::tile_deg(z);
    let nx = TileCoord::nx(z);
    let ny = TileCoord::ny(z);
    let x = (((lon + 180.0) / deg).floor().max(0.0) as u32).min(nx - 1);
    let y = (((lat + 90.0) / deg).floor().max(0.0) as u32).min(ny - 1);
    TileCoord::new(z, x, y)
}

struct EncodedTileInfo {
    coord: TileCoord,
    region: [f64; 6],
    center_ecef: [f64; 3],
    triangles: u64,
    payload: Vec<u8>,
}

/// Build an OGC 3D Tiles 1.1 pyramid (`tileset.json` + external sub-tilesets + `.glb`)
/// in **constant RAM** via Morton-ordered spatial macro-cells (scales cleanly to 50M+ France buildings!).
pub fn build_3dtiles_pyramid(cfg: &Tiles3dConfig) -> Result<Tiles3dStats> {
    let t0 = Instant::now();
    let files = discover_vector_files(&cfg.inputs, cfg.include_extra)?;
    let geoid_model: Option<Arc<GeoidModel>> = if cfg.apply_wgs84_geoid || cfg.geoid_grid.is_some()
    {
        Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
    } else {
        None
    };
    let geoid_info = geoid_model.as_ref().map(|g| g.summary().to_string());

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let workers = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;

    struct OsmBuildingRec {
        ring: Vec<(f64, f64)>,
        lon_c: f64,
        lat_c: f64,
        approx_area_m2: f64,
        height_m: f32,
        floors: u16,
        usage: String,
        nature: String,
        wall_mat: String,
        roof_mat: String,
        roof_rgba: [u8; 4],
        wall_rgba: [u8; 4],
    }

    struct OsmPbfSource {
        path: PathBuf,
        bounds_4326: GeoBounds,
        buildings: Vec<OsmBuildingRec>,
    }

    impl OsmPbfSource {
        fn open(path: &Path) -> Result<Option<Self>> {
            let feats =
                cesium_osm::read_osm_pbf(path, &cesium_osm::OsmTagFilter::buildings_3d(), None)?;
            let mut bounds = GeoBounds::new(
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            );
            let mut buildings = Vec::new();
            for f in feats {
                let outer_rings: Vec<Vec<[f64; 2]>> = match &f.geom {
                    cesium_osm::OsmGeom::Polygon(pts) => vec![pts.clone()],
                    cesium_osm::OsmGeom::MultiPolygon(polys) => {
                        polys.iter().filter_map(|p| p.first().cloned()).collect()
                    }
                    _ => continue,
                };
                for pts in outer_rings {
                    if pts.len() < 4 {
                        continue;
                    }
                    let ring: Vec<(f64, f64)> = pts.into_iter().map(|[x, y]| (x, y)).collect();
                    let n = ring.len() - 1;
                    let (mut sx, mut sy) = (0.0, 0.0);
                    for &(x, y) in &ring[..n] {
                        sx += x;
                        sy += y;
                        bounds.west = bounds.west.min(x);
                        bounds.east = bounds.east.max(x);
                        bounds.south = bounds.south.min(y);
                        bounds.north = bounds.north.max(y);
                    }
                    let (lon_c, lat_c) = (sx / n as f64, sy / n as f64);
                    let area_deg2 = ring_signed_area(&ring).abs();
                    let m_per_deg_lat = 111_320.0;
                    let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                    let approx_area_m2 = area_deg2 * m_per_deg_lat * m_per_deg_lon;
                    if approx_area_m2 < 4.0 {
                        continue;
                    }
                    let attr = |k: &str| {
                        f.attrs
                            .iter()
                            .find(|(ak, _)| ak == k)
                            .map(|(_, v)| v.as_str())
                    };
                    let floors = attr("building:levels")
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .map(|v| v.round().clamp(0.0, u16::MAX as f64) as u16)
                        .unwrap_or(0);
                    let height_m = attr("height")
                        .and_then(|s| s.trim().trim_end_matches('m').trim().parse::<f64>().ok())
                        .filter(|h| h.is_finite() && *h > 0.3)
                        .map(|h| h as f32)
                        .unwrap_or_else(|| if floors > 0 { floors as f32 * 3.0 } else { 7.5 });
                    let usage = attr("building").unwrap_or("yes").to_string();
                    let nature = attr("name").unwrap_or("").to_string();
                    let wall_mat = attr("building:colour").unwrap_or("").to_string();
                    let roof_mat = attr("roof:colour")
                        .or_else(|| attr("roof:shape"))
                        .unwrap_or("")
                        .to_string();
                    let (roof_rgba, wall_rgba) =
                        classify_colors(LayerKind::Building, &usage, &nature, &roof_mat, &wall_mat);
                    buildings.push(OsmBuildingRec {
                        ring,
                        lon_c,
                        lat_c,
                        approx_area_m2,
                        height_m,
                        floors,
                        usage,
                        nature,
                        wall_mat,
                        roof_mat,
                        roof_rgba,
                        wall_rgba,
                    });
                }
            }
            if buildings.is_empty() {
                return Ok(None);
            }
            Ok(Some(Self {
                path: path.to_path_buf(),
                bounds_4326: bounds,
                buildings,
            }))
        }

        #[allow(clippy::too_many_arguments)]
        fn read_macro_cell(
            &self,
            mc: TileCoord,
            clip_bbox: Option<GeoBounds>,
            geoid: Option<&GeoidModel>,
            vertical_shift: f64,
            skirt_depth_m: f64,
            dem: Option<&DemSampler>,
            out: &mut Vec<BuildingFeature>,
        ) {
            let mc_b = mc.bounds();
            for b in &self.buildings {
                if b.lon_c < mc_b.west
                    || b.lon_c > mc_b.east
                    || b.lat_c < mc_b.south
                    || b.lat_c > mc_b.north
                {
                    continue;
                }
                if let Some(cb) = clip_bbox {
                    if b.lon_c < cb.west
                        || b.lon_c > cb.east
                        || b.lat_c < cb.south
                        || b.lat_c > cb.north
                    {
                        continue;
                    }
                }
                let z_base_o = dem
                    .and_then(|d| d.sample_lonlat(b.lon_c, b.lat_c))
                    .unwrap_or(0.0);
                let geoid_n = if dem.is_some_and(|d| d.is_wgs84_ellipsoidal()) {
                    0.0
                } else {
                    geoid.map_or(0.0, |g| g.undulation_m(b.lon_c, b.lat_c))
                };
                let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                let z_top = z_base_o + b.height_m as f64 + geoid_n + vertical_shift;
                out.push(BuildingFeature {
                    rings: vec![b.ring.clone()],
                    lon_c: b.lon_c,
                    lat_c: b.lat_c,
                    z_bot,
                    z_eaves: z_top,
                    z_top,
                    approx_area_m2: b.approx_area_m2,
                    roof_rgba: b.roof_rgba,
                    wall_rgba: b.wall_rgba,
                    layer_kind: LayerKind::Building,
                    usage: b.usage.clone(),
                    nature: b.nature.clone(),
                    height_m: b.height_m,
                    floors: b.floors,
                    wall_mat: b.wall_mat.clone(),
                    roof_mat: b.roof_mat.clone(),
                    year: String::new(),
                });
            }
        }
    }

    enum VectorSource {
        Parquet(crate::tiles3d_fast_io::NativeParquetSource),
        FlatGeobuf(crate::tiles3d_fast_io::NativeFgbSource),
        OsmPbf(OsmPbfSource),
        Ogr(OpenedBatiFile),
    }

    impl VectorSource {
        fn open(path: &Path) -> Result<Option<Self>> {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            match ext.as_deref() {
                Some("pbf") => return Ok(OsmPbfSource::open(path)?.map(Self::OsmPbf)),
                Some("parquet") => match crate::tiles3d_fast_io::NativeParquetSource::open(path) {
                    Ok(Some(p)) => return Ok(Some(Self::Parquet(p))),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!(
                            "Native GeoParquet reader failed on '{}': {e:#}; falling back to OGR",
                            path.display()
                        );
                    }
                },
                Some("fgb") => match crate::tiles3d_fast_io::NativeFgbSource::open(path) {
                    Ok(Some(f)) => return Ok(Some(Self::FlatGeobuf(f))),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!(
                            "Native FlatGeobuf reader failed on '{}': {e:#}; falling back to OGR",
                            path.display()
                        );
                    }
                },
                _ => {}
            }
            Ok(OpenedBatiFile::open(path)?.map(Self::Ogr))
        }

        fn path(&self) -> &Path {
            match self {
                Self::Parquet(p) => &p.path,
                Self::FlatGeobuf(f) => &f.path,
                Self::OsmPbf(o) => &o.path,
                Self::Ogr(o) => &o.path,
            }
        }

        fn bounds_4326(&self) -> GeoBounds {
            match self {
                Self::Parquet(p) => p.bounds_4326,
                Self::FlatGeobuf(f) => f.bounds_4326,
                Self::OsmPbf(o) => o.bounds_4326,
                Self::Ogr(o) => o.bounds_4326,
            }
        }

        fn backend_name(&self) -> &'static str {
            match self {
                Self::Parquet(_) => "native-parquet",
                Self::FlatGeobuf(_) => "native-flatgeobuf",
                Self::OsmPbf(_) => "native-osm-pbf",
                Self::Ogr(_) => "ogr",
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn read_macro_cell(
            &self,
            mc: TileCoord,
            clip_bbox: Option<GeoBounds>,
            geoid: Option<&GeoidModel>,
            vertical_shift: f64,
            skirt_depth_m: f64,
            field_map: &VectorFieldMap,
            dem: Option<&DemSampler>,
            out: &mut Vec<BuildingFeature>,
        ) -> Result<()> {
            match self {
                Self::Parquet(p) => p.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    out,
                ),
                Self::FlatGeobuf(f) => f.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    out,
                ),
                Self::OsmPbf(o) => {
                    o.read_macro_cell(
                        mc,
                        clip_bbox,
                        geoid,
                        vertical_shift,
                        skirt_depth_m,
                        dem,
                        out,
                    );
                    Ok(())
                }
                Self::Ogr(o) => o.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    out,
                ),
            }
        }
    }

    let mut opened_files: Vec<VectorSource> = Vec::with_capacity(files.len());
    for f in &files {
        if let Some(of) = VectorSource::open(f)? {
            log::info!(
                "Opened '{}' [{}] (extent=[{:.3}, {:.3}, {:.3}, {:.3}])",
                of.path().display(),
                of.backend_name(),
                of.bounds_4326().west,
                of.bounds_4326().south,
                of.bounds_4326().east,
                of.bounds_4326().north
            );
            opened_files.push(of);
        }
    }
    if opened_files.is_empty() {
        return Err(anyhow!("No readable OGR layers found in {:?}", cfg.inputs));
    }

    let leaf_zoom = cfg.leaf_zoom.clamp(6, 18);
    let min_lod_zoom = leaf_zoom.saturating_sub(cfg.lod_levels.saturating_sub(1));
    // Query GPKG R-tree in larger z=8 macro-cells (~75 km x 55 km -> 16x fewer SQLite R-tree queries!)
    // while still emitting compact z=10 external sub-tilesets for fast CesiumJS streaming.
    let z_sub = min_lod_zoom.saturating_sub(2).max(8);
    let z_macro = z_sub.saturating_sub(2).max(7);

    // Collect Morton-ordered macro-cells intersecting active file extents (clipped to optional --bbox)
    let mut mc_set: std::collections::HashSet<TileCoord> = std::collections::HashSet::new();
    for of in &opened_files {
        let eff = if let Some(b) = cfg.bbox {
            let w = of.bounds_4326().west.max(b.west);
            let s = of.bounds_4326().south.max(b.south);
            let e = of.bounds_4326().east.min(b.east);
            let n = of.bounds_4326().north.min(b.north);
            if w >= e || s >= n {
                continue;
            }
            GeoBounds::new(w, s, e, n)
        } else {
            of.bounds_4326()
        };
        for c in tiles_for_bounds(z_macro, &eff).iter(z_macro) {
            mc_set.insert(c);
        }
    }
    let mut macro_cells: Vec<TileCoord> = mc_set.into_iter().collect();
    macro_cells.sort_unstable_by_key(|c| morton2d(c.x, c.y));
    if macro_cells.is_empty() {
        return Err(anyhow!("No macro-cells intersect the requested --bbox"));
    }

    // Open output sink up front for constant-RAM streaming
    let mut sqlite_conn = match cfg.output_format {
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output)?;
            std::fs::create_dir_all(cfg.output.join("sub"))?;
            None
        }
        OutputFormat::Sqlite => {
            if let Some(parent) = cfg.output.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            let conn = Connection::open(&cfg.output).with_context(|| {
                format!("Failed to open 3D Tiles SQLite '{}'", cfg.output.display())
            })?;
            conn.execute_batch(
                "
                PRAGMA page_size = 16384;
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -65536;
                CREATE TABLE IF NOT EXISTS metadata (
                    name TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS tiles (
                    zoom_level INTEGER NOT NULL,
                    tile_column INTEGER NOT NULL,
                    tile_row INTEGER NOT NULL,
                    tile_data BLOB NOT NULL,
                    PRIMARY KEY (zoom_level, tile_column, tile_row)
                ) WITHOUT ROWID;
                CREATE TABLE IF NOT EXISTS subtilesets (
                    uri TEXT PRIMARY KEY,
                    data BLOB NOT NULL
                ) WITHOUT ROWID;
                ",
            )?;
            Some(conn)
        }
    };

    fn build_node(
        coord: TileCoord,
        leaf_zoom: u8,
        uri_prefix: &str,
        tile_map: &HashMap<TileCoord, &EncodedTileInfo>,
        children_map: &HashMap<TileCoord, Vec<TileCoord>>,
    ) -> TileNodeJson {
        let mut child_nodes = Vec::new();
        if let Some(chs) = children_map.get(&coord) {
            for &ch in chs {
                child_nodes.push(build_node(
                    ch,
                    leaf_zoom,
                    uri_prefix,
                    tile_map,
                    children_map,
                ));
            }
        }

        let mut region = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut merge_reg = |r: [f64; 6]| {
            region[0] = region[0].min(r[0]);
            region[1] = region[1].min(r[1]);
            region[2] = region[2].max(r[2]);
            region[3] = region[3].max(r[3]);
            region[4] = region[4].min(r[4]);
            region[5] = region[5].max(r[5]);
        };

        let mut content = None;
        let mut transform = None;
        if let Some(info) = tile_map.get(&coord) {
            merge_reg(info.region);
            content = Some(TileContentJson {
                uri: format!("{uri_prefix}{}/{}/{}.glb", coord.z, coord.x, coord.y),
            });
            let [cx, cy, cz] = info.center_ecef;
            transform = Some([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, cx, cy, cz, 1.0,
            ]);
        }
        for cn in &child_nodes {
            merge_reg(cn.bounding_volume.region);
        }

        let geometric_error = if child_nodes.is_empty() {
            0.0
        } else {
            let depth = (leaf_zoom - coord.z) as u32;
            55.0 * (1u64 << depth) as f64
        };

        if transform.is_some() && !child_nodes.is_empty() {
            let content_leaf = TileNodeJson {
                bounding_volume: BoundingVolumeRegion {
                    region: tile_map[&coord].region,
                },
                geometric_error: 0.0,
                refine: "ADD".to_string(),
                transform,
                content,
                children: Vec::new(),
            };
            child_nodes.insert(0, content_leaf);
            TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region },
                geometric_error,
                refine: "ADD".to_string(),
                transform: None,
                content: None,
                children: child_nodes,
            }
        } else {
            TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region },
                geometric_error,
                refine: "ADD".to_string(),
                transform,
                content,
                children: child_nodes,
            }
        }
    }

    let total_mcs = macro_cells.len();
    log::info!(
        "Streaming 3D Tiles 1.1 across {} macro-cells (z_macro={}, tiles z={}..={}, {} workers)…",
        total_mcs,
        z_macro,
        min_lod_zoom,
        leaf_zoom,
        workers
    );

    let mut buildings_processed: u64 = 0;
    let mut tiles_written: u64 = 0;
    let mut total_triangles: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut root_children: Vec<TileNodeJson> = Vec::new();
    let mut mc_buildings: Vec<BuildingFeature> = Vec::new();

    let dem_sampler = cfg.dem.as_deref().map(DemSampler::open).transpose()?;

    let mut progress = ProgressReporter::new(t0);
    for (mi, &mc) in macro_cells.iter().enumerate() {
        mc_buildings.clear();
        for of in &opened_files {
            of.read_macro_cell(
                mc,
                cfg.bbox,
                geoid_model.as_deref(),
                cfg.vertical_shift,
                cfg.skirt_depth_m,
                &cfg.field_map,
                dem_sampler.as_ref(),
                &mut mc_buildings,
            )?;
        }
        if mc_buildings.is_empty() {
            continue;
        }
        buildings_processed += mc_buildings.len() as u64;

        let mut tile_buckets: BTreeMap<TileCoord, Vec<usize>> = BTreeMap::new();
        for (idx, b) in mc_buildings.iter().enumerate() {
            let z = assign_building_zoom(b, leaf_zoom, min_lod_zoom);
            let coord = coord_for_lonlat(z, b.lon_c, b.lat_c);
            tile_buckets.entry(coord).or_default().push(idx);
        }
        let bucket_vec: Vec<(TileCoord, Vec<usize>)> = tile_buckets.into_iter().collect();

        let encoded_tiles: Vec<EncodedTileInfo> = pool.install(|| {
            bucket_vec
                .into_par_iter()
                .filter_map(|(coord, idxs)| -> Option<EncodedTileInfo> {
                    let mut w = f64::INFINITY;
                    let mut s = f64::INFINITY;
                    let mut e = f64::NEG_INFINITY;
                    let mut n = f64::NEG_INFINITY;
                    let mut h_min = f64::INFINITY;
                    let mut h_max = f64::NEG_INFINITY;
                    for &i in &idxs {
                        let b = &mc_buildings[i];
                        if b.z_bot < h_min {
                            h_min = b.z_bot;
                        }
                        if b.z_top > h_max {
                            h_max = b.z_top;
                        }
                        for &(lon, lat) in &b.rings[0] {
                            if lon < w {
                                w = lon;
                            }
                            if lon > e {
                                e = lon;
                            }
                            if lat < s {
                                s = lat;
                            }
                            if lat > n {
                                n = lat;
                            }
                        }
                    }
                    let center_ecef =
                        geodetic_to_ecef(0.5 * (w + e), 0.5 * (s + n), 0.5 * (h_min + h_max));
                    let mut builder = TileMeshBuilder::new(center_ecef);
                    for &i in &idxs {
                        builder.add_building(&mc_buildings[i]);
                    }
                    let tri_count = (builder.indices.len() / 3) as u64;
                    if tri_count == 0 {
                        return None;
                    }
                    let raw_glb = builder.encode_glb().ok()?;
                    let payload = if cfg.gzip {
                        gzip_compress(&raw_glb, DEFAULT_GZIP_LEVEL).ok()?
                    } else {
                        raw_glb
                    };
                    Some(EncodedTileInfo {
                        coord,
                        region: [
                            w.to_radians(),
                            s.to_radians(),
                            e.to_radians(),
                            n.to_radians(),
                            h_min,
                            h_max,
                        ],
                        center_ecef,
                        triangles: tri_count,
                        payload,
                    })
                })
                .collect()
        });

        if encoded_tiles.is_empty() {
            continue;
        }

        // Group encoded tiles by z_sub external sub-tileset so root tileset.json stays tiny (~150 KiB for all France!)
        let mut by_sub: BTreeMap<TileCoord, Vec<&EncodedTileInfo>> = BTreeMap::new();
        for t in &encoded_tiles {
            let shift = t.coord.z.saturating_sub(z_sub) as u32;
            let sub_coord = TileCoord::new(z_sub, t.coord.x >> shift, t.coord.y >> shift);
            by_sub.entry(sub_coord).or_default().push(t);
        }

        let mut sub_blobs: Vec<(String, Vec<u8>, [f64; 6], f64)> = Vec::with_capacity(by_sub.len());
        let sub_ge = 55.0 * (1u64 << (leaf_zoom - z_sub) as u32) as f64;
        for (sc, sub_tiles) in by_sub {
            let mut tile_map: HashMap<TileCoord, &EncodedTileInfo> =
                HashMap::with_capacity(sub_tiles.len());
            let mut children_map: HashMap<TileCoord, Vec<TileCoord>> = HashMap::new();
            let mut sub_roots: Vec<TileCoord> = Vec::new();
            let mut visited: std::collections::HashSet<TileCoord> =
                std::collections::HashSet::new();

            for &t in &sub_tiles {
                tile_map.insert(t.coord, t);
                let mut c = t.coord;
                while visited.insert(c) {
                    if c.z > min_lod_zoom {
                        let p = c.parent().unwrap();
                        children_map.entry(p).or_default().push(c);
                        c = p;
                    } else {
                        sub_roots.push(c);
                        break;
                    }
                }
            }
            sub_roots.sort();
            for ch in children_map.values_mut() {
                ch.sort();
            }

            let sub_nodes: Vec<TileNodeJson> = sub_roots
                .iter()
                .map(|&r| build_node(r, leaf_zoom, "../", &tile_map, &children_map))
                .collect();

            let mut sc_region = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ];
            for sn in &sub_nodes {
                let r = sn.bounding_volume.region;
                sc_region[0] = sc_region[0].min(r[0]);
                sc_region[1] = sc_region[1].min(r[1]);
                sc_region[2] = sc_region[2].max(r[2]);
                sc_region[3] = sc_region[3].max(r[3]);
                sc_region[4] = sc_region[4].min(r[4]);
                sc_region[5] = sc_region[5].max(r[5]);
            }

            let sub_uri = format!("sub/{}_{}_{}.json", sc.z, sc.x, sc.y);
            let sub_tileset = TilesetJson {
                asset: TilesetAsset {
                    version: "1.1".to_string(),
                    tileset_version: "1.0.0".to_string(),
                },
                geometric_error: sub_ge,
                root: TileNodeJson {
                    bounding_volume: BoundingVolumeRegion { region: sc_region },
                    geometric_error: sub_ge * 0.5,
                    refine: "ADD".to_string(),
                    transform: None,
                    content: None,
                    children: sub_nodes,
                },
            };
            let sub_json = serde_json::to_vec(&sub_tileset)?;
            let sub_blob = if cfg.gzip && matches!(cfg.output_format, OutputFormat::Sqlite) {
                gzip_compress(&sub_json, DEFAULT_GZIP_LEVEL)?
            } else {
                sub_json
            };
            sub_blobs.push((sub_uri, sub_blob, sc_region, sub_ge));
        }

        // Write encoded .glb batch + external sub-tilesets immediately (constant RAM!)
        for t in &encoded_tiles {
            tiles_written += 1;
            total_triangles += t.triangles;
            total_bytes += t.payload.len() as u64;
        }
        match cfg.output_format {
            OutputFormat::Dir => {
                pool.install(|| {
                    encoded_tiles.par_iter().try_for_each(|t| -> Result<()> {
                        let dest = cfg
                            .output
                            .join(format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y));
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        let tmp = dest.with_extension("glb.tmp");
                        std::fs::write(&tmp, &t.payload)?;
                        std::fs::rename(&tmp, &dest)?;
                        Ok(())
                    })
                })?;
                for (sub_uri, sub_blob, _, _) in &sub_blobs {
                    std::fs::write(cfg.output.join(sub_uri), sub_blob)?;
                }
            }
            OutputFormat::Sqlite => {
                let conn = sqlite_conn.as_mut().unwrap();
                let tx = conn.transaction()?;
                {
                    let mut stmt = tx.prepare_cached(
                        "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?;
                    for t in &encoded_tiles {
                        stmt.execute(params![
                            t.coord.z as i64,
                            t.coord.x as i64,
                            t.coord.y as i64,
                            t.payload.as_slice()
                        ])?;
                    }
                    let mut sstmt = tx.prepare_cached(
                        "INSERT OR REPLACE INTO subtilesets (uri, data) VALUES (?1, ?2)",
                    )?;
                    for (sub_uri, sub_blob, _, _) in &sub_blobs {
                        sstmt.execute(params![sub_uri.as_str(), sub_blob.as_slice()])?;
                    }
                }
                tx.commit()?;
            }
        }

        // Root tileset only holds 1 lightweight pointer node per z_sub sub-tileset!
        for (sub_uri, _, sc_region, ge) in sub_blobs {
            root_children.push(TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region: sc_region },
                geometric_error: ge,
                refine: "ADD".to_string(),
                transform: None,
                content: Some(TileContentJson { uri: sub_uri }),
                children: Vec::new(),
            });
        }

        if total_mcs >= 4 && ((mi + 1) % 5 == 0 || mi + 1 == total_mcs) {
            let done = (mi + 1) as u64;
            let total = total_mcs as u64;
            let dt = progress.elapsed_secs();
            let eta_str = estimate_eta_secs(done, total, 0, dt)
                .map(format_duration_hms)
                .unwrap_or_else(|| "--".to_string());
            let line = format!(
                "3D Tiles: {}/{} cells ({:.1}%) | {} features | {} tiles ({:.0} feat/s) | {:.1} MiB | elapsed {} | ETA {}",
                done,
                total,
                100.0 * done as f64 / total.max(1) as f64,
                buildings_processed,
                tiles_written,
                buildings_processed as f64 / dt,
                total_bytes as f64 / (1024.0 * 1024.0),
                format_duration_hms(dt),
                eta_str
            );
            progress.update(&line, mi + 1 == total_mcs);
        }
    }
    progress.finish();

    if root_children.is_empty() {
        return Err(anyhow!(
            "No valid 3D buildings found in inputs (check --bbox if specified)"
        ));
    }

    let mut global_region = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for rc in &root_children {
        let r = rc.bounding_volume.region;
        global_region[0] = global_region[0].min(r[0]);
        global_region[1] = global_region[1].min(r[1]);
        global_region[2] = global_region[2].max(r[2]);
        global_region[3] = global_region[3].max(r[3]);
        global_region[4] = global_region[4].min(r[4]);
        global_region[5] = global_region[5].max(r[5]);
    }

    let bounds = GeoBounds::new(
        global_region[0].to_degrees(),
        global_region[1].to_degrees(),
        global_region[2].to_degrees(),
        global_region[3].to_degrees(),
    );

    let root_ge = (bounds.width_deg().max(bounds.height_deg()) * 111_320.0 * 0.25).max(1500.0);
    let tileset = TilesetJson {
        asset: TilesetAsset {
            version: "1.1".to_string(),
            tileset_version: "1.0.0".to_string(),
        },
        geometric_error: root_ge,
        root: TileNodeJson {
            bounding_volume: BoundingVolumeRegion {
                region: global_region,
            },
            geometric_error: root_ge * 0.5,
            refine: "ADD".to_string(),
            transform: None,
            content: None,
            children: root_children,
        },
    };
    let tileset_str = serde_json::to_string(&tileset)?;

    match cfg.output_format {
        OutputFormat::Dir => {
            let ts_tmp = cfg.output.join("tileset.json.tmp");
            std::fs::write(&ts_tmp, &tileset_str)?;
            std::fs::rename(&ts_tmp, cfg.output.join("tileset.json"))?;
        }
        OutputFormat::Sqlite => {
            let conn = sqlite_conn.as_mut().unwrap();
            let tx = conn.transaction()?;
            {
                let mut mstmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                )?;
                let bounds_csv = format!(
                    "{},{},{},{}",
                    bounds.west, bounds.south, bounds.east, bounds.north
                );
                for (k, v) in [
                    ("name", "tin-3dtiles-buildings"),
                    ("format", "3dtiles-1.1-glb"),
                    ("bounds", bounds_csv.as_str()),
                    ("minzoom", &min_lod_zoom.to_string()),
                    ("maxzoom", &leaf_zoom.to_string()),
                    ("tileset.json", tileset_str.as_str()),
                ] {
                    mstmt.execute(params![k, v])?;
                }
            }
            tx.commit()?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    Ok(Tiles3dStats {
        files_read: opened_files.len(),
        buildings_processed,
        tiles_written,
        total_triangles,
        total_bytes,
        bounds,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        geoid_info,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earcut_triangulates_courtyard_building_and_builds_valid_glb() {
        // Square building with central courtyard hole
        let outer = vec![
            (6.0, 44.5),
            (6.0005, 44.5),
            (6.0005, 44.5004),
            (6.0, 44.5004),
        ];
        let hole = vec![
            (6.00015, 44.5001),
            (6.00015, 44.5003),
            (6.00035, 44.5003),
            (6.00035, 44.5001),
        ];
        let (verts, tris) = triangulate_polygon_with_holes(&[outer.clone(), hole.clone()]);
        assert_eq!(
            tris.len(),
            8,
            "Hollow square must yield 8 roof triangles, got {}",
            tris.len()
        );
        assert!(verts.len() >= 8);

        let b = BuildingFeature {
            rings: vec![outer, hole],
            lon_c: 6.00025,
            lat_c: 44.5002,
            z_bot: 1000.0,
            z_eaves: 1015.0,
            z_top: 1015.0,
            approx_area_m2: 1200.0,
            roof_rgba: [176, 92, 68, 255],
            wall_rgba: [232, 226, 214, 255],
            layer_kind: LayerKind::Building,
            usage: "Residential".to_string(),
            nature: "Apartment".to_string(),
            height_m: 12.5,
            floors: 4,
            wall_mat: "Stone".to_string(),
            roof_mat: "Tile".to_string(),
            year: "1985".to_string(),
        };
        let house = BuildingFeature {
            rings: vec![vec![
                (6.001, 44.5),
                (6.0012, 44.5),
                (6.0012, 44.50012),
                (6.001, 44.50012),
            ]],
            lon_c: 6.0011,
            lat_c: 44.50006,
            z_bot: 1000.0,
            z_eaves: 1007.0,
            z_top: 1010.5,
            approx_area_m2: 180.0,
            roof_rgba: [176, 92, 68, 255],
            wall_rgba: [232, 226, 214, 255],
            layer_kind: LayerKind::Building,
            usage: "Residential".to_string(),
            nature: "House".to_string(),
            height_m: 8.0,
            floors: 2,
            wall_mat: "Plaster".to_string(),
            roof_mat: "Tile".to_string(),
            year: "2012".to_string(),
        };
        let pylon = BuildingFeature {
            rings: vec![vec![
                (6.002, 44.5),
                (6.00205, 44.5),
                (6.00205, 44.50005),
                (6.002, 44.50005),
            ]],
            lon_c: 6.002025,
            lat_c: 44.500025,
            z_bot: 1000.0,
            z_eaves: 1028.0,
            z_top: 1028.0,
            approx_area_m2: 36.0,
            roof_rgba: [148, 158, 170, 255],
            wall_rgba: [134, 144, 156, 255],
            layer_kind: LayerKind::Tower,
            usage: "Utility".to_string(),
            nature: "Tower".to_string(),
            height_m: 25.5,
            floors: 0,
            wall_mat: "Steel".to_string(),
            roof_mat: String::new(),
            year: String::new(),
        };
        let c = geodetic_to_ecef(b.lon_c, b.lat_c, 1007.5);
        let mut mb = TileMeshBuilder::new(c);
        mb.add_building(&b);
        mb.add_building(&house);
        mb.add_building(&pylon);
        let glb = mb.encode_glb().unwrap();
        assert_eq!(&glb[0..4], b"glTF");
        assert_eq!(u32::from_le_bytes(glb[4..8].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize,
            glb.len()
        );
        // Verify EXT_mesh_features + EXT_structural_metadata JSON chunk
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json_str = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
        assert!(json_str.contains("EXT_mesh_features"));
        assert!(json_str.contains("EXT_structural_metadata"));
        assert!(json_str.contains("\"featureCount\":3"));
    }

    #[test]
    fn layer_kind_and_procedural_specs_cover_all_bdtopo_layers() {
        assert_eq!(
            LayerKind::from_path(Path::new("construction_ponctuelle.parquet")),
            LayerKind::PointConstruction
        );
        assert_eq!(
            LayerKind::from_path(Path::new("construction_lineaire.parquet")),
            LayerKind::LinearConstruction
        );
        assert_eq!(
            LayerKind::from_path(Path::new("BDFORET_2-0_GPKG.gpkg")),
            LayerKind::Vegetation
        );
        assert_eq!(
            LayerKind::from_path(Path::new("BD-HAIE_haie.gpkg")),
            LayerKind::Vegetation
        );
        assert_eq!(
            LayerKind::from_path(Path::new("ligne_electrique.gpkg")),
            LayerKind::PowerLine
        );

        let (r, sides, h, eaves, rotor) = point_construction_spec("Eolienne", None);
        assert!(r > 1.0 && sides == 8 && h >= 80.0 && (eaves - 1.0).abs() < 1e-6 && rotor);

        let (_, _, h_clocher, eaves_clocher, rotor_clocher) =
            point_construction_spec("Clocher", Some(32.0));
        assert!((h_clocher - 32.0).abs() < 1e-6 && eaves_clocher < 1.0 && !rotor_clocher);

        assert!(linear_construction_spec(LayerKind::LinearConstruction, "Tunnel").is_none());
        assert_eq!(
            linear_construction_spec(LayerKind::LinearConstruction, "Pont"),
            Some((3.0, 1.8))
        );
        assert_eq!(
            linear_construction_spec(LayerKind::Vegetation, "Haie"),
            Some((1.2, 3.0))
        );

        let poly = build_regular_polygon(2.35, 48.85, 2.5, 8);
        assert_eq!(poly.len(), 8);
        let ribbon = build_ribbon_polygon(&[(2.35, 48.85), (2.351, 48.85)], 1.5).unwrap();
        assert_eq!(ribbon.len(), 4);
        assert!(
            vegetation_height_m("Forêt de conifères", None) > vegetation_height_m("Taillis", None)
        );
    }
}
