//! Main CLI entrypoint (`cesium-tiler`) orchestrating Terrain (`build`), Imagery
//! (`build-imagery`), Vector/Raster (`build-vector`), OGC 3D Tiles 1.1 (`build3dtiles`),
//! inspection (`inspect`, `info`, `repair`), and configuration (`init`).
//!
//! Module layout:
//! - `main`: `clap` CLI definition, config/flag precedence resolution, and subcommand dispatch.
//! - `config`: `TinConfig` persistence and didactic `cesium-tiler.toml` rendering.
//! - `hardware`: runtime CPU/RAM/GPU/GDAL/disk/geoid probing (`HardwareProfile`).
//! - `wizard`: interactive `cesium-tiler init` setup wizard.
//! - `toml_parse`: zero-dependency TOML scalar parsers.

mod config;
#[cfg(test)]
mod config_tests;
mod hardware;
mod toml_parse;
mod wizard;

use anyhow::{anyhow, Result};
use cesium_tiler_core::flatten_poly::FlattenDatum;
use cesium_tiler_core::gdal_io::{create_synthetic_dem_geotiff, VerticalDatumMode};
use cesium_tiler_core::imagery::{
    build_imagery_pyramid, ImageryConfig, ImageryScheme, ImageryTileFormat,
};
use cesium_tiler_core::pyramid::{build_pyramid, PyramidConfig};
use cesium_tiler_core::quantized_mesh::{decode_quantized_mesh, WatermaskPayload};
use cesium_tiler_core::rtin_cpu::ErrorMode;
use cesium_tiler_core::storage::{repair_low_zoom_sqlite, OutputFormat, SqliteTileReader};
use cesium_tiler_core::tiles3d::{build_3dtiles_pyramid, Tiles3dConfig};
use cesium_tiler_core::tiling::GeoBounds;
use cesium_tiler_core::vector_pyramid::{
    build_vector_pyramid, VectorPyramidConfig, VectorTileFormat,
};
use clap::{Parser, Subcommand, ValueEnum};
use config::{resolve_output_path, run_init_wizard, HardwareProfile, ResourceProfile, TinConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "cesium-tiler",
    version,
    about = "GPGPU-first Cesium quantized-mesh-1.0 terrain, OGC 3D Tiles 1.1 & orthoimagery pyramid generator (GDAL + wgpu)"
)]
struct Cli {
    /// Path to a cesium-tiler.toml configuration file (default: auto-load ./cesium-tiler.toml if present)
    #[arg(short = 'c', long = "config", global = true)]
    config: Option<PathBuf>,

