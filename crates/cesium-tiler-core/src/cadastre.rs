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
use crate::storage::OutputFormat;
use crate::tiling::GeoBounds;
use anyhow::{anyhow, bail, Context, Result};
use gdal_sys as sys;
use rusqlite::{params, Connection};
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
            min_zoom: 0,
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

/// Turn all rings of one parcel into a single `MULTILINESTRING` boundary geometry.
unsafe fn rings_to_multiline(rings: &[sys::OGRGeometryH]) -> sys::OGRGeometryH {
    let multi = sys::OGR_G_CreateGeometry(sys::OGRwkbGeometryType::wkbMultiLineString);
    if multi.is_null() {
        return ptr::null_mut();
    }
    for &ring in rings {
        let n = sys::OGR_G_GetPointCount(ring);
        if n < 2 {
            continue;
        }
        let line = sys::OGR_G_CreateGeometry(sys::OGRwkbGeometryType::wkbLineString);
        if line.is_null() {
            continue;
        }
        for i in 0..n {
            let (mut x, mut y, mut z) = (0.0_f64, 0.0_f64, 0.0_f64);
            sys::OGR_G_GetPoint(ring, i, &mut x, &mut y, &mut z);
            sys::OGR_G_AddPoint_2D(line, x, y);
        }
        if sys::OGR_G_AddGeometryDirectly(multi, line) != sys::OGRErr::OGRERR_NONE {
            sys::OGR_G_DestroyGeometry(line);
        }
    }
    if sys::OGR_G_GetGeometryCount(multi) == 0 {
        sys::OGR_G_DestroyGeometry(multi);
        ptr::null_mut()
    } else {
        multi
    }
}

