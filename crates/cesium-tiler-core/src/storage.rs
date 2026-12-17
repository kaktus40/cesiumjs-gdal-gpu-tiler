//! Output storage backends (`dir` filesystem tree and `sqlite` single-file MBTiles WAL)
//! plus exact run-length rectangle compaction for Cesium `layer.json` `available`.

use crate::ellipsoid::{enu_to_ecef_normal, oct_encode_normal};
use crate::gzip_fast::gzip_decompress;
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::quantized_mesh::{decode_quantized_mesh, encode_quantized_mesh_with_extensions};
use crate::rtin_cpu::ExtractedTileMesh;
use crate::tiling::{TileCoord, TileRange};
use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

/// Output container format for generated quantized-mesh tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Classic `{z}/{x}/{y}.terrain` directory tree + `layer.json`.
    Dir,
    /// Single-file ACID SQLite / MBTiles container (`WITHOUT ROWID`, WAL mode).
    Sqlite,
}

/// Abstract output sink accepting batches of encoded `.terrain` tiles and final `layer.json`.
pub trait TileSink {
    /// Persist a batch of encoded tiles (passed by value for zero-copy buffering).
    fn write_batch(&mut self, tiles: Vec<(TileCoord, Vec<u8>)>) -> Result<()>;
    /// Write the final CesiumJS `layer.json` descriptor and archive metadata.
    fn write_layer_json(
        &mut self,
        json: &str,
        bounds_csv: &str,
        minzoom: u8,
        maxzoom: u8,
    ) -> Result<()>;
    /// Write the final OGC 3D Tiles 1.1 `tileset.json` descriptor and archive metadata.
    fn write_tileset_json(
        &mut self,
        json: &str,
        bounds_csv: &str,
        minzoom: u8,
        maxzoom: u8,
    ) -> Result<()>;
    /// Return `true` if a tile coordinate has already been written to this sink.
    fn tile_exists(&self, coord: TileCoord) -> bool;
    /// Flush any buffered writes to durable storage (called before checkpointing and shutdown).
    fn flush(&mut self) -> Result<()>;
    /// Directory where auxiliary working files (`.tin_vrt`, `.tin_checkpoint.bin`) live.
    fn work_dir(&self) -> PathBuf;
}

/// Filesystem directory sink writing `{z}/{x}/{y}.terrain` (or `.glb`) atomically via `.tmp` rename.
pub struct DirectorySink {
    root: PathBuf,
    ext: &'static str,
}

impl DirectorySink {
    /// Create a directory sink rooted at `root`, creating the directory if needed.
    pub fn new(root: PathBuf) -> Result<Self> {
        Self::new_with_ext(root, "terrain")
    }

    /// Create a directory sink writing `{z}/{x}/{y}.{ext}` tiles.
    pub fn new_with_ext(root: PathBuf, ext: &'static str) -> Result<Self> {
        std::fs::create_dir_all(&root)?;
        Ok(Self { root, ext })
    }

    fn tile_path(&self, coord: TileCoord) -> PathBuf {
        if self.ext == "terrain" {
            self.root.join(coord.rel_path())
        } else {
            self.root
                .join(format!("{}/{}/{}.{}", coord.z, coord.x, coord.y, self.ext))
        }
    }
}

impl TileSink for DirectorySink {
    fn write_batch(&mut self, tiles: Vec<(TileCoord, Vec<u8>)>) -> Result<()> {
        tiles
            .par_iter()
            .try_for_each(|(coord, data)| -> Result<()> {
                let dest = self.tile_path(*coord);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let tmp = dest.with_extension(format!("{}.tmp", self.ext));
                std::fs::write(&tmp, data)
                    .with_context(|| format!("Failed to write temp tile '{}'", tmp.display()))?;
                std::fs::rename(&tmp, &dest)
                    .with_context(|| format!("Failed to rename tile to '{}'", dest.display()))?;
                Ok(())
            })
    }

