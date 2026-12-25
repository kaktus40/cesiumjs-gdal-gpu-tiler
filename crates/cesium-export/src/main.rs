//! Standalone, zero-external-dependency SQLite / MBTiles -> static files exporter (`cesium-export`).
//!
//! Statically embeds SQLite (`rusqlite/bundled`) and pure-Rust gzip (`flate2`):
//! requires NO GDAL, NO system `libsqlite3`, NO `libdeflate`, and NO GPU drivers on the target host.
//!
//! Module layout:
//! - `main`: CLI parsing, graceful `Ctrl-C` handling, and parallel tile extraction (`export_archive`).
//! - `imagery`: MBTiles imagery metadata + TMS / WMTS / TileJSON manifest generators.
//! - `geocoder`: `cesium-geocoder` export (`geocoder.json`, `addresses.sqlite`, PostGIS & MariaDB SQL).
//! - `web_config`: Apache `.htaccess` and Nginx configuration snippets (`--web-config`).

mod archive;
mod geocoder;
mod imagery;
mod mysql_pyramid;
mod pmtiles;
mod sharding;
#[cfg(test)]
mod tests;
mod web_config;

use anyhow::{anyhow, Context, Result};
use archive::TarWriter;
use clap::Parser;
use flate2::read::GzDecoder;
use geocoder::{export_geocoder, is_geocoder_archive};
use imagery::{
    build_tilejson, build_tms_xml, build_wmts_capabilities, read_imagery_meta, tms_to_xyz,
};
use mysql_pyramid::write_pyramid_mysql_sql;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use web_config::{
    render_3dtiles_web_configs, render_imagery_web_configs, render_terrain_web_configs,
    write_3dtiles_web_configs, write_imagery_web_configs, write_terrain_web_configs,
};

/// Command-line arguments for `cesium-export`.
#[derive(Parser, Debug)]
#[command(
    name = "cesium-export",
    version,
    about = "Standalone zero-dependency SQLite/MBTiles -> static terrain / 3D Tiles / imagery / geocoder exporter (no GDAL, no system SQLite)"
)]
pub(crate) struct Cli {
    /// Input SQLite / MBTiles archive path (terrain, 3D Tiles 1.1, imagery or geocoder auto-detected)
    #[arg(short, long)]
    pub(crate) input: PathBuf,

    /// Destination directory for static tiles and root manifest (layer.json / tileset.json /
    /// tilemapresource.xml / WMTSCapabilities.xml / tilejson.json / geocoder.json)
    #[arg(short, long)]
    pub(crate) output: PathBuf,

    /// Optional minimum zoom level to export
    #[arg(long)]
    pub(crate) min_zoom: Option<u8>,

    /// Optional maximum zoom level to export
    #[arg(long)]
    pub(crate) max_zoom: Option<u8>,

    /// Decompress gzipped tiles during export (only needed if your web server cannot send Content-Encoding: gzip)
    #[arg(long, default_value_t = false)]
    pub(crate) gunzip: bool,

    /// Also write ready-to-use Apache (.htaccess) and Nginx config snippets in the output directory
    #[arg(long, default_value_t = false)]
    pub(crate) web_config: bool,

    /// Number of parallel filesystem writer threads (default: logical_cores - 2)
    #[arg(long)]
    pub(crate) workers: Option<usize>,

    /// Skip files that already exist on disk (resume an interrupted export)
    #[arg(long, default_value_t = false)]
    pub(crate) resume: bool,

    /// Imagery service to publish: TMS rows (default), WMTS GetCapabilities, or XYZ/TileJSON
    #[arg(long, value_enum, default_value = "tms")]
    pub(crate) service: ImageryService,

    /// Public base URL used in WMTS capabilities (default: relative '.')
    #[arg(long)]
    pub(crate) wmts_base_url: Option<String>,

    /// For a `cesium-geocoder` archive, write a standalone PostGIS SQL dump to this file
    #[arg(long, value_name = "FILE.sql")]
    pub(crate) to_postgis: Option<PathBuf>,

    /// For a `cesium-geocoder` or pyramid archive, write a MySQL/MariaDB SQL dump (`.sql` or `.sql.gz`)
    #[arg(long, value_name = "FILE.sql[.gz]")]
    pub(crate) to_mysql: Option<PathBuf>,

