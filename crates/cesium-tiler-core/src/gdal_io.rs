//! Safe, version-resilient GDAL FFI wrapper (`gdal-sys`, compatible with GDAL 3.8–3.13+),
//! reprojection to EPSG:4326, `--source-srs` override, super-tile single-read ingestion,
//! optional vertical shift/WGS84 datum handling, and synthetic GeoTIFF generator.

use crate::geoid::GeoidModel;
use crate::tiling::{GeoBounds, TileCoord, HALO_GRID_SIZE, TILE_CELLS, TILE_HALO};
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock};

static VSIMEM_IMG_SEQ: AtomicU64 = AtomicU64::new(0);

static GDAL_INIT: Once = Once::new();
static JP2_DRIVERS_CACHE: OnceLock<Vec<(&'static str, &'static CStr)>> = OnceLock::new();
static JP2_DRIVER_NAMES_CACHE: OnceLock<Vec<&'static str>> = OnceLock::new();

/// JPEG2000 GDAL drivers in descending order of performance/priority:
/// proprietary high-speed SDKs first (`JP2KAK`, `JP2ECW`, `JP2MrSID`),
/// then `JP2Grok`, `JP2OpenJPEG`, and legacy `JPEG2000` (JasPer).
const JP2_DRIVER_PRIORITY: &[(&str, &CStr)] = &[
    ("JP2KAK", c"JP2KAK"),
    ("JP2ECW", c"JP2ECW"),
    ("JP2MrSID", c"JP2MrSID"),
    ("JP2Grok", c"JP2Grok"),
    ("JP2OpenJPEG", c"JP2OpenJPEG"),
    ("JPEG2000", c"JPEG2000"),
];

pub(crate) fn ensure_gdal_registered() {
    GDAL_INIT.call_once(|| unsafe {
        sys::GDALAllRegister();

        // Prevent GDAL's default 100-slot GDALProxyPoolDataset LRU from evicting active
        // hierarchical chunk VRTs during large 1 m multi-thread builds (fixes GDAL double-free).
        let pool_size: usize = {
            #[cfg(unix)]
            {
                let mut rl: libc::rlimit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 && rl.rlim_cur > 0 {
                    ((rl.rlim_cur as usize) / 2).clamp(256, 4096)
                } else {
                    450
                }
            }
            #[cfg(not(unix))]
            {
                1024
            }
        };
        let set_default_opt = |key: &str, val: &str| {
            if std::env::var_os(key).is_none() {
                if let (Ok(ck), Ok(cv)) = (CString::new(key), CString::new(val)) {
                    sys::CPLSetConfigOption(ck.as_ptr(), cv.as_ptr());
                }
            }
        };

        set_default_opt("GDAL_MAX_DATASET_POOL_SIZE", &pool_size.to_string());
        set_default_opt("GDAL_CACHEMAX", "1024");
        set_default_opt("GDAL_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR");
        // Disable GDAL/OpenJPEG internal per-decode worker thread pools: our outer Rust reader pool
        // parallelizes at the super-tile/block level. Crucially, GDAL's JP2OpenJPEG plugin checks
        // OPJ_NUM_THREADS via libc getenv() (NOT CPLGetConfigOption!) and requires "0" (not "1")
        // to disable opj_thread_pool creation, avoiding upstream libopenjp2 heap corruption under
        // sustained multi-reader load.
        #[cfg(unix)]
        {
            if std::env::var_os("OPJ_NUM_THREADS").is_none() {
                libc::setenv(c"OPJ_NUM_THREADS".as_ptr(), c"0".as_ptr(), 0);
            }
        }
        set_default_opt("OPJ_NUM_THREADS", "0");
        set_default_opt("JP2OPENJPEG_USE_THREADED_IO", "NO");
        set_default_opt("VRT_NUM_THREADS", "1");
        set_default_opt("GDAL_NUM_THREADS", "1");
    });
}

/// Return the runtime GDAL version string.
pub fn gdal_version_summary() -> String {
    ensure_gdal_registered();
    let req = CString::new("--version").unwrap();
    unsafe {
        let ptr = sys::GDALVersionInfo(req.as_ptr());
        if ptr.is_null() {
            "unknown".to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Vertical datum policy for elevation values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VerticalDatumMode {
    /// Keep source elevation values as-is (plus optional constant shift).
    Preserve,
    /// Transform heights to WGS84 ellipsoidal heights (`EPSG:4979`) via PROJ when possible.
    Wgs84,
}

fn detected_jp2_drivers() -> &'static [(&'static str, &'static CStr)] {
    JP2_DRIVERS_CACHE.get_or_init(|| {
        ensure_gdal_registered();
        let mut found = Vec::new();
        for &(name, cname) in JP2_DRIVER_PRIORITY {
            let drv = unsafe { sys::GDALGetDriverByName(cname.as_ptr()) };
            if !drv.is_null() {
                found.push((name, cname));
            }
        }
        found
    })
}

/// Return all registered GDAL JPEG2000 driver names in priority order
/// (proprietary SDKs like `JP2KAK`/`JP2ECW`/`JP2MrSID` before `JP2Grok`/`JP2OpenJPEG`).
pub fn available_jp2_drivers() -> &'static [&'static str] {
    JP2_DRIVER_NAMES_CACHE.get_or_init(|| {
        detected_jp2_drivers()
            .iter()
            .map(|&(name, _)| name)
            .collect()
    })
}

/// Return the highest-priority GDAL JPEG2000 driver available at runtime, if any.
pub fn preferred_jp2_driver() -> Option<&'static str> {
    available_jp2_drivers().first().copied()
}

fn is_jp2_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jp2" | "j2k" | "jpc" | "jpx" | "j2c"
            )
        })
}

/// Open a raster file read-only via GDAL, prioritizing proprietary/high-speed JPEG2000
/// drivers (`JP2KAK`, `JP2ECW`, `JP2MrSID`, `JP2Grok`, `JP2OpenJPEG`, `JPEG2000`) when
/// opening `.jp2`/`.j2k` files (overridable via `CESIUM_JP2_DRIVER`).
pub(crate) fn open_raster_readonly(path: &Path) -> Result<sys::GDALDatasetH> {
    ensure_gdal_registered();
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
    let c_path = CString::new(path_str)?;

    if is_jp2_path(path) {
        const GDAL_OF_RASTER_READONLY: u32 = 0x02;

        if let Ok(override_drv) = std::env::var("CESIUM_JP2_DRIVER") {
            let trimmed = override_drv.trim();
            if !trimmed.is_empty() {
                if let Ok(c_drv) = CString::new(trimmed) {
                    let allowed = [c_drv.as_ptr(), ptr::null()];
                    let h = unsafe {
                        sys::GDALOpenEx(
                            c_path.as_ptr(),
                            GDAL_OF_RASTER_READONLY,
                            allowed.as_ptr(),
                            ptr::null(),
                            ptr::null(),
                        )
                    };
                    if !h.is_null() {
                        return Ok(h);
                    }
                }
            }
        }

        for &(_, c_drv) in detected_jp2_drivers() {
            let allowed = [c_drv.as_ptr(), ptr::null()];
            let h = unsafe {
                sys::GDALOpenEx(
                    c_path.as_ptr(),
                    GDAL_OF_RASTER_READONLY,
                    allowed.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                )
            };
            if !h.is_null() {
                return Ok(h);
            }
        }
    }

    let h = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
    if h.is_null() {
        return Err(anyhow!("GDALOpen failed for '{}'", path.display()));
    }
    Ok(h)
}

