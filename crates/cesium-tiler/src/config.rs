//! Industrialized hardware inspection, interactive configuration wizard (`cesium-tiler init`),
//! didactic `cesium-tiler.toml` generator, and zero-dependency TOML loader.
//!
//! Configuration precedence (highest to lowest):
//! 1. Explicit CLI flags for the current invocation
//! 2. Configuration file (`--config <path>`, or auto-discovered `./cesium-tiler.toml`)
//! 3. Built-in defaults

use anyhow::{anyhow, Context, Result};
use cesium_tiler_core::gdal_io::gdal_version_summary;
use cesium_tiler_core::gpu::{list_adapters, AdapterSummary};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Resource allocation preset balancing maximum throughput vs workstation responsiveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceProfile {
    /// Leaves CPU, disk I/O, and GPU headroom so you can comfortably work alongside a build.
    Workstation,
    /// High throughput while keeping 1 CPU thread spare for the OS.
    Balanced,
    /// Maximum hardware saturation (100% CPU, GPU, and I/O) for dedicated/headless servers.
    Dedicated,
    /// User-customized manual allocation.
    Custom,
}

impl ResourceProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Workstation => "workstation",
            Self::Balanced => "balanced",
            Self::Dedicated => "dedicated",
            Self::Custom => "custom",
        }
    }

    pub fn from_str_loose(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "workstation" | "background" | "polite" => Ok(Self::Workstation),
            "balanced" | "normal" => Ok(Self::Balanced),
            "dedicated" | "max" | "full" | "server" => Ok(Self::Dedicated),
            "custom" => Ok(Self::Custom),
            other => Err(anyhow!(
                "Invalid resource profile '{other}' (expected: workstation, balanced, dedicated, custom)"
            )),
        }
    }
}

/// Snapshot of host hardware & geospatial environment discovered at runtime.
#[derive(Debug, Clone)]
pub struct HardwareProfile {
    pub os: String,
    pub arch: String,
    pub cpu_model: String,
    pub logical_cores: usize,
    pub total_ram_gib: Option<f64>,
    pub available_ram_gib: Option<f64>,
    pub adapters: Vec<AdapterSummary>,
    pub gdal_version: String,
    pub disk_path: PathBuf,
    pub disk_free_gib: Option<f64>,
    pub disk_total_gib: Option<f64>,
    pub detected_geoids: Vec<String>,
}

impl HardwareProfile {
    pub fn detect(disk_probe_path: &Path) -> Self {
        let logical_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let cpu_model = detect_cpu_model();
        let (total_ram_gib, available_ram_gib) = detect_ram_gib();
        let adapters = list_adapters();
        let gdal_version = gdal_version_summary();
        let (disk_free_gib, disk_total_gib) = detect_disk_space_gib(disk_probe_path);
        let detected_geoids = detect_local_geoids(Path::new("geoids"));

        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            cpu_model,
            logical_cores,
            total_ram_gib,
            available_ram_gib,
            adapters,
            gdal_version,
            disk_path: disk_probe_path.to_path_buf(),
            disk_free_gib,
            disk_total_gib,
            detected_geoids,
        }
    }

    /// Return the index of the best recommended discrete/integrated GPU adapter, if any.
    pub fn preferred_gpu_index(&self) -> Option<usize> {
        self.adapters
            .iter()
            .position(|a| a.device_type.eq_ignore_ascii_case("DiscreteGpu"))
            .or_else(|| {
                self.adapters
                    .iter()
                    .position(|a| a.device_type.eq_ignore_ascii_case("IntegratedGpu"))
            })
            .or(if self.adapters.is_empty() {
                None
            } else {
                Some(0)
            })
    }

    pub fn print_report(&self) {
        println!("=========================================================================");
        println!("  Hardware & Environment Inspection");
        println!("=========================================================================");
        println!("  Platform     : {} / {}", self.os, self.arch);
        println!(
            "  CPU          : {} ({} logical cores)",
            self.cpu_model, self.logical_cores
        );
        match (self.total_ram_gib, self.available_ram_gib) {
            (Some(tot), Some(avail)) => {
                println!(
                    "  Memory (RAM) : {:.1} GiB total ({:.1} GiB available)",
                    tot, avail
                );
            }
            (Some(tot), None) => println!("  Memory (RAM) : {:.1} GiB total", tot),
            _ => println!("  Memory (RAM) : unknown"),
        }
        println!("  GDAL         : {}", self.gdal_version);
        if self.adapters.is_empty() {
            println!("  GPU adapters : none detected (CPU-only fallback will be used)");
        } else {
            println!("  GPU adapters :");
            for (i, a) in self.adapters.iter().enumerate() {
                let tag = if Some(i) == self.preferred_gpu_index() {
                    " [recommended]"
                } else {
                    ""
                };
                println!(
                    "    [{}] {} ({}, {}){}",
                    i, a.name, a.device_type, a.backend, tag
                );
            }
        }
        match (self.disk_free_gib, self.disk_total_gib) {
            (Some(free), Some(tot)) => println!(
                "  Disk ({}) : {:.1} GiB free / {:.1} GiB total",
                self.disk_path.display(),
                free,
                tot
            ),
            _ => println!("  Disk ({}) : unknown", self.disk_path.display()),
        }
        if self.detected_geoids.is_empty() {
            println!("  Geoid grids  : none in ./geoids/ (built-in offline WGS84 fallback active)");
        } else {
            println!(
                "  Geoid grids  : {} file(s) in ./geoids/: {}",
                self.detected_geoids.len(),
                self.detected_geoids.join(", ")
            );
        }
        println!("=========================================================================");
    }
}

/// Complete persistent configuration stored in `cesium-tiler.toml`.
#[derive(Debug, Clone)]
pub struct TinConfig {
    // [hardware]
    pub profile: ResourceProfile,
    pub cpu_only: bool,
    pub gpu_adapter: Option<String>,
    pub workers: Option<usize>,
    pub gdal_readers: Option<usize>,
    pub batch_size: usize,
    pub low_priority: bool,
    pub gpu_yield_ms: u64,

    // [paths]
    pub output_dir: String,
    pub format: String,
    pub geoid_grid: Option<String>,

    // [terrain]
    pub auto_vrt: bool,
    pub min_zoom: u8,
    pub max_zoom: Option<u8>,
    pub max_error: f32,
    pub error_mode: String,
    pub feature_d2_abs: f32,
    pub feature_d2_slope: f32,
    pub adaptive_borders: bool,
    pub vertical_datum: String,
    pub vertical_shift: f64,
    pub include_normals: bool,
    pub watermask_below: Option<f32>,
    pub watermask_vector: Option<String>,
    pub metadata_availability: Option<u8>,
    pub gzip: bool,
    pub gzip_level: i32,
    pub resume: bool,

    // [tiles3d]
    pub leaf_zoom: u8,
    pub lod_levels: u8,
    pub skirt_depth: f64,
    pub tiles3d_vertical_datum: String,
    pub tiles3d_vertical_shift: f64,
    pub tiles3d_gzip: bool,
    pub buildings_only: bool,

    // [imagery]
    pub imagery_tile_format: String,
    pub imagery_quality: u8,
    pub imagery_scheme: String,
    pub imagery_min_zoom: u8,
    pub imagery_max_zoom: Option<u8>,
    pub imagery_tile_size: u32,
    pub imagery_nodata_black: bool,

    // [server]
    pub host: String,
    pub port: u16,
    pub imagery: Option<String>,
    pub wms_url: Option<String>,
    pub wms_layer: Option<String>,
}

