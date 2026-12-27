//! Canopy Height Model (MNH — Modèle Numérique de Hauteur) pyramid builder.
//!
//! Rasterizes 2D vegetation polygons (e.g. IGN BD TOPO `zone_de_vegetation.fgb`, GeoPackage,
//! Shapefile, GeoJSON) into height-above-ground pyramids (`0.0 m` outside vegetation, `h_veg`
//! inside vegetation) in either:
//! - **`quantized-mesh-1.0`** (`.terrain` + `layer.json`), using adaptive RTIN meshing; or
//! - **`TerrainRGB` / `Terrarium`** (256×256 PNG heightmaps in MBTiles/SQLite or directory tree).
//!
//! Designed for national-scale datasets (e.g. 13.87M polygons across France at zoom 17) via
//! 64-shard disk spilling at `macro_zoom`, parallel per-macro-cell rasterization and bottom-up
//! reduction, and bounded memory usage.

pub mod raster;

#[cfg(test)]
mod tests;

use crate::imagery::ImageryTileFormat;
use crate::progress::{format_duration_hms, ProgressReporter};
use crate::quantized_mesh::{encode_quantized_mesh_with_level, LayerJson};
use crate::rtin_cpu::{
    pyramid_reduce_cpu, rtin_extract_cpu, rtin_propagate_cpu, ErrorMode, RtinConfig,
};
use crate::storage::{AvailableTracker, DirectorySink, OutputFormat, SqliteSink, TileSink};
use crate::terrain_glb::TerrainTileFormat;
use crate::terrain_rgb::{init_heightmap_mbtiles, HeightmapEncoding};
use crate::tiles3d::dem::{
    extract_polygons_from_geom, get_opt_double, get_opt_string, vegetation_height_m, DemSampler,
};
use crate::tiling::{tiles_for_bounds, GeoBounds, TileCoord, HALO_GRID_SIZE, TILE_GRID_SIZE};
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use rayon::prelude::*;
use rusqlite::params;
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Instant;

use raster::{
    add_base_dem_256, add_base_dem_halo_69, downsample_256, encode_heightmap_256_tile,
    encode_uniform_zero_tile, rasterize_polygons_256, rasterize_polygons_halo_69, MnhOverviewMode,
    MnhPolygon, MNH_TILE_PX,
};

const SPILL_SHARDS: usize = 64;
const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;

static GDAL_INIT: Once = Once::new();

fn ensure_gdal_ready() {
    GDAL_INIT.call_once(|| unsafe {
        sys::GDALAllRegister();
    });
}

/// Configuration for [`build_mnh_pyramid`].
#[derive(Debug, Clone)]
pub struct MnhConfig {
    /// Input OGR-readable vector files (`.fgb`, `.gpkg`, `.shp`, `.geojson`, ...).
    pub inputs: Vec<PathBuf>,
    /// Output `.sqlite`/`.mbtiles` file or directory path.
    pub output: PathBuf,
    /// Output container format (`Sqlite` or `Dir`).
    pub output_format: OutputFormat,
    /// Output terrain encoding (`QuantizedMesh`, `TerrainRgb`, or `Terrarium`).
    pub terrain_format: TerrainTileFormat,
    /// Heightmap image format when `terrain_format` is `TerrainRgb`/`Terrarium` (`Png` or lossless `Webp`).
    pub tile_format: ImageryTileFormat,
    /// Minimum pyramid zoom level (default `0`).
    pub min_zoom: u8,
    /// Maximum leaf pyramid zoom level (e.g. `14` or `17`).
    pub max_zoom: u8,
    /// Optional OGR layer name filter (default: all polygon layers).
    pub layer_name: Option<String>,
    /// Optional explicit height attribute name (auto-detects `hauteur`/`height`/`haut` if `None`).
    pub height_attr: Option<String>,
    /// Optional vegetation class attribute name (default `nature`).
    pub nature_attr: Option<String>,
    /// Fallback height in meters when neither height nor `nature` is available (default `6.0`).
    pub default_height_m: f64,
    /// Downsampling aggregation mode (`Max` or `Mean`).
    pub overview_mode: MnhOverviewMode,
    /// RTIN simplification tolerance in meters at `max_zoom` for `quantized-mesh` (default `0.25`).
    pub max_error_m: f32,
    /// Include oct-encoded vertex normals in `quantized-mesh` tiles (default `false`).
    pub include_normals: bool,
    /// Gzip-compress `.terrain` tiles (default `true`).
    pub gzip: bool,
    /// Libdeflate gzip compression level `1..=12` (default `6`).
    pub gzip_level: i32,
    /// Optional geographic bounds filter/override in WGS84 degrees.
    pub bounds_override: Option<GeoBounds>,
    /// Optional base DEM (`.tif`/`.vrt`/`.sqlite`/`.pmtiles`/`.shards.json`) to add `MNT + MNH = MNS`.
    pub base_dem: Option<PathBuf>,
    /// Number of Rayon worker threads (`None` = auto).
    pub workers: Option<usize>,
}

