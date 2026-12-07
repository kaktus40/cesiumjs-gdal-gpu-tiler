//! Volume estimation (`gpf_dl:length` stratified sampling) and 7-day `.ign-volume-cache.json`
//! persistence for `cesium-ign-downloader`.
//!
//! Responsibilities:
//! - Load and atomically save the 7-day volume cache (`load_volume_cache`, `save_volume_cache`).
//! - Deduplicate sub-resource entries by `(zone, resolution, channel, theme)` keeping the latest
//!   edition (`dedup_latest_for_estimate`).
//! - Estimate total dataset/format byte size via stratified sampling (`estimate_entries_volume`,
//!   `estimate_resource_summary`, `estimate_format_volume`).

use crate::api::{
    build_query_url, fetch_subresource_files, fetch_xml, format_bytes, parse_subresource_entries,
    url_encode, Resource, SubResourceEntry, VolumeCache, VolumeCacheEntry, BASE_URL,
};
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const VOLUME_CACHE_TTL_SECS: f64 = 7.0 * 24.0 * 3600.0;

/// Return the default cache file path (`./.ign-volume-cache.json`).
pub fn default_volume_cache_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".ign-volume-cache.json")
}

/// Load the 7-day volume cache from `path`, pruning expired entries.
pub fn load_volume_cache(path: &Path) -> VolumeCache {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return VolumeCache::new();
    };
    let Ok(parsed) = serde_json::from_str::<VolumeCache>(&raw) else {
        return VolumeCache::new();
    };
    let now = now_unix_secs();
    parsed
        .into_iter()
        .filter(|(_, v)| now - v.ts < VOLUME_CACHE_TTL_SECS)
        .collect()
}