impl Default for TinConfig {
    fn default() -> Self {
        Self {
            profile: ResourceProfile::Workstation,
            cpu_only: false,
            gpu_adapter: None,
            workers: None,
            gdal_readers: None,
            batch_size: 256,
            low_priority: false,
            gpu_yield_ms: 0,

            output_dir: "./output".to_string(),
            format: "sqlite".to_string(),
            geoid_grid: None,

            auto_vrt: true,
            min_zoom: 0,
            max_zoom: None,
            max_error: 1.0,
            error_mode: "max".to_string(),
            feature_d2_abs: 0.0,
            feature_d2_slope: 0.0,
            adaptive_borders: true,
            vertical_datum: "wgs84".to_string(),
            vertical_shift: 0.0,
            include_normals: true,
            watermask_below: None,
            watermask_vector: None,
            metadata_availability: None,
            gzip: true,
            gzip_level: 6,
            resume: false,

            leaf_zoom: 14,
            lod_levels: 3,
            skirt_depth: 2.5,
            tiles3d_vertical_datum: "wgs84".to_string(),
            tiles3d_vertical_shift: 0.0,
            tiles3d_gzip: true,
            buildings_only: false,

            imagery_tile_format: "webp".to_string(),
            imagery_quality: 82,
            imagery_scheme: "webmercator".to_string(),
            imagery_min_zoom: 0,
            imagery_max_zoom: None,
            imagery_tile_size: 256,
            imagery_nodata_black: false,

            host: "127.0.0.1".to_string(),
            port: 8080,
            imagery: None,
            wms_url: None,
            wms_layer: None,
        }
    }
}

impl TinConfig {
    /// Apply a hardware resource preset sized to the detected host machine.
    pub fn apply_profile(&mut self, profile: ResourceProfile, hw: &HardwareProfile) {
        self.profile = profile;
        let cores = hw.logical_cores.max(1);
        match profile {
            ResourceProfile::Workstation => {
                self.workers = Some(cores.saturating_sub(2).max(1));
                self.gdal_readers = Some((cores / 4).clamp(1, 4));
                self.batch_size = 256;
                self.low_priority = true;
                self.gpu_yield_ms = 2;
            }
            ResourceProfile::Balanced => {
                self.workers = Some(cores.saturating_sub(1).max(1));
                self.gdal_readers = Some((cores / 2).clamp(1, 4));
                self.batch_size = 256;
                self.low_priority = false;
                self.gpu_yield_ms = 0;
            }
            ResourceProfile::Dedicated => {
                self.workers = Some(cores);
                self.gdal_readers = Some((cores / 2).clamp(2, 8));
                self.batch_size = 256;
                self.low_priority = false;
                self.gpu_yield_ms = 0;
            }
            ResourceProfile::Custom => {}
        }
    }

    /// Build a sensible default configuration tailored to the current host hardware.
    pub fn recommended_for_host(hw: &HardwareProfile, profile: ResourceProfile) -> Self {
        let mut cfg = Self {
            metadata_availability: Some(10),
            ..Self::default()
        };
        cfg.apply_profile(profile, hw);
        if let Some(idx) = hw.preferred_gpu_index() {
            cfg.cpu_only = false;
            cfg.gpu_adapter = Some(hw.adapters[idx].name.clone());
        } else {
            cfg.cpu_only = true;
            cfg.gpu_adapter = None;
        }
        if !hw.detected_geoids.is_empty() {
            cfg.geoid_grid = Some("./geoids".to_string());
        }
        cfg
    }

