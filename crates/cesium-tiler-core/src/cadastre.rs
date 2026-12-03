//! Native cadastral parcel database + draped vector-tile (MVT) generator.
//!
//! Unlike [`crate::tiles3d`], which extrudes building volumes, cadastral parcels are **2D
//! polygons** that must be *draped* on the terrain. This module produces the two artefacts the
//! CesiumJS viewer needs:
//!
//! 1. A searchable, spatially indexed SQLite database (`parcelles` + FTS5 + R*Tree + WKB),
//!    used by `cesium-viewer --cadastre` for the parcel search form, point-in-polygon reverse
//!    lookup and highlight geometry.
//! 2. A Mapbox Vector Tiles tileset (MBTiles by default, static `{z}/{x}/{y}.pbf` directory
//!    optionally) containing the parcel boundaries (`ST_Boundary`) and attributes, loaded by
//!    CesiumJS `MVTDataProvider` with `heightReference: CLAMP_TO_TERRAIN`.
//!
//! Multiple input files (e.g. one `PARCELLE.SHP` per department from PARCELLAIRE-EXPRESS /
//! PCI) are unioned through an OGR VRT before tiling, so a single tileset spans the whole
//! delivery while the SQLite database keeps one row per parcel.
//!
//! The database is MBTiles-compatible when tiles are embedded: `metadata` + `tiles` coexist
//! with the cadastral tables and the file can be served directly by `cesium-viewer --cadastre`
//! or unpacked by `cesium-export`.

