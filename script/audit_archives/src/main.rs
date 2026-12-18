//! Inspect and audit terrain, 3D Tiles, imagery MBTiles, cadastre, and geocoder archives.

use anyhow::{Context, Result};
use clap::Parser;
use flate2::read::GzDecoder;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

mod validate;

#[derive(Parser)]
#[command(
    name = "audit-archives",
    about = "Inspect and audit .sqlite / .mbtiles archives and unpacked 3D Tiles / terrain directories."
)]
struct Args {
    /// Archive files (.sqlite / .mbtiles) or unpacked directories to inspect
    #[arg(short, long, num_args = 1.., required = true)]
    input: Vec<PathBuf>,
    /// Run SQLite PRAGMA quick_check (can take several minutes on >50 GB archives)
    #[arg(long)]
    deep: bool,
    /// Maximum GLB tiles to sample for 3D Tiles property coverage (0 = all tiles)
    #[arg(long, default_value_t = 500)]
    sample_glb: usize,
    /// Verify magic headers (gzip / glTF / WebP / JPEG / PNG) of every tile in parallel
    #[arg(long)]
    verify_magic: bool,
    /// Run strict cesium-native (Unreal / Unity) conformance checks
    #[arg(long)]
    strict_native: bool,
    /// Treat warnings as fatal when --strict-native is enabled
    #[arg(long)]
    fail_on_warn: bool,
    /// Emit structured JSON validation report when --strict-native is enabled
    #[arg(long)]
    json: bool,
}

fn format_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.2} {}", UNITS[i])
}

fn gunzip_if(data: &[u8]) -> Vec<u8> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        if GzDecoder::new(data).read_to_end(&mut out).is_ok() {
            return out;
        }
    }
    data.to_vec()
}

fn detect_profile(meta: &HashMap<String, String>, tables: &[String]) -> &'static str {
    if meta.get("format").map(String::as_str) == Some("cesium-geocoder") {
        return "geocoder";
    }
    if meta.get("cesium_profile").map(String::as_str) == Some("cadastre")
        || tables.iter().any(|t| t == "parcelles")
    {
        return "cadastre";
    }
    if meta.contains_key("tileset.json") || tables.iter().any(|t| t == "subtilesets") {
        return "3dtiles";
    }
    if meta.get("format").map(String::as_str) == Some("quantized-mesh-1.0")
        || meta.contains_key("layer.json")
    {
        return "terrain";
    }
    if tables.iter().any(|t| t == "tiles") {
        return "imagery";
    }
    "unknown"
}

fn inspect_glb_json(raw: &[u8]) -> Option<Value> {
    let data = gunzip_if(raw);
    if data.len() < 20 || &data[..4] != b"glTF" {
        return None;
    }
    let total = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
    let mut off = 12usize;
    while off + 8 <= total.min(data.len()) {
        let clen = u32::from_le_bytes(data[off..off + 4].try_into().ok()?) as usize;
        let ctype = &data[off + 4..off + 8];
        let body = &data[off + 8..(off + 8 + clen).min(data.len())];
        if ctype == b"JSON" {
            return serde_json::from_slice(body).ok();
        }
        off += 8 + clen;
    }
    None
}

fn collect_glb_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_glb_files(&p, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("glb"))
        {
            out.push(p);
        }
    }
}

fn print_dir_glb_metadata_summary(dir: &Path, sample_glb: usize) {
    let mut glbs = Vec::new();
    collect_glb_files(dir, &mut glbs);
    glbs.sort();
    if sample_glb > 0 && glbs.len() > sample_glb {
        glbs.truncate(sample_glb);
    }
    if glbs.is_empty() {
        return;
    }
    let mut ext_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut meta_classes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut total_features = 0usize;
    for p in &glbs {
        let Ok(bytes) = std::fs::read(p) else {
            continue;
        };
        let Some(g) = inspect_glb_json(&bytes) else {
            continue;
        };
        if let Some(exts) = g.get("extensionsUsed").and_then(Value::as_array) {
            for e in exts.iter().filter_map(Value::as_str) {
                *ext_counts.entry(e.to_string()).or_default() += 1;
            }
        }
        if let Some(sm) = g
            .get("extensions")
            .and_then(|e| e.get("EXT_structural_metadata"))
        {
            if let Some(tables) = sm.get("propertyTables").and_then(Value::as_array) {
                for t in tables {
                    total_features += t.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                }
            }
            if let Some(classes) = sm
                .get("schema")
                .and_then(|s| s.get("classes"))
                .and_then(Value::as_object)
            {
                for (cname, cobj) in classes {
                    let entry = meta_classes.entry(cname.clone()).or_default();
                    if let Some(props) = cobj.get("properties").and_then(Value::as_object) {
                        for (pname, pobj) in props {
                            let ty = pobj
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("UNKNOWN")
                                .to_string();
                            entry.insert(pname.clone(), ty);
                        }
                    }
                }
            }
        }
    }
    if !ext_counts.is_empty() {
        let summary: Vec<String> = ext_counts
            .into_iter()
            .map(|(k, v)| format!("{k} ({v}/{})", glbs.len()))
            .collect();
        println!("  glTF extensions      : {}", summary.join(", "));
    }
    if !meta_classes.is_empty() {
        println!(
            "  Structural metadata  : {total_features} features across {} class(es)",
            meta_classes.len()
        );
        for (cname, props) in meta_classes {
            let prop_list: Vec<String> =
                props.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
            println!("    class '{cname}' -> {}", prop_list.join(", "));
        }
    }
}

