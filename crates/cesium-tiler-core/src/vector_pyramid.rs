//! Generic Mapbox-style vector pyramid generator (MVT `.pbf` or styled RGBA `.png`).
//!
//! Reads any OGR-supported vector datasets (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`)
//! optionally driven by a Mapbox/MapLibre GL Style v8 JSON configuration (`sources`, `layers`,
//! `minzoom`/`maxzoom`, `filter`, `paint`), and produces either:
//! - **MVT v2.1** (`pbf`) MBTiles / directory pyramids with `vector_layers` TileJSON metadata, or
//! - **Styled PNG** (`png`) 256x256 transparent raster pyramids ready for 60 FPS CesiumJS draping.

use crate::gdal_io::ensure_gdal_registered;
use crate::gzip_fast::{gzip_compress, gzip_decompress, DEFAULT_GZIP_LEVEL};
use crate::mvt::{
    clip_rings_to_tile, lat_to_merc_y, lon_to_merc_x, merc_bounds_to_tile_range, MvtLayerEncoder,
    MVT_EXTENT,
};
use crate::storage::OutputFormat;
use crate::tiling::GeoBounds;
use anyhow::{anyhow, bail, Context, Result};
use cesium_osm::{
    read_osm_pbf, OsmBbox, OsmFeature, OsmGeom, OsmGeomFilter, OsmTagFilter, OsmTagRule,
};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;
const PNG_TILE_SIZE: usize = 256;

/// Output tile encoding for [`build_vector_pyramid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VectorTileFormat {
    /// Pre-rendered transparent 256x256 RGBA WebP tiles styled from the Mapbox `paint` rules (default).
    #[default]
    Webp,
    /// Pre-rendered transparent 256x256 RGBA PNG tiles styled from the Mapbox `paint` rules.
    Png,
    /// Mapbox Vector Tiles v2.1 (`application/vnd.mapbox-vector-tile`, `.pbf`).
    Mvt,
}

/// Subset of the Mapbox / MapLibre Style Specification v8 used to drive vector pyramiding.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorStyleSpec {
    #[serde(default = "default_style_version")]
    pub version: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub sources: BTreeMap<String, VectorSourceSpec>,
    #[serde(default)]
    pub layers: Vec<VectorStyleLayer>,
}

fn default_style_version() -> u32 {
    8
}

/// One vector source entry inside [`VectorStyleSpec::sources`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorSourceSpec {
    #[serde(rename = "type", default = "default_source_type")]
    pub source_type: String,
    #[serde(default)]
    pub tiles: Vec<PathBuf>,
    #[serde(default)]
    pub minzoom: Option<u8>,
    #[serde(default)]
    pub maxzoom: Option<u8>,
    #[serde(default)]
    pub attribution: Option<String>,
}

fn default_source_type() -> String {
    "vector".to_string()
}

/// One styling / pyramid rule inside [`VectorStyleSpec::layers`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorStyleLayer {
    pub id: String,
    #[serde(rename = "type", default = "default_layer_type")]
    pub layer_type: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(rename = "source-layer", default)]
    pub source_layer: Option<String>,
    #[serde(default)]
    pub minzoom: Option<u8>,
    #[serde(default)]
    pub maxzoom: Option<u8>,
    #[serde(default)]
    pub filter: Option<serde_json::Value>,
    #[serde(default)]
    pub layout: Option<serde_json::Value>,
    #[serde(default)]
    pub paint: VectorPaintSpec,
}

fn default_layer_type() -> String {
    "line".to_string()
}

/// Supported Mapbox `paint` properties for `fill`, `line`, and `circle` layers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorPaintSpec {
    #[serde(rename = "fill-color", default)]
    pub fill_color: Option<String>,
    #[serde(rename = "fill-opacity", default)]
    pub fill_opacity: Option<f64>,
    #[serde(rename = "fill-outline-color", default)]
    pub fill_outline_color: Option<String>,
    #[serde(rename = "line-color", default)]
    pub line_color: Option<String>,
    #[serde(rename = "line-width", default)]
    pub line_width: Option<f64>,
    #[serde(rename = "line-opacity", default)]
    pub line_opacity: Option<f64>,
    #[serde(rename = "circle-color", default)]
    pub circle_color: Option<String>,
    #[serde(rename = "circle-radius", default)]
    pub circle_radius: Option<f64>,
    #[serde(rename = "circle-opacity", default)]
    pub circle_opacity: Option<f64>,
    #[serde(rename = "text-color", default)]
    pub text_color: Option<String>,
    #[serde(rename = "text-halo-color", default)]
    pub text_halo_color: Option<String>,
    #[serde(rename = "text-halo-width", default)]
    pub text_halo_width: Option<f64>,
}

/// Configuration for [`build_vector_pyramid`].
#[derive(Debug, Clone)]
pub struct VectorPyramidConfig {
    /// Input vector files or directories (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`).
    pub inputs: Vec<PathBuf>,
    /// Optional Mapbox/MapLibre-style JSON configuration file.
    pub style_path: Option<PathBuf>,
    /// Output `.sqlite`/`.mbtiles` (Sqlite format) or directory (Dir format).
    pub output: PathBuf,
    pub output_format: OutputFormat,
    /// Output tile format (`Mvt` `.pbf` or styled `Png`).
    pub tile_format: VectorTileFormat,
    /// Default `source-layer` name when no style file is provided.
    pub layer_name: String,
    /// Optional geographic clip box `(west, south, east, north)` in EPSG:4326 degrees.
    pub bbox: Option<GeoBounds>,
    /// Minimum pyramid zoom level (default: 8).
    pub min_zoom: u8,
    /// Maximum pyramid zoom level (default: 14).
    pub max_zoom: u8,
    /// Tile-space vertex deduplication/simplification threshold in MVT units (default: 1.0).
    pub simplification: f64,
    /// Maximum encoded tile size in bytes (default: 2_000_000).
    pub max_tile_size: u32,
    /// Gzip-compress `.pbf` MVT tiles (default: true; ignored for PNG).
    pub gzip: bool,
    /// Optional attribute allowlist; empty means keep all non-empty attributes (up to 16 per feature).
    pub attributes: Vec<String>,
    /// WebP encoding quality in `1..=100` (default: 55, tuned for flat-color vector overlays).
    pub quality: u8,
    /// Optional Rayon worker thread count.
    pub workers: Option<usize>,
}

impl Default for VectorPyramidConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            style_path: None,
            output: PathBuf::from("./vector.mbtiles"),
            output_format: OutputFormat::Sqlite,
            tile_format: VectorTileFormat::Webp,
            layer_name: "features".to_string(),
            bbox: None,
            min_zoom: 8,
            max_zoom: 14,
            simplification: 1.0,
            max_tile_size: 2_000_000,
            gzip: true,
            attributes: Vec::new(),
            quality: 55,
            workers: None,
        }
    }
}

/// Summary returned by [`build_vector_pyramid`].
#[derive(Debug, Clone)]
pub struct VectorPyramidStats {
    pub files_read: usize,
    pub features_processed: u64,
    pub tiles_written: u64,
    pub tile_bytes: u64,
    pub bounds: GeoBounds,
    pub output_path: PathBuf,
    pub elapsed_secs: f64,
}

#[derive(Clone, Copy)]
enum GeomKind {
    Point,
    Line,
    Polygon,
}

struct VectorFeature {
    id: u64,
    source_layer: String,
    kind: GeomKind,
    points_merc: Vec<[f64; 2]>,
    lines_merc: Vec<Vec<[f64; 2]>>,
    polygons_merc: Vec<Vec<Vec<[f64; 2]>>>,
    min_mx: f64,
    min_my: f64,
    max_mx: f64,
    max_my: f64,
    attrs: Vec<(String, String)>,
}

struct OpenedVectorInput {
    path: PathBuf,
    source_layer: String,
    ds: sys::GDALDatasetH,
    layer: sys::OGRLayerH,
    to_wgs84: sys::OGRCoordinateTransformationH,
    to_layer: sys::OGRCoordinateTransformationH,
    field_names: Vec<String>,
    temp_cleanup: Option<PathBuf>,
}

impl Drop for OpenedVectorInput {
    fn drop(&mut self) {
        unsafe {
            if !self.to_wgs84.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_wgs84);
            }
            if !self.to_layer.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_layer);
            }
            if !self.ds.is_null() {
                sys::GDALClose(self.ds);
            }
        }
        if let Some(ref p) = self.temp_cleanup {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn open_vector_layer_at(
    path: &Path,
    ds: sys::GDALDatasetH,
    layer_idx: i32,
    source_layer: String,
) -> Result<OpenedVectorInput> {
    let layer = unsafe { sys::GDALDatasetGetLayer(ds, layer_idx) };
    if layer.is_null() {
        unsafe { sys::GDALClose(ds) };
        bail!("No vector layer {layer_idx} found in '{}'", path.display());
    }

    let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
    let field_count = unsafe { sys::OGR_FD_GetFieldCount(defn) };
    let mut field_names = Vec::with_capacity(field_count.max(0) as usize);
    for i in 0..field_count {
        let fd = unsafe { sys::OGR_FD_GetFieldDefn(defn, i) };
        if fd.is_null() {
            field_names.push(String::new());
            continue;
        }
        let ptr = unsafe { sys::OGR_Fld_GetNameRef(fd) };
        let name = if ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        };
        field_names.push(name);
    }

    let src_srs = unsafe { sys::OGR_L_GetSpatialRef(layer) };
    let mut to_wgs84 = ptr::null_mut();
    let mut to_layer = ptr::null_mut();
    if !src_srs.is_null() {
        let wgs84 = unsafe { sys::OSRNewSpatialReference(ptr::null()) };
        if !wgs84.is_null() {
            unsafe {
                sys::OSRImportFromEPSG(wgs84, 4326);
                sys::OSRSetAxisMappingStrategy(
                    wgs84,
                    sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                );
            }
            let src_clone = unsafe { sys::OSRClone(src_srs) };
            if !src_clone.is_null() {
                unsafe {
                    sys::OSRSetAxisMappingStrategy(
                        src_clone,
                        sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                    );
                }
                if unsafe { sys::OSRIsSame(src_clone, wgs84) } == 0 {
                    to_wgs84 = unsafe { sys::OCTNewCoordinateTransformation(src_clone, wgs84) };
                    to_layer = unsafe { sys::OCTNewCoordinateTransformation(wgs84, src_clone) };
                }
                unsafe { sys::OSRDestroySpatialReference(src_clone) };
            }
            unsafe { sys::OSRDestroySpatialReference(wgs84) };
        }
    }

    Ok(OpenedVectorInput {
        path: path.to_path_buf(),
        source_layer,
        ds,
        layer,
        to_wgs84,
        to_layer,
        field_names,
        temp_cleanup: None,
    })
}

