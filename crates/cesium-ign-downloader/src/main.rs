//! `cesium-ign-downloader` — France-specific companion binary for downloading and preparing
//! official IGN Geoplateforme datasets (BD ORTHO®, RGE ALTI®, BD ALTI®, BD TOPO®, LiDAR HD,
//! PLAN IGN, etc.) via the official Atom (`gpf_dl`) API (`https://data.geopf.fr/telechargement/`).
//!
//! While `cesium-tiler`, `cesium-export`, and `cesium-viewer` are 100% provider-agnostic and
//! work worldwide with any GDAL/OGR dataset, this optional 4th workspace binary automates
//! France/IGN data acquisition with:
//! - Complete official Atom `gpf_dl` catalog pagination (`gpf_dl:pagecount`, server-side
//!   `?format=...&zone=...`, exact `gpf_dl:length` byte sizes with 7-day cache).
//! - Interactive or non-interactive CLI selection across 6 thematic categories, resolutions,
//!   channels, editions, territories (`FRA`, `FXX`, `DROM`, `METRO`, departments), and
//!   layer-by-layer GeoParquet/FlatGeoBuf vector downloads.
//! - Multi-stream parallel downloads via `aria2c` (anti-HTTP 429 progressive backoff, with
//!   resumable `curl` fallback) pipelined asynchronously with `7z` extraction, flat `.jp2`/`.tif`
//!   consolidation (`--flatten`), and parallel `gdal_translate` Float32 GeoTIFF conversion for
//!   ASCII DEMs.
//! - Atomic `.download-session.json` resume across interruptions.

mod api;
#[cfg(test)]
mod api_tests;
mod interactive;
mod pipeline;
mod pipeline_runner;
mod volume;
mod xml;

use anyhow::{anyhow, Result};
use api::{
    category_label, default_volume_cache_path, estimate_resource_summary, fetch_resource_meta,
    fetch_subresource_files, fetch_subresources, format_bytes, format_cached_vol, list_resources,
    load_volume_cache, log_line, save_volume_cache, FileEntry, Resource, VolumeCache,
    CATEGORY_ORDER, LAYER_BY_LAYER_FORMATS,
};
use clap::Parser;
use interactive::{
    choose, choose_format_interactive, choose_layers_interactive, choose_zones_interactive,
    expand_layer_selection, filter_subresources_interactive, prompt_line,
    select_resource_interactive, FormatPick,
};
use pipeline::{
    convert_to_geotiff, download_batch, download_batch_with_tick, extract_archive, find_sessions,
    flatten_existing_dir, flatten_rasters, free_disk_bytes, is_file_download_complete,
    local_archive_paths, remove_after_success, save_session, session_lock, DownloadSession,
    QueueItem,
};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn default_convert_workers() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    cores.saturating_sub(4).clamp(4, 12)
}

#[derive(Parser, Debug)]
#[command(
    name = "cesium-ign-downloader",
    version,
    about = "France-specific IGN Geoplateforme Atom (gpf_dl) downloader & extractor for cesium-tiler"
)]
struct Cli {
    /// Print the full official IGN catalog grouped by category and exit
    #[arg(long)]
    list: bool,

    /// With --list, compute and cache (7 days) estimated download volumes for all resources
    #[arg(long)]
    estimate: bool,

    /// Disable quick volume estimates in intermediate interactive menus
    #[arg(long)]
    no_estimate: bool,

    /// Include internal IGN test/staging resources (zzz_*, test_*, RECETTE_*)
    #[arg(long)]
    include_tests: bool,

    /// Exact IGN resource name to open directly (e.g. BDORTHO, BDTOPO, RGEALTI, PLANIGN)
    #[arg(short, long)]
    resource: Option<String>,

    /// Official API format filter (e.g. GeoParquet, FlatGeoBuf, GPKG, SHP, JP2-E080, TIFF, ASC, all)
    #[arg(long = "format")]
    format_api: Option<String>,

    /// Alias for --format on vector resources
    #[arg(long)]
    format_vec: Option<String>,

    /// Target territory/departments (e.g. FRA, FXX, DROM, METRO, D005,D075, 05,75, alpes, all)
    #[arg(long)]
    zone: Option<String>,

    /// Channel / sub-product filter (e.g. RVB, IRC, MNT, all)
    #[arg(long)]
    channel: Option<String>,

    /// Spatial resolution filter (e.g. 20cm, 50cm, 1m, 5m, 25m, all)
    #[arg(long)]
    resolution: Option<String>,

    /// Vector theme filter (e.g. TOUSTHEMES, BATI, HYDROGRAPHIE, TRANSPORT, all)
    #[arg(long)]
    theme: Option<String>,

    /// Vector layers: preset (bati, hydro, transport, admin, all) or comma-separated names
    #[arg(long)]
    layers: Option<String>,

    /// Keep all historical editions instead of deduplicating to latest per zone
    #[arg(long)]
    all_editions: bool,

    /// Preferred DEM format when both ASC and TIF exist for the same zone (TIF, ASC, or all)
    #[arg(long, default_value = "TIF")]
    format_mnt: String,

    /// Optional case-insensitive substring filter applied to file URLs and delivery titles
    #[arg(long)]
    filter: Option<String>,

    /// Override base output directory (defaults to current working directory)
    #[arg(short, long)]
    output_dir: Option<PathBuf>,

    /// Connections per file for aria2c (1..=16)
    #[arg(short = 'x', long, default_value_t = 6)]
    connections: usize,

    /// Concurrent file downloads for aria2c
    #[arg(short = 'j', long, default_value_t = 3)]
    parallel_downloads: usize,

    /// Minimum average speed (Mo/s) below which the current download is interrupted
    /// to move to the next title. Set 0 to disable.
    #[arg(long, default_value_t = 1.0)]
    min_speed: f64,

    /// Parallel gdal_translate workers for ASCII DEM -> GeoTIFF conversion
    #[arg(long)]
    convert_workers: Option<usize>,

    /// Start downloading without asking for final confirmation
    #[arg(short, long)]
    yes: bool,

    /// Shortcut: download BD TOPO GeoParquet hydrography (surface_hydrographique + limite_terre_mer)
    #[arg(long)]
    hydro: bool,

    /// Utility: flatten an existing download directory so all rasters live in `<DIR>/jp2/`
    #[arg(long, value_name = "DIR")]
    flatten: Option<PathBuf>,

    /// Path to cesium-tiler.toml to read `[paths].geoid_grid` (defaults to ./cesium-tiler.toml if present)
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Download missing French IGN/PROJ geoid grids into the configured `geoid_grid` directory and exit
    #[arg(long)]
    geoids: bool,

    /// Override target directory for `--geoids` (overrides `[paths].geoid_grid` from cesium-tiler.toml)
    #[arg(long)]
    geoid_dir: Option<PathBuf>,

    /// Run a declarative multi-job pipeline from a `.toml` or `.json` file
    #[arg(long, value_name = "FILE.toml|json")]
    pipeline: Option<PathBuf>,
}