/// Atomically persist `cache` to `path` via a `.json.tmp` sibling file.
pub fn save_volume_cache(path: &Path, cache: &VolumeCache) {
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, format!("{json}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// Current UNIX timestamp in seconds.
fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Deduplicate `entries` by `(zone, resolution, channel, theme)`, keeping only the latest
/// `edition_date` per group.
pub fn dedup_latest_for_estimate(entries: &[SubResourceEntry]) -> Vec<SubResourceEntry> {
    type Key = (String, Option<String>, Option<String>, Option<String>);
    let mut grouped: BTreeMap<Key, Vec<&SubResourceEntry>> = BTreeMap::new();
    for e in entries {
        let key = (
            if e.zone.is_empty() {
                e.title.clone()
            } else {
                e.zone.clone()
            },
            e.resolution.clone(),
            e.channel.clone(),
            e.theme.clone(),
        );
        grouped.entry(key).or_default().push(e);
    }
    let mut out: Vec<SubResourceEntry> = grouped
        .into_values()
        .filter_map(|cands| {
            cands
                .into_iter()
                .max_by(|a, b| {
                    a.edition_date
                        .cmp(&b.edition_date)
                        .then_with(|| a.title.cmp(&b.title))
                })
                .cloned()
        })
        .collect();
    out.sort_by(|a, b| a.title.cmp(&b.title));
    out
}

/// Select `sample_size` evenly-spaced entries from `items` for stratified volume estimation.
fn pick_stratified_sample(items: &[SubResourceEntry], sample_size: usize) -> Vec<SubResourceEntry> {
    let n = items.len();
    if n <= sample_size {
        return items.to_vec();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(sample_size);
    for i in 0..sample_size {
        let idx = (((i as f64 + 0.5) * n as f64 / sample_size as f64 - 0.5).round() as isize)
            .clamp(0, n as isize - 1) as usize;
        if seen.insert(idx) {
            out.push(items[idx].clone());
        }
    }
    out
}

/// Estimate total volume in bytes via `gpf_dl:length` (exact if `len <= sample_size`,
/// extrapolated from a stratified sample otherwise).
pub fn estimate_entries_volume(
    entries: &[SubResourceEntry],
    sample_size: usize,
    dedup_latest: bool,
) -> (Option<u64>, bool, usize, usize) {
    let target = if dedup_latest {
        dedup_latest_for_estimate(entries)
    } else {
        entries.to_vec()
    };
    let total_n = target.len();
    if total_n == 0 {
        return (Some(0), true, 0, 0);
    }
    let sample = pick_stratified_sample(&target, sample_size);
    let is_exact = sample.len() == total_n;

    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().ok();
    let measure = |e: &SubResourceEntry| -> Option<u64> {
        let flist = fetch_subresource_files(e).ok()?;
        let mut sum = 0u64;
        let mut any = false;
        for f in flist {
            if let Some(l) = f.length {
                sum = sum.saturating_add(l);
                any = true;
            }
        }
        any.then_some(sum)
    };
    let sizes: Vec<u64> = match pool {
        Some(p) => p.install(|| sample.par_iter().filter_map(measure).collect()),
        None => sample.iter().filter_map(measure).collect(),
    };

    if sizes.is_empty() {
        return (None, false, 0, total_n);
    }
    if is_exact && sizes.len() == total_n {
        return (Some(sizes.iter().sum()), true, total_n, total_n);
    }
    let avg = sizes.iter().sum::<u64>() as f64 / sizes.len() as f64;
    (
        Some((avg * total_n as f64).round() as u64),
        false,
        sizes.len(),
        total_n,
    )
}

/// Format a volume estimate tuple into a human-readable label (`"... (exact)"` or `"~... (est. X/Y)"`).
pub fn format_volume_estimate(
    est_bytes: Option<u64>,
    is_exact: bool,
    sampled: usize,
    total_n: usize,
) -> String {
    let Some(b) = est_bytes else {
        return "volume n/a".to_string();
    };
    if is_exact {
        format!("{} (exact)", format_bytes(Some(b)))
    } else {
        format!("~{} (est. {sampled}/{total_n})", format_bytes(Some(b)))
    }
}

/// Format a cached volume entry for `res_name` from `cache` (returns `"?"` on cache miss).
pub fn format_cached_vol(res_name: &str, cache: &VolumeCache) -> String {
    match cache
        .get(res_name)
        .and_then(|e| e.bytes.map(|b| (b, e.exact)))
    {
        Some((b, true)) => format_bytes(Some(b)),
        Some((b, false)) => format!("~{}", format_bytes(Some(b))),
        None => "?".to_string(),
    }
}

/// Estimate and cache the representative volume summary for `resource` (sampling first/mid/last
/// Atom pages for the preferred format).
pub fn estimate_resource_summary(
    resource: &Resource,
    cache: &mut VolumeCache,
    force: bool,
) -> VolumeCacheEntry {
    if !force {
        if let Some(existing) = cache.get(&resource.name) {
            return existing.clone();
        }
    }

    let preferred_fmt: Option<String> = if resource.formats.is_empty() {
        None
    } else {
        let pref: &[&str] = if resource.category == "mnt_altimetrie" {
            &["TIFF", "TIF", "ASC", "LAZ", "GPKG", "SHP"]
        } else {
            &[
                "GeoParquet",
                "JP2-E080",
                "JP2-E100",
                "TIFF",
                "TIF",
                "GPKG",
                "FlatGeoBuf",
                "ASC",
                "SHP",
                "LAZ",
                "COPC",
            ]
        };
        pref.iter()
            .find_map(|pf| {
                resource
                    .formats
                    .iter()
                    .find(|rf| rf.eq_ignore_ascii_case(pf))
                    .cloned()
            })
            .or_else(|| resource.formats.first().cloned())
    };

    let entry = (|| -> Result<VolumeCacheEntry> {
        let base = format!(
            "{BASE_URL}/telechargement/resource/{}",
            url_encode(&resource.name)
        );
        let mut p1 = vec![("page", "1"), ("limit", "50")];
        if let Some(ref f) = preferred_fmt {
            p1.push(("format", f.as_str()));
        }
        let root1 = fetch_xml(&build_query_url(&base, &p1))?;
        let total_entries: usize = root1
            .attr("totalentries")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let page_count: usize = root1
            .attr("pagecount")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
            .max(1);
        let mut entries = parse_subresource_entries(&root1, &resource.name);

        if page_count > 1 {
            let last_s = page_count.to_string();
            let mut pl = vec![("page", last_s.as_str()), ("limit", "50")];
            if let Some(ref f) = preferred_fmt {
                pl.push(("format", f.as_str()));
            }
            if let Ok(r) = fetch_xml(&build_query_url(&base, &pl)) {
                entries.extend(parse_subresource_entries(&r, &resource.name));
            }
        }
        if page_count > 3 {
            let mid_s = (page_count / 2).to_string();
            let mut pm = vec![("page", mid_s.as_str()), ("limit", "50")];
            if let Some(ref f) = preferred_fmt {
                pm.push(("format", f.as_str()));
            }
            if let Ok(r) = fetch_xml(&build_query_url(&base, &pm)) {
                entries.extend(parse_subresource_entries(&r, &resource.name));
            }
        }

        if resource.category == "ortho_imagerie" {
            let rvb: Vec<_> = entries
                .iter()
                .filter(|e| e.channel.as_deref() == Some("RVB"))
                .cloned()
                .collect();
            if !rvb.is_empty() {
                entries = rvb;
            }
        } else if resource.category == "mnt_altimetrie" {
            let mnt: Vec<_> = entries
                .iter()
                .filter(|e| !matches!(e.channel.as_deref(), Some("DST" | "SRC" | "TA")))
                .cloned()
                .collect();
            if !mnt.is_empty() {
                entries = mnt;
            }
        }

        let deduped = dedup_latest_for_estimate(&entries);
        let (est_bytes, is_exact, sampled, total) =
            if page_count > 3 && resource.zones_count > deduped.len() {
                let sample = pick_stratified_sample(&deduped, 4);
                let (est_s, _, ns, _) = estimate_entries_volume(&sample, 4, false);
                if let (Some(es), true) = (est_s, ns > 0) {
                    let per_zone = es as f64 / ns as f64;
                    (
                        Some((per_zone * resource.zones_count as f64).round() as u64),
                        false,
                        ns,
                        resource.zones_count,
                    )
                } else {
                    (None, false, 0, resource.zones_count)
                }
            } else {
                estimate_entries_volume(&deduped, 4, false)
            };

        Ok(VolumeCacheEntry {
            bytes: est_bytes,
            exact: is_exact,
            sampled,
            total,
            fmt: preferred_fmt.unwrap_or_default(),
            entries: total_entries,
            ts: now_unix_secs(),
        })
    })()
    .unwrap_or_else(|_| VolumeCacheEntry {
        bytes: None,
        exact: false,
        sampled: 0,
        total: 0,
        fmt: String::new(),
        entries: 0,
        ts: now_unix_secs(),
    });

    cache.insert(resource.name.clone(), entry.clone());
    entry
}

/// Estimate the volume of a specific `fmt_term` for `resource_name` using stratified sampling.
pub fn estimate_format_volume(
    resource_name: &str,
    fmt_term: &str,
    zones_count: usize,
    category: &str,
) -> String {
    let base = format!(
        "{BASE_URL}/telechargement/resource/{}",
        url_encode(resource_name)
    );
    let Ok(root1) = fetch_xml(&build_query_url(
        &base,
        &[("format", fmt_term), ("page", "1"), ("limit", "50")],
    )) else {
        return "volume n/a".to_string();
    };
    let page_count: usize = root1
        .attr("pagecount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let mut entries = parse_subresource_entries(&root1, resource_name);
    if page_count > 1 {
        let last_s = page_count.to_string();
        if let Ok(rl) = fetch_xml(&build_query_url(
            &base,
            &[("format", fmt_term), ("page", &last_s), ("limit", "50")],
        )) {
            entries.extend(parse_subresource_entries(&rl, resource_name));
        }
    }
    if category == "ortho_imagerie" {
        let rvb: Vec<_> = entries
            .iter()
            .filter(|e| e.channel.as_deref() == Some("RVB"))
            .cloned()
            .collect();
        if !rvb.is_empty() {
            entries = rvb;
        }
    } else if category == "mnt_altimetrie" {
        let mnt: Vec<_> = entries
            .iter()
            .filter(|e| !matches!(e.channel.as_deref(), Some("DST" | "SRC" | "TA")))
            .cloned()
            .collect();
        if !mnt.is_empty() {
            entries = mnt;
        }
    }
    let deduped = dedup_latest_for_estimate(&entries);
    if deduped.is_empty() {
        return "0 B".to_string();
    }
    if page_count > 2 && zones_count > deduped.len() {
        let sample = pick_stratified_sample(&deduped, 3);
        let (est_s, _, ns, _) = estimate_entries_volume(&sample, 3, false);
        if let (Some(es), true) = (est_s, ns > 0) {
            let tot = (es as f64 / ns as f64 * zones_count as f64).round() as u64;
            return format!("~{} (est. {fmt_term})", format_bytes(Some(tot)));
        }
        return "volume n/a".to_string();
    }
    let (eb, ex, ns, tot) = estimate_entries_volume(&deduped, 3, false);
    format_volume_estimate(eb, ex, ns, tot)
}
