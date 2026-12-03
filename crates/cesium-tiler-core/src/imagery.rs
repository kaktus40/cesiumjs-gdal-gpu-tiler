//! Streaming bottom-up orthoimagery pyramid builder (`WebP` / `JPEG` / `PNG`) producing
//! standard **MBTiles 1.3 (`.mbtiles` / `.sqlite`)** archives or **TMS/XYZ static directories**
//! (`{z}/{x}/{y}.{ext}` + `tilemapresource.xml`) ready for CesiumJS, `cesium-viewer`, and `cesium-export`.
//!
//! Key architectural & performance properties:
//! - **Provider-agnostic**: consumes any GDAL-readable RGB/RGBA/grayscale imagery (GeoTIFF, COG,
//!   JPEG2000 / IGN BD ORTHO®, Sentinel-2, NAIP, multi-CRS flat or nested folders) via parallel
//!   header probing and a per-CRS-zone 2D spatial grid index (`DirectZoneMosaic`).
//! - **Direct source-tile reading with per-thread LRU handle cache (zero VRT / `GDALProxyPool`)**:
//!   each reader thread opens only the 1–4 intersecting source files directly (capped at 12 open
//!   handles per thread) and reads at 1:1 output resolution (engaging built-in JPEG2000/COG
//!   wavelet overviews automatically). This avoids `GDALProxyPoolDataset` multi-thread crashes
//!   and scales linearly across 16+ CPU cores (~20×–30× faster on multi-file JPEG2000 datasets).
//! - **Exact per-file spatial pruning**: enumerates only super-tiles whose footprint genuinely
//!   intersects at least one source raster — zero ocean/foreign-border waste.
//! - **Dual-path bilinear resampling & 2×2 box downsampling**: zero-division opaque fast paths
//!   on interior land tiles + exact premultiplied-alpha blending on transparent borders (zero dark halos).
//! - **Native SIMD encoding via GDAL `/vsimem/`**: `WEBP` / `JPEG` / `PNG` with zero extra Rust
//!   image crates + dedicated async SQLite writer thread (standard MBTiles 1.3 ROWID table with
//!   `PRAGMA page_size = 4096`, yielding ~7.5% SQLite overhead vs ~71% with `WITHOUT ROWID` on
//!   10 KiB WebP blobs), plus crash-safe `--resume`.

use crate::gdal_io::{ensure_gdal_registered, DemMetadata};
use crate::imagery_checkpoint::{
    fifo_from_snapshot, ImageryCheckpoint, ImageryFifoEntry, ImageryLevelSnapshot,
};
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::pyramid::{apply_low_priority, morton2d};
use crate::storage::OutputFormat;
use crate::tiling::{GeoBounds, TileCoord};
use crate::vrt::{discover_and_classify_rasters, DiscoveredSrsGroup};
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Serializes `OSRSetFromUserInput` / `OCTNewCoordinateTransformation` calls across reader threads
/// to avoid concurrent `libproj` SQLite metadata lookups during startup.
static OSR_INIT_LOCK: Mutex<()> = Mutex::new(());
const DIRECT_LRU_CAP: usize = 32;

const EARTH_HALF_CIRC_M: f64 = 20_037_508.342_789_244;
const WEBMERCATOR_MAX_LAT: f64 = 85.051_128_779_806_59;
const IMAGERY_BATCH_TILES: usize = 2048;
const IMAGERY_BATCH_BYTES: usize = 32 * 1024 * 1024;
/// Morton FIFO snapshots are tiny: save often so a JPEG2000 segfault loses at most
/// a few seconds of work, and never pays the legacy O(N) z_st replay on resume.
const IMAGERY_CHECKPOINT_INTERVAL_ST: usize = 256;
const IMAGERY_CHECKPOINT_INTERVAL_SECS: u64 = 15;
/// Stable GDAL C ABI constant for 8-bit unsigned integer bands (`GDT_Byte` in GDAL <= 3.12, `GDT_UInt8` in GDAL 3.13+).
const GDAL_TYPE_BYTE: sys::GDALDataType::Type = 1;

static VSIMEM_SEQ: AtomicU64 = AtomicU64::new(1);

/// Encoded raster image format for generated imagery tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageryTileFormat {
    /// WebP (recommended: ~30–40% smaller than JPEG + full alpha transparency, native CesiumJS support).
    Webp,
    /// JPEG (universal legacy compatibility, opaque RGB).
    Jpeg,
    /// PNG (lossless compression with full alpha transparency).
    Png,
}

impl ImageryTileFormat {
    /// File extension without leading dot (`"webp"`, `"jpg"`, or `"png"`).
    pub fn ext(&self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }

    /// Standard HTTP `Content-Type` MIME string.
    pub fn mime(&self) -> &'static str {
        match self {
            Self::Webp => "image/webp",
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }

    fn gdal_driver(&self) -> &'static str {
        match self {
            Self::Webp => "WEBP",
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
        }
    }
}

/// Spatial tiling grid scheme for imagery pyramids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageryScheme {
    /// Standard Web Mercator (`EPSG:3857`, `2^z × 2^z`, MBTiles 1.3 TMS `y = 0` South).
    WebMercator,
    /// Cesium Geodetic (`EPSG:4326`, `2^(z+1) × 2^z`, TMS `y = 0` South — 1:1 with `quantized-mesh-1.0`).
    Geodetic,
}

impl ImageryScheme {
    /// Canonical EPSG string (`"EPSG:3857"` or `"EPSG:4326"`).
    pub fn epsg(&self) -> &'static str {
        match self {
            Self::WebMercator => "EPSG:3857",
            Self::Geodetic => "EPSG:4326",
        }
    }

    /// Number of tile columns at zoom `z`.
    #[inline]
    pub fn tiles_x(&self, z: u8) -> u32 {
        match self {
            Self::WebMercator => 1u32 << z,
            Self::Geodetic => 1u32 << (z + 1),
        }
    }

    /// Number of tile rows at zoom `z`.
    #[inline]
    pub fn tiles_y(&self, z: u8) -> u32 {
        1u32 << z
    }

    /// Compute native projection bounds `(min_x, min_y, max_x, max_y)` for TMS tile `(z, x, y)`.
    pub fn tile_proj_bounds(&self, z: u8, x: u32, y: u32) -> (f64, f64, f64, f64) {
        match self {
            Self::WebMercator => {
                let n = (1u64 << z) as f64;
                let span = (2.0 * EARTH_HALF_CIRC_M) / n;
                let min_x = -EARTH_HALF_CIRC_M + x as f64 * span;
                let min_y = -EARTH_HALF_CIRC_M + y as f64 * span;
                (min_x, min_y, min_x + span, min_y + span)
            }
            Self::Geodetic => {
                let b = TileCoord::new(z, x, y).bounds();
                (b.west, b.south, b.east, b.north)
            }
        }
    }

    /// Convert a TMS tile `(z, x, y)` into geographic `EPSG:4326` bounds.
    pub fn tile_bounds_4326(&self, z: u8, x: u32, y: u32) -> GeoBounds {
        match self {
            Self::WebMercator => {
                let (mx0, my0, mx1, my1) = self.tile_proj_bounds(z, x, y);
                let (w, s) = mercator_to_lonlat(mx0, my0);
                let (e, n) = mercator_to_lonlat(mx1, my1);
                GeoBounds::new(w, s, e, n)
            }
            Self::Geodetic => TileCoord::new(z, x, y).bounds(),
        }
    }

    /// Return all TMS tiles `(x_min..=x_max, y_min..=y_max)` intersecting `bounds` at zoom `z`.
    pub fn tile_range_for_bounds(&self, z: u8, bounds: &GeoBounds) -> (u32, u32, u32, u32) {
        let nx = self.tiles_x(z);
        let ny = self.tiles_y(z);
        match self {
            Self::WebMercator => {
                let (mx0, my0) = lonlat_to_mercator(
                    bounds.west.clamp(-180.0, 180.0),
                    bounds
                        .south
                        .clamp(-WEBMERCATOR_MAX_LAT, WEBMERCATOR_MAX_LAT),
                );
                let (mx1, my1) = lonlat_to_mercator(
                    bounds.east.clamp(-180.0, 180.0),
                    bounds
                        .north
                        .clamp(-WEBMERCATOR_MAX_LAT, WEBMERCATOR_MAX_LAT),
                );
                let span = (2.0 * EARTH_HALF_CIRC_M) / nx as f64;
                let x0 = (((mx0 + EARTH_HALF_CIRC_M) / span).floor() as i64).clamp(0, nx as i64 - 1)
                    as u32;
                let x1 = ((((mx1 + EARTH_HALF_CIRC_M) / span) - 1e-12).floor() as i64)
                    .clamp(0, nx as i64 - 1) as u32;
                let y0 = (((my0 + EARTH_HALF_CIRC_M) / span).floor() as i64).clamp(0, ny as i64 - 1)
                    as u32;
                let y1 = ((((my1 + EARTH_HALF_CIRC_M) / span) - 1e-12).floor() as i64)
                    .clamp(0, ny as i64 - 1) as u32;
                (x0, y0, x1.max(x0), y1.max(y0))
            }
            Self::Geodetic => {
                let r = crate::tiling::tiles_for_bounds(z, bounds);
                (r.start_x, r.start_y, r.end_x, r.end_y)
            }
        }
    }

    /// Estimate the optimal `max_zoom` from source pixel spacing in `EPSG:4326` degrees.
    pub fn compute_max_zoom(&self, pixel_size_deg: f64, tile_size: u32) -> u8 {
        let px = pixel_size_deg.max(1e-9);
        let ts = tile_size.max(64) as f64;
        let base_deg_per_px = match self {
            Self::WebMercator => 360.0 / ts,
            Self::Geodetic => 180.0 / ts,
        };
        let z = (base_deg_per_px / px).log2().ceil();
        (z as i32).clamp(0, 21) as u8
    }
}

#[inline]
fn lonlat_to_mercator(lon_deg: f64, lat_deg: f64) -> (f64, f64) {
    let x = lon_deg * EARTH_HALF_CIRC_M / 180.0;
    let lat_rad = lat_deg
        .clamp(-WEBMERCATOR_MAX_LAT, WEBMERCATOR_MAX_LAT)
        .to_radians();
    let y = ((std::f64::consts::FRAC_PI_4 + 0.5 * lat_rad).tan().ln())
        * (EARTH_HALF_CIRC_M / std::f64::consts::PI);
    (x, y)
}

