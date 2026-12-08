//! Direct GDAL raster reader with per-thread LRU handle cache and spatial grid mosaic
//! (`DirectZoneMosaic`, `DirectZoneReader`, `MultiZoneDirectReader`).

use super::{ImageryScheme, DIRECT_LRU_CAP, GDAL_TYPE_BYTE, JP2_GDAL_FALLBACK_LOCK, OSR_INIT_LOCK};
use crate::gdal_io::ensure_gdal_registered;
use crate::tiling::GeoBounds;
use crate::vrt::DiscoveredSrsGroup;
use anyhow::{anyhow, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use std::collections::HashMap;
use std::ffi::{c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

struct OwnedGdalDs(sys::GDALDatasetH);
impl Drop for OwnedGdalDs {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::GDALClose(self.0) };
        }
    }
}

struct OwnedCt(sys::OGRCoordinateTransformationH);
impl Drop for OwnedCt {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::OCTDestroyCoordinateTransformation(self.0) };
        }
    }
}

/// Build an OGR coordinate transform from `src_def` to `dst_def` (GIS axis order), returning `None`
/// when both spatial reference systems are identical.
fn build_ogr_ct(src_def: &str, dst_def: &str) -> Result<Option<OwnedCt>> {
    ensure_gdal_registered();
    let _guard = OSR_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let c_src = CString::new(src_def)?;
    let c_dst = CString::new(dst_def)?;
    unsafe {
        let src_srs = sys::OSRNewSpatialReference(ptr::null());
        if sys::OSRSetFromUserInput(src_srs, c_src.as_ptr()) != 0 {
            sys::OSRDestroySpatialReference(src_srs);
            return Err(anyhow!("OSRSetFromUserInput failed for '{src_def}'"));
        }
        sys::OSRSetAxisMappingStrategy(
            src_srs,
            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
        );

        let dst_srs = sys::OSRNewSpatialReference(ptr::null());
        if sys::OSRSetFromUserInput(dst_srs, c_dst.as_ptr()) != 0 {
            sys::OSRDestroySpatialReference(src_srs);
            sys::OSRDestroySpatialReference(dst_srs);
            return Err(anyhow!("OSRSetFromUserInput failed for '{dst_def}'"));
        }
        sys::OSRSetAxisMappingStrategy(
            dst_srs,
            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
        );

        let ct = if sys::OSRIsSame(src_srs, dst_srs) == 0 {
            let h_ct = sys::OCTNewCoordinateTransformation(src_srs, dst_srs);
            if h_ct.is_null() {
                sys::OSRDestroySpatialReference(src_srs);
                sys::OSRDestroySpatialReference(dst_srs);
                return Err(anyhow!(
                    "Failed to build coordinate transform '{src_def}' -> '{dst_def}'"
                ));
            }
            Some(OwnedCt(h_ct))
        } else {
            None
        };
        sys::OSRDestroySpatialReference(src_srs);
        sys::OSRDestroySpatialReference(dst_srs);
        Ok(ct)
    }
}

/// Lightweight per-file raster header probed in parallel (no pixel decode, no `OSR`/`libproj` calls).
#[derive(Debug, Clone)]
struct ProbedTileHeader {
    path: PathBuf,
    width: usize,
    height: usize,
    band_count: usize,
    nodata: Option<f64>,
    gt: [f64; 6],
    px_res_native: f64,
}

fn probe_raster_header(path: &Path) -> Result<ProbedTileHeader> {
    let ds = crate::gdal_io::open_raster_readonly(path)?;
    let width = (unsafe { sys::GDALGetRasterXSize(ds) }).max(1) as usize;
    let height = (unsafe { sys::GDALGetRasterYSize(ds) }).max(1) as usize;
    let band_count = (unsafe { sys::GDALGetRasterCount(ds) }).max(1) as usize;
    let mut gt = [0.0_f64; 6];
    let gt_err = unsafe { sys::GDALGetGeoTransform(ds, gt.as_mut_ptr()) };
    let band1 = unsafe { sys::GDALGetRasterBand(ds, 1) };
    let nodata = if !band1.is_null() {
        let mut has_nd: c_int = 0;
        let v = unsafe { sys::GDALGetRasterNoDataValue(band1, &mut has_nd) };
        if has_nd != 0 {
            Some(v)
        } else {
            None
        }
    } else {
        None
    };
    unsafe { sys::GDALClose(ds) };

    if gt_err != sys::CPLErr::CE_None {
        return Err(anyhow!("Missing geotransform in '{}'", path.display()));
    }
    let px_res_native = gt[1].abs().min(gt[5].abs()).max(1e-12);
    Ok(ProbedTileHeader {
        path: path.to_path_buf(),
        width,
        height,
        band_count,
        nodata,
        gt,
        px_res_native,
    })
}