use crate::gdal_io::ensure_gdal_registered;
use crate::gzip_fast::{gzip_compress, gzip_decompress, DEFAULT_GZIP_LEVEL};
use crate::mvt::{
    clip_rings_to_tile, lat_to_merc_y, lon_to_merc_x, merc_bounds_to_tile_range, MvtLayerEncoder,
};
use crate::storage::OutputFormat;
use crate::tiling::GeoBounds;
use anyhow::{anyhow, bail, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;
const EARTH_MEAN_RADIUS_M: f64 = 6_371_008.8;

/// Attribute name fallbacks for the common French cadastral schemas
/// (PARCELLAIRE-EXPRESS / PCI, BD PARCELLAIRE, generic GIS exports).
const F_IDU: &[&str] = &["IDU", "idu", "ID_PARCEL", "PARCEL_ID", "IDPARCEL"];
const F_NUMERO: &[&str] = &["NUMERO", "numero", "NUM", "NUM_PARCEL", "PARCEL_NUM"];
const F_SECTION: &[&str] = &["SECTION", "section", "SEC", "PREFIXE"];
const F_FEUILLE: &[&str] = &["FEUILLE", "feuille", "FEUILLE_CAD", "SHEET"];
const F_CODE_DEP: &[&str] = &["CODE_DEP", "code_dep", "DEP", "DEPARTEMENT", "INSEE_DEP"];
const F_CODE_COM: &[&str] = &["CODE_COM", "code_com", "COM", "COMMUNE", "INSEE_COM"];
const F_NOM_COM: &[&str] = &[
    "NOM_COM",
    "nom_com",
    "COMMUNE",
    "NOM_COMMUNE",
    "LIBELLE",
    "NOM",
];

/// Configuration for [`build_cadastre`].
#[derive(Debug, Clone)]
pub struct CadastreConfig {
    /// Input parcel files (`PARCELLE.SHP`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`) or directories.
    pub inputs: Vec<PathBuf>,
    /// Output `.sqlite` / `.mbtiles` file (Sqlite format) or directory (Dir format).
    pub output: PathBuf,
    pub output_format: OutputFormat,
    /// Generate the MVT tileset (default: true).
    pub build_tiles: bool,
    /// Optional geographic clip box `(west, south, east, north)` in EPSG:4326 degrees.
    pub bbox: Option<GeoBounds>,
    /// Minimum MVT zoom level (default: 0).
    pub min_zoom: u8,
    /// Maximum MVT zoom level (default: 14).
    pub max_zoom: u8,
    /// MVT geometry simplification factor (default: 1.0, in tile coordinate units).
    pub simplification: f64,
    /// Maximum encoded MVT tile size in bytes (default: 2_000_000).
    pub max_tile_size: u32,
    /// Gzip-compress MVT tiles (default: true; viewers/deployments should send `Content-Encoding`).
    pub gzip: bool,
    /// Reserved for symmetry with the other pipelines (GDAL does its own internal threading).
    pub workers: Option<usize>,
    /// Optional BDTOPO `adresse_ban.parquet` for ADRESSE-PREMIUM parcel address enrichment.
    pub adresses_ban: Option<PathBuf>,
    /// Optional ADRESSE-PREMIUM extract root directory (reads `A_ADR-PARC` link tables).
    pub adresse_premium_root: Option<PathBuf>,
}

impl Default for CadastreConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./cadastre.sqlite"),
            output_format: OutputFormat::Sqlite,
            build_tiles: true,
            bbox: None,
            min_zoom: 12,
            max_zoom: 14,
            simplification: 1.0,
            max_tile_size: 2_000_000,
            gzip: true,
            workers: None,
            adresses_ban: None,
            adresse_premium_root: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CadastreStats {
    pub files_read: usize,
    pub parcelles: u64,
    pub tiles_written: u64,
    pub tile_bytes: u64,
    pub bounds: GeoBounds,
    pub database_path: PathBuf,
    pub tiles_path: Option<PathBuf>,
    pub tiles_error: Option<String>,
    pub elapsed_secs: f64,
}

/// One resolved cadastral field (source column name + its index in the layer definition).
#[derive(Debug, Clone, Default)]
struct FieldSet {
    idu: Option<String>,
    numero: Option<String>,
    section: Option<String>,
    feuille: Option<String>,
    code_dep: Option<String>,
    code_com: Option<String>,
    nom_com: Option<String>,
}

impl FieldSet {
    fn resolve(defn: sys::OGRFeatureDefnH) -> Self {
        Self {
            idu: field_name(defn, F_IDU),
            numero: field_name(defn, F_NUMERO),
            section: field_name(defn, F_SECTION),
            feuille: field_name(defn, F_FEUILLE),
            code_dep: field_name(defn, F_CODE_DEP),
            code_com: field_name(defn, F_CODE_COM),
            nom_com: field_name(defn, F_NOM_COM),
        }
    }
}

fn resolve_field_indices(defn: sys::OGRFeatureDefnH, fields: &FieldSet) -> [i32; 7] {
    let idx = |name: &Option<String>| -> i32 {
        name.as_deref()
            .and_then(|n| field_index_by_name(defn, n))
            .unwrap_or(-1)
    };
    [
        idx(&fields.idu),
        idx(&fields.numero),
        idx(&fields.section),
        idx(&fields.feuille),
        idx(&fields.code_dep),
        idx(&fields.code_com),
        idx(&fields.nom_com),
    ]
}

fn field_index_by_name(defn: sys::OGRFeatureDefnH, name: &str) -> Option<i32> {
    unsafe {
        let count = sys::OGR_FD_GetFieldCount(defn);
        for i in 0..count {
            let fd = sys::OGR_FD_GetFieldDefn(defn, i);
            if fd.is_null() {
                continue;
            }
            let p = sys::OGR_Fld_GetNameRef(fd);
            if p.is_null() {
                continue;
            }
            let n = CStr::from_ptr(p).to_string_lossy();
            if n.eq_ignore_ascii_case(name) {
                return Some(i);
            }
        }
    }
    None
}

fn field_name(defn: sys::OGRFeatureDefnH, aliases: &[&str]) -> Option<String> {
    for alias in aliases {
        if let Some(idx) = field_index_by_name(defn, alias) {
            unsafe {
                let fd = sys::OGR_FD_GetFieldDefn(defn, idx);
                if fd.is_null() {
                    continue;
                }
                let p = sys::OGR_Fld_GetNameRef(fd);
                if !p.is_null() {
                    return Some(CStr::from_ptr(p).to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn open_vector(path: &Path) -> Result<sys::GDALDatasetH> {
    ensure_gdal_registered();
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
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
        bail!("GDALOpenEx failed on '{}'", path.display());
    }
    Ok(ds)
}

/// Pick the parcel layer: first layer whose name contains `parcelle`, else layer 0.
fn pick_layer(ds: sys::GDALDatasetH, path: &Path) -> Option<sys::OGRLayerH> {
    unsafe {
        let n = sys::GDALDatasetGetLayerCount(ds);
        if n <= 0 {
            return None;
        }
        let mut fallback: sys::OGRLayerH = ptr::null_mut();
        for i in 0..n {
            let layer = sys::GDALDatasetGetLayer(ds, i);
            if layer.is_null() {
                continue;
            }
            if fallback.is_null() {
                fallback = layer;
            }
            let name_ptr = sys::OGR_L_GetName(layer);
            if !name_ptr.is_null() {
                let name = CStr::from_ptr(name_ptr)
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if name.contains("parcelle") {
                    return Some(layer);
                }
            }
        }
        log::debug!(
            "No layer named '*parcelle*' in '{}', using the first layer",
            path.display()
        );
        Some(fallback)
    }
}

fn geodetic_to_wgs84(
    layer: sys::OGRLayerH,
) -> (
    sys::OGRCoordinateTransformationH,
    sys::OGRCoordinateTransformationH,
) {
    unsafe {
        let layer_srs = sys::OGR_L_GetSpatialRef(layer);
        if layer_srs.is_null() {
            return (ptr::null_mut(), ptr::null_mut());
        }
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
        let (to_layer, to_wgs84) = if sys::OSRIsSame(lclone, wgs84) == 0 {
            (
                sys::OCTNewCoordinateTransformation(wgs84, lclone),
                sys::OCTNewCoordinateTransformation(lclone, wgs84),
            )
        } else {
            (ptr::null_mut(), ptr::null_mut())
        };
        sys::OSRDestroySpatialReference(lclone);
        sys::OSRDestroySpatialReference(wgs84);
        (to_layer, to_wgs84)
    }
}

fn transform_bounds_to_layer(
    to_layer: sys::OGRCoordinateTransformationH,
    b: &GeoBounds,
) -> Option<(f64, f64, f64, f64)> {
    if to_layer.is_null() {
        return Some((b.west, b.south, b.east, b.north));
    }
    let mut xs = [b.west, b.east, b.west, b.east];
    let mut ys = [b.south, b.south, b.north, b.north];
    let mut zs = [0.0_f64; 4];
    unsafe {
        if sys::OCTTransform(
            to_layer,
            4,
            xs.as_mut_ptr(),
            ys.as_mut_ptr(),
            zs.as_mut_ptr(),
        ) == 0
        {
            return None;
        }
    }
    let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some((min_x, min_y, max_x, max_y))
}

unsafe fn opt_string(feat: sys::OGRFeatureH, idx: i32) -> String {
    if idx < 0 || sys::OGR_F_IsFieldSetAndNotNull(feat, idx) == 0 {
        return String::new();
    }
    let p = sys::OGR_F_GetFieldAsString(feat, idx);
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().trim().to_string()
    }
}

unsafe fn spherical_ring_area(ring: sys::OGRGeometryH) -> f64 {
    let n = sys::OGR_G_GetPointCount(ring);
    if n < 3 {
        return 0.0;
    }
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(n as usize);
    for i in 0..n {
        let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
        sys::OGR_G_GetPoint(ring, i, &mut x, &mut y, &mut z);
        if pts
            .last()
            .is_some_and(|&(lx, ly)| (lx - x).abs() < 1e-12 && (ly - y).abs() < 1e-12)
        {
            continue;
        }
        pts.push((x, y));
    }
    if pts.len() < 3 {
        return 0.0;
    }
    if let (Some(&first), Some(&last)) = (pts.first(), pts.last()) {
        if (first.0 - last.0).abs() < 1e-12 && (first.1 - last.1).abs() < 1e-12 {
            pts.pop();
        }
    }
    let mut sum = 0.0;
    for i in 0..pts.len() {
        let (lon1, lat1) = pts[i];
        let (lon2, lat2) = pts[(i + 1) % pts.len()];
        let dlon = (lon2 - lon1).to_radians();
        sum += dlon * (lat1.to_radians().sin() + lat2.to_radians().sin());
    }
    (sum * EARTH_MEAN_RADIUS_M * EARTH_MEAN_RADIUS_M * 0.5).abs()
}

unsafe fn spherical_area(geom: sys::OGRGeometryH) -> f64 {
    let base = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match base {
        3 => {
            let n_rings = sys::OGR_G_GetGeometryCount(geom);
            if n_rings <= 0 {
                return 0.0;
            }
            let mut area = 0.0;
            for r in 0..n_rings {
                let ring = sys::OGR_G_GetGeometryRef(geom, r);
                if ring.is_null() {
                    continue;
                }
                let a = spherical_ring_area(ring);
                if r == 0 {
                    area += a;
                } else {
                    area -= a;
                }
            }
            area.max(0.0)
        }
        6 | 7 => {
            let n = sys::OGR_G_GetGeometryCount(geom);
            let mut area = 0.0;
            for i in 0..n {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    area += spherical_area(sub);
                }
            }
            area
        }
        _ => 0.0,
    }
}

fn make_label(f: &[String; 7]) -> String {
    // f = [idu, numero, section, feuille, code_dep, code_com, nom_com]
    let (idu, numero, section, feuille, code_dep, code_com, nom_com) =
        (&f[0], &f[1], &f[2], &f[3], &f[4], &f[5], &f[6]);
    let mut parts: Vec<String> = Vec::new();
    let commune = if !nom_com.is_empty() {
        nom_com.clone()
    } else if !code_com.is_empty() {
        format!("Commune {code_com}")
    } else {
        String::new()
    };
    if !commune.is_empty() {
        let mut c = commune;
        if !code_dep.is_empty() {
            c.push_str(&format!(" ({code_dep})"));
        }
        parts.push(c);
    } else if !code_dep.is_empty() {
        parts.push(format!("Dép. {code_dep}"));
    }
    let mut lot = String::new();
    if !section.is_empty() {
        lot.push_str("section ");
        lot.push_str(section);
    }
    if !numero.is_empty() {
        if !lot.is_empty() {
            lot.push(' ');
        }
        lot.push_str("n° ");
        lot.push_str(numero);
    }
    if !feuille.is_empty() {
        if !lot.is_empty() {
            lot.push(' ');
        }
        lot.push_str("feuille ");
        lot.push_str(feuille);
    }
    if !lot.is_empty() {
        parts.push(lot);
    }
    if !idu.is_empty() {
        parts.push(idu.clone());
    }
    parts.join(" · ")
}

fn is_polygon_geom(geom: sys::OGRGeometryH) -> bool {
    let base = unsafe { (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff };
    matches!(base, 3 | 6 | 7)
}

struct OpenedInput {
    path: PathBuf,
    ds: sys::GDALDatasetH,
    layer: sys::OGRLayerH,
    fields: FieldSet,
    to_layer: sys::OGRCoordinateTransformationH,
    to_wgs84: sys::OGRCoordinateTransformationH,
}

impl Drop for OpenedInput {
    fn drop(&mut self) {
        unsafe {
            if !self.to_layer.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_layer);
            }
            if !self.to_wgs84.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_wgs84);
            }
            if !self.ds.is_null() {
                sys::GDALClose(self.ds);
            }
        }
    }
}

impl OpenedInput {
    fn open(path: &Path) -> Result<Self> {
        let ds = open_vector(path)?;
        let Some(layer) = pick_layer(ds, path) else {
            unsafe { sys::GDALClose(ds) };
            bail!("No vector layer found in '{}'", path.display());
        };
        let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
        let fields = FieldSet::resolve(defn);
        let (to_layer, to_wgs84) = geodetic_to_wgs84(layer);
        Ok(Self {
            path: path.to_path_buf(),
            ds,
            layer,
            fields,
            to_layer,
            to_wgs84,
        })
    }
}

fn collect_cadastre_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = Vec::new();
    for input in inputs {
        if !input.exists() {
            bail!("Input path '{}' does not exist", input.display());
        }
        if input.is_file() {
            files.push(input.clone());
            continue;
        }
        let mut found: Vec<PathBuf> = Vec::new();
        collect_parcel_files_recursive(input, &mut found)?;
        if found.is_empty() {
            // Fallback: any supported vector file in the directory.
            collect_vector_recursive(input, &mut found)?;
        }
        files.extend(found);
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        bail!(
            "No cadastral vector file (.shp/.gpkg/.fgb/.geojson/.parquet) found in {:?}",
            inputs
        );
    }
    Ok(files)
}