const FRENCH_GEOID_GRIDS: &[&str] = &[
    "fr_ign_RAF20.tif",
    "fr_ign_RAC23.tif",
    "fr_ign_RAGTBT2016.tif",
    "fr_ign_RALD2016.tif",
    "fr_ign_RAR07_bl.tif",
];

fn read_geoid_grid_from_toml(toml_path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(toml_path).ok()?;
    for line in text.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = stripped.split_once('=') else {
            continue;
        };
        if k.trim() == "geoid_grid" {
            let val = v.trim().trim_matches('"').trim_matches('\'').trim();
            if !val.is_empty() {
                return Some(PathBuf::from(val));
            }
        }
    }
    None
}

fn resolve_geoid_dir(cli_dir: Option<&Path>, config_path: Option<&Path>) -> PathBuf {
    if let Some(d) = cli_dir {
        return d.to_path_buf();
    }
    let cfg = config_path
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cesium-tiler.toml"));
    if cfg.is_file() {
        if let Some(p) = read_geoid_grid_from_toml(&cfg) {
            if p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("gtx"))
            {
                return p
                    .parent()
                    .unwrap_or_else(|| Path::new("geoids"))
                    .to_path_buf();
            }
            return p;
        }
    }
    PathBuf::from("geoids")
}

fn ensure_french_geoids(
    geoid_dir: &Path,
    connections: usize,
    parallel_downloads: usize,
) -> Result<()> {
    std::fs::create_dir_all(geoid_dir)?;
    let mut missing: Vec<(String, PathBuf)> = Vec::new();
    let mut present = 0usize;
    for &name in FRENCH_GEOID_GRIDS {
        let dst = geoid_dir.join(name);
        if dst.is_file()
            && std::fs::metadata(&dst)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            present += 1;
        } else {
            missing.push((format!("https://cdn.proj.org/{name}"), dst));
        }
    }
    log_line(&format!(
        "Geoid grids in '{}': {present}/{} present, {} missing.",
        geoid_dir.display(),
        FRENCH_GEOID_GRIDS.len(),
        missing.len()
    ));
    if !missing.is_empty() {
        download_batch(
            &missing,
            connections.min(2),
            parallel_downloads.min(2),
            None,
        )?;
    }
    Ok(())
}

fn print_catalog(
    resources: &[Resource],
    vol_cache: &mut VolumeCache,
    vol_cache_path: &std::path::Path,
    compute_all: bool,
) {
    if compute_all {
        let missing: Vec<&Resource> = resources
            .iter()
            .filter(|r| !vol_cache.contains_key(&r.name))
            .collect();
        if !missing.is_empty() {
            log_line(&format!(
                "Estimating volumes for {} resource(s) (7-day persistent cache)...",
                missing.len()
            ));
            for (i, r) in missing.iter().enumerate() {
                estimate_resource_summary(r, vol_cache, false);
                if (i + 1) % 10 == 0 || i + 1 == missing.len() {
                    log_line(&format!("  Estimates: {}/{}", i + 1, missing.len()));
                    save_volume_cache(vol_cache_path, vol_cache);
                }
            }
        }
    }

    let mut by_cat: BTreeMap<&str, Vec<&Resource>> = BTreeMap::new();
    for r in resources {
        by_cat.entry(r.category.as_str()).or_default().push(r);
    }
    for &cat in CATEGORY_ORDER {
        let Some(items) = by_cat.get(cat) else {
            continue;
        };
        println!("\n=== {} ({}) ===", category_label(cat), items.len());
        for r in items {
            let fmts = if r.formats.is_empty() {
                "n/a".to_string()
            } else {
                r.formats.join(", ")
            };
            let vol = format_cached_vol(&r.name, vol_cache);
            println!(
                "  - {:<38} | {:>10} | {:<30} | [{}] ({} zones)",
                r.name, vol, r.title, fmts, r.zones_count
            );
        }
    }
}

fn download_bdtopo_hydro(
    base_dir: &std::path::Path,
    connections: usize,
    parallel_downloads: usize,
) -> Result<()> {
    log_line("Querying official API: BDTOPO?format=GeoParquet...");
    let entries = fetch_subresources("BDTOPO", Some("GeoParquet"), None)?;
    let latest = entries
        .into_iter()
        .max_by(|a, b| {
            a.edition_date
                .cmp(&b.edition_date)
                .then_with(|| a.title.cmp(&b.title))
        })
        .ok_or_else(|| anyhow!("No BD TOPO GeoParquet delivery found on data.geopf.fr"))?;
    log_line(&format!(
        "Selected edition: {} ({})",
        latest.title, latest.edition_date
    ));
    let files = fetch_subresource_files(&latest)?;
    let wanted: Vec<FileEntry> = files
        .into_iter()
        .filter(|f| {
            let low = f.filename.to_ascii_lowercase();
            low.contains("surface_hydrographique.parquet")
                || low.contains("limite_terre_mer.parquet")
        })
        .collect();
    if wanted.is_empty() {
        return Err(anyhow!(
            "Hydrography layers not found inside {}",
            latest.title
        ));
    }

    let out_dir = base_dir.join("donnees_BDTOPO_HYDRO");
    std::fs::create_dir_all(&out_dir)?;
    let items: Vec<(String, PathBuf)> = wanted
        .iter()
        .map(|f| {
            log_line(&format!("  -> {} ({})", f.filename, format_bytes(f.length)));
            (f.url.clone(), out_dir.join(&f.filename))
        })
        .collect();
    download_batch(&items, connections, parallel_downloads, None)?;
    log_line(&format!(
        "Hydrography ready in: {}",
        std::fs::canonicalize(&out_dir).unwrap_or(out_dir).display()
    ));
    Ok(())
}

fn sanitize_dir_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let connections = cli.connections.clamp(1, 16);
    let parallel_downloads = cli.parallel_downloads.max(1);
    let base_dir = match cli.output_dir {
        Some(ref p) => {
            std::fs::create_dir_all(p)?;
            p.clone()
        }
        None => std::env::current_dir()?,
    };
    let vol_cache_path = default_volume_cache_path();
    let mut vol_cache = load_volume_cache(&vol_cache_path);

    let geoid_dir = resolve_geoid_dir(cli.geoid_dir.as_deref(), cli.config.as_deref());
    if cli.geoids {
        return ensure_french_geoids(&geoid_dir, connections, parallel_downloads);
    }
    if cli.hydro {
        return download_bdtopo_hydro(&base_dir, connections, parallel_downloads);
    }
    if let Some(ref flat_dir) = cli.flatten {
        return flatten_existing_dir(flat_dir);
    }
    if let Some(ref pipeline_path) = cli.pipeline {
        return run_pipeline_file(pipeline_path, &cli);
    }
    if cli.list {
        let resources = list_resources(cli.include_tests)?;
        print_catalog(&resources, &mut vol_cache, &vol_cache_path, cli.estimate);
        return Ok(());
    }

    run_download_flow(&cli, None)
}