impl OpenedVectorInput {
    fn open_all(
        path: &Path,
        source_layer_override: Option<&str>,
        style_layers: &[VectorStyleLayer],
        min_zoom: u8,
        max_zoom: u8,
    ) -> Result<Vec<Self>> {
        ensure_gdal_registered();
        let is_layer_needed = |sl: &str| -> bool {
            if style_layers.is_empty() {
                return true;
            }
            style_layers.iter().any(|l| {
                let l_sl = l.source_layer.as_deref().unwrap_or(sl);
                let lmin = l.minzoom.unwrap_or(0);
                let lmax = l.maxzoom.unwrap_or(24);
                l_sl.eq_ignore_ascii_case(sl) && lmin <= max_zoom && lmax >= min_zoom
            })
        };

        // Avoid calling GDALOpenEx directly on .gpkg inside a binary that links rusqlite/bundled:
        // libspatialite calls system libsqlite3 symbols and can segfault on ABI mismatch.
        // Convert only the needed GPKG geometry layers to temporary FlatGeoBuf via ogr2ogr.
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gpkg"))
        {
            let info = std::process::Command::new("ogrinfo")
                .args(["-ro", "-so"])
                .arg(path)
                .output()
                .with_context(|| format!("Failed to invoke ogrinfo on '{}'", path.display()))?;
            if !info.status.success() {
                bail!("ogrinfo failed on '{}'", path.display());
            }
            let stdout = String::from_utf8_lossy(&info.stdout);
            let mut gpkg_layers = Vec::new();
            for line in stdout.lines() {
                let Some((_, rest)) = line.split_once(": ") else {
                    continue;
                };
                if !line.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    continue;
                }
                let (lname, geom) = match rest.rsplit_once(" (") {
                    Some((n, g)) => (n.trim(), g.trim_end_matches(')').trim()),
                    None => (rest.trim(), ""),
                };
                if geom.eq_ignore_ascii_case("None") || lname.is_empty() {
                    continue;
                }
                if is_layer_needed(lname) {
                    gpkg_layers.push(lname.to_string());
                }
            }
            if gpkg_layers.is_empty() {
                return Ok(Vec::new());
            }
            static GPKG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let converted: Vec<Result<(String, PathBuf)>> = gpkg_layers
                .into_par_iter()
                .map(|lname| {
                    let seq = GPKG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let tmp_fgb = std::env::temp_dir()
                        .join(format!("ct_gpkg_{}_{seq}.fgb", std::process::id()));
                    let status = std::process::Command::new("ogr2ogr")
                        .args(["-f", "FlatGeoBuf"])
                        .arg(&tmp_fgb)
                        .arg(path)
                        .arg(&lname)
                        .status()
                        .with_context(|| {
                            format!(
                                "Failed to invoke ogr2ogr on '{}' (layer '{lname}')",
                                path.display()
                            )
                        })?;
                    if !status.success() {
                        let _ = std::fs::remove_file(&tmp_fgb);
                        bail!("ogr2ogr failed on '{}' (layer '{lname}')", path.display());
                    }
                    Ok((lname, tmp_fgb))
                })
                .collect();
            let mut out = Vec::with_capacity(converted.len());
            for item in converted {
                let (lname, tmp_fgb) = item?;
                let c_fgb = CString::new(
                    tmp_fgb
                        .to_str()
                        .ok_or_else(|| anyhow!("Non-UTF8 temp path"))?,
                )?;
                let ds = unsafe {
                    sys::GDALOpenEx(
                        c_fgb.as_ptr(),
                        GDAL_OF_READONLY | GDAL_OF_VECTOR,
                        ptr::null(),
                        ptr::null(),
                        ptr::null(),
                    )
                };
                if ds.is_null() {
                    let _ = std::fs::remove_file(&tmp_fgb);
                    bail!(
                        "GDALOpenEx failed on temp FlatGeoBuf '{}'",
                        tmp_fgb.display()
                    );
                }
                let mut inp = open_vector_layer_at(path, ds, 0, lname)?;
                inp.temp_cleanup = Some(tmp_fgb);
                out.push(inp);
            }
            return Ok(out);
        }

        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
        let c_path = CString::new(path_str)?;
        let open_ds = || unsafe {
            sys::GDALOpenEx(
                c_path.as_ptr(),
                GDAL_OF_READONLY | GDAL_OF_VECTOR,
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        };
        let ds = open_ds();
        if ds.is_null() {
            bail!("GDALOpenEx failed on '{}'", path.display());
        }
        let layer_count = unsafe { sys::GDALDatasetGetLayerCount(ds) }.max(0);
        if layer_count == 0 {
            unsafe { sys::GDALClose(ds) };
            bail!("No vector layer found in '{}'", path.display());
        }

        if layer_count == 1 {
            let layer = unsafe { sys::GDALDatasetGetLayer(ds, 0) };
            let ptr = unsafe { sys::OGR_L_GetName(layer) };
            let ogr_name = if ptr.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("features")
                .to_string();
            let chosen = if !style_layers.is_empty() && is_layer_needed(&ogr_name) {
                ogr_name
            } else if !style_layers.is_empty() && is_layer_needed(&stem) {
                stem
            } else if let Some(ov) = source_layer_override {
                ov.to_string()
            } else if !ogr_name.is_empty() {
                ogr_name
            } else {
                stem
            };
            if !is_layer_needed(&chosen) {
                unsafe { sys::GDALClose(ds) };
                return Ok(Vec::new());
            }
            return Ok(vec![open_vector_layer_at(path, ds, 0, chosen)?]);
        }

        // Multi-layer container (e.g. ADMIN-EXPRESS .gpkg): inspect layer names and open needed geometry layers.
        let mut selected: Vec<(i32, String)> = Vec::new();
        for idx in 0..layer_count {
            let l = unsafe { sys::GDALDatasetGetLayer(ds, idx) };
            if l.is_null() {
                continue;
            }
            let geom_type = unsafe { sys::OGR_L_GetGeomType(l) };
            // 100 = wkbNone (non-spatial metadata/style tables in GPKG)
            if geom_type == 100 {
                continue;
            }
            let ptr = unsafe { sys::OGR_L_GetName(l) };
            let name = if ptr.is_null() {
                format!("layer_{idx}")
            } else {
                unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            if is_layer_needed(&name) {
                selected.push((idx, name));
            }
        }
        unsafe { sys::GDALClose(ds) };

        let mut out = Vec::with_capacity(selected.len());
        for (idx, name) in selected {
            let sub_ds = open_ds();
            if sub_ds.is_null() {
                bail!("GDALOpenEx failed on '{}' (layer '{name}')", path.display());
            }
            out.push(open_vector_layer_at(path, sub_ds, idx, name)?);
        }
        Ok(out)
    }
}

fn collect_vector_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        if !p.exists() {
            bail!("Vector input '{}' does not exist", p.display());
        }
        if p.is_file() {
            out.push(p.clone());
        } else {
            collect_dir_recursive(p, &mut out)?;
        }
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        bail!("No vector files found in inputs");
    }
    Ok(out)
}

fn collect_dir_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::result::Result<_, _>>()?;
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            collect_dir_recursive(&p, out)?;
        } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            let ext_l = ext.to_ascii_lowercase();
            if matches!(
                ext_l.as_str(),
                "shp" | "gpkg" | "fgb" | "geojson" | "json" | "parquet" | "pbf"
            ) {
                out.push(p);
            }
        }
    }
    Ok(())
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
    let ok = unsafe {
        sys::OCTTransform(
            to_layer,
            4,
            xs.as_mut_ptr(),
            ys.as_mut_ptr(),
            zs.as_mut_ptr(),
        )
    };
    if ok == 0 {
        return None;
    }
    let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some((min_x, min_y, max_x, max_y))
}