fn is_vector_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "shp" | "gpkg" | "fgb" | "geojson" | "json" | "parquet"
            )
        })
}

fn collect_parcel_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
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
            collect_parcel_files_recursive(&p, out)?;
        } else if is_vector_ext(&p) {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.contains("parcelle") || name.contains("parcel") {
                out.push(p);
            }
        }
    }
    Ok(())
}

fn collect_vector_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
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
            collect_vector_recursive(&p, out)?;
        } else if is_vector_ext(&p) {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Do not accidentally ingest commune/bornage/service tables.
            if !name.contains("commune")
                && !name.contains("borne")
                && !name.contains("lien")
                && !name.contains("link")
                && !name.contains("orographique")
                && !name.contains("lineaire")
            {
                out.push(p);
            }
        }
    }
    Ok(())
}

/// MVT attribute order: must match the column order written to the FlatGeobuf boundary layer.
const CADASTRE_FIELDS: [&str; 7] = [
    "idu", "numero", "section", "feuille", "code_dep", "code_com", "nom_com",
];

/// Recursively collect every polygon ring (exterior + interior) from a polygon/multipolygon.
unsafe fn collect_polygon_rings(geom: sys::OGRGeometryH, out: &mut Vec<sys::OGRGeometryH>) {
    let base = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    match base {
        3 => {
            let n = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n {
                let ring = sys::OGR_G_GetGeometryRef(geom, i);
                if !ring.is_null() {
                    out.push(ring);
                }
            }
        }
        6 | 7 => {
            let n = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    collect_polygon_rings(sub, out);
                }
            }
        }
        _ => {}
    }
}

struct TileOutput {
    /// Final tile destination (MBTiles file or static directory) before DB creation.
    path: PathBuf,
}

struct DeptParcel {
    id: u64,
    rings_merc: Vec<Vec<[f64; 2]>>,
    min_mx: f64,
    min_my: f64,
    max_mx: f64,
    max_my: f64,
    attrs: [String; 7],
}

/// Read all valid parcels from a single input shapefile/layer into normalized WebMercator rings.
fn read_dept_parcels(
    input: &OpenedInput,
    cfg: &CadastreConfig,
    next_id: &mut u64,
) -> Result<Vec<DeptParcel>> {
    let src_layer = input.layer;
    let src_defn = unsafe { sys::OGR_L_GetLayerDefn(src_layer) };
    let idx = resolve_field_indices(src_defn, &input.fields);
    let spatial = cfg
        .bbox
        .and_then(|b| transform_bounds_to_layer(input.to_layer, &b));
    unsafe {
        if let Some((w, s, e, n)) = spatial {
            sys::OGR_L_SetSpatialFilterRect(src_layer, w, s, e, n);
        } else {
            sys::OGR_L_SetSpatialFilter(src_layer, ptr::null_mut());
        }
        sys::OGR_L_ResetReading(src_layer);
    }

    let mut parcels = Vec::new();
    let mut rings: Vec<sys::OGRGeometryH> = Vec::with_capacity(2);
    loop {
        let feat = unsafe { sys::OGR_L_GetNextFeature(src_layer) };
        if feat.is_null() {
            break;
        }
        let geom = unsafe { sys::OGR_F_GetGeometryRef(feat) };
        if geom.is_null() || !is_polygon_geom(geom) {
            unsafe { sys::OGR_F_Destroy(feat) };
            continue;
        }
        let clone = unsafe { sys::OGR_G_Clone(geom) };
        if clone.is_null() {
            unsafe { sys::OGR_F_Destroy(feat) };
            continue;
        }
        if !input.to_wgs84.is_null() {
            unsafe {
                sys::OGR_G_Transform(clone, input.to_wgs84);
            }
        }

        let mut env = sys::OGREnvelope {
            MinX: 0.0,
            MaxX: 0.0,
            MinY: 0.0,
            MaxY: 0.0,
        };
        unsafe { sys::OGR_G_GetEnvelope(clone, &mut env) };
        let outside = !(env.MaxX > env.MinX && env.MaxY > env.MinY)
            || cfg.bbox.is_some_and(|b| {
                env.MaxX < b.west || env.MinX > b.east || env.MaxY < b.south || env.MinY > b.north
            });
        if outside {
            unsafe {
                sys::OGR_G_DestroyGeometry(clone);
                sys::OGR_F_Destroy(feat);
            }
            continue;
        }

        rings.clear();
        unsafe { collect_polygon_rings(clone, &mut rings) };
        let mut rings_merc = Vec::with_capacity(rings.len());
        let (mut min_mx, mut max_mx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_my, mut max_my) = (f64::INFINITY, f64::NEG_INFINITY);
        for &ring in &rings {
            let n_pts = unsafe { sys::OGR_G_GetPointCount(ring) };
            if n_pts < 2 {
                continue;
            }
            let mut pts = Vec::with_capacity(n_pts as usize);
            for k in 0..n_pts {
                let (mut lon, mut lat, mut _z) = (0.0_f64, 0.0_f64, 0.0_f64);
                unsafe { sys::OGR_G_GetPoint(ring, k, &mut lon, &mut lat, &mut _z) };
                let mx = lon_to_merc_x(lon);
                let my = lat_to_merc_y(lat);
                min_mx = min_mx.min(mx);
                max_mx = max_mx.max(mx);
                min_my = min_my.min(my);
                max_my = max_my.max(my);
                pts.push([mx, my]);
            }
            if pts.len() >= 2 {
                rings_merc.push(pts);
            }
        }
        unsafe {
            sys::OGR_G_DestroyGeometry(clone);
        }
        if rings_merc.is_empty() {
            unsafe { sys::OGR_F_Destroy(feat) };
            continue;
        }

        let attrs = [
            unsafe { opt_string(feat, idx[0]) },
            unsafe { opt_string(feat, idx[1]) },
            unsafe { opt_string(feat, idx[2]) },
            unsafe { opt_string(feat, idx[3]) },
            unsafe { opt_string(feat, idx[4]) },
            unsafe { opt_string(feat, idx[5]) },
            unsafe { opt_string(feat, idx[6]) },
        ];
        unsafe { sys::OGR_F_Destroy(feat) };

        *next_id += 1;
        parcels.push(DeptParcel {
            id: *next_id,
            rings_merc,
            min_mx,
            min_my,
            max_mx,
            max_my,
            attrs,
        });
    }
    Ok(parcels)
}