#[inline]
fn mercator_to_lonlat(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / EARTH_HALF_CIRC_M) * 180.0;
    let lat = (2.0 * (y * std::f64::consts::PI / EARTH_HALF_CIRC_M).exp().atan()
        - std::f64::consts::FRAC_PI_2)
        .to_degrees();
    (lon.clamp(-180.0, 180.0), lat.clamp(-90.0, 90.0))
}

/// Configuration for building an imagery tile pyramid (`cesium-tiler build-imagery`).
#[derive(Debug, Clone)]
pub struct ImageryConfig {
    /// One or more input imagery files or directories (GeoTIFF, JP2, COG, VRT, etc.).
    pub inputs: Vec<PathBuf>,
    /// Output directory (`--format dir`) or `.mbtiles` / `.sqlite` path (`--format sqlite`).
    pub output: PathBuf,
    /// Storage container (`OutputFormat::Sqlite` MBTiles 1.3 or `OutputFormat::Dir`).
    pub output_format: OutputFormat,
    /// Encoded image tile format (`Webp`, `Jpeg`, or `Png`).
    pub tile_format: ImageryTileFormat,
    /// Lossy encoding quality (`1..=100`, default `82` for WebP / `85` for JPEG; ignored for PNG).
    pub quality: u8,
    /// Tiling grid scheme (`WebMercator` default or `Geodetic`).
    pub scheme: ImageryScheme,
    /// Optional CRS override (e.g. `"EPSG:2154"`) for rasters without embedded SRS.
    pub source_srs: Option<String>,
    /// Automatically build a unified multi-resolution VRT (default: `true`).
    pub auto_vrt: bool,
    /// Coarsest zoom level generated (default: `0`).
    pub min_zoom: u8,
    /// Finest zoom level (`None` computes automatically from source resolution).
    pub max_zoom: Option<u8>,
    /// Output tile edge length in pixels (`256` standard, or `512` hi-DPI).
    pub tile_size: u32,
    /// Optional exact RGB collar color treated as transparent NoData (e.g. `Some([0, 0, 0])` for black borders).
    pub nodata_rgb: Option<[u8; 3]>,
    /// Parallel CPU encoding threads (`None` => `max(1, cores - 2)`).
    pub workers: Option<usize>,
    /// Parallel GDAL reader threads (`None` => `clamp(workers / 2, 1, 4)`).
    pub gdal_readers: Option<usize>,
    /// Lower OS CPU & disk I/O priority so desktop workstation stays responsive.
    pub low_priority: bool,
    /// Resume an interrupted SQLite/MBTiles imagery build from already-committed super-tiles.
    pub resume: bool,
    /// Optional `Ctrl-C` cancellation flag.
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl Default for ImageryConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./output/imagery.mbtiles"),
            output_format: OutputFormat::Sqlite,
            tile_format: ImageryTileFormat::Webp,
            quality: 82,
            scheme: ImageryScheme::WebMercator,
            source_srs: None,
            auto_vrt: true,
            min_zoom: 0,
            max_zoom: None,
            tile_size: 256,
            nodata_rgb: None,
            workers: None,
            gdal_readers: None,
            low_priority: false,
            resume: false,
            cancel_flag: None,
        }
    }
}

/// Per-zoom statistics for a generated imagery pyramid.
#[derive(Debug, Clone)]
pub struct ImageryLevelStats {
    /// Zoom level.
    pub zoom: u8,
    /// Number of non-empty tiles written at this zoom level.
    pub tiles_written: u64,
    /// Total encoded bytes written at this zoom level.
    pub total_bytes: u64,
}

/// Summary metrics returned by [`build_imagery_pyramid`].
#[derive(Debug, Clone)]
pub struct ImageryStats {
    /// Coarsest zoom level generated.
    pub min_zoom: u8,
    /// Finest zoom level generated.
    pub max_zoom: u8,
    /// Geographic bounding box (`EPSG:4326`).
    pub bounds: GeoBounds,
    /// Encoded image format.
    pub tile_format: ImageryTileFormat,
    /// Tiling scheme (`WebMercator` or `Geodetic`).
    pub scheme: ImageryScheme,
    /// Wall-clock elapsed time in seconds.
    pub elapsed_secs: f64,
    /// Total non-empty tiles written across all zoom levels.
    pub total_tiles: u64,
    /// Total encoded image bytes written across all zoom levels.
    pub total_bytes: u64,
    /// `true` if stopped cleanly via `cancel_flag`.
    pub interrupted: bool,
    /// Per-zoom breakdown from `max_zoom` down to `min_zoom`.
    pub levels: Vec<ImageryLevelStats>,
}

// --- Direct native-CRS spatial tile mosaic (zero VRT, zero GDALProxyPoolDataset) ---

/// Serializes rare `JP2OpenJPEG` CPU fallback calls (`GDALOpen` / `GDALDatasetRasterIO` / `GDALClose`)
/// when `nvJPEG2000` is active on GPU, preventing `libopenjp2` concurrent heap corruption (`free(): invalid pointer`)
/// with zero impact on GPU-accelerated throughput.
static JP2_GDAL_FALLBACK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    ensure_gdal_registered();
    let c_path = CString::new(
        path.to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 imagery path '{}'", path.display()))?,
    )?;
    let ds = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
    if ds.is_null() {
        return Err(anyhow!(
            "GDALOpen failed while probing '{}'",
            path.display()
        ));
    }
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
struct SourceTileInfo {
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
    bounds_4326: GeoBounds,
    px_res_deg: f64,
}

/// Spatial grid index of all source rasters sharing one native CRS (ordered coarsest -> finest).
struct DirectZoneMosaic {
    srs: String,
    bounds_4326: GeoBounds,
    tiles: Vec<SourceTileInfo>,
    cell_w: f64,
    cell_h: f64,
    grid: HashMap<(i64, i64), Vec<usize>>,
    global_tiles: Vec<usize>,
}