    /// Export a pyramid into one or more PMTiles v3 archives (`.pmtiles`)
    #[arg(long, value_name = "FILE.pmtiles")]
    pub(crate) to_pmtiles: Option<PathBuf>,

    /// Split `--to-mysql` or `--to-pmtiles` output into N shards (`tile_column % N`) and emit `<stem>.shards.json`
    #[arg(long, value_name = "N")]
    pub(crate) shards: Option<usize>,

    /// Automatically compute shard count so each shard stays under SIZE (e.g. `45G`, `500M`)
    #[arg(long, value_name = "SIZE", conflicts_with = "shards")]
    pub(crate) max_shard_size: Option<String>,

    /// When exporting 3D Tiles to PMTiles (`--to-pmtiles`), also unpack `tileset.json`,
    /// plain-JSON `sub/*.json`, and binary `.subtree` files into `<stem>_meta/` and record
    /// `meta_dir`/`tileset_json` in `.shards.json`
    #[arg(long, default_value_t = false)]
    pub(crate) unpack_meta_json: bool,

    /// Unpack `tileset.json`, `sub/*.json`, and `.subtree` from a `<stem>_meta.sqlite` (or 3D Tiles
    /// `.sqlite`) into `-o <DIR>` without re-exporting `.glb` tiles, and update any sibling
    /// `<stem>.shards.json` with `meta_dir` / `tileset_json`
    #[arg(long, default_value_t = false)]
    pub(crate) unpack_meta_only: bool,

    /// Preserve 3D Tiles 1.1 `implicitTiling` and `.subtree` payloads when exporting to PMTiles
    /// (enabled automatically for implicit archives; explicit flag for pipeline scripts)
    #[arg(long, default_value_t = false)]
    pub(crate) keep_implicit: bool,

    /// Do not copy the geocoder SQLite database into the export directory
    #[arg(long, default_value_t = false)]
    pub(crate) no_db_copy: bool,

    /// Export a pyramid directly into a single POSIX TAR archive (`.tar`, `.tar.gz`, or `.tgz`)
    /// instead of unpacking millions of individual files on disk
    #[arg(long, value_name = "FILE.tar[.gz]")]
    pub(crate) archive: Option<PathBuf>,

    /// Serve the exported static directory over HTTP/1.1 with CORS, `.terrain` MIME, and automatic `Content-Encoding: gzip`
    #[arg(long, default_value_t = false)]
    pub(crate) serve: bool,

    /// TCP port used by `--serve` (default: 8085)
    #[arg(long, default_value_t = 8085)]
    pub(crate) port: u16,
}

/// Imagery tile addressing and manifest format emitted by `cesium-export`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ImageryService {
    /// TMS bottom-up rows with a complete `tilemapresource.xml` (Cesium-compatible default)
    Tms,
    /// WMTS 1.0.0 capabilities with top-down rows and ResourceURL templates
    Wmts,
    /// XYZ top-down rows with a `tilejson.json` manifest
    Xyz,
}

/// Summary metrics returned by [`export_archive`] and [`export_geocoder`].
pub(crate) struct ExportStats {
    pub(crate) tiles_exported: u64,
    pub(crate) tiles_skipped: u64,
    pub(crate) total_bytes: u64,
    pub(crate) elapsed_secs: f64,
    pub(crate) interrupted: bool,
    pub(crate) geocoder_db: bool,
    pub(crate) postgis_sql: bool,
    pub(crate) mysql_sql: bool,
}

/// Decompress a gzip-compressed tile or sub-tileset payload into raw bytes (`--gunzip`).
pub(crate) fn gunzip_bytes(input: &[u8]) -> Result<Vec<u8>> {
    let mut dec = GzDecoder::new(input);
    let mut out = Vec::with_capacity(input.len() * 2);
    dec.read_to_end(&mut out)?;
    Ok(out)
}

/// Format an elapsed or ETA duration in seconds as `HHh MMm SSs` / `MMm SSs` / `Ss`.
fn format_duration_hms(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--".to_string();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m:02}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Read a single key from the SQLite/MBTiles `metadata` table, returning `None` if absent.
pub(crate) fn get_metadata(conn: &Connection, name: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM metadata WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )
    .ok()
}