impl Default for MnhConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("mnh.sqlite"),
            output_format: OutputFormat::Sqlite,
            terrain_format: TerrainTileFormat::QuantizedMesh,
            tile_format: ImageryTileFormat::Png,
            min_zoom: 0,
            max_zoom: 14,
            layer_name: None,
            height_attr: None,
            nature_attr: None,
            default_height_m: 6.0,
            overview_mode: MnhOverviewMode::Max,
            max_error_m: 0.25,
            include_normals: false,
            gzip: true,
            gzip_level: 6,
            bounds_override: None,
            base_dem: None,
            workers: None,
        }
    }
}

/// Summary statistics returned by [`build_mnh_pyramid`].
#[derive(Debug, Clone)]
pub struct MnhStats {
    /// Total vector features inspected.
    pub total_features: u64,
    /// Total non-empty vegetation polygons rasterized.
    pub total_polygons: u64,
    /// Total encoded tiles written across all zoom levels.
    pub total_tiles: u64,
    /// Total encoded payload bytes written.
    pub total_bytes: u64,
    /// Total wall-clock duration in seconds.
    pub elapsed_secs: f64,
    /// Active WGS84 bounding box of the generated pyramid.
    pub bounds_4326: GeoBounds,
}

type EncodedTile = (TileCoord, Vec<u8>);
type QmGridPair = (Vec<f32>, Vec<f32>);
type ShardCellOutput = ((u32, u32), Vec<EncodedTile>, CoarseTile);
type CoarseParentInput = ((u32, u32), [Option<CoarseTile>; 4]);
type CoarseParentOutput = ((u32, u32), EncodedTile, CoarseTile);

#[derive(Clone)]
enum CoarseTile {
    Qm { h_halo: Vec<f32>, e_res: Vec<f32> },
    Grid256(Vec<f32>),
}

#[inline]
fn shard_for_cell(mx: u32, my: u32) -> usize {
    ((mx ^ my.rotate_left(16)) as usize) % SPILL_SHARDS
}

fn find_field_idx(defn: sys::OGRFeatureDefnH, candidates: &[&str]) -> i32 {
    unsafe {
        let count = sys::OGR_FD_GetFieldCount(defn);
        for &cand in candidates {
            for i in 0..count {
                let fdefn = sys::OGR_FD_GetFieldDefn(defn, i);
                if fdefn.is_null() {
                    continue;
                }
                let name_ptr = sys::OGR_Fld_GetNameRef(fdefn);
                if name_ptr.is_null() {
                    continue;
                }
                if let Ok(name) = std::ffi::CStr::from_ptr(name_ptr).to_str() {
                    if name.eq_ignore_ascii_case(cand) {
                        return i;
                    }
                }
            }
        }
    }
    -1
}

fn make_wgs84_transform(layer: sys::OGRLayerH) -> sys::OGRCoordinateTransformationH {
    unsafe {
        let src_srs = sys::OGR_L_GetSpatialRef(layer);
        if src_srs.is_null() {
            return std::ptr::null_mut();
        }
        let dst_srs = sys::OSRNewSpatialReference(std::ptr::null());
        if dst_srs.is_null() {
            return std::ptr::null_mut();
        }
        sys::OSRImportFromEPSG(dst_srs, 4326);
        sys::OSRSetAxisMappingStrategy(
            dst_srs,
            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
        );
        if sys::OSRIsSame(src_srs, dst_srs) != 0 {
            sys::OSRDestroySpatialReference(dst_srs);
            return std::ptr::null_mut();
        }
        let ct = sys::OCTNewCoordinateTransformation(src_srs, dst_srs);
        sys::OSRDestroySpatialReference(dst_srs);
        ct
    }
}

