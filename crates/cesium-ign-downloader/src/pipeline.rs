//! Download, extraction, flattening, DEM GeoTIFF conversion, and atomic session persistence.

use crate::api::{format_bytes, log_line, url_decode, Resource, USER_AGENT};
use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const DIRECT_KEEP_EXTS: &[&str] = &[
    "parquet", "gpkg", "fgb", "jp2", "tif", "tiff", "laz", "las", "pmtiles", "geojson", "csv",
    "pdf",
];

/// One queued file in `.download-session.json` (compatible with legacy IGNData.py sessions).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItem {
    pub title: String,
    pub url: String,
    pub path: String,
}

/// Resumable download session document written atomically to `<output_dir>/.download-session.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSession {
    pub resource_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub details: String,
    #[serde(default = "default_cat")]
    pub category: String,
    pub output_dir: String,
    #[serde(default)]
    pub selected_layers: Vec<String>,
    #[serde(default)]
    pub archive_urls: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub queue: Vec<QueueItem>,
}

fn default_cat() -> String {
    "vectoriel".to_string()
}

pub fn session_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Discover unfinished `.download-session.json` files inside `base_dir`.
pub fn find_sessions(base_dir: &Path) -> Vec<(PathBuf, DownloadSession)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(base_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name != "RGE_ALTI_5m" && !name.starts_with("donnees_") {
            continue;
        }
        let sf = dir.join(".download-session.json");
        if !sf.is_file() {
            continue;
        }
        match std::fs::read_to_string(&sf)
            .ok()
            .and_then(|s| serde_json::from_str::<DownloadSession>(&s).ok())
        {
            Some(doc) => out.push((sf, doc)),
            None => log_line(&format!(
                "Ignoring unreadable session file: {}",
                sf.display()
            )),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Atomically persist `.download-session.json` with `fsync` + rename.
pub fn save_session(
    path: &Path,
    resource: &Resource,
    output_dir: &Path,
    archive_urls: &BTreeMap<String, Vec<String>>,
    queue: &[QueueItem],
    selected_layers: &[String],
) -> Result<()> {
    let _guard = session_lock().lock().unwrap_or_else(|e| e.into_inner());
    let abs_out = std::fs::canonicalize(output_dir).unwrap_or_else(|_| output_dir.to_path_buf());
    let doc = DownloadSession {
        resource_name: resource.name.clone(),
        title: resource.title.clone(),
        details: resource.details(),
        category: resource.category.clone(),
        output_dir: abs_out.to_string_lossy().into_owned(),
        selected_layers: selected_layers.to_vec(),
        archive_urls: archive_urls.clone(),
        queue: queue.to_vec(),
    };
    let json = serde_json::to_string_pretty(&doc)?;
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session")
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Return free disk space in bytes on the filesystem containing `path`.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let probe = if path.exists() {
            path
        } else {
            path.parent().unwrap_or_else(|| Path::new("."))
        };
        let c_path = std::ffi::CString::new(probe.to_str()?).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } == 0 {
            Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
        } else {
            None
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Locate an executable on `$PATH`.
pub fn which_bin(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Compute local archive file paths for one sub-resource's URLs.
pub fn local_archive_paths(title: &str, urls: &[String], archive_dir: &Path) -> Vec<PathBuf> {
    urls.iter()
        .map(|url| {
            let remote = url_decode(url.rsplit('/').next().unwrap_or("file"));
            let low = remote.to_ascii_lowercase();
            if let Some(pos) = low.find(".7z") {
                let suffix = &remote[pos + 3..];
                archive_dir.join(format!("{title}.7z{suffix}"))
            } else {
                archive_dir.join(remote)
            }
        })
        .collect()
}

fn file_size_if_exists(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn is_completed_download(dest: &Path) -> bool {
    let partial = PathBuf::from(format!("{}.aria2", dest.display()));
    dest.exists() && file_size_if_exists(dest) > 0 && !partial.exists()
}

/// Public wrapper so the orchestrator can detect completed files while `aria2c` is still running.
pub fn is_file_download_complete(dest: &Path, expected_size: Option<u64>) -> bool {
    if !is_completed_download(dest) {
        return false;
    }
    match expected_size {
        Some(sz) if sz > 0 => file_size_if_exists(dest) >= sz,
        _ => true,
    }
}

/// Server-advertised HTTP rate-limit policy parsed from response headers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RateLimitInfo {
    per_sec: Option<u64>,
    burst: Option<u64>,
    retry_after: Option<u64>,
}

fn parse_rate_limit_headers(headers: &str) -> RateLimitInfo {
    let mut info = RateLimitInfo::default();
    for line in headers.lines() {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let k = name.trim().to_ascii_lowercase();
        let v = val.trim();
        let first_num = v
            .split([',', ';', ' '])
            .next()
            .and_then(|s| s.parse::<u64>().ok());
        match k.as_str() {
            "x-ratelimit-limit-second" => {
                if let Some(n) = first_num {
                    info.per_sec = Some(info.per_sec.map_or(n, |cur| cur.min(n)));
                }
            }
            "ratelimit-limit" => {
                if let Some(n) = first_num {
                    info.burst = Some(n);
                }
            }
            "retry-after" => {
                if let Some(n) = first_num {
                    info.retry_after = Some(n);
                }
            }
            _ => {}
        }
    }
    info
}

fn probe_rate_limit(url: &str) -> RateLimitInfo {
    let Ok(out) = Command::new("curl")
        .args([
            "-sI",
            "-L",
            "--max-time",
            "8",
            "--connect-timeout",
            "5",
            "-A",
            USER_AGENT,
            url,
        ])
        .output()
    else {
        return RateLimitInfo::default();
    };
    if !out.status.success() {
        return RateLimitInfo::default();
    }
    parse_rate_limit_headers(&String::from_utf8_lossy(&out.stdout))
}

/// Choose `(max_concurrent_downloads, connections_per_server)` for `aria2c`,
/// adapting automatically to server rate-limit headers and observed HTTP 429s.
fn adapt_concurrency(
    attempt: usize,
    remaining_len: usize,
    connections: usize,
    parallel_downloads: usize,
    rate: &RateLimitInfo,
    had_429: bool,
) -> (usize, usize) {
    let (mut j, mut x) = aria2_concurrency(attempt, remaining_len, connections, parallel_downloads);
    if let Some(rps) = rate.per_sec {
        if rps <= 2 {
            j = j.min(2).min(remaining_len.max(1)).max(1);
            let burst = rate.burst.unwrap_or(4).clamp(1, 10) as usize;
            x = x.min((burst / j).max(1)).clamp(1, 2);
        } else {
            let max_total = (rps as usize).saturating_mul(2).max(4);
            while j * x > max_total && x > 1 {
                x -= 1;
            }
            while j * x > max_total && j > 1 {
                j -= 1;
            }
        }
    }
    if had_429 {
        j = j.min(2).min(remaining_len.max(1)).max(1);
        x = 1;
    }
    (j, x)
}

/// Choose `(max_concurrent_downloads, connections_per_server)` for `aria2c` with graceful backoff on retries.
fn aria2_concurrency(
    attempt: usize,
    remaining_len: usize,
    connections: usize,
    parallel_downloads: usize,
) -> (usize, usize) {
    let max_j = parallel_downloads.max(1).min(remaining_len.max(1));
    let max_x = connections.clamp(1, 16);
    match attempt {
        1 => (max_j.clamp(1, 8), max_x),
        2 => (max_j.div_ceil(2).clamp(1, 4), max_x.div_ceil(2).clamp(1, 8)),
        3 | 4 => (1, max_x.div_ceil(4).clamp(1, 4)),
        _ => (1, 1),
    }
}

/// Result of a download batch: either completed with the byte count, or skipped
/// because the user requested to move on (e.g. low speed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadBatchResult {
    Completed(u64),
    Skipped,
}

/// Download a batch of `(url, dest)` files using `aria2c` (with anti-HTTP 429 progressive backoff)
/// or `curl -L -C -` fallback when `aria2c` is not installed.
/// If `skip_signal` is provided and becomes true, the aria2c process is killed and
/// `DownloadBatchResult::Skipped` is returned so the caller can move to the next title.
pub fn download_batch(
    items: &[(String, PathBuf)],
    connections: usize,
    parallel_downloads: usize,
    skip_signal: Option<Arc<AtomicBool>>,
) -> Result<DownloadBatchResult> {
    download_batch_with_tick(items, connections, parallel_downloads, skip_signal, || {})
}

/// Like [`download_batch`], but invokes `on_tick` roughly once per second while `aria2c` runs
/// (or after each `curl` file) so callers can dispatch completed deliveries immediately.
pub fn download_batch_with_tick<F: FnMut()>(
    items: &[(String, PathBuf)],
    connections: usize,
    parallel_downloads: usize,
    skip_signal: Option<Arc<AtomicBool>>,
    mut on_tick: F,
) -> Result<DownloadBatchResult> {
    let mut pending: Vec<(String, PathBuf)> = Vec::new();
    let mut initial_sizes: Vec<u64> = Vec::new();

    for (url, dest) in items {
        if is_completed_download(dest) {
            log_line(&format!(
                "Already downloaded: {} ({})",
                dest.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                format_bytes(Some(file_size_if_exists(dest)))
            ));
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        initial_sizes.push(file_size_if_exists(dest));
        pending.push((url.clone(), dest.clone()));
    }

    if pending.is_empty() {
        return Ok(DownloadBatchResult::Completed(0));
    }

    let started = Instant::now();
    if let Some(aria2c) = which_bin("aria2c") {
        let rate_info = probe_rate_limit(&pending[0].0);
        if rate_info.per_sec.is_some() || rate_info.burst.is_some() {
            log_line(&format!(
                "Server rate-limit detected (limit/s={:?}, burst={:?}) — adapting aria2c concurrency automatically.",
                rate_info.per_sec, rate_info.burst
            ));
        }
        if let Some(ra) = rate_info.retry_after {
            let wait = ra.min(60);
            if wait > 0 {
                log_line(&format!(
                    "Server requested Retry-After: {wait}s before starting..."
                ));
                std::thread::sleep(Duration::from_secs(wait));
            }
        }

        let max_attempts = 100usize;
        let mut remaining = pending.clone();
        let mut had_429 = false;
        for attempt in 1..=max_attempts {
            remaining.retain(|(_, dest)| !is_completed_download(dest));
            if remaining.is_empty() {
                break;
            }

            // Check skip signal before starting a new attempt
            if skip_signal
                .as_ref()
                .is_some_and(|s| s.load(Ordering::Relaxed))
            {
                log_line("Download interrupted by low speed — moving to next title.");
                return Ok(DownloadBatchResult::Skipped);
            }

            let (j, x) = adapt_concurrency(
                attempt,
                remaining.len(),
                connections,
                parallel_downloads,
                &rate_info,
                had_429,
            );

            log_line(&format!(
                "aria2c download (attempt {}): {} file(s) (-j {} -x {} -s {}, max {} retries)...",
                attempt,
                remaining.len(),
                j,
                x,
                x,
                max_attempts
            ));

            let list_path = std::env::temp_dir().join(format!(
                "ign_aria2_{}_{}.txt",
                std::process::id(),
                attempt
            ));
            {
                let mut f = std::fs::File::create(&list_path)?;
                for (url, dest) in &remaining {
                    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
                    let out = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
                    writeln!(f, "{url}\n  dir={}\n  out={out}", dir.display())?;
                }
            }

            let mut child = Command::new(&aria2c)
                .args([
                    format!("--input-file={}", list_path.display()),
                    format!("--max-concurrent-downloads={j}"),
                    "--continue=true".to_string(),
                    "--allow-overwrite=false".to_string(),
                    "--auto-file-renaming=false".to_string(),
                    "--file-allocation=none".to_string(),
                    format!("--max-connection-per-server={x}"),
                    format!("--split={x}"),
                    "--min-split-size=4M".to_string(),
                    "--stream-piece-selector=geom".to_string(),
                    "--disk-cache=64M".to_string(),
                    "--max-tries=15".to_string(),
                    "--retry-wait=5".to_string(),
                    "--timeout=90".to_string(),
                    "--connect-timeout=20".to_string(),
                    format!("--user-agent={USER_AGENT}"),
                    "--show-console-readout=false".to_string(),
                    "--summary-interval=0".to_string(),
                    "--console-log-level=warn".to_string(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("Failed to execute aria2c")?;

            let stderr_tail: Arc<Mutex<VecDeque<String>>> =
                Arc::new(Mutex::new(VecDeque::with_capacity(8)));
            let stderr_handle = child.stderr.take().map(|err_pipe| {
                let tail_arc = Arc::clone(&stderr_tail);
                std::thread::spawn(move || {
                    let reader = BufReader::new(err_pipe);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(mut q) = tail_arc.lock() {
                            if q.len() == 8 {
                                q.pop_front();
                            }
                            q.push_back(trimmed);
                        }
                    }
                })
            });

            // Wait for aria2c to finish, polling every second for completion dispatch & skip signal.
            let mut finished = false;
            let mut success = false;
            while !finished {
                on_tick();
                if skip_signal
                    .as_ref()
                    .is_some_and(|s| s.load(Ordering::Relaxed))
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&list_path);
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    log_line("Download interrupted by low speed — killing aria2c and moving on.");
                    return Ok(DownloadBatchResult::Skipped);
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        finished = true;
                        success = status.success();
                    }
                    Ok(None) => {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    Err(e) => {
                        finished = true;
                        success = false;
                        log_line(&format!("aria2c wait error: {e}"));
                    }
                }
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(&list_path);
            on_tick();

            if success {
                break;
            }
            if let Ok(q) = stderr_tail.lock() {
                for line in q.iter() {
                    if line.contains("429")
                        || line.to_ascii_lowercase().contains("too many requests")
                        || line.to_ascii_lowercase().contains("rate limit")
                    {
                        had_429 = true;
                    }
                    log_line(&format!("aria2c: {line}"));
                }
            }
            let is_patient = skip_signal.is_none();
            let wait_s = if attempt < 5 {
                15u64
            } else {
                (60u64 * 2u64.saturating_pow((attempt - 5).saturating_sub(1) as u32)).clamp(60, 600)
            };
            if is_patient {
                log_line(&format!(
                    "aria2c interrupted (likely HTTP 429/timeout) — retrying in {wait_s}s (patient mode, will wait until done)..."
                ));
            } else if attempt < max_attempts {
                log_line(&format!(
                    "aria2c interrupted (likely HTTP 429/timeout) — retrying in {wait_s}s..."
                ));
            } else {
                log_line(&format!(
                    "aria2c failed after {max_attempts} attempts for this batch — skipping, remains queued."
                ));
                return Ok(DownloadBatchResult::Skipped);
            }
            // Sleep in small chunks so the skip signal is responsive.
            let mut slept = 0u64;
            while slept < wait_s {
                if skip_signal
                    .as_ref()
                    .is_some_and(|s| s.load(Ordering::Relaxed))
                {
                    log_line("Download interrupted by low speed during retry wait — moving on.");
                    return Ok(DownloadBatchResult::Skipped);
                }
                let step = Duration::from_secs(1).min(Duration::from_secs(wait_s - slept));
                std::thread::sleep(step);
                slept += step.as_secs();
            }
        }
    } else {
        let rate_info = probe_rate_limit(&pending[0].0);
        let curl_workers = if rate_info.per_sec.is_some_and(|r| r <= 2) {
            parallel_downloads.clamp(1, 2)
        } else {
            parallel_downloads.clamp(1, 4)
        };
        log_line(&format!(
            "aria2c not found on PATH; falling back to resumable curl ({curl_workers} worker(s))."
        ));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(curl_workers)
            .build()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let res: Result<()> = pool.install(|| {
            pending
                .par_iter()
                .try_for_each(|(url, dest)| -> Result<()> {
                    if cancelled.load(Ordering::Relaxed)
                        || skip_signal
                            .as_ref()
                            .is_some_and(|s| s.load(Ordering::Relaxed))
                    {
                        cancelled.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                    let st = Command::new("curl")
                        .args([
                            "-L",
                            "-C",
                            "-",
                            "--fail",
                            "--retry",
                            "10",
                            "--retry-delay",
                            "5",
                            "-A",
                            USER_AGENT,
                            "-o",
                        ])
                        .arg(dest)
                        .arg(url)
                        .status()
                        .context("Failed to execute curl")?;
                    if !st.success() {
                        return Err(anyhow!("curl download failed for {url} (status {st})"));
                    }
                    Ok(())
                })
        });
        res?;
        on_tick();
        if skip_signal
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Relaxed))
        {
            return Ok(DownloadBatchResult::Skipped);
        }
    }

    let added: u64 = pending
        .iter()
        .zip(initial_sizes.iter())
        .map(|((_, dest), &init)| file_size_if_exists(dest).saturating_sub(init))
        .sum();
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    log_line(&format!(
        "Batch complete: {} file(s), +{} in {elapsed:.1}s (avg {}/s)",
        pending.len(),
        format_bytes(Some(added)),
        format_bytes(Some((added as f64 / elapsed) as u64))
    ));
    Ok(DownloadBatchResult::Completed(added))
}

fn is_direct_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".copc.laz") {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| DIRECT_KEEP_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Extract a `.7z`/`.zip` archive or move native direct files (`.parquet`, `.jp2`, `.tif`, `.laz`...).
pub fn extract_archive(
    title: &str,
    archives: &[PathBuf],
    extract_root: &Path,
    mnt_only: bool,
    layer_filters: Option<&[String]>,
    raster_only: bool,
) -> Result<()> {
    let dest = extract_root.join(title);
    let marker = dest.join(".extraction-complete");
    if marker.exists() {
        log_line(&format!("Already extracted: {title}"));
        return Ok(());
    }

    if !archives.is_empty() && archives.iter().all(|p| is_direct_file(p)) {
        std::fs::create_dir_all(&dest)?;
        for p in archives {
            let target = dest.join(p.file_name().unwrap());
            if !target.exists() {
                move_file(p, &target)?;
            }
        }
        std::fs::write(&marker, b"")?;
        log_line(&format!(
            "Direct file(s) ready: {title} ({} file(s))",
            archives.len()
        ));
        return Ok(());
    }

    if !archives.is_empty()
        && archives.iter().all(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        })
    {
        std::fs::create_dir_all(&dest)?;
        let seven_z = which_bin("7z").or_else(|| which_bin("7zz"));
        for zp in archives {
            log_line(&format!("Extracting ZIP: {}", zp.display()));
            let st = if let Some(ref sz) = seven_z {
                Command::new(sz)
                    .args(["x", "-y", "-bso0", "-bse1"])
                    .arg(zp)
                    .arg(format!("-o{}", dest.display()))
                    .status()?
            } else {
                Command::new("unzip")
                    .args(["-q", "-o"])
                    .arg(zp)
                    .arg("-d")
                    .arg(&dest)
                    .status()?
            };
            if !st.success() {
                return Err(anyhow!("ZIP extraction failed for {}", zp.display()));
            }
        }
        std::fs::write(&marker, b"")?;
        log_line(&format!("ZIP extraction complete: {title}"));
        return Ok(());
    }

    let first = archives
        .iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".7z.001"))
        })
        .or_else(|| {
            archives.iter().find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".7z"))
            })
        })
        .or_else(|| {
            archives.iter().find(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    let l = n.to_ascii_lowercase();
                    !l.ends_with(".md5") && !l.ends_with(".sha256") && !l.ends_with(".txt")
                })
            })
        })
        .or_else(|| archives.first())
        .ok_or_else(|| anyhow!("No archive volumes to extract for {title}"))?;

    let seven_z = which_bin("7z")
        .or_else(|| which_bin("7zz"))
        .ok_or_else(|| anyhow!("7-Zip ('7z' or '7zz') is required to extract IGN .7z archives"))?;

    std::fs::create_dir_all(&dest)?;
    log_line(&format!(
        "7-Zip extraction (1-pass + CRC): {title} ({} volume(s))",
        archives.len()
    ));

    let mut cmd = Command::new(seven_z);
    cmd.args(["x", "-y", "-bso0", "-bse1", "-mmt=on"]);
    if mnt_only {
        cmd.arg("-ir!*MNT*");
    } else if raster_only {
        cmd.args(["-ir!*.jp2", "-ir!*.tif", "-ir!*.tiff"]);
    } else if let Some(filters) = layer_filters {
        for lf in filters {
            // `expand_layer_selection` lowercases every token, but IGN SHP
            // components are stored in uppercase (PARCELLE.SHP, COMMUNE.SHP...)
            // and 7-Zip wildcards are case-sensitive on Linux. Match both cases
            // so `--layers parcelle` actually extracts PARCELLE.* (and not an
            // empty archive).
            cmd.arg(format!("-ir!*{lf}*"));
            let upper = lf.to_ascii_uppercase();
            if upper != *lf {
                cmd.arg(format!("-ir!*{upper}*"));
            }
        }
    }
    cmd.arg(first);
    cmd.arg(format!("-o{}", dest.display()));

    let st = cmd.status().context("Failed to execute 7z")?;
    if !st.success() {
        return Err(anyhow!("7z extraction failed for {title} (status {st})"));
    }
    std::fs::write(&marker, b"")?;
    log_line(&format!("Extraction complete: {title}"));
    Ok(())
}