/// Encode `s` as an escaped JSON string literal (used when building `tilejson.json` and
/// `geocoder.json`).
pub(crate) fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parse a comma-separated `"west,south,east,north"` bounds string, returning `fallback` on
/// invalid input.
pub(crate) fn parse_bounds4(raw: &str, fallback: [f64; 4]) -> [f64; 4] {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() == 4 {
        if let (Ok(w), Ok(s), Ok(e), Ok(n)) = (
            parts[0].parse::<f64>(),
            parts[1].parse::<f64>(),
            parts[2].parse::<f64>(),
            parts[3].parse::<f64>(),
        ) {
            return [w, s, e, n];
        }
    }
    fallback
}

/// Write `content` atomically to `path` via a sibling `.tmp` file + rename.
pub(crate) fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Export an input SQLite/MBTiles archive (`cli.input`) to static files in `cli.output`.
///
/// Pipeline:
/// 1. Delegate `cesium-geocoder` databases to [`export_geocoder`].
/// 2. Auto-detect archive kind from `metadata` (`tileset.json`, `layer.json`, or `format`).
/// 3. Write root manifest (`tileset.json` / `layer.json` / `tilemapresource.xml` /
///    `WMTSCapabilities.xml` / `tilejson.json`), optional `sub/*.json`, and optional
///    `--web-config` files.
/// 4. Stream `tiles` in chunks of 2,048 rows and write `{z}/{x}/{y}.{ext}` in parallel via
///    Rayon, supporting `--resume` and graceful `Ctrl-C` interruption (`cancel_flag`).
fn export_archive(cli: &Cli, cancel_flag: &Arc<AtomicBool>) -> Result<ExportStats> {
    let t0 = Instant::now();
    // Geocoder archives have no `tiles` table: handle them before any pyramid logic.
    if let Some(stats) = export_geocoder(cli, t0)? {
        return Ok(stats);
    }

    // Direct .tar / .tar.gz -> MariaDB .sql[.gz] or PMTiles v3 conversion.
    let input_lower = cli.input.to_string_lossy().to_ascii_lowercase();
    if input_lower.ends_with(".tar")
        || input_lower.ends_with(".tar.gz")
        || input_lower.ends_with(".tgz")
    {
        let z_min = cli.min_zoom.unwrap_or(0) as i64;
        let z_max = cli.max_zoom.unwrap_or(255) as i64;
        let shards =
            sharding::resolve_shard_count(&cli.input, cli.shards, cli.max_shard_size.as_deref())?;
        let mut written = 0u64;
        let mut wrote_mysql = false;

        if let Some(mysql_path) = &cli.to_mysql {
            if !(cli.resume && sharding::shard_output_path(mysql_path, 0, shards).exists()) {
                written = mysql_pyramid::write_tar_pyramid_mysql_sql(
                    &cli.input, mysql_path, z_min, z_max, cli.gunzip, shards,
                )?;
            }
            wrote_mysql = true;
        }
        if let Some(pmtiles_path) = &cli.to_pmtiles {
            if !(cli.resume && sharding::shard_output_path(pmtiles_path, 0, shards).exists()) {
                written = pmtiles::write_tar_pyramid_pmtiles(
                    &cli.input,
                    pmtiles_path,
                    z_min,
                    z_max,
                    cli.gunzip,
                    shards,
                    cli.unpack_meta_json,
                )?;
            }
        }
        if cli.to_mysql.is_none() && cli.to_pmtiles.is_none() {
            return Err(anyhow!(
                "Tar archive input requires --to-mysql <FILE.sql[.gz]> or --to-pmtiles <FILE.pmtiles>"
            ));
        }
        return Ok(ExportStats {
            tiles_exported: written,
            tiles_skipped: 0,
            total_bytes: 0,
            elapsed_secs: t0.elapsed().as_secs_f64(),
            interrupted: false,
            geocoder_db: false,
            postgis_sql: false,
            mysql_sql: wrote_mysql,
        });
    }

    // Direct .sql / .sql.gz MariaDB pyramid dump -> PMTiles v3 conversion.
    if input_lower.ends_with(".sql") || input_lower.ends_with(".sql.gz") {
        let pmtiles_path = cli
            .to_pmtiles
            .as_ref()
            .ok_or_else(|| anyhow!("SQL dump input requires --to-pmtiles <FILE.pmtiles>"))?;
        let z_min = cli.min_zoom.unwrap_or(0) as i64;
        let z_max = cli.max_zoom.unwrap_or(255) as i64;
        let shards =
            sharding::resolve_shard_count(&cli.input, cli.shards, cli.max_shard_size.as_deref())?;
        let written =
            if !(cli.resume && sharding::shard_output_path(pmtiles_path, 0, shards).exists()) {
                pmtiles::write_sql_pyramid_pmtiles(
                    &cli.input,
                    pmtiles_path,
                    z_min,
                    z_max,
                    cli.gunzip,
                    shards,
                    cli.unpack_meta_json,
                )?
            } else {
                0
            };
        return Ok(ExportStats {
            tiles_exported: written,
            tiles_skipped: 0,
            total_bytes: 0,
            elapsed_secs: t0.elapsed().as_secs_f64(),
            interrupted: false,
            geocoder_db: false,
            postgis_sql: false,
            mysql_sql: false,
        });
    }
    let archive_path = cli.archive.clone().or_else(|| {
        let s = cli.output.to_string_lossy().to_ascii_lowercase();
        (s.ends_with(".tar") || s.ends_with(".tar.gz") || s.ends_with(".tgz"))
            .then(|| cli.output.clone())
    });

    if archive_path.is_none() {
        std::fs::create_dir_all(&cli.output)?;
    }

    let conn = Connection::open_with_flags(&cli.input, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("Failed to open SQLite archive '{}'", cli.input.display()))?;
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 0;
         PRAGMA temp_store = MEMORY;",
    );
    if cli.unpack_meta_only {
        let written = pmtiles::unpack_meta_sqlite_only(&conn, &cli.input, &cli.output)?;
        return Ok(ExportStats {
            tiles_exported: written,
            tiles_skipped: 0,
            total_bytes: 0,
            elapsed_secs: t0.elapsed().as_secs_f64(),
            interrupted: false,
            geocoder_db: false,
            postgis_sql: false,
            mysql_sql: false,
        });
    }
    if cli.to_postgis.is_some() && !is_geocoder_archive(&conn) {
        return Err(anyhow!(
            "--to-postgis requires a cesium-geocoder archive (format='cesium-geocoder')"
        ));
    }

    let z_min = cli.min_zoom.unwrap_or(0) as i64;
    let z_max = cli.max_zoom.unwrap_or(255) as i64;
    let has_mesh_tiles: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='mesh_tiles'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    let total_in_db: u64 = if has_mesh_tiles {
        conn.query_row("SELECT COUNT(*) FROM mesh_tiles", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as u64
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM tiles WHERE zoom_level >= ?1 AND zoom_level <= ?2",
            params![z_min, z_max],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64
    };

    let is_3dtiles = get_metadata(&conn, "tileset.json").is_some()
        && get_metadata(&conn, "layer.json").is_none();
    let is_terrain = get_metadata(&conn, "layer.json").is_some();

    let (is_imagery, manifest_name, manifest_content, tile_ext, imagery_mime) = if is_3dtiles {
        let json = get_metadata(&conn, "tileset.json")
            .ok_or_else(|| anyhow!("Missing 'tileset.json' in SQLite metadata table"))?;
        (
            false,
            "tileset.json",
            json,
            "glb".to_string(),
            String::new(),
        )
    } else if is_terrain {
        let json = get_metadata(&conn, "layer.json")
            .ok_or_else(|| anyhow!("Missing 'layer.json' in SQLite metadata table"))?;
        (
            false,
            "layer.json",
            json,
            "terrain".to_string(),
            String::new(),
        )
    } else if let Some(fmt_raw) = get_metadata(&conn, "format") {
        let meta = read_imagery_meta(&conn, &fmt_raw)?;
        let minzoom = cli.min_zoom.unwrap_or(meta.min_zoom);
        let maxzoom = cli.max_zoom.unwrap_or(meta.max_zoom);
        let (manifest_name, manifest_content) = match cli.service {
            ImageryService::Tms => (
                "tilemapresource.xml",
                build_tms_xml(&meta, minzoom, maxzoom),
            ),
            ImageryService::Wmts => (
                "WMTSCapabilities.xml",
                build_wmts_capabilities(&meta, minzoom, maxzoom, cli.wmts_base_url.as_deref()),
            ),
            ImageryService::Xyz => ("tilejson.json", build_tilejson(&meta, minzoom, maxzoom)),
        };
        (
            true,
            manifest_name,
            manifest_content,
            meta.ext.clone(),
            meta.mime.clone(),
        )
    } else {
        return Err(anyhow!(
            "Unrecognized SQLite archive: missing 'layer.json', 'tileset.json', and imagery 'format' metadata"
        ));
    };

    if cli.to_mysql.is_some() || cli.to_pmtiles.is_some() {
        if has_mesh_tiles {
            return Err(anyhow!(
                "--to-pmtiles / --to-mysql requires a 2D (z, x, y) pyramid; use directory or --archive .tar[.gz] export for build-mesh octree archives"
            ));
        }
        let shards =
            sharding::resolve_shard_count(&cli.input, cli.shards, cli.max_shard_size.as_deref())?;
        let extra = if is_imagery {
            vec![(manifest_name, manifest_content.as_str())]
        } else {
            Vec::new()
        };
        let mut written = 0u64;
        let mut wrote_mysql = false;

        if let Some(mysql_path) = &cli.to_mysql {
            if !(cli.resume && sharding::shard_output_path(mysql_path, 0, shards).exists()) {
                written = write_pyramid_mysql_sql(
                    &conn, mysql_path, z_min, z_max, cli.gunzip, is_imagery, &extra, shards,
                )?;
            }
            wrote_mysql = true;
        }
        if let Some(pmtiles_path) = &cli.to_pmtiles {
            if !(cli.resume && sharding::shard_output_path(pmtiles_path, 0, shards).exists()) {
                written = pmtiles::write_pyramid_pmtiles(
                    &conn,
                    pmtiles_path,
                    z_min,
                    z_max,
                    cli.gunzip,
                    is_imagery,
                    &tile_ext,
                    &extra,
                    shards,
                    cli.unpack_meta_json,
                )?;
            }
        }
        if cli.no_db_copy {
            return Ok(ExportStats {
                tiles_exported: written,
                tiles_skipped: 0,
                total_bytes: 0,
                elapsed_secs: t0.elapsed().as_secs_f64(),
                interrupted: false,
                geocoder_db: false,
                postgis_sql: false,
                mysql_sql: wrote_mysql,
            });
        }
    }

    let mut tar_writer = match &archive_path {
        Some(p) => Some(TarWriter::create(p)?),
        None => None,
    };

    // 1. Write root manifest atomically
    if let Some(ref mut tw) = tar_writer {
        tw.write_file(manifest_name, manifest_content.as_bytes())?;
    } else {
        write_atomic(&cli.output.join(manifest_name), manifest_content.as_bytes())?;
    }

    // 1b. Export optional 3D Tiles external sub-tilesets (sub/*.json)
    if is_3dtiles {
        if let Ok(mut sub_stmt) = conn.prepare("SELECT uri, data FROM subtilesets") {
            if let Ok(mut srows) = sub_stmt.query([]) {
                while let Ok(Some(row)) = srows.next() {
                    let uri: String = row.get(0)?;
                    let blob: Vec<u8> = row.get(1)?;
                    let data = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                        gunzip_bytes(&blob)?
                    } else {
                        blob
                    };
                    if let Some(ref mut tw) = tar_writer {
                        tw.write_file(&uri, &data)?;
                    } else {
                        let dest = cli.output.join(&uri);
                        if let Some(p) = dest.parent() {
                            std::fs::create_dir_all(p)?;
                        }
                        std::fs::write(&dest, data)?;
                    }
                }
            }
        }
    }

    // 2. Optional Apache (.htaccess) & Nginx configuration snippets
    if cli.web_config {
        if let Some(ref mut tw) = tar_writer {
            let cfgs = if is_3dtiles {
                render_3dtiles_web_configs(cli.gunzip)
            } else if is_imagery {
                let service_label = match cli.service {
                    ImageryService::Tms => "TMS",
                    ImageryService::Wmts => "WMTS",
                    ImageryService::Xyz => "XYZ",
                };
                render_imagery_web_configs(service_label, &tile_ext, &imagery_mime, manifest_name)
            } else {
                render_terrain_web_configs(cli.gunzip)
            };
            for (name, content) in cfgs {
                tw.write_file(name, content.as_bytes())?;
            }
        } else if is_3dtiles {
            write_3dtiles_web_configs(&cli.output, cli.gunzip)?;
        } else if is_imagery {
            let service_label = match cli.service {
                ImageryService::Tms => "TMS",
                ImageryService::Wmts => "WMTS",
                ImageryService::Xyz => "XYZ",
            };
            write_imagery_web_configs(
                &cli.output,
                service_label,
                &tile_ext,
                &imagery_mime,
                manifest_name,
            )?;
        } else {
            write_terrain_web_configs(&cli.output, cli.gunzip)?;
        }
    }

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let worker_threads = cli
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .build()?;

    if has_mesh_tiles {
        let mut tiles_exported: u64 = 0;
        let mut tiles_skipped: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut stmt = conn.prepare("SELECT key, data FROM mesh_tiles")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if cancel_flag.load(Ordering::Relaxed) {
                break;
            }
            let key: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let data = if cli.gunzip && blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                gunzip_bytes(&blob)?
            } else {
                blob
            };
            if let Some(ref mut tw) = tar_writer {
                tw.write_file(&key, &data)?;
            } else {
                let dest = cli.output.join(&key);
                if cli.resume && dest.exists() {
                    tiles_skipped += 1;
                    continue;
                }
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                write_atomic(&dest, &data)?;
            }
            tiles_exported += 1;
            total_bytes += data.len() as u64;
        }
        if let Some(tw) = tar_writer {
            tw.finish()?;
        }
        return Ok(ExportStats {
            tiles_exported,
            tiles_skipped,
            total_bytes,
            elapsed_secs: t0.elapsed().as_secs_f64(),
            interrupted: cancel_flag.load(Ordering::Relaxed),
            geocoder_db: false,
            postgis_sql: false,
            mysql_sql: false,
        });
    }

    let mut stmt = conn.prepare(
        "SELECT zoom_level, tile_column, tile_row, tile_data
         FROM tiles
         WHERE zoom_level >= ?1 AND zoom_level <= ?2",
    )?;
    let mut rows = stmt.query(params![z_min, z_max])?;

    const CHUNK_LEN: usize = 2048;
    let mut chunk: Vec<(u8, u32, u32, Vec<u8>)> = Vec::with_capacity(CHUNK_LEN);
    let mut created_dirs: HashSet<(u8, u32)> = HashSet::new();

    let mut tiles_exported: u64 = 0;
    let mut tiles_skipped: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut interrupted = false;

    let is_tty = io::stderr().is_terminal();
    let mut last_draw: Option<Instant> = None;
    let mut wrote_tty_line = false;

    let flush_chunk = |chunk: &mut Vec<(u8, u32, u32, Vec<u8>)>,
                       created_dirs: &mut HashSet<(u8, u32)>,
                       tar_writer: &mut Option<TarWriter>,
                       tiles_exported: &mut u64,
                       tiles_skipped: &mut u64,
                       total_bytes: &mut u64|
     -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(ref mut tw) = tar_writer {
            let payloads: Result<Vec<(String, Vec<u8>)>> = pool.install(|| {
                chunk
                    .par_iter()
                    .map(|(z, x, y, blob)| -> Result<(String, Vec<u8>)> {
                        let rel = format!("{z}/{x}/{y}.{tile_ext}");
                        let data = if !is_imagery
                            && cli.gunzip
                            && blob.len() >= 2
                            && blob[0] == 0x1f
                            && blob[1] == 0x8b
                        {
                            gunzip_bytes(blob.as_slice())?
                        } else {
                            blob.clone()
                        };
                        Ok((rel, data))
                    })
                    .collect()
            });
            for (rel, data) in payloads? {
                tw.write_file(&rel, &data)?;
                *tiles_exported += 1;
                *total_bytes += data.len() as u64;
            }
            chunk.clear();
            return Ok(());
        }
        for &(z, x, _, _) in chunk.iter() {
            if created_dirs.insert((z, x)) {
                std::fs::create_dir_all(cli.output.join(format!("{z}/{x}")))?;
            }
        }
        let results: Result<Vec<(bool, u64)>> = pool.install(|| {
            chunk
                .par_iter()
                .map(|(z, x, y, blob)| -> Result<(bool, u64)> {
                    let dest = cli.output.join(format!("{z}/{x}/{y}.{tile_ext}"));
                    if cli.resume && dest.exists() {
                        return Ok((false, 0));
                    }
                    let owned_raw;
                    let payload: &[u8] = if !is_imagery
                        && cli.gunzip
                        && blob.len() >= 2
                        && blob[0] == 0x1f
                        && blob[1] == 0x8b
                    {
                        owned_raw = gunzip_bytes(blob.as_slice())?;
                        &owned_raw
                    } else {
                        blob.as_slice()
                    };
                    let tmp = dest.with_extension(format!("{tile_ext}.tmp"));
                    std::fs::write(&tmp, payload)?;
                    std::fs::rename(&tmp, &dest)?;
                    Ok((true, payload.len() as u64))
                })
                .collect()
        });
        for (wrote, sz) in results? {
            if wrote {
                *tiles_exported += 1;
                *total_bytes += sz;
            } else {
                *tiles_skipped += 1;
            }
        }
        chunk.clear();
        Ok(())
    };

    while let Some(row) = rows.next()? {
        if cancel_flag.load(Ordering::Relaxed) {
            interrupted = true;
            break;
        }
        let z = row.get::<_, i64>(0)? as u8;
        let x = row.get::<_, i64>(1)? as u32;
        let tms_y = row.get::<_, i64>(2)? as u32;
        // TMS keeps MBTiles bottom-up rows; WMTS / XYZ and MVT use top-down rows.
        let invert_y = matches!(cli.service, ImageryService::Wmts | ImageryService::Xyz);
        let y = if invert_y {
            tms_to_xyz(z, tms_y)
        } else {
            tms_y
        };
        let data: Vec<u8> = row.get(3)?;
        chunk.push((z, x, y, data));

        if chunk.len() >= CHUNK_LEN {
            flush_chunk(
                &mut chunk,
                &mut created_dirs,
                &mut tar_writer,
                &mut tiles_exported,
                &mut tiles_skipped,
                &mut total_bytes,
            )?;
            let done = tiles_exported + tiles_skipped;
            let force = done >= total_in_db;
            let should_draw = force
                || last_draw
                    .map(|p| p.elapsed() >= Duration::from_millis(200))
                    .unwrap_or(true);
            if should_draw {
                last_draw = Some(Instant::now());
                let dt = t0.elapsed().as_secs_f64().max(1e-3);
                let rate = done as f64 / dt;
                let eta_str = if done >= total_in_db {
                    "0s".to_string()
                } else if rate > 0.0 {
                    format_duration_hms((total_in_db - done) as f64 / rate)
                } else {
                    "--".to_string()
                };
                let line = format!(
                    "Export: {}/{} tiles ({:.1}%) | {:.0} tiles/s | elapsed {} | ETA {}",
                    done,
                    total_in_db,
                    100.0 * done as f64 / total_in_db.max(1) as f64,
                    rate,
                    format_duration_hms(dt),
                    eta_str
                );
                if is_tty {
                    let mut err = io::stderr().lock();
                    let _ = write!(err, "\r\x1b[2K{line}");
                    let _ = err.flush();
                    wrote_tty_line = true;
                } else {
                    log::info!("{line}");
                }
            }
        }
    }

    if !interrupted {
        flush_chunk(
            &mut chunk,
            &mut created_dirs,
            &mut tar_writer,
            &mut tiles_exported,
            &mut tiles_skipped,
            &mut total_bytes,
        )?;
        if let Some(tw) = tar_writer {
            tw.finish()?;
        }
    }
    if is_tty && wrote_tty_line {
        let _ = writeln!(io::stderr());
    }

    Ok(ExportStats {
        tiles_exported,
        tiles_skipped,
        total_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        interrupted,
        geocoder_db: false,
        postgis_sql: false,
        mysql_sql: false,
    })
}

