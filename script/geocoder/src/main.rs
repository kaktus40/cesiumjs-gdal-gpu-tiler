//! Build an offline geocoder database (`addresses.sqlite`) for `cesium-viewer --geocoder`.
//!
//! Module layout:
//! - `main`: CLI parsing, SQLite schema creation, batch ingestion loop, FTS5 + R*Tree indexing.
//! - `schema`: field alias resolution, row normalization (`make_row`), `Batch`, and `fold_fuzzy`.
//! - `readers`: file discovery + GeoParquet, CSV, GeoJSON, and `.osm.pbf` (`cesium-osm`) readers.
//! - `ban`: optional BAN-PLUS `Lien_Adresse-Parcelle` parcel polygon joiner.

mod ban;
mod readers;
mod schema;

use anyhow::{anyhow, bail, Context, Result};
use ban::apply_ban_plus;
use clap::Parser;
use rayon::prelude::*;
use readers::{
    discover, ext_of, geoparquet_geom_column, read_csv, read_geojson, read_geoparquet,
    read_osm_pbf_batches,
};
use rusqlite::functions::FunctionFlags;
use rusqlite::{params, Connection};
use schema::{fold_fuzzy, log, make_row, Batch, ALIASES};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

/// Command-line arguments for `build-geocoder`.
#[derive(Parser)]
#[command(
    name = "build-geocoder",
    about = "Build an offline FTS5 + R*Tree address database for cesium-viewer --geocoder."
)]
struct Args {
    /// Address files or directories (.parquet, .geojson, .json, .csv, .osm.pbf, .shp, .fgb, .gpkg)
    #[arg(short, long, num_args = 1.., required = true)]
    input: Vec<PathBuf>,
    /// Output SQLite path (e.g. output/addresses.sqlite)
    #[arg(short, long)]
    output: PathBuf,
    /// Optional clip box in EPSG:4326: west,south,east,north
    #[arg(long, allow_hyphen_values = true)]
    bbox: Option<String>,
    /// Override a column mapping, e.g. --field street=road (keys: label, housenumber, suffix,
    /// street, locality, postcode, city, lon, lat)
    #[arg(long = "field", value_name = "KEY=COLUMN")]
    field: Vec<String>,
    /// House-number placeholder meaning 'no number' (default: 99999, BAN convention).
    /// Pass --ignore-number '' to disable.
    #[arg(long = "ignore-number", value_name = "VALUE")]
    ignore_number: Option<Vec<String>>,
    #[arg(long, default_value_t = 200_000)]
    batch_rows: usize,
    /// Do not lower CPU priority
    #[arg(long)]
    no_nice: bool,
    /// Optional BAN-PLUS files or directories (Lien_Adresse-Parcelle*.shp / .dbf / .parquet / .csv)
    /// to attach cadastral parcel polygons (`wkb`) to matching postal addresses (`id_adr` <-> `idu`).
    #[arg(long = "ban-plus", num_args = 1..)]
    ban_plus: Vec<PathBuf>,
}