impl DirectZoneMosaic {
    fn build(group: &DiscoveredSrsGroup, rayon_pool: &rayon::ThreadPool) -> Result<Self> {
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
    fn open(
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
        let c_path = CString::new(
            path.to_str()
                .ok_or_else(|| anyhow!("Non-UTF8 imagery path '{}'", path.display()))?,
        )?;
        let h = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
        if h.is_null() {
            return Err(anyhow!("GDALOpen failed for '{}'", path.display()));
        }
        if self.lru.len() >= DIRECT_LRU_CAP {
            self.lru.remove(0);
        }
        self.lru.push((tile_idx, OwnedGdalDs(h)));
        Ok(h)
    }

    /// Read an `S*tile_size × S*tile_size` RGBA buffer (top-down row order: row 0 = North!)
    /// covering `side_tiles × side_tiles` TMS tiles starting at `(base_x0, base_y0)`.
    fn read_supertile_rgba(
        &mut self,
        scheme: ImageryScheme,
        z: u8,
        base_x0: u32,
        base_y0: u32,
        side_tiles: usize,
        tile_size: usize,
    ) -> Result<Option<Vec<u8>>> {
        let (x0_p, y0_p, _, _) = scheme.tile_proj_bounds(z, base_x0, base_y0);
        let (_, _, x1_p, y1_p) = scheme.tile_proj_bounds(
            z,
            base_x0 + side_tiles as u32 - 1,
            base_y0 + side_tiles as u32 - 1,
        );
        let side_px = side_tiles * tile_size;
        let dx = (x1_p - x0_p) / side_px as f64;
        let dy = (y1_p - y0_p) / side_px as f64;

        // Build coarse 64-px control grid (top-down: row 0 = North = y1_p - 0.5*dy)
        const STEP: usize = 64;
        let mut g_idx = Vec::with_capacity(side_px / STEP + 2);
        let mut p = 0usize;
        while p < side_px - 1 {
            g_idx.push(p);
            p += STEP;
        }
        g_idx.push(side_px - 1);
        let cg_n = g_idx.len();

        let mut cxs = Vec::with_capacity(cg_n * cg_n);
        let mut cys = Vec::with_capacity(cg_n * cg_n);
        for &py in &g_idx {
            let y_val = y1_p - (py as f64 + 0.5) * dy;
            for &px in &g_idx {
                let x_val = x0_p + (px as f64 + 0.5) * dx;
                cxs.push(x_val);
                cys.push(y_val);
            }
        }
        if let Some(ref ct) = self.ct_from_scheme {
            let mut czs = vec![0.0_f64; cg_n * cg_n];
            let ok = unsafe {
                sys::OCTTransform(
                    ct.0,
                    (cg_n * cg_n) as c_int,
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
        for i in 0..cg_n * cg_n {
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
        let mut cg_cols = vec![0.0_f64; cg_n * cg_n];
        let mut cg_rows = vec![0.0_f64; cg_n * cg_n];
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
            let mut cx_min = cg_n;
            let mut cx_max = 0usize;
            let mut cy_min = cg_n;
            let mut cy_max = 0usize;

            for gy in 0..cg_n {
                for gx in 0..cg_n {
                    let i = gy * cg_n + gx;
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
                    g_idx[cx_min.saturating_sub(1)],
                    g_idx[(cx_max + 1).min(cg_n - 1)],
                    g_idx[cy_min.saturating_sub(1)],
                    g_idx[(cy_max + 1).min(cg_n - 1)],
                )
            } else {
                // Source tile lies strictly inside a single 64-px coarse cell
                (0, side_px - 1, 0, side_px - 1)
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
            let out_buf = out.get_or_insert_with(|| vec![0u8; side_px * side_px * 4]);

            if all_opaque {
                let max_x = read_w - 1;
                let max_y = read_h - 1;
                let row_stride = read_w * nb;
                let mut cy = 0usize;
                for py in py_min..=py_max {
                    while cy + 2 < cg_n && py >= g_idx[cy + 1] {
                        cy += 1;
                    }
                    let fy = (py - g_idx[cy]) as f64 / (g_idx[cy + 1] - g_idx[cy]).max(1) as f64;
                    let row_a = cy * cg_n;
                    let row_b = (cy + 1) * cg_n;
                    let dst_row = py * side_px * 4;

                    let mut cx = 0usize;
                    for px in px_min..=px_max {
                        while cx + 2 < cg_n && px >= g_idx[cx + 1] {
                            cx += 1;
                        }
                        let fx =
                            (px - g_idx[cx]) as f64 / (g_idx[cx + 1] - g_idx[cx]).max(1) as f64;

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
                    while cy + 2 < cg_n && py >= g_idx[cy + 1] {
                        cy += 1;
                    }
                    let fy = (py - g_idx[cy]) as f64 / (g_idx[cy + 1] - g_idx[cy]).max(1) as f64;
                    let row_a = cy * cg_n;
                    let row_b = (cy + 1) * cg_n;

                    let mut cx = 0usize;
                    for px in px_min..=px_max {
                        while cx + 2 < cg_n && px >= g_idx[cx + 1] {
                            cx += 1;
                        }
                        let fx =
                            (px - g_idx[cx]) as f64 / (g_idx[cx + 1] - g_idx[cx]).max(1) as f64;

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

                        let dst = (py * side_px + px) * 4;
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

struct MultiZoneDirectReader {
    zones: Vec<(Arc<DirectZoneMosaic>, Option<DirectZoneReader>)>,
    scheme: ImageryScheme,
    nodata_rgb: Option<[u8; 3]>,
}

impl MultiZoneDirectReader {
    fn new(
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

    fn read_supertile_rgba(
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
            if let Some(rgba) =
                rdr.read_supertile_rgba(self.scheme, z, base_x0, base_y0, side_tiles, tile_size)?
            {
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

/// Extract one `tile_size × tile_size` RGBA sub-tile `(tx, ty)` (TMS `ty=0` South -> bottom of top-down buffer)
/// from a `side_tiles × side_tiles` top-down RGBA super-tile buffer.
fn extract_subtile_rgba(
    st_rgba: &[u8],
    side_tiles: usize,
    tile_size: usize,
    tx: usize,
    ty_tms: usize,
) -> Option<Vec<u8>> {
    let side_px = side_tiles * tile_size;
    let ox = tx * tile_size;
    let oy = (side_tiles - 1 - ty_tms) * tile_size;
    let mut tile = vec![0u8; tile_size * tile_size * 4];
    let mut any_visible = false;
    for row in 0..tile_size {
        let src_off = ((oy + row) * side_px + ox) * 4;
        let dst_off = row * tile_size * 4;
        let slice = &st_rgba[src_off..src_off + tile_size * 4];
        if !any_visible && (3..slice.len()).step_by(4).any(|i| slice[i] > 0) {
            any_visible = true;
        }
        tile[dst_off..dst_off + tile_size * 4].copy_from_slice(slice);
    }
    if any_visible {
        Some(tile)
    } else {
        None
    }
}

/// Premultiplied-alpha 2×2 box downsampling of 4 TMS child tiles `[SW, SE, NW, NE]` into 1 parent tile.
fn downsample_quad_rgba(quads: [&Option<Vec<u8>>; 4], tile_size: usize) -> Option<Vec<u8>> {
    if quads.iter().all(|q| q.is_none()) {
        return None;
    }
    let half = tile_size / 2;
    let mut out = vec![0u8; tile_size * tile_size * 4];
    let mut any_visible = false;

    // Top-down output: top half = [NW (2), NE (3)], bottom half = [SW (0), SE (1)]
    let placements = [
        (2usize, 0usize, 0usize),
        (3, half, 0),
        (0, 0, half),
        (1, half, half),
    ];
    for (qi, dx, dy) in placements {
        let Some(ref src) = quads[qi] else {
            continue;
        };
        for py in 0..half {
            let sy = py * 2;
            let row0 = sy * tile_size * 4;
            let row1 = (sy + 1) * tile_size * 4;
            let dst_row = (dy + py) * tile_size * 4;
            for px in 0..half {
                let sx = px * 2 * 4;
                let a0 = src[row0 + sx + 3] as u32;
                let a1 = src[row0 + sx + 7] as u32;
                let a2 = src[row1 + sx + 3] as u32;
                let a3 = src[row1 + sx + 7] as u32;
                let a_sum = a0 + a1 + a2 + a3;
                if a_sum == 0 {
                    continue;
                }
                any_visible = true;
                let d = dst_row + (dx + px) * 4;
                if a_sum == 1020 {
                    // Fast integer shift path when all 4 source pixels are fully opaque (255)
                    out[d] = ((src[row0 + sx] as u32
                        + src[row0 + sx + 4] as u32
                        + src[row1 + sx] as u32
                        + src[row1 + sx + 4] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 1] = ((src[row0 + sx + 1] as u32
                        + src[row0 + sx + 5] as u32
                        + src[row1 + sx + 1] as u32
                        + src[row1 + sx + 5] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 2] = ((src[row0 + sx + 2] as u32
                        + src[row0 + sx + 6] as u32
                        + src[row1 + sx + 2] as u32
                        + src[row1 + sx + 6] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 3] = 255;
                    continue;
                }
                let r_sum = src[row0 + sx] as u32 * a0
                    + src[row0 + sx + 4] as u32 * a1
                    + src[row1 + sx] as u32 * a2
                    + src[row1 + sx + 4] as u32 * a3;
                let g_sum = src[row0 + sx + 1] as u32 * a0
                    + src[row0 + sx + 5] as u32 * a1
                    + src[row1 + sx + 1] as u32 * a2
                    + src[row1 + sx + 5] as u32 * a3;
                let b_sum = src[row0 + sx + 2] as u32 * a0
                    + src[row0 + sx + 6] as u32 * a1
                    + src[row1 + sx + 2] as u32 * a2
                    + src[row1 + sx + 6] as u32 * a3;

                out[d] = ((r_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 1] = ((g_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 2] = ((b_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 3] = ((a_sum + 2) / 4).min(255) as u8;
            }
        }
    }

    if any_visible {
        Some(out)
    } else {
        None
    }
}

#[cfg(unix)]
const WEBP_ENCODER_ABI_VERSION: c_int = 0x0210;

#[cfg(unix)]
#[repr(C)]
struct WebPConfig {
    lossless: c_int,
    quality: f32,
    method: c_int,
    image_hint: c_int,
    target_size: c_int,
    target_psnr: f32,
    segments: c_int,
    sns_strength: c_int,
    filter_strength: c_int,
    filter_sharpness: c_int,
    filter_type: c_int,
    autofilter: c_int,
    alpha_compression: c_int,
    alpha_filtering: c_int,
    alpha_quality: c_int,
    pass: c_int,
    show_compressed: c_int,
    preprocessing: c_int,
    partitions: c_int,
    partition_limit: c_int,
    emulate_jpeg_size: c_int,
    thread_level: c_int,
    low_memory: c_int,
    near_lossless: c_int,
    exact: c_int,
    use_delta_palette: c_int,
    use_sharp_yuv: c_int,
    qmin: c_int,
    qmax: c_int,
}

#[cfg(unix)]
#[repr(C)]
struct WebPPicture {
    use_argb: c_int,
    colorspace: c_int,
    width: c_int,
    height: c_int,
    y: *mut u8,
    u: *mut u8,
    v: *mut u8,
    y_stride: c_int,
    uv_stride: c_int,
    a: *mut u8,
    a_stride: c_int,
    pad1: [u32; 2],
    argb: *mut u32,
    argb_stride: c_int,
    pad2: [u32; 3],
    writer: Option<unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> c_int>,
    custom_ptr: *mut c_void,
    extra_info_type: c_int,
    extra_info: *mut u8,
    stats: *mut c_void,
    error_code: c_int,
    progress_hook: *mut c_void,
    user_data: *mut c_void,
    pad3: [u32; 3],
    pad4: *mut u8,
    pad5: *mut u8,
    pad6: [u32; 8],
    memory_: *mut c_void,
    memory_argb_: *mut c_void,
    pad7: [*mut c_void; 2],
}

#[cfg(unix)]
unsafe extern "C" fn webp_vec_writer(
    data: *const u8,
    data_size: usize,
    picture: *const WebPPicture,
) -> c_int {
    if data_size == 0 {
        return 1;
    }
    if data.is_null() || picture.is_null() || (*picture).custom_ptr.is_null() {
        return 0;
    }
    let out = &mut *((*picture).custom_ptr as *mut Vec<u8>);
    out.extend_from_slice(std::slice::from_raw_parts(data, data_size));
    1
}

#[cfg(unix)]
struct LibWebpApi {
    config_init: unsafe extern "C" fn(*mut WebPConfig, c_int, f32, c_int) -> c_int,
    picture_init: unsafe extern "C" fn(*mut WebPPicture, c_int) -> c_int,
    picture_free: unsafe extern "C" fn(*mut WebPPicture),
    import_rgbx: unsafe extern "C" fn(*mut WebPPicture, *const u8, c_int) -> c_int,
    import_rgba: unsafe extern "C" fn(*mut WebPPicture, *const u8, c_int) -> c_int,
    encode: unsafe extern "C" fn(*const WebPConfig, *mut WebPPicture) -> c_int,
}

#[cfg(unix)]
fn libwebp_api() -> Option<&'static LibWebpApi> {
    static API: std::sync::OnceLock<Option<LibWebpApi>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        #[cfg(target_os = "macos")]
        let lib_names = [c"libwebp.7.dylib", c"libwebp.dylib"];
        #[cfg(not(target_os = "macos"))]
        let lib_names = [c"libwebp.so.7", c"libwebp.so"];
        let mut h = std::ptr::null_mut();
        for name in lib_names {
            h = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !h.is_null() {
                break;
            }
        }
        if h.is_null() {
            return None;
        }
        let config_init = libc::dlsym(h, c"WebPConfigInitInternal".as_ptr());
        let picture_init = libc::dlsym(h, c"WebPPictureInitInternal".as_ptr());
        let picture_free = libc::dlsym(h, c"WebPPictureFree".as_ptr());
        let import_rgbx = libc::dlsym(h, c"WebPPictureImportRGBX".as_ptr());
        let import_rgba = libc::dlsym(h, c"WebPPictureImportRGBA".as_ptr());
        let encode = libc::dlsym(h, c"WebPEncode".as_ptr());
        if config_init.is_null()
            || picture_init.is_null()
            || picture_free.is_null()
            || import_rgbx.is_null()
            || import_rgba.is_null()
            || encode.is_null()
        {
            return None;
        }
        Some(LibWebpApi {
            config_init: std::mem::transmute_copy(&config_init),
            picture_init: std::mem::transmute_copy(&picture_init),
            picture_free: std::mem::transmute_copy(&picture_free),
            import_rgbx: std::mem::transmute_copy(&import_rgbx),
            import_rgba: std::mem::transmute_copy(&import_rgba),
            encode: std::mem::transmute_copy(&encode),
        })
    })
    .as_ref()
}

/// Encode an `N×N` RGBA tile buffer into `WebP` / `JPEG` / `PNG` bytes.
/// Uses `libwebp` directly via `dlopen` (`method = 1`, zero `/vsimem/` overhead) when available,
/// otherwise falls back to GDAL's native `MEM` + `/vsimem/` drivers.
pub fn encode_rgba_tile(
    rgba: &[u8],
    tile_size: usize,
    format: ImageryTileFormat,
    quality: u8,
) -> Result<Vec<u8>> {
    let is_opaque = (3..rgba.len()).step_by(4).all(|i| rgba[i] == 255);
    #[cfg(unix)]
    if format == ImageryTileFormat::Webp {
        if let Some(wp) = libwebp_api() {
            let mut cfg: WebPConfig = unsafe { std::mem::zeroed() };
            let mut pic: WebPPicture = unsafe { std::mem::zeroed() };
            if unsafe { (wp.config_init)(&mut cfg, 0, quality as f32, WEBP_ENCODER_ABI_VERSION) }
                != 0
                && unsafe { (wp.picture_init)(&mut pic, WEBP_ENCODER_ABI_VERSION) } != 0
            {
                // Fast speed/size trade-off (~2-4x faster than default method=4 for ~5% larger output).
                cfg.method = 1;
                pic.width = tile_size as c_int;
                pic.height = tile_size as c_int;
                let mut out: Vec<u8> = Vec::with_capacity(16 * 1024);
                pic.writer = Some(webp_vec_writer);
                pic.custom_ptr = (&mut out as *mut Vec<u8>) as *mut c_void;
                let stride = (tile_size * 4) as c_int;
                let imported = if is_opaque {
                    unsafe { (wp.import_rgbx)(&mut pic, rgba.as_ptr(), stride) }
                } else {
                    unsafe { (wp.import_rgba)(&mut pic, rgba.as_ptr(), stride) }
                };
                let ok = imported != 0 && unsafe { (wp.encode)(&cfg, &mut pic) } != 0;
                unsafe { (wp.picture_free)(&mut pic) };
                if ok && !out.is_empty() {
                    return Ok(out);
                }
            }
        }
    }

    ensure_gdal_registered();
    let out_bands: usize = match format {
        ImageryTileFormat::Jpeg => 3,
        ImageryTileFormat::Webp | ImageryTileFormat::Png => {
            if is_opaque {
                3
            } else {
                4
            }
        }
    };

    let mem_drv_name = c"MEM";
    let dst_drv_name = match format {
        ImageryTileFormat::Webp => c"WEBP",
        ImageryTileFormat::Jpeg => c"JPEG",
        ImageryTileFormat::Png => c"PNG",
    };
    let seq = VSIMEM_SEQ.fetch_add(1, Ordering::Relaxed);
    let vsimem_path = CString::new(format!("/vsimem/ct_img_{seq}.{}", format.ext()))?;
    let empty_name = c"";

    unsafe {
        let mem_drv = sys::GDALGetDriverByName(mem_drv_name.as_ptr());
        let dst_drv = sys::GDALGetDriverByName(dst_drv_name.as_ptr());
        if mem_drv.is_null() || dst_drv.is_null() {
            return Err(anyhow!(
                "GDAL driver '{}' or 'MEM' is unavailable",
                format.gdal_driver()
            ));
        }

        let mem_ds = sys::GDALCreate(
            mem_drv,
            empty_name.as_ptr(),
            tile_size as c_int,
            tile_size as c_int,
            out_bands as c_int,
            GDAL_TYPE_BYTE,
            ptr::null_mut(),
        );
        if mem_ds.is_null() {
            return Err(anyhow!("GDALCreate(MEM) returned null"));
        }

        let band_map: [c_int; 4] = [1, 2, 3, 4];
        let io_err = sys::GDALDatasetRasterIO(
            mem_ds,
            sys::GDALRWFlag::GF_Write,
            0,
            0,
            tile_size as c_int,
            tile_size as c_int,
            rgba.as_ptr() as *mut c_void,
            tile_size as c_int,
            tile_size as c_int,
            GDAL_TYPE_BYTE,
            out_bands as c_int,
            band_map.as_ptr() as *mut c_int,
            4,
            (tile_size * 4) as c_int,
            1,
        );
        if io_err != sys::CPLErr::CE_None {
            sys::GDALClose(mem_ds);
            return Err(anyhow!("GDALDatasetRasterIO(MEM write) failed"));
        }

        let q = quality.clamp(1, 100);
        let opt_cstr = match format {
            ImageryTileFormat::Webp | ImageryTileFormat::Jpeg => {
                CString::new(format!("QUALITY={q}"))?
            }
            ImageryTileFormat::Png => CString::new("ZLEVEL=6")?,
        };
        let mut opt_ptrs: [*mut c_char; 2] = [opt_cstr.as_ptr() as *mut c_char, ptr::null_mut()];

        let out_ds = sys::GDALCreateCopy(
            dst_drv,
            vsimem_path.as_ptr(),
            mem_ds,
            0,
            opt_ptrs.as_mut_ptr(),
            None,
            ptr::null_mut(),
        );
        sys::GDALClose(mem_ds);
        if out_ds.is_null() {
            sys::VSIUnlink(vsimem_path.as_ptr());
            return Err(anyhow!("GDALCreateCopy({}) failed", format.gdal_driver()));
        }
        sys::GDALClose(out_ds);

        let mut len: sys::vsi_l_offset = 0;
        let ptr = sys::VSIGetMemFileBuffer(vsimem_path.as_ptr(), &mut len, 0);
        let bytes = if !ptr.is_null() && len > 0 {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        } else {
            Vec::new()
        };
        sys::VSIUnlink(vsimem_path.as_ptr());

        if bytes.is_empty() {
            return Err(anyhow!("Encoded imagery buffer was empty"));
        }
        Ok(bytes)
    }
}

/// Decode an encoded WebP/JPEG/PNG tile back into an RGBA buffer (`tile_size × tile_size × 4`)
/// via GDAL `/vsimem/` (used to replay already-committed `z_st` tiles into the parent FIFO on `--resume`).
fn decode_rgba_tile(encoded: &[u8], ext: &str, tile_size: usize) -> Result<Vec<u8>> {
    ensure_gdal_registered();
    let seq = VSIMEM_SEQ.fetch_add(1, Ordering::Relaxed);
    let vsimem_path = CString::new(format!("/vsimem/ct_dec_{seq}.{ext}"))?;
    unsafe {
        let fp = sys::VSIFileFromMemBuffer(
            vsimem_path.as_ptr(),
            encoded.as_ptr() as *mut u8,
            encoded.len() as sys::vsi_l_offset,
            0,
        );
        if fp.is_null() {
            return Err(anyhow!("VSIFileFromMemBuffer failed during resume decode"));
        }
        sys::VSIFCloseL(fp);

        let ds = sys::GDALOpen(vsimem_path.as_ptr(), sys::GDALAccess::GA_ReadOnly);
        if ds.is_null() {
            sys::VSIUnlink(vsimem_path.as_ptr());
            return Err(anyhow!("GDALOpen(/vsimem/) failed during resume decode"));
        }
        let nb = (sys::GDALGetRasterCount(ds) as usize).clamp(1, 4);
        let mut out = vec![255u8; tile_size * tile_size * 4];
        let band_map: [c_int; 4] = match nb {
            1 => [1, 1, 1, 0],
            2 => [1, 1, 1, 2],
            3 => [1, 2, 3, 0],
            _ => [1, 2, 3, 4],
        };
        let req_bands: c_int = if nb == 1 || nb == 3 { 3 } else { 4 };
        let io_err = sys::GDALDatasetRasterIO(
            ds,
            sys::GDALRWFlag::GF_Read,
            0,
            0,
            sys::GDALGetRasterXSize(ds),
            sys::GDALGetRasterYSize(ds),
            out.as_mut_ptr() as *mut c_void,
            tile_size as c_int,
            tile_size as c_int,
            GDAL_TYPE_BYTE,
            req_bands,
            band_map.as_ptr() as *mut c_int,
            4,
            (tile_size * 4) as c_int,
            1,
        );
        sys::GDALClose(ds);
        sys::VSIUnlink(vsimem_path.as_ptr());
        if io_err != sys::CPLErr::CE_None {
            return Err(anyhow!("GDALDatasetRasterIO(resume decode) failed"));
        }
        Ok(out)
    }
}

// --- Async MBTiles 1.3 SQLite / Directory sink for imagery ---

enum ImgSinkCmd {
    WriteBatch(Vec<(TileCoord, Vec<u8>)>),
    Flush(mpsc::Sender<Result<()>>),
    WriteMeta(Vec<(String, String)>, mpsc::Sender<Result<()>>),
    Shutdown(mpsc::Sender<Result<()>>),
}

enum ImagerySink {
    Dir {
        root: PathBuf,
        ext: &'static str,
    },
    Sqlite {
        tx: Option<SyncSender<ImgSinkCmd>>,
        worker: Option<JoinHandle<()>>,
    },
}

impl ImagerySink {
    fn open(
        output: &Path,
        format: OutputFormat,
        ext: &'static str,
    ) -> Result<(Self, PathBuf, Option<PathBuf>)> {
        match format {
            OutputFormat::Dir => {
                std::fs::create_dir_all(output)?;
                Ok((
                    Self::Dir {
                        root: output.to_path_buf(),
                        ext,
                    },
                    output.to_path_buf(),
                    None,
                ))
            }
            OutputFormat::Sqlite => {
                let (db_path, work_dir) = if output
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| {
                        e.eq_ignore_ascii_case("mbtiles")
                            || e.eq_ignore_ascii_case("sqlite")
                            || e.eq_ignore_ascii_case("db")
                    }) {
                    let parent = output
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."));
                    std::fs::create_dir_all(parent)?;
                    let stem = output
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("imagery");
                    (output.to_path_buf(), parent.join(format!(".{stem}_work")))
                } else {
                    std::fs::create_dir_all(output)?;
                    (output.join("imagery.mbtiles"), output.to_path_buf())
                };
                std::fs::create_dir_all(&work_dir)?;

                let conn = Connection::open(&db_path).with_context(|| {
                    format!("Failed to open imagery MBTiles '{}'", db_path.display())
                })?;
                conn.execute_batch(
                    "
                    PRAGMA page_size = 4096;
                    PRAGMA journal_mode = WAL;
                    PRAGMA synchronous = NORMAL;
                    PRAGMA temp_store = MEMORY;
                    PRAGMA cache_size = -262144;
                    PRAGMA wal_autocheckpoint = 4000;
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
                    );
                    ",
                )?;

                let (tx, rx) = sync_channel::<ImgSinkCmd>(16);
                let worker = std::thread::Builder::new()
                    .name("imagery-sqlite-writer".to_string())
                    .spawn(move || {
                        let mut conn = conn;
                        let mut pending: Vec<(TileCoord, Vec<u8>)> =
                            Vec::with_capacity(IMAGERY_BATCH_TILES);
                        let mut pending_bytes = 0usize;
                        let mut sticky_err: Option<String> = None;

                        let flush = |conn: &mut Connection,
                                     pending: &mut Vec<(TileCoord, Vec<u8>)>,
                                     pending_bytes: &mut usize|
                         -> Result<()> {
                            if pending.is_empty() {
                                return Ok(());
                            }
                            pending.sort_unstable_by_key(|(c, _)| (c.z, c.x, c.y));
                            let tx = conn.transaction()?;
                            {
                                let mut stmt = tx.prepare_cached(
                                    "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                                     VALUES (?1, ?2, ?3, ?4)",
                                )?;
                                for (c, d) in pending.iter() {
                                    stmt.execute(params![
                                        c.z as i64,
                                        c.x as i64,
                                        c.y as i64,
                                        d.as_slice()
                                    ])?;
                                }
                            }
                            tx.commit()?;
                            pending.clear();
                            *pending_bytes = 0;
                            Ok(())
                        };

                        while let Ok(cmd) = rx.recv() {
                            match cmd {
                                ImgSinkCmd::WriteBatch(batch) => {
                                    if sticky_err.is_some() {
                                        continue;
                                    }
                                    for (c, d) in batch {
                                        pending_bytes += d.len();
                                        pending.push((c, d));
                                    }
                                    if pending.len() >= IMAGERY_BATCH_TILES
                                        || pending_bytes >= IMAGERY_BATCH_BYTES
                                    {
                                        if let Err(e) = flush(&mut conn, &mut pending, &mut pending_bytes)
                                        {
                                            sticky_err = Some(format!("{e:#}"));
                                        }
                                    }
                                }
                                ImgSinkCmd::Flush(reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes)
                                    };
                                    let _ = reply.send(res);
                                }
                                ImgSinkCmd::WriteMeta(entries, reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes)
                                            .and_then(|()| {
                                                let tx = conn.transaction()?;
                                                {
                                                    let mut stmt = tx.prepare_cached(
                                                        "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                                                    )?;
                                                    for (k, v) in entries {
                                                        stmt.execute(params![k, v])?;
                                                    }
                                                }
                                                tx.commit()?;
                                                let _ = conn.execute_batch(
                                                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                                                );
                                                Ok(())
                                            })
                                    };
                                    let _ = reply.send(res);
                                }
                                ImgSinkCmd::Shutdown(reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes).map(
                                            |()| {
                                                let _ = conn.execute_batch(
                                                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                                                );
                                            },
                                        )
                                    };
                                    let _ = reply.send(res);
                                    break;
                                }
                            }
                        }
                        let _ = flush(&mut conn, &mut pending, &mut pending_bytes);
                    })?;

                Ok((
                    Self::Sqlite {
                        tx: Some(tx),
                        worker: Some(worker),
                    },
                    work_dir,
                    Some(db_path),
                ))
            }
        }
    }

    fn write_batch(&mut self, tiles: Vec<(TileCoord, Vec<u8>)>) -> Result<()> {
        if tiles.is_empty() {
            return Ok(());
        }
        match self {
            Self::Dir { root, ext } => {
                tiles
                    .par_iter()
                    .try_for_each(|(coord, data)| -> Result<()> {
                        let dest =
                            root.join(format!("{}/{}/{}.{}", coord.z, coord.x, coord.y, ext));
                        if let Some(p) = dest.parent() {
                            std::fs::create_dir_all(p)?;
                        }
                        let tmp = dest.with_extension(format!("{ext}.tmp"));
                        std::fs::write(&tmp, data)?;
                        std::fs::rename(&tmp, &dest)?;
                        Ok(())
                    })
            }
            Self::Sqlite { tx, .. } => tx
                .as_ref()
                .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                .send(ImgSinkCmd::WriteBatch(tiles))
                .map_err(|_| anyhow!("Imagery SQLite writer thread terminated")),
        }
    }

    /// Force pending SQLite tiles to disk. Called before every FIFO checkpoint so
    /// `--resume` never sees a checkpoint ahead of the committed MBTiles state.
    fn flush(&mut self) -> Result<()> {
        match self {
            Self::Dir { .. } => Ok(()),
            Self::Sqlite { tx, .. } => {
                let (rtx, rrx) = mpsc::channel();
                tx.as_ref()
                    .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                    .send(ImgSinkCmd::Flush(rtx))
                    .map_err(|_| anyhow!("Imagery SQLite writer thread terminated"))?;
                rrx.recv()
                    .map_err(|_| anyhow!("Imagery SQLite writer terminated before reply"))?
            }
        }
    }

    fn write_metadata(&mut self, entries: Vec<(String, String)>, tms_xml: &str) -> Result<()> {
        match self {
            Self::Dir { root, .. } => {
                let tmp = root.join("tilemapresource.xml.tmp");
                let dst = root.join("tilemapresource.xml");
                std::fs::write(&tmp, tms_xml)?;
                std::fs::rename(&tmp, &dst)?;
                Ok(())
            }
            Self::Sqlite { tx, .. } => {
                let (rtx, rrx) = mpsc::channel();
                tx.as_ref()
                    .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                    .send(ImgSinkCmd::WriteMeta(entries, rtx))
                    .map_err(|_| anyhow!("Imagery SQLite writer thread terminated"))?;
                rrx.recv()
                    .map_err(|_| anyhow!("Imagery SQLite writer terminated before reply"))?
            }
        }
    }
}

impl Drop for ImagerySink {
    fn drop(&mut self) {
        if let Self::Sqlite { tx, worker } = self {
            if let Some(sender) = tx.take() {
                let (rtx, rrx) = mpsc::channel();
                if sender.send(ImgSinkCmd::Shutdown(rtx)).is_ok() {
                    let _ = rrx.recv();
                }
            }
            if let Some(h) = worker.take() {
                let _ = h.join();
            }
        }
    }
}

/// Generate a standard OSGeo TMS `tilemapresource.xml` directly consumable by CesiumJS
/// `TileMapServiceImageryProvider`.
pub fn render_tilemapresource_xml(
    bounds: GeoBounds,
    scheme: ImageryScheme,
    format: ImageryTileFormat,
    tile_size: u32,
    min_zoom: u8,
    max_zoom: u8,
) -> String {
    let profile = match scheme {
        ImageryScheme::WebMercator => "mercator",
        ImageryScheme::Geodetic => "geodetic",
    };
    let (ox, oy, minx, miny, maxx, maxy) = match scheme {
        ImageryScheme::WebMercator => {
            let (mx0, my0) = lonlat_to_mercator(bounds.west, bounds.south);
            let (mx1, my1) = lonlat_to_mercator(bounds.east, bounds.north);
            (-EARTH_HALF_CIRC_M, -EARTH_HALF_CIRC_M, mx0, my0, mx1, my1)
        }
        ImageryScheme::Geodetic => (
            -180.0,
            -90.0,
            bounds.west,
            bounds.south,
            bounds.east,
            bounds.north,
        ),
    };
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <TileMap version=\"1.0.0\" tilemapservice=\"http://tms.osgeo.org/1.0.0\">\n\
           <Title>cesium-tiler imagery</Title>\n\
           <SRS>{}</SRS>\n\
           <BoundingBox minx=\"{minx:.8}\" miny=\"{miny:.8}\" maxx=\"{maxx:.8}\" maxy=\"{maxy:.8}\"/>\n\
           <Origin x=\"{ox:.8}\" y=\"{oy:.8}\"/>\n\
           <TileFormat width=\"{tile_size}\" height=\"{tile_size}\" mime-type=\"{}\" extension=\"{}\"/>\n\
           <TileSets profile=\"{profile}\">\n",
        scheme.epsg(),
        format.mime(),
        format.ext(),
    );
    for z in min_zoom..=max_zoom {
        let upp = match scheme {
            ImageryScheme::WebMercator => {
                (2.0 * EARTH_HALF_CIRC_M) / (tile_size as f64 * (1u64 << z) as f64)
            }
            ImageryScheme::Geodetic => 180.0 / (tile_size as f64 * (1u64 << z) as f64),
        };
        xml.push_str(&format!(
            "    <TileSet href=\"{z}\" units-per-pixel=\"{upp:.12}\" order=\"{z}\"/>\n"
        ));
    }
    xml.push_str("  </TileSets>\n</TileMap>\n");
    xml
}

struct ImgFifoSlot {
    quads: [Option<Vec<u8>>; 4],
    arrived: u8,
}

#[inline]
fn imagery_scheme_code(scheme: ImageryScheme) -> u8 {
    match scheme {
        ImageryScheme::WebMercator => 0,
        ImageryScheme::Geodetic => 1,
    }
}

#[inline]
fn imagery_format_code(format: ImageryTileFormat) -> u8 {
    match format.ext() {
        "webp" => 0,
        "jpg" => 1,
        _ => 2,
    }
}

#[allow(clippy::too_many_arguments)]
fn save_imagery_checkpoint(
    path: &Path,
    z_min: u8,
    z_max: u8,
    st_depth: usize,
    tile_size: u32,
    scheme: ImageryScheme,
    format: ImageryTileFormat,
    quality: u8,
    total_supertiles: usize,
    next_idx: usize,
    level_stats: &[ImageryLevelStats],
    fifo: &[HashMap<TileCoord, ImgFifoSlot>],
) -> Result<()> {
    let levels = level_stats
        .iter()
        .map(|s| ImageryLevelSnapshot {
            zoom: s.zoom,
            tiles_written: s.tiles_written,
            total_bytes: s.total_bytes,
        })
        .collect();
    let snapshot = fifo
        .iter()
        .map(|map| {
            map.iter()
                .map(|(&coord, slot)| ImageryFifoEntry {
                    coord,
                    arrived: slot.arrived,
                    quads: slot.quads.clone(),
                })
                .collect()
        })
        .collect();
    ImageryCheckpoint {
        z_min,
        z_max,
        st_depth: st_depth as u8,
        tile_size: tile_size as u16,
        scheme: imagery_scheme_code(scheme),
        format: imagery_format_code(format),
        quality,
        total_supertiles: total_supertiles as u64,
        next_idx: next_idx as u64,
        levels,
        fifo: snapshot,
    }
    .save_atomic(path)
}

#[allow(clippy::too_many_arguments)]
fn propagate_imagery_fifo(
    st_coord: TileCoord,
    root_rgba: Option<Vec<u8>>,
    z_min: u8,
    tile_size: usize,
    tile_format: ImageryTileFormat,
    quality: u8,
    expected_maps: &[HashMap<TileCoord, u8>],
    fifo: &mut [HashMap<TileCoord, ImgFifoSlot>],
    level_stats: &mut [ImageryLevelStats],
    sink: &mut ImagerySink,
) -> Result<()> {
    let mut cur_coord = st_coord;
    let mut cur_rgba = root_rgba;
    while cur_coord.z > z_min {
        let parent = cur_coord.parent().unwrap();
        let q_idx = ((cur_coord.y & 1) as usize) * 2 + (cur_coord.x & 1) as usize;
        let expected = *expected_maps[parent.z as usize].get(&parent).unwrap_or(&4);
        let arrived = {
            let slot = fifo[parent.z as usize]
                .entry(parent)
                .or_insert_with(|| ImgFifoSlot {
                    quads: [None, None, None, None],
                    arrived: 0,
                });
            slot.quads[q_idx] = cur_rgba;
            slot.arrived += 1;
            slot.arrived
        };
        if arrived < expected {
            break;
        }
        let completed = fifo[parent.z as usize].remove(&parent).unwrap();
        let parent_rgba = downsample_quad_rgba(
            [
                &completed.quads[0],
                &completed.quads[1],
                &completed.quads[2],
                &completed.quads[3],
            ],
            tile_size,
        );
        if let Some(ref buf) = parent_rgba {
            let encoded = encode_rgba_tile(buf, tile_size, tile_format, quality)?;
            level_stats[parent.z as usize].tiles_written += 1;
            level_stats[parent.z as usize].total_bytes += encoded.len() as u64;
            sink.write_batch(vec![(parent, encoded)])?;
        }
        cur_rgba = parent_rgba;
        cur_coord = parent;
    }
    Ok(())
}

/// Build an imagery tile pyramid (`WebP` / `JPEG` / `PNG`) in MBTiles 1.3 SQLite or static TMS directory format.
pub fn build_imagery_pyramid(cfg: &ImageryConfig) -> Result<ImageryStats> {
    let t0 = Instant::now();
    if cfg.low_priority {
        apply_low_priority();
    }

    if crate::nvjpeg2k::is_available() {
        log::info!(
            "NVIDIA nvJPEG2000 GPU decoder detected — accelerating native .jp2 reads on CUDA GPU (automatic fallback to GDAL JP2OpenJPEG)."
        );
    }

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let worker_threads = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    // Direct per-thread source-tile readers (zero VRT/GDALProxyPool, OPJ_NUM_THREADS=0) scale
    // linearly across cores without cross-thread pool contention.
    let gdal_readers = cfg
        .gdal_readers
        .unwrap_or_else(|| (worker_threads * 2 / 3).clamp(2, 16))
        .max(1);

    let (mut sink, work_dir, sqlite_db_path) =
        ImagerySink::open(&cfg.output, cfg.output_format, cfg.tile_format.ext())?;
    let imagery_ckpt_path = work_dir.join(".imagery_checkpoint.bin");

    let rayon_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .build()?;

    let (unique_files, groups): (usize, Vec<DiscoveredSrsGroup>) = if cfg.auto_vrt {
        let (_, uniq, grps) =
            discover_and_classify_rasters(&cfg.inputs, cfg.source_srs.as_deref())?;
        (uniq, grps)
    } else {
        if cfg.inputs.len() != 1 || cfg.inputs[0].is_dir() {
            anyhow::bail!("--no-auto-vrt requires exactly one input file or .vrt");
        }
        let path = cfg.inputs[0].clone();
        let m = DemMetadata::open_with_srs(&path, cfg.source_srs.as_deref())?;
        let srs = if let Some(ref ov) = cfg.source_srs {
            ov.clone()
        } else if !m.source_wkt.is_empty() {
            m.source_wkt.clone()
        } else {
            "EPSG:4326".to_string()
        };
        let px_res = m.geotransform[1].abs().min(m.geotransform[5].abs());
        (
            1,
            vec![DiscoveredSrsGroup {
                srs,
                nodata: m.nodata,
                px_res,
                files: vec![(path, px_res)],
            }],
        )
    };

    let t_probe = Instant::now();
    let mut zones: Vec<Arc<DirectZoneMosaic>> = Vec::with_capacity(groups.len());
    for grp in &groups {
        let mosaic = DirectZoneMosaic::build(grp, &rayon_pool)?;
        log::info!(
            "Indexed direct imagery zone '{}' ({} rasters, bounds=[{:.4}, {:.4}, {:.4}, {:.4}])",
            mosaic.srs,
            mosaic.tiles.len(),
            mosaic.bounds_4326.west,
            mosaic.bounds_4326.south,
            mosaic.bounds_4326.east,
            mosaic.bounds_4326.north,
        );
        zones.push(Arc::new(mosaic));
    }
    log::info!(
        "Indexed {} rasters across {} CRS zone(s) in {:.2} s (direct tile reader, zero VRT proxy pool)",
        unique_files,
        zones.len(),
        t_probe.elapsed().as_secs_f64()
    );

    let mut overall_w = f64::INFINITY;
    let mut overall_s = f64::INFINITY;
    let mut overall_e = f64::NEG_INFINITY;
    let mut overall_n = f64::NEG_INFINITY;
    let mut min_px_deg = f64::INFINITY;
    for z in &zones {
        overall_w = overall_w.min(z.bounds_4326.west);
        overall_s = overall_s.min(z.bounds_4326.south);
        overall_e = overall_e.max(z.bounds_4326.east);
        overall_n = overall_n.max(z.bounds_4326.north);
        for t in &z.tiles {
            min_px_deg = min_px_deg.min(t.px_res_deg);
        }
    }
    let overall_bounds_4326 = GeoBounds::new(overall_w, overall_s, overall_e, overall_n);

    let tile_size = cfg.tile_size.clamp(64, 1024) as usize;
    let z_max = cfg
        .max_zoom
        .unwrap_or_else(|| cfg.scheme.compute_max_zoom(min_px_deg, cfg.tile_size));
    let z_min = cfg.min_zoom.min(z_max);

    let zones_arc = Arc::new(zones);

    // 8x8 super-tiles (st_depth = 3 -> 2048x2048 RGBA = 16 MiB)
    let st_depth: usize = 3usize.min((z_max - z_min) as usize);
    let z_st = z_max - st_depth as u8;
    let side_tiles = 1usize << st_depth;

    // Enumerate ONLY super-tiles intersecting an actual source raster's exact EPSG:4326 footprint!
    let mut st_set: HashSet<TileCoord> = HashSet::new();
    for z in zones_arc.iter() {
        for t in &z.tiles {
            let (x0, y0, x1, y1) = cfg.scheme.tile_range_for_bounds(z_st, &t.bounds_4326);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    st_set.insert(TileCoord::new(z_st, x, y));
                }
            }
        }
    }
    let mut st_coords: Vec<TileCoord> = st_set.into_iter().collect();
    st_coords.sort_unstable_by_key(|c| morton2d(c.x, c.y));
    let total_st = st_coords.len();

    // Expected children map for Morton FIFO above z_st
    let mut expected_maps: Vec<HashMap<TileCoord, u8>> =
        (0..=z_st as usize).map(|_| HashMap::new()).collect();
    if z_st > z_min {
        let mut cur = st_coords.clone();
        for z in (z_min..z_st).rev() {
            let mut next_set = HashSet::new();
            for c in &cur {
                let p = c.parent().unwrap();
                *expected_maps[z as usize].entry(p).or_insert(0) += 1;
                next_set.insert(p);
            }
            cur = next_set.into_iter().collect();
        }
    }

    log::info!(
        "Imagery pyramid ({}, {}, q={}): {} files -> z={}..={}, {} super-tiles ({}x{} at z_st={}), workers={}, gdal_readers={}",
        cfg.scheme.epsg(),
        cfg.tile_format.ext(),
        cfg.quality,
        unique_files,
        z_min,
        z_max,
        total_st,
        side_tiles,
        side_tiles,
        z_st,
        worker_threads,
        gdal_readers
    );

    let mut level_stats: Vec<ImageryLevelStats> = (0..=z_max)
        .map(|z| ImageryLevelStats {
            zoom: z,
            tiles_written: 0,
            total_bytes: 0,
        })
        .collect();
    let mut fifo: Vec<HashMap<TileCoord, ImgFifoSlot>> =
        (0..=z_max as usize).map(|_| HashMap::new()).collect();

    // Optional --resume for SQLite/MBTiles: skip already-committed super-tiles (rewinding 64
    // super-tiles for crash-tail safety) and replay cached z_st tiles into the parent Morton FIFO.
    let mut resume_start_idx = 0usize;
    let mut resumed = false;
    if cfg.resume {
        // Fast path: restore the Morton FIFO directly. This is O(1) instead of
        // re-decoding every cached z_st tile, which is critical when OpenJPEG
        // crashes force repeated restarts late in a national build.
        let mut checkpoint_restored = false;
        if imagery_ckpt_path.exists() {
            match ImageryCheckpoint::load(&imagery_ckpt_path) {
                Ok(ckpt) => {
                    let compatible = ckpt.z_min == z_min
                        && ckpt.z_max == z_max
                        && ckpt.st_depth as usize == st_depth
                        && ckpt.total_supertiles as usize == total_st
                        && ckpt.tile_size as u32 == cfg.tile_size
                        && ckpt.scheme == imagery_scheme_code(cfg.scheme)
                        && ckpt.format == imagery_format_code(cfg.tile_format)
                        && ckpt.quality == cfg.quality
                        && ckpt.levels.len() == level_stats.len();
                    if compatible {
                        resume_start_idx = (ckpt.next_idx as usize).min(total_st);
                        resumed = resume_start_idx > 0;
                        level_stats = ckpt
                            .levels
                            .iter()
                            .map(|s| ImageryLevelStats {
                                zoom: s.zoom,
                                tiles_written: s.tiles_written,
                                total_bytes: s.total_bytes,
                            })
                            .collect();
                        let restored = fifo_from_snapshot(&ckpt.fifo);
                        for (z, slot_map) in fifo.iter_mut().enumerate().take(z_max as usize + 1) {
                            *slot_map = restored
                                .get(z)
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|(coord, (arrived, quads))| {
                                    (coord, ImgFifoSlot { quads, arrived })
                                })
                                .collect();
                        }
                        checkpoint_restored = true;
                        log::info!(
                            "Resuming imagery from FIFO checkpoint at super-tile {}/{} ({:.2}%, {} FIFO slots restored, zero replay)",
                            resume_start_idx,
                            total_st,
                            100.0 * resume_start_idx as f64 / total_st.max(1) as f64,
                            fifo.iter().map(|m| m.len()).sum::<usize>()
                        );
                    } else {
                        log::warn!(
                            "Ignoring stale imagery checkpoint '{}' (parameters changed); falling back to MBTiles scan",
                            imagery_ckpt_path.display()
                        );
                    }
                }
                Err(e) => log::warn!(
                    "Ignoring unreadable imagery checkpoint '{}': {e:#}; falling back to MBTiles scan",
                    imagery_ckpt_path.display()
                ),
            }
        }
        if !checkpoint_restored {
            if let Some(ref db_path) = sqlite_db_path {
                let ro_conn = Connection::open_with_flags(
                    db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .with_context(|| {
                    format!(
                        "Failed to open '{}' read-only for --resume",
                        db_path.display()
                    )
                })?;
                let mut existing_z_st: HashSet<(u32, u32)> = HashSet::new();
                {
                    let mut stmt = ro_conn
                        .prepare("SELECT tile_column, tile_row FROM tiles WHERE zoom_level = ?1")?;
                    let rows = stmt.query_map(params![z_st as i64], |r| {
                        Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32))
                    })?;
                    for row in rows {
                        existing_z_st.insert(row?);
                    }
                }
                if let Some(max_done_idx) = st_coords
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, c)| existing_z_st.contains(&(c.x, c.y)))
                    .map(|(i, _)| i)
                {
                    resume_start_idx = max_done_idx.saturating_sub(64);
                    resumed = resume_start_idx > 0;
                    if resumed {
                        let cached_before = st_coords[..resume_start_idx]
                            .iter()
                            .filter(|c| existing_z_st.contains(&(c.x, c.y)))
                            .count();
                        log::info!(
                        "Resuming imagery pyramid at super-tile {}/{} ({:.2}%): replaying {} cached z={} tiles into parent FIFO...",
                        resume_start_idx,
                        total_st,
                        100.0 * resume_start_idx as f64 / total_st.max(1) as f64,
                        cached_before,
                        z_st
                    );
                        let ext = cfg.tile_format.ext();
                        let mut blob_stmt = ro_conn.prepare(
                        "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                    )?;
                        const REPLAY_CHUNK: usize = 2048;
                        for chunk in st_coords[..resume_start_idx].chunks(REPLAY_CHUNK) {
                            let raw_blobs: Vec<Option<Vec<u8>>> = chunk
                                .iter()
                                .map(|c| {
                                    if existing_z_st.contains(&(c.x, c.y)) {
                                        blob_stmt
                                            .query_row(
                                                params![z_st as i64, c.x as i64, c.y as i64],
                                                |r| r.get::<_, Vec<u8>>(0),
                                            )
                                            .ok()
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            let decoded: Result<Vec<Option<Vec<u8>>>> = rayon_pool.install(|| {
                                raw_blobs
                                    .into_par_iter()
                                    .map(|opt| match opt {
                                        Some(blob) => {
                                            decode_rgba_tile(&blob, ext, tile_size).map(Some)
                                        }
                                        None => Ok(None),
                                    })
                                    .collect()
                            });
                            for (st_coord, rgba_opt) in chunk.iter().copied().zip(decoded?) {
                                propagate_imagery_fifo(
                                    st_coord,
                                    rgba_opt,
                                    z_min,
                                    tile_size,
                                    cfg.tile_format,
                                    cfg.quality,
                                    &expected_maps,
                                    &mut fifo,
                                    &mut level_stats,
                                    &mut sink,
                                )?;
                            }
                        }
                        log::info!(
                        "Resume FIFO replay complete in {:.2} s; continuing from super-tile {}/{}",
                        t0.elapsed().as_secs_f64(),
                        resume_start_idx,
                        total_st
                    );
                    }
                }
            }
        } // if !checkpoint_restored
    }

    let cancel_flag = cfg
        .cancel_flag
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let coords_arc = Arc::new(st_coords);
    let next_idx = Arc::new(AtomicUsize::new(resume_start_idx));
    let remaining_st = total_st.saturating_sub(resume_start_idx);
    let reader_count = gdal_readers.min(remaining_st.max(1));
    let (tx, rx) =
        sync_channel::<Result<(usize, TileCoord, Option<Vec<u8>>)>>((reader_count * 2).max(2));

    let mut handles = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        let tx_c = tx.clone();
        let zm_c = Arc::clone(&zones_arc);
        let co_c = Arc::clone(&coords_arc);
        let idx_c = Arc::clone(&next_idx);
        let can_c = Arc::clone(&cancel_flag);
        let scheme = cfg.scheme;
        let nd_rgb = cfg.nodata_rgb;
        let low_p = cfg.low_priority;

        handles.push(std::thread::spawn(move || {
            if low_p {
                apply_low_priority();
            }
            let mut rdr = MultiZoneDirectReader::new(&zm_c, scheme, nd_rgb);
            loop {
                if can_c.load(Ordering::Relaxed) {
                    break;
                }
                let i = idx_c.fetch_add(1, Ordering::Relaxed);
                if i >= co_c.len() {
                    break;
                }
                let st = co_c[i];
                let bx0 = st.x << st_depth;
                let by0 = st.y << st_depth;
                let res = rdr
                    .read_supertile_rgba(z_max, bx0, by0, side_tiles, tile_size)
                    .map(|opt| (i, st, opt));
                if tx_c.send(res).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut reorder: BTreeMap<usize, (TileCoord, Option<Vec<u8>>)> = BTreeMap::new();
    let mut expected_idx = resume_start_idx;
    let resume_base_tiles: u64 = level_stats.iter().map(|l| l.tiles_written).sum();
    let mut interrupted = false;
    let mut progress = ProgressReporter::new(Instant::now());
    let mut last_checkpoint = Instant::now();

    while expected_idx < total_st {
        if cancel_flag.load(Ordering::Relaxed) {
            interrupted = true;
            break;
        }
        while !reorder.contains_key(&expected_idx) {
            match rx.recv() {
                Ok(Ok((i, c, opt))) => {
                    reorder.insert(i, (c, opt));
                }
                Ok(Err(e)) => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    for h in handles {
                        let _ = h.join();
                    }
                    return Err(e);
                }
                Err(_) => {
                    interrupted = true;
                    break;
                }
            }
        }
        if interrupted {
            break;
        }

        while let Some((st_coord, rgba_opt)) = reorder.remove(&expected_idx) {
            let root_rgba = if let Some(st_rgba) = rgba_opt {
                // Extract leaf sub-tiles and walk bottom-up inside super-tile
                let bx0 = st_coord.x << st_depth;
                let by0 = st_coord.y << st_depth;
                let mut cur_side = side_tiles;
                let mut cur_tiles: Vec<Option<Vec<u8>>> = rayon_pool.install(|| {
                    (0..cur_side * cur_side)
                        .into_par_iter()
                        .map(|idx| {
                            let tx = idx % cur_side;
                            let ty = idx / cur_side;
                            extract_subtile_rgba(&st_rgba, cur_side, tile_size, tx, ty)
                        })
                        .collect()
                });
                drop(st_rgba);

                for level in 0..=st_depth {
                    let z = z_max - level as u8;
                    let lx0 = bx0 >> level;
                    let ly0 = by0 >> level;

                    let encoded: Result<Vec<(TileCoord, Vec<u8>)>> = rayon_pool.install(|| {
                        cur_tiles
                            .par_iter()
                            .enumerate()
                            .filter_map(|(idx, opt)| opt.as_ref().map(|buf| (idx, buf)))
                            .map(|(idx, buf)| {
                                let tx = (idx % cur_side) as u32;
                                let ty = (idx / cur_side) as u32;
                                let bytes =
                                    encode_rgba_tile(buf, tile_size, cfg.tile_format, cfg.quality)?;
                                Ok((TileCoord::new(z, lx0 + tx, ly0 + ty), bytes))
                            })
                            .collect()
                    });
                    let batch = encoded?;
                    for (_, b) in &batch {
                        level_stats[z as usize].tiles_written += 1;
                        level_stats[z as usize].total_bytes += b.len() as u64;
                    }
                    sink.write_batch(batch)?;

                    if level < st_depth {
                        let next_side = cur_side / 2;
                        let next_tiles: Vec<Option<Vec<u8>>> = rayon_pool.install(|| {
                            (0..next_side * next_side)
                                .into_par_iter()
                                .map(|pidx| {
                                    let px = pidx % next_side;
                                    let py = pidx / next_side;
                                    let sw = (2 * py) * cur_side + (2 * px);
                                    let se = sw + 1;
                                    let nw = (2 * py + 1) * cur_side + (2 * px);
                                    let ne = nw + 1;
                                    downsample_quad_rgba(
                                        [
                                            &cur_tiles[sw],
                                            &cur_tiles[se],
                                            &cur_tiles[nw],
                                            &cur_tiles[ne],
                                        ],
                                        tile_size,
                                    )
                                })
                                .collect()
                        });
                        cur_tiles = next_tiles;
                        cur_side = next_side;
                    }
                }
                cur_tiles.pop().flatten()
            } else {
                None
            };

            // Propagate above z_st via Morton FIFO
            propagate_imagery_fifo(
                st_coord,
                root_rgba,
                z_min,
                tile_size,
                cfg.tile_format,
                cfg.quality,
                &expected_maps,
                &mut fifo,
                &mut level_stats,
                &mut sink,
            )?;

            expected_idx += 1;
            if (expected_idx < total_st
                && (expected_idx.is_multiple_of(IMAGERY_CHECKPOINT_INTERVAL_ST)
                    || last_checkpoint.elapsed()
                        >= Duration::from_secs(IMAGERY_CHECKPOINT_INTERVAL_SECS)))
                || expected_idx == total_st
            {
                // Commit pending tiles BEFORE the checkpoint: a JPEG2000 crash
                // must never leave the snapshot ahead of the MBTiles contents.
                sink.flush()?;
                save_imagery_checkpoint(
                    &imagery_ckpt_path,
                    z_min,
                    z_max,
                    st_depth,
                    cfg.tile_size,
                    cfg.scheme,
                    cfg.tile_format,
                    cfg.quality,
                    total_st,
                    expected_idx,
                    &level_stats,
                    &fifo,
                )?;
                last_checkpoint = Instant::now();
            }
            if expected_idx.is_multiple_of(8) || expected_idx == total_st {
                let total_t: u64 = level_stats.iter().map(|l| l.tiles_written).sum();
                let dt = progress.elapsed_secs();
                let eta = estimate_eta_secs(
                    expected_idx as u64,
                    total_st as u64,
                    resume_start_idx as u64,
                    dt,
                )
                .map(format_duration_hms)
                .unwrap_or_else(|| "--".to_string());
                let line = format!(
                    "Imagery: {}/{} super-tiles ({:.2}%) | {} tiles ({:.0} tiles/s) | elapsed {} | ETA {}",
                    expected_idx,
                    total_st,
                    100.0 * expected_idx as f64 / total_st.max(1) as f64,
                    total_t,
                    total_t.saturating_sub(resume_base_tiles) as f64 / dt,
                    format_duration_hms(dt),
                    eta
                );
                progress.update(&line, expected_idx == total_st);
            }
        }
    }
    progress.finish();

    cancel_flag.store(true, Ordering::Relaxed);
    drop(rx);
    for h in handles {
        let _ = h.join();
    }

    if !interrupted {
        let b = overall_bounds_4326;
        let bounds_csv = format!("{:.6},{:.6},{:.6},{:.6}", b.west, b.south, b.east, b.north);
        let (cx, cy) = b.center();
        let center_csv = format!("{cx:.6},{cy:.6},{z_min}");
        let tms_xml =
            render_tilemapresource_xml(b, cfg.scheme, cfg.tile_format, cfg.tile_size, z_min, z_max);
        let meta_entries = vec![
            ("name".to_string(), "cesium-tiler-imagery".to_string()),
            ("type".to_string(), "baselayer".to_string()),
            ("version".to_string(), "1.3".to_string()),
            ("format".to_string(), cfg.tile_format.ext().to_string()),
            ("scheme".to_string(), "tms".to_string()),
            ("projection".to_string(), cfg.scheme.epsg().to_string()),
            ("bounds".to_string(), bounds_csv),
            ("center".to_string(), center_csv),
            ("minzoom".to_string(), z_min.to_string()),
            ("maxzoom".to_string(), z_max.to_string()),
            ("tileSize".to_string(), cfg.tile_size.to_string()),
            ("tilemapresource.xml".to_string(), tms_xml.clone()),
        ];
        sink.write_metadata(meta_entries, &tms_xml)?;
    }
    // Persist the final (complete or cleanly paused) state so a later --resume
    // is O(1) even when the build finished or was interrupted by Ctrl-C.
    sink.flush()?;
    save_imagery_checkpoint(
        &imagery_ckpt_path,
        z_min,
        z_max,
        st_depth,
        cfg.tile_size,
        cfg.scheme,
        cfg.tile_format,
        cfg.quality,
        total_st,
        expected_idx,
        &level_stats,
        &fifo,
    )?;
    drop(sink);

    if !interrupted && resumed {
        if let Some(ref db_path) = sqlite_db_path {
            if let Ok(ro_conn) = Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                if let Ok(mut stmt) = ro_conn.prepare(
                    "SELECT zoom_level, COUNT(*), COALESCE(SUM(LENGTH(tile_data)), 0) FROM tiles GROUP BY zoom_level",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)? as usize,
                            r.get::<_, i64>(1)? as u64,
                            r.get::<_, i64>(2)? as u64,
                        ))
                    }) {
                        for row in rows.flatten() {
                            if row.0 < level_stats.len() {
                                level_stats[row.0].tiles_written = row.1;
                                level_stats[row.0].total_bytes = row.2;
                            }
                        }
                    }
                }
            }
        }
    }

    let levels: Vec<ImageryLevelStats> = (z_min..=z_max)
        .rev()
        .map(|z| level_stats[z as usize].clone())
        .collect();
    let total_tiles: u64 = levels.iter().map(|l| l.tiles_written).sum();
    let total_bytes: u64 = levels.iter().map(|l| l.total_bytes).sum();

    Ok(ImageryStats {
        min_zoom: z_min,
        max_zoom: z_max,
        bounds: overall_bounds_4326,
        tile_format: cfg.tile_format,
        scheme: cfg.scheme,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        total_tiles,
        total_bytes,
        interrupted,
        levels,
    })
}

/// Generate a synthetic RGB GeoTIFF (`EPSG:4326`) for zero-download imagery pyramid testing.
pub fn create_synthetic_rgb_geotiff(
    path: &Path,
    bounds: GeoBounds,
    width: usize,
    height: usize,
) -> Result<()> {
    ensure_gdal_registered();
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let drv_name = CString::new("GTiff")?;
    let c_path = CString::new(
        path.to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?,
    )?;
    unsafe {
        let drv = sys::GDALGetDriverByName(drv_name.as_ptr());
        if drv.is_null() {
            return Err(anyhow!("GTiff driver unavailable"));
        }
        let ds = sys::GDALCreate(
            drv,
            c_path.as_ptr(),
            width as c_int,
            height as c_int,
            3,
            GDAL_TYPE_BYTE,
            ptr::null_mut(),
        );
        if ds.is_null() {
            return Err(anyhow!("GDALCreate(GTiff RGB) failed"));
        }
        let mut gt = [
            bounds.west,
            bounds.width_deg() / width as f64,
            0.0,
            bounds.north,
            0.0,
            -bounds.height_deg() / height as f64,
        ];
        sys::GDALSetGeoTransform(ds, gt.as_mut_ptr());
        let srs = sys::OSRNewSpatialReference(ptr::null());
        sys::OSRImportFromEPSG(srs, 4326);
        let mut wkt_ptr: *mut c_char = ptr::null_mut();
        sys::OSRExportToWkt(srs, &mut wkt_ptr);
        if !wkt_ptr.is_null() {
            sys::GDALSetProjection(ds, wkt_ptr);
            sys::VSIFree(wkt_ptr as *mut c_void);
        }
        sys::OSRDestroySpatialReference(srs);

        let mut rgb = vec![0u8; width * height * 3];
        for y in 0..height {
            for x in 0..width {
                let off = (y * width + x) * 3;
                rgb[off] = ((x * 255) / width.max(1)) as u8;
                rgb[off + 1] = ((y * 255) / height.max(1)) as u8;
                rgb[off + 2] = 140;
            }
        }
        let mut bmap = [1 as c_int, 2, 3];
        sys::GDALDatasetRasterIO(
            ds,
            sys::GDALRWFlag::GF_Write,
            0,
            0,
            width as c_int,
            height as c_int,
            rgb.as_mut_ptr() as *mut c_void,
            width as c_int,
            height as c_int,
            GDAL_TYPE_BYTE,
            3,
            bmap.as_mut_ptr(),
            3,
            (width * 3) as c_int,
            1,
        );
        sys::GDALClose(ds);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imagery_pyramid_builds_valid_webp_mbtiles_and_geodetic_dir() {
        let tmp = std::env::temp_dir().join("cesium_tiler_imagery_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let tif = tmp.join("ortho.tif");
        let bounds = GeoBounds::new(5.625, 45.0, 6.328125, 45.703125);
        create_synthetic_rgb_geotiff(&tif, bounds, 256, 256).unwrap();

        // 1. WebMercator WebP MBTiles
        let mb_path = tmp.join("ortho.mbtiles");
        let stats = build_imagery_pyramid(&ImageryConfig {
            inputs: vec![tif.clone()],
            output: mb_path.clone(),
            output_format: OutputFormat::Sqlite,
            tile_format: ImageryTileFormat::Webp,
            quality: 80,
            scheme: ImageryScheme::WebMercator,
            min_zoom: 8,
            max_zoom: Some(10),
            tile_size: 256,
            ..Default::default()
        })
        .unwrap();
        assert!(stats.total_tiles > 0);

        let conn = Connection::open(&mb_path).unwrap();
        let fmt: String = conn
            .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fmt, "webp");
        let blob: Vec<u8> = conn
            .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            &blob[0..4],
            b"RIFF",
            "WebP tile must start with RIFF header"
        );
        assert_eq!(
            &blob[8..12],
            b"WEBP",
            "WebP tile must contain WEBP signature"
        );
        drop(conn);

        // 2. Geodetic PNG static directory + tilemapresource.xml
        let dir_out = tmp.join("tms_png");
        let stats2 = build_imagery_pyramid(&ImageryConfig {
            inputs: vec![tif],
            output: dir_out.clone(),
            output_format: OutputFormat::Dir,
            tile_format: ImageryTileFormat::Png,
            scheme: ImageryScheme::Geodetic,
            min_zoom: 7,
            max_zoom: Some(9),
            tile_size: 256,
            ..Default::default()
        })
        .unwrap();
        assert!(stats2.total_tiles > 0);
        assert!(dir_out.join("tilemapresource.xml").exists());

        // 3. JPEG magic header smoke check
        let mut rgba = vec![255u8; 64 * 64 * 4];
        rgba[0] = 200;
        let jpg = encode_rgba_tile(&rgba, 64, ImageryTileFormat::Jpeg, 85).unwrap();
        assert_eq!(&jpg[0..2], &[0xff, 0xd8]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