/// Binary entry point: initialize logging, install `Ctrl-C` handler, run [`export_archive`],
/// and print export summary.
fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cf_clone = Arc::clone(&cancel_flag);
    let _ = ctrlc::set_handler(move || {
        if !cf_clone.swap(true, Ordering::SeqCst) {
            eprintln!("\n[Ctrl-C] Graceful export shutdown requested...");
        }
    });

    let stats = export_archive(&cli, &cancel_flag)?;
    if stats.interrupted {
        println!(
            "Export paused cleanly after {:.3} s ({} written, {} skipped). Re-run with --resume.",
            stats.elapsed_secs, stats.tiles_exported, stats.tiles_skipped
        );
    } else {
        println!(
            "Export complete in {:.3} s: {} tiles written ({} skipped), {:.1} MiB ({:.0} tiles/s)",
            stats.elapsed_secs,
            stats.tiles_exported,
            stats.tiles_skipped,
            stats.total_bytes as f64 / (1024.0 * 1024.0),
            (stats.tiles_exported + stats.tiles_skipped) as f64 / stats.elapsed_secs.max(1e-6)
        );
        if cli.web_config {
            println!("  Web server configs written in '{}'", cli.output.display());
        }
        if stats.geocoder_db {
            println!(
                "  Geocoder DB: '{}'",
                cli.output.join("addresses.sqlite").display()
            );
        }
        if stats.postgis_sql {
            if let Some(path) = &cli.to_postgis {
                println!("  PostGIS SQL dump: '{}'", path.display());
            }
        }
        if stats.mysql_sql {
            if let Some(path) = &cli.to_mysql {
                println!("  MySQL/MariaDB SQL dump: '{}'", path.display());
            }
        }
        if cli.serve {
            serve_static_dir(&cli.output, cli.port)?;
        }
    }
    Ok(())
}