    fn write_layer_json(
        &mut self,
        json: &str,
        _bounds_csv: &str,
        _minzoom: u8,
        _maxzoom: u8,
    ) -> Result<()> {
        let dest = self.root.join("layer.json");
        let tmp = self.root.join("layer.json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    fn write_tileset_json(
        &mut self,
        json: &str,
        _bounds_csv: &str,
        _minzoom: u8,
        _maxzoom: u8,
    ) -> Result<()> {
        let dest = self.root.join("tileset.json");
        let tmp = self.root.join("tileset.json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    fn tile_exists(&self, coord: TileCoord) -> bool {
        self.tile_path(coord).exists()
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn work_dir(&self) -> PathBuf {
        self.root.clone()
    }
}

const SQLITE_BATCH_TILES: usize = 4096;
const SQLITE_BATCH_BYTES: usize = 16 * 1024 * 1024;
const SQLITE_CHANNEL_DEPTH: usize = 16;

enum SqliteCmd {
    WriteBatch(Vec<(TileCoord, Vec<u8>)>),
    WriteLayerJson {
        json: String,
        bounds_csv: String,
        minzoom: u8,
        maxzoom: u8,
        reply: mpsc::Sender<Result<()>>,
    },
    WriteTilesetJson {
        json: String,
        bounds_csv: String,
        minzoom: u8,
        maxzoom: u8,
        reply: mpsc::Sender<Result<()>>,
    },
    TileExists {
        coord: TileCoord,
        reply: mpsc::Sender<bool>,
    },
    Flush {
        truncate_wal: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    Shutdown(mpsc::Sender<Result<()>>),
}

fn sqlite_flush_pending(
    conn: &mut Connection,
    pending: &mut Vec<(TileCoord, Vec<u8>)>,
    pending_bytes: &mut usize,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    // Sort by clustered WITHOUT ROWID PK (z, x, y) for sequential B-tree leaf appends
    pending.sort_unstable_by_key(|(c, _)| (c.z, c.x, c.y));
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (coord, data) in pending.iter() {
            stmt.execute(params![
                coord.z as i64,
                coord.x as i64,
                coord.y as i64,
                data.as_slice()
            ])?;
        }
    }
    tx.commit()?;
    pending.clear();
    *pending_bytes = 0;
    Ok(())
}

/// Single-file ACID SQLite / MBTiles sink (`WITHOUT ROWID` clustered B-tree + WAL mode)
/// backed by a dedicated asynchronous writer thread.
///
/// Overlaps SQLite B-tree sorting, insertion, and WAL syncing with GPU compute + Rayon encoding
/// with zero byte cloning. Always synchronously flushed before checkpointing or shutdown so
/// `--resume` remains 100% ACID crash-safe.
pub struct SqliteSink {
    db_path: PathBuf,
    work_dir: PathBuf,
    tx: Option<SyncSender<SqliteCmd>>,
    worker: Option<JoinHandle<()>>,
}

impl SqliteSink {
    /// Open or create a SQLite / MBTiles archive at `output_path` and spawn its async writer thread.
    pub fn open(output_path: &Path) -> Result<Self> {
        let (db_path, work_dir) = if output_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                e.eq_ignore_ascii_case("sqlite")
                    || e.eq_ignore_ascii_case("mbtiles")
                    || e.eq_ignore_ascii_case("db")
            }) {
            let parent = output_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            std::fs::create_dir_all(parent)?;
            let stem = output_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("terrain");
            (
                output_path.to_path_buf(),
                parent.join(format!(".{stem}_work")),
            )
        } else {
            std::fs::create_dir_all(output_path)?;
            (
                output_path.join("terrain.sqlite"),
                output_path.to_path_buf(),
            )
        };

        std::fs::create_dir_all(&work_dir)?;
        let conn = Connection::open(&db_path)
            .with_context(|| format!("Failed to open SQLite database '{}'", db_path.display()))?;

        conn.execute_batch(
            "
            PRAGMA page_size = 16384;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -262144;
            PRAGMA wal_autocheckpoint = 4000;
            CREATE TABLE IF NOT EXISTS metadata (
                name TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tiles (
                zoom_level INTEGER NOT NULL,
                tile_column INTEGER NOT NULL,
                tile_row INTEGER NOT NULL,
                tile_data BLOB NOT NULL,
                PRIMARY KEY (zoom_level, tile_column, tile_row)
            ) WITHOUT ROWID;
            ",
        )
        .context("Failed to initialize SQLite MBTiles schema")?;

        let (tx, rx) = mpsc::sync_channel::<SqliteCmd>(SQLITE_CHANNEL_DEPTH);
        let worker = std::thread::Builder::new()
            .name("sqlite-sink-writer".to_string())
            .spawn(move || {
                let mut conn = conn;
                let mut pending: Vec<(TileCoord, Vec<u8>)> =
                    Vec::with_capacity(SQLITE_BATCH_TILES);
                let mut pending_bytes: usize = 0;
                let mut sticky_err: Option<String> = None;

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        SqliteCmd::WriteBatch(tiles) => {
                            if sticky_err.is_some() {
                                continue;
                            }
                            for (coord, data) in tiles {
                                pending_bytes += data.len();
                                pending.push((coord, data));
                            }
                            if pending.len() >= SQLITE_BATCH_TILES
                                || pending_bytes >= SQLITE_BATCH_BYTES
                            {
                                if let Err(e) =
                                    sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes)
                                {
                                    sticky_err = Some(format!("{e:#}"));
                                }
                            }
                        }
                        SqliteCmd::WriteLayerJson {
                            json,
                            bounds_csv,
                            minzoom,
                            maxzoom,
                            reply,
                        } => {
                            let res = if let Some(ref e) = sticky_err {
                                Err(anyhow!("SQLite writer error: {e}"))
                            } else {
                                sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes)
                                    .and_then(|()| {
                                        let tx = conn.transaction()?;
                                        let min_s = minzoom.to_string();
                                        let max_s = maxzoom.to_string();
                                        let entries = [
                                            ("name", "tin-quantized-mesh"),
                                            ("format", "quantized-mesh-1.0"),
                                            ("scheme", "tms"),
                                            ("projection", "EPSG:4326"),
                                            ("bounds", bounds_csv.as_str()),
                                            ("minzoom", min_s.as_str()),
                                            ("maxzoom", max_s.as_str()),
                                            ("layer.json", json.as_str()),
                                        ];
                                        {
                                            let mut stmt = tx.prepare_cached(
                                                "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                                            )?;
                                            for (k, v) in entries {
                                                stmt.execute(params![k, v])?;
                                            }
                                        }
                                        tx.commit()?;
                                        let _ = conn.execute_batch("PRAGMA optimize;");
                                        Ok(())
                                    })
                            };
                            let _ = reply.send(res);
                        }
                        SqliteCmd::WriteTilesetJson {
                            json,
                            bounds_csv,
                            minzoom,
                            maxzoom,
                            reply,
                        } => {
                            let res = if let Some(ref e) = sticky_err {
                                Err(anyhow!("SQLite writer error: {e}"))
                            } else {
                                sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes)
                                    .and_then(|()| {
                                        let tx = conn.transaction()?;
                                        let min_s = minzoom.to_string();
                                        let max_s = maxzoom.to_string();
                                        let entries = [
                                            ("name", "tin-3dtiles-1.1"),
                                            ("format", "3dtiles"),
                                            ("scheme", "tms"),
                                            ("projection", "EPSG:4326"),
                                            ("bounds", bounds_csv.as_str()),
                                            ("minzoom", min_s.as_str()),
                                            ("maxzoom", max_s.as_str()),
                                            ("tileset.json", json.as_str()),
                                        ];
                                        {
                                            let mut stmt = tx.prepare_cached(
                                                "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                                            )?;
                                            for (k, v) in entries {
                                                stmt.execute(params![k, v])?;
                                            }
                                        }
                                        tx.commit()?;
                                        let _ = conn.execute_batch("PRAGMA optimize;");
                                        Ok(())
                                    })
                            };
                            let _ = reply.send(res);
                        }
                        SqliteCmd::TileExists { coord, reply } => {
                            let exists = pending.iter().any(|(c, _)| *c == coord)
                                || conn
                                    .query_row(
                                        "SELECT 1 FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                                        params![coord.z as i64, coord.x as i64, coord.y as i64],
                                        |_| Ok(()),
                                    )
                                    .is_ok();
                            let _ = reply.send(exists);
                        }
                        SqliteCmd::Flush {
                            truncate_wal,
                            reply,
                        } => {
                            let res = if let Some(ref e) = sticky_err {
                                Err(anyhow!("SQLite writer error: {e}"))
                            } else {
                                sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes)
                                    .map(|()| {
                                        if truncate_wal {
                                            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                                        } else {
                                            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                                        }
                                    })
                            };
                            let _ = reply.send(res);
                        }
                        SqliteCmd::Shutdown(reply) => {
                            let res = if let Some(ref e) = sticky_err {
                                Err(anyhow!("SQLite writer error: {e}"))
                            } else {
                                sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes)
                                    .map(|()| {
                                        let _ = conn.execute_batch(
                                            "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                                        );
                                    })
                            };
                            let _ = reply.send(res);
                            break;
                        }
                    }
                }
                let _ = sqlite_flush_pending(&mut conn, &mut pending, &mut pending_bytes);
            })
            .context("Failed to spawn SQLite writer thread")?;

        Ok(Self {
            db_path,
            work_dir,
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Return the path to the underlying `.sqlite` database file.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

impl Drop for SqliteSink {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx.send(SqliteCmd::Shutdown(reply_tx)).is_ok() {
                let _ = reply_rx.recv();
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl TileSink for SqliteSink {
    fn write_batch(&mut self, tiles: Vec<(TileCoord, Vec<u8>)>) -> Result<()> {
        if tiles.is_empty() {
            return Ok(());
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow!("SQLite writer already shut down"))?;
        tx.send(SqliteCmd::WriteBatch(tiles))
            .map_err(|_| anyhow!("SQLite writer thread terminated unexpectedly"))
    }

    fn write_layer_json(
        &mut self,
        json: &str,
        bounds_csv: &str,
        minzoom: u8,
        maxzoom: u8,
    ) -> Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow!("SQLite writer already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(SqliteCmd::WriteLayerJson {
            json: json.to_string(),
            bounds_csv: bounds_csv.to_string(),
            minzoom,
            maxzoom,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("SQLite writer thread terminated unexpectedly"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("SQLite writer thread terminated before replying"))?
    }

    fn write_tileset_json(
        &mut self,
        json: &str,
        bounds_csv: &str,
        minzoom: u8,
        maxzoom: u8,
    ) -> Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow!("SQLite writer already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(SqliteCmd::WriteTilesetJson {
            json: json.to_string(),
            bounds_csv: bounds_csv.to_string(),
            minzoom,
            maxzoom,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("SQLite writer thread terminated unexpectedly"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("SQLite writer thread terminated before replying"))?
    }

    fn tile_exists(&self, coord: TileCoord) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(SqliteCmd::TileExists {
                coord,
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.recv().unwrap_or(false)
    }

    fn flush(&mut self) -> Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow!("SQLite writer already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(SqliteCmd::Flush {
            truncate_wal: true,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("SQLite writer thread terminated unexpectedly"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("SQLite writer thread terminated before replying"))?
    }

    fn work_dir(&self) -> PathBuf {
        self.work_dir.clone()
    }
}

/// Read-only SQLite tile reader (used by `cesium-tiler inspect`).
pub struct SqliteTileReader {
    conn: Connection,
}

impl SqliteTileReader {
    pub fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("Failed to open SQLite archive '{}'", db_path.display()))?;
        let _ = conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA cache_size = -65536;
             PRAGMA mmap_size = 268435456;
             PRAGMA temp_store = MEMORY;",
        );
        Ok(Self { conn })
    }

    pub fn get_metadata(&self, name: &str) -> Option<String> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM metadata WHERE name = ?1")
            .ok()?;
        stmt.query_row(params![name], |row| row.get(0)).ok()
    }

    pub fn get_layer_json(&self) -> Result<String> {
        self.get_metadata("layer.json")
            .ok_or_else(|| anyhow!("Missing 'layer.json' in SQLite metadata table"))
    }

    pub fn get_tileset_json(&self) -> Result<String> {
        self.get_metadata("tileset.json")
            .ok_or_else(|| anyhow!("Missing 'tileset.json' in SQLite metadata table"))
    }

    pub fn get_subtileset(&self, uri: &str) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM subtilesets WHERE uri = ?1")
            .ok()?;
        stmt.query_row(params![uri], |row| row.get(0)).ok()
    }

    pub fn get_tile(&self, z: u8, x: u32, y: u32) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
            )
            .ok()?;
        stmt.query_row(params![z as i64, x as i64, y as i64], |row| row.get(0))
            .ok()
    }

    pub fn tile_count(&self) -> u64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as u64
    }
}