fn move_file(src: &Path, dst: &Path) -> Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dst)?;
            std::fs::remove_file(src)?;
            Ok(())
        }
    }
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let p = entry.path();
        if p.is_dir() {
            collect_files_recursive(&p, out)?;
        } else if p.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

fn sanitize_prefix(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Move all `.jp2`/`.tif`/`.tiff` files flat into `flat_dir` (zero nested subdirectories).
pub fn flatten_rasters(src_dir: &Path, flat_dir: &Path, tag: &str) -> Result<usize> {
    std::fs::create_dir_all(flat_dir)?;
    let mut files = Vec::new();
    collect_files_recursive(src_dir, &mut files)?;
    let mut moved = 0usize;
    for path in files {
        let is_raster = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "jp2" | "tif" | "tiff"));
        if !is_raster {
            continue;
        }
        let fname = path.file_name().unwrap();
        let mut dst = flat_dir.join(fname);
        if dst.exists() {
            if file_size_if_exists(&dst) == file_size_if_exists(&path) {
                std::fs::remove_file(&path)?;
                moved += 1;
                continue;
            }
            let pref = sanitize_prefix(if tag.is_empty() {
                src_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("src")
            } else {
                tag
            });
            dst = flat_dir.join(format!("{pref}_{}", fname.to_string_lossy()));
        }
        move_file(&path, &dst)?;
        moved += 1;
    }
    Ok(moved)
}