/// Stream every parcel boundary into a temporary FlatGeobuf layer (`MULTILINESTRING`, EPSG:4326).
///
/// This is the crash-free replacement for the GDAL SQLite dialect `ST_Boundary()` approach: GDAL's
/// spatialite-enabled SQLite dialect cannot coexist with the statically bundled SQLite used by
/// `rusqlite` (two SQLite copies in one process). Pre-computing boundaries here also avoids loading
/// all parcels into memory.
fn write_boundaries_fgb(
    cfg: &CadastreConfig,
    inputs: &[OpenedInput],
    path: &Path,
) -> Result<(u64, GeoBounds)> {
    ensure_gdal_registered();
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    let drv_name = CString::new("FlatGeobuf")?;
    let drv = unsafe { sys::GDALGetDriverByName(drv_name.as_ptr()) };
    if drv.is_null() {
        bail!("The GDAL 'FlatGeobuf' driver is required to build cadastral vector tiles");
    }
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 output path '{}'", path.display()))?;
    let path_c = CString::new(path_str)?;
    let ds = unsafe {
        sys::GDALCreate(
            drv,
            path_c.as_ptr(),
            0,
            0,
            0,
            sys::GDALDataType::GDT_Unknown,
            ptr::null_mut(),
        )
    };
    if ds.is_null() {
        bail!("Failed to create FlatGeobuf '{}'", path.display());
    }

    let result = (|| -> Result<(u64, GeoBounds)> {
        let wgs84 = unsafe { sys::OSRNewSpatialReference(ptr::null()) };
        if wgs84.is_null() {
            bail!("Failed to allocate WGS84 spatial reference");
        }
        unsafe {
            sys::OSRImportFromEPSG(wgs84, 4326);
            sys::OSRSetAxisMappingStrategy(
                wgs84,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
        }
        let layer_c = CString::new("parcelles")?;
        let layer = unsafe {
            sys::GDALDatasetCreateLayer(
                ds,
                layer_c.as_ptr(),
                wgs84,
                sys::OGRwkbGeometryType::wkbMultiLineString,
                ptr::null_mut(),
            )
        };
        unsafe { sys::OSRDestroySpatialReference(wgs84) };
        if layer.is_null() {
            bail!("Failed to create the FlatGeobuf 'parcelles' layer");
        }
        for name in CADASTRE_FIELDS {
            let c = CString::new(name)?;
            let fd = unsafe { sys::OGR_Fld_Create(c.as_ptr(), sys::OGRFieldType::OFTString) };
            if fd.is_null() {
                bail!("Failed to create FlatGeobuf field '{name}'");
            }
            let err = unsafe { sys::OGR_L_CreateField(layer, fd, 1) };
            unsafe { sys::OGR_Fld_Destroy(fd) };
            if err != sys::OGRErr::OGRERR_NONE {
                bail!("Failed to add FlatGeobuf field '{name}'");
            }
        }
        let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };

        let mut total: u64 = 0;
        let mut bounds = GeoBounds::new(
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for input in inputs {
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
                        env.MaxX < b.west
                            || env.MinX > b.east
                            || env.MaxY < b.south
                            || env.MinY > b.north
                    });
                if outside {
                    unsafe {
                        sys::OGR_G_DestroyGeometry(clone);
                        sys::OGR_F_Destroy(feat);
                    }
                    continue;
                }

                let mut rings: Vec<sys::OGRGeometryH> = Vec::with_capacity(2);
                let multi = unsafe {
                    collect_polygon_rings(clone, &mut rings);
                    rings_to_multiline(&rings)
                };
                if multi.is_null() {
                    unsafe {
                        sys::OGR_G_DestroyGeometry(clone);
                        sys::OGR_F_Destroy(feat);
                    }
                    continue;
                }

                let values = [
                    unsafe { opt_string(feat, idx[0]) },
                    unsafe { opt_string(feat, idx[1]) },
                    unsafe { opt_string(feat, idx[2]) },
                    unsafe { opt_string(feat, idx[3]) },
                    unsafe { opt_string(feat, idx[4]) },
                    unsafe { opt_string(feat, idx[5]) },
                    unsafe { opt_string(feat, idx[6]) },
                ];
                unsafe {
                    sys::OGR_G_DestroyGeometry(clone);
                    sys::OGR_F_Destroy(feat);
                }

                let out_feat = unsafe { sys::OGR_F_Create(defn) };
                if out_feat.is_null() {
                    unsafe { sys::OGR_G_DestroyGeometry(multi) };
                    continue;
                }
                for (k, value) in values.iter().enumerate() {
                    let c = CString::new(value.as_str()).unwrap_or_default();
                    unsafe { sys::OGR_F_SetFieldString(out_feat, k as i32, c.as_ptr()) };
                }
                let set_err = unsafe { sys::OGR_F_SetGeometryDirectly(out_feat, multi) };
                if set_err != sys::OGRErr::OGRERR_NONE {
                    unsafe {
                        sys::OGR_G_DestroyGeometry(multi);
                        sys::OGR_F_Destroy(out_feat);
                    }
                    continue;
                }
                let create_err = unsafe { sys::OGR_L_CreateFeature(layer, out_feat) };
                unsafe { sys::OGR_F_Destroy(out_feat) };
                if create_err != sys::OGRErr::OGRERR_NONE {
                    continue;
                }

                total += 1;
                bounds.west = bounds.west.min(env.MinX);
                bounds.south = bounds.south.min(env.MinY);
                bounds.east = bounds.east.max(env.MaxX);
                bounds.north = bounds.north.max(env.MaxY);
                if total.is_multiple_of(100_000) {
                    eprintln!("  cadastre: {total} boundary features written");
                }
            }
            eprintln!(
                "  cadastre: boundaries for '{}' done ({total} total)",
                input.path.display()
            );
        }
        if total == 0 {
            bail!("No cadastral polygon found (check inputs / --bbox)");
        }
        Ok((total, bounds))
    })();

    unsafe { sys::GDALClose(ds) };
    result
}

struct TileOutput {
    /// Final tile destination (MBTiles file or static directory) before DB creation.
    path: PathBuf,
}