    /// Ignore any ./cesium-tiler.toml in the current directory and use built-in defaults + CLI flags only
    #[arg(long = "no-config", global = true, default_value_t = false)]
    no_config: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliErrorMode {
    Max,
    Strict,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliVerticalDatum {
    Preserve,
    Wgs84,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliOutputFormat {
    /// Classic {z}/{x}/{y}.terrain directory tree + layer.json
    Dir,
    /// Single-file ACID SQLite / MBTiles container (recommended for 5 m / 1 m DEMs)
    Sqlite,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliTerrainFormat {
    /// Classic Cesium quantized-mesh-1.0 (.terrain + layer.json)
    QuantizedMesh,
    /// Unified OGC 3D Tiles 1.1 (.glb + tileset.json)
    #[value(name = "3dtiles")]
    Tiles3d11,
    /// Mapbox TerrainRGB 256x256 PNG heightmaps (for cesium-pmtiles HeightmapTerrainData)
    #[value(name = "terrain-rgb")]
    TerrainRgb,
    /// Mapzen Terrarium 256x256 PNG heightmaps (for cesium-pmtiles HeightmapTerrainData)
    #[value(name = "terrarium")]
    Terrarium,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliInstancePreset {
    /// Stylized low-poly tree (trunk + canopy)
    Tree,
    /// Stylized streetlamp pole + luminaire
    Lamp,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliMnhOverviewMode {
    /// Preserve maximum canopy height across 2x2 overview tiles (recommended for MNH)
    Max,
    /// Average canopy height across 2x2 overview tiles
    Mean,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliResourceProfile {
    /// Leave CPU, GPU, and disk I/O headroom for working alongside builds
    Workstation,
    /// Near-full speed while keeping 1 CPU thread spare for the OS
    Balanced,
    /// Consume 100% of CPU, GPU, and disk I/O for headless/dedicated servers
    Dedicated,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliImageryFormat {
    /// WebP (recommended: ~30-40% smaller than JPEG + alpha transparency)
    Webp,
    /// JPEG (universal opaque RGB compatibility)
    Jpeg,
    /// PNG (lossless RGBA)
    Png,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliVectorTileFormat {
    /// Styled transparent 256x256 RGBA WebP tiles rendered from Mapbox style rules (smallest disk footprint)
    Webp,
    /// Styled transparent 256x256 RGBA PNG tiles rendered from Mapbox style rules
    Png,
    /// Mapbox Vector Tiles v2.1 (.pbf)
    Mvt,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliImageryScheme {
    /// Standard Web Mercator EPSG:3857 (MBTiles 1.3 TMS)
    Webmercator,
    /// Cesium Geodetic EPSG:4326 (1:1 with quantized-mesh-1.0)
    Geodetic,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliMeshCompression {
    /// Uncompressed IEEE-754 f32 vertex attributes
    None,
    /// KHR_mesh_quantization + u16 indices (default)
    Quantize,
    /// KHR_mesh_quantization + EXT_meshopt_compression (ATTRIBUTES v0 / TRIANGLES v1)
    Meshopt,
    /// KHR_draco_mesh_compression (pure-Rust draco-core, requires `--features draco`)
    Draco,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliDrapeFormat {
    /// Baseline glTF image/jpeg (default)
    Jpeg,
    /// EXT_texture_webp (smaller roof textures with zero external tools)
    Webp,
    /// KHR_texture_basisu (GPU-compressed KTX2 via toktx or basisu on PATH)
    Ktx2,
}

#[derive(Clone, Copy, Debug, ValueEnum, Default)]
enum CliKtx2Mode {
    /// Automatic selection: uastc when quality >= 90, etc1s otherwise (default)
    #[default]
    Auto,
    /// High-precision UASTC block compression (supports --ktx2-zcmp)
    Uastc,
    /// Compact ETC1S / BasisLZ compression
    Etc1s,
}

#[derive(Clone, Copy, Debug, clap::Args)]
struct CliKtx2Args {
    /// KTX2 supercompression mode when format is ktx2: auto (default), uastc, or etc1s
    #[arg(long, value_enum, default_value_t = CliKtx2Mode::Auto)]
    ktx2_mode: CliKtx2Mode,
    /// Disable mipmap generation inside KTX2 payloads (default: generate mipmaps)
    #[arg(long, default_value_t = false)]
    no_ktx2_mipmaps: bool,
    /// Zstandard supercompression level (1..=22) for KTX2 UASTC payloads (toktx --zcmp)
    #[arg(long)]
    ktx2_zcmp: Option<u8>,
}

impl CliKtx2Args {
    fn into_options(self) -> cesium_tiler_core::Ktx2Options {
        cesium_tiler_core::Ktx2Options {
            mode: match self.ktx2_mode {
                CliKtx2Mode::Auto => cesium_tiler_core::Ktx2Mode::Auto,
                CliKtx2Mode::Uastc => cesium_tiler_core::Ktx2Mode::Uastc,
                CliKtx2Mode::Etc1s => cesium_tiler_core::Ktx2Mode::Etc1s,
            },
            mipmaps: !self.no_ktx2_mipmaps,
            zcmp_level: self.ktx2_zcmp,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliUpAxis {
    /// Standard right-handed Y-up (Three.js / Nerfstudio / RealityScan)
    Y,
    /// Local ENU Z-up (X=east, Y=north, Z=up)
    Z,
    /// OpenCV / COLMAP Y-down (X=right, Y=down, Z=forward)
    NegY,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliSplatRefine {
    /// Hierarchical voxel-merged parent LODs with refine=REPLACE (recommended for translucent Gaussians)
    Replace,
    /// Additive importance-ranked LODs with refine=ADD
    Add,
}

fn infer_cli_output_format(format: Option<CliOutputFormat>, output: &Path) -> OutputFormat {
    match format {
        Some(CliOutputFormat::Dir) => OutputFormat::Dir,
        Some(CliOutputFormat::Sqlite) => OutputFormat::Sqlite,
        None => {
            let s = output.to_string_lossy().to_ascii_lowercase();
            if s.ends_with(".sqlite") || s.ends_with(".db") || s.ends_with(".mbtiles") {
                OutputFormat::Sqlite
            } else {
                OutputFormat::Dir
            }
        }
    }
}

fn resolve_mesh_compression(
    compression: Option<CliMeshCompression>,
    meshopt: bool,
    no_quantize: bool,
) -> cesium_tiler_core::MeshCompression {
    match compression {
        Some(CliMeshCompression::None) => cesium_tiler_core::MeshCompression::None,
        Some(CliMeshCompression::Quantize) => cesium_tiler_core::MeshCompression::Quantize,
        Some(CliMeshCompression::Meshopt) => cesium_tiler_core::MeshCompression::Meshopt,
        Some(CliMeshCompression::Draco) => cesium_tiler_core::MeshCompression::Draco,
        None if meshopt => cesium_tiler_core::MeshCompression::Meshopt,
        None if no_quantize => cesium_tiler_core::MeshCompression::None,
        None => cesium_tiler_core::MeshCompression::Quantize,
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Inspect host hardware (CPU, RAM, GPUs, disk, geoids) and interactively generate a didactic cesium-tiler.toml.
    Init {
        /// Destination path for the generated configuration file
        #[arg(short, long, default_value = "cesium-tiler.toml")]
        output: PathBuf,
        /// Resource allocation preset (workstation, balanced, dedicated)
        #[arg(long, value_enum)]
        profile: Option<CliResourceProfile>,
        /// Skip interactive prompts and immediately generate a host-tailored cesium-tiler.toml
        #[arg(short = 'y', long, default_value_t = false)]
        non_interactive: bool,
    },
    /// Merge multiple per-department SQLite/MBTiles pyramids (Terrain, 3D Tiles 1.1, or Imagery)
    /// into one unified archive, optionally rebuilding bottom-up overviews (z_max - 1 -> min_zoom).
    Merge {
        /// Input .sqlite/.mbtiles files or directories containing them
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output unified .sqlite/.mbtiles archive
        #[arg(short, long)]
        output: PathBuf,
        /// Skip rebuilding bottom-up terrain overviews (z_max - 1 .. min_zoom)
        #[arg(long, default_value_t = false)]
        no_overviews: bool,
        /// Minimum overview zoom level when rebuilding terrain overviews (default: 0)
        #[arg(long, default_value_t = 0)]
        min_zoom: u8,
        /// Maximum vertical error in meters at z_max for border-tile merging & overviews (default: 1.0)
        #[arg(long, default_value_t = 1.0)]
        max_error: f32,
        /// Delete intermediate input .sqlite files after a successful merge
        #[arg(long, default_value_t = false)]
        delete_inputs: bool,
    },
    /// Build a quantized-mesh-1.0 terrain pyramid from one or more DEM files or directories.
    Build {
        /// One or more input DEM files or directories (scanned recursively into a unified VRT)
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output directory (for --format dir) or .sqlite/.mbtiles path (defaults to `[paths].output_dir`)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output storage format: dir (files) or sqlite (single-file ACID MBTiles)
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Terrain tile representation: quantized-mesh (default) or 3dtiles (OGC 3D Tiles 1.1 GLB + tileset.json)
        #[arg(long, value_enum, default_value_t = CliTerrainFormat::QuantizedMesh)]
        terrain_format: CliTerrainFormat,
        /// Emit OGC 3D Tiles 1.1 implicitTiling (.subtree) when outputting 3D Tiles directory
        #[arg(long)]
        implicit_tiling: bool,
        /// Override source CRS when input lacks an embedded SRS (e.g. "EPSG:2154")
        #[arg(long)]
        source_srs: Option<String>,
        /// Disable systematic automatic VRT generation (requires a single input file or .vrt)
        #[arg(long, conflicts_with = "auto_vrt")]
        no_auto_vrt: bool,
        /// Force-enable automatic VRT generation (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "no_auto_vrt")]
        auto_vrt: bool,
        /// Minimum zoom level (default: 0)
        #[arg(long)]
        min_zoom: Option<u8>,
        /// Maximum zoom level (omit or 0 for automatic computation from DEM resolution)
        #[arg(long)]
        max_zoom: Option<u8>,
        /// Maximum vertical error in meters at z_max (default: 1.0)
        #[arg(long)]
        max_error: Option<f32>,
        /// Error propagation mode: max (Martini) or strict (Evans additive bound)
        #[arg(long, value_enum)]
        error_mode: Option<CliErrorMode>,
        /// 2nd-order vertical break threshold in meters (0.0 disables, default: 0.0)
        #[arg(long)]
        feature_d2_abs: Option<f32>,
        /// 2nd-order slope break threshold in m/m (0.0 disables, default: 0.0)
        #[arg(long)]
        feature_d2_slope: Option<f32>,
        /// Use 1D adaptive RTIN borders instead of forcing all 256 perimeter vertices
        #[arg(long, conflicts_with = "force_borders")]
        adaptive_borders: bool,
        /// Force all 256 perimeter vertices on every tile (overrides cesium-tiler.toml adaptive_borders)
        #[arg(long, conflicts_with = "adaptive_borders")]
        force_borders: bool,
        /// Vertical datum policy: wgs84 (default, automatic geoid undulation for CesiumJS) or preserve
        #[arg(long, value_enum)]
        vertical_datum: Option<CliVerticalDatum>,
        /// Optional GDAL geoid grid file or directory (e.g. ./geoids, us_nga_egm08_25.tif)
        #[arg(long)]
        geoid_grid: Option<PathBuf>,
        /// Constant vertical offset in meters added to heights (default: 0.0)
        #[arg(long)]
        vertical_shift: Option<f64>,
        /// Emit Cesium watermask (extension 2) marking heights <= threshold (m) as water
        #[arg(long)]
        watermask_below: Option<f32>,
        /// Optional OGR vector water polygon layer (.parquet, .fgb, .gpkg, .shp, .geojson)
        #[arg(long)]
        watermask_vector: Option<PathBuf>,
        /// Optional OGR 3D polygon layer (.geojson, .gpkg, .fgb, .shp) to flatten/grade terrain (multi-zone)
        #[arg(long)]
        flatten_polygon: Option<PathBuf>,
        /// Optional single inline 3D flattening zone in EPSG:4326 ("west,south,east,north,z", "lon lat z,...", or WKT)
        #[arg(long)]
        flatten_zone: Option<String>,
        /// Smooth cosine transition width in meters outside flattening edges (default: 0.0)
        #[arg(long)]
        flatten_blend: Option<f64>,
        /// Vertical datum of flattening vertex Z values: wgs84 (default) or ortho
        #[arg(long)]
        flatten_datum: Option<String>,
        /// Embed Cesium Extension 4 (metadata) availability every N zoom levels (0 disables, e.g. 10)
        #[arg(long)]
        metadata_availability: Option<u8>,
        /// Disable oct-encoded vertex normals (extension 1)
        #[arg(long, conflicts_with = "normals")]
        no_normals: bool,
        /// Force-enable oct-encoded vertex normals (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "no_normals")]
        normals: bool,
        /// Disable gzip compression on .terrain files
        #[arg(long, conflicts_with = "gzip")]
        no_gzip: bool,
        /// Force-enable gzip compression on .terrain files (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "no_gzip")]
        gzip: bool,
        /// Gzip compression level (1..=12 with libdeflate, default: 6; 9 saves ~5-8% disk)
        #[arg(long)]
        gzip_level: Option<i32>,
        /// Maximum tiles per GPU super-tile batch (64 => 8x8, 256 => 16x16)
        #[arg(long)]
        batch_size: Option<usize>,
        /// CPU worker threads for encoding (default: nb_cores - 2)
        #[arg(long)]
        workers: Option<usize>,
        /// Parallel GDAL super-tile reader threads (default: clamp(workers/2, 1, 4))
        #[arg(long)]
        gdal_readers: Option<usize>,
        /// Run with low OS CPU + disk I/O priority (nice + ionice idle) for background workstation use
        #[arg(long, conflicts_with = "no_low_priority")]
        low_priority: bool,
        /// Run with normal OS CPU + disk I/O priority (overrides cesium-tiler.toml low_priority)
        #[arg(long, conflicts_with = "low_priority")]
        no_low_priority: bool,
        /// Optional pause in milliseconds between super-tiles to keep GPU/laptop thermals quiet
        #[arg(long)]
        gpu_yield_ms: Option<u64>,
        /// Filter GPU adapter by name substring (e.g. "RTX" or "Intel")
        #[arg(long)]
        gpu_adapter: Option<String>,
        /// Run using CPU reference implementation instead of GPU
        #[arg(long, conflicts_with = "gpu")]
        cpu_only: bool,
        /// Force GPU execution (overrides cesium-tiler.toml cpu_only = true)
        #[arg(long, conflicts_with = "cpu_only")]
        gpu: bool,
        /// Resume an interrupted build from .tin_checkpoint.bin
        #[arg(long, conflicts_with = "no_resume")]
        resume: bool,
        /// Start a fresh build ignoring cesium-tiler.toml resume = true
        #[arg(long, conflicts_with = "resume")]
        no_resume: bool,
    },
    /// Build an OGC 3D Tiles 1.1 pyramid (tileset.json + .glb) from any 3D vector dataset (.gpkg/.parquet/.fgb/.geojson/.shp).
    Build3dtiles {
        /// One or more input vector files or directories
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output directory (for --format dir) or .sqlite archive path (defaults to `[paths].output_dir`)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output storage format: dir (static files) or sqlite (single-file container)
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Optional geographic clip bbox in EPSG:4326 degrees: "west,south,east,north"
        #[arg(long)]
        bbox: Option<String>,
        /// Leaf quadtree zoom level (default: 14 => ~2.2 km x 1.6 km tiles at mid-latitudes)
        #[arg(long)]
        leaf_zoom: Option<u8>,
        /// Number of multi-LOD levels with refine=ADD (default: 3)
        #[arg(long)]
        lod_levels: Option<u8>,
        /// Foundation skirt depth (m) below ground elevation to avoid floating on steep slopes
        #[arg(long)]
        skirt_depth: Option<f64>,
        /// Vertical datum policy: wgs84 (default, aligned with TIN terrain) or preserve
        #[arg(long, value_enum)]
        vertical_datum: Option<CliVerticalDatum>,
        /// Optional GDAL geoid grid file or directory
        #[arg(long)]
        geoid_grid: Option<PathBuf>,
        /// Constant vertical offset in meters added to object heights
        #[arg(long)]
        vertical_shift: Option<f64>,
        /// Disable gzip compression on .glb tiles
        #[arg(long, conflicts_with = "gzip")]
        no_gzip: bool,
        /// Force-enable gzip compression on .glb tiles (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "no_gzip")]
        gzip: bool,
        /// Only include primary building/tank layers (skip towers/pylons, bridges/dams, sports fields)
        #[arg(long, conflicts_with = "include_extra")]
        buildings_only: bool,
        /// Include extra 3D layers (towers/pylons, bridges/dams, sports fields; overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "buildings_only")]
        include_extra: bool,
        /// Optional DEM source used to drape 2D layers (GDAL raster/VRT, or quantized-mesh .sqlite/.mbtiles terrain pyramid)
        #[arg(long)]
        dem: Option<PathBuf>,
        /// Optional orthoimagery files or directories to bake onto building roofs (TEXCOORD_0 + JPEG)
        #[arg(long = "drape")]
        drape: Vec<PathBuf>,
        /// Maximum baked roof texture dimension (pixels) per .glb tile (default: 1024)
        #[arg(long, default_value_t = 1024)]
        drape_max_size: usize,
        /// Roof drape texture image format: jpeg (default), webp (EXT_texture_webp), or ktx2 (KHR_texture_basisu, requires toktx/basisu)
        #[arg(long, value_enum, default_value_t = CliDrapeFormat::Jpeg)]
        drape_format: CliDrapeFormat,
        /// Baked roof texture quality (1..=100, default: 78)
        #[arg(long, default_value_t = 78)]
        drape_quality: u8,
        #[command(flatten)]
        ktx2: CliKtx2Args,
        /// Geometry compression mode: none, quantize (default), or meshopt (EXT_meshopt_compression)
        #[arg(long, value_enum, conflicts_with_all = ["no_quantize", "quantize", "meshopt"])]
        compression: Option<CliMeshCompression>,
        /// Enable EXT_meshopt_compression (shorthand for --compression meshopt)
        #[arg(long, conflicts_with_all = ["no_quantize", "quantize", "compression"])]
        meshopt: bool,
        /// Disable KHR_mesh_quantization and u16 index packing (use raw f32 glTF attributes)
        #[arg(long, conflicts_with_all = ["quantize", "compression", "meshopt"])]
        no_quantize: bool,
        /// Force-enable KHR_mesh_quantization and u16 index packing (default: enabled)
        #[arg(long, conflicts_with_all = ["no_quantize", "compression", "meshopt"])]
        quantize: bool,
        /// Parallel worker threads (default: nb_cores - 2)
        #[arg(long)]
        workers: Option<usize>,
        /// Minimum root tileset children for stable orthophoto draping (recommended: >= 200).
        /// The input extent is evaluated and the leaf zoom is raised automatically until
        /// the target is reached (capped at zoom 18). Default: leaf zoom unchanged.
        #[arg(long)]
        min_root_children: Option<usize>,
        /// Optional layer name filter for multi-layer inputs such as GeoPackage (.gpkg)
        #[arg(long = "layer", value_delimiter = ',')]
        layer: Vec<String>,
        /// Terrain-conforming 2.5D draping step in meters (Fibonacci + curvature + CDT) for sloped
        /// surface polygons (Vegetation, SportsField, Cadastre) when --dem is provided
        #[arg(long, value_name = "METERS")]
        drape_step: Option<f64>,
        /// Minimum polygon DEM relief (max_z - min_z in meters) to trigger --drape-step (default: 2.0)
        #[arg(long, value_name = "METERS", default_value_t = 2.0)]
        drape_max_dz: f64,
        /// Second-order curvature threshold (|d2z| in meters) to prune interior Fibonacci points on
        /// planar slopes (default: 0.5; 0 disables pruning)
        #[arg(long, value_name = "METERS", default_value_t = 0.5)]
        drape_curvature: f64,
    },
    /// Build a Mapbox-style vector tile pyramid (MVT .pbf or styled RGBA .png) from vector datasets or a Mapbox GL style JSON.
    BuildVector {
        /// Optional input vector files or directories (.shp, .gpkg, .fgb, .geojson, .parquet)
        #[arg(short, long, num_args = 0..)]
        input: Vec<PathBuf>,
        /// Optional Mapbox/MapLibre GL Style v8 JSON file (sources, layers, minzoom/maxzoom, filter, paint)
        #[arg(long, value_name = "STYLE.json")]
        style: Option<PathBuf>,
        /// Output .mbtiles/.sqlite archive (for --format sqlite) or directory (for --format dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output storage format: sqlite (MBTiles container) or dir (static {z}/{x}/{y}.{ext})
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Encoded tile format: webp (256x256 transparent RGBA raster pyramid, default), png, or mvt (.pbf)
        #[arg(long, value_enum, default_value = "webp")]
        tile_format: CliVectorTileFormat,
        /// Default source-layer name when --style is not used (default: features)
        #[arg(long, default_value = "features")]
        layer: String,
        /// Optional geographic clip bbox in EPSG:4326 degrees: "west,south,east,north"
        #[arg(long)]
        bbox: Option<String>,
        /// Minimum zoom level (default: 8)
        #[arg(long)]
        min_zoom: Option<u8>,
        /// Maximum zoom level (default: 14)
        #[arg(long)]
        max_zoom: Option<u8>,
        /// MVT tile-space simplification threshold in 0..=4096 units (default: 1.0)
        #[arg(long)]
        simplification: Option<f64>,
        /// Maximum encoded MVT tile size in bytes (default: 2_000_000)
        #[arg(long)]
        max_tile_size: Option<u32>,
        /// Disable gzip compression on MVT .pbf tiles
        #[arg(long, conflicts_with = "gzip")]
        no_gzip: bool,
        /// Force-enable gzip compression on MVT .pbf tiles
        #[arg(long, conflicts_with = "no_gzip")]
        gzip: bool,
        /// Optional comma-separated list of attribute names to keep in MVT tiles
        #[arg(long, value_delimiter = ',')]
        attributes: Vec<String>,
        /// WebP encoding quality in 1..=100 (default: 55, tuned for flat-color vector overlays)
        #[arg(long, default_value_t = 55, value_parser = clap::value_parser!(u8).range(1..=100))]
        quality: u8,
        /// Parallel Rayon worker threads (default: nb_cores - 2)
        #[arg(long)]
        workers: Option<usize>,
    },
    /// Build a WebP/JPEG/PNG orthoimagery tile pyramid (MBTiles 1.3 or static TMS dir) from any GDAL rasters.
    BuildImagery {
        /// One or more input orthoimagery files or directories (GeoTIFF, JP2, COG, VRT; scanned recursively)
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output directory (for --format dir) or .mbtiles/.sqlite archive path (defaults to `[paths].output_dir`)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output storage format: sqlite (MBTiles 1.3 container) or dir (static {z}/{x}/{y}.{ext} + tilemapresource.xml)
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Encoded image tile format: webp (recommended), jpeg, or png
        #[arg(long, value_enum)]
        tile_format: Option<CliImageryFormat>,
        /// Lossy encoding quality (1..=100, default: 82; ignored for PNG)
        #[arg(long)]
        quality: Option<u8>,
        /// Tiling grid scheme: webmercator (EPSG:3857, default) or geodetic (EPSG:4326)
        #[arg(long, value_enum)]
        scheme: Option<CliImageryScheme>,
        /// Override source CRS when input lacks an embedded SRS (e.g. "EPSG:2154")
        #[arg(long)]
        source_srs: Option<String>,
        /// Disable systematic automatic VRT generation (requires a single input file or .vrt)
        #[arg(long, conflicts_with = "auto_vrt")]
        no_auto_vrt: bool,
        /// Force-enable automatic VRT generation (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "no_auto_vrt")]
        auto_vrt: bool,
        /// Minimum zoom level (default: 0)
        #[arg(long)]
        min_zoom: Option<u8>,
        /// Maximum zoom level (omit or 0 for automatic computation from raster resolution)
        #[arg(long)]
        max_zoom: Option<u8>,
        /// Output tile edge size in pixels (256 standard, 512 hi-DPI)
        #[arg(long)]
        tile_size: Option<u32>,
        /// Treat exact RGB (0,0,0) black pixels as transparent NoData collars
        #[arg(long, conflicts_with = "no_nodata_black")]
        nodata_black: bool,
        /// Do not treat RGB (0,0,0) as transparent NoData (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "nodata_black")]
        no_nodata_black: bool,
        /// Parallel CPU encoding threads (default: nb_cores - 2)
        #[arg(long)]
        workers: Option<usize>,
        /// Parallel GDAL reader threads (default: clamp(workers/2, 1, 4))
        #[arg(long)]
        gdal_readers: Option<usize>,
        /// Run with low OS CPU + disk I/O priority (nice + ionice idle)
        #[arg(long, conflicts_with = "no_low_priority")]
        low_priority: bool,
        /// Run with normal OS CPU + disk I/O priority (overrides cesium-tiler.toml)
        #[arg(long, conflicts_with = "low_priority")]
        no_low_priority: bool,
        /// Resume an interrupted SQLite/MBTiles imagery build from already-written tiles
        #[arg(long, conflicts_with = "no_resume")]
        resume: bool,
        /// Start a fresh imagery build ignoring cesium-tiler.toml resume = true
        #[arg(long, conflicts_with = "resume")]
        no_resume: bool,
    },
    /// Generate a realistic synthetic GeoTIFF DEM for testing.
    GenerateTestDem {
        /// Output GeoTIFF path
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value_t = 5.625)]
        west: f64,
        #[arg(long, default_value_t = 45.0)]
        south: f64,
        #[arg(long, default_value_t = 6.328125)]
        east: f64,
        #[arg(long, default_value_t = 45.703125)]
        north: f64,
        #[arg(long, default_value_t = 513)]
        width: usize,
        #[arg(long, default_value_t = 513)]
        height: usize,
    },
    /// Inspect an encoded .terrain file, or a tile inside a SQLite archive (pass --tile z/x/y).
    Inspect {
        /// Path to a .terrain file or a .sqlite/.mbtiles archive
        path: PathBuf,
        /// Tile coordinate z/x/y when inspecting a SQLite archive (e.g. "12/2112/1536")
        #[arg(long)]
        tile: Option<String>,
    },
    /// Build a MapsForge v3 (`.map`) offline vector map for Locus Map / Cruiser from `.osm.pbf` or OGR vector files.
    BuildMapsforge {
        /// One or more input vector files (.osm.pbf, .gpkg, .parquet, .fgb, .shp, .geojson)
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output MapsForge `.map` file
        #[arg(short, long)]
        output: PathBuf,
        /// Optional MapsForge tag-mapping XML or JSON file (filters tags & sets zoom-appear)
        #[arg(long, value_name = "FILE.xml|json")]
        tag_mapping: Option<PathBuf>,
        /// Map comment stored in the `.map` header
        #[arg(long, default_value = "Generated by cesium-tiler")]
        comment: String,
    },
    /// Convert `.las` / `.laz` / `.copc.laz` / `.e57` point clouds into OGC 3D Tiles 1.1 (`.glb` POINTS + EXT_structural_metadata).
    BuildPointcloud {
        /// One or more `.las` / `.laz` / `.e57` files or directories
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output `.sqlite` archive or directory
        #[arg(short, long)]
        output: PathBuf,
        /// Output format: sqlite (default for .sqlite/.db) or dir
        #[arg(long)]
        format: Option<CliOutputFormat>,
        /// Optional source CRS (e.g. "EPSG:2154") if absent from LAS WKT VLR
        #[arg(long)]
        source_srs: Option<String>,
        /// Quadtree leaf zoom level (default: 16)
        #[arg(long, default_value_t = 16)]
        leaf_zoom: u8,
        /// Additive multi-LOD levels (default: 4)
        #[arg(long, default_value_t = 4)]
        lod_levels: u8,
        /// Vertical datum conversion: wgs84 (default) or preserve
        #[arg(long, default_value = "wgs84")]
        vertical_datum: String,
        /// Optional geoid raster file or directory
        #[arg(long)]
        geoid_grid: Option<PathBuf>,
        /// Disable gzip compression on `.glb` tiles and `tileset.json`
        #[arg(long)]
        no_gzip: bool,
        /// Geometry compression mode: none, quantize (default), or meshopt (EXT_meshopt_compression)
        #[arg(long, value_enum, conflicts_with_all = ["no_quantize", "quantize", "meshopt"])]
        compression: Option<CliMeshCompression>,
        /// Enable EXT_meshopt_compression (shorthand for --compression meshopt)
        #[arg(long, conflicts_with_all = ["no_quantize", "quantize", "compression"])]
        meshopt: bool,
        /// Disable KHR_mesh_quantization on point cloud `.glb` tiles (use raw f32 positions)
        #[arg(long, conflicts_with_all = ["quantize", "compression", "meshopt"])]
        no_quantize: bool,
        /// Force-enable KHR_mesh_quantization on point cloud `.glb` tiles (default: enabled)
        #[arg(long, conflicts_with_all = ["no_quantize", "compression", "meshopt"])]
        quantize: bool,
        /// Target metric precision (meters) when `--compression draco` is active
        #[arg(long, default_value_t = 0.005)]
        draco_precision_meters: f32,
        /// Omit ASPRS `classification` from `EXT_structural_metadata`
        #[arg(long)]
        discard_classification: bool,
        /// Omit `intensity` from `EXT_structural_metadata`
        #[arg(long)]
        discard_intensity: bool,
        /// Omit `COLOR_0` vertex attribute
        #[arg(long)]
        discard_rgb: bool,
        /// Per-point attributes to retain in EXT_structural_metadata (supports `*` / `all` wildcards, e.g. `"*"` or `"return_*,gps_time"`)
        #[arg(long, value_name = "SPEC")]
        attributes: Option<String>,
        /// Shorthand for `--attributes "*"` (retains return_number, number_of_returns, point_source_id, user_data, gps_time)
        #[arg(long)]
        extra_attributes: bool,
        /// Emit OGC 3D Tiles 1.1 implicitTiling (.subtree) when outputting a static directory
        #[arg(long)]
        implicit_tiling: bool,
        /// Parallel worker threads
        #[arg(long)]
        workers: Option<usize>,
    },
    /// Build an OGC 3D Tiles 1.1 3D Gaussian Splatting pyramid (`.ply` / `.splat` / `.spz` -> `.glb` `KHR_gaussian_splatting`).
    BuildSplats {
        /// Input 3DGS `.ply` (binary/ASCII), `.splat`, or `.spz` (NGSP v2/v3 gzip or raw) files or directories
        #[arg(short, long, required = true, num_args = 1..)]
        input: Vec<PathBuf>,
        /// Output directory or `.sqlite` / `.mbtiles` archive
        #[arg(short, long, default_value = "./output/splats.sqlite")]
        output: PathBuf,
        /// Output container format (`sqlite` or `dir`, auto-detected if omitted)
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Local placement origin `LON,LAT,ALT` (WGS84 degrees & meters) for un-georeferenced scenes
        #[arg(long, value_name = "LON,LAT,ALT")]
        origin: Option<String>,
        /// Scene up-axis convention when placing with `--origin` (default: y)
        #[arg(long, value_enum, default_value_t = CliUpAxis::Y)]
        up_axis: CliUpAxis,
        /// Source CRS override (e.g. "EPSG:2154") when coordinates are already projected without `--origin`
        #[arg(long)]
        source_srs: Option<String>,
        /// Vertical datum conversion: wgs84 (default) or preserve
        #[arg(long, default_value = "wgs84")]
        vertical_datum: String,
        /// Optional geoid raster file or directory
        #[arg(long)]
        geoid_grid: Option<PathBuf>,
        /// Constant vertical offset in meters added after geoid conversion (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        vertical_shift: f64,
        /// Finest leaf zoom level (default: 18)
        #[arg(long, default_value_t = 18)]
        leaf_zoom: u8,
        /// Number of hierarchical LOD levels (default: 4)
        #[arg(long, default_value_t = 4)]
        lod_levels: u8,
        /// Maximum Gaussians per tile after clustering/ranking (default: 65536)
        #[arg(long, default_value_t = 65_536)]
        max_splats_per_tile: usize,
        /// Output spherical harmonics degree (0..=3, default: 0)
        #[arg(long, default_value_t = 0)]
        sh_degree: u8,
        /// 3D Tiles refinement mode: replace (voxel-clustered LODs, default) or add
        #[arg(long, value_enum, default_value_t = CliSplatRefine::Replace)]
        refine: CliSplatRefine,
        /// Discard splats below this linear opacity (0.0..=1.0, default: 0.01)
        #[arg(long, default_value_t = 0.01)]
        min_opacity: f32,
        /// Discard splats whose visual importance (opacity * cbrt(volume)) is below this threshold (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        min_importance: f32,
        /// Omit raw uncompressed POINTS fallback attributes and keep only the SPZ v3 bufferView (~5-10x smaller GLBs)
        #[arg(long)]
        spz_only: bool,
        /// Emit OGC 3D Tiles 1.1 implicitTiling (.subtree) when outputting a static directory
        #[arg(long)]
        implicit_tiling: bool,
        /// Optional maximum leaf tile span in meters (raises --leaf-zoom automatically to preserve SPZ 24-bit precision)
        #[arg(long, value_name = "METERS")]
        max_tile_span_m: Option<f64>,
        /// Disable gzip compression on `.glb` tiles and `tileset.json`
        #[arg(long)]
        no_gzip: bool,
        /// Parallel worker threads
        #[arg(long)]
        workers: Option<usize>,
    },
    /// Build an OGC 3D Tiles 1.1 pyramid from a photogrammetric mesh (.obj + .mtl + textures).
    BuildMesh {
        /// Input .obj file (with optional .mtl referenced via mtllib)
        #[arg(short, long, required = true)]
        input: PathBuf,
        /// Output directory (for --format dir) or .sqlite archive path
        #[arg(short, long, default_value = "./output/mesh")]
        output: PathBuf,
        /// Output storage format: dir (files) or sqlite (single-file container)
        #[arg(long, value_enum)]
        format: Option<CliOutputFormat>,
        /// Maximum triangles per octree leaf (default: 5000)
        #[arg(long, default_value_t = 5000)]
        max_tris_per_node: usize,
        /// Maximum octree depth (default: 8)
        #[arg(long, default_value_t = 8)]
        max_depth: u32,
        /// Minimum node size in meters (default: 1.0)
        #[arg(long, default_value_t = 1.0)]
        min_node_size: f32,
        /// Geometry compression mode: none, quantize (default), or meshopt
        #[arg(long, value_enum, default_value = "quantize")]
        compression: CliMeshCompression,
        /// QEM simplification ratio per node (0.0..=1.0, default: 0.5). Interior
        /// nodes also carry a simplified LOD mesh (multi-LOD REPLACE pyramid).
        #[arg(long, default_value_t = 0.5)]
        qem_ratio: f32,
        /// Disable QEM simplification and emit leaf tiles only
        #[arg(long, default_value_t = false)]
        no_qem: bool,
        /// Enable gzip compression on .glb files
        #[arg(long, default_value_t = false)]
        gzip: bool,
        /// Repack per-material textures into a single atlas and remap UVs
        #[arg(long, default_value_t = false)]
        atlas: bool,
        /// Maximum atlas side length in pixels when --atlas is enabled (default: 2048)
        #[arg(long, default_value_t = 2048)]
        atlas_max_size: u32,
        /// Atlas texture image format when --atlas is enabled: jpeg (default), webp, or ktx2
        #[arg(long, value_enum, default_value_t = CliDrapeFormat::Jpeg)]
        atlas_format: CliDrapeFormat,
        /// Atlas texture encoding quality (1..=100, default: 80)
        #[arg(long, default_value_t = 80)]
        atlas_quality: u8,
        #[command(flatten)]
        ktx2: CliKtx2Args,
        /// Local placement origin `LON,LAT,ALT` (WGS84 degrees & meters) for un-georeferenced meshes
        #[arg(long, value_name = "LON,LAT,ALT")]
        origin: Option<String>,
        /// Scene up-axis convention when placing with `--origin` (default: y)
        #[arg(long, value_enum, default_value_t = CliUpAxis::Y)]
        up_axis: CliUpAxis,
        /// Source CRS override (e.g. "EPSG:2154") when vertices are already projected
        #[arg(long)]
        source_srs: Option<String>,
        /// Vertical datum conversion: wgs84 (default) or preserve
        #[arg(long, default_value = "wgs84")]
        vertical_datum: String,
        /// Optional geoid raster file or directory
        #[arg(long)]
        geoid_grid: Option<PathBuf>,
        /// Constant vertical shift in meters added after geoid conversion (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        vertical_shift: f64,
    },
    /// Repair low-zoom (z <= 5) root tiles in an existing terrain SQLite archive for CesiumJS 3D mode.
    RepairRoots {
        /// Path to a terrain .sqlite/.mbtiles archive
        path: PathBuf,
    },
    /// Convert a multi-band GDAL raster (GeoTIFF / NetCDF / Zarr) into an OGC 3DTILES_content_voxels octree directory.
    BuildVoxels {
        /// Input multi-band GeoTIFF / NetCDF / Zarr file (bands = Z slices)
        #[arg(short, long)]
        input: PathBuf,
        /// Output directory (tileset.json, subtrees/0.0.0.0.subtree, 0/0/0/0.glb)
        #[arg(short, long, default_value = "./output/voxels")]
        output: PathBuf,
        /// Base WGS84 elevation in meters for slice z=0 (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        min_height: f64,
        /// Top WGS84 elevation in meters for slice z=nz-1 (default: 500.0)
        #[arg(long, default_value_t = 500.0)]
        max_height: f64,
        /// Horizontal voxel grid resolution per slice (2..=128, default: 32)
        #[arg(long, default_value_t = 32)]
        grid_xy: usize,
        /// Property name inside EXT_structural_metadata (default: "value")
        #[arg(long, default_value = "value")]
        property_name: String,
        /// Root geometric error in meters (default: 128.0)
        #[arg(long, default_value_t = 128.0)]
        geometric_error: f64,
    },
    /// Combine multiple dated OGC 3D Tiles 1.1 directories into one temporal root tileset.json.
    BuildTemporal {
        /// Dated 3D Tiles 1.1 inputs formatted as EPOCH=PATH (e.g. 2024-01-01=./epoch1)
        #[arg(short, long, num_args = 1.., required = true)]
        input: Vec<String>,
        /// Output directory where the combined temporal tileset.json is written
        #[arg(short, long, default_value = "./output/temporal")]
        output: PathBuf,
    },
    /// Compose multiple heterogeneous 3D Tiles 1.1 tilesets into one master tileset.json.
    CombineTilesets {
        /// Child tileset specs: `[NAME=]PATH[@lon,lat,height[,yaw,pitch,roll[,scale]]]`
        #[arg(short, long, num_args = 1.., required = true)]
        input: Vec<String>,
        /// Output directory where the master tileset.json (and optional copied assets) is written
        #[arg(short, long, default_value = "./output/combined")]
        output: PathBuf,
        /// Refinement strategy on root and child nodes (add or replace)
        #[arg(long, value_enum, default_value_t = CliSplatRefine::Add)]
        refine: CliSplatRefine,
        /// Copy child tileset directories into output/subtiles/ for self-contained deployment
        #[arg(long)]
        copy_assets: bool,
    },
    /// Convert an implicit 3D Tiles 1.1 tileset (.subtree) into an explicit tileset.json hierarchy.
    ConvertTileset {
        /// Input directory containing an implicit tileset.json + subtrees/
        #[arg(short, long)]
        input: PathBuf,
        /// Output directory for the explicit tileset.json
        #[arg(short, long, default_value = "./output/explicit")]
        output: PathBuf,
        /// Optional maximum relative subdivision depth
        #[arg(long)]
        max_depth: Option<u8>,
        /// Copy referenced .glb payloads into the output directory
        #[arg(long)]
        copy_assets: bool,
    },
    /// Convert GeoJSON Point/MultiPoint features into an EXT_mesh_gpu_instancing 3D Tiles 1.1 directory.
    BuildInstances {
        /// Input GeoJSON point file
        #[arg(short, long)]
        input: PathBuf,
        /// Output directory (tileset.json + {z}/{x}/{y}.glb)
        #[arg(short, long, default_value = "./output/instances")]
        output: PathBuf,
        /// Procedural prototype preset: tree or lamp
        #[arg(long, value_enum, default_value_t = CliInstancePreset::Tree)]
        preset: CliInstancePreset,
        /// Quadtree tile zoom level (10..=20, default: 17)
        #[arg(long, default_value_t = 17)]
        leaf_zoom: u8,
        /// Default WGS84 elevation in meters for 2D points (default: 35.0)
        #[arg(long, default_value_t = 35.0)]
        default_alt: f64,
        /// Default uniform scale factor (default: 1.0)
        #[arg(long, default_value_t = 1.0)]
        default_scale: f32,
        /// Optional DEM raster to drape instance elevations onto terrain
        #[arg(long)]
        dem: Option<PathBuf>,
        /// Vertical datum conversion when draping on --dem: wgs84 (default) or preserve
        #[arg(long, default_value = "wgs84")]
        vertical_datum: String,
    },
    /// Convert CityGML 2.0/3.0 (.gml/.citygml) LoD2/LoD3 buildings into semantic 3D Tiles 1.1.
    BuildCitygml {
        /// Input .gml or .citygml file (WGS84 lon/lat/alt coordinates)
        #[arg(short, long)]
        input: PathBuf,
        /// Output directory (tileset.json + {z}/{x}/{y}.glb)
        #[arg(short, long, default_value = "./output/citygml")]
        output: PathBuf,
        /// Quadtree tile zoom level (10..=20, default: 17)
        #[arg(long, default_value_t = 17)]
        leaf_zoom: u8,
        /// Optional source CRS override (e.g. "EPSG:2154"); auto-detected from XML srsName if omitted
        #[arg(long)]
        source_srs: Option<String>,
        /// Optional vertical offset in meters (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        vertical_shift: f64,
    },
    /// Convert an ISO-10303-21 STEP (.ifc) BIM model into semantic 3D Tiles 1.1.
    BuildIfc {
        /// Input .ifc (IFC2X3 / IFC4 STEP) file
        #[arg(short, long)]
        input: PathBuf,
        /// Output directory (tileset.json + {z}/{x}/{y}.glb)
        #[arg(short, long, default_value = "./output/ifc")]
        output: PathBuf,
        /// Local ENU placement origin "LON,LAT,ALT" (WGS84 degrees & meters)
        #[arg(
            long,
            value_name = "LON,LAT,ALT",
            default_value = "2.2901,48.8581,35.0"
        )]
        origin: String,
        /// Quadtree tile zoom level (10..=20, default: 17)
        #[arg(long, default_value_t = 17)]
        leaf_zoom: u8,
        /// Optional vertical offset in meters (default: 0.0)
        #[arg(long, default_value_t = 0.0)]
        vertical_shift: f64,
    },
    /// Rasterize 2D vegetation polygons into a pure Canopy Height Model (MNH: height above ground)
    /// pyramid in quantized-mesh-1.0, TerrainRGB, or Terrarium format.
    BuildMnh {
        /// Input OGR vector file(s) (.fgb, .gpkg, .shp, .geojson, ...)
        #[arg(short, long, required = true)]
        input: Vec<PathBuf>,
        /// Output .sqlite/.mbtiles file or directory path
        #[arg(short, long, default_value = "./output/mnh.sqlite")]
        output: PathBuf,
        /// Output container format: sqlite (default) or dir
        #[arg(long, value_enum, default_value_t = CliOutputFormat::Sqlite)]
        format: CliOutputFormat,
        /// Output terrain encoding: quantized-mesh (default), terrain-rgb, or terrarium
        #[arg(long, value_enum, default_value_t = CliTerrainFormat::QuantizedMesh)]
        terrain_format: CliTerrainFormat,
        /// Heightmap image format for terrain-rgb/terrarium: png (default) or webp (lossless VP8L)
        #[arg(long, value_enum, default_value_t = CliImageryFormat::Png)]
        tile_format: CliImageryFormat,
        /// Minimum zoom level (default: 0)
        #[arg(long, default_value_t = 0)]
        min_zoom: u8,
        /// Maximum leaf zoom level (e.g. 14 or 17 for ~1.2 m/px)
        #[arg(long, default_value_t = 14)]
        max_zoom: u8,
        /// Optional OGR layer name filter (default: all polygon layers)
        #[arg(long)]
        layer: Option<String>,
        /// Optional explicit height attribute (auto-detects hauteur/height/haut if omitted)
        #[arg(long)]
        height_attr: Option<String>,
        /// Optional vegetation class attribute (default: nature)
        #[arg(long)]
        nature_attr: Option<String>,
        /// Fallback height in meters when neither height nor nature is present (default: 6.0)
        #[arg(long, default_value_t = 6.0)]
        default_height: f64,
        /// Overview 2x2 aggregation mode: max (default) or mean
        #[arg(long, value_enum, default_value_t = CliMnhOverviewMode::Max)]
        overview_mode: CliMnhOverviewMode,
        /// RTIN simplification tolerance in meters at max_zoom for quantized-mesh (default: 0.25)
        #[arg(long, default_value_t = 0.25)]
        max_error: f32,
        /// Include oct-encoded vertex normals in quantized-mesh tiles
        #[arg(long, default_value_t = false)]
        normals: bool,
        /// Optional WGS84 clipping bounds "west,south,east,north"
        #[arg(long, value_name = "W,S,E,N")]
        bounds: Option<String>,
        /// Optional base DEM (.tif/.vrt/.sqlite/.pmtiles/.shards.json) to add MNT + MNH = MNS
        #[arg(long)]
        base_dem: Option<PathBuf>,
        /// Number of parallel worker threads (default: auto)
        #[arg(long)]
        workers: Option<usize>,
    },
    /// Show detected host hardware (CPU, RAM, wgpu GPUs, disk, geoids) and GDAL version.
    Info,
}

/// Load effective [`TinConfig`] honoring precedence:
/// `--no-config` -> `--config <path>` -> `./cesium-tiler.toml` -> `./tin.toml` -> defaults.
fn load_effective_config(cli_config: Option<&Path>, no_config: bool) -> Result<TinConfig> {
    if no_config {
        return Ok(TinConfig::default());
    }
    if let Some(p) = cli_config {
        let cfg = TinConfig::load_file(p)?;
        log::info!(
            "Loaded configuration from '{}' (CLI flags override file values)",
            p.display()
        );
        return Ok(cfg);
    }
    let default_path = Path::new("cesium-tiler.toml");
    if default_path.exists() {
        let cfg = TinConfig::load_file(default_path)?;
        log::info!(
            "Auto-loaded configuration from './cesium-tiler.toml' (CLI flags override file values)"
        );
        return Ok(cfg);
    }
    let legacy_path = Path::new("tin.toml");
    if legacy_path.exists() {
        let cfg = TinConfig::load_file(legacy_path)?;
        log::info!(
            "Auto-loaded legacy configuration from './tin.toml' (rename to './cesium-tiler.toml')"
        );
        return Ok(cfg);
    }
    Ok(TinConfig::default())
}

/// Resolve the geoid grid path from `--geoid-grid` CLI flag or `[paths].geoid_grid` config,
/// verifying existence before passing to `cesium-tiler-core`.
fn resolve_geoid_grid(cli: Option<PathBuf>, cfg: Option<&str>) -> Option<PathBuf> {
    if cli.is_some() {
        return cli;
    }
    let p = PathBuf::from(cfg?.trim());
    if p.as_os_str().is_empty() {
        return None;
    }
    if !p.exists() {
        log::warn!(
            "Configured geoid_grid '{}' does not exist; falling back to auto-discovery / built-in model.",
            p.display()
        );
        return None;
    }
    if p.is_dir()
        && std::fs::read_dir(&p)
            .map(|mut d| d.next().is_none())
            .unwrap_or(true)
    {
        log::warn!(
            "Configured geoid_grid directory '{}' is empty; falling back to auto-discovery / built-in model.",
            p.display()
        );
        return None;
    }
    Some(p)
}

/// Apply paired `--<flag>` / `--no-<flag>` boolean overrides over `base` config value.
fn resolve_bool_override(enable: bool, disable: bool, base: bool) -> bool {
    if enable {
        true
    } else if disable {
        false
    } else {
        base
    }
}

/// Determine [`OutputFormat`] (`Sqlite` vs `Dir`) from explicit `--format`, output file
/// extension (`.sqlite`/`.mbtiles`/`.db`), or `[paths].format` config.
fn resolve_output_format(
    cli_format: Option<CliOutputFormat>,
    cfg: &TinConfig,
    output: &Path,
) -> OutputFormat {
    match cli_format {
        Some(CliOutputFormat::Sqlite) => OutputFormat::Sqlite,
        Some(CliOutputFormat::Dir) => OutputFormat::Dir,
        None => {
            let has_sqlite_ext = output
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    e.eq_ignore_ascii_case("sqlite")
                        || e.eq_ignore_ascii_case("mbtiles")
                        || e.eq_ignore_ascii_case("db")
                });
            if has_sqlite_ext || cfg.format.eq_ignore_ascii_case("sqlite") {
                OutputFormat::Sqlite
            } else {
                OutputFormat::Dir
            }
        }
    }
}

/// CLI entry point: parse subcommands, merge `cesium-tiler.toml` with CLI flags, and
/// invoke the requested `cesium-tiler-core` pipeline.
fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();

    match cli.command {
        Commands::Init {
            output,
            profile,
            non_interactive,
        } => {
            let preset = profile.map(|p| match p {
                CliResourceProfile::Workstation => ResourceProfile::Workstation,
                CliResourceProfile::Balanced => ResourceProfile::Balanced,
                CliResourceProfile::Dedicated => ResourceProfile::Dedicated,
            });
            run_init_wizard(&output, preset, non_interactive)?;
        }
        Commands::Merge {
            input,
            output,
            no_overviews,
            min_zoom,
            max_error,
            delete_inputs,
        } => {
            let mut expanded = Vec::new();
            for p in input {
                if p.is_dir() {
                    let mut dir_files: Vec<PathBuf> = std::fs::read_dir(&p)?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|f| {
                            f.is_file()
                                && f.extension().and_then(|s| s.to_str()).is_some_and(|e| {
                                    e.eq_ignore_ascii_case("sqlite")
                                        || e.eq_ignore_ascii_case("mbtiles")
                                })
                        })
                        .collect();
                    dir_files.sort();
                    expanded.extend(dir_files);
                } else {
                    expanded.push(p);
                }
            }
            let stats =
                cesium_tiler_core::merge::merge_pyramids(&cesium_tiler_core::merge::MergeConfig {
                    inputs: expanded,
                    output: output.clone(),
                    build_overviews: !no_overviews,
                    min_zoom,
                    max_error_m: max_error,
                    delete_inputs,
                })?;
            println!(
                "Merged {} {} inputs -> '{}' (tiles: {}, border_merged: {}, overviews: {}, zooms: {}..={}, {:.2}s)",
                stats.inputs_merged,
                stats.kind,
                output.display(),
                stats.tiles_copied,
                stats.border_tiles_merged,
                stats.overviews_built,
                stats.min_zoom,
                stats.max_zoom,
                stats.elapsed_secs
            );
        }
        Commands::BuildMapsforge {
            input,
            output,
            tag_mapping,
            comment,
        } => {
            let stats = cesium_tiler_core::mapsforge::build_mapsforge_map(
                &cesium_tiler_core::mapsforge::MapsforgeConfig {
                    inputs: input,
                    output: output.clone(),
                    tag_mapping,
                    comment,
                    ..Default::default()
                },
            )?;
            println!(
                "Built MapsForge v3 '{}' ({} POIs, {} ways, {} POI tags, {} way tags, {} subfiles, {:.2} MiB, {:.2}s)",
                output.display(),
                stats.pois,
                stats.ways,
                stats.poi_tags,
                stats.way_tags,
                stats.subfiles,
                stats.file_bytes as f64 / (1024.0 * 1024.0),
                stats.elapsed_secs
            );
        }
        Commands::BuildPointcloud {
            input,
            output,
            format,
            source_srs,
            leaf_zoom,
            lod_levels,
            vertical_datum,
            geoid_grid,
            no_gzip,
            compression,
            meshopt,
            no_quantize,
            quantize: _quantize,
            draco_precision_meters,
            discard_classification,
            discard_intensity,
            discard_rgb,
            attributes,
            extra_attributes,
            implicit_tiling,
            workers,
        } => {
            let eff_compression = resolve_mesh_compression(compression, meshopt, no_quantize);
            let output_format = infer_cli_output_format(format, &output);
            let vdatum = match vertical_datum.to_ascii_lowercase().as_str() {
                "preserve" | "raw" => VerticalDatumMode::Preserve,
                _ => VerticalDatumMode::Wgs84,
            };
            let resolved_attrs = if extra_attributes && attributes.is_none() {
                Some("*".to_string())
            } else {
                attributes
            };
            let stats = cesium_tiler_core::pointcloud::build_pointcloud_pyramid(
                &cesium_tiler_core::pointcloud::PointCloudConfig {
                    inputs: input,
                    output: output.clone(),
                    output_format,
                    source_srs,
                    leaf_zoom,
                    lod_levels,
                    vertical_datum: vdatum,
                    geoid_grid,
                    gzip: !no_gzip,
                    compression: eff_compression,
                    draco_precision_meters,
                    discard_classification,
                    discard_intensity,
                    discard_rgb,
                    attributes_spec: resolved_attrs,
                    implicit_tiling,
                    workers,
                    ..Default::default()
                },
            )?;
            println!(
                "Point cloud 3D Tiles 1.1 complete in {:.2}s: {} points from {} file(s) -> {} .glb tiles ({:.2} MiB) -> '{}'",
                stats.elapsed_secs,
                stats.points_total,
                stats.files_processed,
                stats.tiles_written,
                stats.total_bytes as f64 / (1024.0 * 1024.0),
                output.display()
            );
        }
        Commands::BuildSplats {
            input,
            output,
            format,
            origin,
            up_axis,
            source_srs,
            vertical_datum,
            geoid_grid,
            vertical_shift,
            leaf_zoom,
            lod_levels,
            max_splats_per_tile,
            sh_degree,
            refine,
            min_opacity,
            min_importance,
            spz_only,
            implicit_tiling,
            max_tile_span_m,
            no_gzip,
            workers,
        } => {
            let output_format = infer_cli_output_format(format, &output);
            let parsed_origin = if let Some(s) = origin {
                let nums: Vec<f64> = s
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if nums.len() != 3 {
                    return Err(anyhow!(
                        "--origin expects 3 comma-separated floats: lon,lat,alt"
                    ));
                }
                Some([nums[0], nums[1], nums[2]])
            } else {
                None
            };
            let vdatum = match vertical_datum.to_ascii_lowercase().as_str() {
                "preserve" | "raw" => VerticalDatumMode::Preserve,
                _ => VerticalDatumMode::Wgs84,
            };
            let eff_up = match up_axis {
                CliUpAxis::Y => cesium_tiler_core::UpAxis::Y,
                CliUpAxis::Z => cesium_tiler_core::UpAxis::Z,
                CliUpAxis::NegY => cesium_tiler_core::UpAxis::NegY,
            };
            let eff_refine = match refine {
                CliSplatRefine::Replace => cesium_tiler_core::SplatRefineMode::Replace,
                CliSplatRefine::Add => cesium_tiler_core::SplatRefineMode::Add,
            };
            let stats = cesium_tiler_core::splats::build_splats_pyramid(
                &cesium_tiler_core::splats::SplatConfig {
                    inputs: input,
                    output: output.clone(),
                    output_format,
                    origin: parsed_origin,
                    up_axis: eff_up,
                    source_srs,
                    vertical_datum: vdatum,
                    geoid_grid,
                    vertical_shift,
                    leaf_zoom,
                    lod_levels,
                    max_splats_per_tile,
                    sh_degree,
                    refine: eff_refine,
                    min_opacity,
                    min_importance,
                    spz_only,
                    implicit_tiling,
                    max_tile_span_m,
                    gzip: !no_gzip,
                    workers,
                },
            )?;
            println!(
                "Gaussian splatting 3D Tiles 1.1 complete in {:.2}s: {} splats from {} file(s) -> {} .glb tiles (z={}..{}, {:.2} MiB) -> '{}'",
                stats.elapsed_secs,
                stats.splats_total,
                stats.files_processed,
                stats.tiles_written,
                stats.min_zoom,
                stats.max_zoom,
                stats.total_bytes as f64 / (1024.0 * 1024.0),
                output.display()
            );
        }
        Commands::BuildMesh {
            input,
            output,
            format,
            max_tris_per_node,
            max_depth,
            min_node_size,
            compression,
            gzip,
            qem_ratio,
            no_qem,
            atlas,
            atlas_max_size,
            atlas_format,
            atlas_quality,
            ktx2,
            origin,
            up_axis,
            source_srs,
            vertical_datum,
            geoid_grid,
            vertical_shift,
        } => {
            let output_format = infer_cli_output_format(format, &output);
            let mesh = {
                let ext = input
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                match ext.as_str() {
                    "obj" => cesium_tiler_core::mesh::io::parse_obj(&input)
                        .map_err(|e| anyhow!("Failed to parse OBJ: {e}"))?,
                    "glb" | "gltf" => cesium_tiler_core::mesh::gltf_io::parse_gltf(&input)
                        .map_err(|e| anyhow!("Failed to parse glTF: {e}"))?,
                    other => return Err(anyhow!("Unsupported mesh input extension '{}'", other)),
                }
            };
            let parsed_origin = if let Some(s) = origin {
                let nums: Vec<f64> = s
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if nums.len() != 3 {
                    return Err(anyhow!(
                        "--origin expects 3 comma-separated floats: lon,lat,alt"
                    ));
                }
                Some([nums[0], nums[1], nums[2]])
            } else {
                None
            };
            let vdatum = match vertical_datum.to_ascii_lowercase().as_str() {
                "preserve" | "raw" => cesium_tiler_core::VerticalDatumMode::Preserve,
                _ => cesium_tiler_core::VerticalDatumMode::Wgs84,
            };
            let eff_up = match up_axis {
                CliUpAxis::Y => cesium_tiler_core::UpAxis::Y,
                CliUpAxis::Z => cesium_tiler_core::UpAxis::Z,
                CliUpAxis::NegY => cesium_tiler_core::UpAxis::NegY,
            };
            let eff_compression = match compression {
                CliMeshCompression::None => cesium_tiler_core::MeshCompression::None,
                CliMeshCompression::Quantize => cesium_tiler_core::MeshCompression::Quantize,
                CliMeshCompression::Meshopt => cesium_tiler_core::MeshCompression::Meshopt,
                CliMeshCompression::Draco => cesium_tiler_core::MeshCompression::Draco,
            };
            let eff_atlas_format = match atlas_format {
                CliDrapeFormat::Jpeg => cesium_tiler_core::DrapeTextureFormat::Jpeg,
                CliDrapeFormat::Webp => cesium_tiler_core::DrapeTextureFormat::Webp,
                CliDrapeFormat::Ktx2 => cesium_tiler_core::DrapeTextureFormat::Ktx2,
            };
            let cfg = cesium_tiler_core::mesh::MeshBuildConfig {
                mesh,
                output: output.clone(),
                output_format,
                octree: cesium_tiler_core::mesh::OctreeConfig {
                    max_triangles_per_node: max_tris_per_node,
                    max_depth,
                    min_node_size,
                },
                compression: eff_compression,
                gzip,
                qem_ratio: if no_qem { None } else { Some(qem_ratio) },
                atlas,
                atlas_max_size,
                atlas_format: eff_atlas_format,
                atlas_quality,
                ktx2: ktx2.into_options(),
                origin: parsed_origin,
                up_axis: eff_up,
                source_srs,
                vertical_datum: vdatum,
                geoid_grid,
                vertical_shift,
            };
            let stats = cesium_tiler_core::mesh::build_mesh(&cfg)?;
            println!(
                "Mesh 3D Tiles 1.1 complete in {:.2}s: {} leaves, {} nodes (max depth {}), {:.2} MiB -> '{}'",
                stats.elapsed_secs,
                stats.leaves_written,
                stats.node_count,
                stats.max_depth,
                stats.total_bytes as f64 / (1024.0 * 1024.0),
                output.display()
            );
        }
        Commands::RepairRoots { path } => {
            let n = repair_low_zoom_sqlite(&path)?;
            println!(
                "Repaired {n} low-zoom (z <= 5) tiles in '{}' for CesiumJS 3D mode.",
                path.display()
            );
        }
        Commands::Info => {
            let hw = HardwareProfile::detect(Path::new("."));
            hw.print_report();
        }
        Commands::Build3dtiles {
            input,
            output,
            format,
            bbox,
            leaf_zoom,
            lod_levels,
            skirt_depth,
            vertical_datum,
            geoid_grid,
            vertical_shift,
            no_gzip,
            gzip,
            buildings_only,
            include_extra,
            dem,
            drape,
            drape_max_size,
            drape_format,
            drape_quality,
            ktx2,
            compression,
            meshopt,
            no_quantize,
            quantize: _quantize,
            workers,
            min_root_children,
            layer,
            drape_step,
            drape_max_dz,
            drape_curvature,
        } => {
            let eff_compression = resolve_mesh_compression(compression, meshopt, no_quantize);
            let eff_drape_format = match drape_format {
                CliDrapeFormat::Jpeg => cesium_tiler_core::DrapeTextureFormat::Jpeg,
                CliDrapeFormat::Webp => cesium_tiler_core::DrapeTextureFormat::Webp,
                CliDrapeFormat::Ktx2 => cesium_tiler_core::DrapeTextureFormat::Ktx2,
            };
            let file_cfg = load_effective_config(cli.config.as_deref(), cli.no_config)?;
            let parsed_bbox = if let Some(s) = bbox {
                let nums: Vec<f64> = s
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if nums.len() != 4 {
                    return Err(anyhow!(
                        "--bbox expects 4 comma-separated floats: west,south,east,north"
                    ));
                }
                Some(GeoBounds::new(nums[0], nums[1], nums[2], nums[3]))
            } else {
                None
            };
            let resolved_output = resolve_output_path(output, &file_cfg, "tiles3d");
            let output_format = resolve_output_format(format, &file_cfg, &resolved_output);
            let apply_wgs84 = match vertical_datum {
                Some(CliVerticalDatum::Wgs84) => true,
                Some(CliVerticalDatum::Preserve) => false,
                None => !file_cfg
                    .tiles3d_vertical_datum
                    .eq_ignore_ascii_case("preserve"),
            };
            let eff_geoid = resolve_geoid_grid(geoid_grid, file_cfg.geoid_grid.as_deref());
            let eff_gzip = resolve_bool_override(gzip, no_gzip, file_cfg.tiles3d_gzip);
            let eff_buildings_only =
                resolve_bool_override(buildings_only, include_extra, file_cfg.buildings_only);

            let cfg = Tiles3dConfig {
                inputs: input,
                output: resolved_output,
                output_format,
                bbox: parsed_bbox,
                leaf_zoom: leaf_zoom.unwrap_or(file_cfg.leaf_zoom),
                lod_levels: lod_levels.unwrap_or(file_cfg.lod_levels),
                skirt_depth_m: skirt_depth.unwrap_or(file_cfg.skirt_depth),
                apply_wgs84_geoid: apply_wgs84,
                geoid_grid: eff_geoid,
                dem,
                drape_step_m: drape_step,
                drape_max_dz_m: drape_max_dz,
                drape_curvature_m: drape_curvature,
                drape,
                drape_max_size,
                drape_format: eff_drape_format,
                drape_quality,
                ktx2: ktx2.into_options(),
                vertical_shift: vertical_shift.unwrap_or(file_cfg.tiles3d_vertical_shift),
                gzip: eff_gzip,
                compression: eff_compression,
                include_extra: !eff_buildings_only,
                field_map: Default::default(),
                layers: layer,
                workers: workers.or(file_cfg.workers),
                min_root_children,
            };
            let stats = build_3dtiles_pyramid(&cfg)?;
            println!(
                "3D Tiles 1.1 complete in {:.3} s: {} features -> {} tiles ({} tris, {:.1} MiB)",
                stats.elapsed_secs,
                stats.buildings_processed,
                stats.tiles_written,
                stats.total_triangles,
                stats.total_bytes as f64 / (1024.0 * 1024.0)
            );
            if let Some(ref g) = stats.geoid_info {
                println!("  Geoid:  {g}");
            }
            println!(
                "  Bounds: [{:.4}, {:.4}, {:.4}, {:.4}]",
                stats.bounds.west, stats.bounds.south, stats.bounds.east, stats.bounds.north
            );
        }
        Commands::BuildVector {
            input,
            style,
            output,
            format,
            tile_format,
            layer,
            bbox,
            min_zoom,
            max_zoom,
            simplification,
            max_tile_size,
            no_gzip,
            gzip,
            attributes,
            quality,
            workers,
        } => {
            let file_cfg = load_effective_config(cli.config.as_deref(), cli.no_config)?;
            let parsed_bbox = if let Some(s) = bbox {
                let nums: Vec<f64> = s
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if nums.len() != 4 {
                    return Err(anyhow!(
                        "--bbox expects 4 comma-separated floats: west,south,east,north"
                    ));
                }
                Some(GeoBounds::new(nums[0], nums[1], nums[2], nums[3]))
            } else {
                None
            };
            let resolved_output = resolve_output_path(output, &file_cfg, "vector");
            let output_format = resolve_output_format(format, &file_cfg, &resolved_output);
            let eff_gzip = resolve_bool_override(gzip, no_gzip, true);
            let eff_tile_format = match tile_format {
                CliVectorTileFormat::Webp => VectorTileFormat::Webp,
                CliVectorTileFormat::Png => VectorTileFormat::Png,
                CliVectorTileFormat::Mvt => VectorTileFormat::Mvt,
            };
            let cfg = VectorPyramidConfig {
                inputs: input,
                style_path: style,
                output: resolved_output,
                output_format,
                tile_format: eff_tile_format,
                layer_name: layer,
                bbox: parsed_bbox,
                min_zoom: min_zoom.unwrap_or(8),
                max_zoom: max_zoom.unwrap_or(14),
                simplification: simplification.unwrap_or(1.0),
                max_tile_size: max_tile_size.unwrap_or(2_000_000),
                gzip: eff_gzip,
                attributes,
                quality,
                workers: workers.or(file_cfg.workers),
            };
            let stats = build_vector_pyramid(&cfg)?;
            println!(
                "Vector pyramid complete in {:.3} s: {} features from {} file(s) -> {} tiles ({:.1} MiB)",
                stats.elapsed_secs,
                stats.features_processed,
                stats.files_read,
                stats.tiles_written,
                stats.tile_bytes as f64 / (1024.0 * 1024.0)
            );
            println!("  Output: {}", stats.output_path.display());
            println!(
                "  Bounds: [{:.4}, {:.4}, {:.4}, {:.4}]",
                stats.bounds.west, stats.bounds.south, stats.bounds.east, stats.bounds.north
            );
        }
        Commands::BuildImagery {
            input,
            output,
            format,
            tile_format,
            quality,
            scheme,
            source_srs,
            no_auto_vrt,
            auto_vrt,
            min_zoom,
            max_zoom,
            tile_size,
            nodata_black,
            no_nodata_black,
            workers,
            gdal_readers,
            low_priority,
            no_low_priority,
            resume,
            no_resume,
        } => {
            let file_cfg = load_effective_config(cli.config.as_deref(), cli.no_config)?;
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cf_clone = Arc::clone(&cancel_flag);
            let _ = ctrlc::set_handler(move || {
                if !cf_clone.swap(true, Ordering::SeqCst) {
                    eprintln!(
                        "\n[Ctrl-C] Graceful imagery shutdown requested: flushing current block..."
                    );
                }
            });

            let resolved_output = resolve_output_path(output, &file_cfg, "imagery");
            let output_format = resolve_output_format(format, &file_cfg, &resolved_output);
            let eff_auto_vrt = resolve_bool_override(auto_vrt, no_auto_vrt, file_cfg.auto_vrt);
            let eff_nodata_black =
                resolve_bool_override(nodata_black, no_nodata_black, file_cfg.imagery_nodata_black);
            let eff_low_priority =
                resolve_bool_override(low_priority, no_low_priority, file_cfg.low_priority);
            let eff_resume = resolve_bool_override(resume, no_resume, file_cfg.resume);
            let eff_tile_format = match tile_format {
                Some(CliImageryFormat::Webp) => ImageryTileFormat::Webp,
                Some(CliImageryFormat::Jpeg) => ImageryTileFormat::Jpeg,
                Some(CliImageryFormat::Png) => ImageryTileFormat::Png,
                None => match file_cfg.imagery_tile_format.to_ascii_lowercase().as_str() {
                    "jpeg" | "jpg" => ImageryTileFormat::Jpeg,
                    "png" => ImageryTileFormat::Png,
                    _ => ImageryTileFormat::Webp,
                },
            };
            let eff_scheme = match scheme {
                Some(CliImageryScheme::Webmercator) => ImageryScheme::WebMercator,
                Some(CliImageryScheme::Geodetic) => ImageryScheme::Geodetic,
                None => {
                    if file_cfg.imagery_scheme.eq_ignore_ascii_case("geodetic") {
                        ImageryScheme::Geodetic
                    } else {
                        ImageryScheme::WebMercator
                    }
                }
            };
            let eff_max_zoom = match max_zoom {
                Some(0) => None,
                Some(z) => Some(z),
                None => file_cfg.imagery_max_zoom,
            };
            let eff_tile_size = tile_size.unwrap_or(file_cfg.imagery_tile_size);

            let cfg = ImageryConfig {
                inputs: input,
                output: resolved_output,
                output_format,
                tile_format: eff_tile_format,
                quality: quality.unwrap_or(file_cfg.imagery_quality).clamp(1, 100),
                scheme: eff_scheme,
                source_srs,
                auto_vrt: eff_auto_vrt,
                min_zoom: min_zoom.unwrap_or(file_cfg.imagery_min_zoom),
                max_zoom: eff_max_zoom,
                tile_size: if eff_tile_size >= 512 { 512 } else { 256 },
                nodata_rgb: if eff_nodata_black {
                    Some([0, 0, 0])
                } else {
                    None
                },
                workers: workers.or(file_cfg.workers),
                gdal_readers: gdal_readers.or(file_cfg.gdal_readers),
                low_priority: eff_low_priority,
                resume: eff_resume,
                cancel_flag: Some(cancel_flag),
            };

            let stats = build_imagery_pyramid(&cfg)?;
            if stats.interrupted {
                println!(
                    "Imagery pyramid paused cleanly in {:.3} s ({} tiles saved, {:.1} MiB). Re-run with --resume.",
                    stats.elapsed_secs,
                    stats.total_tiles,
                    stats.total_bytes as f64 / (1024.0 * 1024.0)
                );
            } else {
                println!(
                    "Imagery pyramid complete in {:.3} s: {} tiles ({:.1} MiB, {:.0} tiles/s)",
                    stats.elapsed_secs,
                    stats.total_tiles,
                    stats.total_bytes as f64 / (1024.0 * 1024.0),
                    stats.total_tiles as f64 / stats.elapsed_secs.max(1e-6)
                );
            }
            println!(
                "  Format : {} | Scheme: {} | Zooms: {}..={}",
                stats.tile_format.ext(),
                stats.scheme.epsg(),
                stats.min_zoom,
                stats.max_zoom
            );
            println!(
                "  Bounds : [{:.4}, {:.4}, {:.4}, {:.4}]",
                stats.bounds.west, stats.bounds.south, stats.bounds.east, stats.bounds.north
            );
            for lvl in &stats.levels {
                println!(
                    "  z={:2}: {:7} tiles | {:10.1} KiB",
                    lvl.zoom,
                    lvl.tiles_written,
                    lvl.total_bytes as f64 / 1024.0
                );
            }
        }
        Commands::GenerateTestDem {
            output,
            west,
            south,
            east,
            north,
            width,
            height,
        } => {
            let bounds = GeoBounds::new(west, south, east, north);
            create_synthetic_dem_geotiff(&output, bounds, width, height)?;
            println!(
                "Generated synthetic GeoTIFF '{}' ({}x{}, bounds=[{}, {}, {}, {}])",
                output.display(),
                width,
                height,
                west,
                south,
                east,
                north
            );
        }
        Commands::Inspect { path, tile } => {
            let bytes = if let Some(coord_str) = tile {
                let mut parts = coord_str.split('/');
                let z: u8 = parts
                    .next()
                    .ok_or_else(|| anyhow!("Expected --tile z/x/y"))?
                    .parse()?;
                let x: u32 = parts
                    .next()
                    .ok_or_else(|| anyhow!("Expected --tile z/x/y"))?
                    .parse()?;
                let y: u32 = parts
                    .next()
                    .ok_or_else(|| anyhow!("Expected --tile z/x/y"))?
                    .parse()?;
                let reader = SqliteTileReader::open(&path)?;
                reader
                    .get_tile(z, x, y)
                    .ok_or_else(|| anyhow!("Tile {z}/{x}/{y} not found in '{}'", path.display()))?
            } else {
                std::fs::read(&path)?
            };

            let mesh = decode_quantized_mesh(&bytes)?;
            println!("Source: {} ({} bytes)", path.display(), bytes.len());
            println!("  Header center (ECEF):   {:?}", mesh.header.center);
            println!(
                "  Height min / max (m):   {:.2} / {:.2}",
                mesh.header.minimum_height, mesh.header.maximum_height
            );
            println!(
                "  Bounding sphere radius: {:.2} m",
                mesh.header.bounding_sphere_radius
            );
            println!(
                "  Horizon occlusion pt:   {:?}",
                mesh.header.horizon_occlusion_point
            );
            println!("  Vertices:               {}", mesh.u.len());
            println!("  Triangles:              {}", mesh.indices.len() / 3);
            println!(
                "  Edge counts (W/S/E/N):  {}/{}/{}/{}",
                mesh.west_indices.len(),
                mesh.south_indices.len(),
                mesh.east_indices.len(),
                mesh.north_indices.len()
            );
            println!(
                "  Oct-vertex normals:     {}",
                mesh.oct_normals
                    .as_ref()
                    .map(|n| format!("present ({})", n.len()))
                    .unwrap_or_else(|| "none".to_string())
            );
            println!(
                "  Watermask (ext 2):      {}",
                match &mesh.watermask {
                    None => "none".to_string(),
                    Some(WatermaskPayload::Uniform(0)) => "uniform land (1 byte)".to_string(),
                    Some(WatermaskPayload::Uniform(255)) => "uniform water (1 byte)".to_string(),
                    Some(WatermaskPayload::Uniform(v)) => format!("uniform ({v})"),
                    Some(WatermaskPayload::Grid256(_)) => "256x256 coastline mask".to_string(),
                }
            );
            println!(
                "  Metadata (ext 4):       {}",
                match &mesh.metadata_json {
                    None => "none".to_string(),
                    Some(j) => {
                        if j.len() > 140 {
                            format!("present ({} bytes): {}...", j.len(), &j[..140])
                        } else {
                            format!("present ({} bytes): {}", j.len(), j)
                        }
                    }
                }
            );
        }
        Commands::Build {
            input,
            output,
            format,
            terrain_format,
            implicit_tiling,
            source_srs,
            no_auto_vrt,
            auto_vrt,
            min_zoom,
            max_zoom,
            max_error,
            error_mode,
            feature_d2_abs,
            feature_d2_slope,
            adaptive_borders,
            force_borders,
            vertical_datum,
            geoid_grid,
            vertical_shift,
            watermask_below,
            watermask_vector,
            flatten_polygon,
            flatten_zone,
            flatten_blend,
            flatten_datum,
            metadata_availability,
            no_normals,
            normals,
            no_gzip,
            gzip,
            gzip_level,
            batch_size,
            workers,
            gdal_readers,
            low_priority,
            no_low_priority,
            gpu_yield_ms,
            gpu_adapter,
            cpu_only,
            gpu,
            resume,
            no_resume,
        } => {
            let file_cfg = load_effective_config(cli.config.as_deref(), cli.no_config)?;
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cf_clone = Arc::clone(&cancel_flag);
            let _ = ctrlc::set_handler(move || {
                if !cf_clone.swap(true, Ordering::SeqCst) {
                    eprintln!(
                        "\n[Ctrl-C] Graceful shutdown in progress: finishing current super-tile and saving checkpoint..."
                    );
                }
            });

            let resolved_output = resolve_output_path(output, &file_cfg, "terrain");
            let output_format = resolve_output_format(format, &file_cfg, &resolved_output);

            let eff_auto_vrt = resolve_bool_override(auto_vrt, no_auto_vrt, file_cfg.auto_vrt);
            let eff_adaptive_borders =
                resolve_bool_override(adaptive_borders, force_borders, file_cfg.adaptive_borders);
            let eff_normals = resolve_bool_override(normals, no_normals, file_cfg.include_normals);
            let eff_gzip = resolve_bool_override(gzip, no_gzip, file_cfg.gzip);
            let eff_low_priority =
                resolve_bool_override(low_priority, no_low_priority, file_cfg.low_priority);
            let eff_cpu_only = resolve_bool_override(cpu_only, gpu, file_cfg.cpu_only);
            let eff_resume = resolve_bool_override(resume, no_resume, file_cfg.resume);

            let eff_max_zoom = match max_zoom {
                Some(0) => None,
                Some(z) => Some(z),
                None => file_cfg.max_zoom,
            };
            let eff_meta_avail = match metadata_availability {
                Some(0) => None,
                Some(v) => Some(v),
                None => file_cfg.metadata_availability,
            };
            let eff_error_mode = match error_mode {
                Some(CliErrorMode::Max) => ErrorMode::Max,
                Some(CliErrorMode::Strict) => ErrorMode::Strict,
                None => {
                    if file_cfg.error_mode.eq_ignore_ascii_case("strict") {
                        ErrorMode::Strict
                    } else {
                        ErrorMode::Max
                    }
                }
            };
            let eff_vertical_datum = match vertical_datum {
                Some(CliVerticalDatum::Preserve) => VerticalDatumMode::Preserve,
                Some(CliVerticalDatum::Wgs84) => VerticalDatumMode::Wgs84,
                None => {
                    if file_cfg.vertical_datum.eq_ignore_ascii_case("preserve") {
                        VerticalDatumMode::Preserve
                    } else {
                        VerticalDatumMode::Wgs84
                    }
                }
            };
            let eff_geoid = resolve_geoid_grid(geoid_grid, file_cfg.geoid_grid.as_deref());
            let eff_wm_vec =
                watermask_vector.or_else(|| file_cfg.watermask_vector.clone().map(PathBuf::from));
            let eff_flatten_polygon =
                flatten_polygon.or_else(|| file_cfg.flatten_polygon.clone().map(PathBuf::from));
            let eff_flatten_zone = flatten_zone.or_else(|| file_cfg.flatten_zone.clone());
            let eff_flatten_blend = flatten_blend.unwrap_or(file_cfg.flatten_blend).max(0.0);
            let eff_flatten_datum_str = flatten_datum
                .unwrap_or_else(|| file_cfg.flatten_datum.clone())
                .to_ascii_lowercase();
            let eff_flatten_datum = match eff_flatten_datum_str.as_str() {
                "ortho" | "orthometric" | "msl" => FlattenDatum::Ortho,
                _ => FlattenDatum::Wgs84,
            };

            let eff_terrain_format = match terrain_format {
                CliTerrainFormat::QuantizedMesh => {
                    cesium_tiler_core::TerrainTileFormat::QuantizedMesh
                }
                CliTerrainFormat::Tiles3d11 => cesium_tiler_core::TerrainTileFormat::Tiles3d11,
                CliTerrainFormat::TerrainRgb => cesium_tiler_core::TerrainTileFormat::TerrainRgb,
                CliTerrainFormat::Terrarium => cesium_tiler_core::TerrainTileFormat::Terrarium,
            };
            let cfg = PyramidConfig {
                inputs: input,
                auto_vrt: eff_auto_vrt,
                output_dir: resolved_output,
                output_format,
                terrain_format: eff_terrain_format,
                implicit_tiling,
                source_srs,
                min_zoom: min_zoom.unwrap_or(file_cfg.min_zoom),
                max_zoom: eff_max_zoom,
                max_error_base: max_error.unwrap_or(file_cfg.max_error),
                error_mode: eff_error_mode,
                feature_d2_abs: feature_d2_abs.unwrap_or(file_cfg.feature_d2_abs),
                feature_d2_slope: feature_d2_slope.unwrap_or(file_cfg.feature_d2_slope),
                force_borders: !eff_adaptive_borders,
                vertical_datum: eff_vertical_datum,
                geoid_grid: eff_geoid,
                vertical_shift: vertical_shift.unwrap_or(file_cfg.vertical_shift),
                nodata_fill: 0.0,
                include_normals: eff_normals,
                watermask_below: watermask_below.or(file_cfg.watermask_below),
                watermask_vector: eff_wm_vec,
                flatten_polygon: eff_flatten_polygon,
                flatten_zone: eff_flatten_zone,
                flatten_blend_m: eff_flatten_blend,
                flatten_datum: eff_flatten_datum,
                metadata_availability: eff_meta_avail,
                gzip: eff_gzip,
                gzip_level: gzip_level.unwrap_or(file_cfg.gzip_level).clamp(1, 12),
                batch_size: batch_size.unwrap_or(file_cfg.batch_size),
                workers: workers.or(file_cfg.workers),
                gdal_readers: gdal_readers.or(file_cfg.gdal_readers),
                low_priority: eff_low_priority,
                gpu_yield_ms: gpu_yield_ms.unwrap_or(file_cfg.gpu_yield_ms),
                cpu_only: eff_cpu_only,
                gpu_adapter: gpu_adapter.or(file_cfg.gpu_adapter),
                resume: eff_resume,
                cancel_flag: Some(cancel_flag),
            };

            let stats = build_pyramid(&cfg)?;
            let total_tiles: u64 = stats.levels.iter().map(|l| l.tiles_written).sum();
            if stats.interrupted {
                println!(
                    "Build paused cleanly at super-tile {}/{} in {:.3} s ({} tiles saved). Re-run with --resume.",
                    stats.completed_supertiles,
                    stats.total_supertiles,
                    stats.elapsed_secs,
                    total_tiles
                );
            } else {
                println!(
                    "Pyramid complete in {:.3} s ({} tiles, {:.0} tiles/s, FIFO peak={} slots)",
                    stats.elapsed_secs,
                    total_tiles,
                    total_tiles as f64 / stats.elapsed_secs.max(1e-6),
                    stats.peak_fifo_tiles
                );
            }
            println!(
                "  VRT:     {} ({} unique rasters, CRS={:?})",
                stats.vrt.vrt_path.display(),
                stats.vrt.unique_files,
                stats.vrt.srs_groups
            );
            println!("  Backend: {}", stats.backend);
            if let Some(ref g) = stats.geoid_info {
                println!("  Geoid:   {g}");
            }
            if let Some(m) = stats.metadata_availability {
                println!("  Ext 4:   metadataAvailability={m}");
            }
            println!("  Zooms:   {}..={}", stats.min_zoom, stats.max_zoom);
            for lvl in &stats.levels {
                println!(
                    "  z={:2}: {:6} tiles | {:9} verts | {:10} tris | {:9.1} KiB | E={:.2} m",
                    lvl.zoom,
                    lvl.tiles_written,
                    lvl.total_vertices,
                    lvl.total_triangles,
                    lvl.total_bytes as f64 / 1024.0,
                    lvl.error_threshold
                );
            }
        }
        Commands::BuildVoxels {
            input,
            output,
            min_height,
            max_height,
            grid_xy,
            property_name,
            geometric_error,
        } => {
            let stats = cesium_tiler_core::build_voxels_tileset(&cesium_tiler_core::VoxelConfig {
                input,
                output: output.clone(),
                min_height_m: min_height,
                max_height_m: max_height,
                grid_xy,
                property_name,
                geometric_error,
            })?;
            println!(
                "Voxels 3DTILES_content_voxels complete: dims={}x{}x{} ({} voxels, [{:.3}, {:.3}], {} B GLB) -> '{}'",
                stats.dimensions[0],
                stats.dimensions[1],
                stats.dimensions[2],
                stats.voxel_count,
                stats.min_value,
                stats.max_value,
                stats.glb_bytes,
                output.display()
            );
        }
        Commands::BuildTemporal { input, output } => {
            let mut epochs = Vec::with_capacity(input.len());
            for item in input {
                let Some((epoch, path)) = item.split_once('=') else {
                    anyhow::bail!(
                        "Invalid --input '{item}'; expected EPOCH=PATH (e.g. 2024-01-01=./epoch1)"
                    );
                };
                epochs.push(cesium_tiler_core::TemporalEpochInput {
                    epoch: epoch.trim().to_string(),
                    path: PathBuf::from(path.trim()),
                });
            }
            let stats = cesium_tiler_core::build_temporal_tileset(&epochs, &output)?;
            println!(
                "Temporal 3D Tiles 1.1 complete: {} epoch(s) linked -> '{}'",
                stats.epoch_count,
                stats.output_tileset.display()
            );
        }
        Commands::CombineTilesets {
            input,
            output,
            refine,
            copy_assets,
        } => {
            let mut specs = Vec::with_capacity(input.len());
            for (idx, item) in input.iter().enumerate() {
                specs.push(cesium_tiler_core::combine::parse_combine_spec(item, idx)?);
            }
            let ref_mode = match refine {
                CliSplatRefine::Add => cesium_tiler_core::combine::CombineRefine::Add,
                CliSplatRefine::Replace => cesium_tiler_core::combine::CombineRefine::Replace,
            };
            let stats = cesium_tiler_core::combine::combine_tilesets(
                &specs,
                &output,
                ref_mode,
                copy_assets,
            )?;
            println!(
                "Combined 3D Tiles 1.1 complete: {} tileset(s) -> '{}'",
                stats.tileset_count,
                stats.output_tileset.display()
            );
        }
        Commands::ConvertTileset {
            input,
            output,
            max_depth,
            copy_assets,
        } => {
            let stats = cesium_tiler_core::convert_implicit_to_explicit(
                &cesium_tiler_core::ConvertTilesetConfig {
                    input,
                    output,
                    max_depth,
                    copy_assets,
                },
            )?;
            println!(
                "Explicit 3D Tiles 1.1 complete: {} node(s), {} content tile(s) -> '{}'",
                stats.node_count,
                stats.content_tiles,
                stats.output_tileset.display()
            );
        }
        Commands::BuildInstances {
            input,
            output,
            preset,
            leaf_zoom,
            default_alt,
            default_scale,
            dem,
            vertical_datum,
        } => {
            let eff_preset = match preset {
                CliInstancePreset::Tree => cesium_tiler_core::PrototypePreset::Tree,
                CliInstancePreset::Lamp => cesium_tiler_core::PrototypePreset::Lamp,
            };
            let vdatum = match vertical_datum.to_ascii_lowercase().as_str() {
                "preserve" | "raw" => VerticalDatumMode::Preserve,
                _ => VerticalDatumMode::Wgs84,
            };
            let stats =
                cesium_tiler_core::build_instances_tileset(&cesium_tiler_core::InstanceConfig {
                    input,
                    output: output.clone(),
                    preset: eff_preset,
                    leaf_zoom,
                    default_alt_m: default_alt,
                    default_scale,
                    dem,
                    vertical_datum: vdatum,
                })?;
            println!(
                "Instanced 3D Tiles 1.1 complete: {} instances -> {} .glb tiles ({} B) -> '{}'",
                stats.instance_count,
                stats.tiles_written,
                stats.total_glb_bytes,
                output.display()
            );
        }
        Commands::BuildCitygml {
            input,
            output,
            leaf_zoom,
            source_srs,
            vertical_shift,
        } => {
            let stats =
                cesium_tiler_core::build_citygml_tileset(&cesium_tiler_core::CityGmlConfig {
                    input,
                    output: output.clone(),
                    leaf_zoom,
                    source_srs,
                    vertical_shift,
                })?;
            println!(
                "CityGML 3D Tiles 1.1 complete: {} buildings, {} surfaces -> {} .glb tiles ({} B) -> '{}'",
                stats.buildings,
                stats.polygons,
                stats.tiles_written,
                stats.total_glb_bytes,
                output.display()
            );
        }
        Commands::BuildIfc {
            input,
            output,
            origin,
            leaf_zoom,
            vertical_shift,
        } => {
            let nums: Vec<f64> = origin
                .split(',')
                .map(|p| p.trim().parse::<f64>())
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if nums.len() != 3 {
                return Err(anyhow!(
                    "--origin expects 3 comma-separated floats: lon,lat,alt"
                ));
            }
            let stats = cesium_tiler_core::build_ifc_tileset(&cesium_tiler_core::IfcConfig {
                input,
                output: output.clone(),
                origin: [nums[0], nums[1], nums[2]],
                vertical_shift,
                leaf_zoom,
            })?;
            println!(
                "IFC 3D Tiles 1.1 complete: {} BIM elements ({} tris, {} B GLB) -> '{}'",
                stats.elements,
                stats.triangles,
                stats.total_glb_bytes,
                output.display()
            );
        }
        Commands::BuildMnh {
            input,
            output,
            format,
            terrain_format,
            tile_format,
            min_zoom,
            max_zoom,
            layer,
            height_attr,
            nature_attr,
            default_height,
            overview_mode,
            max_error,
            normals,
            bounds,
            base_dem,
            workers,
        } => {
            let bounds_override = if let Some(ref b_str) = bounds {
                let nums: Vec<f64> = b_str
                    .split(',')
                    .map(|p| p.trim().parse::<f64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if nums.len() != 4 {
                    return Err(anyhow!(
                        "--bounds expects 4 comma-separated floats: west,south,east,north"
                    ));
                }
                Some(GeoBounds::new(nums[0], nums[1], nums[2], nums[3]))
            } else {
                None
            };
            let output_format = match format {
                CliOutputFormat::Dir => OutputFormat::Dir,
                CliOutputFormat::Sqlite => OutputFormat::Sqlite,
            };
            let t_format = match terrain_format {
                CliTerrainFormat::QuantizedMesh => {
                    cesium_tiler_core::TerrainTileFormat::QuantizedMesh
                }
                CliTerrainFormat::TerrainRgb => cesium_tiler_core::TerrainTileFormat::TerrainRgb,
                CliTerrainFormat::Terrarium => cesium_tiler_core::TerrainTileFormat::Terrarium,
                CliTerrainFormat::Tiles3d11 => cesium_tiler_core::TerrainTileFormat::Tiles3d11,
            };
            let img_fmt = match tile_format {
                CliImageryFormat::Webp => cesium_tiler_core::ImageryTileFormat::Webp,
                CliImageryFormat::Jpeg => cesium_tiler_core::ImageryTileFormat::Jpeg,
                CliImageryFormat::Png => cesium_tiler_core::ImageryTileFormat::Png,
            };
            let ov_mode = match overview_mode {
                CliMnhOverviewMode::Max => cesium_tiler_core::MnhOverviewMode::Max,
                CliMnhOverviewMode::Mean => cesium_tiler_core::MnhOverviewMode::Mean,
            };
            let stats = cesium_tiler_core::build_mnh_pyramid(&cesium_tiler_core::MnhConfig {
                inputs: input,
                output: output.clone(),
                output_format,
                terrain_format: t_format,
                tile_format: img_fmt,
                min_zoom,
                max_zoom,
                layer_name: layer,
                height_attr,
                nature_attr,
                default_height_m: default_height,
                overview_mode: ov_mode,
                max_error_m: max_error,
                include_normals: normals,
                bounds_override,
                base_dem,
                workers,
                ..Default::default()
            })?;
            println!(
                "MNH pyramid complete in {:.2}s: {} polygons -> {} tiles ({:.2} MiB) -> '{}'",
                stats.elapsed_secs,
                stats.total_polygons,
                stats.total_tiles,
                stats.total_bytes as f64 / (1024.0 * 1024.0),
                output.display()
            );
        }
    }

    Ok(())
}