/// Ingest vector inputs once and spill polygons into `SPILL_SHARDS` binary buckets keyed by
/// macro-cell `(mx, my)` at `macro_zoom`.
fn ingest_and_spill(
    cfg: &MnhConfig,
    macro_zoom: u8,
    spill_dir: &Path,
) -> Result<(u64, u64, GeoBounds)> {
    fs::create_dir_all(spill_dir)?;
    let mut writers: Vec<BufWriter<File>> = (0..SPILL_SHARDS)
        .map(|s| {
            let p = spill_dir.join(format!("shard_{s:02}.bin"));
            Ok(BufWriter::with_capacity(256 * 1024, File::create(p)?))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut total_features = 0u64;
    let mut total_polygons = 0u64;
    let mut bounds = GeoBounds::new(180.0, 90.0, -180.0, -90.0);
    let mut progress = ProgressReporter::new(Instant::now());

    for path in &cfg.inputs {
        let c_path = CString::new(path.to_string_lossy().as_bytes())?;
        let ds = unsafe {
            sys::GDALOpenEx(
                c_path.as_ptr(),
                GDAL_OF_VECTOR | GDAL_OF_READONLY,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if ds.is_null() {
            return Err(anyhow!(
                "Failed to open OGR vector dataset {}",
                path.display()
            ));
        }
        let n_layers = unsafe { sys::GDALDatasetGetLayerCount(ds) };
        for li in 0..n_layers {
            let layer = unsafe { sys::GDALDatasetGetLayer(ds, li) };
            if layer.is_null() {
                continue;
            }
            let lname = unsafe {
                let ptr = sys::OGR_L_GetName(layer);
                if ptr.is_null() {
                    String::new()
                } else {
                    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
                }
            };
            if let Some(ref want) = cfg.layer_name {
                if !lname.eq_ignore_ascii_case(want) {
                    continue;
                }
            }

            let defn = unsafe { sys::OGR_L_GetLayerDefn(layer) };
            let h_idx = if let Some(ref attr) = cfg.height_attr {
                find_field_idx(defn, &[attr.as_str()])
            } else {
                find_field_idx(defn, &["hauteur", "height", "haut", "z_max", "elev"])
            };
            let n_idx = if let Some(ref attr) = cfg.nature_attr {
                find_field_idx(defn, &[attr.as_str()])
            } else {
                find_field_idx(defn, &["nature", "type", "class", "essence"])
            };
            let ct = make_wgs84_transform(layer);

            unsafe { sys::OGR_L_ResetReading(layer) };
            let mut raw_polys: Vec<Vec<Vec<(f64, f64)>>> = Vec::new();
            loop {
                let feat = unsafe { sys::OGR_L_GetNextFeature(layer) };
                if feat.is_null() {
                    break;
                }
                total_features += 1;
                if total_features.is_multiple_of(100_000) {
                    progress.update(
                        &format!(
                            "MNH Ingest: {total_features} features ({total_polygons} polygons)"
                        ),
                        false,
                    );
                }

                let geom = unsafe { sys::OGR_F_GetGeometryRef(feat) };
                if !geom.is_null() {
                    if !ct.is_null() {
                        unsafe { sys::OGR_G_Transform(geom, ct) };
                    }
                    let h_opt = unsafe { get_opt_double(feat, h_idx) };
                    let nature = unsafe { get_opt_string(feat, n_idx) };
                    let height_m = if h_opt.is_none() && nature.trim().is_empty() {
                        cfg.default_height_m as f32
                    } else {
                        vegetation_height_m(&nature, h_opt) as f32
                    };

                    raw_polys.clear();
                    unsafe { extract_polygons_from_geom(geom, &mut raw_polys) };
                    for rings in raw_polys.drain(..) {
                        if let Some(poly) = MnhPolygon::from_rings(rings, height_m) {
                            let p_bounds = GeoBounds::new(
                                poly.min_lon,
                                poly.min_lat,
                                poly.max_lon,
                                poly.max_lat,
                            );
                            if let Some(ref clip) = cfg.bounds_override {
                                if !poly.intersects_bounds(clip) {
                                    continue;
                                }
                            }
                            bounds.west = bounds.west.min(poly.min_lon);
                            bounds.south = bounds.south.min(poly.min_lat);
                            bounds.east = bounds.east.max(poly.max_lon);
                            bounds.north = bounds.north.max(poly.max_lat);
                            let range = tiles_for_bounds(macro_zoom, &p_bounds);
                            for my in range.start_y..=range.end_y {
                                for mx in range.start_x..=range.end_x {
                                    let s = shard_for_cell(mx, my);
                                    poly.write_record(&mut writers[s], mx, my)?;
                                }
                            }
                            total_polygons += 1;
                        }
                    }
                }
                unsafe { sys::OGR_F_Destroy(feat) };
            }

            if !ct.is_null() {
                unsafe { sys::OCTDestroyCoordinateTransformation(ct) };
            }
        }
        unsafe { sys::GDALClose(ds) };
    }

    for w in &mut writers {
        w.flush()?;
    }
    progress.update(
        &format!("MNH Ingest: {total_features} features -> {total_polygons} polygons"),
        true,
    );
    progress.finish();

    let final_bounds = cfg.bounds_override.unwrap_or(bounds);
    Ok((total_features, total_polygons, final_bounds))
}

fn rtin_cfg_for_zoom(max_error_m: f32, z_max: u8, z: u8) -> RtinConfig {
    let scale = (1u64 << (z_max - z) as u64) as f32;
    RtinConfig {
        max_error: max_error_m * scale,
        error_mode: ErrorMode::Max,
        feature_d2_abs: 0.0,
        feature_d2_slope: 0.0,
        force_borders: z <= 5,
    }
}

fn encode_qm_tile(
    coord: TileCoord,
    h_halo: &[f32],
    e_res: &[f32],
    z_max: u8,
    cfg: &MnhConfig,
) -> Result<EncodedTile> {
    let rtin_cfg = rtin_cfg_for_zoom(cfg.max_error_m, z_max, coord.z);
    let forced_mask = vec![0u32; TILE_GRID_SIZE * TILE_GRID_SIZE];
    let errors = rtin_propagate_cpu(h_halo, e_res, &forced_mask, rtin_cfg.error_mode);
    let bounds = coord.bounds();
    let mesh = rtin_extract_cpu(h_halo, &errors, &bounds, rtin_cfg.max_error);
    let bytes = encode_quantized_mesh_with_level(
        &mesh,
        &bounds,
        cfg.include_normals,
        None,
        None,
        cfg.gzip,
        cfg.gzip_level,
    )?;
    Ok((coord, bytes))
}

fn bucket_polys_for_macro_cell<'a>(
    mx: u32,
    my: u32,
    macro_zoom: u8,
    z_max: u8,
    polys: &'a [MnhPolygon],
) -> Vec<Vec<&'a MnhPolygon>> {
    let depth = z_max - macro_zoom;
    let span = 1u32 << depth;
    let mut buckets: Vec<Vec<&'a MnhPolygon>> = vec![Vec::new(); (span * span) as usize];
    let base_x = mx * span;
    let base_y = my * span;

    for poly in polys {
        let pb = GeoBounds::new(poly.min_lon, poly.min_lat, poly.max_lon, poly.max_lat);
        let range = tiles_for_bounds(z_max, &pb);
        let sx = range.start_x.max(base_x);
        let ex = range.end_x.min(base_x + span - 1);
        let sy = range.start_y.max(base_y);
        let ey = range.end_y.min(base_y + span - 1);
        for ly in sy..=ey {
            let dy = (ly - base_y) as usize;
            for lx in sx..=ex {
                let dx = (lx - base_x) as usize;
                buckets[dy * (span as usize) + dx].push(poly);
            }
        }
    }
    buckets
}

fn process_macro_cell_qm(
    mx: u32,
    my: u32,
    macro_zoom: u8,
    z_max: u8,
    polys: &[MnhPolygon],
    cfg: &MnhConfig,
    dem: Option<&DemSampler>,
) -> Result<(Vec<EncodedTile>, QmGridPair)> {
    let depth = z_max - macro_zoom;
    let span = 1u32 << depth;
    let buckets = bucket_polys_for_macro_cell(mx, my, macro_zoom, z_max, polys);
    let mut encoded_tiles = Vec::with_capacity((span * span * 4) as usize / 3 + 4);

    let mut cur_level: HashMap<(u32, u32), (Vec<f32>, Vec<f32>)> =
        HashMap::with_capacity((span * span) as usize);

    for dy in 0..span {
        for dx in 0..span {
            let lx = mx * span + dx;
            let ly = my * span + dy;
            let coord = TileCoord::new(z_max, lx, ly);
            let bounds = coord.bounds();
            let cell_polys = &buckets[(dy as usize) * (span as usize) + (dx as usize)];
            let mut h_halo = rasterize_polygons_halo_69(cell_polys, &bounds);
            if let Some(sampler) = dem {
                add_base_dem_halo_69(&mut h_halo, &bounds, |lon, lat| {
                    sampler.sample_lonlat(lon, lat)
                });
            }
            let e_res = vec![0.0_f32; TILE_GRID_SIZE * TILE_GRID_SIZE];
            encoded_tiles.push(encode_qm_tile(coord, &h_halo, &e_res, z_max, cfg)?);
            cur_level.insert((lx, ly), (h_halo, e_res));
        }
    }

    for z in (macro_zoom..z_max).rev() {
        let mut next_level: HashMap<(u32, u32), (Vec<f32>, Vec<f32>)> =
            HashMap::with_capacity(cur_level.len() / 4 + 1);
        let p_span = 1u32 << (z - macro_zoom);
        let base_x = mx * p_span;
        let base_y = my * p_span;

        for dy in 0..p_span {
            for dx in 0..p_span {
                let px = base_x + dx;
                let py = base_y + dy;
                let sw = &cur_level[&(px * 2, py * 2)];
                let se = &cur_level[&(px * 2 + 1, py * 2)];
                let nw = &cur_level[&(px * 2, py * 2 + 1)];
                let ne = &cur_level[&(px * 2 + 1, py * 2 + 1)];
                let (ph, pe) = pyramid_reduce_cpu(
                    &[&sw.0, &se.0, &nw.0, &ne.0],
                    &[&sw.1, &se.1, &nw.1, &ne.1],
                );
                let coord = TileCoord::new(z, px, py);
                encoded_tiles.push(encode_qm_tile(coord, &ph, &pe, z_max, cfg)?);
                next_level.insert((px, py), (ph, pe));
            }
        }
        cur_level = next_level;
    }

    let root = cur_level
        .remove(&(mx, my))
        .ok_or_else(|| anyhow!("Missing macro-cell root ({macro_zoom}, {mx}, {my})"))?;
    Ok((encoded_tiles, root))
}

#[allow(clippy::too_many_arguments)]
fn process_macro_cell_png(
    mx: u32,
    my: u32,
    macro_zoom: u8,
    z_max: u8,
    polys: &[MnhPolygon],
    encoding: HeightmapEncoding,
    tile_format: ImageryTileFormat,
    mode: MnhOverviewMode,
    zero_tile: &[u8],
    dem: Option<&DemSampler>,
) -> Result<(Vec<EncodedTile>, Vec<f32>)> {
    let depth = z_max - macro_zoom;
    let span = 1u32 << depth;
    let buckets = bucket_polys_for_macro_cell(mx, my, macro_zoom, z_max, polys);
    let mut encoded_tiles = Vec::with_capacity((span * span * 4) as usize / 3 + 4);

    let mut cur_level: HashMap<(u32, u32), Vec<f32>> =
        HashMap::with_capacity((span * span) as usize);

    for dy in 0..span {
        for dx in 0..span {
            let lx = mx * span + dx;
            let ly = my * span + dy;
            let coord = TileCoord::new(z_max, lx, ly);
            let bounds = coord.bounds();
            let cell_polys = &buckets[(dy as usize) * (span as usize) + (dx as usize)];
            let mut grid = rasterize_polygons_256(cell_polys, &bounds);
            if let Some(sampler) = dem {
                add_base_dem_256(&mut grid, &bounds, |lon, lat| {
                    sampler.sample_lonlat(lon, lat)
                });
            }
            let tile_bytes = encode_heightmap_256_tile(&grid, encoding, tile_format, zero_tile)?;
            encoded_tiles.push((coord, tile_bytes));
            cur_level.insert((lx, ly), grid);
        }
    }

    for z in (macro_zoom..z_max).rev() {
        let mut next_level: HashMap<(u32, u32), Vec<f32>> =
            HashMap::with_capacity(cur_level.len() / 4 + 1);
        let p_span = 1u32 << (z - macro_zoom);
        let base_x = mx * p_span;
        let base_y = my * p_span;

        for dy in 0..p_span {
            for dx in 0..p_span {
                let px = base_x + dx;
                let py = base_y + dy;
                let sw = &cur_level[&(px * 2, py * 2)];
                let se = &cur_level[&(px * 2 + 1, py * 2)];
                let nw = &cur_level[&(px * 2, py * 2 + 1)];
                let ne = &cur_level[&(px * 2 + 1, py * 2 + 1)];
                let parent = downsample_256([sw, se, nw, ne], mode);
                let tile_bytes =
                    encode_heightmap_256_tile(&parent, encoding, tile_format, zero_tile)?;
                encoded_tiles.push((TileCoord::new(z, px, py), tile_bytes));
                next_level.insert((px, py), parent);
            }
        }
        cur_level = next_level;
    }

    let root = cur_level
        .remove(&(mx, my))
        .ok_or_else(|| anyhow!("Missing macro-cell root ({macro_zoom}, {mx}, {my})"))?;
    Ok((encoded_tiles, root))
}

/// Build a complete Canopy Height Model (MNH) pyramid from 2D vegetation vector datasets.
pub fn build_mnh_pyramid(cfg: &MnhConfig) -> Result<MnhStats> {
    if cfg.inputs.is_empty() {
        return Err(anyhow!(
            "build_mnh_pyramid requires at least one input file"
        ));
    }
    ensure_gdal_ready();
    let t0 = Instant::now();

    let z_max = cfg.max_zoom;
    let z_min = cfg.min_zoom.min(z_max);
    let macro_zoom = z_max.saturating_sub(4).max(z_min);

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let workers = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("Failed to build Rayon pool for MNH")?;

    let heightmap_enc = match cfg.terrain_format {
        TerrainTileFormat::QuantizedMesh => None,
        TerrainTileFormat::TerrainRgb => Some(HeightmapEncoding::TerrainRgb),
        TerrainTileFormat::Terrarium => Some(HeightmapEncoding::Terrarium),
        TerrainTileFormat::Tiles3d11 => {
            return Err(anyhow!(
                "build-mnh supports quantized-mesh, terrain-rgb, or terrarium (use build3dtiles for 3D Tiles 1.1)"
            ));
        }
    };
    if heightmap_enc.is_some() && cfg.tile_format == ImageryTileFormat::Jpeg {
        return Err(anyhow!(
            "build-mnh does not allow lossy JPEG for TerrainRGB/Terrarium heightmaps (use png or lossless webp)"
        ));
    }

    let tile_ext = if heightmap_enc.is_some() {
        match cfg.tile_format {
            ImageryTileFormat::Webp => "webp",
            _ => "png",
        }
    } else {
        "terrain"
    };

    let mut qm_sink: Option<Box<dyn TileSink>> = if heightmap_enc.is_none() {
        Some(match cfg.output_format {
            OutputFormat::Dir => {
                Box::new(DirectorySink::new_with_ext(cfg.output.clone(), tile_ext)?)
            }
            OutputFormat::Sqlite => Box::new(SqliteSink::open(&cfg.output)?),
        })
    } else {
        None
    };

    let work_dir = if let Some(ref s) = qm_sink {
        s.work_dir()
    } else if cfg.output_format == OutputFormat::Dir {
        cfg.output.clone()
    } else {
        let parent = cfg
            .output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = cfg
            .output
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("mnh");
        parent.join(format!(".{stem}_mnh_work"))
    };
    let spill_dir = work_dir.join(".mnh_spill");
    let _ = fs::remove_dir_all(&spill_dir);

    let (total_features, total_polygons, bounds_4326) =
        ingest_and_spill(cfg, macro_zoom, &spill_dir)?;
    if total_polygons == 0 {
        let _ = fs::remove_dir_all(&spill_dir);
        return Err(anyhow!("No valid vegetation polygons found in inputs"));
    }

    let zero_tile = if let Some(enc) = heightmap_enc {
        encode_uniform_zero_tile(enc, cfg.tile_format)?
    } else {
        Vec::new()
    };

    let mut mbtiles_conn = if let Some(enc) = heightmap_enc {
        if cfg.output_format == OutputFormat::Sqlite {
            let bounds_csv = format!(
                "{},{},{},{}",
                bounds_4326.west, bounds_4326.south, bounds_4326.east, bounds_4326.north
            );
            let vdatum = if cfg.base_dem.is_some() {
                "MNS (MNT+MNH)"
            } else {
                "MNH"
            };
            Some(init_heightmap_mbtiles(
                &cfg.output,
                "mnh",
                tile_ext,
                enc,
                &bounds_csv,
                z_min,
                z_max,
                vdatum,
                0.0,
            )?)
        } else {
            fs::create_dir_all(&cfg.output)?;
            None
        }
    } else {
        None
    };

    let mut trackers: Vec<AvailableTracker> = (0..=(z_max as usize))
        .map(|_| AvailableTracker::default())
        .collect();
    let mut total_tiles = 0u64;
    let mut total_bytes = 0u64;
    let mut coarse_map: HashMap<(u32, u32), CoarseTile> = HashMap::new();

    let mut flush_batch = |batch: Vec<(TileCoord, Vec<u8>)>| -> Result<()> {
        for (coord, data) in &batch {
            total_tiles += 1;
            total_bytes += data.len() as u64;
            if coord.z <= z_max {
                trackers[coord.z as usize].insert(coord.x, coord.y);
            }
        }
        if let Some(ref mut sink) = qm_sink {
            sink.write_batch(batch)?;
        } else if let Some(ref mut conn) = mbtiles_conn {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (coord, data) in &batch {
                    stmt.execute(params![
                        coord.z as i64,
                        coord.x as i64,
                        coord.y as i64,
                        data
                    ])?;
                }
            }
            tx.commit()?;
        } else {
            for (coord, data) in &batch {
                let dir = cfg
                    .output
                    .join(coord.z.to_string())
                    .join(coord.x.to_string());
                fs::create_dir_all(&dir)?;
                fs::write(dir.join(format!("{}.{}", coord.y, tile_ext)), data)?;
            }
        }
        Ok(())
    };

    let mut progress = ProgressReporter::new(Instant::now());
    for s in 0..SPILL_SHARDS {
        let shard_path = spill_dir.join(format!("shard_{s:02}.bin"));
        let mut reader = BufReader::with_capacity(256 * 1024, File::open(&shard_path)?);
        let mut cells: BTreeMap<(u32, u32), Vec<MnhPolygon>> = BTreeMap::new();
        while let Some((mx, my, poly)) = MnhPolygon::read_record(&mut reader)? {
            cells.entry((mx, my)).or_default().push(poly);
        }
        drop(reader);
        let _ = fs::remove_file(&shard_path);

        if cells.is_empty() {
            progress.update(&format!("MNH Shards: {}/{SPILL_SHARDS}", s + 1), false);
            continue;
        }

        let cell_vec: Vec<((u32, u32), Vec<MnhPolygon>)> = cells.into_iter().collect();
        let results: Result<Vec<ShardCellOutput>> = pool.install(|| {
            cell_vec
                .into_par_iter()
                .map_init(
                    || {
                        cfg.base_dem
                            .as_deref()
                            .and_then(|p| DemSampler::open(p).ok())
                    },
                    |dem_opt, ((mx, my), polys)| {
                        let dem_ref = dem_opt.as_ref();
                        if let Some(enc) = heightmap_enc {
                            let (tiles, root) = process_macro_cell_png(
                                mx,
                                my,
                                macro_zoom,
                                z_max,
                                &polys,
                                enc,
                                cfg.tile_format,
                                cfg.overview_mode,
                                &zero_tile,
                                dem_ref,
                            )?;
                            Ok(((mx, my), tiles, CoarseTile::Grid256(root)))
                        } else {
                            let (tiles, (h_halo, e_res)) = process_macro_cell_qm(
                                mx, my, macro_zoom, z_max, &polys, cfg, dem_ref,
                            )?;
                            Ok(((mx, my), tiles, CoarseTile::Qm { h_halo, e_res }))
                        }
                    },
                )
                .collect()
        });

        for ((mx, my), tiles, coarse) in results? {
            flush_batch(tiles)?;
            coarse_map.insert((mx, my), coarse);
        }
        progress.update(&format!("MNH Shards: {}/{SPILL_SHARDS}", s + 1), false);
    }
    progress.finish();
    let _ = fs::remove_dir_all(&spill_dir);

    // Coarse reduction: macro_zoom - 1 down to z_min
    let zero_qm_h = vec![0.0_f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
    let zero_qm_e = vec![0.0_f32; TILE_GRID_SIZE * TILE_GRID_SIZE];
    let zero_256 = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];

    for z in (z_min..macro_zoom).rev() {
        let mut parents: BTreeMap<(u32, u32), [Option<CoarseTile>; 4]> = BTreeMap::new();
        for ((cx, cy), tile) in coarse_map.drain() {
            let px = cx / 2;
            let py = cy / 2;
            let q = ((cy & 1) * 2 + (cx & 1)) as usize;
            let entry = parents.entry((px, py)).or_insert([None, None, None, None]);
            entry[q] = Some(tile);
        }
        let parent_vec: Vec<CoarseParentInput> = parents.into_iter().collect();
        let next_results: Result<Vec<CoarseParentOutput>> = pool.install(|| {
            parent_vec
                .into_par_iter()
                .map(|((px, py), quads)| {
                    let coord = TileCoord::new(z, px, py);
                    if let Some(enc) = heightmap_enc {
                        let get_g = |idx: usize| -> &[f32] {
                            match quads[idx].as_ref() {
                                Some(CoarseTile::Grid256(g)) => g.as_slice(),
                                _ => zero_256.as_slice(),
                            }
                        };
                        let parent = downsample_256(
                            [get_g(0), get_g(1), get_g(2), get_g(3)],
                            cfg.overview_mode,
                        );
                        let tile_bytes =
                            encode_heightmap_256_tile(&parent, enc, cfg.tile_format, &zero_tile)?;
                        Ok(((px, py), (coord, tile_bytes), CoarseTile::Grid256(parent)))
                    } else {
                        let get_qm = |idx: usize| -> (&[f32], &[f32]) {
                            match quads[idx].as_ref() {
                                Some(CoarseTile::Qm { h_halo, e_res }) => {
                                    (h_halo.as_slice(), e_res.as_slice())
                                }
                                _ => (zero_qm_h.as_slice(), zero_qm_e.as_slice()),
                            }
                        };
                        let sw = get_qm(0);
                        let se = get_qm(1);
                        let nw = get_qm(2);
                        let ne = get_qm(3);
                        let (ph, pe) = pyramid_reduce_cpu(
                            &[sw.0, se.0, nw.0, ne.0],
                            &[sw.1, se.1, nw.1, ne.1],
                        );
                        let encoded = encode_qm_tile(coord, &ph, &pe, z_max, cfg)?;
                        Ok((
                            (px, py),
                            encoded,
                            CoarseTile::Qm {
                                h_halo: ph,
                                e_res: pe,
                            },
                        ))
                    }
                })
                .collect()
        });

        let mut batch = Vec::new();
        for ((px, py), encoded, coarse) in next_results? {
            batch.push(encoded);
            coarse_map.insert((px, py), coarse);
        }
        flush_batch(batch)?;
    }

    if let Some(ref mut sink) = qm_sink {
        let available_by_zoom: Vec<Vec<crate::tiling::TileRange>> = (z_min..=z_max)
            .map(|z| trackers[z as usize].to_ranges())
            .collect();
        let vdatum_label = if cfg.base_dem.is_some() {
            "MNS (MNT + MNH)"
        } else {
            "MNH (relative height above ground)"
        };
        let layer_json = LayerJson::new(
            bounds_4326,
            z_min,
            z_max,
            available_by_zoom,
            cfg.include_normals,
            false,
            None,
        )
        .with_vertical_datum(vdatum_label, Some(0.0));
        let json_str = serde_json::to_string_pretty(&layer_json)?;
        let bounds_csv = format!(
            "{},{},{},{}",
            bounds_4326.west, bounds_4326.south, bounds_4326.east, bounds_4326.north
        );
        sink.write_layer_json(&json_str, &bounds_csv, z_min, z_max)?;
        sink.flush()?;
    }

    let elapsed_secs = t0.elapsed().as_secs_f64();
    log::info!(
        "MNH pyramid complete in {}: {} tiles ({:.2} MiB) from {} polygons",
        format_duration_hms(elapsed_secs),
        total_tiles,
        total_bytes as f64 / (1024.0 * 1024.0),
        total_polygons
    );

    Ok(MnhStats {
        total_features,
        total_polygons,
        total_tiles,
        total_bytes,
        elapsed_secs,
        bounds_4326,
    })
}
