//! OGR vector dataset discovery, reprojection to WebMercator (`EPSG:3857`), and feature
//! ingestion (with native `.osm.pbf` delegation to `osm`).

use super::{
    GeomKind, VectorFeature, VectorPyramidConfig, VectorStyleLayer, VectorStyleSpec,
    VectorTileFormat,
};
use crate::gdal_io::ensure_gdal_registered;
use crate::mvt::{lat_to_merc_y, lon_to_merc_x};
use crate::tiling::GeoBounds;
use anyhow::{anyhow, bail, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;

const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;

pub(super) struct OpenedVectorInput {
    pub(super) path: PathBuf,
    pub(super) source_layer: String,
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
    pub(super) fn open_all(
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

pub(super) fn collect_vector_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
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

pub(super) fn collect_style_attr_keys(
    layers: &[VectorStyleLayer],
    source_layer: &str,
) -> HashSet<String> {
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

pub(super) fn read_vector_features(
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