/// Flatten all completed extracted deliveries inside `<target_dir>/extrait/` into `<target_dir>/jp2/`.
pub fn flatten_existing_dir(target_dir: &Path) -> Result<()> {
    let extract_dir = target_dir.join("extrait");
    if !extract_dir.is_dir() {
        log_line(&format!(
            "No 'extrait' subdirectory found inside {}",
            target_dir.display()
        ));
        return Ok(());
    }
    let flat_dir = target_dir.join("jp2");
    let mut total_files = 0usize;
    let mut cleaned_dirs = 0usize;
    let mut subs: Vec<_> = std::fs::read_dir(&extract_dir)?.collect::<std::io::Result<Vec<_>>>()?;
    subs.sort_by_key(|e| e.file_name());
    for entry in subs {
        let sub = entry.path();
        if !sub.is_dir() {
            continue;
        }
        if !sub.join(".extraction-complete").exists() {
            log_line(&format!(
                "Skipped (in progress or incomplete): {}",
                sub.display()
            ));
            continue;
        }
        let tag = sub.file_name().and_then(|n| n.to_str()).unwrap_or("");
        total_files += flatten_rasters(&sub, &flat_dir, tag)?;
        std::fs::remove_dir_all(&sub)?;
        cleaned_dirs += 1;
    }
    if !target_dir.join(".download-session.json").exists() {
        let _ = std::fs::remove_dir(&extract_dir);
    }
    log_line(&format!(
        "Flattening complete: {total_files} tile(s) moved into '{}' ({cleaned_dirs} delivery dir(s) cleaned).",
        flat_dir.display()
    ));
    Ok(())
}