/// Encode all MVT tiles at zoom `z` for one department in parallel using `rayon`.
fn encode_dept_zoom_tiles(
    parcels: &[DeptParcel],
    z: u8,
    simplification: f64,
    max_tile_size: u32,
) -> Vec<((u32, u32), Vec<u8>)> {
    let mut tile_index: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, p) in parcels.iter().enumerate() {
        let (x0, y0, x1, y1) = merc_bounds_to_tile_range(z, p.min_mx, p.min_my, p.max_mx, p.max_my);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                tile_index.entry((tx, ty)).or_default().push(idx);
            }
        }
    }

    let entries: Vec<((u32, u32), Vec<usize>)> = tile_index.into_iter().collect();
    let max_uncompressed = (max_tile_size as usize).saturating_mul(2).max(65_536);

    entries
        .into_par_iter()
        .filter_map(|((tx, ty), indices)| {
            let mut enc = MvtLayerEncoder::new("parcelles");
            for &idx in &indices {
                if enc.approx_bytes() >= max_uncompressed {
                    break;
                }
                let p = &parcels[idx];
                let lines = clip_rings_to_tile(&p.rings_merc, z, tx, ty, simplification);
                if lines.is_empty() {
                    continue;
                }
                let attrs = [
                    (CADASTRE_FIELDS[0], p.attrs[0].as_str()),
                    (CADASTRE_FIELDS[1], p.attrs[1].as_str()),
                    (CADASTRE_FIELDS[2], p.attrs[2].as_str()),
                    (CADASTRE_FIELDS[3], p.attrs[3].as_str()),
                    (CADASTRE_FIELDS[4], p.attrs[4].as_str()),
                    (CADASTRE_FIELDS[5], p.attrs[5].as_str()),
                    (CADASTRE_FIELDS[6], p.attrs[6].as_str()),
                ];
                enc.add_multilinestring(p.id, &lines, &attrs);
            }
            let raw = enc.finish_tile();
            if raw.is_empty() {
                None
            } else {
                Some(((tx, ty), raw))
            }
        })
        .collect()
}

/// Merge an existing tile (when two departments share a border tile) or compress directly.
fn finalize_tile_payload(existing: Option<Vec<u8>>, new_raw: &[u8], gzip: bool) -> Result<Vec<u8>> {
    let combined = match existing {
        Some(prev) => {
            let mut base = if gzip { gzip_decompress(&prev)? } else { prev };
            base.extend_from_slice(new_raw);
            base
        }
        None => new_raw.to_vec(),
    };
    if gzip {
        gzip_compress(&combined, DEFAULT_GZIP_LEVEL)
    } else {
        Ok(combined)
    }
}