/// Read the pixel dimensions of any GDAL-readable image (PNG, JPEG, TIFF, ...).
/// Returns `None` if the file cannot be opened as a raster.
pub fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    ensure_gdal_registered();
    let ds = OwnedDataset::open_readonly(path).ok()?;
    unsafe {
        let w = sys::GDALGetRasterXSize(ds.0);
        let hh = sys::GDALGetRasterYSize(ds.0);
        if w > 0 && hh > 0 {
            Some((w as u32, hh as u32))
        } else {
            None
        }
    }
}

/// Decode any GDAL-readable image file (PNG, JPEG, TIFF, PPM, WebP, ...) into
/// tightly packed row-major `RGBA8` pixels `(width, height, rgba_bytes)`.
///
/// Supports grayscale (expanded to `R=G=B`), RGB (`A=255`), and RGBA inputs.
/// Returns `None` if the file cannot be opened or read as a raster.
pub fn read_image_rgba(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    ensure_gdal_registered();
    let ds = OwnedDataset::open_readonly(path).ok()?;
    read_dataset_rgba(&ds)
}

/// Decode an in-memory encoded image buffer (PNG, JPEG, WebP, ...) via GDAL
/// `/vsimem/` into tightly packed row-major `RGBA8` pixels `(width, height, rgba_bytes)`.
///
/// `ext_hint` should be the file extension without a leading dot (e.g. `"png"`,
/// `"jpg"`, `"webp"`) or `"img"` when unknown so GDAL can pick a driver cleanly.
pub fn read_image_rgba_from_bytes(bytes: &[u8], ext_hint: &str) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.is_empty() {
        return None;
    }
    ensure_gdal_registered();
    let seq = VSIMEM_IMG_SEQ.fetch_add(1, Ordering::Relaxed);
    let ext = if ext_hint.is_empty() { "img" } else { ext_hint };
    let vpath = CString::new(format!("/vsimem/ct_mesh_img_{seq}.{ext}")).ok()?;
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
        let raw_ds = sys::GDALOpen(vpath.as_ptr(), sys::GDALAccess::GA_ReadOnly);
        if raw_ds.is_null() {
            sys::VSIUnlink(vpath.as_ptr());
            return None;
        }
        let ds = OwnedDataset(raw_ds);
        let out = read_dataset_rgba(&ds);
        drop(ds);
        sys::VSIUnlink(vpath.as_ptr());
        out
    }
}

fn read_dataset_rgba(ds: &OwnedDataset) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let w = sys::GDALGetRasterXSize(ds.0);
        let h = sys::GDALGetRasterYSize(ds.0);
        let bands = sys::GDALGetRasterCount(ds.0);
        if w <= 0 || h <= 0 || bands <= 0 {
            return None;
        }
        let wu = w as usize;
        let hu = h as usize;
        let mut rgba = vec![255u8; wu * hu * 4];
        let line_space = (wu * 4) as c_int;

        let read_band = |band_idx: c_int, dst_offset: usize, buf: &mut [u8]| -> bool {
            let band = sys::GDALGetRasterBand(ds.0, band_idx);
            if band.is_null() {
                return false;
            }
            let err = sys::GDALRasterIO(
                band,
                sys::GDALRWFlag::GF_Read,
                0,
                0,
                w,
                h,
                buf.as_mut_ptr().add(dst_offset) as *mut std::ffi::c_void,
                w,
                h,
                1 as sys::GDALDataType::Type,
                4,
                line_space,
            );
            err == sys::CPLErr::CE_None
        };

        if bands >= 3 {
            if !read_band(1, 0, &mut rgba)
                || !read_band(2, 1, &mut rgba)
                || !read_band(3, 2, &mut rgba)
            {
                return None;
            }
            if bands >= 4 && !read_band(4, 3, &mut rgba) {
                return None;
            }
        } else {
            if !read_band(1, 0, &mut rgba) {
                return None;
            }
            for px in rgba.as_chunks_mut::<4>().0 {
                px[1] = px[0];
                px[2] = px[0];
            }
        }
        Some((w as u32, h as u32, rgba))
    }
}

struct OwnedDataset(sys::GDALDatasetH);

impl OwnedDataset {
    fn open_readonly(path: &Path) -> Result<Self> {
        Ok(Self(open_raster_readonly(path)?))
    }
}

impl Drop for OwnedDataset {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sys::GDALClose(self.0);
            }
        }
    }
}

struct OwnedSrs(sys::OGRSpatialReferenceH);

impl OwnedSrs {
    fn from_epsg(code: i32) -> Result<Self> {
        ensure_gdal_registered();
        let h = unsafe { sys::OSRNewSpatialReference(ptr::null()) };
        if h.is_null() {
            return Err(anyhow!("OSRNewSpatialReference returned null"));
        }
        let err = unsafe { sys::OSRImportFromEPSG(h, code as c_int) };
        if err != 0 {
            unsafe { sys::OSRDestroySpatialReference(h) };
            return Err(anyhow!("OSRImportFromEPSG({code}) failed with code {err}"));
        }
        unsafe {
            sys::OSRSetAxisMappingStrategy(
                h,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
        }
        Ok(Self(h))
    }

    fn from_user_input(spec: &str) -> Result<Self> {
        ensure_gdal_registered();
        let c_spec = CString::new(spec)?;
        let h = unsafe { sys::OSRNewSpatialReference(ptr::null()) };
        if h.is_null() {
            return Err(anyhow!("OSRNewSpatialReference returned null"));
        }
        let err = unsafe { sys::OSRSetFromUserInput(h, c_spec.as_ptr()) };
        if err != 0 {
            unsafe { sys::OSRDestroySpatialReference(h) };
            return Err(anyhow!(
                "OSRSetFromUserInput('{spec}') failed with code {err}"
            ));
        }
        unsafe {
            sys::OSRSetAxisMappingStrategy(
                h,
                sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
            );
        }
        Ok(Self(h))
    }

    fn is_same(&self, other: &OwnedSrs) -> bool {
        unsafe { sys::OSRIsSame(self.0, other.0) != 0 }
    }

    fn to_wkt(&self) -> Result<String> {
        let mut raw: *mut c_char = ptr::null_mut();
        let err = unsafe { sys::OSRExportToWkt(self.0, &mut raw) };
        if err != 0 || raw.is_null() {
            return Err(anyhow!("OSRExportToWkt failed with code {err}"));
        }
        let s = unsafe { CStr::from_ptr(raw).to_string_lossy().into_owned() };
        unsafe { sys::VSIFree(raw as *mut c_void) };
        Ok(s)
    }
}

impl Drop for OwnedSrs {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::OSRDestroySpatialReference(self.0) };
        }
    }
}

struct OwnedTransform(sys::OGRCoordinateTransformationH);

impl OwnedTransform {
    fn new(src: &OwnedSrs, dst: &OwnedSrs) -> Result<Self> {
        let h = unsafe { sys::OCTNewCoordinateTransformation(src.0, dst.0) };
        if h.is_null() {
            return Err(anyhow!("OCTNewCoordinateTransformation returned null"));
        }
        Ok(Self(h))
    }

    fn transform(&self, xs: &mut [f64], ys: &mut [f64], zs: &mut [f64]) -> Result<()> {
        let n = xs.len();
        debug_assert_eq!(n, ys.len());
        debug_assert_eq!(n, zs.len());
        let ok = unsafe {
            sys::OCTTransform(
                self.0,
                n as c_int,
                xs.as_mut_ptr(),
                ys.as_mut_ptr(),
                zs.as_mut_ptr(),
            )
        };
        if ok == 0 {
            return Err(anyhow!("OCTTransform failed"));
        }
        Ok(())
    }
}

impl Drop for OwnedTransform {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::OCTDestroyCoordinateTransformation(self.0) };
        }
    }
}