fn inspect_glb_props(raw: &[u8]) -> Option<(usize, Vec<String>)> {
    let data = gunzip_if(raw);
    if data.len() < 12 || &data[..4] != b"glTF" {
        return None;
    }
    let total = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
    let mut off = 12usize;
    let mut gltf: Option<Value> = None;
    let mut bin: &[u8] = &[];
    while off + 8 <= total.min(data.len()) {
        let clen = u32::from_le_bytes(data[off..off + 4].try_into().ok()?) as usize;
        let ctype = &data[off + 4..off + 8];
        let body = &data[off + 8..(off + 8 + clen).min(data.len())];
        if ctype == b"JSON" {
            gltf = serde_json::from_slice(body).ok();
        } else if ctype == b"BIN\0" {
            bin = body;
        }
        off += 8 + clen;
    }
    let g = gltf?;
    let tbl = g
        .get("extensions")?
        .get("EXT_structural_metadata")?
        .get("propertyTables")?
        .get(0)?;
    let count = tbl.get("count")?.as_u64()? as usize;
    let props = tbl.get("properties")?.as_object()?;
    let bvs = g.get("bufferViews")?.as_array()?;
    let mut non_empty_props = Vec::new();
    for (k, v) in props {
        if let (Some(vbv), Some(obv)) = (
            v.get("values").and_then(|x| x.as_u64()).map(|x| x as usize),
            v.get("stringOffsets")
                .and_then(|x| x.as_u64())
                .map(|x| x as usize),
        ) {
            if let (Some(vv), Some(ov)) = (bvs.get(vbv), bvs.get(obv)) {
                let vl = vv.get("byteLength").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                let vs = vv.get("byteOffset").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                let ol = ov.get("byteLength").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                let os = ov.get("byteOffset").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                if vs + vl <= bin.len() && os + ol <= bin.len() && vl > 0 {
                    non_empty_props.push(k.clone());
                }
            }
        } else {
            non_empty_props.push(k.clone());
        }
    }
    Some((count, non_empty_props))
}

fn has_valid_magic(profile: &str, b: &[u8]) -> bool {
    if b.len() < 4 {
        return false;
    }
    match profile {
        "terrain" | "cadastre" => b.starts_with(&[0x1f, 0x8b]),
        "3dtiles" => b.starts_with(&[0x1f, 0x8b]) || b.starts_with(b"glTF"),
        "imagery" => {
            b.starts_with(b"RIFF")
                || b.starts_with(&[0xff, 0xd8, 0xff])
                || b.starts_with(&[0x89, 0x50, 0x4e, 0x47])
        }
        _ => true,
    }
}