fn generate_mvt_tiles(
    cfg: &CadastreConfig,
    inputs: &[OpenedInput],
) -> Result<(TileOutput, u64, u64)> {
    let started = Instant::now();
    let (dest, is_sqlite) = match cfg.output_format {
        OutputFormat::Sqlite => {
            let p = PathBuf::from(format!("{}.tiles.tmp.mbtiles", cfg.output.display()));
            if p.exists() {
                std::fs::remove_file(&p)?;
            }
            (p, true)
        }
        OutputFormat::Dir => {
            let p = cfg.output.join(".tiles.tmp");
            if p.exists() {
                std::fs::remove_dir_all(&p)?;
            }
            (p, false)
        }
    };
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut conn = if is_sqlite {
        let c = Connection::open(&dest)
            .with_context(|| format!("Failed to open temporary MVT SQLite '{}'", dest.display()))?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA page_size = 16384;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS metadata (name TEXT, value TEXT);
             CREATE TABLE IF NOT EXISTS tiles (
                 zoom_level INTEGER,
                 tile_column INTEGER,
                 tile_row INTEGER,
                 tile_data BLOB
             );
             CREATE UNIQUE INDEX IF NOT EXISTS tile_index
                 ON tiles (zoom_level, tile_column, tile_row);",
        )?;
        Some(c)
    } else {
        std::fs::create_dir_all(&dest)?;
        None
    };

    let pool = cfg
        .workers
        .filter(|&w| w > 0)
        .map(|w| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(w)
                .build()
                .context("Failed to build MVT rayon thread pool")
        })
        .transpose()?;

    eprintln!(
        "  cadastre: native Rust MVT pipeline (z={}..={}, {} input file(s))...",
        cfg.min_zoom,
        cfg.max_zoom,
        inputs.len()
    );

    let mut seen_tiles: HashSet<(u8, u32, u32)> = HashSet::new();
    let mut next_id: u64 = 0;

    for (file_idx, input) in inputs.iter().enumerate() {
        let file_t0 = Instant::now();
        let parcels = read_dept_parcels(input, cfg, &mut next_id)?;
        if parcels.is_empty() {
            eprintln!(
                "  cadastre: MVT [{}/{}] '{}' -> 0 parcels in bounds (skipped)",
                file_idx + 1,
                inputs.len(),
                input.path.display()
            );
            continue;
        }

        let mut file_tiles = 0u64;
        for z in cfg.min_zoom..=cfg.max_zoom {
            let encoded = match pool.as_ref() {
                Some(p) => p.install(|| {
                    encode_dept_zoom_tiles(&parcels, z, cfg.simplification, cfg.max_tile_size)
                }),
                None => encode_dept_zoom_tiles(&parcels, z, cfg.simplification, cfg.max_tile_size),
            };
            if encoded.is_empty() {
                continue;
            }

            // Partition into fresh tiles (compress in parallel) and border tiles (merge sequentially).
            let mut fresh = Vec::new();
            let mut border = Vec::new();
            for (coord, raw) in encoded {
                if seen_tiles.contains(&(z, coord.0, coord.1)) {
                    border.push((coord, raw));
                } else {
                    fresh.push((coord, raw));
                }
            }

            let gzip = cfg.gzip;
            let compressed_fresh: Vec<((u32, u32), Vec<u8>)> = match pool.as_ref() {
                Some(p) => p.install(|| {
                    fresh
                        .into_par_iter()
                        .filter_map(|(coord, raw)| {
                            finalize_tile_payload(None, &raw, gzip)
                                .ok()
                                .filter(|b| b.len() <= cfg.max_tile_size as usize)
                                .map(|b| (coord, b))
                        })
                        .collect()
                }),
                None => fresh
                    .into_par_iter()
                    .filter_map(|(coord, raw)| {
                        finalize_tile_payload(None, &raw, gzip)
                            .ok()
                            .filter(|b| b.len() <= cfg.max_tile_size as usize)
                            .map(|b| (coord, b))
                    })
                    .collect(),
            };

            let tms_max = (1u32 << z) - 1;
            if let Some(ref mut c) = conn {
                let tx = c.unchecked_transaction()?;
                {
                    let mut ins = tx.prepare_cached(
                        "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?;
                    for ((tx_c, ty_c), data) in &compressed_fresh {
                        let tms_y = tms_max - *ty_c;
                        ins.execute(params![z as i64, *tx_c as i64, tms_y as i64, data])?;
                        seen_tiles.insert((z, *tx_c, *ty_c));
                        file_tiles += 1;
                    }
                    if !border.is_empty() {
                        let mut sel = tx.prepare_cached(
                            "SELECT tile_data FROM tiles
                             WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                        )?;
                        for ((tx_c, ty_c), raw) in border {
                            let tms_y = tms_max - ty_c;
                            let prev: Option<Vec<u8>> = sel
                                .query_row(params![z as i64, tx_c as i64, tms_y as i64], |r| {
                                    r.get(0)
                                })
                                .ok();
                            if let Ok(merged) = finalize_tile_payload(prev, &raw, gzip) {
                                if merged.len() <= cfg.max_tile_size as usize {
                                    ins.execute(params![
                                        z as i64,
                                        tx_c as i64,
                                        tms_y as i64,
                                        &merged
                                    ])?;
                                    file_tiles += 1;
                                }
                            }
                        }
                    }
                }
                tx.commit()?;
            } else {
                for ((tx_c, ty_c), data) in compressed_fresh {
                    let tile_path = dest
                        .join(z.to_string())
                        .join(tx_c.to_string())
                        .join(format!("{ty_c}.pbf"));
                    if let Some(p) = tile_path.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::write(&tile_path, &data)?;
                    seen_tiles.insert((z, tx_c, ty_c));
                    file_tiles += 1;
                }
                for ((tx_c, ty_c), raw) in border {
                    let tile_path = dest
                        .join(z.to_string())
                        .join(tx_c.to_string())
                        .join(format!("{ty_c}.pbf"));
                    let prev = std::fs::read(&tile_path).ok();
                    if let Ok(merged) = finalize_tile_payload(prev, &raw, gzip) {
                        if merged.len() <= cfg.max_tile_size as usize {
                            std::fs::write(&tile_path, &merged)?;
                            file_tiles += 1;
                        }
                    }
                }
            }
        }

        eprintln!(
            "  cadastre: MVT [{}/{}] '{}' -> {} parcels, {} tiles in {:.1} s ({} total unique tiles, elapsed {:.1} s)",
            file_idx + 1,
            inputs.len(),
            input.path.display(),
            parcels.len(),
            file_tiles,
            file_t0.elapsed().as_secs_f64(),
            seen_tiles.len(),
            started.elapsed().as_secs_f64()
        );
    }

    if let Some(c) = conn {
        let _ = c.execute_batch("PRAGMA journal_mode=DELETE;");
    }

    let (count, bytes) = count_tiles(&dest)?;
    Ok((TileOutput { path: dest }, count, bytes))
}

fn count_tiles(dest: &Path) -> Result<(u64, u64)> {
    if dest.is_file() {
        let conn = Connection::open_with_flags(
            dest,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get(0))
            .unwrap_or(0);
        let bytes: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(length(tile_data)), 0) FROM tiles",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok((count.max(0) as u64, bytes.max(0) as u64))
    } else {
        let mut count = 0u64;
        let mut bytes = 0u64;
        fn walk(dir: &Path, count: &mut u64, bytes: &mut u64) -> Result<()> {
            for entry in std::fs::read_dir(dir)? {
                let p = entry?.path();
                if p.is_dir() {
                    walk(&p, count, bytes)?;
                } else if p.extension().and_then(|e| e.to_str()) == Some("pbf") {
                    *count += 1;
                    *bytes += std::fs::metadata(&p)?.len();
                }
            }
            Ok(())
        }
        walk(dest, &mut count, &mut bytes)?;
        Ok((count, bytes))
    }
}

fn create_cadastre_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -262144;
         CREATE TABLE IF NOT EXISTS metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE UNIQUE INDEX IF NOT EXISTS metadata_name_idx ON metadata(name);
         CREATE TABLE IF NOT EXISTS tiles (
             zoom_level INTEGER NOT NULL,
             tile_column INTEGER NOT NULL,
             tile_row INTEGER NOT NULL,
             tile_data BLOB NOT NULL
         );
         CREATE UNIQUE INDEX IF NOT EXISTS tile_index
             ON tiles (zoom_level, tile_column, tile_row);
         CREATE TABLE IF NOT EXISTS parcelles (
             id INTEGER PRIMARY KEY,
             idu TEXT NOT NULL,
             label TEXT NOT NULL,
             numero TEXT NOT NULL DEFAULT '',
             section TEXT NOT NULL DEFAULT '',
             feuille TEXT NOT NULL DEFAULT '',
             code_dep TEXT NOT NULL DEFAULT '',
             code_com TEXT NOT NULL DEFAULT '',
             nom_com TEXT NOT NULL DEFAULT '',
             address TEXT NOT NULL DEFAULT '',
             lon REAL NOT NULL,
             lat REAL NOT NULL,
             area_m2 REAL NOT NULL DEFAULT 0,
             min_lon REAL NOT NULL,
             max_lon REAL NOT NULL,
             min_lat REAL NOT NULL,
             max_lat REAL NOT NULL,
             wkb BLOB NOT NULL
         );
          CREATE VIRTUAL TABLE IF NOT EXISTS parcelles_trgm USING fts5(idu, content='', tokenize='trigram');
     ", 
    )?;
    Ok(())
}