    /// Load a `cesium-tiler.toml` file from disk, overlaying parsed keys on top of `TinConfig::default()`.
    pub fn load_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read configuration file '{}'", path.display()))?;
        Self::parse_toml(&content)
            .with_context(|| format!("Failed to parse configuration file '{}'", path.display()))
    }

    /// Parse our structured TOML subset (sections + key/value pairs + `#` comments).
    pub fn parse_toml(input: &str) -> Result<Self> {
        let mut cfg = Self::default();
        let mut section = String::new();
        let mut seen: HashMap<String, String> = HashMap::new();

        for (line_no, raw_line) in input.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(anyhow!("Line {}: expected 'key = value'", line_no + 1));
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            let full_key = if section.is_empty() {
                key.clone()
            } else {
                format!("{section}.{key}")
            };
            seen.insert(full_key.clone(), val.to_string());

            match full_key.as_str() {
                // [hardware]
                "hardware.profile" => {
                    cfg.profile = ResourceProfile::from_str_loose(&parse_toml_string(val)?)?;
                }
                "hardware.cpu_only" => cfg.cpu_only = parse_toml_bool(val)?,
                "hardware.gpu_adapter" => cfg.gpu_adapter = parse_toml_opt_string(val)?,
                "hardware.workers" => cfg.workers = parse_toml_opt_usize(val)?,
                "hardware.gdal_readers" => cfg.gdal_readers = parse_toml_opt_usize(val)?,
                "hardware.batch_size" => cfg.batch_size = parse_toml_usize(val)?,
                "hardware.low_priority" => cfg.low_priority = parse_toml_bool(val)?,
                "hardware.gpu_yield_ms" => cfg.gpu_yield_ms = parse_toml_u64(val)?,

                // [paths]
                "paths.output_dir" => cfg.output_dir = parse_toml_string(val)?,
                "paths.format" => {
                    let f = parse_toml_string(val)?.to_ascii_lowercase();
                    if f != "sqlite" && f != "dir" {
                        return Err(anyhow!(
                            "Line {}: paths.format must be 'sqlite' or 'dir'",
                            line_no + 1
                        ));
                    }
                    cfg.format = f;
                }
                "paths.geoid_grid" => cfg.geoid_grid = parse_toml_opt_string(val)?,

                // [terrain]
                "terrain.auto_vrt" => cfg.auto_vrt = parse_toml_bool(val)?,
                "terrain.min_zoom" => cfg.min_zoom = parse_toml_u8(val)?,
                "terrain.max_zoom" => cfg.max_zoom = parse_toml_opt_u8(val)?,
                "terrain.max_error" => cfg.max_error = parse_toml_f32(val)?,
                "terrain.error_mode" => {
                    let m = parse_toml_string(val)?.to_ascii_lowercase();
                    if m != "max" && m != "strict" {
                        return Err(anyhow!(
                            "Line {}: terrain.error_mode must be 'max' or 'strict'",
                            line_no + 1
                        ));
                    }
                    cfg.error_mode = m;
                }
                "terrain.feature_d2_abs" => cfg.feature_d2_abs = parse_toml_f32(val)?,
                "terrain.feature_d2_slope" => cfg.feature_d2_slope = parse_toml_f32(val)?,
                "terrain.adaptive_borders" => cfg.adaptive_borders = parse_toml_bool(val)?,
                "terrain.vertical_datum" => {
                    let d = parse_toml_string(val)?.to_ascii_lowercase();
                    if d != "wgs84" && d != "preserve" {
                        return Err(anyhow!(
                            "Line {}: terrain.vertical_datum must be 'wgs84' or 'preserve'",
                            line_no + 1
                        ));
                    }
                    cfg.vertical_datum = d;
                }
                "terrain.vertical_shift" => cfg.vertical_shift = parse_toml_f64(val)?,
                "terrain.include_normals" => cfg.include_normals = parse_toml_bool(val)?,
                "terrain.watermask_below" => cfg.watermask_below = parse_toml_opt_f32(val)?,
                "terrain.watermask_vector" => cfg.watermask_vector = parse_toml_opt_string(val)?,
                "terrain.metadata_availability" => {
                    cfg.metadata_availability = parse_toml_opt_u8(val)?;
                }
                "terrain.gzip" => cfg.gzip = parse_toml_bool(val)?,
                "terrain.gzip_level" => {
                    let lvl = val
                        .trim()
                        .parse::<i32>()
                        .map_err(|e| anyhow!("Invalid gzip_level '{val}': {e}"))?;
                    cfg.gzip_level = lvl.clamp(1, 12);
                }
                "terrain.resume" => cfg.resume = parse_toml_bool(val)?,

                // [tiles3d]
                "tiles3d.leaf_zoom" => cfg.leaf_zoom = parse_toml_u8(val)?,
                "tiles3d.lod_levels" => cfg.lod_levels = parse_toml_u8(val)?,
                "tiles3d.skirt_depth" => cfg.skirt_depth = parse_toml_f64(val)?,
                "tiles3d.vertical_datum" => {
                    let d = parse_toml_string(val)?.to_ascii_lowercase();
                    if d != "wgs84" && d != "preserve" {
                        return Err(anyhow!(
                            "Line {}: tiles3d.vertical_datum must be 'wgs84' or 'preserve'",
                            line_no + 1
                        ));
                    }
                    cfg.tiles3d_vertical_datum = d;
                }
                "tiles3d.vertical_shift" => cfg.tiles3d_vertical_shift = parse_toml_f64(val)?,
                "tiles3d.gzip" => cfg.tiles3d_gzip = parse_toml_bool(val)?,
                "tiles3d.buildings_only" => cfg.buildings_only = parse_toml_bool(val)?,

                // [imagery]
                "imagery.tile_format" => {
                    let f = parse_toml_string(val)?.to_ascii_lowercase();
                    if !matches!(f.as_str(), "webp" | "jpeg" | "jpg" | "png") {
                        return Err(anyhow!(
                            "Line {}: imagery.tile_format must be 'webp', 'jpeg', or 'png'",
                            line_no + 1
                        ));
                    }
                    cfg.imagery_tile_format = if f == "jpg" { "jpeg".to_string() } else { f };
                }
                "imagery.quality" => cfg.imagery_quality = parse_toml_u8(val)?.clamp(1, 100),
                "imagery.scheme" => {
                    let s = parse_toml_string(val)?.to_ascii_lowercase();
                    if !matches!(
                        s.as_str(),
                        "webmercator" | "mercator" | "epsg:3857" | "geodetic" | "epsg:4326"
                    ) {
                        return Err(anyhow!(
                            "Line {}: imagery.scheme must be 'webmercator' or 'geodetic'",
                            line_no + 1
                        ));
                    }
                    cfg.imagery_scheme = if s.starts_with("geo") || s == "epsg:4326" {
                        "geodetic".to_string()
                    } else {
                        "webmercator".to_string()
                    };
                }
                "imagery.min_zoom" => cfg.imagery_min_zoom = parse_toml_u8(val)?,
                "imagery.max_zoom" => cfg.imagery_max_zoom = parse_toml_opt_u8(val)?,
                "imagery.tile_size" => {
                    let ts = parse_toml_usize(val)? as u32;
                    cfg.imagery_tile_size = if ts >= 512 { 512 } else { 256 };
                }
                "imagery.nodata_black" => cfg.imagery_nodata_black = parse_toml_bool(val)?,

                // [server]
                "server.host" => cfg.host = parse_toml_string(val)?,
                "server.port" => cfg.port = parse_toml_u16(val)?,
                "server.imagery" => cfg.imagery = parse_toml_opt_string(val)?,
                "server.wms_url" => cfg.wms_url = parse_toml_opt_string(val)?,
                "server.wms_layer" => cfg.wms_layer = parse_toml_opt_string(val)?,

                other => {
                    log::warn!(
                        "Line {}: ignoring unknown configuration key '{}'",
                        line_no + 1,
                        other
                    );
                }
            }
        }

        let _ = seen;
        Ok(cfg)
    }

    /// Render a thoroughly documented, didactic `cesium-tiler.toml` embedding host hardware findings
    /// and exact CLI override flags for every single parameter.
    pub fn render_didactic_toml(&self, hw: &HardwareProfile) -> String {
        let mut out = String::with_capacity(8192);

        let ram_desc = match (hw.total_ram_gib, hw.available_ram_gib) {
            (Some(t), Some(a)) => format!("{t:.1} GiB total ({a:.1} GiB available at generation)"),
            (Some(t), None) => format!("{t:.1} GiB total"),
            _ => "unknown".to_string(),
        };
        let disk_desc = match (hw.disk_free_gib, hw.disk_total_gib) {
            (Some(f), Some(t)) => format!(
                "{f:.1} GiB free / {t:.1} GiB total on {}",
                hw.disk_path.display()
            ),
            _ => format!("unknown on {}", hw.disk_path.display()),
        };

        out.push_str(
            "# =============================================================================\n",
        );
        out.push_str("#  cesium-tiler configuration file (cesium-tiler.toml)\n");
        out.push_str(
            "#  Generated automatically by `cesium-tiler init` after host hardware inspection.\n",
        );
        out.push_str(
            "# =============================================================================\n",
        );
        out.push_str("#\n");
        out.push_str("# HOW PRECEDENCE WORKS:\n");
        out.push_str(
            "#   1. Any CLI flag passed to a command overrides the matching setting below\n",
        );
        out.push_str("#      for that single invocation only.\n");
        out.push_str("#   2. `cesium-tiler` automatically loads `./cesium-tiler.toml` from the current directory,\n");
        out.push_str("#      or you can pass `--config /path/to/custom.toml`.\n");
        out.push_str(
            "#   3. Setting an optional string/numeric key to \"\" (or 0 where noted) leaves\n",
        );
        out.push_str("#      that setting unset / automatic.\n");
        out.push_str("#\n");
        out.push_str("# HOST HARDWARE DETECTED AT GENERATION TIME:\n");
        out.push_str(&format!("#   Platform : {} / {}\n", hw.os, hw.arch));
        out.push_str(&format!(
            "#   CPU      : {} ({} logical cores)\n",
            hw.cpu_model, hw.logical_cores
        ));
        out.push_str(&format!("#   RAM      : {ram_desc}\n"));
        out.push_str(&format!("#   GDAL     : {}\n", hw.gdal_version));
        out.push_str(&format!("#   Disk     : {disk_desc}\n"));
        if hw.adapters.is_empty() {
            out.push_str("#   GPUs     : none detected (CPU-only mode)\n");
        } else {
            out.push_str("#   GPUs     :\n");
            for (i, a) in hw.adapters.iter().enumerate() {
                out.push_str(&format!(
                    "#     [{i}] \"{}\" ({}, {})\n",
                    a.name, a.device_type, a.backend
                ));
            }
        }
        if hw.detected_geoids.is_empty() {
            out.push_str(
                "#   Geoids   : none found in ./geoids/ (built-in offline WGS84 fallback)\n",
            );
        } else {
            out.push_str(&format!(
                "#   Geoids   : {} in ./geoids/ ({})\n",
                hw.detected_geoids.len(),
                hw.detected_geoids.join(", ")
            ));
        }
        out.push_str(
            "# =============================================================================\n\n",
        );

        // --- [hardware] ---
        out.push_str("[hardware]\n\n");

        out.push_str("# Resource allocation preset recorded by the wizard.\n");
        out.push_str(
            "#   \"workstation\" : leaves CPU, GPU, and disk I/O headroom for desktop work.\n",
        );
        out.push_str(
            "#   \"balanced\"    : near-full speed while keeping 1 CPU core free for the OS.\n",
        );
        out.push_str(
            "#   \"dedicated\"   : consumes 100% of CPU/GPU/I/O for headless/overnight servers.\n",
        );
        out.push_str("#   \"custom\"      : manually tuned parameters below.\n");
        out.push_str(
            "# Re-run `cesium-tiler init --profile <name>` to regenerate for another preset.\n",
        );
        out.push_str(&format!("profile = \"{}\"\n\n", self.profile.as_str()));

        out.push_str("# Run the RTIN tessellation and pyramid reduction on CPU instead of GPU.\n");
        out.push_str(
            "#   false (recommended when a Vulkan/Metal/DX12 GPU is present): ~10x faster.\n",
        );
        out.push_str(
            "#   true  : bit-exact CPU reference path (useful on headless servers without GPU).\n",
        );
        out.push_str("# CLI override: --cpu-only   (or --gpu to force GPU if true here)\n");
        out.push_str(&format!("cpu_only = {}\n\n", self.cpu_only));

        out.push_str("# Substring selecting a specific wgpu GPU adapter (case-insensitive).\n");
        out.push_str("# Leave \"\" to let wgpu auto-select the highest-performance GPU.\n");
        if hw.adapters.is_empty() {
            out.push_str("# Host choices: none detected on this machine.\n");
        } else {
            out.push_str("# Host choices detected on this machine:\n");
            for (i, a) in hw.adapters.iter().enumerate() {
                out.push_str(&format!(
                    "#   [{i}] gpu_adapter = \"{}\"   ({}, {})\n",
                    escape_toml(&a.name),
                    a.device_type,
                    a.backend
                ));
            }
        }
        out.push_str("# CLI override: --gpu-adapter \"<NAME_SUBSTRING>\"\n");
        out.push_str(&format!(
            "gpu_adapter = \"{}\"\n\n",
            escape_toml(self.gpu_adapter.as_deref().unwrap_or(""))
        ));

        let rec_ws = hw.logical_cores.saturating_sub(2).max(1);
        let rec_bal = hw.logical_cores.saturating_sub(1).max(1);
        out.push_str("# Number of parallel CPU worker threads for tile encoding, gzip, 3D Tiles, and export.\n");
        out.push_str("# Set to 0 for automatic selection (logical_cores - 2).\n");
        out.push_str(&format!(
            "# Host capacity: {} logical cores -> workstation: {}, balanced: {}, dedicated: {}\n",
            hw.logical_cores, rec_ws, rec_bal, hw.logical_cores
        ));
        out.push_str("# CLI override: --workers <N>\n");
        out.push_str(&format!("workers = {}\n\n", self.workers.unwrap_or(0)));

        let r_ws = (hw.logical_cores / 4).clamp(1, 4);
        let r_ded = (hw.logical_cores / 2).clamp(2, 8);
        out.push_str("# Number of parallel GDAL super-tile raster reader threads.\n");
        out.push_str("# More readers improve NVMe throughput on multi-file VRTs; too many increase RAM usage.\n");
        out.push_str(&format!(
            "# Host suggestion ({} cores): workstation: {}, dedicated: {} (0 = automatic)\n",
            hw.logical_cores, r_ws, r_ded
        ));
        out.push_str("# CLI override: --gdal-readers <N>\n");
        out.push_str(&format!(
            "gdal_readers = {}\n\n",
            self.gdal_readers.unwrap_or(0)
        ));

        out.push_str("# Tiles per GPU super-tile batch (must be a power-of-4 square: 64 = 8x8, 256 = 16x16).\n");
        out.push_str(
            "#   256 (recommended, ~154 MiB VRAM): best GPU occupancy and fewest GDAL I/O calls.\n",
        );
        out.push_str(
            "#   64  (~40 MiB VRAM): lower memory footprint for low-VRAM GPUs or small datasets.\n",
        );
        out.push_str("# CLI override: --batch-size <64|256>\n");
        out.push_str(&format!("batch_size = {}\n\n", self.batch_size));

        out.push_str("# Lower OS CPU scheduling priority (nice +15) and Linux disk I/O priority (ionice idle).\n");
        out.push_str("#   true  : keeps desktop/IDE/browser completely responsive during multi-hour builds.\n");
        out.push_str(
            "#   false : normal OS priority for maximum throughput on dedicated machines.\n",
        );
        out.push_str("# CLI override: --low-priority   (or --no-low-priority)\n");
        out.push_str(&format!("low_priority = {}\n\n", self.low_priority));

        out.push_str(
            "# Pause in milliseconds inserted between GPU super-tiles to reduce laptop fan noise\n",
        );
        out.push_str(
            "# and prevent desktop compositor stutter while working alongside a GPU build.\n",
        );
        out.push_str("#   0 : maximum GPU throughput   |   2..10 : quieter laptop / smoother UI\n");
        out.push_str("# CLI override: --gpu-yield-ms <MS>\n");
        out.push_str(&format!("gpu_yield_ms = {}\n\n", self.gpu_yield_ms));

        // --- [paths] ---
        out.push_str("[paths]\n\n");

        out.push_str("# Default output directory used when `-o / --output` is omitted or given as a bare filename.\n");
        out.push_str(&format!("# Host disk status: {disk_desc}\n"));
        out.push_str("# CLI override: -o / --output <PATH>\n");
        out.push_str(&format!(
            "output_dir = \"{}\"\n\n",
            escape_toml(&self.output_dir)
        ));

        out.push_str("# Default storage container format for `build` and `build-3dtiles`.\n");
        out.push_str("#   \"sqlite\" (recommended): single ACID file (16 KiB pages, WAL, instant --resume,\n");
        out.push_str("#            zero inode exhaustion, directly servable by `cesium-viewer` or unpacked via `cesium-export`).\n");
        out.push_str(
            "#   \"dir\"    : static filesystem tree ({z}/{x}/{y}.terrain + layer.json).\n",
        );
        out.push_str("# CLI override: --format <sqlite|dir>\n");
        out.push_str(&format!("format = \"{}\"\n\n", escape_toml(&self.format)));

        out.push_str("# Path to an external GDAL geoid undulation grid file or directory (e.g. \"./geoids\").\n");
        out.push_str("# Note: Geoid grids (RAF20, RAC23, EGM2008, etc.) are official external PROJ/national\n");
        out.push_str("# rasters — they are NOT generated by cesium-tiler. Leave \"\" for automatic discovery of\n");
        out.push_str(
            "# ./geoids/ and system PROJ paths, falling back to the built-in offline model.\n",
        );
        if hw.detected_geoids.is_empty() {
            out.push_str("# Host status: no files currently in ./geoids/ (built-in offline model will be used).\n");
        } else {
            out.push_str(&format!(
                "# Host status: found {} grid(s) in ./geoids/: {}\n",
                hw.detected_geoids.len(),
                hw.detected_geoids.join(", ")
            ));
        }
        out.push_str("# CLI override: --geoid-grid <FILE_OR_DIR>\n");
        out.push_str(&format!(
            "geoid_grid = \"{}\"\n\n",
            escape_toml(self.geoid_grid.as_deref().unwrap_or(""))
        ));

        // --- [terrain] ---
        out.push_str("[terrain]\n\n");

        out.push_str("# Automatically build a unified multi-resolution GDAL VRT from all input files/folders.\n");
        out.push_str(
            "# Within each CRS, coarser layers are placed first so finer DEMs (e.g. 1 m) cleanly\n",
        );
        out.push_str(
            "# overlay coarser fallbacks (e.g. 25 m). Set false only for a single pre-built VRT.\n",
        );
        out.push_str("# CLI override: --no-auto-vrt   (or --auto-vrt)\n");
        out.push_str(&format!("auto_vrt = {}\n\n", self.auto_vrt));

        out.push_str("# Minimum TMS zoom level generated (0 = full WGS84 globe root tiles, required by CesiumJS).\n");
        out.push_str("# CLI override: --min-zoom <Z>\n");
        out.push_str(&format!("min_zoom = {}\n\n", self.min_zoom));

        out.push_str("# Maximum TMS zoom level (0 = automatic from source DEM resolution).\n");
        out.push_str("# Implications: each +1 zoom level multiplies tile count, disk size, and build time by ~4x!\n");
        out.push_str(
            "#   z=14 (~14 m/sample): ideal for 25 m DEMs   |   z=16 (~3.4 m): 5 m DEMs\n",
        );
        out.push_str("#   z=17 (~1.7 m/sample): compact 1 m builds   |   z=18 (~0.85 m): full 1 m LiDAR detail\n");
        out.push_str("# CLI override: --max-zoom <Z>\n");
        out.push_str(&format!("max_zoom = {}\n\n", self.max_zoom.unwrap_or(0)));

        out.push_str("# Maximum vertical geometric error in meters at z_max (doubles at each coarser zoom level).\n");
        out.push_str("# Implications: smaller values preserve finer relief at the cost of more triangles & bytes.\n");
        out.push_str(
            "#   0.5 m : ultra-crisp alpine / engineering   |   1.0 m : balanced national 1 m\n",
        );
        out.push_str("#   1.5..2.0 m : compact storage on large territories\n");
        out.push_str("# CLI override: --max-error <METERS>\n");
        out.push_str(&format!("max_error = {:.2}\n\n", self.max_error));

        out.push_str("# RTIN error propagation rule across the binary triangle tree.\n");
        out.push_str("#   \"max\"    (Martini, recommended): fast, compact meshes with tight practical error.\n");
        out.push_str("#   \"strict\" (Evans additive bound): mathematically guaranteed upper error bound (denser).\n");
        out.push_str("# CLI override: --error-mode <max|strict>\n");
        out.push_str(&format!(
            "error_mode = \"{}\"\n\n",
            escape_toml(&self.error_mode)
        ));

        out.push_str("# Optional 2nd-order absolute vertical breakline filter in meters (0.0 disables, recommended).\n");
        out.push_str("# When > 0, sharp ridges/cliffs exceeding this curvature are forced into the mesh even\n");
        out.push_str("# if below max_error. WARNING: small non-zero values increase triangle count and disk size.\n");
        out.push_str("# CLI override: --feature-d2-abs <METERS>\n");
        out.push_str(&format!("feature_d2_abs = {:.2}\n\n", self.feature_d2_abs));

        out.push_str(
            "# Optional 2nd-order slope breakline filter in m/m (0.0 disables, recommended).\n",
        );
        out.push_str("# Guarded by 0.5 * max_error so sub-tolerance micro-noise never bloats high-zoom tiles.\n");
        out.push_str("# CLI override: --feature-d2-slope <M_PER_M>\n");
        out.push_str(&format!(
            "feature_d2_slope = {:.2}\n\n",
            self.feature_d2_slope
        ));

        out.push_str("# Use 1D adaptive RTIN borders instead of forcing all 256 perimeter vertices per tile.\n");
        out.push_str("#   true  (recommended): 3x-5x smaller tiles on flat/rolling terrain, crack-free across\n");
        out.push_str("#         same-zoom neighbors (z <= 5 always keeps curved borders for the 3D globe).\n");
        out.push_str(
            "#   false : forces all 256 border vertices on every tile (heavier archives).\n",
        );
        out.push_str("# CLI override: --adaptive-borders   (or --force-borders)\n");
        out.push_str(&format!("adaptive_borders = {}\n\n", self.adaptive_borders));

        out.push_str("# Vertical datum conversion applied to DEM elevations.\n");
        out.push_str("#   \"wgs84\"    (recommended for CesiumJS): converts orthometric MSL heights to WGS84\n");
        out.push_str(
            "#              ellipsoidal heights using geoid grids (h_WGS84 = H_ortho + N).\n",
        );
        out.push_str("#   \"preserve\" : keeps raw input elevation values untouched.\n");
        out.push_str("# CLI override: --vertical-datum <wgs84|preserve>\n");
        out.push_str(&format!(
            "vertical_datum = \"{}\"\n\n",
            escape_toml(&self.vertical_datum)
        ));

        out.push_str(
            "# Constant vertical offset in meters added to every vertex height (default: 0.0).\n",
        );
        out.push_str("# CLI override: --vertical-shift <METERS>\n");
        out.push_str(&format!("vertical_shift = {:.3}\n\n", self.vertical_shift));

        out.push_str("# Embed Cesium Extension 1 (oct-encoded vertex normals) for realistic terrain lighting.\n");
        out.push_str("#   true  (recommended): crisp dynamic hillshading (~+15% tile size).\n");
        out.push_str("#   false : smaller archives when lighting is disabled in the client.\n");
        out.push_str("# CLI override: --no-normals   (or --normals)\n");
        out.push_str(&format!("include_normals = {}\n\n", self.include_normals));

        out.push_str("# Optional elevation threshold (orthometric meters) for coastal watermask (Extension 2).\n");
        out.push_str("# Leave \"\" to disable elevation-based coastal watermask (e.g. \"0.5\" marks heights <= 0.5 m).\n");
        out.push_str("# CLI override: --watermask-below <METERS>\n");
        match self.watermask_below {
            Some(v) => out.push_str(&format!("watermask_below = {v:.2}\n\n")),
            None => out.push_str("watermask_below = \"\"\n\n"),
        }

        out.push_str(
            "# Optional OGR vector water polygon layer (.parquet, .fgb, .gpkg, .shp, .geojson)\n",
        );
        out.push_str("# burned into Cesium Extension 2 watermask for inland lakes & rivers (\"\" disables).\n");
        out.push_str("# CLI override: --watermask-vector <PATH>\n");
        out.push_str(&format!(
            "watermask_vector = \"{}\"\n\n",
            escape_toml(self.watermask_vector.as_deref().unwrap_or(""))
        ));

        out.push_str("# Cesium Extension 4 subtree metadata cadence (0 disables).\n");
        out.push_str("#   10 (recommended for national/large pyramids): embeds subtree availability every 10\n");
        out.push_str(
            "#      zoom levels so layer.json stays < 2 KiB instead of tens of megabytes.\n",
        );
        out.push_str("# CLI override: --metadata-availability <N>\n");
        out.push_str(&format!(
            "metadata_availability = {}\n\n",
            self.metadata_availability.unwrap_or(0)
        ));

        out.push_str("# Gzip-compress encoded .terrain tiles (recommended: ~3x smaller, required by CesiumJS).\n");
        out.push_str("# CLI override: --no-gzip   (or --gzip)\n");
        out.push_str(&format!("gzip = {}\n\n", self.gzip));

        out.push_str(
            "# Gzip compression level (1..=12 with libdeflate, 1..=9 with flate2 fallback).\n",
        );
        out.push_str("#   6 (default): fast balanced compression   |   9..12 : ~5-8% smaller archives on multi-core CPUs\n");
        out.push_str("# CLI override: --gzip-level <1..12>\n");
        out.push_str(&format!("gzip_level = {}\n\n", self.gzip_level));

        out.push_str(
            "# Automatically resume from `.tin_checkpoint.bin` when an interrupted build exists.\n",
        );
        out.push_str("# CLI override: --resume   (or --no-resume)\n");
        out.push_str(&format!("resume = {}\n\n", self.resume));

        // --- [tiles3d] ---
        out.push_str("[tiles3d]\n\n");

        out.push_str(
            "# Leaf quadtree zoom level for OGC 3D Tiles 1.1 (`cesium-tiler build-3dtiles`).\n",
        );
        out.push_str(
            "#   14 (recommended): ~2.2 km x 1.6 km leaf tiles, optimal draw-call balance.\n",
        );
        out.push_str("# CLI override: --leaf-zoom <Z>\n");
        out.push_str(&format!("leaf_zoom = {}\n\n", self.leaf_zoom));

        out.push_str("# Number of additive multi-LOD hierarchy levels (refine = \"ADD\").\n");
        out.push_str(
            "#   3 (recommended): z=12 landmarks -> z=13 major structures -> z=14 all buildings.\n",
        );
        out.push_str("# CLI override: --lod-levels <N>\n");
        out.push_str(&format!("lod_levels = {}\n\n", self.lod_levels));

        out.push_str("# Foundation skirt depth in meters extruded below ground to prevent floating buildings on slopes.\n");
        out.push_str("# CLI override: --skirt-depth <METERS>\n");
        out.push_str(&format!("skirt_depth = {:.2}\n\n", self.skirt_depth));

        out.push_str(
            "# Vertical datum policy for 3D Tiles objects (must match terrain vertical_datum!).\n",
        );
        out.push_str("# CLI override: --vertical-datum <wgs84|preserve>\n");
        out.push_str(&format!(
            "vertical_datum = \"{}\"\n\n",
            escape_toml(&self.tiles3d_vertical_datum)
        ));

        out.push_str("# Constant vertical offset in meters added to 3D Tiles objects.\n");
        out.push_str("# CLI override: --vertical-shift <METERS>\n");
        out.push_str(&format!(
            "vertical_shift = {:.3}\n\n",
            self.tiles3d_vertical_shift
        ));

        out.push_str("# Gzip-compress generated .glb tiles (recommended).\n");
        out.push_str("# CLI override: --no-gzip   (or --gzip)\n");
        out.push_str(&format!("gzip = {}\n\n", self.tiles3d_gzip));

        out.push_str("# Only extrude primary buildings/tanks (skip pylons/towers, bridges/dams, sports fields).\n");
        out.push_str("# CLI override: --buildings-only   (or --include-extra)\n");
        out.push_str(&format!("buildings_only = {}\n\n", self.buildings_only));

        // --- [imagery] ---
        out.push_str("[imagery]\n\n");

        out.push_str("# Encoded raster tile format for `cesium-tiler build-imagery`.\n");
        out.push_str("#   \"webp\" (recommended): ~30-40% smaller than JPEG + full alpha transparency for borders.\n");
        out.push_str("#   \"jpeg\" : universal legacy compatibility (opaque RGB, no alpha).\n");
        out.push_str("#   \"png\"  : lossless compression with alpha (much larger archives).\n");
        out.push_str("# CLI override: --tile-format <webp|jpeg|png>\n");
        out.push_str(&format!(
            "tile_format = \"{}\"\n\n",
            escape_toml(&self.imagery_tile_format)
        ));

        out.push_str("# Lossy compression quality for WebP / JPEG imagery tiles (1..=100; ignored for PNG).\n");
        out.push_str(
            "#   75..82 (recommended): visually crisp aerial orthoimagery with compact storage.\n",
        );
        out.push_str("#   85..92 : near-lossless archival quality (~1.5x-2x larger).\n");
        out.push_str("# CLI override: --quality <1..100>\n");
        out.push_str(&format!("quality = {}\n\n", self.imagery_quality));

        out.push_str("# Spatial tiling scheme for generated imagery pyramids.\n");
        out.push_str("#   \"webmercator\" (recommended, EPSG:3857): standard MBTiles 1.3 / Slippy TMS grid.\n");
        out.push_str("#   \"geodetic\"    (EPSG:4326): 1:1 Cesium geodetic grid matching quantized-mesh-1.0.\n");
        out.push_str("# CLI override: --scheme <webmercator|geodetic>\n");
        out.push_str(&format!(
            "scheme = \"{}\"\n\n",
            escape_toml(&self.imagery_scheme)
        ));

        out.push_str("# Coarsest imagery zoom level generated (default: 0).\n");
        out.push_str("# CLI override: --min-zoom <Z>\n");
        out.push_str(&format!("min_zoom = {}\n\n", self.imagery_min_zoom));

        out.push_str(
            "# Finest imagery zoom level (0 = automatic from source raster pixel resolution).\n",
        );
        out.push_str(
            "# Implications: each +1 zoom level multiplies tile count and disk size by ~4x!\n",
        );
        out.push_str("#   z=15 (~4.8 m/px): 5 m ortho   |   z=17 (~1.2 m/px): 50 cm ortho\n");
        out.push_str(
            "#   z=18 (~0.6 m/px): compact 20 cm   |   z=19 (~0.3 m/px): full 20 cm detail\n",
        );
        out.push_str("# CLI override: --max-zoom <Z>\n");
        out.push_str(&format!(
            "max_zoom = {}\n\n",
            self.imagery_max_zoom.unwrap_or(0)
        ));

        out.push_str("# Output imagery tile edge size in pixels (256 standard, 512 hi-DPI).\n");
        out.push_str("# CLI override: --tile-size <256|512>\n");
        out.push_str(&format!("tile_size = {}\n\n", self.imagery_tile_size));

        out.push_str(
            "# Treat exact pure-black RGB (0, 0, 0) pixels as transparent NoData collars.\n",
        );
        out.push_str("# Enable for older orthoimagery tiles with black unmasked borders.\n");
        out.push_str("# CLI override: --nodata-black   (or --no-nodata-black)\n");
        out.push_str(&format!("nodata_black = {}\n\n", self.imagery_nodata_black));

        // --- [server] ---
        out.push_str("[server]\n\n");

        out.push_str("# Bind address for standalone `cesium-viewer` test/visualization server (\"127.0.0.1\" = local, \"0.0.0.0\" = LAN).\n");
        out.push_str("# CLI override (`cesium-viewer`): --host <ADDR>\n");
        out.push_str(&format!("host = \"{}\"\n\n", escape_toml(&self.host)));

        out.push_str(
            "# TCP port for standalone `cesium-viewer` (embedded CesiumJS viewer + tile server).\n",
        );
        out.push_str("# CLI override (`cesium-viewer`): --port <PORT>\n");
        out.push_str(&format!("port = {}\n\n", self.port));

        out.push_str("# Optional local offline imagery MBTiles/SQLite archive or TMS directory for `cesium-viewer`.\n");
        out.push_str("# CLI override (`cesium-viewer`): --imagery <PATH>\n");
        out.push_str(&format!(
            "imagery = \"{}\"\n\n",
            escape_toml(self.imagery.as_deref().unwrap_or(""))
        ));

        out.push_str("# Optional custom WMS base imagery endpoint for `cesium-viewer` CesiumJS viewer (\"\" = default).\n");
        out.push_str("# CLI override (`cesium-viewer`): --wms-url <URL>\n");
        out.push_str(&format!(
            "wms_url = \"{}\"\n\n",
            escape_toml(self.wms_url.as_deref().unwrap_or(""))
        ));

        out.push_str("# Optional custom WMS layer name paired with wms_url (\"\" = default).\n");
        out.push_str("# CLI override (`cesium-viewer`): --wms-layer <LAYER>\n");
        out.push_str(&format!(
            "wms_layer = \"{}\"\n",
            escape_toml(self.wms_layer.as_deref().unwrap_or(""))
        ));

        out
    }
}

