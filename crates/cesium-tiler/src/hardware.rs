//! Runtime hardware, GPU adapter, GDAL, disk space, and geoid grid inspection for
//! `cesium-tiler`.
//!
//! Responsibilities:
//! - Define [`ResourceProfile`] presets (`Workstation`, `Balanced`, `Dedicated`, `Custom`).
//! - Probe host CPU, RAM, WebGPU adapters, GDAL version, free disk space, and `./geoids/`
//!   into [`HardwareProfile`].

use anyhow::{anyhow, Result};
use cesium_tiler_core::gdal_io::{available_jp2_drivers, gdal_version_summary};
use cesium_tiler_core::gpu::{list_adapters, AdapterSummary};
use cesium_tiler_core::nvjpeg2k;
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
    /// Return the canonical lowercase TOML name of this profile.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Workstation => "workstation",
            Self::Balanced => "balanced",
            Self::Dedicated => "dedicated",
            Self::Custom => "custom",
        }
    }

    /// Parse a resource profile name (accepting common aliases such as `background` or `server`).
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
    /// Probe host CPU, RAM, GPUs, GDAL version, `./geoids/`, and available disk space at
    /// `disk_probe_path`.
    ///
    /// Called by [`crate::wizard::run_init_wizard`] and `cesium-tiler info`.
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

    /// Print a formatted hardware & geospatial environment summary to stdout.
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
        let jp2_drvs = available_jp2_drivers();
        let nv_status = if nvjpeg2k::is_available() {
            "nvJPEG2000 (CUDA GPU)"
        } else {
            "nvJPEG2000 not detected"
        };
        if jp2_drvs.is_empty() {
            println!("  JPEG2000     : {} | GDAL drivers: none", nv_status);
        } else {
            println!(
                "  JPEG2000     : {} | GDAL priority: {} (available: {})",
                nv_status,
                jp2_drvs[0],
                jp2_drvs.join(", ")
            );
        }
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

/// Walk up `path` until an existing ancestor directory is found (used before `statvfs`).
pub(crate) fn existing_ancestor(path: &Path) -> PathBuf {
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

/// Read the CPU model name from `/proc/cpuinfo` on Linux, falling back to architecture name.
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

/// Read `(total_ram_gib, available_ram_gib)` from `/proc/meminfo` on Linux.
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

/// Query `(free_gib, total_gib)` for the filesystem hosting `path` via `libc::statvfs` on Unix.
pub(crate) fn detect_disk_space_gib(path: &Path) -> (Option<f64>, Option<f64>) {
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

/// List sorted geoid grid filenames found in `dir` (`.tif`, `.tiff`, `.gtx`, `.byn`, `.grd`, `.pgm`).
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