/// Indexed source raster inside a single CRS zone.
#[derive(Debug, Clone)]
pub(super) struct SourceTileInfo {
    path: PathBuf,
    width: usize,
    height: usize,
    band_count: usize,
    nodata: Option<f64>,
    inv_gt: [f64; 6],
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    pub(super) bounds_4326: GeoBounds,
    pub(super) px_res_deg: f64,
}

/// Spatial grid index of all source rasters sharing one native CRS (ordered coarsest -> finest).
pub(crate) struct DirectZoneMosaic {
    pub(super) srs: String,
    pub(super) bounds_4326: GeoBounds,
    pub(super) tiles: Vec<SourceTileInfo>,
    cell_w: f64,
    cell_h: f64,
    grid: HashMap<(i64, i64), Vec<usize>>,
    global_tiles: Vec<usize>,
}

impl DirectZoneMosaic {
    pub(crate) fn build(
        group: &DiscoveredSrsGroup,
        rayon_pool: &rayon::ThreadPool,
    ) -> Result<Self> {
        let paths: Vec<PathBuf> = group.files.iter().map(|(p, _)| p.clone()).collect();
        let headers: Result<Vec<ProbedTileHeader>> =
            rayon_pool.install(|| paths.par_iter().map(|p| probe_raster_header(p)).collect());
        let mut headers = headers?;
        // Order coarsest -> finest (ties broken deterministically by path)
        headers.sort_by(|a, b| {
            b.px_res_native
                .total_cmp(&a.px_res_native)
                .then_with(|| a.path.cmp(&b.path))
        });

        let ct_to_4326 = build_ogr_ct(&group.srs, "EPSG:4326")?;

        let mut tiles = Vec::with_capacity(headers.len());
        let mut widths = Vec::with_capacity(headers.len());
        let mut heights = Vec::with_capacity(headers.len());
        let mut zone_w = f64::INFINITY;
        let mut zone_s = f64::INFINITY;
        let mut zone_e = f64::NEG_INFINITY;
        let mut zone_n = f64::NEG_INFINITY;

        for h in headers {
            let gt = h.gt;
            let det = gt[1] * gt[5] - gt[2] * gt[4];
            if det.abs() < 1e-24 {
                continue;
            }
            let inv_gt = [
                (gt[2] * gt[3] - gt[0] * gt[5]) / det,
                gt[5] / det,
                -gt[2] / det,
                (gt[0] * gt[4] - gt[1] * gt[3]) / det,
                -gt[4] / det,
                gt[1] / det,
            ];
            let wf = h.width as f64;
            let hf = h.height as f64;
            let mut xs = [
                gt[0],
                gt[0] + gt[1] * wf,
                gt[0] + gt[2] * hf,
                gt[0] + gt[1] * wf + gt[2] * hf,
            ];
            let mut ys = [
                gt[3],
                gt[3] + gt[4] * wf,
                gt[3] + gt[5] * hf,
                gt[3] + gt[4] * wf + gt[5] * hf,
            ];
            let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
            let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);

            if let Some(ref ct) = ct_to_4326 {
                let mut zs = [0.0_f64; 4];
                let ok = unsafe {
                    sys::OCTTransform(ct.0, 4, xs.as_mut_ptr(), ys.as_mut_ptr(), zs.as_mut_ptr())
                };
                if ok == 0 {
                    continue;
                }
            }
            let b_w = xs
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min)
                .clamp(-180.0, 180.0);
            let b_e = xs
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                .clamp(-180.0, 180.0);
            let b_s = ys
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min)
                .clamp(-90.0, 90.0);
            let b_n = ys
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                .clamp(-90.0, 90.0);
            let bounds_4326 = GeoBounds::new(b_w, b_s, b_e, b_n);
            let dx_deg = (b_e - b_w).abs() / wf;
            let dy_deg = (b_n - b_s).abs() / hf;
            let px_res_deg = dx_deg.min(dy_deg).max(1e-12);

            zone_w = zone_w.min(b_w);
            zone_s = zone_s.min(b_s);
            zone_e = zone_e.max(b_e);
            zone_n = zone_n.max(b_n);
            widths.push((max_x - min_x).abs());
            heights.push((max_y - min_y).abs());

            tiles.push(SourceTileInfo {
                path: h.path,
                width: h.width,
                height: h.height,
                band_count: h.band_count,
                nodata: h.nodata.or(group.nodata),
                inv_gt,
                min_x,
                min_y,
                max_x,
                max_y,
                bounds_4326,
                px_res_deg,
            });
        }

        if tiles.is_empty() {
            return Err(anyhow!(
                "No valid georeferenced rasters found for CRS '{}'",
                group.srs
            ));
        }

        widths.sort_by(|a, b| a.total_cmp(b));
        heights.sort_by(|a, b| a.total_cmp(b));
        let cell_w = widths[widths.len() / 2].max(1e-6);
        let cell_h = heights[heights.len() / 2].max(1e-6);

        let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        let mut global_tiles: Vec<usize> = Vec::new();
        for (idx, t) in tiles.iter().enumerate() {
            let gx0 = (t.min_x / cell_w).floor() as i64;
            let gx1 = (t.max_x / cell_w).floor() as i64;
            let gy0 = (t.min_y / cell_h).floor() as i64;
            let gy1 = (t.max_y / cell_h).floor() as i64;
            let span_x = (gx1 - gx0 + 1).max(0) as u64;
            let span_y = (gy1 - gy0 + 1).max(0) as u64;
            if span_x.saturating_mul(span_y) > 64 {
                global_tiles.push(idx);
            } else {
                for gy in gy0..=gy1 {
                    for gx in gx0..=gx1 {
                        grid.entry((gx, gy)).or_default().push(idx);
                    }
                }
            }
        }

        Ok(Self {
            srs: group.srs.clone(),
            bounds_4326: GeoBounds::new(zone_w, zone_s, zone_e, zone_n),
            tiles,
            cell_w,
            cell_h,
            grid,
            global_tiles,
        })
    }

    /// Populate `out` with sorted (coarsest -> finest) indices of source tiles intersecting the native bbox.
    fn query_intersecting(
        &self,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
        out: &mut Vec<usize>,
    ) {
        out.clear();
        for &idx in &self.global_tiles {
            let t = &self.tiles[idx];
            if t.max_x >= min_x && t.min_x <= max_x && t.max_y >= min_y && t.min_y <= max_y {
                out.push(idx);
            }
        }
        let gx0 = (min_x / self.cell_w).floor() as i64;
        let gx1 = (max_x / self.cell_w).floor() as i64;
        let gy0 = (min_y / self.cell_h).floor() as i64;
        let gy1 = (max_y / self.cell_h).floor() as i64;
        let span_x = (gx1 - gx0 + 1).max(0) as u64;
        let span_y = (gy1 - gy0 + 1).max(0) as u64;
        if span_x.saturating_mul(span_y) > 256 {
            for (idx, t) in self.tiles.iter().enumerate() {
                if t.max_x >= min_x && t.min_x <= max_x && t.max_y >= min_y && t.min_y <= max_y {
                    out.push(idx);
                }
            }
        } else {
            for gy in gy0..=gy1 {
                for gx in gx0..=gx1 {
                    if let Some(bucket) = self.grid.get(&(gx, gy)) {
                        for &idx in bucket {
                            let t = &self.tiles[idx];
                            if t.max_x >= min_x
                                && t.min_x <= max_x
                                && t.max_y >= min_y
                                && t.min_y <= max_y
                            {
                                out.push(idx);
                            }
                        }
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }
}

struct DirectZoneReader {
    zone: Arc<DirectZoneMosaic>,
    ct_from_scheme: Option<OwnedCt>,
    nodata_rgb: Option<[u8; 3]>,
    /// Per-thread bounded LRU of directly opened GDAL datasets (`(tile_idx, ds)`), zero VRT proxy pool.
    lru: Vec<(usize, OwnedGdalDs)>,
    /// Reusable GDAL raster read scratch buffer.
    raw_buf: Vec<u8>,
    /// Reusable spatial query candidate buffer.
    cand_buf: Vec<usize>,
    /// Optional per-thread NVIDIA nvJPEG2000 GPU decoder (loaded dynamically at runtime).
    nvjpeg2k: Option<crate::nvjpeg2k::NvJpeg2kThreadDecoder>,
}

impl Drop for DirectZoneReader {
    fn drop(&mut self) {
        if self.nvjpeg2k.is_some() && !self.lru.is_empty() {
            let _guard = JP2_GDAL_FALLBACK_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.lru.clear();
        }
    }
}

impl DirectZoneReader {
    pub(super) fn open(
        zone: Arc<DirectZoneMosaic>,
        scheme: ImageryScheme,
        nodata_rgb: Option<[u8; 3]>,
    ) -> Result<Self> {
        let ct_from_scheme = build_ogr_ct(scheme.epsg(), &zone.srs)?;
        let nvjpeg2k = crate::nvjpeg2k::NvJpeg2kThreadDecoder::try_new();
        Ok(Self {
            zone,
            ct_from_scheme,
            nodata_rgb,
            lru: Vec::with_capacity(DIRECT_LRU_CAP),
            raw_buf: Vec::new(),
            cand_buf: Vec::with_capacity(8),
            nvjpeg2k,
        })
    }

    /// Return raw `GDALDatasetH` for `tile_idx` from the per-thread LRU cache (opening directly on miss).
    fn get_or_open_ds(&mut self, tile_idx: usize) -> Result<sys::GDALDatasetH> {
        if let Some(pos) = self.lru.iter().position(|(idx, _)| *idx == tile_idx) {
            let entry = self.lru.remove(pos);
            let h = entry.1 .0;
            self.lru.push(entry);
            return Ok(h);
        }
        let path = &self.zone.tiles[tile_idx].path;
        let h = crate::gdal_io::open_raster_readonly(path)?;
        if self.lru.len() >= DIRECT_LRU_CAP {
            self.lru.remove(0);
        }
        self.lru.push((tile_idx, OwnedGdalDs(h)));
        Ok(h)
    }

    /// Read an `S*tile_size × S*tile_size` RGBA buffer (top-down row order: row 0 = North!)
    /// covering `side_tiles × side_tiles` TMS tiles starting at `(base_x0, base_y0)`.
    pub(crate) fn read_proj_rect_rgba(
        &mut self,
        x0_p: f64,
        y0_p: f64,
        x1_p: f64,
        y1_p: f64,
        out_w: usize,
        out_h: usize,
    ) -> Result<Option<Vec<u8>>> {
        let out_w = out_w.max(2);
        let out_h = out_h.max(2);
        let dx = (x1_p - x0_p) / out_w as f64;
        let dy = (y1_p - y0_p) / out_h as f64;

        // Build coarse 64-px control grid (top-down: row 0 = North = y1_p - 0.5*dy)
        const STEP: usize = 64;
        let build_axis_idx = |len: usize| -> Vec<usize> {
            let mut v = Vec::with_capacity(len / STEP + 2);
            let mut p = 0usize;
            while p < len - 1 {
                v.push(p);
                p += STEP;
            }
            v.push(len - 1);
            v
        };
        let gx_idx = build_axis_idx(out_w);
        let gy_idx = build_axis_idx(out_h);
        let cg_nx = gx_idx.len();
        let cg_ny = gy_idx.len();

        let mut cxs = Vec::with_capacity(cg_nx * cg_ny);
        let mut cys = Vec::with_capacity(cg_nx * cg_ny);
        for &py in &gy_idx {
            let y_val = y1_p - (py as f64 + 0.5) * dy;
            for &px in &gx_idx {
                let x_val = x0_p + (px as f64 + 0.5) * dx;
                cxs.push(x_val);
                cys.push(y_val);
            }
        }
        if let Some(ref ct) = self.ct_from_scheme {
            let mut czs = vec![0.0_f64; cg_nx * cg_ny];
            let ok = unsafe {
                sys::OCTTransform(
                    ct.0,
                    (cg_nx * cg_ny) as c_int,
                    cxs.as_mut_ptr(),
                    cys.as_mut_ptr(),
                    czs.as_mut_ptr(),
                )
            };
            if ok == 0 {
                return Ok(None);
            }
        }

        let mut min_nx = f64::INFINITY;
        let mut max_nx = f64::NEG_INFINITY;
        let mut min_ny = f64::INFINITY;
        let mut max_ny = f64::NEG_INFINITY;
        for i in 0..cg_nx * cg_ny {
            min_nx = min_nx.min(cxs[i]);
            max_nx = max_nx.max(cxs[i]);
            min_ny = min_ny.min(cys[i]);
            max_ny = max_ny.max(cys[i]);
        }

        self.zone
            .query_intersecting(min_nx, min_ny, max_nx, max_ny, &mut self.cand_buf);
        if self.cand_buf.is_empty() {
            return Ok(None);
        }

        let mut out: Option<Vec<u8>> = None;
        let mut any_opaque = false;
        let mut cg_cols = vec![0.0_f64; cg_nx * cg_ny];
        let mut cg_rows = vec![0.0_f64; cg_nx * cg_ny];
        let cand_len = self.cand_buf.len();

        for ci in 0..cand_len {
            let tile_idx = self.cand_buf[ci];
            let tile = self.zone.tiles[tile_idx].clone();
            let w = tile.width as isize;
            let h = tile.height as isize;
            let ig = tile.inv_gt;

            let mut min_c = f64::INFINITY;
            let mut max_c = f64::NEG_INFINITY;
            let mut min_r = f64::INFINITY;
            let mut max_r = f64::NEG_INFINITY;
            let mut cx_min = cg_nx;
            let mut cx_max = 0usize;
            let mut cy_min = cg_ny;
            let mut cy_max = 0usize;

            for gy in 0..cg_ny {
                for gx in 0..cg_nx {
                    let i = gy * cg_nx + gx;
                    let c = ig[0] + ig[1] * cxs[i] + ig[2] * cys[i] - 0.5;
                    let r = ig[3] + ig[4] * cxs[i] + ig[5] * cys[i] - 0.5;
                    cg_cols[i] = c;
                    cg_rows[i] = r;
                    min_c = min_c.min(c);
                    max_c = max_c.max(c);
                    min_r = min_r.min(r);
                    max_r = max_r.max(r);
                    if c >= -1.0 && c <= w as f64 && r >= -1.0 && r <= h as f64 {
                        cx_min = cx_min.min(gx);
                        cx_max = cx_max.max(gx);
                        cy_min = cy_min.min(gy);
                        cy_max = cy_max.max(gy);
                    }
                }
            }

            if max_c < -0.5 || min_c > w as f64 - 0.5 || max_r < -0.5 || min_r > h as f64 - 0.5 {
                continue;
            }

            // Compute tight output pixel sub-rectangle covering this source tile (with 1 coarse-cell margin)
            let (px_min, px_max, py_min, py_max) = if cx_min <= cx_max && cy_min <= cy_max {
                (
                    gx_idx[cx_min.saturating_sub(1)],
                    gx_idx[(cx_max + 1).min(cg_nx - 1)],
                    gy_idx[cy_min.saturating_sub(1)],
                    gy_idx[(cy_max + 1).min(cg_ny - 1)],
                )
            } else {
                // Source tile lies strictly inside a single 64-px coarse cell
                (0, out_w - 1, 0, out_h - 1)
            };

            let rx0 = ((min_c.floor() as isize) - 1).clamp(0, w - 1);
            let rx1 = ((max_c.ceil() as isize) + 1).clamp(0, w - 1);
            let ry0 = ((min_r.floor() as isize) - 1).clamp(0, h - 1);
            let ry1 = ((max_r.ceil() as isize) + 1).clamp(0, h - 1);
            let win_w = (rx1 - rx0 + 1) as usize;
            let win_h = (ry1 - ry0 + 1) as usize;

            // Read at 1:1 output resolution (capped at native window size): automatically uses
            // built-in JPEG2000 / COG wavelet overviews when zooming out while preserving full
            // native resolution when output pixels are finer than source pixels!
            let dst_span_x = (px_max - px_min + 1).max(1);
            let dst_span_y = (py_max - py_min + 1).max(1);
            let mut read_w = win_w.min(dst_span_x).max(1);
            let mut read_h = win_h.min(dst_span_y).max(1);

            let (nb, band_map): (usize, [c_int; 4]) = match tile.band_count {
                1 => (1, [1, 0, 0, 0]),
                2 => (2, [1, 2, 0, 0]),
                3 => (3, [1, 2, 3, 0]),
                _ => (4, [1, 2, 3, 4]),
            };

            let is_jp2 = tile
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jp2") || e.eq_ignore_ascii_case("j2k"));
            let gpu_len = win_w * win_h * nb;
            let decoded_on_gpu = is_jp2
                && nb == tile.band_count
                && win_w <= 4096
                && win_h <= 4096
                && self.nvjpeg2k.is_some()
                && {
                    if self.raw_buf.len() < gpu_len {
                        self.raw_buf.resize(gpu_len, 0);
                    }
                    self.nvjpeg2k.as_mut().is_some_and(|dec| {
                        dec.decode_region_u8(
                            &tile.path,
                            rx0 as u32,
                            ry0 as u32,
                            win_w as u32,
                            win_h as u32,
                            nb,
                            &mut self.raw_buf[..gpu_len],
                        )
                    })
                };
            if decoded_on_gpu {
                read_w = win_w;
                read_h = win_h;
            }
            let scale_x = read_w as f64 / win_w as f64;
            let scale_y = read_h as f64 / win_h as f64;
            let need_len = read_w * read_h * nb;
            if self.raw_buf.len() < need_len {
                self.raw_buf.resize(need_len, 0);
            }
            if !decoded_on_gpu {
                let _jp2_guard = (is_jp2 && self.nvjpeg2k.is_some()).then(|| {
                    JP2_GDAL_FALLBACK_LOCK
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let ds_h = self.get_or_open_ds(tile_idx)?;
                let raw = &mut self.raw_buf[..need_len];
                let io_err = unsafe {
                    sys::GDALDatasetRasterIO(
                        ds_h,
                        sys::GDALRWFlag::GF_Read,
                        rx0 as c_int,
                        ry0 as c_int,
                        win_w as c_int,
                        win_h as c_int,
                        raw.as_mut_ptr() as *mut c_void,
                        read_w as c_int,
                        read_h as c_int,
                        GDAL_TYPE_BYTE,
                        nb as c_int,
                        band_map.as_ptr() as *mut c_int,
                        nb as c_int,
                        (read_w * nb) as c_int,
                        1,
                    )
                };
                if io_err != sys::CPLErr::CE_None {
                    log::warn!(
                        "GDALDatasetRasterIO failed on '{}' ({rx0},{ry0} {win_w}x{win_h}); recovering valid scanlines...",
                        tile.path.display()
                    );
                    raw.fill(0);
                    let row_stride = read_w * nb;
                    for dy in 0..read_h {
                        let src_y =
                            ry0 + ((dy as f64 / read_h as f64) * win_h as f64).floor() as isize;
                        let src_h = ((win_h as f64 / read_h as f64).ceil() as isize)
                            .max(1)
                            .min(h - src_y);
                        let row_slice = &mut raw[dy * row_stride..(dy + 1) * row_stride];
                        let r_err = unsafe {
                            sys::GDALDatasetRasterIO(
                                ds_h,
                                sys::GDALRWFlag::GF_Read,
                                rx0 as c_int,
                                src_y as c_int,
                                win_w as c_int,
                                src_h as c_int,
                                row_slice.as_mut_ptr() as *mut c_void,
                                read_w as c_int,
                                1,
                                GDAL_TYPE_BYTE,
                                nb as c_int,
                                band_map.as_ptr() as *mut c_int,
                                nb as c_int,
                                row_stride as c_int,
                                1,
                            )
                        };
                        if r_err != sys::CPLErr::CE_None {
                            row_slice.fill(0);
                        }
                    }
                }
            }
            let raw = &mut self.raw_buf[..need_len];

            let mut all_opaque = false;
            if nb == 4 {
                let mut any_a = false;
                let mut full_a = self.nodata_rgb.is_none();
                for i in (3..raw.len()).step_by(4) {
                    let a = raw[i];
                    if a > 0 {
                        any_a = true;
                    }
                    if a != 255 {
                        full_a = false;
                    }
                }
                if !any_a {
                    continue;
                }
                all_opaque = full_a;
            } else if nb == 3 && self.nodata_rgb.is_none() && tile.nodata.is_none() {
                all_opaque = true;
            }

            let nodata_byte = tile.nodata.map(|v| v.round().clamp(0.0, 255.0) as u8);
            let nodata_rgb = self.nodata_rgb;
            let raw_slice: &[u8] = raw;
            let out_buf = out.get_or_insert_with(|| vec![0u8; out_w * out_h * 4]);

            if all_opaque {
                let max_x = read_w - 1;
                let max_y = read_h - 1;
                let row_stride = read_w * nb;
                let mut cy = 0usize;
                for py in py_min..=py_max {
                    while cy + 2 < cg_ny && py >= gy_idx[cy + 1] {
                        cy += 1;
                    }
                    let fy = (py - gy_idx[cy]) as f64 / (gy_idx[cy + 1] - gy_idx[cy]).max(1) as f64;
                    let row_a = cy * cg_nx;
                    let row_b = (cy + 1) * cg_nx;
                    let dst_row = py * out_w * 4;

                    let mut cx = 0usize;
                    for px in px_min..=px_max {
                        while cx + 2 < cg_nx && px >= gx_idx[cx + 1] {
                            cx += 1;
                        }
                        let fx =
                            (px - gx_idx[cx]) as f64 / (gx_idx[cx + 1] - gx_idx[cx]).max(1) as f64;

                        let i00 = row_a + cx;
                        let i10 = row_a + cx + 1;
                        let i01 = row_b + cx;
                        let i11 = row_b + cx + 1;

                        let c = (cg_cols[i00] + (cg_cols[i10] - cg_cols[i00]) * fx) * (1.0 - fy)
                            + (cg_cols[i01] + (cg_cols[i11] - cg_cols[i01]) * fx) * fy;
                        let r = (cg_rows[i00] + (cg_rows[i10] - cg_rows[i00]) * fx) * (1.0 - fy)
                            + (cg_rows[i01] + (cg_rows[i11] - cg_rows[i01]) * fx) * fy;

                        if c < -0.5 || c > w as f64 - 0.5 || r < -0.5 || r > h as f64 - 0.5 {
                            continue;
                        }

                        let lx = (c - rx0 as f64) * scale_x;
                        let ly = (r - ry0 as f64) * scale_y;
                        let x0 = (lx.floor() as isize).clamp(0, max_x as isize) as usize;
                        let y0 = (ly.floor() as isize).clamp(0, max_y as isize) as usize;
                        let x1 = (x0 + 1).min(max_x);
                        let y1 = (y0 + 1).min(max_y);
                        let wx = (lx - x0 as f64).clamp(0.0, 1.0) as f32;
                        let wy = (ly - y0 as f64).clamp(0.0, 1.0) as f32;

                        let w00 = (1.0 - wx) * (1.0 - wy);
                        let w10 = wx * (1.0 - wy);
                        let w01 = (1.0 - wx) * wy;
                        let w11 = wx * wy;

                        let o00 = y0 * row_stride + x0 * nb;
                        let o10 = y0 * row_stride + x1 * nb;
                        let o01 = y1 * row_stride + x0 * nb;
                        let o11 = y1 * row_stride + x1 * nb;

                        let dst = dst_row + px * 4;
                        out_buf[dst] = (raw_slice[o00] as f32 * w00
                            + raw_slice[o10] as f32 * w10
                            + raw_slice[o01] as f32 * w01
                            + raw_slice[o11] as f32 * w11
                            + 0.5) as u8;
                        out_buf[dst + 1] = (raw_slice[o00 + 1] as f32 * w00
                            + raw_slice[o10 + 1] as f32 * w10
                            + raw_slice[o01 + 1] as f32 * w01
                            + raw_slice[o11 + 1] as f32 * w11
                            + 0.5) as u8;
                        out_buf[dst + 2] = (raw_slice[o00 + 2] as f32 * w00
                            + raw_slice[o10 + 2] as f32 * w10
                            + raw_slice[o01 + 2] as f32 * w01
                            + raw_slice[o11 + 2] as f32 * w11
                            + 0.5) as u8;
                        out_buf[dst + 3] = 255;
                        any_opaque = true;
                    }
                }
            } else {
                let sample_rgba = |sx: isize, sy: isize| -> [u8; 4] {
                    if sx < 0 || sx >= read_w as isize || sy < 0 || sy >= read_h as isize {
                        return [0, 0, 0, 0];
                    }
                    let off = (sy as usize * read_w + sx as usize) * nb;
                    let (r, g, b, mut a) = match nb {
                        1 => {
                            let v = raw_slice[off];
                            let a = if nodata_byte == Some(v) { 0 } else { 255 };
                            (v, v, v, a)
                        }
                        2 => (
                            raw_slice[off],
                            raw_slice[off],
                            raw_slice[off],
                            raw_slice[off + 1],
                        ),
                        3 => (raw_slice[off], raw_slice[off + 1], raw_slice[off + 2], 255),
                        _ => (
                            raw_slice[off],
                            raw_slice[off + 1],
                            raw_slice[off + 2],
                            raw_slice[off + 3],
                        ),
                    };
                    if a > 0 {
                        if let Some(nr) = nodata_rgb {
                            if [r, g, b] == nr {
                                a = 0;
                            }
                        } else if nb == 3 {
                            if let Some(nd) = nodata_byte {
                                if r == nd && g == nd && b == nd {
                                    a = 0;
                                }
                            }
                        }
                    }
                    [r, g, b, a]
                };

                let mut cy = 0usize;
                for py in py_min..=py_max {
                    while cy + 2 < cg_ny && py >= gy_idx[cy + 1] {
                        cy += 1;
                    }
                    let fy = (py - gy_idx[cy]) as f64 / (gy_idx[cy + 1] - gy_idx[cy]).max(1) as f64;
                    let row_a = cy * cg_nx;
                    let row_b = (cy + 1) * cg_nx;

                    let mut cx = 0usize;
                    for px in px_min..=px_max {
                        while cx + 2 < cg_nx && px >= gx_idx[cx + 1] {
                            cx += 1;
                        }
                        let fx =
                            (px - gx_idx[cx]) as f64 / (gx_idx[cx + 1] - gx_idx[cx]).max(1) as f64;

                        let i00 = row_a + cx;
                        let i10 = row_a + cx + 1;
                        let i01 = row_b + cx;
                        let i11 = row_b + cx + 1;

                        let c = (cg_cols[i00] + (cg_cols[i10] - cg_cols[i00]) * fx) * (1.0 - fy)
                            + (cg_cols[i01] + (cg_cols[i11] - cg_cols[i01]) * fx) * fy;
                        let r = (cg_rows[i00] + (cg_rows[i10] - cg_rows[i00]) * fx) * (1.0 - fy)
                            + (cg_rows[i01] + (cg_rows[i11] - cg_rows[i01]) * fx) * fy;

                        if c < -0.5 || c > w as f64 - 0.5 || r < -0.5 || r > h as f64 - 0.5 {
                            continue;
                        }

                        let lx = (c - rx0 as f64) * scale_x;
                        let ly = (r - ry0 as f64) * scale_y;
                        let x0 = lx.floor() as isize;
                        let y0 = ly.floor() as isize;
                        let wx = (lx - x0 as f64).clamp(0.0, 1.0) as f32;
                        let wy = (ly - y0 as f64).clamp(0.0, 1.0) as f32;

                        let p00 = sample_rgba(x0, y0);
                        let p10 = sample_rgba(x0 + 1, y0);
                        let p01 = sample_rgba(x0, y0 + 1);
                        let p11 = sample_rgba(x0 + 1, y0 + 1);

                        let w00 = (1.0 - wx) * (1.0 - wy);
                        let w10 = wx * (1.0 - wy);
                        let w01 = (1.0 - wx) * wy;
                        let w11 = wx * wy;

                        let a_sum = p00[3] as f32 * w00
                            + p10[3] as f32 * w10
                            + p01[3] as f32 * w01
                            + p11[3] as f32 * w11;
                        if a_sum <= 0.5 {
                            continue;
                        }
                        any_opaque = true;

                        let r_sum = p00[0] as f32 * p00[3] as f32 * w00
                            + p10[0] as f32 * p10[3] as f32 * w10
                            + p01[0] as f32 * p01[3] as f32 * w01
                            + p11[0] as f32 * p11[3] as f32 * w11;
                        let g_sum = p00[1] as f32 * p00[3] as f32 * w00
                            + p10[1] as f32 * p10[3] as f32 * w10
                            + p01[1] as f32 * p01[3] as f32 * w01
                            + p11[1] as f32 * p11[3] as f32 * w11;
                        let b_sum = p00[2] as f32 * p00[3] as f32 * w00
                            + p10[2] as f32 * p10[3] as f32 * w10
                            + p01[2] as f32 * p01[3] as f32 * w01
                            + p11[2] as f32 * p11[3] as f32 * w11;

                        let sr = (r_sum / a_sum).clamp(0.0, 255.0);
                        let sg = (g_sum / a_sum).clamp(0.0, 255.0);
                        let sb = (b_sum / a_sum).clamp(0.0, 255.0);
                        let sa = a_sum.clamp(0.0, 255.0);

                        let dst = (py * out_w + px) * 4;
                        let da = out_buf[dst + 3] as f32;
                        if da <= 0.5 || sa >= 254.5 {
                            out_buf[dst] = sr.round() as u8;
                            out_buf[dst + 1] = sg.round() as u8;
                            out_buf[dst + 2] = sb.round() as u8;
                            out_buf[dst + 3] = sa.round() as u8;
                        } else {
                            // Porter-Duff src-over compositing over coarser background tile
                            let sa_n = sa / 255.0;
                            let da_n = da / 255.0;
                            let out_a = sa_n + da_n * (1.0 - sa_n);
                            let inv = 1.0 / out_a.max(1e-6);
                            out_buf[dst] = ((sr * sa_n + out_buf[dst] as f32 * da_n * (1.0 - sa_n))
                                * inv)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            out_buf[dst + 1] =
                                ((sg * sa_n + out_buf[dst + 1] as f32 * da_n * (1.0 - sa_n)) * inv)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                            out_buf[dst + 2] =
                                ((sb * sa_n + out_buf[dst + 2] as f32 * da_n * (1.0 - sa_n)) * inv)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                            out_buf[dst + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
        }

        if any_opaque {
            Ok(out)
        } else {
            Ok(None)
        }
    }
}

pub(crate) struct MultiZoneDirectReader {
    zones: Vec<(Arc<DirectZoneMosaic>, Option<DirectZoneReader>)>,
    scheme: ImageryScheme,
    nodata_rgb: Option<[u8; 3]>,
}

impl MultiZoneDirectReader {
    pub(crate) fn new(
        zones: &[Arc<DirectZoneMosaic>],
        scheme: ImageryScheme,
        nodata_rgb: Option<[u8; 3]>,
    ) -> Self {
        Self {
            zones: zones.iter().map(|z| (Arc::clone(z), None)).collect(),
            scheme,
            nodata_rgb,
        }
    }

    pub(crate) fn read_geodetic_bbox_rgba(
        &mut self,
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        out_w: usize,
        out_h: usize,
    ) -> Result<Option<Vec<u8>>> {
        let query = GeoBounds::new(west, south, east, north);
        self.read_proj_rect_rgba(query, [west, south, east, north], out_w, out_h)
    }

    pub(super) fn read_supertile_rgba(
        &mut self,
        z: u8,
        base_x0: u32,
        base_y0: u32,
        side_tiles: usize,
        tile_size: usize,
    ) -> Result<Option<Vec<u8>>> {
        let b0 = self.scheme.tile_bounds_4326(z, base_x0, base_y0);
        let b1 = self.scheme.tile_bounds_4326(
            z,
            base_x0 + side_tiles as u32 - 1,
            base_y0 + side_tiles as u32 - 1,
        );
        let query = GeoBounds::new(b0.west, b0.south, b1.east, b1.north);
        let (x0_p, y0_p, _, _) = self.scheme.tile_proj_bounds(z, base_x0, base_y0);
        let (_, _, x1_p, y1_p) = self.scheme.tile_proj_bounds(
            z,
            base_x0 + side_tiles as u32 - 1,
            base_y0 + side_tiles as u32 - 1,
        );
        let side_px = side_tiles * tile_size;
        self.read_proj_rect_rgba(query, [x0_p, y0_p, x1_p, y1_p], side_px, side_px)
    }

    fn read_proj_rect_rgba(
        &mut self,
        query: GeoBounds,
        rect: [f64; 4],
        out_w: usize,
        out_h: usize,
    ) -> Result<Option<Vec<u8>>> {
        let [x0_p, y0_p, x1_p, y1_p] = rect;
        let mut merged: Option<Vec<u8>> = None;
        for (zone, slot) in &mut self.zones {
            if !zone.bounds_4326.intersects(&query) {
                continue;
            }
            if slot.is_none() {
                *slot = Some(DirectZoneReader::open(
                    Arc::clone(zone),
                    self.scheme,
                    self.nodata_rgb,
                )?);
            }
            let rdr = slot.as_mut().unwrap();
            if let Some(rgba) = rdr.read_proj_rect_rgba(x0_p, y0_p, x1_p, y1_p, out_w, out_h)? {
                match &mut merged {
                    None => merged = Some(rgba),
                    Some(acc) => {
                        for i in (0..acc.len()).step_by(4) {
                            if rgba[i + 3] > 0 {
                                acc[i..i + 4].copy_from_slice(&rgba[i..i + 4]);
                            }
                        }
                    }
                }
            }
        }
        Ok(merged)
    }
}
