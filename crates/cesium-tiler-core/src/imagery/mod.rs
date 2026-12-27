//! Streaming bottom-up orthoimagery pyramid builder (`WebP` / `JPEG` / `PNG`) producing
//! standard **MBTiles 1.3** archives or **TMS/XYZ static directories**.
//!
//! Module layout:
//! - `mod`: configuration (`ImageryConfig`, `ImageryScheme`, `ImageryTileFormat`),
//!   `render_tilemapresource_xml`, and streaming pyramid orchestrator (`build_imagery_pyramid`).
//! - `reader`: direct per-thread GDAL raster reading with LRU handle cache (`MultiZoneDirectReader`).
//! - `codec`: `libwebp` / GDAL `/vsimem/` RGBA tile encoding, decoding, and 2x2 downsampling.
//! - `sink`: async MBTiles/directory writer (`ImagerySink`) and bottom-up FIFO quad propagation.

mod codec;
mod ktx2;
mod reader;
mod sink;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use codec::encode_rgba_rect;
pub use codec::encode_rgba_tile;
pub use ktx2::{
    encode_drape_texture, encode_drape_texture_with_options, is_ktx2_encoder_available,
    DrapeTextureFormat, Ktx2Mode, Ktx2Options,
};

use crate::gdal_io::{ensure_gdal_registered, DemMetadata};
use crate::imagery_checkpoint::{fifo_from_snapshot, ImageryCheckpoint};
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::pyramid::{apply_low_priority, morton2d};
use crate::storage::OutputFormat;
use crate::tiling::{GeoBounds, TileCoord};
use crate::vrt::{discover_and_classify_rasters, DiscoveredSrsGroup};
use anyhow::{anyhow, Context, Result};
pub(crate) use codec::decode_rgba_tile;
pub use codec::encode_rgba_webp_lossless;
use codec::{downsample_quad_rgba, extract_subtile_rgba};
use gdal_sys as sys;
use rayon::prelude::*;
pub(crate) use reader::{DirectZoneMosaic, MultiZoneDirectReader};
use rusqlite::{params, Connection};
use sink::{
    imagery_format_code, imagery_scheme_code, propagate_imagery_fifo, save_imagery_checkpoint,
    ImagerySink, ImgFifoSlot,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Serializes `OSRSetFromUserInput` / `OCTNewCoordinateTransformation` calls across reader threads
/// to avoid concurrent `libproj` SQLite metadata lookups during startup.
pub(super) static OSR_INIT_LOCK: Mutex<()> = Mutex::new(());
pub(super) const DIRECT_LRU_CAP: usize = 32;

pub(super) const EARTH_HALF_CIRC_M: f64 = 20_037_508.342_789_244;
pub(super) const WEBMERCATOR_MAX_LAT: f64 = 85.051_128_779_806_59;
pub(super) const IMAGERY_BATCH_TILES: usize = 2048;
pub(super) const IMAGERY_BATCH_BYTES: usize = 32 * 1024 * 1024;
/// Morton FIFO snapshots are tiny: save often so a JPEG2000 segfault loses at most
/// a few seconds of work, and never pays the legacy O(N) z_st replay on resume.
const IMAGERY_CHECKPOINT_INTERVAL_ST: usize = 256;
const IMAGERY_CHECKPOINT_INTERVAL_SECS: u64 = 15;
/// Stable GDAL C ABI constant for 8-bit unsigned integer bands (`GDT_Byte` in GDAL <= 3.12, `GDT_UInt8` in GDAL 3.13+).
pub(super) const GDAL_TYPE_BYTE: sys::GDALDataType::Type = 1;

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
pub(super) fn lonlat_to_mercator(lon_deg: f64, lat_deg: f64) -> (f64, f64) {
    let x = lon_deg * EARTH_HALF_CIRC_M / 180.0;
    let lat_rad = lat_deg
        .clamp(-WEBMERCATOR_MAX_LAT, WEBMERCATOR_MAX_LAT)
        .to_radians();
    let y = ((std::f64::consts::FRAC_PI_4 + 0.5 * lat_rad).tan().ln())
        * (EARTH_HALF_CIRC_M / std::f64::consts::PI);
    (x, y)
}

#[inline]
pub(super) fn mercator_to_lonlat(x: f64, y: f64) -> (f64, f64) {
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
pub(super) static JP2_GDAL_FALLBACK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Render an OSGeo TMS `tilemapresource.xml` manifest using `global-mercator` /
/// `global-geodetic` profiles so `cesium-native` (Unreal/Unity) and CesiumJS
/// unproject metric/degree bounds correctly.
pub fn render_tilemapresource_xml(
    bounds: GeoBounds,
    scheme: ImageryScheme,
    format: ImageryTileFormat,
    tile_size: u32,
    min_zoom: u8,
    max_zoom: u8,
) -> String {
    let profile = match scheme {
        ImageryScheme::WebMercator => "global-mercator",
        ImageryScheme::Geodetic => "global-geodetic",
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

/// Index one or more orthoimagery inputs for 3D Tiles roof draping.
/// Returns `(zones, finest_pixel_res_meters)`.
pub(crate) fn open_drape_mosaic(
    inputs: &[PathBuf],
    pool: &rayon::ThreadPool,
) -> Result<(Vec<Arc<DirectZoneMosaic>>, f64)> {
    let (_, _, groups) = discover_and_classify_rasters(inputs, None)?;
    if groups.is_empty() {
        return Err(anyhow!("No valid orthoimagery rasters found for --drape"));
    }
    let mut finest_res_m = f64::INFINITY;
    let mut zones = Vec::with_capacity(groups.len());
    for grp in &groups {
        let mosaic = DirectZoneMosaic::build(grp, pool)?;
        let is_deg = grp.px_res < 0.01;
        let res_m = if is_deg {
            grp.px_res * 111_320.0
        } else {
            grp.px_res
        };
        if res_m > 0.0 && res_m < finest_res_m {
            finest_res_m = res_m;
        }
        zones.push(Arc::new(mosaic));
    }
    if !finest_res_m.is_finite() {
        finest_res_m = 0.20;
    }
    Ok((zones, finest_res_m))
}

pub fn build_imagery_pyramid(cfg: &ImageryConfig) -> Result<ImageryStats> {
    let t0 = Instant::now();
    if cfg.low_priority {
        apply_low_priority();
    }

    let jp2_drivers = crate::gdal_io::available_jp2_drivers();
    let jp2_fallback = jp2_drivers.first().copied().unwrap_or("none");
    if crate::nvjpeg2k::is_available() {
        log::info!(
            "NVIDIA nvJPEG2000 GPU decoder detected — accelerating native .jp2 reads on CUDA GPU (GDAL fallback priority: {}; available: [{}]).",
            jp2_fallback,
            jp2_drivers.join(", ")
        );
    } else if !jp2_drivers.is_empty() && jp2_fallback != "JP2OpenJPEG" {
        log::info!(
            "JPEG2000 GDAL priority driver: {} (available: [{}]).",
            jp2_fallback,
            jp2_drivers.join(", ")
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