/// Metadata extracted once from a GDAL elevation source.
#[derive(Debug, Clone)]
pub struct DemMetadata {
    /// Path to the opened raster or VRT dataset.
    pub path: PathBuf,
    /// Raster width in pixels.
    pub width: usize,
    /// Raster height in pixels.
    pub height: usize,
    /// Geographic bounding box in `EPSG:4326` degrees.
    pub bounds_4326: GeoBounds,
    /// Minimum ground pixel spacing converted to `EPSG:4326` degrees.
    pub pixel_size_deg: f64,
    /// Optional NoData sentinel value reported by GDAL band 1.
    pub nodata: Option<f64>,
    /// `true` if the dataset CRS is already `EPSG:4326`.
    pub is_epsg_4326: bool,
    /// Source spatial reference WKT string.
    pub source_wkt: String,
    /// 6-element GDAL affine geotransform `[origin_x, px_w, rot_x, origin_y, rot_y, px_h]`.
    pub geotransform: [f64; 6],
}

impl DemMetadata {
    /// Read every raster band of `path` resampled to `(dst_w, dst_h)` as `f32`,
    /// returning `(bounds_4326, nodata_opt, bands)`.
    pub(crate) fn read_multiband_f32(
        path: &Path,
        dst_w: usize,
        dst_h: usize,
    ) -> Result<(GeoBounds, Option<f64>, Vec<Vec<f32>>)> {
        let meta = DemMetadata::open(path)?;
        let ds = OwnedDataset::open_readonly(path)
            .with_context(|| format!("Failed to open GDAL dataset '{}'", path.display()))?;
        let nbands = unsafe { sys::GDALGetRasterCount(ds.0) };
        if nbands <= 0 {
            return Err(anyhow!("GDAL dataset '{}' has 0 bands", path.display()));
        }
        let src_w = meta.width as c_int;
        let src_h = meta.height as c_int;
        let mut bands = Vec::with_capacity(nbands as usize);
        for b in 1..=nbands {
            let band = unsafe { sys::GDALGetRasterBand(ds.0, b) };
            if band.is_null() {
                return Err(anyhow!("Missing raster band {b}"));
            }
            let mut buf = vec![0.0f32; dst_w * dst_h];
            let err = unsafe {
                sys::GDALRasterIO(
                    band,
                    sys::GDALRWFlag::GF_Read,
                    0,
                    0,
                    src_w,
                    src_h,
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    dst_w as c_int,
                    dst_h as c_int,
                    sys::GDALDataType::GDT_Float32,
                    0,
                    0,
                )
            };
            if err != sys::CPLErr::CE_None {
                return Err(anyhow!("GDALRasterIO failed on band {b}"));
            }
            bands.push(buf);
        }
        Ok((meta.bounds_4326, meta.nodata, bands))
    }

    /// Transform `[x, y, z]` slices from `src_srs` to `EPSG:4326` in-place.
    pub(crate) fn reproject_xyz_to_4326(src_srs: &str, pts: &mut [[f64; 3]]) -> Result<()> {
        if pts.is_empty() {
            return Ok(());
        }
        let src = OwnedSrs::from_user_input(src_srs)?;
        let dst = OwnedSrs::from_epsg(4326)?;
        if unsafe { sys::OSRIsSame(src.0, dst.0) } != 0 {
            return Ok(());
        }
        let ct = OwnedTransform::new(&src, &dst)?;
        let mut xs: Vec<f64> = pts.iter().map(|p| p[0]).collect();
        let mut ys: Vec<f64> = pts.iter().map(|p| p[1]).collect();
        let mut zs: Vec<f64> = pts.iter().map(|p| p[2]).collect();
        ct.transform(&mut xs, &mut ys, &mut zs)?;
        for (i, p) in pts.iter_mut().enumerate() {
            p[0] = xs[i];
            p[1] = ys[i];
            p[2] = zs[i];
        }
        Ok(())
    }

    /// Probe raster metadata from `path` using its embedded CRS (or defaulting to `EPSG:4326`).
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_srs(path, None)
    }

    /// Probe raster metadata from `path`, optionally overriding the source CRS (e.g. `"EPSG:2154"`).
    pub fn open_with_srs(path: &Path, source_srs_override: Option<&str>) -> Result<Self> {
        let ds = OwnedDataset::open_readonly(path)
            .with_context(|| format!("Failed to open GDAL dataset '{}'", path.display()))?;

        let width = unsafe { sys::GDALGetRasterXSize(ds.0) } as usize;
        let height = unsafe { sys::GDALGetRasterYSize(ds.0) } as usize;
        if width == 0 || height == 0 {
            return Err(anyhow!("GDAL dataset has empty raster dimensions"));
        }

        let mut gt = [0.0_f64; 6];
        let gt_err = unsafe { sys::GDALGetGeoTransform(ds.0, gt.as_mut_ptr()) };
        if gt_err != sys::CPLErr::CE_None {
            return Err(anyhow!("GDAL dataset has no geotransform"));
        }

        let band = unsafe { sys::GDALGetRasterBand(ds.0, 1) };
        if band.is_null() {
            return Err(anyhow!("Missing raster band 1"));
        }
        let mut has_nodata: c_int = 0;
        let nd_val = unsafe { sys::GDALGetRasterNoDataValue(band, &mut has_nodata) };
        let nodata = if has_nodata != 0 { Some(nd_val) } else { None };

        let src_srs = if let Some(srs_str) = source_srs_override {
            OwnedSrs::from_user_input(srs_str)?
        } else {
            let proj_ptr = unsafe { sys::GDALGetProjectionRef(ds.0) };
            let embedded = if proj_ptr.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(proj_ptr).to_string_lossy().into_owned() }
            };
            if !embedded.is_empty() {
                OwnedSrs::from_user_input(&embedded)?
            } else {
                log::warn!(
                    "Dataset '{}' has no embedded SRS; assuming EPSG:4326 (pass --source-srs EPSG:XXXX if projected)",
                    path.display()
                );
                OwnedSrs::from_epsg(4326)?
            }
        };

        let source_wkt = src_srs.to_wkt().unwrap_or_default();
        let wgs84 = OwnedSrs::from_epsg(4326)?;
        let is_epsg_4326 = src_srs.is_same(&wgs84);

        let px_to_src = |col: f64, row: f64| -> (f64, f64) {
            (
                gt[0] + col * gt[1] + row * gt[2],
                gt[3] + col * gt[4] + row * gt[5],
            )
        };

        let mut xs = Vec::new();
        let mut ys = Vec::new();
        let steps = 16usize;
        for s in 0..=steps {
            let t = s as f64 / steps as f64;
            for (c, r) in [
                (t * width as f64, 0.0),
                (t * width as f64, height as f64),
                (0.0, t * height as f64),
                (width as f64, t * height as f64),
            ] {
                let (x, y) = px_to_src(c, r);
                xs.push(x);
                ys.push(y);
            }
        }

        if !is_epsg_4326 {
            let ct = OwnedTransform::new(&src_srs, &wgs84)
                .context("Failed to create CoordTransform from source SRS to EPSG:4326")?;
            let mut zs = vec![0.0; xs.len()];
            ct.transform(&mut xs, &mut ys, &mut zs)?;
        }

        let west = xs.iter().copied().fold(f64::INFINITY, f64::min);
        let east = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let south = ys.iter().copied().fold(f64::INFINITY, f64::min);
        let north = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let bounds_4326 = GeoBounds::new(west, south, east, north).clamp_global();

        let deg_x = bounds_4326.width_deg() / width.max(1) as f64;
        let deg_y = bounds_4326.height_deg() / height.max(1) as f64;
        let pixel_size_deg = deg_x.min(deg_y);

        Ok(Self {
            path: path.to_path_buf(),
            width,
            height,
            bounds_4326,
            pixel_size_deg,
            nodata,
            is_epsg_4326,
            source_wkt,
            geotransform: gt,
        })
    }
}