/// Configuration for exporting a SQLite / MBTiles archive into static physical files
/// (`{z}/{x}/{y}.terrain` + `layer.json`) directly servable by Apache or Nginx.
#[derive(Debug, Clone)]
pub struct ExportConfig {
    pub sqlite_path: PathBuf,
    pub output_dir: PathBuf,
    pub min_zoom: Option<u8>,
    pub max_zoom: Option<u8>,
    /// Decompress gzipped `.terrain` blobs during export (useful if the static host cannot send `Content-Encoding: gzip`).
    pub gunzip: bool,
    /// Skip files that already exist on disk.
    pub resume: bool,
    /// Write ready-to-use Apache `.htaccess` and `nginx_terrain.conf` snippets in `output_dir`.
    pub web_config: bool,
    pub workers: Option<usize>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct ExportStats {
    pub tiles_exported: u64,
    pub tiles_skipped: u64,
    pub total_bytes: u64,
    pub elapsed_secs: f64,
    pub interrupted: bool,
}

const APACHE_HTACCESS_GZIP: &str = r#"# Static Cesium quantized-mesh-1.0 configuration for Apache (mod_headers + mod_mime)
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.terrain$">
    ForceType application/vnd.quantized-mesh
    <IfModule mod_headers.c>
        Header set Content-Encoding gzip
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>

<Files "layer.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>
"#;

const APACHE_HTACCESS_RAW: &str = r#"# Static Cesium quantized-mesh-1.0 (uncompressed) configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.terrain$">
    ForceType application/vnd.quantized-mesh
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>
"#;

const NGINX_SNIPPET_GZIP: &str = r#"# Include this location block inside your Nginx server { ... } block:
location /terrain/ {
    alias /path/to/your/exported/tiles/;
    add_header Access-Control-Allow-Origin "*" always;
    add_header Access-Control-Allow-Methods "GET, HEAD, OPTIONS" always;
    add_header Access-Control-Allow-Headers "Accept, Origin, Content-Type" always;

    location ~* \.terrain$ {
        default_type application/vnd.quantized-mesh;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location = /terrain/layer.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }
}
"#;

const APACHE_HTACCESS_3DTILES_GZIP: &str = r#"# Static OGC 3D Tiles 1.1 (.glb gzip) configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.glb$">
    ForceType model/gltf-binary
    <IfModule mod_headers.c>
        Header set Content-Encoding gzip
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>

<Files "tileset.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>
"#;

const NGINX_SNIPPET_3DTILES_GZIP: &str = r#"# Include this location block inside your Nginx server { ... } block:
location /tiles3d/ {
    alias /path/to/your/exported/tiles3d/;
    add_header Access-Control-Allow-Origin "*" always;

    location ~* \.glb$ {
        default_type model/gltf-binary;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location = /tiles3d/tileset.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }
}
"#;

/// Stream a SQLite / MBTiles terrain OR 3D Tiles archive in O(N) linear time (constant RAM)
/// into static physical files (`{z}/{x}/{y}.terrain` + `layer.json`, or `{z}/{x}/{y}.glb` + `tileset.json`)
/// ready for Apache or Nginx.
pub fn export_sqlite_to_dir(cfg: &ExportConfig) -> Result<ExportStats> {
    let t0 = Instant::now();
    std::fs::create_dir_all(&cfg.output_dir)?;

    let reader = SqliteTileReader::open(&cfg.sqlite_path)?;
    let total_in_db = reader.tile_count();

    // Auto-detect terrain (layer.json + .terrain) vs 3D Tiles 1.1 (tileset.json + .glb)
    let is_3dtiles = reader.get_metadata("tileset.json").is_some()
        && reader.get_metadata("layer.json").is_none();
    let (manifest_name, manifest_json, tile_ext) = if is_3dtiles {
        ("tileset.json", reader.get_tileset_json()?, "glb")
    } else {
        ("layer.json", reader.get_layer_json()?, "terrain")
    };

    // 1. Export manifest (layer.json or tileset.json)
    let man_tmp = cfg.output_dir.join(format!("{manifest_name}.tmp"));
    let man_dst = cfg.output_dir.join(manifest_name);
    std::fs::write(&man_tmp, &manifest_json)?;
    std::fs::rename(&man_tmp, &man_dst)?;

    // 1b. Export optional 3D Tiles external sub-tilesets (sub/{z}/{x}/{y}.json) if present
    if is_3dtiles {
        if let Ok(mut sub_stmt) = reader.conn.prepare("SELECT uri, data FROM subtilesets") {
            if let Ok(mut srows) = sub_stmt.query([]) {
                while let Ok(Some(row)) = srows.next() {
                    let uri: String = row.get(0)?;
                    let blob: Vec<u8> = row.get(1)?;
                    let dest = cfg.output_dir.join(&uri);
                    if let Some(p) = dest.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    let data = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                        gzip_decompress(&blob)?
                    } else {
                        blob
                    };
                    std::fs::write(&dest, data)?;
                }
            }
        }
    }

