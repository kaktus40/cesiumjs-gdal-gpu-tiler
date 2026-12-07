//! Input file discovery and streaming format readers (`GeoParquet`, `CSV`, `GeoJSON`,
//! `.osm.pbf` via `cesium-osm`) for `build-geocoder`.

use crate::schema::{find_col, log, mapping_str, resolve_fields, Batch, KEYS};
use anyhow::{anyhow, bail, Context, Result};
use arrow::array::{Array, ArrayRef, BinaryArray, LargeBinaryArray, StringArray};
use arrow::datatypes::DataType;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

const SUPPORTED_EXT: &[&str] = &[
    "parquet", "gpkg", "fgb", "geojson", "json", "shp", "csv", "pbf",
];

/// Return lowercase file extension of `p` (empty string if none).
pub(crate) fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Recursively collect all files under `dir` into `out`.
pub(crate) fn rglob(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            rglob(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

/// Expand `inputs` (files or directories) into sorted address source files, ignoring
/// `lien_*` join tables.
pub(crate) fn discover(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for p in inputs {
        if !p.exists() {
            bail!("Input '{}' does not exist", p.display());
        }
        if p.is_dir() {
            let mut all = Vec::new();
            rglob(p, &mut all)?;
            let mut sel: Vec<_> = all
                .into_iter()
                .filter(|f| {
                    SUPPORTED_EXT.contains(&ext_of(f).as_str())
                        && !f
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_lowercase()
                            .starts_with("lien_")
                })
                .collect();
            sel.sort();
            files.extend(sel);
        } else {
            files.push(p.clone());
        }
    }
    if files.is_empty() {
        bail!("No supported address files found");
    }
    Ok(files)
}

/// Return the primary WKB geometry column name if `path` is a GeoParquet file in
/// `EPSG:4326` / `OGC:CRS84`.
pub(crate) fn geoparquet_geom_column(path: &Path) -> Result<Option<String>> {
    if ext_of(path) != "parquet" {
        return Ok(None);
    }
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let Some(geo) = b.schema().metadata().get("geo") else {
        return Ok(None);
    };
    let g: serde_json::Value = serde_json::from_str(geo)?;
    let col = g
        .get("primary_column")
        .and_then(|v| v.as_str())
        .unwrap_or("geometry")
        .to_string();
    let info = g
        .get("columns")
        .and_then(|c| c.get(&col))
        .cloned()
        .unwrap_or_default();
    let enc = info
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("WKB");
    if !enc.eq_ignore_ascii_case("WKB") {
        return Ok(None);
    }
    if let Some(crs) = info.get("crs").filter(|c| !c.is_null()) {
        let id = crs.get("id").cloned().unwrap_or_default();
        let code = match id.get("code") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => String::new(),
        };
        let auth = id
            .get("authority")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_uppercase();
        if !((auth == "EPSG" && code == "4326")
            || (auth == "OGC" && code.eq_ignore_ascii_case("CRS84")))
        {
            return Ok(None);
        }
    }
    Ok(Some(col))
}

/// Return `true` if WKB header `b` encodes a `Polygon` (3) or `MultiPolygon` (6).
fn wkb_is_polygon(b: &[u8]) -> bool {
    if b.len() < 5 {
        return false;
    }
    let le = b[0] == 1;
    let raw_type = if le {
        u32::from_le_bytes([b[1], b[2], b[3], b[4]])
    } else {
        u32::from_be_bytes([b[1], b[2], b[3], b[4]])
    };
    let base = (raw_type & 0xFFFF) % 1000;
    base == 3 || base == 6
}

/// Decode a 2D/Z/M/ZM WKB/EWKB geometry and return its `(lon, lat)` centroid.
fn wkb_point(b: &[u8]) -> (f64, f64) {
    fn parse_geom(b: &[u8], pos: &mut usize, sx: &mut f64, sy: &mut f64, cnt: &mut usize) -> bool {
        if *pos + 5 > b.len() {
            return false;
        }
        let le = b[*pos] == 1;
        *pos += 1;
        let rd32 = |s: &[u8]| {
            let a = [s[0], s[1], s[2], s[3]];
            if le {
                u32::from_le_bytes(a)
            } else {
                u32::from_be_bytes(a)
            }
        };
        let rd64 = |s: &[u8]| {
            let a: [u8; 8] = s[..8].try_into().unwrap();
            if le {
                f64::from_le_bytes(a)
            } else {
                f64::from_be_bytes(a)
            }
        };
        let raw_type = rd32(&b[*pos..*pos + 4]);
        *pos += 4;
        if raw_type & 0x2000_0000 != 0 {
            if *pos + 4 > b.len() {
                return false;
            }
            *pos += 4;
        }
        let has_ewkb_z = (raw_type & 0x8000_0000) != 0;
        let has_ewkb_m = (raw_type & 0x4000_0000) != 0;
        let iso = raw_type & 0xFFFF;
        let base = iso % 1000;
        let dims = 2
            + usize::from(has_ewkb_z || matches!(iso / 1000, 1 | 3))
            + usize::from(has_ewkb_m || matches!(iso / 1000, 2 | 3));
        let stride = dims * 8;

        let read_pts =
            |pos: &mut usize, n: usize, sx: &mut f64, sy: &mut f64, cnt: &mut usize| -> bool {
                let need = n.saturating_mul(stride);
                if *pos + need > b.len() {
                    return false;
                }
                for _ in 0..n {
                    let x = rd64(&b[*pos..*pos + 8]);
                    let y = rd64(&b[*pos + 8..*pos + 16]);
                    if x.is_finite() && y.is_finite() {
                        *sx += x;
                        *sy += y;
                        *cnt += 1;
                    }
                    *pos += stride;
                }
                true
            };

        match base {
            1 => read_pts(pos, 1, sx, sy, cnt),
            2 => {
                if *pos + 4 > b.len() {
                    return false;
                }
                let n = rd32(&b[*pos..*pos + 4]) as usize;
                *pos += 4;
                read_pts(pos, n, sx, sy, cnt)
            }
            3 => {
                if *pos + 4 > b.len() {
                    return false;
                }
                let nr = rd32(&b[*pos..*pos + 4]) as usize;
                *pos += 4;
                for _ in 0..nr {
                    if *pos + 4 > b.len() {
                        return false;
                    }
                    let n = rd32(&b[*pos..*pos + 4]) as usize;
                    *pos += 4;
                    if !read_pts(pos, n, sx, sy, cnt) {
                        return false;
                    }
                }
                true
            }
            4..=7 => {
                if *pos + 4 > b.len() {
                    return false;
                }
                let ng = rd32(&b[*pos..*pos + 4]) as usize;
                *pos += 4;
                for _ in 0..ng {
                    if !parse_geom(b, pos, sx, sy, cnt) {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }

    let mut pos = 0;
    let (mut sx, mut sy, mut cnt) = (0.0, 0.0, 0usize);
    if parse_geom(b, &mut pos, &mut sx, &mut sy, &mut cnt) && cnt > 0 {
        (sx / cnt as f64, sy / cnt as f64)
    } else {
        (f64::NAN, f64::NAN)
    }
}

/// Cast an Arrow column `a` to `Vec<Option<String>>`.
pub(crate) fn to_strings(a: &ArrayRef) -> Result<Vec<Option<String>>> {
    let s = arrow::compute::cast(a, &DataType::Utf8)?;
    let s = s
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| anyhow!("cast to string failed"))?;
    Ok((0..s.len())
        .map(|i| {
            if s.is_null(i) {
                None
            } else {
                Some(s.value(i).to_string())
            }
        })
        .collect())
}

/// Stream an EPSG:4326 GeoParquet file in batches of `batch_rows` into `sink` using
/// column projection and parallel WKB centroid extraction.
pub(crate) fn read_geoparquet(
    path: &Path,
    geom_col: &str,
    overrides: &HashMap<String, String>,
    batch_rows: usize,
    sink: &mut dyn FnMut(Batch) -> Result<()>,
) -> Result<()> {
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let names: Vec<String> = b
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let fields = resolve_fields(&names, overrides)?;
    let id_adr_col = find_col(
        &names,
        &[
            "id_adr",
            "cle_interop",
            "cle_d_interoperabilite",
            "identifiant_adresse",
            "id",
        ],
    );
    let idu_col = find_col(&names, &["idu", "id_parc"]);
    log(&format!(
        "  GeoParquet fast path ({} rows) | mapping: {}",
        b.metadata().file_metadata().num_rows(),
        mapping_str(&fields)
    ));
    let mut wanted: HashSet<&str> = fields.values().flatten().map(|s| s.as_str()).collect();
    wanted.insert(geom_col);
    if let Some(c) = id_adr_col.as_deref() {
        wanted.insert(c);
    }
    if let Some(c) = idu_col.as_deref() {
        wanted.insert(c);
    }
    let sd = b.parquet_schema();
    let roots: Vec<usize> = (0..sd.root_schema().get_fields().len())
        .filter(|&i| wanted.contains(sd.root_schema().get_fields()[i].name()))
        .collect();
    let mask = ProjectionMask::roots(sd, roots);
    let reader = b
        .with_projection(mask)
        .with_batch_size(batch_rows)
        .build()?;
    for rb in reader {
        let rb = rb?;
        let n = rb.num_rows();
        let g = rb
            .column_by_name(geom_col)
            .ok_or_else(|| anyhow!("geometry column missing"))?;
        type GeomPointPoly = ((f64, f64), Option<Vec<u8>>);
        type GeomExtract = ((Vec<f64>, Vec<f64>), Vec<Option<Vec<u8>>>);
        let extract_wkb = |v: &[u8]| (wkb_point(v), wkb_is_polygon(v).then(|| v.to_vec()));
        let ((lon, lat), wkb): GeomExtract =
            if let Some(a) = g.as_any().downcast_ref::<BinaryArray>() {
                let pairs: Vec<GeomPointPoly> = (0..a.len())
                    .into_par_iter()
                    .map(|i| {
                        if a.is_null(i) {
                            ((f64::NAN, f64::NAN), None)
                        } else {
                            extract_wkb(a.value(i))
                        }
                    })
                    .collect();
                pairs.into_iter().unzip()
            } else if let Some(a) = g.as_any().downcast_ref::<LargeBinaryArray>() {
                let pairs: Vec<GeomPointPoly> = (0..a.len())
                    .into_par_iter()
                    .map(|i| {
                        if a.is_null(i) {
                            ((f64::NAN, f64::NAN), None)
                        } else {
                            extract_wkb(a.value(i))
                        }
                    })
                    .collect();
                pairs.into_iter().unzip()
            } else {
                let c = arrow::compute::cast(g, &DataType::Binary)?;
                let a = c.as_any().downcast_ref::<BinaryArray>().unwrap();
                let pairs: Vec<GeomPointPoly> = (0..a.len())
                    .into_par_iter()
                    .map(|i| {
                        if a.is_null(i) {
                            ((f64::NAN, f64::NAN), None)
                        } else {
                            extract_wkb(a.value(i))
                        }
                    })
                    .collect();
                pairs.into_iter().unzip()
            };
        debug_assert_eq!(lon.len(), n);
        let mut cols = Vec::with_capacity(KEYS.len());
        for k in KEYS {
            cols.push(match &fields[k] {
                Some(c) => Some(to_strings(rb.column_by_name(c).unwrap())?),
                None => None,
            });
        }
        let id_adr = match &id_adr_col {
            Some(c) => Some(to_strings(rb.column_by_name(c).unwrap())?),
            None => None,
        };
        let idu = match &idu_col {
            Some(c) => Some(to_strings(rb.column_by_name(c).unwrap())?),
            None => None,
        };
        sink(Batch {
            lon,
            lat,
            cols,
            wkb: Some(wkb),
            id_adr,
            idu,
        })?;
    }
    Ok(())
}

/// Parse an optional float string, returning `f64::NAN` on invalid/missing values.
fn parse_f(s: Option<&str>) -> f64 {
    s.and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(f64::NAN)
}

/// Stream a delimited CSV file (` `, `;`, `\t`, or `|`, auto-detected from line 1) into `sink`
/// in batches of `batch_rows`.
pub(crate) fn read_csv(
    path: &Path,
    overrides: &HashMap<String, String>,
    batch_rows: usize,
    sink: &mut dyn FnMut(Batch) -> Result<()>,
) -> Result<()> {
    let mut head_str = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(File::open(path)?),
        &mut head_str,
    )?;
    let head = head_str.as_bytes();
    let delim = b",;\t|"
        .iter()
        .copied()
        .max_by_key(|d| head.iter().filter(|c| *c == d).count())
        .unwrap();
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delim)
        .flexible(true)
        .from_path(path)?;
    let names: Vec<String> = rdr.headers()?.iter().map(|s| s.to_string()).collect();
    let fields = resolve_fields(&names, overrides)?;
    log(&format!(
        "  CSV layer '{}' | mapping: {}",
        path.display(),
        mapping_str(&fields)
    ));
    let idx = |k: &str| {
        fields[k]
            .as_ref()
            .and_then(|c| names.iter().position(|n| n == c))
    };
    let (ilon, ilat) = (idx("lon"), idx("lat"));
    if ilon.is_none() || ilat.is_none() {
        bail!(
            "CSV '{}': no lon/lat columns found (use --field lon=... --field lat=...)",
            path.display()
        );
    }
    let kidx: Vec<Option<usize>> = KEYS.iter().map(|k| idx(k)).collect();
    let i_id_adr = find_col(
        &names,
        &[
            "id_adr",
            "cle_interop",
            "cle_d_interoperabilite",
            "identifiant_adresse",
            "id",
        ],
    )
    .and_then(|c| names.iter().position(|n| n == &c));
    let i_idu =
        find_col(&names, &["idu", "id_parc"]).and_then(|c| names.iter().position(|n| n == &c));
    let new_batch = || Batch {
        lon: Vec::new(),
        lat: Vec::new(),
        cols: kidx.iter().map(|i| i.map(|_| Vec::new())).collect(),
        wkb: None,
        id_adr: i_id_adr.map(|_| Vec::new()),
        idu: i_idu.map(|_| Vec::new()),
    };
    let mut b = new_batch();
    for rec in rdr.records() {
        let rec = rec?;
        b.lon.push(parse_f(rec.get(ilon.unwrap())));
        b.lat.push(parse_f(rec.get(ilat.unwrap())));
        for (c, i) in b.cols.iter_mut().zip(&kidx) {
            if let (Some(c), Some(i)) = (c, i) {
                c.push(rec.get(*i).filter(|s| !s.is_empty()).map(|s| s.to_string()));
            }
        }
        if let (Some(v), Some(i)) = (&mut b.id_adr, i_id_adr) {
            v.push(rec.get(i).filter(|s| !s.is_empty()).map(|s| s.to_string()));
        }
        if let (Some(v), Some(i)) = (&mut b.idu, i_idu) {
            v.push(rec.get(i).filter(|s| !s.is_empty()).map(|s| s.to_string()));
        }
        if b.len() >= batch_rows {
            sink(std::mem::replace(&mut b, new_batch()))?;
        }
    }
    if b.len() > 0 {
        sink(b)?;
    }
    Ok(())
}

/// Recursively accumulate GeoJSON coordinate pairs to compute a centroid.
fn coords_mean(v: &serde_json::Value, acc: &mut (f64, f64, usize)) {
    if let Some(a) = v.as_array() {
        if a.len() >= 2 && a[0].is_number() && a[1].is_number() {
            acc.0 += a[0].as_f64().unwrap();
            acc.1 += a[1].as_f64().unwrap();
            acc.2 += 1;
        } else {
            a.iter().for_each(|c| coords_mean(c, acc));
        }
    }
}

/// Convert a JSON property value to an optional string.
fn value_str(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        o => Some(o.to_string()),
    }
}

/// Read a GeoJSON `FeatureCollection` from `path` and emit batches of `batch_rows` into `sink`.
pub(crate) fn read_geojson(
    path: &Path,
    overrides: &HashMap<String, String>,
    batch_rows: usize,
    sink: &mut dyn FnMut(Batch) -> Result<()>,
) -> Result<()> {
    let root: serde_json::Value =
        serde_json::from_reader(std::io::BufReader::new(File::open(path)?))
            .with_context(|| format!("parsing GeoJSON '{}'", path.display()))?;
    let feats = root
        .get("features")
        .and_then(|f| f.as_array())
        .ok_or_else(|| anyhow!("not a FeatureCollection"))?;
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for f in feats.iter().take(1000) {
        if let Some(p) = f.get("properties").and_then(|p| p.as_object()) {
            for k in p.keys() {
                if seen.insert(k.clone()) {
                    names.push(k.clone());
                }
            }
        }
    }
    let fields = resolve_fields(&names, overrides)?;
    log(&format!(
        "  GeoJSON '{}' ({} features) | mapping: {}",
        path.display(),
        feats.len(),
        mapping_str(&fields)
    ));
    for chunk in feats.chunks(batch_rows.max(1)) {
        let mut b = Batch {
            lon: Vec::new(),
            lat: Vec::new(),
            wkb: None,
            id_adr: None,
            idu: None,
            cols: KEYS
                .iter()
                .map(|k| fields[k].as_ref().map(|_| Vec::new()))
                .collect(),
        };
        for f in chunk {
            let props = f.get("properties");
            let prop = |c: &Option<String>| {
                c.as_ref()
                    .and_then(|c| props.and_then(|p| p.get(c)))
                    .and_then(value_str)
            };
            let mut acc = (0.0, 0.0, 0usize);
            if let Some(c) = f.get("geometry").and_then(|g| g.get("coordinates")) {
                coords_mean(c, &mut acc);
            }
            let (x, y) = if acc.2 > 0 {
                (acc.0 / acc.2 as f64, acc.1 / acc.2 as f64)
            } else {
                (
                    parse_f(prop(&fields["lon"]).as_deref()),
                    parse_f(prop(&fields["lat"]).as_deref()),
                )
            };
            b.lon.push(x);
            b.lat.push(y);
            for (c, k) in b.cols.iter_mut().zip(KEYS) {
                if let Some(c) = c {
                    c.push(prop(&fields[k]));
                }
            }
        }
        sink(b)?;
    }
    Ok(())
}

/// Encode an exterior WGS84 `[lon, lat]` ring as little-endian WKB `Polygon`.
fn encode_polygon_wkb(pts: &[[f64; 2]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + pts.len() * 16);
    out.push(1u8);
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(pts.len() as u32).to_le_bytes());
    for &[x, y] in pts {
        out.extend_from_slice(&x.to_le_bytes());
        out.extend_from_slice(&y.to_le_bytes());
    }
    out
}