struct BandWindow {
    raw: Vec<f32>,
    x0: isize,
    y0: isize,
    win_w: usize,
    win_h: usize,
    buf_w: usize,
    buf_h: usize,
}

impl BandWindow {
    /// Sample source pixel `(col, row)` in dataset coordinates, mapping cleanly when downsampled.
    #[inline]
    fn sample(&self, col: isize, row: isize, w: isize, h: isize) -> Option<f32> {
        if col < 0 || col >= w || row < 0 || row >= h {
            return None;
        }
        let cc = if self.buf_w == self.win_w {
            (col - self.x0).clamp(0, self.buf_w as isize - 1) as usize
        } else {
            (((col - self.x0) as f64 * self.buf_w as f64) / self.win_w as f64)
                .floor()
                .clamp(0.0, (self.buf_w - 1) as f64) as usize
        };
        let rr = if self.buf_h == self.win_h {
            (row - self.y0).clamp(0, self.buf_h as isize - 1) as usize
        } else {
            (((row - self.y0) as f64 * self.buf_h as f64) / self.win_h as f64)
                .floor()
                .clamp(0.0, (self.buf_h - 1) as f64) as usize
        };
        Some(self.raw[rr * self.buf_w + cc])
    }
}

/// Output of reading an entire `S × S` aligned super-tile in ONE single GDALRasterIO + ONE OCTTransform.
pub struct SuperTileGrid {
    /// Grid side length in samples: `S * 64 + 5` (covers `S` tiles with 2-pixel halo on all sides).
    pub side_samples: usize,
    /// Elevations in meters, row-major South->North, West->East (`side_samples * side_samples`).
    pub heights: Vec<f32>,
    /// Per-sample validity flag (`1` = inside DEM & non-nodata, `0` = nodata/outside).
    pub valid: Vec<u8>,
}

impl SuperTileGrid {
    /// Extract the `69×69` halo heightmap for sub-tile `(tx, ty)` (`0 <= tx, ty < S`).
    /// Returns `None` if the sub-tile's 65×65 core contains zero valid samples.
    pub fn extract_subtile(&self, tx: usize, ty: usize) -> Option<Vec<f32>> {
        let ox = tx * TILE_CELLS;
        let oy = ty * TILE_CELLS;
        let stride = self.side_samples;

        // Check if core 65×65 has at least 1 valid DEM pixel
        let mut any_valid = false;
        'check: for ly in TILE_HALO..TILE_HALO + TILE_CELLS + 1 {
            let row_off = (oy + ly) * stride + ox;
            for lx in TILE_HALO..TILE_HALO + TILE_CELLS + 1 {
                if self.valid[row_off + lx] != 0 {
                    any_valid = true;
                    break 'check;
                }
            }
        }
        if !any_valid {
            return None;
        }

        let mut out = Vec::with_capacity(HALO_GRID_SIZE * HALO_GRID_SIZE);
        for ly in 0..HALO_GRID_SIZE {
            let row_off = (oy + ly) * stride + ox;
            out.extend_from_slice(&self.heights[row_off..row_off + HALO_GRID_SIZE]);
        }
        Some(out)
    }
}

/// Per-thread GDAL reader (each worker opens its own lightweight dataset handle).
pub struct ThreadDemReader {
    meta: DemMetadata,
    ds: OwnedDataset,
    inv_gt: [f64; 6],
    to_src_transform: Option<OwnedTransform>,
    geoid: Option<Arc<GeoidModel>>,
    vertical_shift: f64,
    nodata_fill: f32,
}

impl ThreadDemReader {
    pub fn open(
        meta: &DemMetadata,
        vertical_mode: VerticalDatumMode,
        vertical_shift: f64,
        nodata_fill: f32,
    ) -> Result<Self> {
        let geoid = match vertical_mode {
            VerticalDatumMode::Wgs84 => Some(GeoidModel::load(None)?),
            VerticalDatumMode::Preserve => None,
        };
        Self::open_with_geoid(meta, geoid, vertical_shift, nodata_fill)
    }

    /// Open a per-thread GDAL reader sharing an already-loaded `GeoidModel` (`Arc`, zero duplication).
    pub fn open_with_geoid(
        meta: &DemMetadata,
        geoid: Option<Arc<GeoidModel>>,
        vertical_shift: f64,
        nodata_fill: f32,
    ) -> Result<Self> {
        let ds = OwnedDataset::open_readonly(&meta.path)?;
        let gt = meta.geotransform;
        let det = gt[1] * gt[5] - gt[2] * gt[4];
        if det.abs() < 1e-24 {
            return Err(anyhow!("Singular GDAL geotransform"));
        }
        let inv_gt = [
            (gt[2] * gt[3] - gt[0] * gt[5]) / det,
            gt[5] / det,
            -gt[2] / det,
            (gt[0] * gt[4] - gt[1] * gt[3]) / det,
            -gt[4] / det,
            gt[1] / det,
        ];

        // Pure 2D horizontal transform (EPSG:4326 -> source CRS); vertical datum conversion
        // is handled deterministically via `GeoidModel` (`h_WGS84 = H_ortho + N(lon, lat)`).
        let to_src_transform = if !meta.is_epsg_4326 {
            let src_srs = if !meta.source_wkt.is_empty() {
                OwnedSrs::from_user_input(&meta.source_wkt)?
            } else {
                OwnedSrs::from_epsg(4326)?
            };
            let wgs84_2d = OwnedSrs::from_epsg(4326)?;
            if !src_srs.is_same(&wgs84_2d) {
                Some(OwnedTransform::new(&wgs84_2d, &src_srs)?)
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            meta: meta.clone(),
            ds,
            inv_gt,
            to_src_transform,
            geoid,
            vertical_shift,
            nodata_fill,
        })
    }

    /// Read a regular geographic grid `(side × side)` covering `S × S` aligned tiles at zoom `z_base`
    /// starting at `(base_x0, base_y0)` in **ONE single `GDALRasterIO` call** and **ONE `OCTTransform`**.
    ///
    /// Returns `Ok(None)` if the super-tile does not intersect the DEM at all.
    pub fn read_supertile_grid(
        &self,
        z_base: u8,
        base_x0: u32,
        base_y0: u32,
        side_tiles: usize,
    ) -> Result<Option<SuperTileGrid>> {
        let tile_deg = TileCoord::tile_deg(z_base);
        let west = -180.0 + base_x0 as f64 * tile_deg;
        let south = -90.0 + base_y0 as f64 * tile_deg;
        let step_deg = tile_deg / TILE_CELLS as f64;
        let side_samples = side_tiles * TILE_CELLS + 1 + 2 * TILE_HALO;

        self.read_regular_grid(west, south, step_deg, step_deg, side_samples)
    }

    /// Sample a single `69×69` tile halo heightmap.
    pub fn read_tile_halo(&self, bounds: &GeoBounds) -> Result<Option<Vec<f32>>> {
        let step_lon = bounds.width_deg() / TILE_CELLS as f64;
        let step_lat = bounds.height_deg() / TILE_CELLS as f64;
        let Some(grid) = self.read_regular_grid(
            bounds.west,
            bounds.south,
            step_lon,
            step_lat,
            HALO_GRID_SIZE,
        )?
        else {
            return Ok(None);
        };
        Ok(grid.extract_subtile(0, 0))
    }