#[derive(Clone)]
struct ActivePipelineJob {
    job: pipeline_runner::PipelineJob,
    tools: pipeline_runner::ResolvedTools,
    work_dir: PathBuf,
    raw_dir: PathBuf,
    parts_dir: PathBuf,
    state_path: PathBuf,
    state: Arc<Mutex<pipeline_runner::PipelineJobState>>,
    cumulative_raw_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl ActivePipelineJob {
    fn base_vars(&self) -> std::collections::BTreeMap<&'static str, String> {
        let mut vars = std::collections::BTreeMap::new();
        vars.insert("tiler", self.tools.tiler.clone());
        vars.insert("export", self.tools.export.clone());
        vars.insert("viewer", self.tools.viewer.clone());
        vars.insert("job", self.job.name.clone());
        vars.insert("resource", self.job.resource.clone());
        vars.insert("work_dir", self.work_dir.to_string_lossy().into_owned());
        vars.insert("raw_dir", self.raw_dir.to_string_lossy().into_owned());
        vars.insert("parts_dir", self.parts_dir.to_string_lossy().into_owned());
        vars
    }
}

fn run_pipeline_file(pipeline_path: &Path, base_cli: &Cli) -> Result<()> {
    let pipe_t0 = std::time::Instant::now();
    let cfg = pipeline_runner::PipelineConfig::load(pipeline_path)?;
    let pipe_dir = pipeline_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tools = cfg.resolve_tools(pipe_dir)?;
    log_line(&format!(
        "Loaded pipeline '{}' ({} job(s) | tiler='{}' export='{}')",
        pipeline_path.display(),
        cfg.jobs.len(),
        tools.tiler,
        tools.export
    ));

    for job in cfg.jobs {
        let work_dir = match &job.work_dir {
            Some(w) => {
                let p = PathBuf::from(w);
                if p.is_absolute() {
                    p
                } else {
                    pipe_dir.join(p)
                }
            }
            None => pipe_dir.join("work").join(&job.name),
        };
        let raw_dir = work_dir.join("raw");
        let parts_dir = work_dir.join("parts");
        let deploy_dir = job.output_dir.as_ref().map(|o| {
            let p = PathBuf::from(o);
            if p.is_absolute() {
                p
            } else {
                pipe_dir.join(p)
            }
        });
        std::fs::create_dir_all(&raw_dir)?;
        std::fs::create_dir_all(&parts_dir)?;
        if let Some(ref dd) = deploy_dir {
            std::fs::create_dir_all(dd)?;
        }

        let state_path = work_dir.join(".pipeline-state.json");
        let state = pipeline_runner::PipelineJobState::load(&state_path);
        if state.completed {
            log_line(&format!(
                "[pipeline:{}] Already completed, skipping.",
                job.name
            ));
            continue;
        }

        let cumulative_raw_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let peak_disk_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop_sampler = Arc::new(AtomicBool::new(false));
        let sampler_handle = {
            let wd = work_dir.clone();
            let dd = deploy_dir.clone();
            let peak = Arc::clone(&peak_disk_bytes);
            let stop = Arc::clone(&stop_sampler);
            std::thread::Builder::new()
                .name("pipeline-disk-sampler".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let cur = pipeline_runner::dir_size_bytes(&wd)
                            + dd.as_deref()
                                .map(pipeline_runner::dir_size_bytes)
                                .unwrap_or(0);
                        peak.fetch_max(cur, Ordering::Relaxed);
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                })
                .ok()
        };

        let active = ActivePipelineJob {
            job: job.clone(),
            tools: tools.clone(),
            work_dir: work_dir.clone(),
            raw_dir: raw_dir.clone(),
            parts_dir: parts_dir.clone(),
            state_path: state_path.clone(),
            state: Arc::new(Mutex::new(state)),
            cumulative_raw_bytes: Arc::clone(&cumulative_raw_bytes),
        };
        let base_vars = active.base_vars();

        let job_t0 = std::time::Instant::now();
        let job_res: Result<()> = (|| {
            if !job.hooks.on_start.is_empty() {
                pipeline_runner::run_hooks("on_start", &job.hooks.on_start, &base_vars)?;
            }

            let job_cli = Cli {
                list: false,
                estimate: false,
                no_estimate: true,
                include_tests: base_cli.include_tests,
                resource: Some(job.resource.clone()),
                format_api: job.format.clone(),
                format_vec: None,
                zone: job.zone.clone(),
                channel: job.channel.clone(),
                resolution: job.resolution.clone(),
                theme: job.theme.clone(),
                layers: job.layers.clone(),
                all_editions: false,
                format_mnt: job.format_mnt.clone().unwrap_or_else(|| "TIF".to_string()),
                filter: job.filter.clone(),
                output_dir: Some(raw_dir.clone()),
                connections: base_cli.connections,
                parallel_downloads: base_cli.parallel_downloads,
                min_speed: base_cli.min_speed,
                convert_workers: base_cli.convert_workers,
                yes: true,
                hydro: false,
                flatten: None,
                config: base_cli.config.clone(),
                geoids: false,
                geoid_dir: base_cli.geoid_dir.clone(),
                pipeline: None,
            };

            run_download_flow(&job_cli, Some(active.clone()))?;

            let mut st = active.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.all_downloaded_done {
                pipeline_runner::run_hooks(
                    "on_all_downloaded",
                    &job.hooks.on_all_downloaded,
                    &base_vars,
                )?;
                st.all_downloaded_done = true;
                st.save(&state_path)?;
            }
            if !st.completed {
                pipeline_runner::run_hooks("on_complete", &job.hooks.on_complete, &base_vars)?;
                st.completed = true;
                st.save(&state_path)?;
            }
            Ok(())
        })();

        stop_sampler.store(true, Ordering::Relaxed);
        if let Some(h) = sampler_handle {
            let _ = h.join();
        }
        if let Err(e) = job_res {
            let mut err_vars = base_vars;
            err_vars.insert("error", format!("{e:#}"));
            let _ = pipeline_runner::run_hooks("on_error", &job.hooks.on_error, &err_vars);
            return Err(e);
        }
        let depts_done = active
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed_departments
            .len();
        let elapsed = job_t0.elapsed().as_secs_f64();
        let raw_total = cumulative_raw_bytes.load(Ordering::Relaxed);
        let peak_total = peak_disk_bytes.load(Ordering::Relaxed);
        let final_total = deploy_dir
            .as_deref()
            .map(pipeline_runner::dir_size_bytes)
            .unwrap_or_else(|| pipeline_runner::dir_size_bytes(&work_dir));
        let compression_ratio = if final_total > 0 {
            raw_total as f64 / final_total as f64
        } else {
            0.0
        };
        let disk_saving_pct = if raw_total > 0 && peak_total <= raw_total {
            (1.0 - (peak_total as f64 / raw_total as f64)) * 100.0
        } else {
            0.0
        };
        let metrics = pipeline_runner::JobBenchmarkMetrics {
            job: job.name.clone(),
            resource: job.resource.clone(),
            deliveries: depts_done,
            elapsed_secs: elapsed,
            cumulative_raw_bytes: raw_total,
            peak_disk_bytes: peak_total,
            final_output_bytes: final_total,
            compression_ratio,
            disk_saving_pct,
        };
        let _ = pipeline_runner::write_benchmark_report(&work_dir, &metrics);
        log_line(&format!(
            "[pipeline:{}] Completed {depts_done} delivery(ies) in {elapsed:.1}s | raw={} | peak={} | final={} ({compression_ratio:.2}x)",
            job.name,
            format_bytes(Some(raw_total)),
            format_bytes(Some(peak_total)),
            format_bytes(Some(final_total)),
        ));
    }
    log_line(&format!(
        "Pipeline '{}' finished all jobs in {:.1}s.",
        pipeline_path.display(),
        pipe_t0.elapsed().as_secs_f64()
    ));
    Ok(())
}