/// Run the interactive (or `--non-interactive`) configuration wizard and write `cesium-tiler.toml`.
pub fn run_init_wizard(
    output_path: &Path,
    preset_profile: Option<ResourceProfile>,
    non_interactive: bool,
) -> Result<()> {
    let initial_probe = Path::new(".");
    let mut hw = HardwareProfile::detect(initial_probe);
    hw.print_report();

    let default_profile = preset_profile.unwrap_or(ResourceProfile::Workstation);
    let mut cfg = TinConfig::recommended_for_host(&hw, default_profile);

    if !non_interactive {
        println!("\nInteractive configuration wizard (press Enter to accept [default]):\n");

        // Step 1: GPU / Compute backend
        if hw.adapters.is_empty() {
            println!("[1/5] Compute backend: No GPU detected -> using CPU-only mode.");
            cfg.cpu_only = true;
            cfg.gpu_adapter = None;
        } else {
            println!("[1/5] Compute backend / GPU selection:");
            for (i, a) in hw.adapters.iter().enumerate() {
                println!("      [{i}] {} ({}, {})", a.name, a.device_type, a.backend);
            }
            println!("      [a] Auto-select highest-performance GPU");
            println!("      [c] CPU-only (disable GPU)");
            let def_choice = hw
                .preferred_gpu_index()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "a".to_string());
            let ans = prompt_line(
                "      Choose GPU index, 'a' (auto), or 'c' (cpu)",
                &def_choice,
            )?;
            match ans.trim().to_ascii_lowercase().as_str() {
                "c" | "cpu" => {
                    cfg.cpu_only = true;
                    cfg.gpu_adapter = None;
                }
                "a" | "auto" => {
                    cfg.cpu_only = false;
                    cfg.gpu_adapter = None;
                }
                num => {
                    if let Ok(idx) = num.parse::<usize>() {
                        if idx < hw.adapters.len() {
                            cfg.cpu_only = false;
                            cfg.gpu_adapter = Some(hw.adapters[idx].name.clone());
                        } else {
                            println!("      (Index out of range -> keeping auto-select)");
                            cfg.cpu_only = false;
                            cfg.gpu_adapter = None;
                        }
                    } else {
                        cfg.cpu_only = false;
                        cfg.gpu_adapter = Some(ans.trim().to_string());
                    }
                }
            }
        }

        // Step 2: Resource allocation profile
        let cores = hw.logical_cores;
        println!("\n[2/5] Resource allocation (work alongside vs full machine saturation):");
        println!(
            "      [1] workstation : leave headroom for desktop work (workers={}, gdal_readers={}, low_priority=true, gpu_yield=2ms)",
            cores.saturating_sub(2).max(1),
            (cores / 4).clamp(1, 4)
        );
        println!(
            "      [2] balanced    : fast with 1 spare core (workers={}, gdal_readers={}, low_priority=false, gpu_yield=0ms)",
            cores.saturating_sub(1).max(1),
            (cores / 2).clamp(1, 4)
        );
        println!(
            "      [3] dedicated   : 100% capacity / headless server (workers={}, gdal_readers={}, low_priority=false, gpu_yield=0ms)",
            cores,
            (cores / 2).clamp(2, 8)
        );
        println!("      [4] custom      : set each resource parameter manually");
        let def_prof = match default_profile {
            ResourceProfile::Workstation => "1",
            ResourceProfile::Balanced => "2",
            ResourceProfile::Dedicated => "3",
            ResourceProfile::Custom => "4",
        };
        let prof_ans = prompt_line("      Choose resource profile [1-4]", def_prof)?;
        match prof_ans.trim().to_ascii_lowercase().as_str() {
            "1" | "workstation" => cfg.apply_profile(ResourceProfile::Workstation, &hw),
            "2" | "balanced" => cfg.apply_profile(ResourceProfile::Balanced, &hw),
            "3" | "dedicated" => cfg.apply_profile(ResourceProfile::Dedicated, &hw),
            "4" | "custom" => {
                cfg.profile = ResourceProfile::Custom;
                let w = prompt_line(
                    "      CPU worker threads (0 = auto)",
                    &cfg.workers.unwrap_or(0).to_string(),
                )?;
                cfg.workers = match w.trim().parse::<usize>().unwrap_or(0) {
                    0 => None,
                    n => Some(n),
                };
                let r = prompt_line(
                    "      GDAL reader threads (0 = auto)",
                    &cfg.gdal_readers.unwrap_or(0).to_string(),
                )?;
                cfg.gdal_readers = match r.trim().parse::<usize>().unwrap_or(0) {
                    0 => None,
                    n => Some(n),
                };
                let b = prompt_line(
                    "      GPU super-tile batch size (64 or 256)",
                    &cfg.batch_size.to_string(),
                )?;
                cfg.batch_size = b.trim().parse::<usize>().unwrap_or(256);
                let lp = prompt_line(
                    "      Low OS CPU/IO priority? (y/n)",
                    if cfg.low_priority { "y" } else { "n" },
                )?;
                cfg.low_priority =
                    lp.trim().eq_ignore_ascii_case("y") || lp.trim().eq_ignore_ascii_case("true");
                let yms = prompt_line(
                    "      GPU yield pause between super-tiles in ms (0..20)",
                    &cfg.gpu_yield_ms.to_string(),
                )?;
                cfg.gpu_yield_ms = yms.trim().parse::<u64>().unwrap_or(0);
            }
            _ => cfg.apply_profile(default_profile, &hw),
        }

        // Step 3: Default output directory & container format
        println!("\n[3/5] Default output directory & container format:");
        let out_dir = prompt_line("      Default output directory", &cfg.output_dir)?;
        if !out_dir.trim().is_empty() {
            cfg.output_dir = out_dir.trim().to_string();
        }
        // Re-probe disk space on the chosen output directory (or its closest existing parent)
        let probe = existing_ancestor(Path::new(&cfg.output_dir));
        let (free_g, tot_g) = detect_disk_space_gib(&probe);
        hw.disk_path = PathBuf::from(&cfg.output_dir);
        hw.disk_free_gib = free_g;
        hw.disk_total_gib = tot_g;
        if let Some(f) = free_g {
            println!(
                "      -> Available space on '{}': {:.1} GiB",
                cfg.output_dir, f
            );
        }

        let fmt = prompt_line("      Default storage format (sqlite / dir)", &cfg.format)?;
        if fmt.trim().eq_ignore_ascii_case("dir") {
            cfg.format = "dir".to_string();
        } else {
            cfg.format = "sqlite".to_string();
        }

        // Step 4: Terrain quality & vertical datum
        println!("\n[4/5] Terrain quality & geoid defaults:");
        let err = prompt_line(
            "      Max vertical error at z_max in meters (e.g. 0.5, 1.0, 1.5)",
            &format!("{:.1}", cfg.max_error),
        )?;
        if let Ok(v) = err.trim().parse::<f32>() {
            if v > 0.0 {
                cfg.max_error = v;
            }
        }
        let ab = prompt_line(
            "      Enable 1D adaptive borders (3x-5x smaller archives)? (y/n)",
            if cfg.adaptive_borders { "y" } else { "n" },
        )?;
        cfg.adaptive_borders =
            !ab.trim().eq_ignore_ascii_case("n") && !ab.trim().eq_ignore_ascii_case("false");

        let vd = prompt_line(
            "      Vertical datum (wgs84 for CesiumJS / preserve raw heights)",
            &cfg.vertical_datum,
        )?;
        if vd.trim().eq_ignore_ascii_case("preserve") {
            cfg.vertical_datum = "preserve".to_string();
        } else {
            cfg.vertical_datum = "wgs84".to_string();
        }

        let ma = prompt_line(
            "      Extension 4 metadata availability cadence (10 recommended, 0 disables)",
            &cfg.metadata_availability.unwrap_or(0).to_string(),
        )?;
        cfg.metadata_availability = match ma.trim().parse::<u8>().unwrap_or(10) {
            0 => None,
            v => Some(v),
        };

        // Step 5: Embedded HTTP server defaults
        println!("\n[5/5] Embedded HTTP server & viewer defaults:");
        let host = prompt_line(
            "      Server bind host (127.0.0.1 local / 0.0.0.0 LAN)",
            &cfg.host,
        )?;
        if !host.trim().is_empty() {
            cfg.host = host.trim().to_string();
        }
        let port = prompt_line("      Server port", &cfg.port.to_string())?;
        if let Ok(p) = port.trim().parse::<u16>() {
            cfg.port = p;
        }
    } else {
        let probe = existing_ancestor(Path::new(&cfg.output_dir));
        let (free_g, tot_g) = detect_disk_space_gib(&probe);
        hw.disk_path = PathBuf::from(&cfg.output_dir);
        hw.disk_free_gib = free_g;
        hw.disk_total_gib = tot_g;
    }

    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let toml_text = cfg.render_didactic_toml(&hw);
    std::fs::write(output_path, &toml_text).with_context(|| {
        format!(
            "Failed to write configuration file '{}'",
            output_path.display()
        )
    })?;

    println!("\nConfiguration written to '{}'.", output_path.display());
    println!(
        "  Profile  : {} (workers={:?}, gdal_readers={:?}, low_priority={}, gpu_yield={}ms)",
        cfg.profile.as_str(),
        cfg.workers,
        cfg.gdal_readers,
        cfg.low_priority,
        cfg.gpu_yield_ms
    );
    println!(
        "  Compute  : {}",
        if cfg.cpu_only {
            "CPU-only".to_string()
        } else {
            format!("GPU ({})", cfg.gpu_adapter.as_deref().unwrap_or("auto"))
        }
    );
    println!("  Output   : {} (format={})", cfg.output_dir, cfg.format);
    println!("\nUsage:");
    println!("  `cesium-tiler` automatically loads `./cesium-tiler.toml` when present (or pass `--config <path>`).");
    println!("  Any CLI flag overrides the file for that single run, e.g.:");
    println!(
        "    cesium-tiler build -i ./dem/ -o {}/terrain.sqlite --max-zoom 17 --no-low-priority",
        cfg.output_dir
    );

    Ok(())
}

