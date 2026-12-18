//! LAS / LAZ / COPC / E57 streaming reader helpers for the point-cloud pipeline.
//!
//! Pure-Rust LAS 1.0-1.4 and LAZ/COPC decoding via the `laz` crate, plus CRS
//! reprojection and bounded-RAM chunk flushing. Used by
//! [`crate::pointcloud::build_pointcloud_pyramid`].

use super::{LasHeader, LasPoint};
use crate::gdal_io::ensure_gdal_registered;
use crate::geoid::GeoidModel;
use anyhow::{bail, Context, Result};
use gdal_sys as sys;
use std::ffi::CString;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(crate) fn read_u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
pub(crate) fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
pub(crate) fn read_i32_le(b: &[u8]) -> i32 {
    i32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
pub(crate) fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
pub(crate) fn read_f64_le(b: &[u8]) -> f64 {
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

pub(crate) fn collect_pointcloud_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            for entry in std::fs::read_dir(p)? {
                let ep = entry?.path();
                if ep.is_dir() {
                    out.extend(collect_pointcloud_files(&[ep])?);
                } else if is_pointcloud_input(&ep) {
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

fn is_pointcloud_input(p: &Path) -> bool {
    let low = p.to_string_lossy().to_ascii_lowercase();
    low.ends_with(".las") || low.ends_with(".laz") || low.ends_with(".e57")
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

pub(crate) fn stream_las_points<F>(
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
        let mut metas: Vec<LasPoint> = Vec::with_capacity(8192);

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
            let (return_number, number_of_returns) = if rlen > 14 {
                if is_extended {
                    (rec[14] & 0x0F, (rec[14] >> 4) & 0x0F)
                } else {
                    (rec[14] & 0x07, (rec[14] >> 3) & 0x07)
                }
            } else {
                (0, 0)
            };
            let classification = if is_extended && rlen > 16 {
                rec[16]
            } else if rlen > 15 {
                rec[15] & 0x1F
            } else {
                0
            };
            let user_data = if rlen > 17 { rec[17] } else { 0 };
            let point_source_id = if is_extended && rlen >= 22 {
                read_u16_le(&rec[20..22])
            } else if !is_extended && rlen >= 20 {
                read_u16_le(&rec[18..20])
            } else {
                0
            };
            let gps_time = if is_extended && rlen >= 30 {
                read_f64_le(&rec[22..30])
            } else if !is_extended && matches!(fmt, 1 | 3 | 4 | 5) && rlen >= 28 {
                read_f64_le(&rec[20..28])
            } else {
                0.0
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
            metas.push(LasPoint {
                lon: 0.0,
                lat: 0.0,
                z_m: 0.0,
                rgb,
                classification,
                intensity,
                return_number,
                number_of_returns,
                user_data,
                point_source_id,
                gps_time,
            });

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

/// Unified streaming entry point: dispatches to the LAS/LAZ reader or to the
/// pure-Rust E57 reader based on the file extension.
pub(crate) fn stream_points<F>(
    path: &Path,
    source_srs: Option<&str>,
    geoid: Option<&GeoidModel>,
    vertical_shift: f64,
    on_batch: F,
) -> Result<()>
where
    F: FnMut(&[LasPoint]) -> Result<()>,
{
    let low = path.to_string_lossy().to_ascii_lowercase();
    if low.ends_with(".e57") {
        stream_e57_points(path, source_srs, geoid, vertical_shift, on_batch)
    } else {
        stream_las_points(path, source_srs, geoid, vertical_shift, on_batch)
    }
}

/// Stream points from an ASTM E2807 (`.e57`) file into `LasPoint` batches,
/// mirroring [`stream_las_points`]. Cartesian coordinates are interpreted in
/// the source CRS given by `--source-srs` or by the file's `coordinateMetadata`
/// WKT string, then reprojected to WGS84 (EPSG:4326) via GDAL.
pub(crate) fn stream_e57_points<F>(
    path: &Path,
    source_srs: Option<&str>,
    geoid: Option<&GeoidModel>,
    vertical_shift: f64,
    mut on_batch: F,
) -> Result<()>
where
    F: FnMut(&[LasPoint]) -> Result<()>,
{
    use e57::E57Reader;

    let mut reader = E57Reader::from_file(path)
        .map_err(|e| anyhow::anyhow!("Failed to open E57 '{}': {}", path.display(), e))?;
    let pcs = reader.pointclouds();
    if pcs.is_empty() {
        return Ok(());
    }

    ensure_gdal_registered();
    let srs_str = source_srs
        .map(str::to_string)
        .or_else(|| reader.coordinate_metadata().map(str::to_string))
        .filter(|s| !s.trim().is_empty());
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
        let mut batch_pts: Vec<LasPoint> = Vec::with_capacity(8192);
        for pc in &pcs {
            let mut simple = reader
                .pointcloud_simple(pc)
                .map_err(|e| anyhow::anyhow!("Failed to open E57 point cloud: {}", e))?;
            simple.apply_pose(true);
            simple.spherical_to_cartesian(true);

            let mut xs = Vec::with_capacity(8192);
            let mut ys = Vec::with_capacity(8192);
            let mut zs = Vec::with_capacity(8192);
            let mut metas: Vec<LasPoint> = Vec::with_capacity(8192);

            for pt_res in simple {
                let pt = pt_res.map_err(|e| anyhow::anyhow!("E57 point read error: {}", e))?;
                let (x, y, z) = match pt.cartesian {
                    e57::CartesianCoordinate::Valid { x, y, z } => (x, y, z),
                    e57::CartesianCoordinate::Direction { x, y, z } => (x, y, z),
                    e57::CartesianCoordinate::Invalid => continue,
                };
                if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                    continue;
                }
                let intensity_u16 = pt
                    .intensity
                    .map(|v| (v.clamp(0.0, 1.0) * 65535.0) as u16)
                    .unwrap_or(0);
                let rgb = if let Some(c) = pt.color {
                    [
                        (c.red.clamp(0.0, 1.0) * 255.0) as u8,
                        (c.green.clamp(0.0, 1.0) * 255.0) as u8,
                        (c.blue.clamp(0.0, 1.0) * 255.0) as u8,
                    ]
                } else {
                    classification_fallback_rgb(0, intensity_u16)
                };
                xs.push(x);
                ys.push(y);
                zs.push(z);
                metas.push(LasPoint {
                    rgb,
                    intensity: intensity_u16,
                    ..Default::default()
                });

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

#[allow(clippy::too_many_arguments)]
fn flush_point_chunk(
    xs: &mut Vec<f64>,
    ys: &mut Vec<f64>,
    zs: &mut Vec<f64>,
    metas: &mut Vec<LasPoint>,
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
    // Batch geoid lookup once for the whole chunk (avoids per-point grid re-scan).
    let mut undulations = vec![0.0f64; xs.len()];
    if let Some(g) = geoid {
        g.undulation_batch(xs, ys, &mut undulations);
    }
    for i in 0..xs.len() {
        let lon = xs[i];
        let lat = ys[i];
        if !lon.is_finite() || !lat.is_finite() || lat.abs() > 90.0 {
            continue;
        }
        let z_m = zs[i] + undulations[i] + vertical_shift;
        let mut pt = metas[i];
        pt.lon = lon;
        pt.lat = lat;
        pt.z_m = z_m;
        out.push(pt);
    }
    xs.clear();
    ys.clear();
    zs.clear();
    metas.clear();
}
