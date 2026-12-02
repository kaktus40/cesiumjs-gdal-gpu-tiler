//! Official IGN Geoplateforme Atom (`gpf_dl`) API client, catalog classifier, facet parser,
//! and 7-day cached volume estimator.
//!
//! Targets `https://data.geopf.fr/telechargement/{capabilities,resource/{name}}` using native
//! `gpf_dl:pagecount`, `gpf_dl:totalentries`, `gpf_dl:format`, `gpf_dl:zone`, and `gpf_dl:length`
//! metadata with polite rate limiting (~7 req/s) and automatic HTTP 429 retry/backoff.

use crate::xml::{parse_xml, XmlNode};
use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const BASE_URL: &str = "https://data.geopf.fr";
pub const CAPABILITIES_URL: &str = "https://data.geopf.fr/telechargement/capabilities";
pub const USER_AGENT: &str = "cesiumjs-gdal-gpu-tiler-ign-downloader/1.0";

const VOLUME_CACHE_TTL_SECS: f64 = 7.0 * 24.0 * 3600.0;

pub const LAYER_BY_LAYER_FORMATS: &[&str] = &["geoparquet", "parquet", "flatgeobuf", "fgb"];
pub const DROM_PREFIXES: &[&str] = &[
    "GLP", "MTQ", "GUF", "REU", "MYT", "SPM", "BLM", "MAF", "D97", "R01", "R02", "R03", "R04",
    "R06",
];

/// Ordered catalog categories shown in `--list` and interactive navigation.
pub const CATEGORY_ORDER: &[&str] = &[
    "ortho_imagerie",
    "mnt_altimetrie",
    "vectoriel",
    "cartes_raster",
    "lidar_nuages",
    "urbanisme_autre",
];

/// Human-readable label for each catalog category.
pub fn category_label(cat: &str) -> &'static str {
    match cat {
        "ortho_imagerie" => "Aerial Orthoimagery (BD ORTHO®, Historical ORTHO, PVA...)",
        "mnt_altimetrie" => "DEM / Elevation (RGE ALTI® 1m/5m, BD ALTI® 25m, DSM, Relief)",
        "vectoriel" => "Vector Datasets (BD TOPO®, ADMIN-EXPRESS, OCS GE, BD FORET, RPG, IRIS...)",
        "cartes_raster" => {
            "Cartographic Rasters (PLAN IGN, SCAN 50/500/1000/REG/EM, LiDAR maps...)"
        }
        "lidar_nuages" => "LiDAR HD Point Clouds (LAZ / COPC)",
        _ => "Urban Planning (GPU PLU/SCOT) & Other Datasets",
    }
}