#[allow(clippy::too_many_arguments)]
unsafe fn extract_geom_merc(
    geom: sys::OGRGeometryH,
    points: &mut Vec<[f64; 2]>,
    lines: &mut Vec<Vec<[f64; 2]>>,
    polygons: &mut Vec<Vec<Vec<[f64; 2]>>>,
    min_mx: &mut f64,
    min_my: &mut f64,
    max_mx: &mut f64,
    max_my: &mut f64,
) {
    let base = (sys::OGR_G_GetGeometryType(geom) as u32) & 0xff;
    let push_pt = |lon: f64,
                   lat: f64,
                   min_x: &mut f64,
                   min_y: &mut f64,
                   max_x: &mut f64,
                   max_y: &mut f64|
     -> [f64; 2] {
        let mx = lon_to_merc_x(lon);
        let my = lat_to_merc_y(lat);
        *min_x = min_x.min(mx);
        *max_x = max_x.max(mx);
        *min_y = min_y.min(my);
        *max_y = max_y.max(my);
        [mx, my]
    };

    match base {
        1 => {
            // Point
            let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
            sys::OGR_G_GetPoint(geom, 0, &mut x, &mut y, &mut z);
            if x.is_finite() && y.is_finite() {
                points.push(push_pt(x, y, min_mx, min_my, max_mx, max_my));
            }
        }
        2 => {
            // LineString
            let n = sys::OGR_G_GetPointCount(geom);
            if n >= 2 {
                let mut pts = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                    sys::OGR_G_GetPoint(geom, i, &mut x, &mut y, &mut z);
                    if x.is_finite() && y.is_finite() {
                        pts.push(push_pt(x, y, min_mx, min_my, max_mx, max_my));
                    }
                }
                if pts.len() >= 2 {
                    lines.push(pts);
                }
            }
        }
        3 => {
            // Polygon
            let ring_cnt = sys::OGR_G_GetGeometryCount(geom);
            let mut poly = Vec::with_capacity(ring_cnt.max(0) as usize);
            for r in 0..ring_cnt {
                let ring = sys::OGR_G_GetGeometryRef(geom, r);
                if ring.is_null() {
                    continue;
                }
                let n = sys::OGR_G_GetPointCount(ring);
                if n >= 3 {
                    let mut pts = Vec::with_capacity(n as usize);
                    for i in 0..n {
                        let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
                        sys::OGR_G_GetPoint(ring, i, &mut x, &mut y, &mut z);
                        if x.is_finite() && y.is_finite() {
                            pts.push(push_pt(x, y, min_mx, min_my, max_mx, max_my));
                        }
                    }
                    if pts.len() >= 3 {
                        poly.push(pts);
                    }
                }
            }
            if !poly.is_empty() {
                polygons.push(poly);
            }
        }
        4..=7 => {
            let n = sys::OGR_G_GetGeometryCount(geom);
            for i in 0..n {
                let sub = sys::OGR_G_GetGeometryRef(geom, i);
                if !sub.is_null() {
                    extract_geom_merc(sub, points, lines, polygons, min_mx, min_my, max_mx, max_my);
                }
            }
        }
        _ => {}
    }
}

fn is_osm_pbf(path: &Path) -> bool {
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

fn osm_filter_from_style(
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

fn osm_feature_to_vector(f: OsmFeature, id: u64, bounds: &mut GeoBounds) -> Option<VectorFeature> {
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

fn collect_filter_keys(v: &serde_json::Value, out: &mut HashSet<String>) {
    let Some(arr) = v.as_array() else {
        return;
    };
    let Some(op) = arr.first().and_then(|x| x.as_str()) else {
        return;
    };
    match op {
        "all" | "any" | "none" => {
            for sub in &arr[1..] {
                collect_filter_keys(sub, out);
            }
        }
        "!" => {
            if let Some(sub) = arr.get(1) {
                collect_filter_keys(sub, out);
            }
        }
        _ => {
            if let Some(k) = arr.get(1).and_then(|x| x.as_str()) {
                out.insert(k.to_ascii_lowercase());
            }
        }
    }
}

fn collect_style_attr_keys(layers: &[VectorStyleLayer], source_layer: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    for l in layers {
        if let Some(ref sl) = l.source_layer {
            if !sl.eq_ignore_ascii_case(source_layer) {
                continue;
            }
        }
        if let Some(ref flt) = l.filter {
            collect_filter_keys(flt, &mut keys);
        }
        if let Some(tf) = l.layout.as_ref().and_then(|lay| lay.get("text-field")) {
            if let Some(arr) = tf.as_array() {
                if arr.len() >= 2 && arr[0].as_str() == Some("get") {
                    if let Some(k) = arr[1].as_str() {
                        keys.insert(k.to_ascii_lowercase());
                    }
                }
            } else if let Some(s) = tf.as_str() {
                let inner = s
                    .strip_prefix('{')
                    .and_then(|r| r.strip_suffix('}'))
                    .unwrap_or(s);
                if !inner.is_empty() {
                    keys.insert(inner.to_ascii_lowercase());
                }
            }
        }
    }
    keys
}

fn read_vector_features(
    input: &OpenedVectorInput,
    cfg: &VectorPyramidConfig,
    style: &VectorStyleSpec,
    next_id: &mut u64,
    bounds: &mut GeoBounds,
) -> Result<Vec<VectorFeature>> {
    let layer = input.layer;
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

    let raster_style_only = cfg.tile_format != VectorTileFormat::Mvt
        && cfg.attributes.is_empty()
        && !style.layers.is_empty();
    let allow_all = cfg.attributes.is_empty() && !raster_style_only;
    let allow_set: HashSet<String> = if raster_style_only {
        collect_style_attr_keys(&style.layers, &input.source_layer)
    } else {
        cfg.attributes
            .iter()
            .map(|a| a.to_ascii_lowercase())
            .collect()
    };
    let selected_indices: Vec<(usize, String)> = input
        .field_names
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            !name.is_empty() && (allow_all || allow_set.contains(&name.to_ascii_lowercase()))
        })
        .take(if allow_all { 16 } else { usize::MAX })
        .map(|(i, n)| (i, n.clone()))
        .collect();

    let mut features = Vec::new();
    loop {
        let feat = unsafe { sys::OGR_L_GetNextFeature(layer) };
        if feat.is_null() {
            break;
        }
        let geom = unsafe { sys::OGR_F_GetGeometryRef(feat) };
        if geom.is_null() {
            unsafe { sys::OGR_F_Destroy(feat) };
            continue;
        }
        let (target_geom, owned_clone) = if input.to_wgs84.is_null() {
            (geom, false)
        } else {
            let clone = unsafe { sys::OGR_G_Clone(geom) };
            if clone.is_null() {
                unsafe { sys::OGR_F_Destroy(feat) };
                continue;
            }
            unsafe {
                sys::OGR_G_Transform(clone, input.to_wgs84);
            }
            (clone, true)
        };

        let mut env = sys::OGREnvelope {
            MinX: 0.0,
            MaxX: 0.0,
            MinY: 0.0,
            MaxY: 0.0,
        };
        unsafe { sys::OGR_G_GetEnvelope(target_geom, &mut env) };
        let outside = cfg.bbox.is_some_and(|b| {
            env.MaxX < b.west || env.MinX > b.east || env.MaxY < b.south || env.MinY > b.north
        });
        if outside {
            unsafe {
                if owned_clone {
                    sys::OGR_G_DestroyGeometry(target_geom);
                }
                sys::OGR_F_Destroy(feat);
            }
            continue;
        }

        let mut points_merc = Vec::new();
        let mut lines_merc = Vec::new();
        let mut polygons_merc = Vec::new();
        let (mut min_mx, mut max_mx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_my, mut max_my) = (f64::INFINITY, f64::NEG_INFINITY);
        unsafe {
            extract_geom_merc(
                target_geom,
                &mut points_merc,
                &mut lines_merc,
                &mut polygons_merc,
                &mut min_mx,
                &mut min_my,
                &mut max_mx,
                &mut max_my,
            );
            if owned_clone {
                sys::OGR_G_DestroyGeometry(target_geom);
            }
        }

        let kind = if !polygons_merc.is_empty() {
            GeomKind::Polygon
        } else if !lines_merc.is_empty() {
            GeomKind::Line
        } else if !points_merc.is_empty() {
            GeomKind::Point
        } else {
            unsafe { sys::OGR_F_Destroy(feat) };
            continue;
        };

        let mut attrs = Vec::with_capacity(selected_indices.len());
        for (idx, name) in &selected_indices {
            if unsafe { sys::OGR_F_IsFieldSetAndNotNull(feat, *idx as i32) } != 0 {
                let ptr = unsafe { sys::OGR_F_GetFieldAsString(feat, *idx as i32) };
                if !ptr.is_null() {
                    let v = unsafe { CStr::from_ptr(ptr) }
                        .to_string_lossy()
                        .trim()
                        .to_string();
                    if !v.is_empty() {
                        attrs.push((name.clone(), v));
                    }
                }
            }
        }
        unsafe { sys::OGR_F_Destroy(feat) };

        bounds.west = bounds.west.min(env.MinX);
        bounds.south = bounds.south.min(env.MinY);
        bounds.east = bounds.east.max(env.MaxX);
        bounds.north = bounds.north.max(env.MaxY);

        *next_id += 1;
        features.push(VectorFeature {
            id: *next_id,
            source_layer: input.source_layer.clone(),
            kind,
            points_merc,
            lines_merc,
            polygons_merc,
            min_mx,
            min_my,
            max_mx,
            max_my,
            attrs,
        });
    }
    Ok(features)
}

/// Evaluate a Mapbox GL Style filter expression against a feature's string attributes.
pub fn eval_mapbox_filter(filter: &serde_json::Value, attrs: &[(String, String)]) -> bool {
    let Some(arr) = filter.as_array() else {
        return true;
    };
    let Some(op) = arr.first().and_then(|v| v.as_str()) else {
        return true;
    };
    let get_attr = |k: &str| -> Option<&str> {
        attrs
            .iter()
            .find(|(ak, _)| ak.eq_ignore_ascii_case(k))
            .map(|(_, av)| av.as_str())
    };
    let val_eq = |a: &str, v: &serde_json::Value| -> bool {
        if let Some(s) = v.as_str() {
            a == s
        } else if let Some(n) = v.as_i64() {
            a == n.to_string()
        } else if let Some(f) = v.as_f64() {
            a.parse::<f64>().is_ok_and(|af| (af - f).abs() < 1e-9)
        } else if let Some(b) = v.as_bool() {
            a.eq_ignore_ascii_case(if b { "true" } else { "false" })
        } else {
            false
        }
    };

    match op {
        "all" => arr[1..].iter().all(|sub| eval_mapbox_filter(sub, attrs)),
        "any" => arr[1..].iter().any(|sub| eval_mapbox_filter(sub, attrs)),
        "!" => arr.get(1).is_none_or(|sub| !eval_mapbox_filter(sub, attrs)),
        "has" => arr
            .get(1)
            .and_then(|v| v.as_str())
            .is_some_and(|k| get_attr(k).is_some()),
        "!has" => arr
            .get(1)
            .and_then(|v| v.as_str())
            .is_none_or(|k| get_attr(k).is_none()),
        "==" => match (arr.get(1).and_then(|v| v.as_str()), arr.get(2)) {
            (Some(k), Some(v)) => get_attr(k).is_some_and(|a| val_eq(a, v)),
            _ => true,
        },
        "!=" => match (arr.get(1).and_then(|v| v.as_str()), arr.get(2)) {
            (Some(k), Some(v)) => get_attr(k).is_none_or(|a| !val_eq(a, v)),
            _ => true,
        },
        "in" => match arr.get(1).and_then(|v| v.as_str()) {
            Some(k) => get_attr(k).is_some_and(|a| arr[2..].iter().any(|v| val_eq(a, v))),
            None => true,
        },
        "!in" => match arr.get(1).and_then(|v| v.as_str()) {
            Some(k) => get_attr(k).is_none_or(|a| !arr[2..].iter().any(|v| val_eq(a, v))),
            None => true,
        },
        _ => true,
    }
}

fn parse_css_color(spec: &str, opacity: f64) -> [u8; 4] {
    let s = spec.trim();
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            ) {
                return [r, g, b, alpha];
            }
        } else if hex.len() == 3 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..1], 16),
                u8::from_str_radix(&hex[1..2], 16),
                u8::from_str_radix(&hex[2..3], 16),
            ) {
                return [r * 17, g * 17, b * 17, alpha];
            }
        }
    }
    [245, 158, 11, alpha]
}