/// Entry point: parse CLI flags, ingest all input sources in batches into a temporary SQLite
/// database, run optional BAN-PLUS parcel join, build FTS5 + trigram + R*Tree indexes, and
/// atomically rename to `--output`.
fn main() -> Result<()> {
    let args = Args::parse();
    if !args.no_nice {
        // SAFETY: plain libc call lowering our own priority.
        #[cfg(unix)]
        unsafe {
            libc::nice(10);
        }
    }
    let mut overrides = HashMap::new();
    for kv in &args.field {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        if !ALIASES.iter().any(|(a, _)| *a == k) || v.is_empty() {
            bail!("Invalid --field '{kv}'");
        }
        overrides.insert(k.to_string(), v.to_string());
    }
    let mut ignore: HashSet<String> = match &args.ignore_number {
        Some(v) => v.iter().cloned().collect(),
        None => ["99999".to_string()].into(),
    };
    ignore.remove("");
    let bbox = match &args.bbox {
        Some(s) => {
            let v: Vec<f64> = s
                .split(',')
                .map(|x| x.trim().parse::<f64>())
                .collect::<Result<_, _>>()?;
            if v.len() != 4 {
                bail!("--bbox expects west,south,east,north");
            }
            Some(v)
        }
        None => None,
    };

    let files = discover(&args.input)?;
    let out = &args.output;
    if let Some(p) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", out.display()));
    if tmp.exists() {
        std::fs::remove_file(&tmp)?;
    }

    let t0 = Instant::now();
    let mut con = Connection::open(&tmp)?;
    con.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -262144;
         CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE addresses (
             id INTEGER PRIMARY KEY,
             label TEXT NOT NULL,
             housenumber TEXT NOT NULL DEFAULT '',
             street TEXT NOT NULL DEFAULT '',
             postcode TEXT NOT NULL DEFAULT '',
             city TEXT NOT NULL DEFAULT '',
             lon REAL NOT NULL,
             lat REAL NOT NULL,
             wkb BLOB
         );",
    )?;

    let has_ban_plus = !args.ban_plus.is_empty();
    let join_tmp = PathBuf::from(format!("{}.join_tmp", out.display()));
    if join_tmp.exists() {
        let _ = std::fs::remove_file(&join_tmp);
    }
    if has_ban_plus {
        con.execute(
            "ATTACH DATABASE ?1 AS join_db",
            params![join_tmp.to_string_lossy().as_ref()],
        )?;
        con.execute_batch(
            "PRAGMA join_db.journal_mode = OFF;
             PRAGMA join_db.synchronous = OFF;
             CREATE TABLE join_db.tmp_adr_key (id INTEGER PRIMARY KEY, id_adr TEXT NOT NULL);
             CREATE TABLE join_db.tmp_parcel_wkb (idu TEXT PRIMARY KEY, wkb BLOB NOT NULL);
             CREATE TABLE join_db.tmp_adr_parcel (id_adr TEXT NOT NULL, idu TEXT NOT NULL);",
        )?;
    }

    let (mut total, mut scanned) = (0i64, 0usize);
    let (mut w, mut s, mut e, mut n) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let ogr_chunk_size = rayon::current_num_threads().clamp(4, 16);
    for chunk in files.chunks(ogr_chunk_size) {
        let prepared: Vec<Result<(PathBuf, Option<PathBuf>)>> = chunk
            .par_iter()
            .enumerate()
            .map(|(idx, f)| {
                if geoparquet_geom_column(f)?.is_some()
                    || matches!(ext_of(f).as_str(), "csv" | "geojson" | "json" | "pbf")
                {
                    return Ok((f.clone(), None));
                }
                match ext_of(f).as_str() {
                    "fgb" | "shp" | "gpkg" => {
                        let tmp_pq = std::env::temp_dir().join(format!(
                            "build_geocoder_in_{}_{idx}.parquet",
                            std::process::id()
                        ));
                        let status = std::process::Command::new("ogr2ogr")
                            .args(["-t_srs", "EPSG:4326", "-f", "Parquet"])
                            .arg(&tmp_pq)
                            .arg(f)
                            .status()
                            .with_context(|| {
                                format!(
                                    "Failed to invoke `ogr2ogr` to reproject '{}' to EPSG:4326 GeoParquet",
                                    f.display()
                                )
                            })?;
                        if !status.success() {
                            let _ = std::fs::remove_file(&tmp_pq);
                            bail!("ogr2ogr failed on '{}'", f.display());
                        }
                        Ok((f.clone(), Some(tmp_pq)))
                    }
                    other => bail!(
                        "'{}': unsupported format '{other}' (only EPSG:4326 GeoParquet, CSV, GeoJSON and OSM PBF are read \
                         natively; convert with e.g. `ogr2ogr -t_srs EPSG:4326 -f Parquet out.parquet {}`)",
                        f.display(),
                        f.display()
                    ),
                }
            })
            .collect();

        for item in prepared {
            let (f, tmp_pq_opt) = item?;
            log(&format!("Reading '{}'", f.display()));
            let mut sink = |b: Batch| -> Result<()> {
                scanned += b.len();
                let tx = con.transaction()?;
                {
                    let mut st =
                        tx.prepare_cached("INSERT INTO addresses VALUES (?,?,?,?,?,?,?,?,?)")?;
                    let mut st_adr_key = if has_ban_plus {
                        Some(tx.prepare_cached(
                            "INSERT OR IGNORE INTO join_db.tmp_adr_key VALUES (?,?)",
                        )?)
                    } else {
                        None
                    };
                    let mut st_parcel_wkb = if has_ban_plus {
                        Some(tx.prepare_cached(
                            "INSERT OR IGNORE INTO join_db.tmp_parcel_wkb VALUES (?,?)",
                        )?)
                    } else {
                        None
                    };
                    for i in 0..b.len() {
                        let (x, y) = (b.lon[i], b.lat[i]);
                        let mut ok =
                            x.is_finite() && y.is_finite() && x.abs() <= 180.0 && y.abs() <= 90.0;
                        if let Some(bb) = &bbox {
                            ok &= x >= bb[0] && x <= bb[2] && y >= bb[1] && y <= bb[3];
                        }
                        if !ok {
                            continue;
                        }
                        (w, e, s, n) = (w.min(x), e.max(x), s.min(y), n.max(y));
                        let rec: [Option<&str>; 7] = std::array::from_fn(|k| b.get(k, i));
                        let Some(r) = make_row(&rec, &ignore) else {
                            continue;
                        };
                        total += 1;
                        let wkb_blob = b.wkb.as_ref().and_then(|v| v[i].as_deref());
                        st.execute(params![total, r.0, r.1, r.2, r.3, r.4, x, y, wkb_blob])?;
                        if has_ban_plus {
                            if let (Some(blob), Some(idu)) =
                                (wkb_blob, b.idu.as_ref().and_then(|v| v[i].as_deref()))
                            {
                                if let Some(st_p) = &mut st_parcel_wkb {
                                    st_p.execute(params![idu, blob])?;
                                }
                            } else if let Some(id_adr) =
                                b.id_adr.as_ref().and_then(|v| v[i].as_deref())
                            {
                                if let Some(st_a) = &mut st_adr_key {
                                    st_a.execute(params![total, id_adr])?;
                                }
                            }
                        }
                    }
                }
                tx.commit()?;
                let dt = t0.elapsed().as_secs_f64().max(1e-6);
                print!(
                    "\r  {scanned} scanned -> {total} addresses ({:.0}/s)",
                    total as f64 / dt
                );
                std::io::stdout().flush().ok();
                Ok(())
            };
            if let Some(tmp_pq) = tmp_pq_opt {
                let gc = geoparquet_geom_column(&tmp_pq)?.ok_or_else(|| {
                    anyhow!(
                        "ogr2ogr output '{}' has no GeoParquet geometry",
                        tmp_pq.display()
                    )
                })?;
                let res = read_geoparquet(&tmp_pq, &gc, &overrides, args.batch_rows, &mut sink);
                let _ = std::fs::remove_file(&tmp_pq);
                res?;
            } else if let Some(gc) = geoparquet_geom_column(&f)? {
                read_geoparquet(&f, &gc, &overrides, args.batch_rows, &mut sink)?;
            } else {
                match ext_of(&f).as_str() {
                    "csv" => read_csv(&f, &overrides, args.batch_rows, &mut sink)?,
                    "geojson" | "json" => read_geojson(&f, &overrides, args.batch_rows, &mut sink)?,
                    "pbf" => {
                        read_osm_pbf_batches(&f, &bbox, &overrides, args.batch_rows, &mut sink)?
                    }
                    _ => unreachable!(),
                }
            }
            println!();
        }
    }
    if total == 0 {
        drop(con);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&join_tmp);
        bail!("No valid addresses found (check inputs / --bbox / --field)");
    }

    if has_ban_plus {
        apply_ban_plus(&mut con, &args.ban_plus, &join_tmp, args.batch_rows)?;
    }

    log("Building FTS5 full-text index (accent-insensitive)…");
    con.execute_batch(
        "CREATE VIRTUAL TABLE addresses_fts USING fts5(
             label, content='addresses', content_rowid='id',
             tokenize='unicode61 remove_diacritics 2'
         );
         INSERT INTO addresses_fts(addresses_fts) VALUES('rebuild');
         INSERT INTO addresses_fts(addresses_fts) VALUES('optimize');",
    )?;
    log("Building FTS5 trigram fuzzy index (accent-folded labels)…");
    con.create_scalar_function(
        "fold_fuzzy",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let s = ctx.get::<String>(0)?;
            Ok(fold_fuzzy(&s))
        },
    )?;
    con.execute_batch(
        "CREATE VIRTUAL TABLE addresses_trgm USING fts5(label, content='', tokenize='trigram');
         INSERT INTO addresses_trgm(rowid,label) SELECT id, fold_fuzzy(label) FROM addresses;
         INSERT INTO addresses_trgm(addresses_trgm) VALUES('optimize');",
    )?;
    log("Building R*Tree spatial index…");
    con.execute_batch(
        "CREATE VIRTUAL TABLE addresses_rtree USING rtree(id, min_lon, max_lon, min_lat, max_lat);
         INSERT INTO addresses_rtree SELECT id, lon, lon, lat, lat FROM addresses;",
    )?;
    let sources = files
        .iter()
        .map(|f| {
            f.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>()
        .join(";");
    let meta = [
        ("format", "cesium-geocoder".to_string()),
        ("version", "1.0".to_string()),
        ("count", total.to_string()),
        ("bounds", format!("{w:.7},{s:.7},{e:.7},{n:.7}")),
        ("sources", sources),
        (
            "created",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        ),
    ];
    for (k, v) in &meta {
        con.execute("INSERT INTO metadata VALUES (?, ?)", params![k, v])?;
    }
    con.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
    drop(con);
    std::fs::rename(&tmp, out)?;
    let size = std::fs::metadata(out)?.len() as f64 / 1048576.0;
    log(&format!(
        "Done: {total} addresses -> '{}' ({size:.1} MiB) in {:.1} s",
        out.display(),
        t0.elapsed().as_secs_f64()
    ));
    log(&format!(
        "Use it with: cesium-viewer <terrain> --geocoder {}",
        out.display()
    ));
    Ok(())
}