/// Resolve an output path using `[paths].output_dir` when `--output` is omitted or a bare filename.
pub fn resolve_output_path(
    cli_output: Option<PathBuf>,
    cfg: &TinConfig,
    default_stem: &str,
) -> PathBuf {
    match cli_output {
        Some(p) => {
            // If the user explicitly passed a path with a directory component, use it as-is.
            if p.components().count() > 1 || p.is_absolute() {
                p
            } else {
                // Bare filename (e.g. `-o france.sqlite`) -> place inside configured output_dir
                // unless output_dir is "." or empty.
                let base = Path::new(&cfg.output_dir);
                if cfg.output_dir.is_empty() || base == Path::new(".") {
                    p
                } else {
                    base.join(p)
                }
            }
        }
        None => {
            let base = Path::new(&cfg.output_dir);
            if cfg.format.eq_ignore_ascii_case("sqlite") {
                base.join(format!("{default_stem}.sqlite"))
            } else {
                base.join(default_stem)
            }
        }
    }
}

fn prompt_line(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    loop {
        if cur.exists() {
            return cur;
        }
        if !cur.pop() || cur.as_os_str().is_empty() {
            return PathBuf::from(".");
        }
    }
}

fn detect_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(txt) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("model name") {
                    if let Some((_, v)) = rest.split_once(':') {
                        let s = v.trim();
                        if !s.is_empty() {
                            return s.to_string();
                        }
                    }
                }
            }
        }
    }
    format!("{} CPU", std::env::consts::ARCH)
}