    /// Read a Float32 GDAL band window, downsampling directly in GDAL when the source window
    /// exceeds `max_buf_dim` (coarse low-zoom super-tiles), and recovering row-by-row on partial
    /// I/O errors (unreadable rows become NaN/NoData).
    fn read_band_window(
        band: sys::GDALRasterBandH,
        x0: isize,
        y0: isize,
        win_w: usize,
        win_h: usize,
        max_buf_dim: usize,
    ) -> BandWindow {
        let buf_w = win_w.min(max_buf_dim).max(1);
        let buf_h = win_h.min(max_buf_dim).max(1);
        let mut raw = vec![f32::NAN; buf_w * buf_h];
        let io_err = unsafe {
            sys::GDALRasterIO(
                band,
                sys::GDALRWFlag::GF_Read,
                x0 as c_int,
                y0 as c_int,
                win_w as c_int,
                win_h as c_int,
                raw.as_mut_ptr() as *mut c_void,
                buf_w as c_int,
                buf_h as c_int,
                sys::GDALDataType::GDT_Float32,
                0,
                0,
            )
        };
        if io_err != sys::CPLErr::CE_None {
            log::warn!(
                "GDALRasterIO failed on window ({x0}, {y0}, {win_w}x{win_h} -> {buf_w}x{buf_h}, err={io_err:?}); recovering valid scanlines..."
            );
            for dy in 0..buf_h {
                let src_y = if buf_h == win_h {
                    y0 + dy as isize
                } else {
                    y0 + (((dy as f64 + 0.5) * win_h as f64) / buf_h as f64)
                        .floor()
                        .clamp(0.0, (win_h - 1) as f64) as isize
                };
                let row_slice = &mut raw[dy * buf_w..(dy + 1) * buf_w];
                let row_err = unsafe {
                    sys::GDALRasterIO(
                        band,
                        sys::GDALRWFlag::GF_Read,
                        x0 as c_int,
                        src_y as c_int,
                        win_w as c_int,
                        1,
                        row_slice.as_mut_ptr() as *mut c_void,
                        buf_w as c_int,
                        1,
                        sys::GDALDataType::GDT_Float32,
                        0,
                        0,
                    )
                };
                if row_err != sys::CPLErr::CE_None {
                    row_slice.fill(f32::NAN);
                }
            }
        }
        BandWindow {
            raw,
            x0,
            y0,
            win_w,
            win_h,
            buf_w,
            buf_h,
        }
    }