/// Build an HTTP/1.1 response for a static asset inside `root` with CORS,
/// `.terrain`/`.glb` MIME types, and automatic `Content-Encoding: gzip`.
pub(crate) fn build_static_http_response(root: &Path, req_path: &str) -> Vec<u8> {
    let clean = req_path
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_start_matches('/');
    let rel = if clean.is_empty() {
        "index.html"
    } else {
        clean
    };
    if rel.contains("..") {
        return b"HTTP/1.1 403 Forbidden\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden".to_vec();
    }
    let full = root.join(rel);
    let Ok(bytes) = std::fs::read(&full) else {
        return b"HTTP/1.1 404 Not Found\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found".to_vec();
    };
    let mime = match full.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "terrain" => "application/vnd.quantized-mesh",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "json" => "application/json",
        "subtree" => "application/octet-stream",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "xml" => "application/xml",
        "html" => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    };
    let is_gz = bytes.len() >= 2
        && bytes[0] == 0x1f
        && bytes[1] == 0x8b
        && matches!(
            full.extension().and_then(|e| e.to_str()),
            Some("terrain" | "glb" | "json")
        );
    let gz_hdr = if is_gz {
        "Content-Encoding: gzip\r\n"
    } else {
        ""
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\n{gz_hdr}Content-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Accept, Origin, Content-Type, Range, Authorization\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let mut out = Vec::with_capacity(header.len() + bytes.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&bytes);
    out
}

fn serve_static_dir(root: &Path, port: u16) -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr)?;
    println!(
        "Serving '{}' on http://{}/ (CORS + MIME + gzip enabled; Ctrl-C to stop)",
        root.display(),
        addr
    );
    for stream in listener.incoming().flatten() {
        let mut reader = BufReader::new(&stream);
        let mut first_line = String::new();
        if reader.read_line(&mut first_line).is_err() {
            continue;
        }
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("/");
        let resp = if method == "OPTIONS" {
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, HEAD, OPTIONS\r\nAccess-Control-Allow-Headers: Accept, Origin, Content-Type, Range\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            build_static_http_response(root, path)
        };
        let mut writer = stream;
        let _ = writer.write_all(&resp);
    }
    Ok(())
}
