//! Language-agnostic sharding manifest (`.shards.json`) and shard path helpers.
//!
//! When `--shards N` (`N > 1`) is passed to `cesium-export`, pyramids are split evenly
//! across `N` shards using `tile_column % N`, and a `<stem>.shards.json` manifest is
//! written so any API server (PHP, Node.js, Python, Rust) can route `(z, x, y)` requests
//! deterministically without hardcoding shard rules.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// Metadata for one shard in `<stem>.shards.json`.
pub(crate) struct ShardRecord {
    pub(crate) index: usize,
    pub(crate) id: String,
    pub(crate) file: String,
    pub(crate) database: Option<String>,
    pub(crate) tiles: u64,
}

/// Escape a string for JSON string literals.
pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Strip known archive/dump compound extensions (`.sql.gz`, `.tar.gz`, `.sql`, `.pmtiles`, `.tar`).
pub(crate) fn strip_output_ext(path: &Path) -> (String, String) {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pyramid");
    for ext in [".sql.gz", ".tar.gz", ".sql", ".pmtiles", ".tar", ".tgz"] {
        if let Some(stem) = name.strip_suffix(ext) {
            return (stem.to_string(), ext.to_string());
        }
    }
    (name.to_string(), String::new())
}

/// Compute the output path for shard `idx` out of `count`.
///
/// When `count <= 1`, returns `base_path` unchanged.
/// When `count > 1`, inserts `_p{idx}` before the extension.
pub(crate) fn shard_output_path(base_path: &Path, idx: usize, count: usize) -> PathBuf {
    if count <= 1 {
        return base_path.to_path_buf();
    }
    let (stem, ext) = strip_output_ext(base_path);
    let file_name = format!("{stem}_p{idx}{ext}");
    match base_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

/// Compute `<stem>.shards.json` beside `base_path`.
pub(crate) fn shards_manifest_path(base_path: &Path) -> PathBuf {
    let (stem, _) = strip_output_ext(base_path);
    let file_name = format!("{stem}.shards.json");
    match base_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

/// Parse a human-readable byte size such as `40G`, `40GiB`, `500M`, `1024K`, or raw bytes.
pub(crate) fn parse_human_size(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(anyhow!("Empty size string"));
    }
    let lower = s.to_ascii_lowercase();
    let (num_str, mult): (&str, f64) = if let Some(n) = lower.strip_suffix("gib") {
        (n, (1024u64 * 1024 * 1024) as f64)
    } else if let Some(n) = lower.strip_suffix("gb") {
        (n, 1_000_000_000.0)
    } else if let Some(n) = lower.strip_suffix('g') {
        (n, (1024u64 * 1024 * 1024) as f64)
    } else if let Some(n) = lower.strip_suffix("mib") {
        (n, (1024u64 * 1024) as f64)
    } else if let Some(n) = lower.strip_suffix("mb") {
        (n, 1_000_000.0)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, (1024u64 * 1024) as f64)
    } else if let Some(n) = lower.strip_suffix("kib") {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix("kb") {
        (n, 1000.0)
    } else if let Some(n) = lower.strip_suffix('k') {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix('b') {
        (n, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid size '{raw}' (expected e.g. 40G, 500M)"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(anyhow!("Size '{raw}' must be positive"));
    }
    Ok((val * mult).round() as u64)
}

/// Resolve shard count from either `--shards N` or `--max-shard-size <SIZE>`.
pub(crate) fn resolve_shard_count(
    input_path: &Path,
    explicit_shards: Option<usize>,
    max_shard_size: Option<&str>,
) -> Result<usize> {
    if let Some(n) = explicit_shards {
        return Ok(n.max(1));
    }
    if let Some(sz) = max_shard_size {
        let max_bytes = parse_human_size(sz)?;
        let file_len = std::fs::metadata(input_path)?.len();
        let lower = input_path.to_string_lossy().to_ascii_lowercase();
        let est_bytes = if lower.ends_with(".sql") {
            file_len / 2
        } else {
            file_len
        };
        let count = est_bytes.div_ceil(max_bytes).max(1) as usize;
        return Ok(count);
    }
    Ok(1)
}

/// Atomically write `<stem>.shards.json` describing the shard layout.
pub(crate) fn write_shards_manifest(
    base_path: &Path,
    format: &str,
    meta_sqlite: Option<&str>,
    meta_dir: Option<&str>,
    tileset_json: Option<&str>,
    records: &[ShardRecord],
) -> Result<PathBuf> {
    let manifest_path = shards_manifest_path(base_path);
    if let Some(parent) = manifest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let (dataset, _) = strip_output_ext(base_path);

    let mut json = String::with_capacity(512 + records.len() * 160);
    json.push_str("{\n");
    json.push_str("  \"version\": 1,\n");
    json.push_str(&format!("  \"dataset\": \"{}\",\n", json_escape(&dataset)));
    json.push_str(&format!("  \"format\": \"{}\",\n", json_escape(format)));
    json.push_str("  \"strategy\": \"tile_column_modulo\",\n");
    json.push_str(&format!("  \"shard_count\": {},\n", records.len()));
    json.push_str("  \"metadata_shard\": 0,\n");
    if let Some(ms) = meta_sqlite {
        json.push_str(&format!("  \"meta_sqlite\": \"{}\",\n", json_escape(ms)));
    }
    if let Some(md) = meta_dir {
        json.push_str(&format!("  \"meta_dir\": \"{}\",\n", json_escape(md)));
    }
    if let Some(tj) = tileset_json {
        json.push_str(&format!("  \"tileset_json\": \"{}\",\n", json_escape(tj)));
    }
    json.push_str("  \"shards\": [\n");
    for (i, r) in records.iter().enumerate() {
        json.push_str("    {\n");
        json.push_str(&format!("      \"index\": {},\n", r.index));
        json.push_str(&format!("      \"id\": \"{}\",\n", json_escape(&r.id)));
        json.push_str(&format!("      \"file\": \"{}\",\n", json_escape(&r.file)));
        if let Some(db) = &r.database {
            json.push_str(&format!("      \"database\": \"{}\",\n", json_escape(db)));
        }
        json.push_str(&format!("      \"tiles\": {}\n", r.tiles));
        json.push_str(if i + 1 < records.len() {
            "    },\n"
        } else {
            "    }\n"
        });
    }
    json.push_str("  ]\n}\n");

    let mut tmp_name = manifest_path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    std::fs::write(&tmp, json.as_bytes())?;
    std::fs::rename(&tmp, &manifest_path)?;
    Ok(manifest_path)
}
