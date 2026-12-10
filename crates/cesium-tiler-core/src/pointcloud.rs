//! Native OGC 3D Tiles 1.1 Point Cloud (`.las` / `.laz` / `.copc.laz` → `.glb` `POINTS`)
//! generator (`cesium-tiler build-pointcloud`).
//!
//! Features:
//! - Pure-Rust LAS 1.0–1.4 & LAZ / COPC binary streaming reader (point formats
//!   0, 1, 2, 3, 6, 7, 8) via the pure-Rust `laz` crate (zero external binaries).
//! - Automatic CRS reprojection (`--source-srs` or LAS WKT VLR → `EPSG:4326` → WGS84 ECEF) +
//!   optional `GeoidModel` orthometric-to-ellipsoidal conversion (`--vertical-datum wgs84`).
//! - Bounded-RAM out-of-core quadtree partitioning (64 ancestor-aligned disk spill shards)
//!   + zero-duplication additive multi-LOD quadtree (`refine: "ADD"`, `.glb` `mode: 0` `POINTS`)
//!     with `POSITION`, `COLOR_0`, and `EXT_mesh_features` + `EXT_structural_metadata`
//!     (`classification` + `intensity`) so `Cesium3DTileStyle` works out of the box.

use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::{ensure_gdal_registered, VerticalDatumMode};
use crate::geoid::GeoidModel;
use crate::gzip_fast::gzip_compress;
use crate::storage::{OutputFormat, SqliteSink, TileSink};
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{bail, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CString;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Configuration for [`build_pointcloud_pyramid`].
#[derive(Debug, Clone)]
pub struct PointCloudConfig {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub output_format: OutputFormat,
    pub source_srs: Option<String>,
    pub leaf_zoom: u8,
    pub lod_levels: u8,
    pub max_points_per_tile: usize,
    pub vertical_datum: VerticalDatumMode,
    pub geoid_grid: Option<PathBuf>,
    pub vertical_shift: f64,
    pub gzip: bool,
    pub compression: crate::meshopt_codec::MeshCompression,
    pub workers: Option<usize>,
}

impl Default for PointCloudConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./output/pointcloud.sqlite"),
            output_format: OutputFormat::Sqlite,
            source_srs: None,
            leaf_zoom: 16,
            lod_levels: 4,
            max_points_per_tile: 65_536,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
            gzip: true,
            compression: crate::meshopt_codec::MeshCompression::Quantize,
            workers: None,
        }
    }
}

/// Summary metrics returned by [`build_pointcloud_pyramid`].
#[derive(Debug, Clone)]
pub struct PointCloudStats {
    pub files_processed: usize,
    pub points_total: u64,
    pub tiles_written: u64,
    pub total_bytes: u64,
    pub bounds: [f64; 4],
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone, Copy)]
struct LasPoint {
    lon: f64,
    lat: f64,
    z_m: f64,
    rgb: [u8; 3],
    classification: u8,
    intensity: u16,
}

#[derive(Debug, Clone)]
struct LasHeader {
    version_minor: u8,
    point_offset: u64,
    point_format: u8,
    is_laszip: bool,
    point_record_len: u16,
    point_count: u64,
    scale: [f64; 3],
    offset: [f64; 3],
    vlr_wkt: Option<String>,
    laz_vlr: Option<Vec<u8>>,
}

fn read_u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn read_i32_le(b: &[u8]) -> i32 {
    i32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
fn read_f64_le(b: &[u8]) -> f64 {
    f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn parse_las_header<R: Read + Seek>(r: &mut R) -> Result<LasHeader> {
    let mut hdr = [0u8; 375];
    r.read_exact(&mut hdr[..227])
        .context("Failed to read LAS public header")?;
    if &hdr[0..4] != b"LASF" {
        bail!("Not a valid LAS/LAZ file (missing 'LASF' magic)");
    }
    let version_major = hdr[24];
    let version_minor = hdr[25];
    if version_major != 1 {
        bail!("Unsupported LAS major version {}", version_major);
    }
    let header_size = read_u16_le(&hdr[94..96]);
    let point_offset = read_u32_le(&hdr[96..100]) as u64;
    let vlr_count = read_u32_le(&hdr[100..104]);
    let raw_fmt = hdr[104];
    let is_laszip = (raw_fmt & 0x80) != 0;
    let point_format = raw_fmt & 0x3F;
    let point_record_len = read_u16_le(&hdr[105..107]);
    let legacy_count = read_u32_le(&hdr[107..111]) as u64;
    let scale = [
        read_f64_le(&hdr[131..139]),
        read_f64_le(&hdr[139..147]),
        read_f64_le(&hdr[147..155]),
    ];
    let offset = [
        read_f64_le(&hdr[155..163]),
        read_f64_le(&hdr[163..171]),
        read_f64_le(&hdr[171..179]),
    ];

    let point_count = if version_minor >= 4 && header_size >= 375 {
        r.read_exact(&mut hdr[227..375])?;
        let ext_count = read_u64_le(&hdr[247..255]);
        if ext_count > 0 {
            ext_count
        } else {
            legacy_count
        }
    } else {
        legacy_count
    };

    // Scan VLRs for OGC WKT CRS (LASF_Projection / 2112) and LASzip (laszip encoded / 22204)
    r.seek(SeekFrom::Start(header_size as u64))?;
    let mut vlr_wkt = None;
    let mut laz_vlr = None;
    for _ in 0..vlr_count {
        let mut vh = [0u8; 54];
        if r.read_exact(&mut vh).is_err() {
            break;
        }
        let user_id = String::from_utf8_lossy(&vh[2..18])
            .trim_end_matches('\0')
            .to_string();
        let record_id = read_u16_le(&vh[18..20]);
        let rec_len = read_u16_le(&vh[20..22]) as usize;
        if user_id == "LASF_Projection" && record_id == 2112 && rec_len > 0 {
            let mut buf = vec![0u8; rec_len];
            r.read_exact(&mut buf)?;
            let s = String::from_utf8_lossy(&buf)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if !s.is_empty() {
                vlr_wkt = Some(s);
            }
        } else if user_id.eq_ignore_ascii_case("laszip encoded")
            && record_id == 22204
            && rec_len > 0
        {
            let mut buf = vec![0u8; rec_len];
            r.read_exact(&mut buf)?;
            laz_vlr = Some(buf);
        } else {
            r.seek(SeekFrom::Current(rec_len as i64))?;
        }
    }
    if is_laszip && laz_vlr.is_none() {
        bail!("LAZ file is missing the required LASzip VLR (record_id 22204)");
    }

    Ok(LasHeader {
        version_minor,
        point_offset,
        point_format,
        is_laszip,
        point_record_len,
        point_count,
        scale,
        offset,
        vlr_wkt,
        laz_vlr,
    })
}

fn collect_las_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            for entry in std::fs::read_dir(p)? {
                let ep = entry?.path();
                if ep.is_dir() {
                    out.extend(collect_las_files(&[ep])?);
                } else if is_las_or_laz(&ep) {
                    out.push(ep);
                }
            }
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            bail!("Point cloud input '{}' does not exist", p.display());
        }
    }
    out.sort();
    Ok(out)
}