    fn read_regular_grid(
        &self,
        west: f64,
        south: f64,
        step_lon: f64,
        step_lat: f64,
        side_samples: usize,
    ) -> Result<Option<SuperTileGrid>> {
        let n = side_samples * side_samples;
        let w = self.meta.width as isize;
        let h = self.meta.height as isize;
        let ig = self.inv_gt;
        let halo_f = TILE_HALO as f64;

        let lon_min = (west - halo_f * step_lon).clamp(-180.0, 180.0);
        let lon_max = (west + ((side_samples as isize - 1 - TILE_HALO as isize) as f64) * step_lon)
            .clamp(-180.0, 180.0);
        let lat_min = (south - halo_f * step_lat).clamp(-90.0, 90.0);
        let lat_max = (south
            + ((side_samples as isize - 1 - TILE_HALO as isize) as f64) * step_lat)
            .clamp(-90.0, 90.0);

        // Precompute either fast 4-corner bilinear geoid (accurate to < 0.2 mm on <= 0.1 deg
        // super-tiles, avoiding 1M+ lookups/allocations) or exact per-pixel geoid on coarse tiles.
        let use_bilinear_geoid =
            self.geoid.is_some() && (lon_max - lon_min) <= 0.1 && (lat_max - lat_min) <= 0.1;
        let geoid_corners: [f32; 4] = if use_bilinear_geoid {
            let g = self.geoid.as_ref().unwrap();
            [
                g.undulation_m(lon_min, lat_min) as f32, // SW
                g.undulation_m(lon_max, lat_min) as f32, // SE
                g.undulation_m(lon_min, lat_max) as f32, // NW
                g.undulation_m(lon_max, lat_max) as f32, // NE
            ]
        } else {
            [0.0; 4]
        };
        let inv_span = 1.0 / (side_samples.saturating_sub(1).max(1) as f32);

        let nodata = self.meta.nodata.map(|v| v as f32);
        let is_valid = |val: f32| -> bool {
            if !val.is_finite() {
                return false;
            }
            if let Some(nd) = nodata {
                (val - nd).abs() > 1e-4
            } else {
                true
            }
        };

        // Fast zero-allocation path for EPSG:4326 datasets (including all multi-CRS warped VRTs):
        // compute pixel window analytically, read GDAL once, skip all-NoData super-tiles in < 0.2 ms!
        if self.to_src_transform.is_none() {
            let mut min_col = f64::INFINITY;
            let mut max_col = f64::NEG_INFINITY;
            let mut min_row = f64::INFINITY;
            let mut max_row = f64::NEG_INFINITY;
            for &(lon, lat) in &[
                (lon_min, lat_min),
                (lon_max, lat_min),
                (lon_min, lat_max),
                (lon_max, lat_max),
            ] {
                let c = ig[0] + ig[1] * lon + ig[2] * lat - 0.5;
                let r = ig[3] + ig[4] * lon + ig[5] * lat - 0.5;
                min_col = min_col.min(c);
                max_col = max_col.max(c);
                min_row = min_row.min(r);
                max_row = max_row.max(r);
            }

            if max_col < -1.0 || min_col > w as f64 || max_row < -1.0 || min_row > h as f64 {
                return Ok(None);
            }

            let x0 = (min_col.floor() as isize).clamp(0, w - 1);
            let x1 = (max_col.ceil() as isize).clamp(0, w - 1);
            let y0 = (min_row.floor() as isize).clamp(0, h - 1);
            let y1 = (max_row.ceil() as isize).clamp(0, h - 1);
            let win_w = (x1 - x0 + 1) as usize;
            let win_h = (y1 - y0 + 1) as usize;

            let band = unsafe { sys::GDALGetRasterBand(self.ds.0, 1) };
            if band.is_null() {
                return Err(anyhow!("GDALGetRasterBand(1) returned null"));
            }
            let win = Self::read_band_window(band, x0, y0, win_w, win_h, side_samples * 2);
            if !win.raw.iter().any(|&v| is_valid(v)) {
                return Ok(None);
            }

            let sample_px = |col: isize, row: isize| -> Option<f32> {
                win.sample(col, row, w, h).filter(|&v| is_valid(v))
            };

            let mut heights = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            let mut valid_count = 0usize;
            let vshift = self.vertical_shift as f32;

            for hy in 0..side_samples {
                let gy = hy as isize - TILE_HALO as isize;
                let lat = (south + gy as f64 * step_lat).clamp(-90.0, 90.0);
                let ty = hy as f32 * inv_span;
                let n_west = geoid_corners[0] + (geoid_corners[2] - geoid_corners[0]) * ty;
                let n_east = geoid_corners[1] + (geoid_corners[3] - geoid_corners[1]) * ty;
                let c_lat = ig[0] + ig[2] * lat - 0.5;
                let r_lat = ig[3] + ig[5] * lat - 0.5;

                for hx in 0..side_samples {
                    let gx = hx as isize - TILE_HALO as isize;
                    let lon = (west + gx as f64 * step_lon).clamp(-180.0, 180.0);
                    let c = c_lat + ig[1] * lon;
                    let r = r_lat + ig[4] * lon;
                    let c0 = c.floor() as isize;
                    let r0 = r.floor() as isize;
                    let fc = (c - c0 as f64).clamp(0.0, 1.0) as f32;
                    let fr = (r - r0 as f64).clamp(0.0, 1.0) as f32;

                    let s00 = sample_px(c0, r0);
                    let s10 = sample_px(c0 + 1, r0);
                    let s01 = sample_px(c0, r0 + 1);
                    let s11 = sample_px(c0 + 1, r0 + 1);

                    let (val, is_ok) = match (s00, s10, s01, s11) {
                        (Some(a), Some(b), Some(c_), Some(d)) => {
                            let top = a * (1.0 - fc) + b * fc;
                            let bot = c_ * (1.0 - fc) + d * fc;
                            (top * (1.0 - fr) + bot * fr, 1u8)
                        }
                        _ => {
                            let mut sum = 0.0_f32;
                            let mut cnt = 0.0_f32;
                            for s in [s00, s10, s01, s11].into_iter().flatten() {
                                sum += s;
                                cnt += 1.0;
                            }
                            if cnt > 0.0 {
                                (sum / cnt, 1u8)
                            } else {
                                (self.nodata_fill, 0u8)
                            }
                        }
                    };

                    if is_ok != 0 {
                        valid_count += 1;
                    }
                    let n_undul = if use_bilinear_geoid {
                        let tx = hx as f32 * inv_span;
                        n_west + (n_east - n_west) * tx
                    } else if let Some(ref g) = self.geoid {
                        g.undulation_m(lon, lat) as f32
                    } else {
                        0.0
                    };
                    heights.push(val + n_undul + vshift);
                    valid.push(is_ok);
                }
            }

            return if valid_count == 0 {
                Ok(None)
            } else {
                Ok(Some(SuperTileGrid {
                    side_samples,
                    heights,
                    valid,
                }))
            };
        }

        // Projected CRS path:
        // For all super-tiles (side_samples > HALO_GRID_SIZE), project only a control grid
        // with adaptive cell size (<= ~0.02 deg, < 0.5 mm horizontal error) and interpolate
        // (col, row, geoid) bilinearly inside each cell, avoiding 1M+ PROJ/geoid calls!
        let ct = self.to_src_transform.as_ref().unwrap();
        if side_samples > HALO_GRID_SIZE {
            let span_deg = (lon_max - lon_min).max(lat_max - lat_min);
            let coarse_step: usize = if span_deg <= 0.25 {
                64
            } else if span_deg <= 1.0 {
                16
            } else {
                8
            };
            let mut g_idx: Vec<usize> = Vec::with_capacity(side_samples / coarse_step + 2);
            let mut pos = 0usize;
            while pos < side_samples - 1 {
                g_idx.push(pos);
                pos += coarse_step;
            }
            g_idx.push(side_samples - 1);
            let cg_n = g_idx.len();

            let mut cxs = Vec::with_capacity(cg_n * cg_n);
            let mut cys = Vec::with_capacity(cg_n * cg_n);
            let mut cg_geoid: Vec<f32> = if self.geoid.is_some() && !use_bilinear_geoid {
                Vec::with_capacity(cg_n * cg_n)
            } else {
                Vec::new()
            };
            for &hy in &g_idx {
                let gy = hy as isize - TILE_HALO as isize;
                let lat = (south + gy as f64 * step_lat).clamp(-90.0, 90.0);
                for &hx in &g_idx {
                    let gx = hx as isize - TILE_HALO as isize;
                    let lon = (west + gx as f64 * step_lon).clamp(-180.0, 180.0);
                    cxs.push(lon);
                    cys.push(lat);
                    if !use_bilinear_geoid {
                        if let Some(ref g) = self.geoid {
                            cg_geoid.push(g.undulation_m(lon, lat) as f32);
                        }
                    }
                }
            }
            let mut czs = vec![0.0_f64; cg_n * cg_n];
            ct.transform(&mut cxs, &mut cys, &mut czs)?;

            let mut cg_cols = Vec::with_capacity(cg_n * cg_n);
            let mut cg_rows = Vec::with_capacity(cg_n * cg_n);
            let mut min_col = f64::INFINITY;
            let mut max_col = f64::NEG_INFINITY;
            let mut min_row = f64::INFINITY;
            let mut max_row = f64::NEG_INFINITY;
            for i in 0..cg_n * cg_n {
                let c = ig[0] + ig[1] * cxs[i] + ig[2] * cys[i] - 0.5;
                let r = ig[3] + ig[4] * cxs[i] + ig[5] * cys[i] - 0.5;
                min_col = min_col.min(c);
                max_col = max_col.max(c);
                min_row = min_row.min(r);
                max_row = max_row.max(r);
                cg_cols.push(c);
                cg_rows.push(r);
            }

            if max_col < -1.0 || min_col > w as f64 || max_row < -1.0 || min_row > h as f64 {
                return Ok(None);
            }

            let x0 = ((min_col.floor() as isize) - 1).clamp(0, w - 1);
            let x1 = ((max_col.ceil() as isize) + 1).clamp(0, w - 1);
            let y0 = ((min_row.floor() as isize) - 1).clamp(0, h - 1);
            let y1 = ((max_row.ceil() as isize) + 1).clamp(0, h - 1);
            let win_w = (x1 - x0 + 1) as usize;
            let win_h = (y1 - y0 + 1) as usize;

            let band = unsafe { sys::GDALGetRasterBand(self.ds.0, 1) };
            if band.is_null() {
                return Err(anyhow!("GDALGetRasterBand(1) returned null"));
            }
            let win = Self::read_band_window(band, x0, y0, win_w, win_h, side_samples * 2);
            if !win.raw.iter().any(|&v| is_valid(v)) {
                return Ok(None);
            }

            let sample_px = |col: isize, row: isize| -> Option<f32> {
                win.sample(col, row, w, h).filter(|&v| is_valid(v))
            };

            let mut heights = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            let mut valid_count = 0usize;
            let vshift = self.vertical_shift as f32;

            let mut cy = 0usize;
            for hy in 0..side_samples {
                while cy + 2 < cg_n && hy >= g_idx[cy + 1] {
                    cy += 1;
                }
                let y_a = g_idx[cy];
                let y_b = g_idx[cy + 1];
                let fy = (hy - y_a) as f64 / (y_b - y_a).max(1) as f64;
                let ty = hy as f32 * inv_span;
                let n_west = geoid_corners[0] + (geoid_corners[2] - geoid_corners[0]) * ty;
                let n_east = geoid_corners[1] + (geoid_corners[3] - geoid_corners[1]) * ty;

                let row_a = cy * cg_n;
                let row_b = (cy + 1) * cg_n;
                let mut cx = 0usize;
                for hx in 0..side_samples {
                    while cx + 2 < cg_n && hx >= g_idx[cx + 1] {
                        cx += 1;
                    }
                    let x_a = g_idx[cx];
                    let x_b = g_idx[cx + 1];
                    let fx = (hx - x_a) as f64 / (x_b - x_a).max(1) as f64;

                    let i00 = row_a + cx;
                    let i10 = row_a + cx + 1;
                    let i01 = row_b + cx;
                    let i11 = row_b + cx + 1;

                    let c_top = cg_cols[i00] + (cg_cols[i10] - cg_cols[i00]) * fx;
                    let c_bot = cg_cols[i01] + (cg_cols[i11] - cg_cols[i01]) * fx;
                    let c = c_top + (c_bot - c_top) * fy;

                    let r_top = cg_rows[i00] + (cg_rows[i10] - cg_rows[i00]) * fx;
                    let r_bot = cg_rows[i01] + (cg_rows[i11] - cg_rows[i01]) * fx;
                    let r = r_top + (r_bot - r_top) * fy;

                    let c0 = c.floor() as isize;
                    let r0 = r.floor() as isize;
                    let fc = (c - c0 as f64).clamp(0.0, 1.0) as f32;
                    let fr = (r - r0 as f64).clamp(0.0, 1.0) as f32;

                    let s00 = sample_px(c0, r0);
                    let s10 = sample_px(c0 + 1, r0);
                    let s01 = sample_px(c0, r0 + 1);
                    let s11 = sample_px(c0 + 1, r0 + 1);

                    let (val, is_ok) = match (s00, s10, s01, s11) {
                        (Some(a), Some(b), Some(c_), Some(d)) => {
                            let top = a * (1.0 - fc) + b * fc;
                            let bot = c_ * (1.0 - fc) + d * fc;
                            (top * (1.0 - fr) + bot * fr, 1u8)
                        }
                        _ => {
                            let mut sum = 0.0_f32;
                            let mut cnt = 0.0_f32;
                            for s in [s00, s10, s01, s11].into_iter().flatten() {
                                sum += s;
                                cnt += 1.0;
                            }
                            if cnt > 0.0 {
                                (sum / cnt, 1u8)
                            } else {
                                (self.nodata_fill, 0u8)
                            }
                        }
                    };

                    if is_ok != 0 {
                        valid_count += 1;
                    }
                    let n_undul = if use_bilinear_geoid {
                        let tx = hx as f32 * inv_span;
                        n_west + (n_east - n_west) * tx
                    } else if !cg_geoid.is_empty() {
                        let g_top = cg_geoid[i00] + (cg_geoid[i10] - cg_geoid[i00]) * fx as f32;
                        let g_bot = cg_geoid[i01] + (cg_geoid[i11] - cg_geoid[i01]) * fx as f32;
                        g_top + (g_bot - g_top) * fy as f32
                    } else {
                        0.0
                    };
                    heights.push(val + n_undul + vshift);
                    valid.push(is_ok);
                }
            }

            return if valid_count == 0 {
                Ok(None)
            } else {
                Ok(Some(SuperTileGrid {
                    side_samples,
                    heights,
                    valid,
                }))
            };
        }

        // Exact projected CRS path for coarse tiles (> 0.25 deg)
        {
            let mut cxs = [lon_min, lon_max, lon_min, lon_max];
            let mut cys = [lat_min, lat_min, lat_max, lat_max];
            let mut czs = [0.0_f64; 4];
            ct.transform(&mut cxs, &mut cys, &mut czs)?;
            let mut bmin_c = f64::INFINITY;
            let mut bmax_c = f64::NEG_INFINITY;
            let mut bmin_r = f64::INFINITY;
            let mut bmax_r = f64::NEG_INFINITY;
            for i in 0..4 {
                let c = ig[0] + ig[1] * cxs[i] + ig[2] * cys[i] - 0.5;
                let r = ig[3] + ig[4] * cxs[i] + ig[5] * cys[i] - 0.5;
                bmin_c = bmin_c.min(c);
                bmax_c = bmax_c.max(c);
                bmin_r = bmin_r.min(r);
                bmax_r = bmax_r.max(r);
            }
            // Small margin for projection curvature on large tiles
            let pad = if (lon_max - lon_min) <= 0.1 {
                16.0
            } else {
                512.0
            };
            if bmax_c < -pad || bmin_c > w as f64 + pad || bmax_r < -pad || bmin_r > h as f64 + pad
            {
                return Ok(None);
            }
        }

        let mut xs = Vec::with_capacity(n);
        let mut ys = Vec::with_capacity(n);
        let mut geoid_n: Vec<f32> = if self.geoid.is_some() && !use_bilinear_geoid {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };

        for hy in 0..side_samples {
            let gy = hy as isize - TILE_HALO as isize;
            let lat = (south + gy as f64 * step_lat).clamp(-90.0, 90.0);
            for hx in 0..side_samples {
                let gx = hx as isize - TILE_HALO as isize;
                let lon = (west + gx as f64 * step_lon).clamp(-180.0, 180.0);
                xs.push(lon);
                ys.push(lat);
                if !use_bilinear_geoid {
                    if let Some(ref g) = self.geoid {
                        geoid_n.push(g.undulation_m(lon, lat) as f32);
                    }
                }
            }
        }

        let mut zs = vec![0.0_f64; n];
        ct.transform(&mut xs, &mut ys, &mut zs)?;
        drop(zs);

        let mut min_col = f64::INFINITY;
        let mut max_col = f64::NEG_INFINITY;
        let mut min_row = f64::INFINITY;
        let mut max_row = f64::NEG_INFINITY;

        let mut pcols = Vec::with_capacity(n);
        let mut prows = Vec::with_capacity(n);
        for i in 0..n {
            let c = ig[0] + ig[1] * xs[i] + ig[2] * ys[i] - 0.5;
            let r = ig[3] + ig[4] * xs[i] + ig[5] * ys[i] - 0.5;
            if c < min_col {
                min_col = c;
            }
            if c > max_col {
                max_col = c;
            }
            if r < min_row {
                min_row = r;
            }
            if r > max_row {
                max_row = r;
            }
            pcols.push(c);
            prows.push(r);
        }
        drop(xs);
        drop(ys);

        if max_col < -1.0 || min_col > w as f64 || max_row < -1.0 || min_row > h as f64 {
            return Ok(None);
        }

        let x0 = (min_col.floor() as isize).clamp(0, w - 1);
        let x1 = (max_col.ceil() as isize).clamp(0, w - 1);
        let y0 = (min_row.floor() as isize).clamp(0, h - 1);
        let y1 = (max_row.ceil() as isize).clamp(0, h - 1);

        let win_w = (x1 - x0 + 1) as usize;
        let win_h = (y1 - y0 + 1) as usize;

        let band = unsafe { sys::GDALGetRasterBand(self.ds.0, 1) };
        if band.is_null() {
            return Err(anyhow!("GDALGetRasterBand(1) returned null"));
        }
        let win = Self::read_band_window(band, x0, y0, win_w, win_h, side_samples * 2);
        if !win.raw.iter().any(|&v| is_valid(v)) {
            return Ok(None);
        }

        let sample_px = |col: isize, row: isize| -> Option<f32> {
            win.sample(col, row, w, h).filter(|&v| is_valid(v))
        };

        let mut heights = Vec::with_capacity(n);
        let mut valid = Vec::with_capacity(n);
        let mut valid_count = 0usize;
        let vshift = self.vertical_shift as f32;

        for i in 0..n {
            let c = pcols[i];
            let r = prows[i];
            let c0 = c.floor() as isize;
            let r0 = r.floor() as isize;
            let fc = (c - c0 as f64).clamp(0.0, 1.0) as f32;
            let fr = (r - r0 as f64).clamp(0.0, 1.0) as f32;

            let s00 = sample_px(c0, r0);
            let s10 = sample_px(c0 + 1, r0);
            let s01 = sample_px(c0, r0 + 1);
            let s11 = sample_px(c0 + 1, r0 + 1);

            let (val, is_ok) = match (s00, s10, s01, s11) {
                (Some(a), Some(b), Some(c_), Some(d)) => {
                    let top = a * (1.0 - fc) + b * fc;
                    let bot = c_ * (1.0 - fc) + d * fc;
                    (top * (1.0 - fr) + bot * fr, 1u8)
                }
                _ => {
                    let mut sum = 0.0_f32;
                    let mut cnt = 0.0_f32;
                    for s in [s00, s10, s01, s11].into_iter().flatten() {
                        sum += s;
                        cnt += 1.0;
                    }
                    if cnt > 0.0 {
                        (sum / cnt, 1u8)
                    } else {
                        (self.nodata_fill, 0u8)
                    }
                }
            };

            if is_ok != 0 {
                valid_count += 1;
            }
            let n_undul = if use_bilinear_geoid {
                let hy = i / side_samples;
                let hx = i % side_samples;
                let ty = hy as f32 * inv_span;
                let tx = hx as f32 * inv_span;
                let n_west = geoid_corners[0] + (geoid_corners[2] - geoid_corners[0]) * ty;
                let n_east = geoid_corners[1] + (geoid_corners[3] - geoid_corners[1]) * ty;
                n_west + (n_east - n_west) * tx
            } else if geoid_n.is_empty() {
                0.0
            } else {
                geoid_n[i]
            };
            heights.push(val + n_undul + vshift);
            valid.push(is_ok);
        }

        if valid_count == 0 {
            Ok(None)
        } else {
            Ok(Some(SuperTileGrid {
                side_samples,
                heights,
                valid,
            }))
        }
    }
}