/// Built-in vector layer presets matching IGN BD TOPO® GeoParquet / FlatGeoBuf layer names.
pub const VECTOR_LAYER_PRESETS: &[(&str, &[&str])] = &[
    (
        "bati",
        &[
            "batiment",
            "reservoir",
            "pylone",
            "construction_surfacique",
            "construction_lineaire",
            "construction_ponctuelle",
            "terrain_de_sport",
        ],
    ),
    (
        "hydro",
        &[
            "surface_hydrographique",
            "limite_terre_mer",
            "cours_d_eau",
            "plan_d_eau",
            "troncon_hydrographique",
            "bassin_versant_topographique",
        ],
    ),
    (
        "transport",
        &[
            "troncon_de_route",
            "troncon_de_voie_ferree",
            "route_numerotee_ou_nommee",
            "equipement_de_transport",
            "aerodrome",
            "piste_d_aerodrome",
        ],
    ),
    (
        "admin",
        &[
            "commune",
            "departement",
            "region",
            "arrondissement",
            "epci",
            "collectivite_territoriale",
        ],
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatInfo {
    pub term: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneInfo {
    pub term: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub name: String,
    pub title: String,
    pub summary: String,
    pub category: String,
    pub formats: Vec<String>,
    pub zones_count: usize,
    pub updated: String,
}

impl Resource {
    pub fn details(&self) -> String {
        let mut parts = Vec::new();
        if !self.formats.is_empty() {
            parts.push(format!("formats: {}", self.formats.join(", ")));
        }
        if self.zones_count > 0 {
            parts.push(format!("{} zone(s)", self.zones_count));
        }
        if self.updated.len() >= 10 {
            parts.push(format!("updated {}", &self.updated[..10]));
        }
        if parts.is_empty() {
            self.summary.chars().take(90).collect()
        } else {
            parts.join(" | ")
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResourceMeta {
    pub name: String,
    pub title: String,
    pub subtitle: String,
    pub total_entries: usize,
    pub formats: Vec<FormatInfo>,
    pub zones: Vec<ZoneInfo>,
    pub edition_start: String,
    pub edition_end: String,
}

#[derive(Debug, Clone)]
pub struct SubResourceEntry {
    pub title: String,
    pub href: String,
    pub fmt: String,
    pub zone: String,
    pub edition_date: String,
    pub channel: Option<String>,
    pub resolution: Option<String>,
    pub theme: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub url: String,
    pub filename: String,
    pub length: Option<u64>,
    pub layer_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeCacheEntry {
    pub bytes: Option<u64>,
    pub exact: bool,
    pub sampled: usize,
    pub total: usize,
    pub fmt: String,
    #[serde(default)]
    pub entries: usize,
    pub ts: f64,
}

pub type VolumeCache = BTreeMap<String, VolumeCacheEntry>;

/// Format a byte count into a human-readable IEC string (`14.2 MiB`, `353.0 GiB`, etc.).
pub fn format_bytes(value: Option<u64>) -> String {
    let Some(v) = value else {
        return "unknown size".to_string();
    };
    let mut size = v as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{v} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.0;
    }
    format!("{v} B")
}

/// Emit a timestamped log line to stdout.
pub fn log_line(msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let hh = (secs / 3600) % 24;
    let mm = (secs / 60) % 60;
    let ss = secs % 60;
    println!("[{hh:02}:{mm:02}:{ss:02} UTC] {msg}");
}

/// Percent-encode a URL path segment or query value (RFC 3986 unreserved chars preserved).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decode a URL path segment.
pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

use std::sync::atomic::{AtomicU64, Ordering};

static DYNAMIC_REQ_INTERVAL_MS: AtomicU64 = AtomicU64::new(145);

fn rate_limit_slot() {
    static RATE_LOCK: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let lock = RATE_LOCK.get_or_init(|| Mutex::new(None));
    let mut last = lock.lock().unwrap_or_else(|e| e.into_inner());
    let interval = Duration::from_millis(DYNAMIC_REQ_INTERVAL_MS.load(Ordering::Relaxed));
    let now = Instant::now();
    if let Some(prev) = *last {
        let elapsed = now.duration_since(prev);
        if elapsed < interval {
            std::thread::sleep(interval - elapsed);
        }
    }
    *last = Some(Instant::now());
}

/// Perform a rate-limited HTTPS GET via system `curl`, retrying on HTTP 429 / 5xx / transient errors.
pub fn http_get_string(url: &str) -> Result<String> {
    let mut last_err = String::new();
    for attempt in 1..=5u64 {
        rate_limit_slot();
        let output = Command::new("curl")
            .args([
                "-sS",
                "-L",
                "--max-time",
                "60",
                "--connect-timeout",
                "20",
                "-A",
                USER_AGENT,
                "-w",
                "\n%{http_code}",
                url,
            ])
            .output()
            .with_context(|| "Failed to invoke 'curl' (required for IGN HTTPS API requests)")?;

        if output.status.success() {
            let raw = String::from_utf8_lossy(&output.stdout);
            if let Some((body, code_str)) = raw.rsplit_once('\n') {
                if let Ok(code) = code_str.trim().parse::<u16>() {
                    if (200..300).contains(&code) {
                        return Ok(body.to_string());
                    }
                    last_err = format!("HTTP {code}");
                    if code == 400 || code == 404 {
                        return Err(anyhow!("HTTP {code} for {url}"));
                    }
                    if code == 429 {
                        // Adapt API polling interval to 1 req/s once Kong rate-limits us.
                        DYNAMIC_REQ_INTERVAL_MS.store(1050, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_secs((attempt * 3).min(30)));
                        continue;
                    }
                }
            }
        } else {
            last_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        }
        if attempt < 5 {
            std::thread::sleep(Duration::from_secs(attempt * 2));
        }
    }
    Err(anyhow!(
        "Request failed after 5 attempts: {url} ({last_err})"
    ))
}

pub fn fetch_xml(url: &str) -> Result<XmlNode> {
    let body = http_get_string(url)?;
    parse_xml(&body).with_context(|| format!("Failed to parse Atom XML from {url}"))
}

fn is_internal_test_resource(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    [
        "zzz_",
        "test_",
        "recette_",
        "archive_test_",
        "mamp_martigues_test",
        "jh_light_",
    ]
    .iter()
    .any(|p| low.starts_with(p))
}

/// Normalize IGN resolution strings (`0M20` -> `20cm`, `0M50` -> `50cm`, `5M00` -> `5m`, `1M` -> `1m`).
pub fn normalize_resolution(raw: &str) -> String {
    let s = raw.trim().to_ascii_uppercase().replace(',', ".");
    if let Some((whole, frac)) = s.split_once('M') {
        if !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && !frac.is_empty()
            && frac.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(meters) = format!("{whole}.{frac}").parse::<f64>() {
                return format_meters_res(meters);
            }
        }
    }
    if let Some(num) = s.strip_suffix("CM") {
        if let Ok(cm) = num.parse::<f64>() {
            return format_clean_num(cm, "cm");
        }
    }
    if let Some(num) = s.strip_suffix('M') {
        if let Ok(meters) = num.parse::<f64>() {
            return format_meters_res(meters);
        }
    }
    s
}

fn format_meters_res(meters: f64) -> String {
    if meters < 1.0 {
        format!("{}cm", (meters * 100.0).round() as i64)
    } else {
        format_clean_num(meters, "m")
    }
}

fn format_clean_num(v: f64, unit: &str) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}{unit}", v.round() as i64)
    } else {
        format!("{v}{unit}")
    }
}

/// Numeric sort key for normalized resolution strings (`15cm` < `50cm` < `1m` < `25m`).
pub fn resolution_sort_key(res: &str) -> (u64, String) {
    let low = res.trim().to_ascii_lowercase();
    let meters = if let Some(cm) = low.strip_suffix("cm") {
        cm.parse::<f64>().ok().map(|v| v / 100.0)
    } else if let Some(m) = low.strip_suffix('m') {
        m.parse::<f64>().ok()
    } else {
        None
    };
    let key = meters
        .map(|m| (m * 10_000.0).round().max(0.0) as u64)
        .unwrap_or(u64::MAX);
    (key, low)
}

/// Extract `(channel, normalized_resolution, theme)` facets from an IGN sub-resource title.
pub fn extract_facets_from_title(title: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut channel: Option<String> = None;
    let mut resolution: Option<String> = None;
    let mut theme: Option<String> = None;

    let up = title.to_ascii_uppercase();
    if up.contains("GRAPHE-MOSAIQUAGE") {
        channel = Some("GRAPHE-MOSAIQUAGE".to_string());
    }

    for seg in up.split('_') {
        if seg.is_empty() {
            continue;
        }
        // Theme detection on underscore-separated tokens
        if theme.is_none()
            && matches!(
                seg,
                "TOUSTHEMES"
                    | "BATI"
                    | "HYDROGRAPHIE"
                    | "HYDRO"
                    | "TRANSPORT"
                    | "ADMINISTRATIF"
                    | "OCCUPATION"
                    | "VEGETATION"
                    | "LIEUX-NOMMES"
                    | "SERVICES"
                    | "ZONES-REGLEMENTEES"
                    | "ADRESSES"
                    | "DIFF"
                    | "EXPRESS"
                    | "CARTO"
                    | "PARCELLAIRE"
            )
        {
            theme = Some(seg.to_string());
        }
        // Sub-tokens separated by '-'
        for tok in seg.split('-') {
            if tok.is_empty() {
                continue;
            }
            if channel.is_none()
                && matches!(tok, "RVB" | "IRC" | "MNT" | "MNS" | "DST" | "SRC" | "TA")
            {
                channel = Some(tok.to_string());
            }
            if resolution.is_none() && looks_like_resolution(tok) {
                resolution = Some(normalize_resolution(tok));
            }
        }
    }

    (channel, resolution, theme)
}

fn looks_like_resolution(tok: &str) -> bool {
    if let Some((a, b)) = tok.split_once('M') {
        if !a.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && !b.is_empty()
            && b.bytes().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    if let Some(num) = tok.strip_suffix("CM") {
        return !num.is_empty() && num.replace(',', ".").parse::<f64>().is_ok();
    }
    if let Some(num) = tok.strip_suffix('M') {
        return !num.is_empty() && num.replace(',', ".").parse::<f64>().is_ok();
    }
    false
}

/// Extract a territory/zone token (`D005`, `D02A`, `FRA`, `FXX`, `GLP`, etc.) from a title when absent in XML.
pub fn extract_zone_from_title(title: &str) -> Option<String> {
    for tok in title.to_ascii_uppercase().split(['_', '-']) {
        if matches!(
            tok,
            "FRA"
                | "FXX"
                | "GLP"
                | "MTQ"
                | "GUF"
                | "REU"
                | "MYT"
                | "SPM"
                | "BLM"
                | "MAF"
                | "D02A"
                | "D02B"
                | "D2A"
                | "D2B"
        ) {
            return Some(tok.to_string());
        }
        if tok.len() == 4 && tok.starts_with('D') && tok[1..].bytes().all(|b| b.is_ascii_digit()) {
            return Some(tok.to_string());
        }
        if tok.len() == 3 && tok.starts_with('R') && tok[1..].bytes().all(|b| b.is_ascii_digit()) {
            return Some(tok.to_string());
        }
    }
    None
}

/// Extract a trailing `YYYY-MM-DD` edition date from a sub-resource title when absent in XML.
pub fn extract_date_from_title(title: &str) -> Option<String> {
    if title.len() >= 10 {
        let tail = &title[title.len() - 10..];
        let b = tail.as_bytes();
        if b[4] == b'-'
            && b[7] == b'-'
            && b[0..4].iter().all(|c| c.is_ascii_digit())
            && b[5..7].iter().all(|c| c.is_ascii_digit())
            && b[8..10].iter().all(|c| c.is_ascii_digit())
        {
            return Some(tail.to_string());
        }
    }
    None
}

/// Extract an individual vector layer name from a direct file name (`batiment.parquet` -> `batiment`).
pub fn extract_layer_name(filename: &str) -> Option<String> {
    let low = filename.to_ascii_lowercase();
    if low.contains(".7z") {
        return None;
    }
    for ext in [
        ".parquet",
        ".fgb.zip",
        ".fgb",
        ".gpkg.zip",
        ".gpkg",
        ".geojson",
        ".pmtiles",
    ] {
        if let Some(stem) = low.strip_suffix(ext) {
            if !stem.is_empty() {
                return Some(stem.to_string());
            }
        }
    }
    None
}

/// Classify an IGN resource into one of the 6 official thematic categories.
pub fn classify_resource(name: &str, title: &str, formats: &[String]) -> &'static str {
    let up_name = name.to_ascii_uppercase();
    let up_all = format!("{name} {title}").to_ascii_uppercase();
    let fmt_low: HashSet<String> = formats.iter().map(|f| f.to_ascii_lowercase()).collect();

    if ["RGEALTI", "BDALTI", "MNS-CORREL", "FRANCE-RELIEF"]
        .iter()
        .any(|k| up_name.contains(k))
    {
        return "mnt_altimetrie";
    }
    if ["NUALID", "COPC"].iter().any(|k| up_name.contains(k))
        || (!fmt_low.is_empty()
            && fmt_low
                .iter()
                .all(|f| matches!(f.as_str(), "laz" | "copc" | "las")))
    {
        return "lidar_nuages";
    }
    if ["ORTHO", "PVA", "DALLES"]
        .iter()
        .any(|k| up_all.contains(k))
    {
        return "ortho_imagerie";
    }
    if [
        "PLANIGN",
        "SCAN",
        "CARTES",
        "LIDARHD-CARTES",
        "LIDARHD-DENSITES",
    ]
    .iter()
    .any(|k| up_name.contains(k))
    {
        return "cartes_raster";
    }
    if !fmt_low.is_empty()
        && fmt_low.iter().all(|f| {
            matches!(
                f.as_str(),
                "tif" | "tiff" | "jp2" | "jp2-e080" | "jp2-e100" | "jpeg200" | "asc"
            )
        })
    {
        return "cartes_raster";
    }
    if up_name.starts_with("PACK_")
        || matches!(up_name.as_str(), "GEOCODAGE" | "ADRESSE-PREMIUM")
        || up_name.contains("TEST_DOCUMENT")
    {
        return "urbanisme_autre";
    }
    if fmt_low.iter().any(|f| {
        matches!(
            f.as_str(),
            "gpkg"
                | "shp"
                | "shapefile"
                | "geoparquet"
                | "parquet"
                | "flatgeobuf"
                | "fgb"
                | "sql"
                | "gdb"
                | "pmtiles"
        )
    }) {
        return "vectoriel";
    }
    "urbanisme_autre"
}

/// Fetch the full IGN GetCapabilities catalog across all pages (`gpf_dl:pagecount`).
pub fn list_resources(include_tests: bool) -> Result<Vec<Resource>> {
    let root1 = fetch_xml(&format!("{CAPABILITIES_URL}?lang=fr&page=1&limit=50"))?;
    let page_count: usize = root1
        .attr("pagecount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let total_entries: usize = root1
        .attr("totalentries")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    log_line(&format!(
        "Official IGN catalog: {total_entries} resource(s) across {page_count} page(s)"
    ));

    let mut roots = vec![root1];
    for page in 2..=page_count {
        roots.push(fetch_xml(&format!(
            "{CAPABILITIES_URL}?lang=fr&page={page}&limit=50"
        ))?);
    }

    let mut by_name: BTreeMap<String, Resource> = BTreeMap::new();
    for root in roots {
        for entry in &root.children {
            if entry.local_name() != "entry" {
                continue;
            }
            let mut name = String::new();
            let mut title = String::new();
            let mut summary = String::new();
            let mut updated = String::new();
            let mut formats: Vec<String> = Vec::new();
            let mut zones_n = 0usize;

            for ch in &entry.children {
                match ch.local_name() {
                    "title" => {
                        if let Some(t) = ch.text_trimmed() {
                            title = t.to_string();
                        }
                    }
                    "content" => {
                        if let Some(t) = ch.text_trimmed() {
                            summary = t.split_whitespace().collect::<Vec<_>>().join(" ");
                        }
                    }
                    "updated" => {
                        if let Some(t) = ch.text_trimmed() {
                            updated = t.to_string();
                        }
                    }
                    "link" => {
                        if let Some(href) = ch.attr("href") {
                            if let Some((_, rest)) = href.split_once("/telechargement/resource/") {
                                let raw = rest.split(['/', '?', '#']).next().unwrap_or("");
                                if !raw.is_empty() {
                                    name = url_decode(raw);
                                }
                            }
                        }
                    }
                    "format" => {
                        if let Some(term) = ch.attr("term").map(str::trim).filter(|s| !s.is_empty())
                        {
                            if !formats.iter().any(|f| f == term) {
                                formats.push(term.to_string());
                            }
                        }
                    }
                    "zone" => {
                        zones_n += 1;
                    }
                    _ => {}
                }
            }

            if name.is_empty() || (!include_tests && is_internal_test_resource(&name)) {
                continue;
            }
            formats.sort();
            let cat = classify_resource(&name, &title, &formats).to_string();
            by_name.insert(
                name.clone(),
                Resource {
                    name: name.clone(),
                    title: if title.is_empty() { name } else { title },
                    summary,
                    category: cat,
                    formats,
                    zones_count: zones_n,
                    updated,
                },
            );
        }
    }

    let mut out: Vec<Resource> = by_name.into_values().collect();
    out.sort_by_key(|r| r.name.to_ascii_uppercase());
    Ok(out)
}

/// Fetch full resource metadata (`formats`, `zones`, `editionDateStart..End`) in a single request.
pub fn fetch_resource_meta(resource_name: &str) -> Result<ResourceMeta> {
    let url = format!(
        "{BASE_URL}/telechargement/resource/{}?lang=fr&page=1&limit=1",
        url_encode(resource_name)
    );
    let root = fetch_xml(&url)?;
    let mut title = resource_name.to_string();
    let mut subtitle = String::new();
    let mut formats = Vec::new();
    let mut seen_fmt = HashSet::new();
    let mut zones = Vec::new();
    let mut seen_zone = HashSet::new();
    let mut edition_start = String::new();
    let mut edition_end = String::new();

    for ch in &root.children {
        match ch.local_name() {
            "title" => {
                if let Some(t) = ch.text_trimmed() {
                    title = t.to_string();
                }
            }
            "subtitle" => {
                if let Some(t) = ch.text_trimmed() {
                    subtitle = t.split_whitespace().collect::<Vec<_>>().join(" ");
                }
            }
            "format" => {
                let term = ch.attr("term").unwrap_or("").trim().to_string();
                let label = ch.attr("label").unwrap_or(&term).trim().to_string();
                if !term.is_empty() && seen_fmt.insert(term.clone()) {
                    formats.push(FormatInfo { term, label });
                }
            }
            "zone" => {
                let term = ch.attr("term").unwrap_or("").trim().to_string();
                let label = ch.attr("label").unwrap_or(&term).trim().to_string();
                if !term.is_empty() && seen_zone.insert(term.clone()) {
                    zones.push(ZoneInfo { term, label });
                }
            }
            "editionDateStart" => {
                if let Some(t) = ch.text_trimmed() {
                    edition_start = t.to_string();
                }
            }
            "editionDateEnd" => {
                if let Some(t) = ch.text_trimmed() {
                    edition_end = t.to_string();
                }
            }
            _ => {}
        }
    }

    let total_entries = root
        .attr("totalentries")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    zones.sort_by(|a, b| {
        let rank = |z: &ZoneInfo| match z.term.as_str() {
            "FRA" => 0u8,
            "FXX" => 1,
            _ => 2,
        };
        rank(a).cmp(&rank(b)).then_with(|| a.term.cmp(&b.term))
    });

    Ok(ResourceMeta {
        name: resource_name.to_string(),
        title,
        subtitle,
        total_entries,
        formats,
        zones,
        edition_start,
        edition_end,
    })
}

fn parse_subresource_entries(root: &XmlNode, resource_name: &str) -> Vec<SubResourceEntry> {
    let res_base = format!(
        "{BASE_URL}/telechargement/resource/{}",
        url_encode(resource_name)
    );
    let mut entries = Vec::new();
    for entry in &root.children {
        if entry.local_name() != "entry" {
            continue;
        }
        let mut title = String::new();
        let mut href = String::new();
        let mut fmt = String::new();
        let mut zone = String::new();
        let mut edition_date = String::new();

        for ch in &entry.children {
            match ch.local_name() {
                "title" => {
                    if let Some(t) = ch.text_trimmed() {
                        title = t.to_string();
                    }
                }
                "link" => {
                    if let Some(h) = ch.attr("href").map(str::trim).filter(|s| !s.is_empty()) {
                        href = h.to_string();
                    }
                }
                "format" => {
                    fmt = ch.attr("term").unwrap_or("").trim().to_string();
                }
                "zone" => {
                    zone = ch.attr("term").unwrap_or("").trim().to_string();
                }
                "editionDate" => {
                    if let Some(t) = ch.text_trimmed() {
                        edition_date = t.to_string();
                    }
                }
                _ => {}
            }
        }
        if title.is_empty() {
            continue;
        }
        if href.is_empty() {
            href = format!("{res_base}/{}", url_encode(&title));
        }
        if zone.is_empty() {
            zone = extract_zone_from_title(&title).unwrap_or_default();
        }
        if edition_date.is_empty() {
            edition_date = extract_date_from_title(&title).unwrap_or_default();
        }
        let (channel, resolution, theme) = extract_facets_from_title(&title);
        entries.push(SubResourceEntry {
            title,
            href,
            fmt,
            zone,
            edition_date,
            channel,
            resolution,
            theme,
        });
    }
    entries
}

fn build_query_url(base: &str, params: &[(&str, &str)]) -> String {
    let qs: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect();
    format!("{base}?{}", qs.join("&"))
}

/// Query GetResource with server-side `?format=...&zone=...` filters and complete pagination.
pub fn fetch_subresources(
    resource_name: &str,
    fmt_term: Option<&str>,
    zone_terms: Option<&[String]>,
) -> Result<Vec<SubResourceEntry>> {
    let base = format!(
        "{BASE_URL}/telechargement/resource/{}",
        url_encode(resource_name)
    );

    let query_one = |fmt: Option<&str>, zone: Option<&str>| -> Result<Vec<SubResourceEntry>> {
        let mut params = vec![("page", "1".to_string()), ("limit", "50".to_string())];
        if let Some(f) = fmt {
            params.push(("format", f.to_string()));
        }
        if let Some(z) = zone {
            params.push(("zone", z.to_string()));
        }
        let pref: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let root1 = fetch_xml(&build_query_url(&base, &pref))?;
        let page_count: usize = root1
            .attr("pagecount")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
            .max(1);
        let total: usize = root1
            .attr("totalentries")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut out = parse_subresource_entries(&root1, resource_name);
        if page_count <= 1 {
            return Ok(out);
        }
        log_line(&format!(
            "Reading API {resource_name} ({total} entries, {page_count} pages)..."
        ));
        let urls: Vec<String> = (2..=page_count)
            .map(|p| {
                let ps = p.to_string();
                let mut pr = vec![("page", ps.as_str()), ("limit", "50")];
                if let Some(f) = fmt {
                    pr.push(("format", f));
                }
                if let Some(z) = zone {
                    pr.push(("zone", z));
                }
                build_query_url(&base, &pr)
            })
            .collect();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        let pages: Result<Vec<Vec<SubResourceEntry>>> = pool.install(|| {
            urls.par_iter()
                .map(|u| fetch_xml(u).map(|r| parse_subresource_entries(&r, resource_name)))
                .collect()
        });
        for chunk in pages? {
            out.extend(chunk);
        }
        Ok(out)
    };

    let mut all_entries = Vec::new();
    match zone_terms {
        Some(zs) if !zs.is_empty() && zs.len() <= 12 => {
            for zt in zs {
                all_entries.extend(query_one(fmt_term, Some(zt))?);
            }
        }
        Some(zs) if !zs.is_empty() => {
            let wanted: HashSet<String> = zs.iter().map(|z| z.to_ascii_uppercase()).collect();
            all_entries = query_one(fmt_term, None)?
                .into_iter()
                .filter(|e| wanted.contains(&e.zone.to_ascii_uppercase()))
                .collect();
        }
        _ => {
            all_entries = query_one(fmt_term, None)?;
        }
    }

    let mut uniq: BTreeMap<String, SubResourceEntry> = BTreeMap::new();
    for e in all_entries {
        uniq.insert(e.title.clone(), e);
    }
    Ok(uniq.into_values().collect())
}

fn files_cache() -> &'static Mutex<HashMap<String, Vec<FileEntry>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<FileEntry>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Fetch all downloadable files for one sub-resource with exact `gpf_dl:length` byte sizes.
pub fn fetch_subresource_files(entry: &SubResourceEntry) -> Result<Vec<FileEntry>> {
    let base = entry.href.split('?').next().unwrap_or(&entry.href);
    {
        let guard = files_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.get(base) {
            return Ok(cached.clone());
        }
    }

    let mut by_url: HashMap<String, FileEntry> = HashMap::new();
    let parse_page = |root: &XmlNode, map: &mut HashMap<String, FileEntry>| -> usize {
        let mut added = 0usize;
        for item in &root.children {
            if item.local_name() != "entry" {
                continue;
            }
            let mut href = String::new();
            let mut length: Option<u64> = None;
            for ch in &item.children {
                if ch.local_name() == "link" {
                    if let Some(h) = ch.attr("href").map(str::trim) {
                        if h.contains("/telechargement/download/") {
                            href = h.to_string();
                            length = ch.attr("length").and_then(|v| v.parse::<u64>().ok());
                        }
                    }
                }
            }
            if !href.is_empty() && !map.contains_key(&href) {
                let fname = url_decode(href.rsplit('/').next().unwrap_or("file"));
                let layer_name = extract_layer_name(&fname);
                map.insert(
                    href.clone(),
                    FileEntry {
                        url: href,
                        filename: fname,
                        length,
                        layer_name,
                    },
                );
                added += 1;
            }
        }
        added
    };

    let root1 = fetch_xml(&format!("{base}?page=1&limit=50"))?;
    let page_count: usize = root1
        .attr("pagecount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    parse_page(&root1, &mut by_url);
    for page in 2..=page_count {
        let root_p = fetch_xml(&format!("{base}?page={page}&limit=50"))?;
        if parse_page(&root_p, &mut by_url) == 0 {
            break;
        }
    }

    let mut result: Vec<FileEntry> = by_url.into_values().collect();
    result.sort_by(|a, b| {
        let a7 = a.filename.to_ascii_lowercase().ends_with(".7z");
        let b7 = b.filename.to_ascii_lowercase().ends_with(".7z");
        a7.cmp(&b7).then_with(|| {
            a.filename
                .to_ascii_lowercase()
                .cmp(&b.filename.to_ascii_lowercase())
        })
    });

    {
        let mut guard = files_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(base.to_string(), result.clone());
    }
    Ok(result)
}

// --- Volume estimation & 7-day cache ---

pub fn default_volume_cache_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".ign-volume-cache.json")
}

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

pub fn save_volume_cache(path: &Path, cache: &VolumeCache) {
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, format!("{json}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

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

/// Estimate total volume in bytes via `gpf_dl:length` (exact if `len <= sample_size`, extrapolated otherwise).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_resolutions_and_extracts_facets() {
        assert_eq!(normalize_resolution("0M20"), "20cm");
        assert_eq!(normalize_resolution("0M50"), "50cm");
        assert_eq!(normalize_resolution("5M00"), "5m");
        assert_eq!(normalize_resolution("1M"), "1m");

        let (ch, res, th) =
            extract_facets_from_title("BDORTHO_2-0_RVB-0M50_JP2-E080_LAMB93_D005_2023-01-01");
        assert_eq!(ch.as_deref(), Some("RVB"));
        assert_eq!(res.as_deref(), Some("50cm"));
        assert_eq!(th, None);

        let (_, _, th2) =
            extract_facets_from_title("BDTOPO_3-4_TOUSTHEMES_GPKG_LAMB93_D075_2025-03-15");
        assert_eq!(th2.as_deref(), Some("TOUSTHEMES"));
        assert_eq!(
            extract_zone_from_title("BDORTHO_2-0_RVB-0M50_JP2-E080_LAMB93_D02A_2023-01-01")
                .as_deref(),
            Some("D02A")
        );
        assert_eq!(
            extract_date_from_title("BDTOPO_3-4_TOUSTHEMES_GPKG_LAMB93_D075_2025-03-15").as_deref(),
            Some("2025-03-15")
        );
    }

    #[test]
    fn classifies_official_ign_resources_accurately() {
        assert_eq!(
            classify_resource("BDORTHO", "BD ORTHO", &["JP2-E080".into(), "SHP".into()]),
            "ortho_imagerie"
        );
        assert_eq!(
            classify_resource("RGEALTI", "RGE ALTI", &["ASC".into(), "TIFF".into()]),
            "mnt_altimetrie"
        );
        assert_eq!(
            classify_resource("BDTOPO", "BD TOPO", &["GeoParquet".into(), "GPKG".into()]),
            "vectoriel"
        );
        assert_eq!(
            classify_resource("LIDARHD_NUALID", "Nuages", &["COPC".into()]),
            "lidar_nuages"
        );
        assert_eq!(
            classify_resource("PLANIGN", "Plan IGN", &["TIFF".into()]),
            "cartes_raster"
        );
    }
}