fn run_download_flow(cli: &Cli, active_pipeline: Option<ActivePipelineJob>) -> Result<()> {
    let geoid_dir = resolve_geoid_dir(cli.geoid_dir.as_deref(), cli.config.as_deref());
    let connections = cli.connections.clamp(1, 16);
    let parallel_downloads = cli.parallel_downloads.max(1);
    let convert_workers = cli
        .convert_workers
        .unwrap_or_else(default_convert_workers)
        .max(1);
    let do_estimate = !cli.no_estimate;
    let base_dir = match cli.output_dir {
        Some(ref p) => {
            std::fs::create_dir_all(p)?;
            p.clone()
        }
        None => std::env::current_dir()?,
    };
    let vol_cache_path = default_volume_cache_path();
    let mut vol_cache = load_volume_cache(&vol_cache_path);

    log_line(&format!(
        "IGN Geoplateforme downloader (official Atom gpf_dl API | aria2c -j {parallel_downloads} -x {connections}, convert={convert_workers})"
    ));

    let sessions = find_sessions(&base_dir);
    let mut selected: Option<Resource> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut session_file: Option<PathBuf> = None;
    let mut resumed_data: Option<DownloadSession> = None;

    if !sessions.is_empty() && cli.resource.is_none() {
        let mut opts = vec!["New download (browse official IGN catalog)".to_string()];
        for (path, data) in &sessions {
            opts.push(format!(
                "Resume {} - {} ({} file(s) remaining)",
                data.resource_name,
                if data.output_dir.is_empty() {
                    path.parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                } else {
                    data.output_dir.clone()
                },
                data.queue.len()
            ));
        }
        let Some(choice) = choose(&opts, "Startup mode", true) else {
            log_line("Cancelled.");
            return Ok(());
        };
        if choice > 0 {
            let (sf, data) = sessions[choice - 1].clone();
            let cat = if data.category == "MNT" {
                "mnt_altimetrie".to_string()
            } else {
                data.category.clone()
            };
            selected = Some(Resource {
                name: data.resource_name.clone(),
                title: if data.title.is_empty() {
                    data.resource_name.clone()
                } else {
                    data.title.clone()
                },
                summary: data.details.clone(),
                category: cat,
                formats: Vec::new(),
                zones_count: 0,
                updated: String::new(),
            });
            output_dir = Some(PathBuf::from(&data.output_dir));
            session_file = Some(sf);
            log_line(&format!("Resuming session: {}", data.resource_name));
            resumed_data = Some(data);
        }
    }

    let mut resources_cache: Option<Vec<Resource>> = None;
    let mut selected_layers: Vec<String> = cli
        .layers
        .as_deref()
        .map(expand_layer_selection)
        .unwrap_or_default();
    let mut archive_urls: BTreeMap<String, Vec<String>>;
    let mut queue: Vec<QueueItem> = Vec::new();
    let mut titles: Vec<String>;
    let mut expected: Vec<(PathBuf, Option<u64>)> = Vec::new();
    let mut file_sizes_api: HashMap<String, Option<u64>> = HashMap::new();

    if let Some(ref rd) = resumed_data {
        archive_urls = rd.archive_urls.clone();
        queue = rd.queue.clone();
        if !rd.selected_layers.is_empty() {
            selected_layers = rd.selected_layers.clone();
        }
        titles = archive_urls.keys().cloned().collect();
        log_line(&format!(
            "Session restored: {} sub-resource(s), {} file(s) remaining.",
            titles.len(),
            queue.len()
        ));
    } else {
        loop {
            if resources_cache.is_none() {
                let list = list_resources(cli.include_tests)?;
                if list.is_empty() {
                    return Err(anyhow!("IGN API returned no resources."));
                }
                resources_cache = Some(list);
            }
            let catalog = resources_cache.as_ref().unwrap();

            let res = if let Some(ref rname) = cli.resource {
                let low = rname.to_ascii_lowercase();
                if let Some(exact) = catalog.iter().find(|r| r.name.eq_ignore_ascii_case(rname)) {
                    exact.clone()
                } else {
                    let partial: Vec<&Resource> = catalog
                        .iter()
                        .filter(|r| r.name.to_ascii_lowercase().contains(&low))
                        .collect();
                    if partial.len() == 1 {
                        partial[0].clone()
                    } else {
                        return Err(anyhow!(
                            "Resource '{rname}' not found. Run with --list to see exact names."
                        ));
                    }
                }
            } else {
                match select_resource_interactive(catalog, &mut vol_cache, &vol_cache_path) {
                    Some(r) => r,
                    None => {
                        log_line("Selection cancelled.");
                        return Ok(());
                    }
                }
            };

            log_line(&format!(
                "Inspecting official metadata for '{}'...",
                res.name
            ));
            let meta = fetch_resource_meta(&res.name)?;
            println!("\n--- {} ({}) ---", meta.title, meta.name);
            if !meta.subtitle.is_empty() {
                let preview: String = meta.subtitle.chars().take(260).collect();
                let ell = if meta.subtitle.chars().count() > 260 {
                    "..."
                } else {
                    ""
                };
                println!("  {preview}{ell}");
            }
            let fmt_list: Vec<&str> = meta.formats.iter().map(|f| f.term.as_str()).collect();
            println!(
                "  API entries: {} | Formats: {} | Zones: {} | Editions: {} -> {}",
                meta.total_entries,
                if fmt_list.is_empty() {
                    "n/a".to_string()
                } else {
                    fmt_list.join(", ")
                },
                meta.zones.len(),
                if meta.edition_start.is_empty() {
                    "?"
                } else {
                    &meta.edition_start
                },
                if meta.edition_end.is_empty() {
                    "?"
                } else {
                    &meta.edition_end
                }
            );

            // 1. Official format
            let cli_fmt = cli.format_api.as_deref().or(cli.format_vec.as_deref());
            let chosen_fmt =
                match choose_format_interactive(&meta, &res.category, cli_fmt, do_estimate) {
                    FormatPick::Back => {
                        if cli.resource.is_some() {
                            return Ok(());
                        }
                        continue;
                    }
                    FormatPick::All => None,
                    FormatPick::One(f) => Some(f),
                };

            // 2. Geographic territory / zones
            let Some(chosen_zones) = choose_zones_interactive(&meta, cli.zone.as_deref()) else {
                if cli.resource.is_some() {
                    return Ok(());
                }
                continue;
            };

            // 3. Server-side filtered sub-resources
            let sub_entries = fetch_subresources(
                &res.name,
                chosen_fmt.as_ref().map(|f| f.term.as_str()),
                if chosen_zones.is_empty() {
                    None
                } else {
                    Some(chosen_zones.as_slice())
                },
            )?;
            if sub_entries.is_empty() {
                println!("No sub-resource matched that format/zone combination. Try again.");
                if cli.resource.is_some() {
                    return Err(anyhow!("No matching sub-resources found."));
                }
                continue;
            }
            log_line(&format!(
                "{} sub-resource(s) returned by the API.",
                sub_entries.len()
            ));

            let out_name = if res.category == "mnt_altimetrie" {
                "RGE_ALTI_5m".to_string()
            } else {
                format!("donnees_{}", sanitize_dir_name(&res.name))
            };
            let candidate_out = base_dir.join(out_name);
            let geotiff_dir = candidate_out.join("geotiff_float32_gris");

            // 4. Dynamic facet filtering
            let Some(filtered_entries) = filter_subresources_interactive(
                &sub_entries,
                &res.category,
                cli.channel.as_deref(),
                cli.resolution.as_deref(),
                cli.theme.as_deref(),
                &cli.format_mnt,
                cli.all_editions,
                Some(&geotiff_dir),
                do_estimate,
            ) else {
                if cli.resource.is_some() {
                    return Ok(());
                }
                continue;
            };
            if filtered_entries.is_empty() {
                println!("No sub-resource left after filtering.");
                if cli.resource.is_some() {
                    return Err(anyhow!("No sub-resource left after filtering."));
                }
                continue;
            }

            // 5. Parallel file inventory with exact gpf_dl:length sizes
            log_line(&format!(
                "Inventorying files across {} sub-resource(s)...",
                filtered_entries.len()
            ));
            let inv_pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
            let flt_low = cli.filter.as_deref().map(str::to_ascii_lowercase);
            let done_cnt = std::sync::atomic::AtomicUsize::new(0);
            let total_fe = filtered_entries.len();
            let raw_inv: Result<Vec<(String, Vec<FileEntry>)>> = inv_pool.install(|| {
                filtered_entries
                    .par_iter()
                    .map(|e| -> Result<(String, Vec<FileEntry>)> {
                        let mut flist = fetch_subresource_files(e)?;
                        if let Some(ref flt) = flt_low {
                            flist.retain(|f| {
                                f.url.to_ascii_lowercase().contains(flt)
                                    || e.title.to_ascii_lowercase().contains(flt)
                            });
                        }
                        let d = done_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if d.is_multiple_of(25) || d == total_fe {
                            log_line(&format!("Inventory: {d}/{total_fe} sub-resource(s)"));
                        }
                        Ok((e.title.clone(), flist))
                    })
                    .collect()
            });
            let mut entries_files: BTreeMap<String, Vec<FileEntry>> =
                raw_inv?.into_iter().collect();

            // 6. Layer-by-layer vector selection (with exact byte sizes)
            let mut layer_sizes: BTreeMap<String, Option<u64>> = BTreeMap::new();
            for flist in entries_files.values() {
                for f in flist {
                    if let Some(ref lname) = f.layer_name {
                        let slot = layer_sizes.entry(lname.clone()).or_insert(None);
                        if let Some(len) = f.length {
                            *slot = Some(slot.unwrap_or(0).saturating_add(len));
                        }
                    }
                }
            }

            if layer_sizes.len() > 1 {
                if cli.layers.is_none() {
                    let Some(picked) = choose_layers_interactive(&layer_sizes) else {
                        if cli.resource.is_some() {
                            return Ok(());
                        }
                        continue;
                    };
                    selected_layers = picked;
                }
                if !selected_layers.is_empty() {
                    let wanted: Vec<String> = selected_layers
                        .iter()
                        .map(|s| s.to_ascii_lowercase())
                        .collect();
                    for flist in entries_files.values_mut() {
                        flist.retain(|f| match &f.layer_name {
                            None => true,
                            Some(ln) => wanted.iter().any(|w| ln == w || ln.contains(w)),
                        });
                    }
                }
            } else if res.category == "vectoriel" && layer_sizes.is_empty() && cli.layers.is_none()
            {
                let has_gpkg = entries_files
                    .keys()
                    .any(|t| t.to_ascii_uppercase().contains("GPKG"));
                let has_layer_fmt = meta.formats.iter().any(|f| {
                    LAYER_BY_LAYER_FORMATS.contains(&f.term.to_ascii_lowercase().as_str())
                });
                if has_gpkg {
                    println!(
                        "\nNote: this format is a monolithic GeoPackage (.gpkg) containing all layers in one SQLite file."
                    );
                    if has_layer_fmt {
                        println!(
                            "Tip: go back [b] and choose GeoParquet or FlatGeoBuf to select individual layers with exact sizes!"
                        );
                    }
                } else if let Some(raw_l) = prompt_line(
                    "\nVector .7z archive(s) - filter on extraction by layer name (e.g. bati | hydro | batiment,reservoir | Enter=all): ",
                ) {
                    if !raw_l.is_empty() {
                        selected_layers = expand_layer_selection(&raw_l);
                    }
                }
            }

            // 7. Summary with exact volume & disk-space check
            archive_urls = entries_files
                .iter()
                .filter(|(_, fl)| !fl.is_empty())
                .map(|(t, fl)| (t.clone(), fl.iter().map(|f| f.url.clone()).collect()))
                .collect();
            let file_sizes: HashMap<&str, Option<u64>> = entries_files
                .values()
                .flatten()
                .map(|f| (f.url.as_str(), f.length))
                .collect();
            for (url, size) in &file_sizes {
                file_sizes_api.insert(url.to_string(), *size);
            }
            titles = archive_urls.keys().cloned().collect();
            let total_files: usize = archive_urls.values().map(Vec::len).sum();
            let known_bytes: u64 = file_sizes.values().filter_map(|&v| v).sum();
            let unknown_count: usize = file_sizes.values().filter(|v| v.is_none()).count();
            let free_disk = free_disk_bytes(&base_dir);

            println!("\n=====================================================================");
            println!("  Resource        : {} ({})", res.name, res.title);
            println!(
                "  Format          : {}",
                chosen_fmt
                    .as_ref()
                    .map(|f| f.term.as_str())
                    .unwrap_or("all")
            );
            println!(
                "  Sub-resources   : {}  ({total_files} file(s))",
                titles.len()
            );
            if !selected_layers.is_empty() {
                println!("  Layers          : {}", selected_layers.join(", "));
            }
            println!(
                "  Exact volume    : {}{}",
                format_bytes(Some(known_bytes)),
                if unknown_count > 0 {
                    format!(" (+ {unknown_count} file(s) without API size)")
                } else {
                    String::new()
                }
            );
            if let Some(fd) = free_disk {
                println!(
                    "  Free disk space : {} on {}",
                    format_bytes(Some(fd)),
                    base_dir.display()
                );
                if known_bytes > fd {
                    println!(
                        "  WARNING         : volume ({}) exceeds free disk space ({})!",
                        format_bytes(Some(known_bytes)),
                        format_bytes(Some(fd))
                    );
                }
            }
            println!("  Destination     : {}", candidate_out.display());
            println!("=====================================================================");

            if !cli.yes {
                let confirm = prompt_line("Start download? [Y/n/b=back]: ")
                    .unwrap_or_else(|| "n".to_string())
                    .to_ascii_lowercase();
                if matches!(confirm.as_str(), "b" | "r" | "back" | "retour") {
                    if cli.resource.is_some() {
                        return Ok(());
                    }
                    continue;
                }
                if matches!(confirm.as_str(), "n" | "no" | "non") {
                    log_line("Download cancelled.");
                    return Ok(());
                }
            }

            selected = Some(res);
            output_dir = Some(candidate_out);
            break;
        }
    }

    let selected = selected.expect("selected resource");
    let output_dir = output_dir.expect("output directory");
    let archive_dir = output_dir.join("archives");
    let extract_dir = output_dir.join("extrait");
    let geotiff_dir = output_dir.join("geotiff_float32_gris");
    std::fs::create_dir_all(&archive_dir)?;
    std::fs::create_dir_all(&extract_dir)?;

    let session_file = session_file.unwrap_or_else(|| output_dir.join(".download-session.json"));
    if resumed_data.is_none() {
        queue.clear();
        for title in &titles {
            let urls = &archive_urls[title];
            let paths = local_archive_paths(title, urls, &archive_dir);
            for (u, p) in urls.iter().zip(paths.iter()) {
                queue.push(QueueItem {
                    title: title.clone(),
                    url: u.clone(),
                    path: p.to_string_lossy().into_owned(),
                });
            }
        }
        save_session(
            &session_file,
            &selected,
            &output_dir,
            &archive_urls,
            &queue,
            &selected_layers,
        )?;
        log_line(&format!("Session queue saved: {} file(s).", queue.len()));
    }

    let pending_titles: HashSet<String> = queue.iter().map(|q| q.title.clone()).collect();
    let is_mnt = selected.category == "mnt_altimetrie";
    if is_mnt {
        if let Err(e) = ensure_french_geoids(&geoid_dir, connections, parallel_downloads) {
            log_line(&format!(
                "Warning: could not download missing geoid grids into '{}': {e}",
                geoid_dir.display()
            ));
        }
    }
    let is_raster_img = matches!(
        selected.category.as_str(),
        "ortho_imagerie" | "cartes_raster"
    );
    let flat_raster_dir = output_dir.join(if selected.category == "ortho_imagerie" {
        "jp2"
    } else {
        "rasters"
    });

    // Asynchronous post-processing thread: extracts/flattens/converts delivery N while aria2c downloads N+1
    let shared_queue = Arc::new(Mutex::new(queue));
    let worker_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let max_in_flight = active_pipeline
        .as_ref()
        .and_then(|p| p.job.max_in_flight_departments);
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, rx) = sync_channel::<Option<(String, Vec<String>, Vec<PathBuf>)>>(
        max_in_flight.unwrap_or(1).max(1),
    );

    let pp_handle = {
        let q_arc = Arc::clone(&shared_queue);
        let err_arc = Arc::clone(&worker_err);
        let sel_c = selected.clone();
        let out_c = output_dir.clone();
        let sf_c = session_file.clone();
        let ext_c = extract_dir.clone();
        let gtf_c = geotiff_dir.clone();
        let flat_c = flat_raster_dir.clone();
        let urls_c = archive_urls.clone();
        let layers_c = selected_layers.clone();
        let pipe_c = active_pipeline.clone();
        let in_flight_c = Arc::clone(&in_flight);

        std::thread::Builder::new()
            .name("ign-postprocess".to_string())
            .spawn(move || {
                while let Ok(Some((j_title, j_urls, j_paths))) = rx.recv() {
                    let res: Result<()> = (|| {
                        if let Some(ref pipe) = pipe_c {
                            let done = pipe
                                .state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .completed_departments
                                .contains(&j_title);
                            if done {
                                log_line(&format!(
                                    "[pipeline:{}] Skipping already-processed department {j_title}.",
                                    pipe.job.name
                                ));
                                remove_after_success(&j_paths, &format!("archives {j_title}"));
                                let snapshot = {
                                    let mut q = q_arc.lock().unwrap_or_else(|e| e.into_inner());
                                    q.retain(|item| item.title != j_title);
                                    q.clone()
                                };
                                save_session(&sf_c, &sel_c, &out_c, &urls_c, &snapshot, &layers_c)?;
                                return Ok(());
                            }
                        }

                        let marker = ext_c.join(&j_title).join(".extraction-complete");
                        if !marker.exists() {
                            let layer_slice = if !is_mnt && !is_raster_img && !layers_c.is_empty() {
                                Some(layers_c.as_slice())
                            } else {
                                None
                            };
                            if let Err(e) = extract_archive(
                                &j_title,
                                &j_paths,
                                &ext_c,
                                is_mnt,
                                layer_slice,
                                is_raster_img,
                            ) {
                                let dest = ext_c.join(&j_title);
                                if dest.exists() {
                                    let _ = std::fs::remove_dir_all(&dest);
                                }
                                for p in &j_paths {
                                    let _ = std::fs::remove_file(p);
                                }
                                let snapshot = {
                                    let _sl = session_lock().lock().unwrap_or_else(|e| e.into_inner());
                                    let mut q = q_arc.lock().unwrap_or_else(|e| e.into_inner());
                                    q.retain(|item| item.title != j_title);
                                    for (u, p) in j_urls.iter().zip(j_paths.iter()) {
                                        q.push(QueueItem {
                                            title: j_title.clone(),
                                            url: u.clone(),
                                            path: p.to_string_lossy().into_owned(),
                                        });
                                    }
                                    q.clone()
                                };
                                let _ = save_session(
                                    &sf_c, &sel_c, &out_c, &urls_c, &snapshot, &layers_c,
                                );
                                log_line(&format!(
                                    "Extraction failed for {j_title}: volumes removed and re-queued."
                                ));
                                return Err(e);
                            }
                        }

                        let dept_raw_dir = if is_mnt {
                            let cur_ext = ext_c.join(&j_title);
                            let target_gtf = if pipe_c.is_some() {
                                let d = gtf_c.join(&j_title);
                                std::fs::create_dir_all(&d)?;
                                d
                            } else {
                                gtf_c.clone()
                            };
                            let outputs = convert_to_geotiff(
                                &cur_ext,
                                &target_gtf,
                                &j_title,
                                convert_workers,
                            )?;
                            if !outputs.is_empty() {
                                log_line(&format!(
                                    "{} DEM GeoTIFF(s) validated for {j_title}.",
                                    outputs.len()
                                ));
                                remove_after_success(&j_paths, &format!("DEM archives {j_title}"));
                                remove_after_success(
                                    &[cur_ext],
                                    &format!("DEM temp extract {j_title}"),
                                );
                            } else {
                                remove_after_success(&j_paths, &format!("archives {j_title}"));
                            }
                            target_gtf
                        } else if is_raster_img {
                            let cur_ext = ext_c.join(&j_title);
                            let target_flat = if pipe_c.is_some() {
                                let d = flat_c.join(&j_title);
                                std::fs::create_dir_all(&d)?;
                                d
                            } else {
                                flat_c.clone()
                            };
                            let moved = flatten_rasters(&cur_ext, &target_flat, &j_title)?;
                            log_line(&format!(
                                "{moved} raster tile(s) flattened into '{}/' ({j_title}).",
                                target_flat.file_name().and_then(|n| n.to_str()).unwrap_or("jp2")
                            ));
                            remove_after_success(&j_paths, &format!("raster archives {j_title}"));
                            remove_after_success(
                                &[cur_ext],
                                &format!("raster temp extract {j_title}"),
                            );
                            target_flat
                        } else {
                            remove_after_success(&j_paths, &format!("archives {j_title}"));
                            ext_c.join(&j_title)
                        };

                        if let Some(ref pipe) = pipe_c {
                            let dept_bytes = pipeline_runner::dir_size_bytes(&dept_raw_dir);
                            pipe.cumulative_raw_bytes
                                .fetch_add(dept_bytes, Ordering::Relaxed);
                            let mut vars = pipe.base_vars();
                            vars.insert("dept", j_title.clone());
                            vars.insert(
                                "dept_raw_dir",
                                dept_raw_dir.to_string_lossy().into_owned(),
                            );
                            match pipeline_runner::run_hooks(
                                "on_department",
                                &pipe.job.hooks.on_department,
                                &vars,
                            ) {
                                Ok(()) => {
                                    let mut st = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
                                    st.completed_departments.insert(j_title.clone());
                                    st.save(&pipe.state_path)?;
                                    if !pipe.job.keep_raw && dept_raw_dir.exists() {
                                        remove_after_success(
                                            std::slice::from_ref(&dept_raw_dir),
                                            &format!("pipeline raw {j_title}"),
                                        );
                                    }
                                }
                                Err(e) => {
                                    vars.insert("error", format!("{e:#}"));
                                    let _ = pipeline_runner::run_hooks(
                                        "on_department_error",
                                        &pipe.job.hooks.on_department_error,
                                        &vars,
                                    );
                                    if !pipe.job.continue_on_error {
                                        return Err(e);
                                    }
                                }
                            }
                        }

                        let snapshot = {
                            let mut q = q_arc.lock().unwrap_or_else(|e| e.into_inner());
                            q.retain(|item| item.title != j_title);
                            q.clone()
                        };
                        save_session(&sf_c, &sel_c, &out_c, &urls_c, &snapshot, &layers_c)?;
                        Ok(())
                    })();

                    if let Err(e) = res {
                        let mut eg = err_arc.lock().unwrap_or_else(|e| e.into_inner());
                        if eg.is_none() {
                            *eg = Some(format!("{e:#}"));
                        }
                        if pipe_c
                            .as_ref()
                            .and_then(|p| p.job.max_in_flight_departments)
                            .is_some()
                        {
                            in_flight_c.fetch_sub(1, Ordering::Relaxed);
                        }
                        break;
                    }
                    if pipe_c
                        .as_ref()
                        .and_then(|p| p.job.max_in_flight_departments)
                        .is_some()
                    {
                        in_flight_c.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            })?
    };

    let mut downloaded_total = 0u64;
    let mut main_err: Option<anyhow::Error> = None;

    // --- Pré-calcul des chemins d'archives attendus (+ tailles API quand connues) ---
    for title in &titles {
        let urls = &archive_urls[title];
        let paths = local_archive_paths(title, urls, &archive_dir);
        for (u, p) in urls.iter().zip(paths.iter()) {
            expected.push((p.clone(), file_sizes_api.get(u.as_str()).copied().flatten()));
        }
    }
    let prog_expected = expected;
    let prog_started = Instant::now();
    let prog_min_speed = cli.min_speed;

    // --- Progression logging thread (elapsed, ETA, loaded/total GB, every 10s, single line) ---
    let stop_progress = Arc::new(AtomicBool::new(false));
    let progress_stop = Arc::clone(&stop_progress);

    let progress_handle = std::thread::Builder::new()
        .name("ign-progress".to_string())
        .spawn(move || {
            // Remember sizes of files that completed and were later cleaned up by post-processing.
            let mut completed_sizes: HashMap<PathBuf, u64> = HashMap::new();
            let mut samples: VecDeque<(Instant, u64)> = VecDeque::with_capacity(6);
            let mut last_low_speed_warn: Option<Instant> = None;

            while !progress_stop.load(Ordering::Relaxed) {
                let mut loaded_count = 0usize;
                let mut loaded_bytes = 0u64;
                let mut total_bytes = 0u64;
                let mut total_count = 0usize;

                for (path, api_size) in &prog_expected {
                    total_count += 1;
                    let partial = PathBuf::from(format!("{}.aria2", path.display()));
                    let is_complete = path.is_file() && !partial.exists();

                    if is_complete {
                        if let Ok(m) = path.metadata() {
                            let sz = m.len();
                            if sz > 0 {
                                completed_sizes.insert(path.clone(), sz);
                            }
                        }
                    }

                    if let Some(&done_sz) = completed_sizes.get(path) {
                        loaded_bytes = loaded_bytes.saturating_add(done_sz);
                        loaded_count += 1;
                        total_bytes = total_bytes.saturating_add(done_sz);
                    } else if path.is_file() {
                        // In-flight download: include bytes already written to disk.
                        let on_disk = path.metadata().map(|m| m.len()).unwrap_or(0);
                        let capped = api_size.map_or(on_disk, |s| on_disk.min(s));
                        loaded_bytes = loaded_bytes.saturating_add(capped);
                        if let Some(s) = api_size {
                            total_bytes = total_bytes.saturating_add(*s);
                        }
                    } else if let Some(s) = api_size {
                        total_bytes = total_bytes.saturating_add(*s);
                    }
                }

                let now = Instant::now();
                samples.push_back((now, loaded_bytes));
                while samples.len() > 4 {
                    samples.pop_front();
                }

                let elapsed = prog_started.elapsed().as_secs_f64().max(0.001);
                let (window_dt, window_bytes) = if let Some(&(t0, b0)) = samples.front() {
                    let dt = now.duration_since(t0).as_secs_f64();
                    if dt >= 5.0 {
                        (dt, loaded_bytes.saturating_sub(b0))
                    } else {
                        (elapsed, loaded_bytes)
                    }
                } else {
                    (elapsed, loaded_bytes)
                };
                let speed = window_bytes as f64 / window_dt.max(0.001);
                let pct = if total_bytes > 0 {
                    loaded_bytes as f64 / total_bytes as f64 * 100.0
                } else {
                    0.0
                };
                let eta_secs = if speed > 0.0 && total_bytes as f64 > loaded_bytes as f64 {
                    (total_bytes as f64 - loaded_bytes as f64) / speed
                } else {
                    0.0
                };
                let e_h = (eta_secs / 3600.0) as u64;
                let e_m = ((eta_secs % 3600.0) / 60.0) as u64;
                let e_s = (eta_secs % 60.0) as u64;
                let x_h = (elapsed / 3600.0) as u64;
                let x_m = ((elapsed % 3600.0) / 60.0) as u64;
                let x_s = (elapsed % 60.0) as u64;
                let total_gb = total_bytes / 1_073_741_824;
                let loaded_gb = loaded_bytes / 1_073_741_824;
                print!(
                    "\r[Téléchargement {:02}:{:02}:{:02} | ETA {:02}:{:02}:{:02} | {}/{} fichiers | {}/{} Go ({:.1}%) | {:.1} Mo/s]",
                    x_h, x_m, x_s,
                    e_h, e_m, e_s,
                    loaded_count, total_count,
                    loaded_gb, total_gb, pct,
                    speed / 1_048_576.0
                );
                let _ = std::io::stdout().flush();

                if prog_min_speed > 0.0
                    && window_dt >= 25.0
                    && speed > 0.0
                    && speed / 1_048_576.0 < prog_min_speed
                    && last_low_speed_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                {
                    log_line(&format!(
                        "Low rolling download speed ({:.2} Mo/s < {:.2} Mo/s)",
                        speed / 1_048_576.0,
                        prog_min_speed
                    ));
                    last_low_speed_warn = Some(now);
                }

                std::thread::sleep(Duration::from_secs(10));
            }
            println!();
        })?;

    // Build global queue of all pending deliveries so aria2c keeps all `-j` slots busy
    // across departments without restarting between titles.
    struct DeliveryJob {
        title: String,
        urls: Vec<String>,
        paths: Vec<PathBuf>,
        dispatched: bool,
    }

    let mut deliveries: Vec<DeliveryJob> = Vec::new();
    let mut all_pairs: Vec<(String, PathBuf)> = Vec::new();
    for title in &titles {
        let Some(urls) = archive_urls.get(title) else {
            continue;
        };
        if urls.is_empty() {
            continue;
        }
        if resumed_data.is_some() && !pending_titles.contains(title) {
            continue;
        }
        if let Some(ref pipe) = active_pipeline {
            let already_done = pipe
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .completed_departments
                .contains(title);
            if already_done {
                continue;
            }
        }
        let paths = local_archive_paths(title, urls, &archive_dir);
        for (u, p) in urls.iter().zip(paths.iter()) {
            all_pairs.push((u.clone(), p.clone()));
        }
        deliveries.push(DeliveryJob {
            title: title.clone(),
            urls: urls.clone(),
            paths,
            dispatched: false,
        });
    }

    log_line(&format!(
        "Queued {} delivery(ies) ({} file(s)) for pipelined download (-j {parallel_downloads} -x {connections}).",
        deliveries.len(),
        all_pairs.len()
    ));

    let mut dispatch_ready = |blocking: bool| {
        for job in &mut deliveries {
            if job.dispatched {
                continue;
            }
            if worker_err
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
            {
                break;
            }
            let ready = job.urls.iter().zip(job.paths.iter()).all(|(u, p)| {
                let api_sz = file_sizes_api.get(u.as_str()).copied().flatten();
                is_file_download_complete(p, api_sz)
            });
            if !ready {
                continue;
            }
            let payload = Some((job.title.clone(), job.urls.clone(), job.paths.clone()));
            if blocking {
                if tx.send(payload).is_ok() {
                    job.dispatched = true;
                }
            } else {
                match tx.try_send(payload) {
                    Ok(()) => {
                        job.dispatched = true;
                    }
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        // Post-processing thread is busy; retry on the next tick.
                        break;
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        }
    };

    if let Some(limit) = max_in_flight {
        log_line(&format!(
            "[pipeline] Sliding-window mode active: max_in_flight_departments = {limit}"
        ));
        for job in &mut deliveries {
            while in_flight.load(Ordering::Relaxed) >= limit {
                if worker_err
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            if worker_err
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
            {
                break;
            }
            in_flight.fetch_add(1, Ordering::Relaxed);
            let pairs: Vec<(String, PathBuf)> = job
                .urls
                .iter()
                .cloned()
                .zip(job.paths.iter().cloned())
                .collect();
            match download_batch_with_tick(&pairs, connections, parallel_downloads, None, || {}) {
                Ok(pipeline::DownloadBatchResult::Completed(added)) => {
                    downloaded_total = downloaded_total.saturating_add(added);
                    if tx
                        .send(Some((
                            job.title.clone(),
                            job.urls.clone(),
                            job.paths.clone(),
                        )))
                        .is_ok()
                    {
                        job.dispatched = true;
                    }
                }
                Ok(pipeline::DownloadBatchResult::Skipped) => {
                    in_flight.fetch_sub(1, Ordering::Relaxed);
                }
                Err(e) => {
                    in_flight.fetch_sub(1, Ordering::Relaxed);
                    main_err = Some(e);
                    break;
                }
            }
        }
    } else {
        match download_batch_with_tick(&all_pairs, connections, parallel_downloads, None, || {
            dispatch_ready(false);
        }) {
            Ok(pipeline::DownloadBatchResult::Completed(added)) => {
                downloaded_total = downloaded_total.saturating_add(added);
            }
            Ok(pipeline::DownloadBatchResult::Skipped) => {}
            Err(e) => {
                main_err = Some(e);
            }
        }

        if main_err.is_none() {
            dispatch_ready(true);
        }
    }
    if let Some(ref e) = *worker_err.lock().unwrap_or_else(|e| e.into_inner()) {
        if main_err.is_none() {
            main_err = Some(anyhow!("Post-processing error: {e}"));
        }
    }

    let _ = tx.send(None);
    stop_progress.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();
    let _ = pp_handle.join();

    if let Some(e) = main_err {
        return Err(e);
    }
    if let Some(ref e) = *worker_err.lock().unwrap_or_else(|e| e.into_inner()) {
        return Err(anyhow!("Post-processing error: {e}"));
    }

    log_line(&format!(
        "Download complete: +{} in {}",
        format_bytes(Some(downloaded_total)),
        output_dir.display()
    ));
    let queue_empty = shared_queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    if queue_empty && session_file.exists() {
        let _ = std::fs::remove_file(&session_file);
        log_line("Session complete; resume file removed.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_geoid_grid_from_toml() {
        let dir = std::env::temp_dir().join(format!("ign_toml_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cesium-tiler.toml");
        std::fs::write(&p, "[paths]\ngeoid_grid = \"./custom_geoids\" # comment\n").unwrap();
        assert_eq!(
            read_geoid_grid_from_toml(&p),
            Some(PathBuf::from("./custom_geoids"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