/// Multi-CRS per-thread reader that opens each native-CRS zone VRT directly (lazily on first hit).
///
/// This completely eliminates nested `source.vrt -> VRTWarpedDataset -> zone.vrt` proxy-pool
/// eviction crashes in GDAL under multi-threaded 1 m workloads while also being faster.
pub struct MultiZoneDemReader {
    zones: Vec<(DemMetadata, Option<ThreadDemReader>)>,
    geoid: Option<Arc<GeoidModel>>,
    vertical_shift: f64,
    nodata_fill: f32,
}

impl MultiZoneDemReader {
    /// Construct a lazy multi-zone reader spanning `zone_metas` (ordered coarsest -> finest).
    pub fn new(
        zone_metas: &[DemMetadata],
        geoid: Option<Arc<GeoidModel>>,
        vertical_shift: f64,
        nodata_fill: f32,
    ) -> Self {
        let zones = zone_metas.iter().map(|m| (m.clone(), None)).collect();
        Self {
            zones,
            geoid,
            vertical_shift,
            nodata_fill,
        }
    }

    /// Read a super-tile elevation grid across any intersecting native-CRS zone(s),
    /// returning `Ok(None)` when the super-tile contains only NoData or lies outside all zones.
    pub fn read_supertile_grid(
        &mut self,
        z_base: u8,
        base_x0: u32,
        base_y0: u32,
        side_tiles: usize,
    ) -> Result<Option<SuperTileGrid>> {
        let tile_deg = TileCoord::tile_deg(z_base);
        let step_deg = tile_deg / TILE_CELLS as f64;
        let pad = (TILE_HALO as f64 + 1.0) * step_deg;
        let west = -180.0 + base_x0 as f64 * tile_deg - pad;
        let south = -90.0 + base_y0 as f64 * tile_deg - pad;
        let east = -180.0 + (base_x0 as f64 + side_tiles as f64) * tile_deg + pad;
        let north = -90.0 + (base_y0 as f64 + side_tiles as f64) * tile_deg + pad;
        let query = GeoBounds::new(west, south, east, north);

        let mut merged: Option<SuperTileGrid> = None;
        for (meta, reader_slot) in &mut self.zones {
            if !meta.bounds_4326.intersects(&query) {
                continue;
            }
            if reader_slot.is_none() {
                *reader_slot = Some(ThreadDemReader::open_with_geoid(
                    meta,
                    self.geoid.clone(),
                    self.vertical_shift,
                    self.nodata_fill,
                )?);
            }
            let rdr = reader_slot.as_ref().unwrap();
            if let Some(grid) = rdr.read_supertile_grid(z_base, base_x0, base_y0, side_tiles)? {
                match &mut merged {
                    None => merged = Some(grid),
                    Some(acc) => {
                        // Later (finer) zones overwrite earlier (coarser) zones wherever valid
                        for i in 0..acc.valid.len() {
                            if grid.valid[i] != 0 {
                                acc.heights[i] = grid.heights[i];
                                acc.valid[i] = 1;
                            }
                        }
                    }
                }
            }
        }
        Ok(merged)
    }
}