fn generate_mvt_tiles(
    cfg: &CadastreConfig,
    inputs: &[OpenedInput],
) -> Result<(TileOutput, u64, u64)> {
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

    // 1. Stream parcel boundaries to a temporary FlatGeobuf (EPSG:4326).
    let fgb_path = std::env::temp_dir().join(format!(
        "cesium-cadastre-boundaries-{}-{}.fgb",
        std::process::id(),
        inputs.len()
    ));
    let result = (|| -> Result<()> {
        write_boundaries_fgb(cfg, inputs, &fgb_path)?;

        // 2. Translate the boundary layer to MVT (no SQL dialect, so no SQLite/spatialite conflict).
        let src_ds = open_vector(&fgb_path)?;
        let src_layer = unsafe { sys::GDALDatasetGetLayer(src_ds, 0) };
        if src_layer.is_null() {
            unsafe { sys::GDALClose(src_ds) };
            bail!("FlatGeobuf boundary layer is empty");
        }

        let dest_str = dest
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 output path '{}'", dest.display()))?;
        let mut argv: Vec<String> = vec![
            "-f".into(),
            "MVT".into(),
            "-lco".into(),
            "NAME=parcelles".into(),
            "-lco".into(),
            "DESCRIPTION=Parcelles cadastrales".into(),
            "-dsco".into(),
            if is_sqlite {
                "FORMAT=MBTILES".into()
            } else {
                "FORMAT=DIRECTORY".into()
            },
            "-dsco".into(),
            format!("MINZOOM={}", cfg.min_zoom),
            "-dsco".into(),
            format!("MAXZOOM={}", cfg.max_zoom),
            "-dsco".into(),
            format!("SIMPLIFICATION={}", cfg.simplification),
            "-dsco".into(),
            format!("MAX_SIZE={}", cfg.max_tile_size.max(100)),
            "-dsco".into(),
            format!("COMPRESS={}", if cfg.gzip { "YES" } else { "NO" }),
        ];
        if let Some(b) = cfg.bbox {
            // The boundary FGB is already in EPSG:4326.
            argv.push("-spat".into());
            argv.push(format!("{:.8}", b.west));
            argv.push(format!("{:.8}", b.south));
            argv.push(format!("{:.8}", b.east));
            argv.push(format!("{:.8}", b.north));
        }

        let cstrings: Vec<CString> = argv
            .iter()
            .map(|s| CString::new(s.as_str()))
            .collect::<std::result::Result<_, _>>()?;
        let mut ptrs: Vec<*mut std::ffi::c_char> = cstrings
            .iter()
            .map(|c| c.as_ptr() as *mut std::ffi::c_char)
            .collect();
        ptrs.push(ptr::null_mut());

        let opts =
            unsafe { sys::GDALVectorTranslateOptionsNew(ptrs.as_mut_ptr(), ptr::null_mut()) };
        if opts.is_null() {
            unsafe { sys::GDALClose(src_ds) };
            bail!("GDALVectorTranslateOptionsNew rejected the MVT options");
        }
        let mut srcs = [src_ds];
        let mut usage_error = 0;
        let dest_c = CString::new(dest_str)?;
        let out_ds = unsafe {
            sys::GDALVectorTranslate(
                dest_c.as_ptr(),
                ptr::null_mut(),
                1,
                srcs.as_mut_ptr(),
                opts,
                &mut usage_error,
            )
        };
        unsafe {
            sys::GDALVectorTranslateOptionsFree(opts);
        }
        if out_ds.is_null() {
            unsafe { sys::GDALClose(src_ds) };
            bail!(
                "GDALVectorTranslate failed to build MVT tiles (usage_error={usage_error}). \
                 Check that the GDAL 'MVT' driver is available."
            );
        }
        unsafe {
            sys::GDALClose(out_ds);
            sys::GDALClose(src_ds);
        }
        Ok(())
    })();

    let _ = std::fs::remove_file(&fgb_path);
    result?;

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
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let up = name.to_ascii_uppercase();
            if up.contains("A_ADR-PARC")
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
        unsafe { sys::OGR_L_ResetReading(ban_layer) };
        loop {
            let feat = unsafe { sys::OGR_L_GetNextFeature(ban_layer) };
            if feat.is_null() {
                break;
            }
            let id = unsafe { opt_string(feat, i_id) };
            if !id.is_empty() {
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
                    adr_by_id.insert(id, formatted);
                }
            }
            unsafe { sys::OGR_F_Destroy(feat) };
        }
    }
    unsafe { sys::GDALClose(ban_ds) };

    let mut link_files = Vec::new();
    collect_adr_parc_files(premium_root, &mut link_files)?;
    link_files.sort();
    let mut idu_addrs: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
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