/// Convert extracted DEM `.asc` grids into tiled Float32 DEFLATE GeoTIFFs in parallel via `gdal_translate`.
pub fn convert_to_geotiff(
    extract_root: &Path,
    geotiff_root: &Path,
    archive_dir: &str,
    convert_workers: usize,
) -> Result<Vec<PathBuf>> {
    let mut all_files = Vec::new();
    collect_files_recursive(extract_root, &mut all_files)?;

    let mut ascii_sources = Vec::new();
    let mut tif_sources = Vec::new();
    for p in all_files {
        match p
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("asc") => ascii_sources.push(p),
            Some("tif" | "tiff") => tif_sources.push(p),
            _ => {}
        }
    }
    log_line(&format!(
        "DEM: {} ASCII grid(s) and {} GeoTIFF(s) detected",
        ascii_sources.len(),
        tif_sources.len()
    ));
    if !ascii_sources.is_empty() && which_bin("gdal_translate").is_none() {
        return Err(anyhow!(
            "gdal_translate is required to convert IGN ASCII DEM grids"
        ));
    }

    let mut sources = ascii_sources;
    sources.extend(tif_sources);
    if sources.is_empty() {
        return Ok(Vec::new());
    }

    let out_sub = geotiff_root.join(archive_dir);
    std::fs::create_dir_all(&out_sub)?;

    let mut seen_targets = HashSet::new();
    let pairs: Vec<(PathBuf, PathBuf)> = sources
        .into_iter()
        .map(|s| {
            let stem = s.file_stem().unwrap().to_string_lossy();
            let target = out_sub.join(format!("{stem}.tif"));
            (s, target)
        })
        .collect();
    for (_, t) in &pairs {
        if !seen_targets.insert(t.clone()) {
            return Err(anyhow!(
                "Filename collision among DEM tiles after flattening: {}",
                t.display()
            ));
        }
    }

    let total_n = pairs.len();
    let done_counter = AtomicUsize::new(0);
    let workers = convert_workers.clamp(1, total_n);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;

    let results: Result<Vec<PathBuf>> = pool.install(|| {
        pairs
            .par_iter()
            .map(|(src, dst)| -> Result<PathBuf> {
                if !(dst.exists() && file_size_if_exists(dst) > 0) {
                    let is_asc = src
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("asc"));
                    if is_asc {
                        let st = Command::new("gdal_translate")
                            .args([
                                "-q",
                                "-of",
                                "GTiff",
                                "-ot",
                                "Float32",
                                "-a_nodata",
                                "-99999.0",
                                "-co",
                                "TILED=YES",
                                "-co",
                                "COMPRESS=DEFLATE",
                                "-co",
                                "PREDICTOR=2",
                                "-co",
                                "NUM_THREADS=1",
                                "-co",
                                "BIGTIFF=IF_SAFER",
                            ])
                            .arg(src)
                            .arg(dst)
                            .status()
                            .context("Failed to execute gdal_translate")?;
                        if !st.success() {
                            return Err(anyhow!(
                                "gdal_translate failed for {} (status {st})",
                                src.display()
                            ));
                        }
                    } else {
                        std::fs::copy(src, dst)?;
                    }
                }
                if !dst.is_file() || file_size_if_exists(dst) == 0 {
                    return Err(anyhow!(
                        "Missing or empty output GeoTIFF: {}",
                        dst.display()
                    ));
                }
                std::fs::remove_file(src)?;
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(500) || done == total_n {
                    log_line(&format!(
                        "DEM conversion {archive_dir}: {done}/{total_n} GeoTIFF(s) validated"
                    ));
                }
                Ok(dst.clone())
            })
            .collect()
    });

    results
}