/// Generate a realistic multi-feature synthetic GeoTIFF DEM in EPSG:4326 for testing.
pub fn create_synthetic_dem_geotiff(
    path: &Path,
    bounds: GeoBounds,
    width: usize,
    height: usize,
) -> Result<()> {
    ensure_gdal_registered();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let drv_name = CString::new("GTiff")?;
    let driver = unsafe { sys::GDALGetDriverByName(drv_name.as_ptr()) };
    if driver.is_null() {
        return Err(anyhow!("GDAL GTiff driver not available"));
    }

    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
    let c_path = CString::new(path_str)?;

    let ds_h = unsafe {
        sys::GDALCreate(
            driver,
            c_path.as_ptr(),
            width as c_int,
            height as c_int,
            1,
            sys::GDALDataType::GDT_Float32,
            ptr::null_mut(),
        )
    };
    if ds_h.is_null() {
        return Err(anyhow!("GDALCreate failed for '{}'", path.display()));
    }
    let ds = OwnedDataset(ds_h);

    let dx = bounds.width_deg() / width as f64;
    let dy = bounds.height_deg() / height as f64;
    let mut gt = [bounds.west, dx, 0.0, bounds.north, 0.0, -dy];
    unsafe {
        if sys::GDALSetGeoTransform(ds.0, gt.as_mut_ptr()) != sys::CPLErr::CE_None {
            return Err(anyhow!("GDALSetGeoTransform failed"));
        }
    }

    let srs = OwnedSrs::from_epsg(4326)?;
    let wkt = CString::new(srs.to_wkt()?)?;
    unsafe {
        if sys::GDALSetProjection(ds.0, wkt.as_ptr()) != sys::CPLErr::CE_None {
            return Err(anyhow!("GDALSetProjection failed"));
        }
    }

    let mut data = vec![0.0_f32; width * height];
    for row in 0..height {
        let v = 1.0 - (row as f64 + 0.5) / height as f64;
        for col in 0..width {
            let u = (col as f64 + 0.5) / width as f64;
            let z = if u < 0.25 && v < 0.4 {
                100.0
            } else if u < 0.5 && v >= 0.4 {
                100.0 + 1200.0 * (u - 0.25).max(0.0) + 500.0 * (v - 0.4)
            } else {
                let du = u - 0.72;
                let dv = v - 0.68;
                let dome = 900.0 * (-(du * du + dv * dv) / 0.035).exp();
                let dist_ridge = ((u - 0.55) * 0.7 + (v - 0.30) * 0.7).abs();
                let ridge = (650.0 - 4500.0 * dist_ridge).max(0.0);
                let cliff = if u > 0.82 && v < 0.45 { 280.0 } else { 0.0 };
                let hills = 45.0 * (u * 14.0).sin() * (v * 11.0).cos();
                120.0 + dome + ridge + cliff + hills
            };
            data[row * width + col] = z as f32;
        }
    }

    let band = unsafe { sys::GDALGetRasterBand(ds.0, 1) };
    unsafe {
        sys::GDALSetRasterNoDataValue(band, -9999.0);
        let io_err = sys::GDALRasterIO(
            band,
            sys::GDALRWFlag::GF_Write,
            0,
            0,
            width as c_int,
            height as c_int,
            data.as_mut_ptr() as *mut c_void,
            width as c_int,
            height as c_int,
            sys::GDALDataType::GDT_Float32,
            0,
            0,
        );
        if io_err != sys::CPLErr::CE_None {
            return Err(anyhow!("GDALRasterIO write failed: {:?}", io_err));
        }
        sys::GDALFlushCache(ds.0);
    }

    Ok(())
}