    // Optional Apache .htaccess + Nginx config snippet
    if cfg.web_config {
        if is_3dtiles {
            let ht = if cfg.gunzip {
                APACHE_HTACCESS_3DTILES_GZIP
                    .replace("        Header set Content-Encoding gzip\n", "")
            } else {
                APACHE_HTACCESS_3DTILES_GZIP.to_string()
            };
            std::fs::write(cfg.output_dir.join(".htaccess"), ht)?;
            std::fs::write(
                cfg.output_dir.join("nginx_3dtiles.conf"),
                NGINX_SNIPPET_3DTILES_GZIP,
            )?;
        } else {
            let htaccess = if cfg.gunzip {
                APACHE_HTACCESS_RAW
            } else {
                APACHE_HTACCESS_GZIP
            };
            std::fs::write(cfg.output_dir.join(".htaccess"), htaccess)?;
            std::fs::write(
                cfg.output_dir.join("nginx_terrain.conf"),
                NGINX_SNIPPET_GZIP,
            )?;
        }
    }

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let worker_threads = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .build()?;

    let z_min = cfg.min_zoom.unwrap_or(0) as i64;
    let z_max = cfg.max_zoom.unwrap_or(255) as i64;

    let mut stmt = reader.conn.prepare(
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

    let flush_chunk = |chunk: &mut Vec<(u8, u32, u32, Vec<u8>)>,
                       created_dirs: &mut HashSet<(u8, u32)>,
                       tiles_exported: &mut u64,
                       tiles_skipped: &mut u64,
                       total_bytes: &mut u64|
     -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        // Pre-create unique {z}/{x} directories once on main thread (avoids redundant syscalls)
        for &(z, x, _, _) in chunk.iter() {
            if created_dirs.insert((z, x)) {
                std::fs::create_dir_all(cfg.output_dir.join(format!("{z}/{x}")))?;
            }
        }

        let results: Result<Vec<(bool, u64)>> = pool.install(|| {
            chunk
                .par_iter()
                .map(|(z, x, y, blob)| -> Result<(bool, u64)> {
                    let dest = cfg.output_dir.join(format!("{z}/{x}/{y}.{tile_ext}"));
                    if cfg.resume && dest.exists() {
                        return Ok((false, 0));
                    }
                    let owned_raw;
                    let payload: &[u8] =
                        if cfg.gunzip && blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                            owned_raw = gzip_decompress(blob.as_slice())?;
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

    let mut progress = ProgressReporter::new(t0);
    while let Some(row) = rows.next()? {
        if cfg
            .cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            interrupted = true;
            break;
        }
        let z = row.get::<_, i64>(0)? as u8;
        let x = row.get::<_, i64>(1)? as u32;
        let y = row.get::<_, i64>(2)? as u32;
        let data: Vec<u8> = row.get(3)?;
        chunk.push((z, x, y, data));

        if chunk.len() >= CHUNK_LEN {
            flush_chunk(
                &mut chunk,
                &mut created_dirs,
                &mut tiles_exported,
                &mut tiles_skipped,
                &mut total_bytes,
            )?;
            let done = tiles_exported + tiles_skipped;
            if done % 20_000 < CHUNK_LEN as u64 || done >= total_in_db {
                let dt = progress.elapsed_secs();
                let eta_str = estimate_eta_secs(done, total_in_db, 0, dt)
                    .map(format_duration_hms)
                    .unwrap_or_else(|| "--".to_string());
                let line = format!(
                    "Export: {}/{} tiles ({:.1}%) | {:.0} tiles/s | elapsed {} | ETA {}",
                    done,
                    total_in_db,
                    100.0 * done as f64 / total_in_db.max(1) as f64,
                    done as f64 / dt,
                    format_duration_hms(dt),
                    eta_str
                );
                progress.update(&line, done >= total_in_db);
            }
        }
    }
    progress.finish();

    if !interrupted {
        flush_chunk(
            &mut chunk,
            &mut created_dirs,
            &mut tiles_exported,
            &mut tiles_skipped,
            &mut total_bytes,
        )?;
    }

    Ok(ExportStats {
        tiles_exported,
        tiles_skipped,
        total_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        interrupted,
    })
}

/// Fast in-place repair of low-zoom (`z <= 5`) tiles in an existing terrain SQLite archive:
/// - Rebuilds degenerate 4-vertex flat quads into smooth curved `17×17` spherical meshes
///   so Earth curvature renders cleanly in CesiumJS 3D mode.
/// - Recomputes `horizonOcclusionPoint` & `boundingSphere` (fixing `[0,0,0]` root culling),
///   preserving exact Extension 1 normals, Extension 2 watermask, and Extension 4 metadata!
pub fn repair_low_zoom_sqlite(db_path: &Path) -> Result<usize> {
    let mut conn = Connection::open(db_path)
        .with_context(|| format!("Failed to open SQLite archive '{}'", db_path.display()))?;
    let rows_data: Vec<(u8, u32, u32, Vec<u8>)> = {
        let mut stmt = conn.prepare(
            "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles WHERE zoom_level <= 8",
        )?;
        let iter = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u8,
                r.get::<_, i64>(1)? as u32,
                r.get::<_, i64>(2)? as u32,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut updates: Vec<(u8, u32, u32, Vec<u8>)> = Vec::with_capacity(rows_data.len());
    for (z, x, y, blob) in rows_data {
        let is_gzip = blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b;
        let dec = decode_quantized_mesh(&blob)?;
        let bounds = TileCoord::new(z, x, y).bounds();
        let include_normals = dec.oct_normals.is_some();

        let mesh = if z <= 5
            && dec.u.len() <= 9
            && (dec.header.maximum_height - dec.header.minimum_height).abs() < 1e-3
        {
            // Replace coarse 4-corner flat quad with a smooth 17×17 spherical grid (289 verts, 512 tris)
            const N: usize = 16;
            let h = dec.header.minimum_height;
            let mut u = Vec::with_capacity((N + 1) * (N + 1));
            let mut v = Vec::with_capacity((N + 1) * (N + 1));
            let mut height_q = Vec::with_capacity((N + 1) * (N + 1));
            let mut grid_xy = Vec::with_capacity((N + 1) * (N + 1));
            let mut height_m = Vec::with_capacity((N + 1) * (N + 1));
            let mut oct_normals = Vec::with_capacity((N + 1) * (N + 1));
            for j in 0..=N {
                let lat = bounds.south + (j as f64 / N as f64) * bounds.height_deg();
                let vq = if j == N {
                    32767
                } else {
                    ((j * 32767 + N / 2) / N) as u16
                };
                for i in 0..=N {
                    let lon = bounds.west + (i as f64 / N as f64) * bounds.width_deg();
                    let uq = if i == N {
                        32767
                    } else {
                        ((i * 32767 + N / 2) / N) as u16
                    };
                    u.push(uq);
                    v.push(vq);
                    height_q.push(0);
                    grid_xy.push(((i * 4) as u8, (j * 4) as u8));
                    height_m.push(h);
                    let n_ecef = enu_to_ecef_normal(lon, lat, [0.0, 0.0, 1.0]);
                    oct_normals.push(oct_encode_normal(n_ecef));
                }
            }
            let mut indices = Vec::with_capacity(N * N * 6);
            for j in 0..N {
                for i in 0..N {
                    let i00 = (j * (N + 1) + i) as u16;
                    let i10 = i00 + 1;
                    let i01 = i00 + (N + 1) as u16;
                    let i11 = i01 + 1;
                    indices.extend_from_slice(&[i00, i10, i11, i00, i11, i01]);
                }
            }
            ExtractedTileMesh {
                u,
                v,
                height_q,
                grid_xy,
                height_m,
                oct_normals,
                indices,
                min_height: h,
                max_height: h,
            }
        } else {
            // Preserve existing vertices & triangles, recompute bounding sphere & visible HOP
            let span = dec.header.maximum_height - dec.header.minimum_height;
            let height_m: Vec<f32> = dec
                .height
                .iter()
                .map(|&hq| dec.header.minimum_height + (hq as f32 / 32767.0) * span)
                .collect();
            let vc = dec.u.len();
            let oct_normals = dec.oct_normals.unwrap_or_else(|| vec![[128, 128]; vc]);
            ExtractedTileMesh {
                u: dec.u,
                v: dec.v,
                height_q: dec.height,
                grid_xy: vec![(0, 0); vc],
                height_m,
                oct_normals,
                indices: dec.indices.into_iter().map(|i| i as u16).collect(),
                min_height: dec.header.minimum_height,
                max_height: dec.header.maximum_height,
            }
        };

        let reencoded = encode_quantized_mesh_with_extensions(
            &mesh,
            &bounds,
            include_normals,
            dec.watermask.as_ref(),
            dec.metadata_json.as_deref(),
            is_gzip,
        )?;
        updates.push((z, x, y, reencoded));
    }

    let count = updates.len();
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (z, x, y, data) in &updates {
            stmt.execute(params![*z as i64, *x as i64, *y as i64, data.as_slice()])?;
        }
    }
    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(count)
}

/// Compact incremental tracker of written `(x, y)` coordinates per zoom level,
/// merging horizontal runs on the fly and vertically merging identical spans into exact
/// Cesium `available` rectangles (eliminates 404 requests over empty oceans/gaps!).
#[derive(Debug, Clone, Default)]
pub struct AvailableTracker {
    /// Map `y -> sorted, merged inclusive spans [(start_x, end_x)]`.
    rows: BTreeMap<u32, Vec<(u32, u32)>>,
}

impl AvailableTracker {
    pub fn insert(&mut self, x: u32, y: u32) {
        self.insert_span(y, x, x);
    }

    pub fn insert_span(&mut self, y: u32, start_x: u32, end_x: u32) {
        let spans = self.rows.entry(y).or_default();
        spans.push((start_x, end_x));
        if spans.len() > 1 {
            spans.sort_unstable_by_key(|s| s.0);
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
            for (sx, ex) in spans.drain(..) {
                if let Some(last) = merged.last_mut() {
                    if sx <= last.1.saturating_add(1) {
                        last.1 = last.1.max(ex);
                        continue;
                    }
                }
                merged.push((sx, ex));
            }
            *spans = merged;
        }
    }

    pub fn rows(&self) -> &BTreeMap<u32, Vec<(u32, u32)>> {
        &self.rows
    }

    /// Convert tracked rows into minimal vertically merged Cesium `TileRange` rectangles.
    pub fn to_ranges(&self) -> Vec<TileRange> {
        self.to_ranges_clipped(0, 0, u32::MAX, u32::MAX)
    }

    /// Convert tracked rows clipped to the subtree window `[min_x..=max_x] × [min_y..=max_y]`
    /// in O(subtree rows) time — used to build Extension 4 (`metadata`) availability payloads.
    pub fn to_ranges_clipped(
        &self,
        min_x: u32,
        min_y: u32,
        max_x: u32,
        max_y: u32,
    ) -> Vec<TileRange> {
        let mut active: BTreeMap<(u32, u32), TileRange> = BTreeMap::new();
        let mut finished: Vec<TileRange> = Vec::new();

        for (&y, spans) in self.rows.range(min_y..=max_y) {
            let mut next_active: BTreeMap<(u32, u32), TileRange> = BTreeMap::new();
            for &(sx, ex) in spans {
                if ex < min_x || sx > max_x {
                    continue;
                }
                let csx = sx.max(min_x);
                let cex = ex.min(max_x);
                if let Some(mut rect) = active.remove(&(csx, cex)) {
                    if rect.end_y + 1 == y {
                        rect.end_y = y;
                        next_active.insert((csx, cex), rect);
                        continue;
                    } else {
                        finished.push(rect);
                    }
                }
                next_active.insert(
                    (csx, cex),
                    TileRange {
                        start_x: csx,
                        start_y: y,
                        end_x: cex,
                        end_y: y,
                    },
                );
            }
            for (_, rect) in active {
                finished.push(rect);
            }
            active = next_active;
        }
        for (_, rect) in active {
            finished.push(rect);
        }

        finished.sort_by_key(|r| (r.start_y, r.start_x));
        finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_tracker_merges_disjoint_regions_without_ocean_gap() {
        let mut tr = AvailableTracker::default();
        // Region A (France): x in 10..=12, y in 20..=21
        for y in 20..=21 {
            for x in 10..=12 {
                tr.insert(x, y);
            }
        }
        // Region B (Réunion): x in 50..=51, y in 5..=6
        for y in 5..=6 {
            for x in 50..=51 {
                tr.insert(x, y);
            }
        }
        let ranges = tr.to_ranges();
        assert_eq!(
            ranges,
            vec![
                TileRange {
                    start_x: 50,
                    start_y: 5,
                    end_x: 51,
                    end_y: 6
                },
                TileRange {
                    start_x: 10,
                    start_y: 20,
                    end_x: 12,
                    end_y: 21
                },
            ]
        );
    }
}