fn detect_ram_gib() -> (Option<f64>, Option<f64>) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(txt) = std::fs::read_to_string("/proc/meminfo") {
            let mut total_kb: Option<u64> = None;
            let mut avail_kb: Option<u64> = None;
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
                }
            }
            return (
                total_kb.map(|kb| kb as f64 / (1024.0 * 1024.0)),
                avail_kb.map(|kb| kb as f64 / (1024.0 * 1024.0)),
            );
        }
    }
    (None, None)
}

fn detect_disk_space_gib(path: &Path) -> (Option<f64>, Option<f64>) {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let probe = existing_ancestor(path);
        let Ok(c_path) = CString::new(probe.to_string_lossy().as_bytes()) else {
            return (None, None);
        };
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c_path.as_ptr(), &mut st) == 0 {
                let frsize = st.f_frsize as f64;
                let free = (st.f_bavail as f64 * frsize) / (1024.0 * 1024.0 * 1024.0);
                let total = (st.f_blocks as f64 * frsize) / (1024.0 * 1024.0 * 1024.0);
                return (Some(free), Some(total));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    (None, None)
}

fn detect_local_geoids(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                let is_grid = p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "tif" | "tiff" | "gtx" | "byn" | "grd" | "pgm"
                    )
                });
                if is_grid {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    names
}