/// Stream an `.osm.pbf` extract using `cesium_osm::read_osm_pbf_batched` (`geocoder_poi`
/// preset) into `sink` in batches of `batch_rows`.
pub(crate) fn read_osm_pbf_batches(
    path: &Path,
    bbox: &Option<Vec<f64>>,
    overrides: &HashMap<String, String>,
    batch_rows: usize,
    sink: &mut dyn FnMut(Batch) -> Result<()>,
) -> Result<()> {
    let osm_bb = bbox.as_ref().map(|b| cesium_osm::OsmBbox {
        west: b[0],
        south: b[1],
        east: b[2],
        north: b[3],
    });
    let osm_keys: Vec<String> = [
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
    let fields = resolve_fields(&osm_keys, overrides)?;
    let mut total_feats = 0usize;
    log(&format!(
        "  OSM PBF '{}' | mapping: {}",
        path.display(),
        mapping_str(&fields)
    ));
    cesium_osm::read_osm_pbf_batched(
        path,
        &cesium_osm::OsmTagFilter::geocoder_poi(),
        osm_bb,
        batch_rows.max(1),
        |chunk| {
            total_feats += chunk.len();
            let mut b = Batch {
                lon: Vec::with_capacity(chunk.len()),
                lat: Vec::with_capacity(chunk.len()),
                cols: KEYS
                    .iter()
                    .map(|k| fields[k].as_ref().map(|_| Vec::with_capacity(chunk.len())))
                    .collect(),
                wkb: Some(Vec::with_capacity(chunk.len())),
                id_adr: None,
                idu: None,
            };
            for f in &chunk {
                let (lon, lat, poly_wkb) = match &f.geom {
                    cesium_osm::OsmGeom::Point([x, y]) => (*x, *y, None),
                    cesium_osm::OsmGeom::Line(pts) if !pts.is_empty() => {
                        let (mut sx, mut sy) = (0.0, 0.0);
                        for [x, y] in pts {
                            sx += *x;
                            sy += *y;
                        }
                        (sx / pts.len() as f64, sy / pts.len() as f64, None)
                    }
                    cesium_osm::OsmGeom::Polygon(pts) if pts.len() >= 4 => {
                        let n = pts.len() - 1;
                        let (mut sx, mut sy) = (0.0, 0.0);
                        for [x, y] in &pts[..n] {
                            sx += *x;
                            sy += *y;
                        }
                        (sx / n as f64, sy / n as f64, Some(encode_polygon_wkb(pts)))
                    }
                    cesium_osm::OsmGeom::MultiPolygon(polys) => {
                        let Some(outer) = polys
                            .first()
                            .and_then(|p| p.first())
                            .filter(|r| r.len() >= 4)
                        else {
                            continue;
                        };
                        let n = outer.len() - 1;
                        let (mut sx, mut sy) = (0.0, 0.0);
                        for [x, y] in &outer[..n] {
                            sx += *x;
                            sy += *y;
                        }
                        (
                            sx / n as f64,
                            sy / n as f64,
                            Some(encode_polygon_wkb(outer)),
                        )
                    }
                    _ => continue,
                };
                b.lon.push(lon);
                b.lat.push(lat);
                if let Some(ref mut w) = b.wkb {
                    w.push(poly_wkb);
                }
                for (c, k) in b.cols.iter_mut().zip(KEYS) {
                    if let Some(col_vec) = c {
                        let val = fields[k].as_ref().and_then(|key| {
                            f.attrs
                                .iter()
                                .find(|(ak, _)| ak == key)
                                .map(|(_, v)| v.clone())
                        });
                        col_vec.push(val);
                    }
                }
            }
            if b.len() > 0 {
                sink(b)?;
            }
            Ok(())
        },
    )?;
    log(&format!(
        "  OSM PBF '{}' finished ({} features)",
        path.display(),
        total_feats
    ));
    Ok(())
}