fn create_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS parcelles_idu_idx ON parcelles(idu);
         CREATE INDEX IF NOT EXISTS parcelles_idu_upper_idx ON parcelles(upper(idu));
         CREATE VIRTUAL TABLE IF NOT EXISTS parcelles_fts USING fts5(
             label, idu, numero, section, feuille, code_dep, code_com, nom_com, address,
             content='parcelles', content_rowid='id',
             tokenize='unicode61 remove_diacritics 2'
         );
         INSERT INTO parcelles_fts(parcelles_fts) VALUES('rebuild');
         INSERT INTO parcelles_fts(parcelles_fts) VALUES('optimize');
         CREATE VIRTUAL TABLE IF NOT EXISTS parcelles_rtree
             USING rtree(id, min_lon, max_lon, min_lat, max_lat);
         DELETE FROM parcelles_rtree;
         INSERT INTO parcelles_rtree
             SELECT id, min_lon, max_lon, min_lat, max_lat FROM parcelles;",
    )?;
    Ok(())
}

fn collect_adr_parc_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_adr_parc_files(&path, out)?;
        } else {
            let up = path.to_string_lossy().to_ascii_uppercase();
            if (up.contains("A_ADR-PARC") || up.contains("LIEN_ADRESSE-PARCELLE"))
                && matches!(
                    path.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .as_deref(),
                    Some("shp" | "gpkg" | "parquet" | "fgb")
                )
            {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn find_field_ci(defn: sys::OGRFeatureDefnH, candidates: &[&str]) -> i32 {
    let count = unsafe { sys::OGR_FD_GetFieldCount(defn) };
    for &cand in candidates {
        for i in 0..count {
            let fdefn = unsafe { sys::OGR_FD_GetFieldDefn(defn, i) };
            if fdefn.is_null() {
                continue;
            }
            let raw = unsafe { sys::OGR_Fld_GetNameRef(fdefn) };
            if raw.is_null() {
                continue;
            }
            let name = unsafe { CStr::from_ptr(raw) }.to_string_lossy();
            if name.eq_ignore_ascii_case(cand) {
                return i;
            }
        }
    }
    -1
}

/// Load `IDU -> formatted address` from BDTOPO `adresse_ban` and ADRESSE-PREMIUM `A_ADR-PARC` tables via OGR.
fn load_parcel_addresses_from_premium(
    adresses_ban: &Path,
    premium_root: &Path,
) -> Result<std::collections::HashMap<String, String>> {
    ensure_gdal_registered();
    let mut adr_by_id: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let ban_c = CString::new(
        adresses_ban
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", adresses_ban.display()))?,
    )?;
    let ban_ds = unsafe {
        sys::GDALOpenEx(
            ban_c.as_ptr(),
            GDAL_OF_VECTOR | GDAL_OF_READONLY,
            ptr::null(),
            ptr::null(),
            ptr::null(),
        )
    };
    if ban_ds.is_null() {
        bail!(
            "Failed to open ADRESSE BAN vector '{}'",
            adresses_ban.display()
        );
    }
    let mut idu_addrs: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let ban_layer = unsafe { sys::GDALDatasetGetLayer(ban_ds, 0) };
    if !ban_layer.is_null() {
        let defn = unsafe { sys::OGR_L_GetLayerDefn(ban_layer) };
        let i_id = find_field_ci(defn, &["cleabs", "id", "identifiant_adresse", "id_adr"]);
        let i_num = find_field_ci(defn, &["numero", "housenumber"]);
        let i_rep = find_field_ci(defn, &["rep", "suffix", "suffixe"]);
        let i_voie = find_field_ci(defn, &["nom_voie", "voie", "street"]);
        let i_cp = find_field_ci(defn, &["code_postal", "postcode"]);
        let i_com = find_field_ci(defn, &["nom_commune", "nom_com", "city"]);
        let i_lbl = find_field_ci(defn, &["label", "adresse"]);
        let i_parcs = find_field_ci(defn, &["parcelles_cadastrales", "idu", "parcelle"]);
        unsafe { sys::OGR_L_ResetReading(ban_layer) };
        loop {
            let feat = unsafe { sys::OGR_L_GetNextFeature(ban_layer) };
            if feat.is_null() {
                break;
            }
            let id = unsafe { opt_string(feat, i_id) };
            let parcs = unsafe { opt_string(feat, i_parcs) };
            if !id.is_empty() || !parcs.is_empty() {
                let lbl = unsafe { opt_string(feat, i_lbl) };
                let formatted = if !lbl.is_empty() {
                    lbl
                } else {
                    let num = unsafe { opt_string(feat, i_num) };
                    let rep = unsafe { opt_string(feat, i_rep) };
                    let voie = unsafe { opt_string(feat, i_voie) };
                    let cp = unsafe { opt_string(feat, i_cp) };
                    let com = unsafe { opt_string(feat, i_com) };
                    let mut parts = Vec::new();
                    let street = if !num.is_empty() && num != "99999" {
                        format!("{num}{rep} {voie}").trim().to_string()
                    } else {
                        voie
                    };
                    if !street.is_empty() {
                        parts.push(street);
                    }
                    let city = format!("{cp} {com}").trim().to_string();
                    if !city.is_empty() {
                        parts.push(city);
                    }
                    parts.join(", ")
                };
                if !formatted.is_empty() {
                    if !parcs.is_empty() {
                        for idu in parcs
                            .split(|c: char| c == ',' || c == ';' || c == '|' || c.is_whitespace())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let list = idu_addrs.entry(idu.to_string()).or_default();
                            if !list.contains(&formatted) {
                                list.push(formatted.clone());
                            }
                        }
                    }
                    if !id.is_empty() {
                        adr_by_id.insert(id, formatted);
                    }
                }
            }
            unsafe { sys::OGR_F_Destroy(feat) };
        }
    }
    unsafe { sys::GDALClose(ban_ds) };

    let mut link_files = Vec::new();
    collect_adr_parc_files(premium_root, &mut link_files)?;
    link_files.sort();
    for path in &link_files {
        let Some(p_str) = path.to_str() else {
            continue;
        };
        let Ok(c_path) = CString::new(p_str) else {
            continue;
        };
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
            continue;
        }
        let layer = unsafe { sys::GDALDatasetGetLayer(ds, 0) };
        if !layer.is_null() {
            let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
            let i_adr = find_field_ci(defn, &["id_adr", "cleabs_adr"]);
            let i_idu = find_field_ci(defn, &["idu", "id_parc", "parcelle"]);
            unsafe { sys::OGR_L_ResetReading(layer) };
            loop {
                let feat = unsafe { sys::OGR_L_GetNextFeature(layer) };
                if feat.is_null() {
                    break;
                }
                let id_adr = unsafe { opt_string(feat, i_adr) };
                let idu = unsafe { opt_string(feat, i_idu) };
                if !idu.is_empty() {
                    if let Some(addr) = adr_by_id.get(&id_adr) {
                        let list = idu_addrs.entry(idu).or_default();
                        if !list.contains(addr) {
                            list.push(addr.clone());
                        }
                    }
                }
                unsafe { sys::OGR_F_Destroy(feat) };
            }
        }
        unsafe { sys::GDALClose(ds) };
    }

    let out = idu_addrs
        .into_iter()
        .map(|(idu, addrs)| {
            let summary = if addrs.len() > 1 {
                format!("{} (+{})", addrs[0], addrs.len() - 1)
            } else {
                addrs.into_iter().next().unwrap_or_default()
            };
            (idu, summary)
        })
        .collect::<std::collections::HashMap<_, _>>();
    log::info!(
        "Loaded {} parcel addresses from ADRESSE-PREMIUM ({} link tables, {} BAN addresses)",
        out.len(),
        link_files.len(),
        adr_by_id.len()
    );
    Ok(out)
}