#[inline]
fn blend_pixel(rgba: &mut [u8], size: i32, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || x >= size || y < 0 || y >= size || color[3] == 0 {
        return;
    }
    let idx = ((y * size + x) * 4) as usize;
    let sa = color[3] as f32 / 255.0;
    let da = rgba[idx + 3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return;
    }
    for c in 0..3 {
        let sc = color[c] as f32 / 255.0;
        let dc = rgba[idx + c] as f32 / 255.0;
        let out_c = (sc * sa + dc * da * (1.0 - sa)) / out_a;
        rgba[idx + c] = (out_c * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_thick_line(
    rgba: &mut [u8],
    size: i32,
    mut x0: i32,
    mut y0: i32,
    x1: i32,
    y1: i32,
    width: f64,
    color: [u8; 4],
) {
    let r = ((width - 1.0) * 0.5).round().max(0.0) as i32;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        for oy in -r..=r {
            for ox in -r..=r {
                if ox * ox + oy * oy <= r * r + r {
                    blend_pixel(rgba, size, x0 + ox, y0 + oy, color);
                }
            }
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

fn attr_str(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
        .filter(|s| !s.is_empty())
}

fn extract_text_field(
    layout: Option<&serde_json::Value>,
    attrs: &[(String, String)],
) -> Option<String> {
    let tf = layout?.get("text-field")?;
    if let Some(arr) = tf.as_array() {
        if arr.len() >= 2 && arr[0].as_str() == Some("get") {
            return arr[1].as_str().and_then(|k| attr_str(attrs, k));
        }
    }
    if let Some(s) = tf.as_str() {
        if let Some(inner) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
            return attr_str(attrs, inner);
        }
        return attr_str(attrs, s).or_else(|| (!s.is_empty()).then(|| s.to_string()));
    }
    None
}

fn fold_label_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'A',
        'ç' | 'Ç' => 'C',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'E',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'I',
        'ñ' | 'Ñ' => 'N',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'O',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'U',
        'ý' | 'ÿ' | 'Ý' => 'Y',
        c => c.to_ascii_uppercase(),
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match fold_label_char(ch) {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bitmap_label(
    rgba: &mut [u8],
    size: i32,
    cx: i32,
    cy: i32,
    text: &str,
    scale: i32,
    color: [u8; 4],
    halo: Option<[u8; 4]>,
    halo_w: i32,
) {
    let chars: Vec<char> = text.chars().take(28).collect();
    if chars.is_empty() {
        return;
    }
    let adv = 6 * scale;
    let total_w = chars.len() as i32 * adv - scale;
    let total_h = 7 * scale;
    let x0 = cx - total_w / 2;
    let y0 = cy - total_h / 2;
    if x0 + total_w < 0 || x0 >= size || y0 + total_h < 0 || y0 >= size {
        return;
    }
    let draw_pass = |buf: &mut [u8], c: [u8; 4], ox: i32, oy: i32| {
        for (idx, &ch) in chars.iter().enumerate() {
            let g = glyph_5x7(ch);
            let gx = x0 + idx as i32 * adv + ox;
            for (row, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                blend_pixel(
                                    buf,
                                    size,
                                    gx + col * scale + sx,
                                    y0 + row as i32 * scale + oy + sy,
                                    c,
                                );
                            }
                        }
                    }
                }
            }
        }
    };
    if let (Some(hc), true) = (halo, halo_w > 0) {
        for oy in -halo_w..=halo_w {
            for ox in -halo_w..=halo_w {
                if ox * ox + oy * oy <= halo_w * halo_w + 1 {
                    draw_pass(rgba, hc, ox, oy);
                }
            }
        }
    }
    draw_pass(rgba, color, 0, 0);
}

fn fill_polygon_rings(rgba: &mut [u8], size: i32, rings: &[Vec<(i32, i32)>], color: [u8; 4]) {
    let mut min_y = size;
    let mut max_y = -1;
    for ring in rings {
        for &(_, y) in ring {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    min_y = min_y.max(0);
    max_y = max_y.min(size - 1);
    let mut xs = Vec::with_capacity(32);
    for y in min_y..=max_y {
        xs.clear();
        let yf = y as f64 + 0.5;
        for ring in rings {
            if ring.len() < 3 {
                continue;
            }
            for i in 0..ring.len() {
                let (x0, y0) = ring[i];
                let (x1, y1) = ring[(i + 1) % ring.len()];
                let y0f = y0 as f64;
                let y1f = y1 as f64;
                if (y0f <= yf && y1f > yf) || (y1f <= yf && y0f > yf) {
                    let x = x0 as f64 + (yf - y0f) * (x1 - x0) as f64 / (y1f - y0f);
                    xs.push(x.round() as i32);
                }
            }
        }
        xs.sort_unstable();
        for pair in xs.as_chunks::<2>().0 {
            let x_start = pair[0].max(0);
            let x_end = pair[1].min(size - 1);
            for x in x_start..=x_end {
                blend_pixel(rgba, size, x, y, color);
            }
        }
    }
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(&out[crc_start..]).to_be_bytes());
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut out = Vec::with_capacity(rgba.len() / 8 + 128);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8);
    ihdr.push(6);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    let row_bytes = width as usize * 4;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for y in 0..height as usize {
        let _ = encoder.write_all(&[0]);
        let _ = encoder.write_all(&rgba[y * row_bytes..(y + 1) * row_bytes]);
    }
    let idat = encoder.finish().unwrap_or_default();
    write_png_chunk(&mut out, b"IDAT", &idat);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn decode_rgba_png(png: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    if png.len() < 8 || png[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return None;
    }
    let mut p = 8usize;
    let mut idat = Vec::new();
    while p + 12 <= png.len() {
        let len = u32::from_be_bytes([png[p], png[p + 1], png[p + 2], png[p + 3]]) as usize;
        let ctype = &png[p + 4..p + 8];
        p += 8;
        if p + len + 4 > png.len() {
            return None;
        }
        if ctype == b"IDAT" {
            idat.extend_from_slice(&png[p..p + len]);
        }
        p += len + 4;
    }
    let mut dec = flate2::read::ZlibDecoder::new(&idat[..]);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).ok()?;
    let row = PNG_TILE_SIZE * 4;
    if raw.len() != PNG_TILE_SIZE * (row + 1) {
        return None;
    }
    let mut rgba = Vec::with_capacity(PNG_TILE_SIZE * row);
    for y in 0..PNG_TILE_SIZE {
        let start = y * (row + 1) + 1;
        rgba.extend_from_slice(&raw[start..start + row]);
    }
    Some(rgba)
}

fn encode_raster_tile(rgba: &[u8], fmt: VectorTileFormat, quality: u8) -> Vec<u8> {
    match fmt {
        VectorTileFormat::Webp => crate::imagery::encode_rgba_tile(
            rgba,
            PNG_TILE_SIZE,
            crate::imagery::ImageryTileFormat::Webp,
            quality.clamp(1, 100),
        )
        .unwrap_or_else(|_| encode_rgba_png(PNG_TILE_SIZE as u32, PNG_TILE_SIZE as u32, rgba)),
        _ => encode_rgba_png(PNG_TILE_SIZE as u32, PNG_TILE_SIZE as u32, rgba),
    }
}

fn decode_raster_tile(bytes: &[u8], fmt: VectorTileFormat) -> Option<Vec<u8>> {
    if fmt != VectorTileFormat::Webp {
        return decode_rgba_png(bytes);
    }
    static DEC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = DEC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let vpath = CString::new(format!("/vsimem/ct_vec_dec_{seq}.webp")).ok()?;
    unsafe {
        let fp = sys::VSIFileFromMemBuffer(
            vpath.as_ptr(),
            bytes.as_ptr() as *mut u8,
            bytes.len() as u64,
            0,
        );
        if fp.is_null() {
            return None;
        }
        sys::VSIFCloseL(fp);
        let ds = sys::GDALOpenEx(vpath.as_ptr(), 0x02, ptr::null(), ptr::null(), ptr::null());
        if ds.is_null() {
            sys::VSIUnlink(vpath.as_ptr());
            return None;
        }
        let bands = sys::GDALGetRasterCount(ds);
        let w = sys::GDALGetRasterXSize(ds) as usize;
        let h = sys::GDALGetRasterYSize(ds) as usize;
        if w != PNG_TILE_SIZE || h != PNG_TILE_SIZE || (bands != 3 && bands != 4) {
            sys::GDALClose(ds);
            sys::VSIUnlink(vpath.as_ptr());
            return None;
        }
        let mut rgba = vec![255u8; w * h * 4];
        for b in 1..=bands {
            let rb = sys::GDALGetRasterBand(ds, b);
            let err = sys::GDALRasterIO(
                rb,
                sys::GDALRWFlag::GF_Read,
                0,
                0,
                w as i32,
                h as i32,
                rgba.as_mut_ptr().add((b - 1) as usize) as *mut std::ffi::c_void,
                w as i32,
                h as i32,
                1 as sys::GDALDataType::Type,
                4,
                (w * 4) as i32,
            );
            if err != sys::CPLErr::CE_None {
                sys::GDALClose(ds);
                sys::VSIUnlink(vpath.as_ptr());
                return None;
            }
        }
        sys::GDALClose(ds);
        sys::VSIUnlink(vpath.as_ptr());
        Some(rgba)
    }
}

fn encode_mvt_zoom_tiles(
    features: &[VectorFeature],
    z: u8,
    style: &VectorStyleSpec,
    cfg: &VectorPyramidConfig,
) -> Vec<((u32, u32), Vec<u8>)> {
    let mut tile_index: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, f) in features.iter().enumerate() {
        let (x0, y0, x1, y1) = merc_bounds_to_tile_range(z, f.min_mx, f.min_my, f.max_mx, f.max_my);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                tile_index.entry((tx, ty)).or_default().push(idx);
            }
        }
    }

    let active_layers: Vec<&VectorStyleLayer> = style
        .layers
        .iter()
        .filter(|l| z >= l.minzoom.unwrap_or(0) && z <= l.maxzoom.unwrap_or(24))
        .collect();
    let entries: Vec<((u32, u32), Vec<usize>)> = tile_index.into_iter().collect();
    let max_uncompressed = (cfg.max_tile_size as usize).saturating_mul(2).max(65_536);

    entries
        .into_par_iter()
        .filter_map(|((tx, ty), indices)| {
            let mut encoders: BTreeMap<&str, MvtLayerEncoder<'_>> = BTreeMap::new();
            let scale = (1u64 << z) as f64;
            let ext = MVT_EXTENT as f64;

            for &idx in &indices {
                let f = &features[idx];
                let mut matched_layers: Vec<&str> = Vec::new();
                if active_layers.is_empty() {
                    if style.layers.is_empty() {
                        matched_layers.push(f.source_layer.as_str());
                    }
                } else {
                    for l in &active_layers {
                        let sl = l.source_layer.as_deref().unwrap_or(f.source_layer.as_str());
                        if sl == f.source_layer
                            && l.filter
                                .as_ref()
                                .is_none_or(|flt| eval_mapbox_filter(flt, &f.attrs))
                        {
                            matched_layers.push(sl);
                        }
                    }
                }
                matched_layers.sort_unstable();
                matched_layers.dedup();

                for sl in matched_layers {
                    let enc = encoders
                        .entry(sl)
                        .or_insert_with(|| MvtLayerEncoder::new(sl));
                    if enc.approx_bytes() >= max_uncompressed {
                        continue;
                    }
                    let attr_refs: Vec<(&str, &str)> = f
                        .attrs
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    match f.kind {
                        GeomKind::Point => {
                            let pts: Vec<(i32, i32)> = f
                                .points_merc
                                .iter()
                                .filter_map(|p| {
                                    let px = ((p[0] * scale - tx as f64) * ext).round() as i32;
                                    let py = ((p[1] * scale - ty as f64) * ext).round() as i32;
                                    (-64..=4160)
                                        .contains(&px)
                                        .then_some(())
                                        .filter(|_| (-64..=4160).contains(&py))
                                        .map(|_| (px, py))
                                })
                                .collect();
                            enc.add_multipoint(f.id, &pts, &attr_refs);
                        }
                        GeomKind::Line => {
                            let lines =
                                clip_rings_to_tile(&f.lines_merc, z, tx, ty, cfg.simplification);
                            enc.add_multilinestring(f.id, &lines, &attr_refs);
                        }
                        GeomKind::Polygon => {
                            let mut polys = Vec::with_capacity(f.polygons_merc.len());
                            for poly in &f.polygons_merc {
                                let rings: Vec<Vec<(i32, i32)>> = poly
                                    .iter()
                                    .map(|r| {
                                        r.iter()
                                            .map(|p| {
                                                (
                                                    ((p[0] * scale - tx as f64) * ext).round()
                                                        as i32,
                                                    ((p[1] * scale - ty as f64) * ext).round()
                                                        as i32,
                                                )
                                            })
                                            .collect()
                                    })
                                    .collect();
                                polys.push(rings);
                            }
                            enc.add_multipolygon(f.id, &polys, &attr_refs);
                        }
                    }
                }
            }

            let mut tile_bytes = Vec::new();
            for (_, enc) in encoders {
                tile_bytes.extend_from_slice(&enc.finish_tile());
            }
            if tile_bytes.is_empty() {
                None
            } else {
                Some(((tx, ty), tile_bytes))
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_raster_zoom_tiles(
    features: &[VectorFeature],
    z: u8,
    style: &VectorStyleSpec,
    fmt: VectorTileFormat,
    quality: u8,
    seen_tiles: &HashSet<(u32, u32)>,
    pool: Option<&rayon::ThreadPool>,
    mut on_chunk: impl FnMut(Vec<((u32, u32), Vec<u8>)>, Vec<((u32, u32), Vec<u8>)>) -> Result<()>,
) -> Result<()> {
    if features.is_empty() {
        return Ok(());
    }
    let default_layer = VectorStyleLayer {
        id: "default".to_string(),
        layer_type: "line".to_string(),
        source: None,
        source_layer: None,
        minzoom: None,
        maxzoom: None,
        filter: None,
        layout: None,
        paint: VectorPaintSpec {
            fill_color: Some("#f59e0b".to_string()),
            fill_opacity: Some(0.35),
            fill_outline_color: Some("#f59e0b".to_string()),
            line_color: Some("#f59e0b".to_string()),
            line_width: Some(1.5),
            line_opacity: Some(0.92),
            circle_color: Some("#f59e0b".to_string()),
            circle_radius: Some(3.0),
            circle_opacity: Some(0.92),
            text_color: None,
            text_halo_color: None,
            text_halo_width: None,
        },
    };
    let sl_name = features[0].source_layer.as_str();
    let active_layers: Vec<&VectorStyleLayer> = if style.layers.is_empty() {
        vec![&default_layer]
    } else {
        style
            .layers
            .iter()
            .filter(|l| {
                z >= l.minzoom.unwrap_or(0)
                    && z <= l.maxzoom.unwrap_or(24)
                    && l.source_layer
                        .as_deref()
                        .is_none_or(|sl| sl.eq_ignore_ascii_case(sl_name))
            })
            .collect()
    };
    if active_layers.is_empty() {
        return Ok(());
    }

    let mut tile_index: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, f) in features.iter().enumerate() {
        let (x0, y0, x1, y1) = merc_bounds_to_tile_range(z, f.min_mx, f.min_my, f.max_mx, f.max_my);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                tile_index.entry((tx, ty)).or_default().push(idx);
            }
        }
    }

    enum PreparedKind {
        Fill {
            fill_c: [u8; 4],
            outline_c: Option<[u8; 4]>,
        },
        Circle {
            c: [u8; 4],
            r: i32,
        },
        Symbol {
            text_c: [u8; 4],
            halo_c: Option<[u8; 4]>,
            halo_w: i32,
            scale: i32,
        },
        Line {
            line_c: [u8; 4],
            lw: f64,
        },
    }
    struct PreparedLayer<'a> {
        layer: &'a VectorStyleLayer,
        kind: PreparedKind,
    }
    let prepared_layers: Vec<PreparedLayer<'_>> = active_layers
        .iter()
        .map(|&layer| {
            let kind = match layer.layer_type.as_str() {
                "fill" => PreparedKind::Fill {
                    fill_c: parse_css_color(
                        layer.paint.fill_color.as_deref().unwrap_or("#38bdf8"),
                        layer.paint.fill_opacity.unwrap_or(0.45),
                    ),
                    outline_c: layer
                        .paint
                        .fill_outline_color
                        .as_deref()
                        .map(|oc| parse_css_color(oc, 0.95)),
                },
                "circle" => PreparedKind::Circle {
                    c: parse_css_color(
                        layer.paint.circle_color.as_deref().unwrap_or("#f59e0b"),
                        layer.paint.circle_opacity.unwrap_or(0.92),
                    ),
                    r: layer.paint.circle_radius.unwrap_or(3.0).round().max(1.0) as i32,
                },
                "symbol" => {
                    let text_sz = layer
                        .layout
                        .as_ref()
                        .and_then(|l| l.get("text-size"))
                        .and_then(|v| v.as_f64())
                        .unwrap_or(11.0);
                    PreparedKind::Symbol {
                        text_c: parse_css_color(
                            layer.paint.text_color.as_deref().unwrap_or("#1f2937"),
                            1.0,
                        ),
                        halo_c: layer
                            .paint
                            .text_halo_color
                            .as_deref()
                            .map(|c| parse_css_color(c, 0.95)),
                        halo_w: layer
                            .paint
                            .text_halo_width
                            .unwrap_or(1.5)
                            .round()
                            .clamp(0.0, 3.0) as i32,
                        scale: if text_sz >= 14.0 { 2 } else { 1 },
                    }
                }
                _ => PreparedKind::Line {
                    line_c: parse_css_color(
                        layer.paint.line_color.as_deref().unwrap_or("#f59e0b"),
                        layer.paint.line_opacity.unwrap_or(0.92),
                    ),
                    lw: layer.paint.line_width.unwrap_or(1.5),
                },
            };
            PreparedLayer { layer, kind }
        })
        .collect();

    let entries: Vec<((u32, u32), Vec<usize>)> = tile_index.into_iter().collect();
    let scale = (1u64 << z) as f64;
    let sz = PNG_TILE_SIZE as i32;
    let to_px = |p: &[f64; 2], tx: u32, ty: u32| -> (i32, i32) {
        (
            ((p[0] * scale - tx as f64) * sz as f64).round() as i32,
            ((p[1] * scale - ty as f64) * sz as f64).round() as i32,
        )
    };

    let ring_to_px = |ring: &[[f64; 2]], tx: u32, ty: u32| -> Vec<(i32, i32)> {
        let mut out = Vec::with_capacity(ring.len().min(512));
        for p in ring {
            let pt = to_px(p, tx, ty);
            if out.last().copied() != Some(pt) {
                out.push(pt);
            }
        }
        out
    };

    const RASTER_CHUNK_TILES: usize = 2048;
    for chunk in entries.chunks(RASTER_CHUNK_TILES) {
        let render_chunk = || {
            chunk
                .par_iter()
                .filter_map(|((tx, ty), indices)| {
                    let tx = *tx;
                    let ty = *ty;
                    let mut rgba = vec![0u8; PNG_TILE_SIZE * PNG_TILE_SIZE * 4];
                    let mut drew = false;
                    for pl in &prepared_layers {
                        let layer = pl.layer;
                        for &idx in indices {
                            let f = &features[idx];
                            if let Some(sl) = layer.source_layer.as_deref() {
                                if sl != f.source_layer {
                                    continue;
                                }
                            }
                            if let Some(ref flt) = layer.filter {
                                if !eval_mapbox_filter(flt, &f.attrs) {
                                    continue;
                                }
                            }
                            match pl.kind {
                                PreparedKind::Fill { fill_c, outline_c } => {
                                    for poly in &f.polygons_merc {
                                        let rings: Vec<Vec<(i32, i32)>> =
                                            poly.iter().map(|r| ring_to_px(r, tx, ty)).collect();
                                        fill_polygon_rings(&mut rgba, sz, &rings, fill_c);
                                        drew = true;
                                        if let Some(oc) = outline_c {
                                            for ring in &rings {
                                                for w in ring.windows(2) {
                                                    draw_thick_line(
                                                        &mut rgba, sz, w[0].0, w[0].1, w[1].0,
                                                        w[1].1, 1.0, oc,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                PreparedKind::Circle { c, r } => {
                                    for p in &f.points_merc {
                                        let (cx, cy) = to_px(p, tx, ty);
                                        for oy in -r..=r {
                                            for ox in -r..=r {
                                                if ox * ox + oy * oy <= r * r {
                                                    blend_pixel(&mut rgba, sz, cx + ox, cy + oy, c);
                                                }
                                            }
                                        }
                                        drew = true;
                                    }
                                }
                                PreparedKind::Symbol {
                                    text_c,
                                    halo_c,
                                    halo_w,
                                    scale,
                                } => {
                                    if let Some(text) =
                                        extract_text_field(layer.layout.as_ref(), &f.attrs)
                                    {
                                        for p in &f.points_merc {
                                            let (cx, cy) = to_px(p, tx, ty);
                                            draw_bitmap_label(
                                                &mut rgba, sz, cx, cy, &text, scale, text_c,
                                                halo_c, halo_w,
                                            );
                                            drew = true;
                                        }
                                        for poly in &f.polygons_merc {
                                            let Some(outer) = poly.first() else {
                                                continue;
                                            };
                                            if outer.is_empty() {
                                                continue;
                                            }
                                            let (mut min_x, mut max_x, mut min_y, mut max_y) =
                                                (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
                                            for p in outer {
                                                let (px, py) = to_px(p, tx, ty);
                                                min_x = min_x.min(px);
                                                max_x = max_x.max(px);
                                                min_y = min_y.min(py);
                                                max_y = max_y.max(py);
                                            }
                                            if max_x - min_x >= 16 && max_y - min_y >= 10 {
                                                let cx = (min_x + max_x) / 2;
                                                let cy = (min_y + max_y) / 2;
                                                draw_bitmap_label(
                                                    &mut rgba, sz, cx, cy, &text, scale, text_c,
                                                    halo_c, halo_w,
                                                );
                                                drew = true;
                                            }
                                        }
                                    }
                                }
                                PreparedKind::Line { line_c, lw } => {
                                    for line in &f.lines_merc {
                                        let pts = ring_to_px(line, tx, ty);
                                        for w in pts.windows(2) {
                                            draw_thick_line(
                                                &mut rgba, sz, w[0].0, w[0].1, w[1].0, w[1].1, lw,
                                                line_c,
                                            );
                                            drew = true;
                                        }
                                    }
                                    for poly in &f.polygons_merc {
                                        for ring in poly {
                                            let pts = ring_to_px(ring, tx, ty);
                                            for w in pts.windows(2) {
                                                draw_thick_line(
                                                    &mut rgba, sz, w[0].0, w[0].1, w[1].0, w[1].1,
                                                    lw, line_c,
                                                );
                                                drew = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !drew {
                        return None;
                    }
                    if seen_tiles.contains(&(tx, ty)) {
                        Some((true, (tx, ty), rgba))
                    } else {
                        Some((false, (tx, ty), encode_raster_tile(&rgba, fmt, quality)))
                    }
                })
                .collect::<Vec<_>>()
        };
        let rendered = match pool {
            Some(p) => p.install(render_chunk),
            None => render_chunk(),
        };
        if rendered.is_empty() {
            continue;
        }
        let (mut fresh_enc, mut border_rgba) = (Vec::new(), Vec::new());
        for (is_border, coord, data) in rendered {
            if is_border {
                border_rgba.push((coord, data));
            } else {
                fresh_enc.push((coord, data));
            }
        }
        on_chunk(fresh_enc, border_rgba)?;
    }
    Ok(())
}

fn load_style(cfg: &VectorPyramidConfig) -> Result<(VectorStyleSpec, Option<String>)> {
    if let Some(ref p) = cfg.style_path {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("Failed to read Mapbox style '{}'", p.display()))?;
        let spec: VectorStyleSpec = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid Mapbox style JSON in '{}'", p.display()))?;
        Ok((spec, Some(raw)))
    } else {
        Ok((VectorStyleSpec::default(), None))
    }
}

/// Build a generic Mapbox-style vector pyramid (`mvt` `.pbf` or styled `png`) in MBTiles or directory format.
pub fn build_vector_pyramid(cfg: &VectorPyramidConfig) -> Result<VectorPyramidStats> {
    let started = Instant::now();
    if cfg.min_zoom > cfg.max_zoom {
        bail!(
            "--min-zoom ({}) must be <= --max-zoom ({})",
            cfg.min_zoom,
            cfg.max_zoom
        );
    }

    let (style, raw_style_json) = load_style(cfg)?;
    let style_dir = cfg
        .style_path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(""));

    let mut input_specs: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (src_name, src) in &style.sources {
        for tile_p in &src.tiles {
            let candidate = style_dir.join(tile_p);
            let resolved = if tile_p.is_relative()
                && !style_dir.as_os_str().is_empty()
                && (candidate.exists() || !tile_p.exists())
            {
                candidate
            } else {
                tile_p.clone()
            };
            for f in collect_vector_files(&[resolved])? {
                input_specs.push((f, Some(src_name.clone())));
            }
        }
    }
    if !cfg.inputs.is_empty() {
        let override_layer = if cfg.style_path.is_none() {
            Some(cfg.layer_name.clone())
        } else {
            None
        };
        for f in collect_vector_files(&cfg.inputs)? {
            input_specs.push((f, override_layer.clone()));
        }
    }
    if input_specs.is_empty() {
        bail!("No vector input provided (pass -i/--input or sources[*].tiles in --style)");
    }

    let mut inputs = Vec::with_capacity(input_specs.len());
    let mut osm_paths: Vec<PathBuf> = Vec::new();
    for (path, sl) in &input_specs {
        if is_osm_pbf(path) {
            osm_paths.push(path.clone());
        } else {
            inputs.extend(OpenedVectorInput::open_all(
                path,
                sl.as_deref(),
                &style.layers,
                cfg.min_zoom,
                cfg.max_zoom,
            )?);
        }
    }
    if inputs.is_empty() && osm_paths.is_empty() {
        bail!("No vector layers matched the style/zoom range");
    }

    let is_sqlite = cfg.output_format == OutputFormat::Sqlite;
    let mut conn = if is_sqlite {
        if let Some(parent) = cfg.output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        if cfg.output.exists() {
            std::fs::remove_file(&cfg.output)?;
        }
        let c = Connection::open(&cfg.output)?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA page_size = 16384;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS metadata (name TEXT PRIMARY KEY, value TEXT);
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
        if cfg.output.exists() {
            std::fs::remove_dir_all(&cfg.output)?;
        }
        std::fs::create_dir_all(&cfg.output)?;
        None
    };

    let pool = cfg
        .workers
        .filter(|&w| w > 0)
        .map(|w| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(w)
                .build()
                .context("Failed to build vector pyramid rayon thread pool")
        })
        .transpose()?;

    let mut total_features = 0u64;
    let mut bounds = GeoBounds::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let mut seen_by_z: Vec<HashSet<(u32, u32)>> = vec![HashSet::new(); (cfg.max_zoom as usize) + 1];
    let mut layer_names: HashSet<String> = HashSet::new();
    let ext = match cfg.tile_format {
        VectorTileFormat::Mvt => "pbf",
        VectorTileFormat::Png => "png",
        VectorTileFormat::Webp => "webp",
    };

    enum SourceBatch {
        Ogr(OpenedVectorInput),
        Osm(PathBuf),
    }
    let osm_filter = if osm_paths.is_empty() {
        OsmTagFilter::default()
    } else {
        osm_filter_from_style(&style, &cfg.layer_name, cfg.min_zoom, cfg.max_zoom)
    };
    let all_sources: Vec<SourceBatch> = inputs
        .into_iter()
        .map(SourceBatch::Ogr)
        .chain(osm_paths.into_iter().map(SourceBatch::Osm))
        .collect();
    let total_sources = all_sources.len();

    for (file_idx, src) in all_sources.iter().enumerate() {
        let t0 = Instant::now();
        let (src_path, features): (&Path, Vec<VectorFeature>) = match src {
            SourceBatch::Ogr(input) => {
                layer_names.insert(input.source_layer.clone());
                let feats =
                    read_vector_features(input, cfg, &style, &mut total_features, &mut bounds)?;
                (&input.path, feats)
            }
            SourceBatch::Osm(p) => {
                let osm_bb = cfg.bbox.map(|b| OsmBbox {
                    west: b.west,
                    south: b.south,
                    east: b.east,
                    north: b.north,
                });
                let raw_feats = read_osm_pbf(p, &osm_filter, osm_bb)?;
                let mut vec_feats = Vec::with_capacity(raw_feats.len());
                for f in raw_feats {
                    total_features += 1;
                    layer_names.insert(f.source_layer.clone());
                    if let Some(vf) = osm_feature_to_vector(f, total_features, &mut bounds) {
                        vec_feats.push(vf);
                    }
                }
                (p.as_path(), vec_feats)
            }
        };
        if features.is_empty() {
            continue;
        }

        let mut file_tiles = 0u64;
        for z in cfg.min_zoom..=cfg.max_zoom {
            let tms_max = (1u32 << z) - 1;
            match cfg.tile_format {
                VectorTileFormat::Mvt => {
                    let encoded = match pool.as_ref() {
                        Some(p) => p.install(|| encode_mvt_zoom_tiles(&features, z, &style, cfg)),
                        None => encode_mvt_zoom_tiles(&features, z, &style, cfg),
                    };
                    if encoded.is_empty() {
                        continue;
                    }
                    let (mut fresh, mut border) = (Vec::new(), Vec::new());
                    for (c, raw) in encoded {
                        if seen_by_z[z as usize].contains(&c) {
                            border.push((c, raw));
                        } else {
                            fresh.push((c, raw));
                        }
                    }
                    let gzip = cfg.gzip;
                    let max_sz = cfg.max_tile_size as usize;
                    let compress_fn = |items: Vec<((u32, u32), Vec<u8>)>| {
                        items
                            .into_par_iter()
                            .filter_map(|(coord, raw)| {
                                let data = if gzip {
                                    gzip_compress(&raw, DEFAULT_GZIP_LEVEL).ok()?
                                } else {
                                    raw
                                };
                                (data.len() <= max_sz).then_some((coord, data))
                            })
                            .collect::<Vec<_>>()
                    };
                    let comp_fresh = match pool.as_ref() {
                        Some(p) => p.install(|| compress_fn(fresh)),
                        None => compress_fn(fresh),
                    };
                    if let Some(ref mut c) = conn {
                        let tx = c.unchecked_transaction()?;
                        {
                            let mut ins = tx.prepare_cached(
                                "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1,?2,?3,?4)",
                            )?;
                            for ((tx_c, ty_c), data) in &comp_fresh {
                                ins.execute(params![
                                    z as i64,
                                    *tx_c as i64,
                                    (tms_max - *ty_c) as i64,
                                    data
                                ])?;
                                seen_by_z[z as usize].insert((*tx_c, *ty_c));
                                file_tiles += 1;
                            }
                            if !border.is_empty() {
                                let mut sel = tx.prepare_cached(
                                    "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                                )?;
                                for ((tx_c, ty_c), raw) in border {
                                    let tms_y = tms_max - ty_c;
                                    let prev: Option<Vec<u8>> = sel
                                        .query_row(
                                            params![z as i64, tx_c as i64, tms_y as i64],
                                            |r| r.get(0),
                                        )
                                        .ok();
                                    let mut combined = match prev {
                                        Some(p) if gzip => gzip_decompress(&p).unwrap_or_default(),
                                        Some(p) => p,
                                        None => Vec::new(),
                                    };
                                    combined.extend_from_slice(&raw);
                                    let out = if gzip {
                                        gzip_compress(&combined, DEFAULT_GZIP_LEVEL)?
                                    } else {
                                        combined
                                    };
                                    if out.len() <= max_sz {
                                        ins.execute(params![
                                            z as i64,
                                            tx_c as i64,
                                            tms_y as i64,
                                            &out
                                        ])?;
                                        file_tiles += 1;
                                    }
                                }
                            }
                        }
                        tx.commit()?;
                    } else {
                        for ((tx_c, ty_c), data) in comp_fresh {
                            let tp = cfg
                                .output
                                .join(z.to_string())
                                .join(tx_c.to_string())
                                .join(format!("{ty_c}.{ext}"));
                            if let Some(p) = tp.parent() {
                                std::fs::create_dir_all(p)?;
                            }
                            std::fs::write(&tp, &data)?;
                            seen_by_z[z as usize].insert((tx_c, ty_c));
                            file_tiles += 1;
                        }
                        for ((tx_c, ty_c), raw) in border {
                            let tp = cfg
                                .output
                                .join(z.to_string())
                                .join(tx_c.to_string())
                                .join(format!("{ty_c}.{ext}"));
                            let mut combined = match std::fs::read(&tp).ok() {
                                Some(p) if gzip => gzip_decompress(&p).unwrap_or_default(),
                                Some(p) => p,
                                None => Vec::new(),
                            };
                            combined.extend_from_slice(&raw);
                            let out = if gzip {
                                gzip_compress(&combined, DEFAULT_GZIP_LEVEL)?
                            } else {
                                combined
                            };
                            if out.len() <= max_sz {
                                std::fs::write(&tp, &out)?;
                                file_tiles += 1;
                            }
                        }
                    }
                }
                VectorTileFormat::Png | VectorTileFormat::Webp => {
                    let fmt = cfg.tile_format;
                    let quality = cfg.quality;
                    let pool_ref = pool.as_ref();
                    let mut newly_seen: Vec<(u32, u32)> = Vec::new();
                    render_raster_zoom_tiles(
                        &features,
                        z,
                        &style,
                        fmt,
                        quality,
                        &seen_by_z[z as usize],
                        pool_ref,
                        |enc_fresh, border| {
                            if let Some(ref mut c) = conn {
                                let tx = c.unchecked_transaction()?;
                                {
                                    let mut ins = tx.prepare_cached(
                                        "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1,?2,?3,?4)",
                                    )?;
                                    for ((tx_c, ty_c), enc) in &enc_fresh {
                                        ins.execute(params![
                                            z as i64,
                                            *tx_c as i64,
                                            (tms_max - *ty_c) as i64,
                                            enc
                                        ])?;
                                        newly_seen.push((*tx_c, *ty_c));
                                        file_tiles += 1;
                                    }
                                    if !border.is_empty() {
                                        let mut sel = tx.prepare_cached(
                                            "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                                        )?;
                                        type BorderBlendItem = (u32, u32, Vec<u8>, Option<Vec<u8>>);
                                        let items: Vec<BorderBlendItem> = border
                                            .into_iter()
                                            .map(|((tx_c, ty_c), rgba)| {
                                                let tms_y = tms_max - ty_c;
                                                let prev = sel
                                                    .query_row(
                                                        params![
                                                            z as i64,
                                                            tx_c as i64,
                                                            tms_y as i64
                                                        ],
                                                        |r| r.get::<_, Vec<u8>>(0),
                                                    )
                                                    .ok();
                                                (tx_c, tms_y, rgba, prev)
                                            })
                                            .collect();
                                        let blend_work = |rows: Vec<BorderBlendItem>| {
                                            rows.into_par_iter()
                                                .map(|(tx_c, tms_y, rgba, prev)| {
                                                    let merged = if let Some(mut base) = prev
                                                        .and_then(|b| decode_raster_tile(&b, fmt))
                                                    {
                                                        for (i, px) in rgba
                                                            .as_chunks::<4>()
                                                            .0
                                                            .iter()
                                                            .enumerate()
                                                        {
                                                            if px[3] > 0 {
                                                                let y = (i / PNG_TILE_SIZE) as i32;
                                                                let x = (i % PNG_TILE_SIZE) as i32;
                                                                blend_pixel(
                                                                    &mut base,
                                                                    PNG_TILE_SIZE as i32,
                                                                    x,
                                                                    y,
                                                                    [px[0], px[1], px[2], px[3]],
                                                                );
                                                            }
                                                        }
                                                        base
                                                    } else {
                                                        rgba
                                                    };
                                                    (
                                                        tx_c,
                                                        tms_y,
                                                        encode_raster_tile(&merged, fmt, quality),
                                                    )
                                                })
                                                .collect::<Vec<_>>()
                                        };
                                        let enc_border = match pool_ref {
                                            Some(p) => p.install(|| blend_work(items)),
                                            None => blend_work(items),
                                        };
                                        for (tx_c, tms_y, enc) in &enc_border {
                                            ins.execute(params![
                                                z as i64,
                                                *tx_c as i64,
                                                *tms_y as i64,
                                                enc
                                            ])?;
                                            file_tiles += 1;
                                        }
                                    }
                                }
                                tx.commit()?;
                            } else {
                                for ((tx_c, ty_c), enc) in enc_fresh {
                                    let tp = cfg
                                        .output
                                        .join(z.to_string())
                                        .join(tx_c.to_string())
                                        .join(format!("{ty_c}.{ext}"));
                                    if let Some(p) = tp.parent() {
                                        std::fs::create_dir_all(p)?;
                                    }
                                    std::fs::write(&tp, &enc)?;
                                    newly_seen.push((tx_c, ty_c));
                                    file_tiles += 1;
                                }
                                if !border.is_empty() {
                                    let dir_work =
                                        |rows: Vec<((u32, u32), Vec<u8>)>| -> Result<u64> {
                                            rows.into_par_iter()
                                                .try_fold(
                                                    || 0u64,
                                                    |acc, ((tx_c, ty_c), rgba)| -> Result<u64> {
                                                        let tp = cfg
                                                            .output
                                                            .join(z.to_string())
                                                            .join(tx_c.to_string())
                                                            .join(format!("{ty_c}.{ext}"));
                                                        let prev_rgba =
                                                            std::fs::read(&tp).ok().and_then(|b| {
                                                                decode_raster_tile(&b, fmt)
                                                            });
                                                        let merged =
                                                            if let Some(mut base) = prev_rgba {
                                                                for (i, px) in rgba
                                                                    .as_chunks::<4>()
                                                                    .0
                                                                    .iter()
                                                                    .enumerate()
                                                                {
                                                                    if px[3] > 0 {
                                                                        let y = (i / PNG_TILE_SIZE)
                                                                            as i32;
                                                                        let x = (i % PNG_TILE_SIZE)
                                                                            as i32;
                                                                        blend_pixel(
                                                                            &mut base,
                                                                            PNG_TILE_SIZE as i32,
                                                                            x,
                                                                            y,
                                                                            [
                                                                                px[0], px[1],
                                                                                px[2], px[3],
                                                                            ],
                                                                        );
                                                                    }
                                                                }
                                                                base
                                                            } else {
                                                                rgba
                                                            };
                                                        let enc = encode_raster_tile(
                                                            &merged, fmt, quality,
                                                        );
                                                        std::fs::write(&tp, &enc)?;
                                                        Ok(acc + 1)
                                                    },
                                                )
                                                .try_reduce(|| 0u64, |a, b| Ok(a + b))
                                        };
                                    file_tiles += match pool_ref {
                                        Some(p) => p.install(|| dir_work(border))?,
                                        None => dir_work(border)?,
                                    };
                                }
                            }
                            Ok(())
                        },
                    )?;
                    seen_by_z[z as usize].extend(newly_seen);
                }
            }
        }
        eprintln!(
            "  vector: [{}/{}] '{}' -> {} features, {} tiles in {:.1} s",
            file_idx + 1,
            total_sources,
            src_path.display(),
            features.len(),
            file_tiles,
            t0.elapsed().as_secs_f64()
        );
    }

    if total_features == 0 {
        bail!("No valid vector features found in inputs (check --bbox if specified)");
    }

    let (tiles_written, tile_bytes) = if let Some(ref mut c) = conn {
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get(0))
            .unwrap_or(0);
        let bytes: i64 = c
            .query_row(
                "SELECT COALESCE(SUM(length(tile_data)), 0) FROM tiles",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let name = style.name.clone().unwrap_or_else(|| cfg.layer_name.clone());
        let bounds_s = format!(
            "{:.8},{:.8},{:.8},{:.8}",
            bounds.west, bounds.south, bounds.east, bounds.north
        );
        let (cx, cy) = bounds.center();
        let center_s = format!("{cx:.8},{cy:.8},{}", cfg.max_zoom);
        let mut entries: Vec<(&str, String)> = vec![
            ("name", name),
            (
                "description",
                "Mapbox-style vector tile pyramid generated by cesium-tiler".to_string(),
            ),
            ("version", "1.3".to_string()),
            ("type", "overlay".to_string()),
            ("format", ext.to_string()),
            ("scheme", "tms".to_string()),
            ("minzoom", cfg.min_zoom.to_string()),
            ("maxzoom", cfg.max_zoom.to_string()),
            ("bounds", bounds_s),
            ("center", center_s),
            ("tile_count", count.to_string()),
            ("tile_bytes", bytes.to_string()),
        ];
        if cfg.tile_format == VectorTileFormat::Mvt {
            let vlayers: Vec<serde_json::Value> = layer_names
                .iter()
                .map(|ln| {
                    serde_json::json!({
                        "id": ln,
                        "minzoom": cfg.min_zoom,
                        "maxzoom": cfg.max_zoom,
                    })
                })
                .collect();
            let tj = serde_json::json!({ "vector_layers": vlayers });
            entries.push(("json", tj.to_string()));
        }
        if let Some(raw_style) = raw_style_json {
            entries.push(("style", raw_style));
        }

        let tx = c.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR REPLACE INTO metadata(name, value) VALUES (?1,?2)")?;
            for (k, v) in entries {
                stmt.execute(params![k, v])?;
            }
        }
        tx.commit()?;
        let _ = c.execute_batch("PRAGMA optimize; PRAGMA journal_mode=DELETE;");
        (count.max(0) as u64, bytes.max(0) as u64)
    } else {
        let mut count = 0u64;
        let mut bytes = 0u64;
        fn walk_dir(dir: &Path, ext: &str, count: &mut u64, bytes: &mut u64) -> Result<()> {
            for e in std::fs::read_dir(dir)? {
                let p = e?.path();
                if p.is_dir() {
                    walk_dir(&p, ext, count, bytes)?;
                } else if p.extension().and_then(|s| s.to_str()) == Some(ext) {
                    *count += 1;
                    *bytes += std::fs::metadata(&p)?.len();
                }
            }
            Ok(())
        }
        walk_dir(&cfg.output, ext, &mut count, &mut bytes)?;
        (count, bytes)
    };

    Ok(VectorPyramidStats {
        files_read: total_sources,
        features_processed: total_features,
        tiles_written,
        tile_bytes,
        bounds,
        output_path: cfg.output.clone(),
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapbox_filter_evaluates_logical_and_membership_ops() {
        let attrs = vec![
            ("nature".to_string(), "Autoroute".to_string()),
            ("lanes".to_string(), "4".to_string()),
        ];
        let f1 = serde_json::json!([
            "all",
            ["in", "nature", "Autoroute", "Nationale"],
            ["has", "lanes"]
        ]);
        assert!(eval_mapbox_filter(&f1, &attrs));

        let f2 = serde_json::json!(["==", "nature", "Chemin"]);
        assert!(!eval_mapbox_filter(&f2, &attrs));

        let f3 = serde_json::json!(["!", ["==", "nature", "Chemin"]]);
        assert!(eval_mapbox_filter(&f3, &attrs));
    }

    #[test]
    fn builds_styled_mvt_and_png_pyramids_from_geojson_and_mapbox_style() {
        let tmp = std::env::temp_dir().join("tin_vector_pyramid_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let geojson_path = tmp.join("roads.geojson");
        std::fs::write(
            &geojson_path,
            r#"{
              "type": "FeatureCollection",
              "features": [
                {
                  "type": "Feature",
                  "properties": {"nature": "Autoroute", "name": "A1"},
                  "geometry": {"type": "LineString", "coordinates": [[2.30, 48.85], [2.40, 48.88]]}
                },
                {
                  "type": "Feature",
                  "properties": {"nature": "Chemin", "name": "Sentier"},
                  "geometry": {"type": "LineString", "coordinates": [[2.31, 48.86], [2.35, 48.87]]}
                }
              ]
            }"#,
        )
        .unwrap();

        let style_path = tmp.join("style.json");
        std::fs::write(
            &style_path,
            format!(
                r##"{{
                  "version": 8,
                  "name": "Test Roads",
                  "sources": {{ "roads": {{ "type": "vector", "tiles": [{}] }} }},
                  "layers": [
                    {{
                      "id": "major-roads",
                      "type": "line",
                      "source": "roads",
                      "source-layer": "roads",
                      "minzoom": 10,
                      "maxzoom": 12,
                      "filter": ["==", "nature", "Autoroute"],
                      "paint": {{ "line-color": "#ff6600", "line-width": 2.0 }}
                    }}
                  ]
                }}"##,
                serde_json::to_string(&geojson_path.to_string_lossy()).unwrap()
            ),
        )
        .unwrap();

        // 1. MVT MBTiles
        let mvt_out = tmp.join("roads_mvt.mbtiles");
        let mvt_stats = build_vector_pyramid(&VectorPyramidConfig {
            style_path: Some(style_path.clone()),
            output: mvt_out.clone(),
            output_format: OutputFormat::Sqlite,
            tile_format: VectorTileFormat::Mvt,
            min_zoom: 10,
            max_zoom: 12,
            ..Default::default()
        })
        .unwrap();
        assert!(mvt_stats.tiles_written > 0);
        let conn = Connection::open(&mvt_out).unwrap();
        let fmt: String = conn
            .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fmt, "pbf");

        // 2. Styled PNG MBTiles
        let png_out = tmp.join("roads_png.mbtiles");
        let png_stats = build_vector_pyramid(&VectorPyramidConfig {
            style_path: Some(style_path),
            output: png_out.clone(),
            output_format: OutputFormat::Sqlite,
            tile_format: VectorTileFormat::Png,
            min_zoom: 10,
            max_zoom: 12,
            ..Default::default()
        })
        .unwrap();
        assert!(png_stats.tiles_written > 0);
        let conn_png = Connection::open(&png_out).unwrap();
        let fmt_png: String = conn_png
            .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fmt_png, "png");
        let blob: Vec<u8> = conn_png
            .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(&blob[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