// --- Minimal zero-dependency TOML helpers ---

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(val: &str) -> Result<String> {
    let s = val.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        Ok(s[1..s.len() - 1].to_string())
    } else {
        Ok(s.to_string())
    }
}

fn parse_toml_opt_string(val: &str) -> Result<Option<String>> {
    let s = parse_toml_string(val)?;
    if s.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

fn parse_toml_bool(val: &str) -> Result<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(anyhow!("Invalid boolean '{other}'")),
    }
}

fn parse_toml_usize(val: &str) -> Result<usize> {
    val.trim()
        .parse::<usize>()
        .map_err(|e| anyhow!("Invalid integer '{val}': {e}"))
}

fn parse_toml_opt_usize(val: &str) -> Result<Option<usize>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    let v = parse_toml_usize(t)?;
    Ok(if v == 0 { None } else { Some(v) })
}

fn parse_toml_u64(val: &str) -> Result<u64> {
    val.trim()
        .parse::<u64>()
        .map_err(|e| anyhow!("Invalid u64 '{val}': {e}"))
}

fn parse_toml_u16(val: &str) -> Result<u16> {
    val.trim()
        .parse::<u16>()
        .map_err(|e| anyhow!("Invalid u16 '{val}': {e}"))
}

fn parse_toml_u8(val: &str) -> Result<u8> {
    val.trim()
        .parse::<u8>()
        .map_err(|e| anyhow!("Invalid u8 '{val}': {e}"))
}