fn insert_parcelles(
    conn: &mut Connection,
    inputs: &[OpenedInput],
    cfg: &CadastreConfig,
    parcel_addresses: &std::collections::HashMap<String, String>,
) -> Result<(u64, GeoBounds)> {
    let started = Instant::now();
    let mut total: u64 = 0;
    let mut scanned: u64 = 0;
    let mut bounds = GeoBounds::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );

    conn.execute_batch("BEGIN")?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO parcelles
         (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address,
          lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
    )?;
    let mut since_commit: u64 = 0;

    for input in inputs {
        let layer = input.layer;
        let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
        let idx = resolve_field_indices(defn, &input.fields);

        let spatial = cfg
            .bbox
            .and_then(|b| transform_bounds_to_layer(input.to_layer, &b));
        unsafe {
            if let Some((w, s, e, n)) = spatial {
                sys::OGR_L_SetSpatialFilterRect(layer, w, s, e, n);
            } else {
                sys::OGR_L_SetSpatialFilter(layer, ptr::null_mut());
            }
            sys::OGR_L_ResetReading(layer);
        }

        loop {
            let feat = unsafe { sys::OGR_L_GetNextFeature(layer) };
            if feat.is_null() {
                break;
            }
            scanned += 1;
            let geom = unsafe { sys::OGR_F_GetGeometryRef(feat) };
            if geom.is_null() || !is_polygon_geom(geom) {
                unsafe { sys::OGR_F_Destroy(feat) };
                continue;
            }

            let clone = unsafe { sys::OGR_G_Clone(geom) };
            if clone.is_null() {
                unsafe { sys::OGR_F_Destroy(feat) };
                continue;
            }
            if !input.to_wgs84.is_null() {
                unsafe {
                    sys::OGR_G_Transform(clone, input.to_wgs84);
                }
            }

            let mut env = sys::OGREnvelope {
                MinX: 0.0,
                MaxX: 0.0,
                MinY: 0.0,
                MaxY: 0.0,
            };
            unsafe { sys::OGR_G_GetEnvelope(clone, &mut env) };
            if !(env.MaxX > env.MinX && env.MaxY > env.MinY) {
                unsafe {
                    sys::OGR_G_DestroyGeometry(clone);
                    sys::OGR_F_Destroy(feat);
                }
                continue;
            }
            if let Some(b) = cfg.bbox {
                if env.MaxX < b.west
                    || env.MinX > b.east
                    || env.MaxY < b.south
                    || env.MinY > b.north
                {
                    unsafe {
                        sys::OGR_G_DestroyGeometry(clone);
                        sys::OGR_F_Destroy(feat);
                    }
                    continue;
                }
            }

            let mut lon = 0.5 * (env.MinX + env.MaxX);
            let mut lat = 0.5 * (env.MinY + env.MaxY);
            let centroid = unsafe { sys::OGR_G_CreateGeometry(sys::OGRwkbGeometryType::wkbPoint) };
            if !centroid.is_null() {
                unsafe {
                    if sys::OGR_G_Centroid(clone, centroid) == 0 {
                        let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                        sys::OGR_G_GetPoint(centroid, 0, &mut x, &mut y, &mut z);
                        if x.is_finite() && y.is_finite() {
                            lon = x;
                            lat = y;
                        }
                    }
                    sys::OGR_G_DestroyGeometry(centroid);
                }
            }

            let wkb_size = unsafe { sys::OGR_G_WkbSize(clone) };
            let mut wkb = vec![0u8; wkb_size.max(0) as usize];
            let wkb_err = unsafe {
                sys::OGR_G_ExportToWkb(clone, sys::OGRwkbByteOrder::wkbNDR, wkb.as_mut_ptr())
            };

            let f = [
                unsafe { opt_string(feat, idx[0]) },
                unsafe { opt_string(feat, idx[1]) },
                unsafe { opt_string(feat, idx[2]) },
                unsafe { opt_string(feat, idx[3]) },
                unsafe { opt_string(feat, idx[4]) },
                unsafe { opt_string(feat, idx[5]) },
                unsafe { opt_string(feat, idx[6]) },
            ];
            let area = unsafe { spherical_area(clone) };

            unsafe {
                sys::OGR_G_DestroyGeometry(clone);
                sys::OGR_F_Destroy(feat);
            }

            if wkb_err != sys::OGRErr::OGRERR_NONE || wkb.is_empty() {
                continue;
            }
            total += 1;
            let id = total;
            let mut idu = f[0].clone();
            if idu.is_empty() {
                idu = format!("P{id:012}");
            }
            let label = make_label(&f);
            let label = if label.is_empty() { idu.clone() } else { label };

            bounds.west = bounds.west.min(env.MinX);
            bounds.south = bounds.south.min(env.MinY);
            bounds.east = bounds.east.max(env.MaxX);
            bounds.north = bounds.north.max(env.MaxY);

            let address = parcel_addresses.get(&idu).map(String::as_str).unwrap_or("");
            stmt.execute(params![
                id as i64, idu, label, f[1], f[2], f[3], f[4], f[5], f[6], address, lon, lat, area,
                env.MinX, env.MaxX, env.MinY, env.MaxY, wkb
            ])?;

            since_commit += 1;
            if since_commit >= 100_000 {
                drop(stmt);
                conn.execute_batch("COMMIT; BEGIN")?;
                stmt = conn.prepare_cached(
                    "INSERT INTO parcelles
                     (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address,
                      lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                )?;
                since_commit = 0;
            }

            if total.is_multiple_of(100_000) {
                let dt = started.elapsed().as_secs_f64().max(1e-6);
                eprintln!(
                    "  cadastre: {total} parcelles ({} scanned, {:.0}/s, {:.1} MiB WKB)",
                    scanned,
                    total as f64 / dt,
                    total * 60 / (1024 * 1024)
                );
            }
        }
        eprintln!(
            "  cadastre: finished '{}' ({} parcelles total)",
            input.path.display(),
            total
        );
    }
    drop(stmt);
    conn.execute_batch("COMMIT")?;

    if total == 0 {
        bail!("No cadastral polygon found (check inputs / --bbox)");
    }
    Ok((total, bounds))
}