fn audit_one(
    path: &Path,
    deep: bool,
    sample_glb: usize,
    verify_magic: bool,
    strict_native: bool,
    json_mode: bool,
) -> Result<Option<validate::ValidationReport>> {
    if path.is_dir() {
        if strict_native {
            let report = validate::validate_directory(path, sample_glb)?;
            if !json_mode {
                println!("============================================================");
                println!("Directory : {}", path.display());
                report.print_human();
                print_dir_glb_metadata_summary(path, sample_glb);
            }
            return Ok(Some(report));
        }
        anyhow::bail!(
            "'{}' is a directory; pass --strict-native to validate unpacked 3D Tiles / terrain",
            path.display()
        );
    }
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!("============================================================");
    println!("Archive : {}", path.display());
    println!("Size    : {}", format_bytes(size));

    let con = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Cannot open '{}'", path.display()))?;

    let tables: Vec<String> = {
        let mut s =
            con.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
        let res = s
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        res
    };

    let mut meta = HashMap::new();
    if tables.iter().any(|t| t == "metadata") {
        let mut s = con.prepare("SELECT name, value FROM metadata")?;
        for row in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (k, v) = row?;
            meta.insert(k, v);
        }
    }

    let profile = detect_profile(&meta, &tables);
    println!("Profile : {profile}");
    println!("Tables  : {}", tables.join(", "));

    for k in [
        "name",
        "format",
        "version",
        "count",
        "bounds",
        "scheme",
        "minzoom",
        "maxzoom",
        "address_enrichment",
        "rnb_enrichment",
    ] {
        if let Some(v) = meta.get(k) {
            println!("  {k:20}: {v}");
        }
    }

    if profile == "geocoder" {
        let cnt: i64 = con.query_row("SELECT COUNT(*) FROM addresses", [], |r| r.get(0))?;
        println!("  addresses rows      : {cnt}");
    }
    if profile == "cadastre" {
        let cnt: i64 = con.query_row("SELECT COUNT(*) FROM parcelles", [], |r| r.get(0))?;
        println!("  parcelles rows      : {cnt}");
    }

    if tables.iter().any(|t| t == "tiles") {
        let mut s = con.prepare(
            "SELECT zoom_level, COUNT(*), COALESCE(SUM(LENGTH(tile_data)), 0),
                    SUM(CASE WHEN tile_data IS NULL OR LENGTH(tile_data) = 0 THEN 1 ELSE 0 END)
             FROM tiles GROUP BY zoom_level ORDER BY zoom_level",
        )?;
        let mut total_tiles = 0i64;
        let mut empty_tiles = 0i64;
        println!("  Zoom pyramid:");
        for row in s.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })? {
            let (z, cnt, bytes, emp) = row?;
            total_tiles += cnt;
            empty_tiles += emp;
            println!(
                "    z={z:2} : {cnt:10} tiles | {:>10} | empty={emp}",
                format_bytes(bytes as u64)
            );
        }
        println!("  Total tiles         : {total_tiles} (empty={empty_tiles})");
    }

    if profile == "3dtiles" && tables.iter().any(|t| t == "tiles") {
        let limit_sql = if sample_glb == 0 {
            "SELECT tile_data FROM tiles".to_string()
        } else {
            format!("SELECT tile_data FROM tiles LIMIT {sample_glb}")
        };
        let mut s = con.prepare(&limit_sql)?;
        let blobs: Vec<Vec<u8>> = s
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let parsed: Vec<(usize, Vec<String>)> = blobs
            .par_iter()
            .filter_map(|b| inspect_glb_props(b))
            .collect();
        let mut feat_total = 0usize;
        let mut prop_tiles: BTreeMap<String, usize> = BTreeMap::new();
        for (c, props) in &parsed {
            feat_total += *c;
            for p in props {
                *prop_tiles.entry(p.clone()).or_default() += 1;
            }
        }
        println!(
            "  3D Tiles GLB sample : {} / {} valid GLBs ({feat_total} features)",
            parsed.len(),
            blobs.len()
        );
        for (p, n) in prop_tiles {
            let pct = if parsed.is_empty() {
                0.0
            } else {
                n as f64 / parsed.len() as f64 * 100.0
            };
            println!(
                "    prop '{p}': present in {n}/{} sampled tiles ({pct:.1}%)",
                parsed.len()
            );
        }
    }

    if deep {
        let res: String = con.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        println!("  PRAGMA quick_check  : {res}");
    }
    if verify_magic && tables.iter().any(|t| t == "tiles") {
        let mut s = con.prepare("SELECT tile_data FROM tiles")?;
        let mut rows = s.query([])?;
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(16_384);
        let mut checked = 0usize;
        let mut bad = 0usize;
        while let Some(r) = rows.next()? {
            batch.push(r.get(0)?);
            if batch.len() >= 16_384 {
                checked += batch.len();
                bad += batch
                    .par_iter()
                    .filter(|b| !has_valid_magic(profile, b))
                    .count();
                batch.clear();
            }
        }
        if !batch.is_empty() {
            checked += batch.len();
            bad += batch
                .par_iter()
                .filter(|b| !has_valid_magic(profile, b))
                .count();
        }
        println!("  Magic header check  : {checked} tiles checked, invalid={bad}");
    }
    if strict_native && (profile == "3dtiles" || profile == "terrain") {
        let report = validate::validate_sqlite(path, profile, sample_glb)?;
        if !json_mode {
            report.print_human();
        }
        return Ok(Some(report));
    }
    Ok(None)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut reports = Vec::new();
    let mut had_failure = false;
    for p in &args.input {
        if !p.exists() {
            println!("Missing path: {}", p.display());
            had_failure = true;
            continue;
        }
        if let Some(report) = audit_one(
            p,
            args.deep,
            args.sample_glb,
            args.verify_magic,
            args.strict_native,
            args.json,
        )? {
            if report.errors > 0 || (args.fail_on_warn && report.warnings > 0) {
                had_failure = true;
            }
            reports.push(report);
        }
    }
    if args.strict_native && args.json {
        let json_reports: Vec<Value> = reports.iter().map(|r| r.to_json()).collect();
        println!("{}", serde_json::to_string_pretty(&json_reports)?);
    }
    if had_failure {
        anyhow::bail!("Strict cesium-native validation failed");
    }
    Ok(())
}