fn parse_toml_opt_u8(val: &str) -> Result<Option<u8>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    let v = parse_toml_u8(t)?;
    Ok(if v == 0 { None } else { Some(v) })
}

fn parse_toml_f32(val: &str) -> Result<f32> {
    val.trim()
        .parse::<f32>()
        .map_err(|e| anyhow!("Invalid f32 '{val}': {e}"))
}

fn parse_toml_opt_f32(val: &str) -> Result<Option<f32>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_toml_f32(t)?))
}

fn parse_toml_f64(val: &str) -> Result<f64> {
    val.trim()
        .parse::<f64>()
        .map_err(|e| anyhow!("Invalid f64 '{val}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn didactic_toml_roundtrip_preserves_all_settings() {
        let hw = HardwareProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_model: "Test CPU 16-Core".to_string(),
            logical_cores: 16,
            total_ram_gib: Some(32.0),
            available_ram_gib: Some(24.5),
            adapters: vec![AdapterSummary {
                name: "NVIDIA GeForce RTX 5060".to_string(),
                backend: "Vulkan".to_string(),
                device_type: "DiscreteGpu".to_string(),
            }],
            gdal_version: "GDAL 3.13".to_string(),
            disk_path: PathBuf::from("./output"),
            disk_free_gib: Some(396.0),
            disk_total_gib: Some(3600.0),
            detected_geoids: vec!["fr_ign_RAF20.tif".to_string()],
        };

        let mut cfg = TinConfig::recommended_for_host(&hw, ResourceProfile::Workstation);
        cfg.max_zoom = Some(17);
        cfg.watermask_below = Some(0.5);
        cfg.watermask_vector = Some("hydro/water.parquet".to_string());
        cfg.imagery_tile_format = "jpeg".to_string();
        cfg.imagery_quality = 88;
        cfg.imagery_scheme = "geodetic".to_string();
        cfg.imagery_max_zoom = Some(18);
        cfg.imagery_nodata_black = true;
        cfg.imagery = Some("output/ortho.mbtiles".to_string());
        cfg.wms_url = Some("https://example.com/wms".to_string());
        cfg.wms_layer = Some("ortho".to_string());

        let rendered = cfg.render_didactic_toml(&hw);
        assert!(rendered.contains("NVIDIA GeForce RTX 5060"));
        assert!(rendered.contains("CLI override: --workers"));
        assert!(rendered.contains("CLI override: --max-error"));
        assert!(rendered.contains("CLI override: --tile-format"));
        assert!(rendered.contains("fr_ign_RAF20.tif"));

        let parsed = TinConfig::parse_toml(&rendered)
            .expect("generated cesium-tiler.toml must parse cleanly");
        assert_eq!(parsed.profile, ResourceProfile::Workstation);
        assert_eq!(
            parsed.gpu_adapter.as_deref(),
            Some("NVIDIA GeForce RTX 5060")
        );
        assert_eq!(parsed.workers, Some(14));
        assert_eq!(parsed.gdal_readers, Some(4));
        assert!(parsed.low_priority);
        assert_eq!(parsed.gpu_yield_ms, 2);
        assert_eq!(parsed.max_zoom, Some(17));
        assert_eq!(parsed.watermask_below, Some(0.5));
        assert_eq!(
            parsed.watermask_vector.as_deref(),
            Some("hydro/water.parquet")
        );
        assert_eq!(parsed.imagery_tile_format, "jpeg");
        assert_eq!(parsed.imagery_quality, 88);
        assert_eq!(parsed.imagery_scheme, "geodetic");
        assert_eq!(parsed.imagery_max_zoom, Some(18));
        assert!(parsed.imagery_nodata_black);
        assert_eq!(parsed.imagery.as_deref(), Some("output/ortho.mbtiles"));
        assert_eq!(parsed.wms_url.as_deref(), Some("https://example.com/wms"));
        assert_eq!(parsed.wms_layer.as_deref(), Some("ortho"));
        assert_eq!(parsed.feature_d2_abs, 0.0);
        assert_eq!(parsed.feature_d2_slope, 0.0);
    }
}