fn write_metadata(
    conn: &Connection,
    cfg: &CadastreConfig,
    total: u64,
    bounds: &GeoBounds,
    tiles: Option<(u64, u64)>,
    sources: &[PathBuf],
) -> Result<()> {
    let minzoom = cfg.min_zoom.to_string();
    let maxzoom = cfg.max_zoom.to_string();
    let bounds_s = format!(
        "{:.8},{:.8},{:.8},{:.8}",
        bounds.west, bounds.south, bounds.east, bounds.north
    );
    let (cx, cy) = bounds.center();
    let center = format!("{cx:.8},{cy:.8},{}", cfg.max_zoom);
    let source_list = sources
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>()
        .join(";");
    let vector_json = format!(
        "{{\"vector_layers\":[{{\"id\":\"parcelles\",\"description\":\"Parcelles cadastrales\",\"minzoom\":{minzoom},\"maxzoom\":{maxzoom},\"fields\":{{\"idu\":\"String\",\"numero\":\"String\",\"section\":\"String\",\"feuille\":\"String\",\"code_dep\":\"String\",\"code_com\":\"String\",\"nom_com\":\"String\"}}}}]}}"
    );
    let entries: Vec<(&str, String)> = vec![
        ("name", "Parcelles cadastrales".to_string()),
        (
            "description",
            "Draped cadastral parcel vector tiles".to_string(),
        ),
        ("version", "1.1".to_string()),
        ("type", "overlay".to_string()),
        ("format", "pbf".to_string()),
        ("scheme", "tms".to_string()),
        ("minzoom", minzoom),
        ("maxzoom", maxzoom),
        ("bounds", bounds_s),
        ("center", center),
        ("json", vector_json),
        ("cesium_profile", "cadastre".to_string()),
        ("layer", "parcelles".to_string()),
        ("feature_id", "idu".to_string()),
        ("count", total.to_string()),
        ("sources", source_list),
        ("area_unit", "m2".to_string()),
        (
            "created",
            format!(
                "{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ),
        ),
        (
            "has_tiles",
            if tiles.is_some() { "true" } else { "false" }.to_string(),
        ),
    ];
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt =
            tx.prepare_cached("INSERT OR REPLACE INTO metadata(name, value) VALUES (?1, ?2)")?;
        for (k, v) in entries {
            stmt.execute(params![k, v])?;
        }
        if let Some((count, bytes)) = tiles {
            stmt.execute(params!["tile_count", count.to_string()])?;
            stmt.execute(params!["tile_bytes", bytes.to_string()])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Build the cadastral SQLite database and (optionally) the draped MVT tileset.
pub fn build_cadastre(cfg: &CadastreConfig) -> Result<CadastreStats> {
    let started = Instant::now();
    if cfg.inputs.is_empty() {
        bail!("No cadastral input provided");
    }
    if cfg.min_zoom > cfg.max_zoom {
        bail!(
            "--min-zoom ({}) must be <= --max-zoom ({})",
            cfg.min_zoom,
            cfg.max_zoom
        );
    }

    let files = collect_cadastre_files(&cfg.inputs)?;
    let mut inputs: Vec<OpenedInput> = Vec::with_capacity(files.len());
    for path in &files {
        log::info!("Opening cadastral source '{}'", path.display());
        inputs.push(OpenedInput::open(path)?);
    }

    // Decide the final database path and tiles destination.
    let db_path = match cfg.output_format {
        OutputFormat::Sqlite => cfg.output.clone(),
        OutputFormat::Dir => cfg.output.join("cadastre.sqlite"),
    };
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if cfg.output_format == OutputFormat::Dir {
        std::fs::create_dir_all(&cfg.output)?;
    }

    // 1. Generate MVT tiles first (into a temporary container), so the same MBTiles file can
    //    then receive the searchable cadastral tables.
    let mut tiles_error = None;
    let mut generated: Option<(TileOutput, u64, u64)> = None;
    if cfg.build_tiles {
        match generate_mvt_tiles(cfg, &inputs) {
            Ok(v) => generated = Some(v),
            Err(e) => {
                log::warn!("Cadastral MVT generation failed: {e:#}");
                eprintln!("  WARNING: MVT generation failed: {e:#}");
                eprintln!("  The searchable cadastral SQLite database will still be built.");
                tiles_error = Some(format!("{e:#}"));
            }
        }
    }

    // 2. Materialize the final database.
    match cfg.output_format {
        OutputFormat::Sqlite => {
            if db_path.exists() {
                std::fs::remove_file(&db_path)
                    .with_context(|| format!("Failed to replace '{}'", db_path.display()))?;
            }
            if let Some((ref tile_out, _, _)) = generated {
                if tile_out.path.exists() {
                    std::fs::rename(&tile_out.path, &db_path).with_context(|| {
                        format!(
                            "Failed to move temporary tiles '{}' to '{}'",
                            tile_out.path.display(),
                            db_path.display()
                        )
                    })?;
                }
            }
        }
        OutputFormat::Dir => {
            if db_path.exists() {
                std::fs::remove_file(&db_path)?;
            }
            if let Some((ref tile_out, _, _)) = generated {
                let final_tiles = cfg.output.join("tiles");
                if final_tiles.exists() {
                    std::fs::remove_dir_all(&final_tiles)?;
                }
                std::fs::rename(&tile_out.path, &final_tiles).with_context(|| {
                    format!(
                        "Failed to move temporary tiles '{}' to '{}'",
                        tile_out.path.display(),
                        final_tiles.display()
                    )
                })?;
            }
        }
    }

    // 3. Create the cadastral schema and insert parcels.
    let mut conn = Connection::open(&db_path)
        .with_context(|| format!("Failed to open '{}'", db_path.display()))?;
    let parcel_addresses = match (&cfg.adresses_ban, &cfg.adresse_premium_root) {
        (Some(ban), Some(prem)) => load_parcel_addresses_from_premium(ban, prem)?,
        _ => std::collections::HashMap::new(),
    };
    create_cadastre_schema(&conn)?;
    let (total, bounds) = insert_parcelles(&mut conn, &inputs, cfg, &parcel_addresses)?;
    create_indexes(&conn)?;

    let tiles_info = match (&generated, cfg.output_format) {
        (Some((_, count, bytes)), _) => Some((*count, *bytes)),
        (None, _) => None,
    };
    write_metadata(&conn, cfg, total, &bounds, tiles_info, &files)?;
    let _ = conn.execute_batch("PRAGMA optimize; PRAGMA journal_mode=DELETE;");
    drop(conn);

    let tiles_path = if generated.is_some() {
        Some(match cfg.output_format {
            OutputFormat::Sqlite => db_path.clone(),
            OutputFormat::Dir => cfg.output.join("tiles"),
        })
    } else {
        None
    };
    let (tiles_written, tile_bytes) = generated
        .as_ref()
        .map(|(_, c, b)| (*c, *b))
        .unwrap_or((0, 0));

    let elapsed_secs = started.elapsed().as_secs_f64();
    eprintln!(
        "Cadastre: {total} parcelles, {tiles_written} MVT tiles ({:.1} MiB), database {:.1} MiB in {:.1} s",
        tile_bytes as f64 / (1024.0 * 1024.0),
        std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0),
        elapsed_secs
    );

    Ok(CadastreStats {
        files_read: files.len(),
        parcelles: total,
        tiles_written,
        tile_bytes,
        bounds,
        database_path: db_path,
        tiles_path,
        tiles_error,
        elapsed_secs,
    })
}