pub fn remove_after_success(paths: &[PathBuf], description: &str) {
    let mut removed = 0usize;
    for p in paths {
        if p.is_file() || p.is_symlink() {
            if std::fs::remove_file(p).is_ok() {
                removed += 1;
            }
        } else if p.is_dir() && std::fs::remove_dir_all(p).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        log_line(&format!(
            "Cleanup complete: removed {removed} item(s) ({description})"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aria2_concurrency_respects_user_flags_and_steps_down_on_retry() {
        assert_eq!(aria2_concurrency(1, 20, 6, 3), (3, 6));
        assert_eq!(aria2_concurrency(1, 20, 12, 6), (6, 12));
        assert_eq!(aria2_concurrency(1, 2, 16, 10), (2, 16));
        assert_eq!(aria2_concurrency(2, 20, 8, 4), (2, 4));
        assert_eq!(aria2_concurrency(3, 20, 8, 4), (1, 2));
        assert_eq!(aria2_concurrency(5, 20, 8, 4), (1, 1));
    }

    #[test]
    fn parses_kong_rate_limit_headers_and_adapts_concurrency() {
        let hdrs = "HTTP/2 200\r\nx-ratelimit-limit-second: 1\r\nratelimit-limit: 10\r\n";
        let info = parse_rate_limit_headers(hdrs);
        assert_eq!(info.per_sec, Some(1));
        assert_eq!(info.burst, Some(10));
        // Even if user requested -j 6 -x 16, server limit/s=1 adapts to (2, 2)
        assert_eq!(adapt_concurrency(1, 100, 16, 6, &info, false), (2, 2));
        // Once HTTP 429 is observed, drops to 1 connection per file
        assert_eq!(adapt_concurrency(2, 100, 16, 6, &info, true), (2, 1));
        // Unthrottled server keeps full user flags
        assert_eq!(
            adapt_concurrency(1, 100, 12, 6, &RateLimitInfo::default(), false),
            (6, 12)
        );
    }
}