fn is_las_or_laz(p: &Path) -> bool {
    let low = p.to_string_lossy().to_ascii_lowercase();
    low.ends_with(".las") || low.ends_with(".laz")
}

fn classification_fallback_rgb(cls: u8, intensity: u16) -> [u8; 3] {
    let shade = ((intensity >> 8) as u8).max(90);
    match cls {
        2 => [166, 124, 82],               // Ground
        3..=5 => [64, shade.max(120), 64], // Vegetation
        6 => [215, 110, 85],               // Building
        9 => [56, 140, 220],               // Water
        _ => [shade, shade, shade],
    }
}

fn stream_las_points<F>(
    path: &Path,
    source_srs: Option<&str>,
    geoid: Option<&GeoidModel>,
    vertical_shift: f64,
    mut on_batch: F,
) -> Result<()>
where
    F: FnMut(&[LasPoint]) -> Result<()>,
{
    let f = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let mut r = BufReader::with_capacity(1024 * 1024, f);
    let hdr = parse_las_header(&mut r)?;
    if hdr.point_count == 0 {
        return Ok(());
    }

    ensure_gdal_registered();
    let srs_str = source_srs
        .map(str::to_string)
        .or_else(|| hdr.vlr_wkt.clone());
    let ct = if let Some(ref srs) = srs_str {
        let c_srs = CString::new(srs.as_str())?;
        unsafe {
            let src = sys::OSRNewSpatialReference(ptr_or_null());
            if sys::OSRSetFromUserInput(src, c_srs.as_ptr()) != 0 {
                sys::OSRDestroySpatialReference(src);
                bail!("Invalid source CRS '{}' for '{}'", srs, path.display());
            }
            sys::OSRSetAxisMappingStrategy(
                src,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
            let dst = sys::OSRNewSpatialReference(ptr_or_null());
            sys::OSRImportFromEPSG(dst, 4326);
            sys::OSRSetAxisMappingStrategy(
                dst,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
            let ct = if sys::OSRIsSame(src, dst) != 0 {
                std::ptr::null_mut()
            } else {
                sys::OCTNewCoordinateTransformation(src, dst)
            };
            sys::OSRDestroySpatialReference(src);
            sys::OSRDestroySpatialReference(dst);
            ct
        }
    } else {
        std::ptr::null_mut()
    };

    let res = (|| -> Result<()> {
        let rlen = hdr.point_record_len as usize;
        if rlen < 20 {
            bail!("Invalid LAS point record length {}", rlen);
        }
        r.seek(SeekFrom::Start(hdr.point_offset))?;

        let (mut laz_decomp, mut raw_reader) = if hdr.is_laszip {
            let vlr_bytes = hdr.laz_vlr.as_deref().context("Missing LASzip VLR")?;
            let vlr = laz::LazVlr::read_from(vlr_bytes).context("Failed to parse LASzip VLR")?;
            let decomp = laz::LasZipDecompressor::new(r, vlr)
                .context("Failed to initialize pure-Rust LAZ decompressor")?;
            (Some(decomp), None)
        } else {
            (None, Some(r))
        };

        let mut batch_pts: Vec<LasPoint> = Vec::with_capacity(8192);
        let mut rec = vec![0u8; rlen];
        let fmt = hdr.point_format;
        let has_rgb_at = match fmt {
            2 => Some(20usize),
            3 | 5 => Some(28usize),
            7 | 8 | 10 => Some(30usize),
            _ => None,
        };
        let is_extended = fmt >= 6 || hdr.version_minor >= 4 && fmt >= 6;

        let mut xs = Vec::with_capacity(8192);
        let mut ys = Vec::with_capacity(8192);
        let mut zs = Vec::with_capacity(8192);
        let mut metas: Vec<([u8; 3], u8, u16)> = Vec::with_capacity(8192);

        for _ in 0..hdr.point_count {
            if let Some(ref mut decomp) = laz_decomp {
                decomp.decompress_one(&mut rec)?;
            } else if let Some(ref mut rr) = raw_reader {
                rr.read_exact(&mut rec)?;
            }
            let x = read_i32_le(&rec[0..4]) as f64 * hdr.scale[0] + hdr.offset[0];
            let y = read_i32_le(&rec[4..8]) as f64 * hdr.scale[1] + hdr.offset[1];
            let z = read_i32_le(&rec[8..12]) as f64 * hdr.scale[2] + hdr.offset[2];
            let intensity = read_u16_le(&rec[12..14]);
            let classification = if is_extended && rlen > 16 {
                rec[16]
            } else if rlen > 15 {
                rec[15] & 0x1F
            } else {
                0
            };
            let rgb = if let Some(off) = has_rgb_at {
                if off + 6 <= rlen {
                    [
                        (read_u16_le(&rec[off..off + 2]) >> 8) as u8,
                        (read_u16_le(&rec[off + 2..off + 4]) >> 8) as u8,
                        (read_u16_le(&rec[off + 4..off + 6]) >> 8) as u8,
                    ]
                } else {
                    classification_fallback_rgb(classification, intensity)
                }
            } else {
                classification_fallback_rgb(classification, intensity)
            };
            xs.push(x);
            ys.push(y);
            zs.push(z);
            metas.push((rgb, classification, intensity));

            if xs.len() >= 8192 {
                flush_point_chunk(
                    &mut xs,
                    &mut ys,
                    &mut zs,
                    &mut metas,
                    ct,
                    geoid,
                    vertical_shift,
                    &mut batch_pts,
                );
                on_batch(&batch_pts)?;
                batch_pts.clear();
            }
        }
        if !xs.is_empty() {
            flush_point_chunk(
                &mut xs,
                &mut ys,
                &mut zs,
                &mut metas,
                ct,
                geoid,
                vertical_shift,
                &mut batch_pts,
            );
            on_batch(&batch_pts)?;
            batch_pts.clear();
        }
        Ok(())
    })();

    if !ct.is_null() {
        unsafe {
            sys::OCTDestroyCoordinateTransformation(ct);
        }
    }
    res
}

#[inline]
fn ptr_or_null() -> *const std::os::raw::c_char {
    std::ptr::null()
}

#[allow(clippy::too_many_arguments)]
fn flush_point_chunk(
    xs: &mut Vec<f64>,
    ys: &mut Vec<f64>,
    zs: &mut Vec<f64>,
    metas: &mut Vec<([u8; 3], u8, u16)>,
    ct: sys::OGRCoordinateTransformationH,
    geoid: Option<&GeoidModel>,
    vertical_shift: f64,
    out: &mut Vec<LasPoint>,
) {
    if !ct.is_null() {
        unsafe {
            sys::OCTTransform(
                ct,
                xs.len() as i32,
                xs.as_mut_ptr(),
                ys.as_mut_ptr(),
                zs.as_mut_ptr(),
            );
        }
    }
    for i in 0..xs.len() {
        let lon = xs[i];
        let lat = ys[i];
        if !lon.is_finite() || !lat.is_finite() || lat.abs() > 90.0 {
            continue;
        }
        let z_m = zs[i] + geoid.map_or(0.0, |g| g.undulation_m(lon, lat)) + vertical_shift;
        let (rgb, classification, intensity) = metas[i];
        out.push(LasPoint {
            lon,
            lat,
            z_m,
            rgb,
            classification,
            intensity,
        });
    }
    xs.clear();
    ys.clear();
    zs.clear();
    metas.clear();
}

#[inline]
fn lon_lat_to_tile_xy(lon: f64, lat: f64, z: u8) -> (u32, u32) {
    let nx = TileCoord::nx(z);
    let ny = TileCoord::ny(z);
    let tx = (((lon + 180.0) / 360.0) * nx as f64)
        .floor()
        .clamp(0.0, (nx - 1) as f64) as u32;
    let ty = (((lat + 90.0) / 180.0) * ny as f64)
        .floor()
        .clamp(0.0, (ny - 1) as f64) as u32;
    (tx, ty)
}

fn encode_pointcloud_glb(
    pts: &[LasPoint],
    center_ecef: [f64; 3],
    compression: crate::meshopt_codec::MeshCompression,
) -> Result<Vec<u8>> {
    use crate::meshopt_codec::{encode_meshopt_vertices, MeshCompression};

    let n = pts.len();
    let quantize = compression != MeshCompression::None;
    let use_meshopt = compression == MeshCompression::Meshopt;
    let mut bin: Vec<u8> = Vec::with_capacity(n * if quantize { 16 } else { 20 });
    let mut fallback_bytes = 0usize;

    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut local_pos: Vec<[f32; 3]> = Vec::with_capacity(n);

    for p in pts {
        let [ex, ey, ez] = geodetic_to_ecef(p.lon, p.lat, p.z_m);
        let gx = (ex - center_ecef[0]) as f32;
        let gy = (ez - center_ecef[2]) as f32;
        let gz = -(ey - center_ecef[1]) as f32;
        pmin[0] = pmin[0].min(gx);
        pmin[1] = pmin[1].min(gy);
        pmin[2] = pmin[2].min(gz);
        pmax[0] = pmax[0].max(gx);
        pmax[1] = pmax[1].max(gy);
        pmax[2] = pmax[2].max(gz);
        local_pos.push([gx, gy, gz]);
    }

    // BufferView 0: POSITION (KHR_mesh_quantization u16x4 normalized or VEC3 f32)
    let (pos_bv_val, pos_acc_val, node_val) = if quantize {
        let max_span = (pmax[0] - pmin[0])
            .max(pmax[1] - pmin[1])
            .max(pmax[2] - pmin[2])
            .max(1e-6);
        let inv_span = 1.0 / max_span;
        let mut qmin = [u16::MAX; 3];
        let mut qmax = [0u16; 3];
        let mut qpos_bytes = Vec::with_capacity(n * 8);
        for &[gx, gy, gz] in &local_pos {
            let qx = (((gx - pmin[0]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
            let qy = (((gy - pmin[1]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
            let qz = (((gz - pmin[2]) * inv_span).clamp(0.0, 1.0) * 65535.0).round() as u16;
            qmin[0] = qmin[0].min(qx);
            qmin[1] = qmin[1].min(qy);
            qmin[2] = qmin[2].min(qz);
            qmax[0] = qmax[0].max(qx);
            qmax[1] = qmax[1].max(qy);
            qmax[2] = qmax[2].max(qz);
            qpos_bytes.extend_from_slice(&qx.to_le_bytes());
            qpos_bytes.extend_from_slice(&qy.to_le_bytes());
            qpos_bytes.extend_from_slice(&qz.to_le_bytes());
            qpos_bytes.extend_from_slice(&0u16.to_le_bytes());
        }
        let pos_bv = if use_meshopt && n > 0 {
            let compressed = encode_meshopt_vertices(&qpos_bytes, n, 8)?;
            let comp_off = bin.len();
            bin.extend_from_slice(&compressed);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let fb_off = fallback_bytes;
            fallback_bytes += qpos_bytes.len();
            json!({
                "buffer": 1,
                "byteOffset": fb_off,
                "byteLength": qpos_bytes.len(),
                "byteStride": 8,
                "target": 34962,
                "extensions": {
                    "EXT_meshopt_compression": {
                        "buffer": 0,
                        "byteOffset": comp_off,
                        "byteLength": compressed.len(),
                        "byteStride": 8,
                        "count": n,
                        "mode": "ATTRIBUTES"
                    }
                }
            })
        } else {
            let off_pos = bin.len();
            bin.extend_from_slice(&qpos_bytes);
            json!({ "buffer": 0, "byteOffset": off_pos, "byteLength": qpos_bytes.len(), "target": 34962, "byteStride": 8 })
        };
        (
            pos_bv,
            json!({ "bufferView": 0, "componentType": 5123, "normalized": true, "count": n, "type": "VEC3", "min": qmin, "max": qmax }),
            json!({ "mesh": 0, "translation": pmin, "scale": [max_span, max_span, max_span] }),
        )
    } else {
        let off_pos = bin.len();
        for &[gx, gy, gz] in &local_pos {
            bin.extend_from_slice(&gx.to_le_bytes());
            bin.extend_from_slice(&gy.to_le_bytes());
            bin.extend_from_slice(&gz.to_le_bytes());
        }
        let len_pos = bin.len() - off_pos;
        (
            json!({ "buffer": 0, "byteOffset": off_pos, "byteLength": len_pos, "target": 34962 }),
            json!({ "bufferView": 0, "componentType": 5126, "count": n, "type": "VEC3", "min": pmin, "max": pmax }),
            json!({ "mesh": 0 }),
        )
    };

    // BufferView 1: COLOR_0 (VEC4 u8 normalized linear RGB per glTF 2.0 spec)
    let mut col_bytes = Vec::with_capacity(n * 4);
    for p in pts {
        let lr = (crate::splats::math::srgb_to_linear(p.rgb[0] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        let lg = (crate::splats::math::srgb_to_linear(p.rgb[1] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        let lb = (crate::splats::math::srgb_to_linear(p.rgb[2] as f32 / 255.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        col_bytes.extend_from_slice(&[lr, lg, lb, 255]);
    }
    let col_bv_val = if use_meshopt && n > 0 {
        let compressed = encode_meshopt_vertices(&col_bytes, n, 4)?;
        let comp_off = bin.len();
        bin.extend_from_slice(&compressed);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        while !fallback_bytes.is_multiple_of(4) {
            fallback_bytes += 1;
        }
        let fb_off = fallback_bytes;
        fallback_bytes += col_bytes.len();
        json!({
            "buffer": 1,
            "byteOffset": fb_off,
            "byteLength": col_bytes.len(),
            "byteStride": 4,
            "target": 34962,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": comp_off,
                    "byteLength": compressed.len(),
                    "byteStride": 4,
                    "count": n,
                    "mode": "ATTRIBUTES"
                }
            }
        })
    } else {
        let off_col = bin.len();
        bin.extend_from_slice(&col_bytes);
        json!({ "buffer": 0, "byteOffset": off_col, "byteLength": col_bytes.len(), "target": 34962 })
    };

    // Group metadata by unique (classification, intensity_bucket) for compact EXT_structural_metadata
    let mut pair_map: HashMap<(u8, u16), u32> = HashMap::new();
    let mut pairs: Vec<(u8, u16)> = Vec::new();
    let mut fids: Vec<u32> = Vec::with_capacity(n);
    for p in pts {
        let key = (p.classification, p.intensity);
        let id = if let Some(&id) = pair_map.get(&key) {
            id
        } else {
            let id = pairs.len() as u32;
            pair_map.insert(key, id);
            pairs.push(key);
            id
        };
        fids.push(id);
    }

    let use_u16 = pairs.len() <= 65_535;
    let off_fid = bin.len();
    if use_u16 {
        for &fid in &fids {
            bin.extend_from_slice(&(fid as u16).to_le_bytes());
        }
    } else {
        for &fid in &fids {
            bin.extend_from_slice(&fid.to_le_bytes());
        }
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_fid = bin.len() - off_fid;

    let off_cls = bin.len();
    for &(cls, _) in &pairs {
        bin.push(cls);
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_cls = pairs.len();

    let off_int = bin.len();
    for &(_, inten) in &pairs {
        bin.extend_from_slice(&inten.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_int = pairs.len() * 2;

    let fid_comp = if use_u16 { 5123 } else { 5125 };
    let extensions_used = if use_meshopt {
        json!([
            "KHR_mesh_quantization",
            "EXT_meshopt_compression",
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    } else if quantize {
        json!([
            "KHR_mesh_quantization",
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    } else {
        json!([
            "KHR_materials_unlit",
            "EXT_mesh_features",
            "EXT_structural_metadata"
        ])
    };
    let buffers = if use_meshopt {
        json!([
            { "byteLength": bin.len() },
            {
                "byteLength": fallback_bytes.max(4),
                "extensions": {
                    "EXT_meshopt_compression": { "fallback": true }
                }
            }
        ])
    } else {
        json!([{ "byteLength": bin.len() }])
    };
    let mut json_val = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-pointcloud" },
        "extensionsUsed": extensions_used,
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": "pointcloud_schema",
                    "classes": {
                        "point": {
                            "properties": {
                                "classification": { "type": "SCALAR", "componentType": "UINT8" },
                                "intensity": { "type": "SCALAR", "componentType": "UINT16" }
                            }
                        }
                    }
                },
                "propertyTables": [{
                    "class": "point",
                    "count": pairs.len(),
                    "properties": {
                        "classification": { "values": 3 },
                        "intensity": { "values": 4 }
                    }
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [node_val],
        "materials": [{
            "pbrMetallicRoughness": {
                "baseColorFactor": [1.0, 1.0, 1.0, 1.0]
            },
            "extensions": {
                "KHR_materials_unlit": {}
            }
        }],
        "meshes": [{
            "primitives": [{
                "mode": 0,
                "material": 0,
                "attributes": {
                    "POSITION": 0,
                    "COLOR_0": 1,
                    "_FEATURE_ID_0": 2
                },
                "extensions": {
                    "EXT_mesh_features": {
                        "featureIds": [{
                            "featureCount": pairs.len(),
                            "attribute": 0,
                            "propertyTable": 0
                        }]
                    }
                }
            }]
        }],
        "buffers": buffers,
        "bufferViews": [
            pos_bv_val,
            col_bv_val,
            { "buffer": 0, "byteOffset": off_fid, "byteLength": len_fid, "target": 34962 },
            { "buffer": 0, "byteOffset": off_cls, "byteLength": len_cls },
            { "buffer": 0, "byteOffset": off_int, "byteLength": len_int }
        ],
        "accessors": [
            pos_acc_val,
            { "bufferView": 1, "componentType": 5121, "normalized": true, "count": n, "type": "VEC4" },
            { "bufferView": 2, "componentType": fid_comp, "count": n, "type": "SCALAR" }
        ]
    });
    if use_meshopt {
        json_val.as_object_mut().unwrap().insert(
            "extensionsRequired".to_string(),
            json!(["KHR_mesh_quantization", "EXT_meshopt_compression"]),
        );
    } else if quantize {
        json_val.as_object_mut().unwrap().insert(
            "extensionsRequired".to_string(),
            json!(["KHR_mesh_quantization"]),
        );
    }

    let mut json_bytes = serde_json::to_vec(&json_val)?;
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(b' ');
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(&0x46546C67u32.to_le_bytes());
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);
    Ok(glb)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PcTileNode {
    bounding_volume: PcRegion,
    geometric_error: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    refine: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transform: Option<[f64; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<PcContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<PcTileNode>,
}

#[derive(Serialize)]
struct PcRegion {
    region: [f64; 6],
}

#[derive(Serialize)]
struct PcContent {
    uri: String,
}

fn bounds_to_region(b: &GeoBounds, min_z: f64, max_z: f64) -> [f64; 6] {
    [
        b.west.to_radians(),
        b.south.to_radians(),
        b.east.to_radians(),
        b.north.to_radians(),
        min_z,
        max_z,
    ]
}

/// Column-major 4×4 ECEF translation matrix placed on content leaf nodes in
/// OGC 3D Tiles 1.1.
///
/// glTF `.glb` vertices are already pre-rotated from ECEF offsets `(dx, dy, dz)`
/// into glTF Y-up `(dx, dz, -dy)` inside [`encode_pointcloud_glb`]. Because CesiumJS
/// applies `Y_UP_TO_Z_UP` (`(gx, gy, gz) -> (gx, -gz, gy)`) automatically to every
/// glTF payload before multiplying by `tile.transform`, putting a pure translation
/// here restores `(cx + dx, cy + dy, cz + dz)` without double-rotating the cloud.
fn tile_ecef_translation_transform(center: [f64; 3]) -> [f64; 16] {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, center[0], center[1],
        center[2], 1.0,
    ]
}

/// Metadata collected for each encoded point-cloud `.glb` tile prior to quadtree
/// assembly in `tileset.json`.
struct PcTileMeta {
    center: [f64; 3],
    region: [f64; 6],
    rel_uri: String,
}

/// Recursively build an OGC 3D Tiles 1.1 `ADD` quadtree node so container tiles with
/// children never hold a `transform` (which would cascade onto descendant tiles), and
/// every content tile lives in a transform-isolated leaf (`geometricError = 0.0`).
fn build_pc_node(
    coord: TileCoord,
    min_z: u8,
    needed: &BTreeSet<TileCoord>,
    tile_map: &BTreeMap<TileCoord, PcTileMeta>,
) -> PcTileNode {
    let mut children: Vec<PcTileNode> = Vec::new();
    let cz = coord.z + 1;
    let cx = coord.x * 2;
    let cy = coord.y * 2;
    for dy in 0..2 {
        for dx in 0..2 {
            let child_coord = TileCoord::new(cz, cx + dx, cy + dy);
            if needed.contains(&child_coord) {
                children.push(build_pc_node(child_coord, min_z, needed, tile_map));
            }
        }
    }

    let mut reg = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut merge_region = |r: [f64; 6]| {
        reg[0] = reg[0].min(r[0]);
        reg[1] = reg[1].min(r[1]);
        reg[2] = reg[2].max(r[2]);
        reg[3] = reg[3].max(r[3]);
        reg[4] = reg[4].min(r[4]);
        reg[5] = reg[5].max(r[5]);
    };
    if let Some(meta) = tile_map.get(&coord) {
        merge_region(meta.region);
    }
    for cn in &children {
        merge_region(cn.bounding_volume.region);
    }

    if let Some(meta) = tile_map.get(&coord) {
        if children.is_empty() {
            PcTileNode {
                bounding_volume: PcRegion {
                    region: meta.region,
                },
                geometric_error: 0.0,
                refine: Some("ADD"),
                transform: Some(tile_ecef_translation_transform(meta.center)),
                content: Some(PcContent {
                    uri: meta.rel_uri.clone(),
                }),
                children: Vec::new(),
            }
        } else {
            let geom_err = 512.0 / (1u64 << coord.z.saturating_sub(min_z).min(12)) as f64;
            let content_leaf = PcTileNode {
                bounding_volume: PcRegion {
                    region: meta.region,
                },
                geometric_error: 0.0,
                refine: Some("ADD"),
                transform: Some(tile_ecef_translation_transform(meta.center)),
                content: Some(PcContent {
                    uri: meta.rel_uri.clone(),
                }),
                children: Vec::new(),
            };
            children.insert(0, content_leaf);
            PcTileNode {
                bounding_volume: PcRegion { region: reg },
                geometric_error: geom_err,
                refine: Some("ADD"),
                transform: None,
                content: None,
                children,
            }
        }
    } else {
        let geom_err = 512.0 / (1u64 << coord.z.saturating_sub(min_z).min(12)) as f64;
        PcTileNode {
            bounding_volume: PcRegion { region: reg },
            geometric_error: geom_err,
            refine: Some("ADD"),
            transform: None,
            content: None,
            children,
        }
    }
}

const NUM_SHARDS: usize = 64;
const SPILL_REC_BYTES: usize = 44;

struct SpillDirGuard(PathBuf);

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[inline]
fn ancestor_shard_index(coord: TileCoord, min_z: u8) -> usize {
    let dz = coord.z.saturating_sub(min_z);
    let ax = coord.x >> dz;
    let ay = coord.y >> dz;
    ((ax.wrapping_mul(73_856_093) ^ ay.wrapping_mul(19_349_663)) as usize) % NUM_SHARDS
}

#[inline]
fn encode_spill_record(buf: &mut Vec<u8>, coord: TileCoord, p: &LasPoint) {
    buf.push(coord.z);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&coord.x.to_le_bytes());
    buf.extend_from_slice(&coord.y.to_le_bytes());
    buf.extend_from_slice(&p.lon.to_le_bytes());
    buf.extend_from_slice(&p.lat.to_le_bytes());
    buf.extend_from_slice(&p.z_m.to_le_bytes());
    buf.extend_from_slice(&p.rgb);
    buf.push(p.classification);
    buf.extend_from_slice(&p.intensity.to_le_bytes());
    buf.extend_from_slice(&[0u8; 2]);
}

#[inline]
fn decode_spill_record(b: &[u8]) -> (TileCoord, LasPoint) {
    let z = b[0];
    let tx = read_u32_le(&b[4..8]);
    let ty = read_u32_le(&b[8..12]);
    let lon = read_f64_le(&b[12..20]);
    let lat = read_f64_le(&b[20..28]);
    let z_m = read_f64_le(&b[28..36]);
    let rgb = [b[36], b[37], b[38]];
    let classification = b[39];
    let intensity = read_u16_le(&b[40..42]);
    (
        TileCoord::new(z, tx, ty),
        LasPoint {
            lon,
            lat,
            z_m,
            rgb,
            classification,
            intensity,
        },
    )
}

/// Build an OGC 3D Tiles 1.1 point cloud pyramid (`.glb` `POINTS` + `EXT_structural_metadata`)
/// from one or more `.las` / `.laz` / `.copc.laz` files using bounded-RAM out-of-core streaming.
pub fn build_pointcloud_pyramid(cfg: &PointCloudConfig) -> Result<PointCloudStats> {
    let t0 = Instant::now();
    if cfg.inputs.is_empty() {
        bail!("build-pointcloud requires at least one .las/.laz input");
    }
    let files = collect_las_files(&cfg.inputs)?;
    if files.is_empty() {
        bail!("No .las/.laz files found in provided inputs");
    }

    let geoid = if cfg.vertical_datum == VerticalDatumMode::Wgs84 || cfg.geoid_grid.is_some() {
        Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
    } else {
        None
    };

    let workers = cfg.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(2).max(1))
            .unwrap_or(4)
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("Failed to create Rayon thread pool")?;

    let leaf_z = cfg.leaf_zoom.max(4);
    let lods = cfg.lod_levels.clamp(1, 6);
    let min_z = leaf_z.saturating_sub(lods - 1);

    // Out-of-core spill directory next to output (auto-removed on drop)
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let spill_base = cfg
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(spill_base)?;
    let spill_dir = spill_base.join(format!(".pc_spill_{}_{}", std::process::id(), stamp));
    std::fs::create_dir_all(&spill_dir)?;
    let _spill_guard = SpillDirGuard(spill_dir.clone());

    let mut shard_paths = Vec::with_capacity(NUM_SHARDS);
    let mut shard_writers = Vec::with_capacity(NUM_SHARDS);
    for s in 0..NUM_SHARDS {
        let sp = spill_dir.join(format!("shard_{s:02}.bin"));
        let f = File::create(&sp)?;
        shard_paths.push(sp);
        shard_writers.push(Mutex::new(BufWriter::with_capacity(64 * 1024, f)));
    }

    let global_idx = AtomicU64::new(0);
    let global_stats = Mutex::new((
        [180.0_f64, 90.0, -180.0, -90.0],
        f64::INFINITY,
        f64::NEG_INFINITY,
        0u64,
    ));

    // Pass 1: Stream all .las/.laz files in parallel into 64 ancestor-aligned disk spill shards
    pool.install(|| {
        files.par_iter().try_for_each(|f| -> Result<()> {
            let mut local_bufs: Vec<Vec<u8>> = (0..NUM_SHARDS)
                .map(|_| Vec::with_capacity(64 * SPILL_REC_BYTES))
                .collect();
            let mut l_bounds = [180.0_f64, 90.0, -180.0, -90.0];
            let mut l_min_z = f64::INFINITY;
            let mut l_max_z = f64::NEG_INFINITY;
            let mut l_count = 0u64;

            stream_las_points(
                f,
                cfg.source_srs.as_deref(),
                geoid.as_deref(),
                cfg.vertical_shift,
                |batch| {
                    let base_idx = global_idx.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    for (offset, p) in batch.iter().enumerate() {
                        let idx = (base_idx + offset as u64) as usize;
                        l_bounds[0] = l_bounds[0].min(p.lon);
                        l_bounds[1] = l_bounds[1].min(p.lat);
                        l_bounds[2] = l_bounds[2].max(p.lon);
                        l_bounds[3] = l_bounds[3].max(p.lat);
                        l_min_z = l_min_z.min(p.z_m);
                        l_max_z = l_max_z.max(p.z_m);
                        l_count += 1;

                        let mut assigned_z = leaf_z;
                        for step in 0..(lods - 1) {
                            let stride = 1usize << ((lods - 1 - step) * 2);
                            if idx.is_multiple_of(stride) {
                                assigned_z = min_z + step;
                                break;
                            }
                        }
                        let (tx, ty) = lon_lat_to_tile_xy(p.lon, p.lat, assigned_z);
                        let coord = TileCoord::new(assigned_z, tx, ty);
                        let shard = ancestor_shard_index(coord, min_z);
                        let buf = &mut local_bufs[shard];
                        encode_spill_record(buf, coord, p);
                        if buf.len() >= 128 * SPILL_REC_BYTES {
                            let mut w = shard_writers[shard].lock().unwrap();
                            w.write_all(buf)?;
                            buf.clear();
                        }
                    }
                    Ok(())
                },
            )?;

            for (shard, buf) in local_bufs.iter_mut().enumerate() {
                if !buf.is_empty() {
                    let mut w = shard_writers[shard].lock().unwrap();
                    w.write_all(buf)?;
                    buf.clear();
                }
            }
            if l_count > 0 {
                let mut gs = global_stats.lock().unwrap();
                gs.0[0] = gs.0[0].min(l_bounds[0]);
                gs.0[1] = gs.0[1].min(l_bounds[1]);
                gs.0[2] = gs.0[2].max(l_bounds[2]);
                gs.0[3] = gs.0[3].max(l_bounds[3]);
                gs.1 = gs.1.min(l_min_z);
                gs.2 = gs.2.max(l_max_z);
                gs.3 += l_count;
            }
            Ok(())
        })
    })?;

    for w in &shard_writers {
        w.lock().unwrap().flush()?;
    }
    drop(shard_writers);

    let (g_bounds, g_min_z, g_max_z, points_total) = *global_stats.lock().unwrap();
    if points_total == 0 {
        bail!("No valid points loaded from point cloud inputs");
    }

    struct EncodedPcTile {
        coord: TileCoord,
        center: [f64; 3],
        min_z: f64,
        max_z: f64,
        payload: Vec<u8>,
    }

    let mut sqlite_sink = match cfg.output_format {
        OutputFormat::Sqlite => Some(SqliteSink::open(&cfg.output)?),
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output)?;
            None
        }
    };

    let mut tile_map: BTreeMap<TileCoord, PcTileMeta> = BTreeMap::new();
    let mut needed_nodes: BTreeSet<TileCoord> = BTreeSet::new();
    let mut total_bytes = 0u64;
    let mut tiles_written = 0u64;

    // Pass 2: Process one shard at a time (bounded RAM) -> parallel GLB encoding -> stream to sink
    for sp in &shard_paths {
        let meta = std::fs::metadata(sp)?;
        if meta.len() == 0 {
            let _ = std::fs::remove_file(sp);
            continue;
        }
        let mut tiles: BTreeMap<TileCoord, Vec<LasPoint>> = BTreeMap::new();
        {
            let f = File::open(sp)?;
            let mut r = BufReader::with_capacity(512 * 1024, f);
            let mut rec = [0u8; SPILL_REC_BYTES];
            loop {
                match r.read_exact(&mut rec) {
                    Ok(()) => {
                        let (coord, p) = decode_spill_record(&rec);
                        let can_keep = coord.z == leaf_z
                            || tiles
                                .get(&coord)
                                .is_none_or(|v| v.len() < cfg.max_points_per_tile);
                        if can_keep {
                            tiles.entry(coord).or_default().push(p);
                        } else {
                            let (ltx, lty) = lon_lat_to_tile_xy(p.lon, p.lat, leaf_z);
                            tiles
                                .entry(TileCoord::new(leaf_z, ltx, lty))
                                .or_default()
                                .push(p);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let _ = std::fs::remove_file(sp);

        let tile_list: Vec<(TileCoord, Vec<LasPoint>)> = tiles.into_iter().collect();
        let encoded: Vec<EncodedPcTile> = pool.install(|| {
            tile_list
                .par_iter()
                .map(|(coord, pts)| {
                    let b = coord.bounds();
                    let (clon, clat) = b.center();
                    let mut t_min_z = f64::INFINITY;
                    let mut t_max_z = f64::NEG_INFINITY;
                    for p in pts {
                        t_min_z = t_min_z.min(p.z_m);
                        t_max_z = t_max_z.max(p.z_m);
                    }
                    let center = geodetic_to_ecef(clon, clat, 0.5 * (t_min_z + t_max_z));
                    let glb = encode_pointcloud_glb(pts, center, cfg.compression)?;
                    let payload = if cfg.gzip {
                        gzip_compress(&glb, 9)?
                    } else {
                        glb
                    };
                    Ok(EncodedPcTile {
                        coord: *coord,
                        center,
                        min_z: t_min_z,
                        max_z: t_max_z,
                        payload,
                    })
                })
                .collect::<Result<Vec<_>>>()
        })?;

        let mut sink_batch: Vec<(TileCoord, Vec<u8>)> = Vec::with_capacity(encoded.len());
        for t in encoded {
            let rel_uri = format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y);
            total_bytes += t.payload.len() as u64;
            tiles_written += 1;
            let b = t.coord.bounds();
            tile_map.insert(
                t.coord,
                PcTileMeta {
                    center: t.center,
                    region: bounds_to_region(&b, t.min_z, t.max_z),
                    rel_uri,
                },
            );
            let mut cur = t.coord;
            needed_nodes.insert(cur);
            while cur.z > min_z {
                cur = TileCoord::new(cur.z - 1, cur.x / 2, cur.y / 2);
                if !needed_nodes.insert(cur) {
                    break;
                }
            }
            if sqlite_sink.is_some() {
                sink_batch.push((t.coord, t.payload));
            } else {
                let p = cfg
                    .output
                    .join(format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y));
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(p, &t.payload)?;
            }
        }
        if let Some(ref mut sink) = sqlite_sink {
            sink.write_batch(sink_batch)?;
        }
    }

    let root_children: Vec<PcTileNode> = needed_nodes
        .iter()
        .copied()
        .filter(|c| c.z == min_z)
        .map(|c| build_pc_node(c, min_z, &needed_nodes, &tile_map))
        .collect();

    let root = json!({
        "asset": { "version": "1.1", "gltfUpAxis": "Y" },
        "geometricError": 2048.0,
        "root": {
            "boundingVolume": {
                "region": bounds_to_region(&GeoBounds::new(g_bounds[0], g_bounds[1], g_bounds[2], g_bounds[3]), g_min_z, g_max_z)
            },
            "geometricError": 1024.0,
            "refine": "ADD",
            "children": root_children
        }
    });
    let tileset_str = serde_json::to_string_pretty(&root)?;

    match cfg.output_format {
        OutputFormat::Dir => {
            std::fs::write(cfg.output.join("tileset.json"), &tileset_str)?;
        }
        OutputFormat::Sqlite => {
            if let Some(mut sink) = sqlite_sink {
                sink.flush()?;
                drop(sink);
            }
            let conn = Connection::open(&cfg.output)?;
            let bounds_csv = format!(
                "{},{},{},{}",
                g_bounds[0], g_bounds[1], g_bounds[2], g_bounds[3]
            );
            for (k, v) in [
                ("name", "tin-3dtiles-pointcloud"),
                ("format", "3dtiles-1.1-glb"),
                ("bounds", bounds_csv.as_str()),
                ("minzoom", &min_z.to_string()),
                ("maxzoom", &leaf_z.to_string()),
                ("tileset.json", tileset_str.as_str()),
            ] {
                conn.execute(
                    "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                    params![k, v],
                )?;
            }
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    Ok(PointCloudStats {
        files_processed: files.len(),
        points_total,
        tiles_written,
        total_bytes,
        bounds: g_bounds,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_pointcloud_3dtiles_from_synthetic_las() {
        let tmp = std::env::temp_dir().join("cesium_pc_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let las_path = tmp.join("sample.las");
        let out_db = tmp.join("pc.sqlite");

        // Write minimal valid LAS 1.2 (Point Format 2 with RGB)
        let mut las = vec![0u8; 227];
        las[0..4].copy_from_slice(b"LASF");
        las[24] = 1;
        las[25] = 2;
        las[94..96].copy_from_slice(&227u16.to_le_bytes());
        las[96..100].copy_from_slice(&227u32.to_le_bytes());
        las[104] = 2;
        las[105..107].copy_from_slice(&26u16.to_le_bytes());
        las[107..111].copy_from_slice(&10u32.to_le_bytes());
        las[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
        las[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
        las[147..155].copy_from_slice(&0.01f64.to_le_bytes());
        for i in 0..10i32 {
            let mut pt = [0u8; 26];
            pt[0..4].copy_from_slice(&(23_000_000 + i * 100).to_le_bytes()); // 2.3 deg lon
            pt[4..8].copy_from_slice(&(488_500_000 + i * 100).to_le_bytes()); // 48.85 deg lat
            pt[8..12].copy_from_slice(&(5000 + i * 100).to_le_bytes()); // 50m..59m
            pt[12..14].copy_from_slice(&1200u16.to_le_bytes());
            pt[15] = 6; // Building
            pt[20..22].copy_from_slice(&50000u16.to_le_bytes());
            pt[22..24].copy_from_slice(&30000u16.to_le_bytes());
            pt[24..26].copy_from_slice(&20000u16.to_le_bytes());
            las.extend_from_slice(&pt);
        }
        std::fs::write(&las_path, las).unwrap();

        let stats = build_pointcloud_pyramid(&PointCloudConfig {
            inputs: vec![las_path],
            output: out_db.clone(),
            output_format: OutputFormat::Sqlite,
            vertical_datum: VerticalDatumMode::Preserve,
            gzip: false,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(stats.points_total, 10);
        assert!(stats.tiles_written >= 1);
        assert!(out_db.exists());
        let conn = Connection::open(&out_db).unwrap();
        let glb: Vec<u8> = conn
            .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json: serde_json::Value = serde_json::from_slice(&glb[20..20 + json_len]).unwrap();
        let used = json["extensionsUsed"].as_array().unwrap();
        assert!(used.iter().any(|v| v == "KHR_mesh_quantization"));
        assert!(used.iter().any(|v| v == "KHR_materials_unlit"));
        assert_eq!(json["meshes"][0]["primitives"][0]["material"], 0);
        assert!(json["materials"][0]["extensions"]["KHR_materials_unlit"].is_object());
        assert_eq!(json["bufferViews"][0]["byteStride"], 8);
        assert!(json["nodes"][0]["scale"].is_array());
        drop(conn);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builds_pointcloud_3dtiles_from_synthetic_laz() {
        use std::io::Cursor;

        let tmp = std::env::temp_dir().join("cesium_pc_laz_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let laz_path = tmp.join("sample.laz");
        let out_db = tmp.join("pc_laz.sqlite");

        // Build LASzip VLR for Point Format 2 (Point10 + Rgb12)
        let items = laz::LazItemRecordBuilder::new()
            .add_item(laz::LazItemType::Point10)
            .add_item(laz::LazItemType::RGB12)
            .build();
        let laz_vlr = laz::LazVlr::from_laz_items(items);
        let mut vlr_bytes = Vec::new();
        laz_vlr.write_to(&mut vlr_bytes).unwrap();

        let point_offset = 227 + 54 + vlr_bytes.len();
        let mut hdr = vec![0u8; 227];
        hdr[0..4].copy_from_slice(b"LASF");
        hdr[24] = 1;
        hdr[25] = 2;
        hdr[94..96].copy_from_slice(&227u16.to_le_bytes());
        hdr[96..100].copy_from_slice(&(point_offset as u32).to_le_bytes());
        hdr[100..104].copy_from_slice(&1u32.to_le_bytes());
        hdr[104] = 2 | 0x80; // Point format 2 + LASzip bit
        hdr[105..107].copy_from_slice(&26u16.to_le_bytes());
        hdr[107..111].copy_from_slice(&12u32.to_le_bytes());
        hdr[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
        hdr[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
        hdr[147..155].copy_from_slice(&0.01f64.to_le_bytes());

        // 54-byte VLR header
        let mut vlr_hdr = [0u8; 54];
        vlr_hdr[2..16].copy_from_slice(b"laszip encoded");
        vlr_hdr[18..20].copy_from_slice(&22204u16.to_le_bytes());
        vlr_hdr[20..22].copy_from_slice(&(vlr_bytes.len() as u16).to_le_bytes());

        let mut full = Vec::new();
        full.extend_from_slice(&hdr);
        full.extend_from_slice(&vlr_hdr);
        full.extend_from_slice(&vlr_bytes);
        let mut cursor = Cursor::new(full);
        cursor.set_position(point_offset as u64);
        {
            let mut comp = laz::LasZipCompressor::new(&mut cursor, laz_vlr).unwrap();
            for i in 0..12i32 {
                let mut pt = [0u8; 26];
                pt[0..4].copy_from_slice(&(23_000_000 + i * 100).to_le_bytes());
                pt[4..8].copy_from_slice(&(488_500_000 + i * 100).to_le_bytes());
                pt[8..12].copy_from_slice(&(5000 + i * 100).to_le_bytes());
                pt[12..14].copy_from_slice(&1500u16.to_le_bytes());
                pt[15] = 2; // Ground
                pt[20..22].copy_from_slice(&40000u16.to_le_bytes());
                pt[22..24].copy_from_slice(&30000u16.to_le_bytes());
                pt[24..26].copy_from_slice(&20000u16.to_le_bytes());
                comp.compress_one(&pt).unwrap();
            }
            comp.done().unwrap();
        }
        std::fs::write(&laz_path, cursor.into_inner()).unwrap();

        let stats = build_pointcloud_pyramid(&PointCloudConfig {
            inputs: vec![laz_path],
            output: out_db.clone(),
            output_format: OutputFormat::Sqlite,
            vertical_datum: VerticalDatumMode::Preserve,
            gzip: false,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(stats.points_total, 12);
        assert!(stats.tiles_written >= 1);
        assert!(out_db.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pointcloud_glb_supports_meshopt_compression() {
        let pts: Vec<LasPoint> = (0..120)
            .map(|i| LasPoint {
                lon: 2.35 + (i as f64) * 1e-5,
                lat: 48.85 + ((i % 10) as f64) * 1e-5,
                z_m: 45.0 + (i as f64) * 0.1,
                rgb: [120, 140, (i % 255) as u8],
                classification: 6,
                intensity: 1000,
            })
            .collect();
        let center = geodetic_to_ecef(2.3506, 48.85005, 50.0);
        let q_glb = encode_pointcloud_glb(
            &pts,
            center,
            crate::meshopt_codec::MeshCompression::Quantize,
        )
        .unwrap();
        let m_glb =
            encode_pointcloud_glb(&pts, center, crate::meshopt_codec::MeshCompression::Meshopt)
                .unwrap();
        assert!(
            m_glb.len() < q_glb.len(),
            "meshopt pointcloud GLB ({}) must be smaller than quantized ({})",
            m_glb.len(),
            q_glb.len()
        );
        let json_len = u32::from_le_bytes(m_glb[12..16].try_into().unwrap()) as usize;
        let json: serde_json::Value = serde_json::from_slice(&m_glb[20..20 + json_len]).unwrap();
        let req = json["extensionsRequired"].as_array().unwrap();
        assert!(req.iter().any(|v| v == "EXT_meshopt_compression"));
        assert_eq!(
            json["buffers"][1]["extensions"]["EXT_meshopt_compression"]["fallback"],
            true
        );
        assert_eq!(
            json["bufferViews"][0]["extensions"]["EXT_meshopt_compression"]["mode"],
            "ATTRIBUTES"
        );
    }

    #[test]
    fn pointcloud_tileset_matrix_chain_matches_true_ecef() {
        let tmp = std::env::temp_dir().join("cesium_pc_matrix_chain_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let las_path = tmp.join("paris_grid.las");
        let mut las = vec![0u8; 227];
        las[0..4].copy_from_slice(b"LASF");
        las[24] = 1;
        las[25] = 2;
        las[94..96].copy_from_slice(&227u16.to_le_bytes());
        las[96..100].copy_from_slice(&227u32.to_le_bytes());
        las[104] = 2;
        las[105..107].copy_from_slice(&26u16.to_le_bytes());
        let mut expected_ecef = Vec::new();
        let n = 64usize;
        las[107..111].copy_from_slice(&(n as u32).to_le_bytes());
        las[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
        las[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
        las[147..155].copy_from_slice(&0.01f64.to_le_bytes());

        for i in 0..n {
            let lon = 2.28 + (i % 8) as f64 * 0.002;
            let lat = 48.85 + (i / 8) as f64 * 0.002;
            let alt = 80.0 + (i % 5) as f64 * 7.5;
            expected_ecef.push(geodetic_to_ecef(lon, lat, alt));
            let mut pt = [0u8; 26];
            pt[0..4].copy_from_slice(&((lon * 1e7).round() as i32).to_le_bytes());
            pt[4..8].copy_from_slice(&((lat * 1e7).round() as i32).to_le_bytes());
            pt[8..12].copy_from_slice(&((alt * 100.0).round() as i32).to_le_bytes());
            pt[15] = 6;
            las.extend_from_slice(&pt);
        }
        std::fs::write(&las_path, las).unwrap();

        let out_db = tmp.join("pc_none.sqlite");
        build_pointcloud_pyramid(&PointCloudConfig {
            inputs: vec![las_path],
            output: out_db.clone(),
            output_format: OutputFormat::Sqlite,
            vertical_datum: VerticalDatumMode::Preserve,
            leaf_zoom: 16,
            lod_levels: 3,
            max_points_per_tile: 8,
            compression: crate::meshopt_codec::MeshCompression::None,
            gzip: false,
            ..Default::default()
        })
        .unwrap();

        let conn = Connection::open(&out_db).unwrap();
        let ts_str: String = conn
            .query_row(
                "SELECT value FROM metadata WHERE name = 'tileset.json'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let ts: serde_json::Value = serde_json::from_str(&ts_str).unwrap();

        fn ident() -> [f64; 16] {
            [
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ]
        }
        fn mul(a: [f64; 16], b: [f64; 16]) -> [f64; 16] {
            let mut out = [0.0; 16];
            for col in 0..4 {
                for row in 0..4 {
                    out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
                }
            }
            out
        }
        fn walk_check(
            node: &serde_json::Value,
            parent_m: [f64; 16],
            conn: &Connection,
            expected: &[[f64; 3]],
            seen: &mut usize,
        ) {
            let local_m = node.get("transform").and_then(|v| v.as_array()).map(|arr| {
                let mut m = [0.0; 16];
                for (i, x) in arr.iter().enumerate() {
                    m[i] = x.as_f64().unwrap();
                }
                m
            });
            let children = node.get("children").and_then(|v| v.as_array());
            if local_m.is_some() {
                assert!(
                    children.is_none_or(|c| c.is_empty()),
                    "nodes with non-empty children must not carry tile.transform"
                );
            }
            let world_m = local_m.map_or(parent_m, |lm| mul(parent_m, lm));
            if let Some(uri) = node
                .get("content")
                .and_then(|c| c.get("uri"))
                .and_then(|u| u.as_str())
            {
                let mut parts = uri.trim_end_matches(".glb").split('/');
                let z: u8 = parts.next().unwrap().parse().unwrap();
                let x: u32 = parts.next().unwrap().parse().unwrap();
                let y: u32 = parts.next().unwrap().parse().unwrap();
                let glb: Vec<u8> = conn
                    .query_row(
                        "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                        rusqlite::params![z, x, y],
                        |r| r.get(0),
                    )
                    .unwrap();
                let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
                let g: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
                let bin_off = 20 + jlen + 8;
                let acc = &g["accessors"][0];
                let cnt = acc["count"].as_u64().unwrap() as usize;
                let bv = &g["bufferViews"][acc["bufferView"].as_u64().unwrap() as usize];
                let off =
                    bin_off + bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let t = g["nodes"][0]["translation"]
                    .as_array()
                    .map(|a| {
                        [
                            a[0].as_f64().unwrap(),
                            a[1].as_f64().unwrap(),
                            a[2].as_f64().unwrap(),
                        ]
                    })
                    .unwrap_or([0.0, 0.0, 0.0]);
                for i in 0..cnt {
                    let b0 = off + i * 12;
                    let gx = f32::from_le_bytes(glb[b0..b0 + 4].try_into().unwrap()) as f64 + t[0];
                    let gy =
                        f32::from_le_bytes(glb[b0 + 4..b0 + 8].try_into().unwrap()) as f64 + t[1];
                    let gz =
                        f32::from_le_bytes(glb[b0 + 8..b0 + 12].try_into().unwrap()) as f64 + t[2];
                    // CesiumJS automatic glTF Y_UP_TO_Z_UP before multiplying by world_m:
                    let (zx, zy, zz) = (gx, -gz, gy);
                    let wx = world_m[0] * zx + world_m[4] * zy + world_m[8] * zz + world_m[12];
                    let wy = world_m[1] * zx + world_m[5] * zy + world_m[9] * zz + world_m[13];
                    let wz = world_m[2] * zx + world_m[6] * zy + world_m[10] * zz + world_m[14];
                    let min_err = expected
                        .iter()
                        .map(|e| {
                            ((wx - e[0]).powi(2) + (wy - e[1]).powi(2) + (wz - e[2]).powi(2)).sqrt()
                        })
                        .fold(f64::INFINITY, f64::min);
                    assert!(
                        min_err < 0.05,
                        "tile {uri} point {i} ECEF error {min_err:.3}m exceeds 5cm"
                    );
                    *seen += 1;
                }
            }
            if let Some(ch) = children {
                for child in ch {
                    walk_check(child, world_m, conn, expected, seen);
                }
            }
        }

        let mut seen = 0usize;
        walk_check(&ts["root"], ident(), &conn, &expected_ecef, &mut seen);
        assert_eq!(seen, n);

        drop(conn);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
