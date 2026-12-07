//! Data source abstractions and read-only SQLite connection pooling for `cesium-viewer`.
//!
//! Responsibilities:
//! - Pool read-only SQLite/MBTiles connections (`SqlitePool`, `SqliteTileReader`) with
//!   prepared-statement caching and memory-mapped I/O.
//! - Abstract directory vs. SQLite tile sources (`ServeSource`) for Terrain, OGC 3D Tiles
//!   1.1 (`Tileset3dSource`), and Imagery (`NamedImagerySource`, `ImageryServeSource`).
//! - Parse imagery metadata from either MBTiles `metadata` or TMS `tilemapresource.xml`.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Lightweight read-only SQLite tile reader backed by statically bundled SQLite
/// (zero GDAL, zero system `libsqlite3` dependencies).
pub(crate) struct SqliteTileReader {
    conn: Connection,
}

impl SqliteTileReader {
    /// Open `db_path` in read-only, multi-thread (`NO_MUTEX`) mode with 64 MiB cache & 256 MiB mmap.
    pub(crate) fn open(db_path: &Path) -> Result<Self> {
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

    /// Read a key from the `metadata` table using a cached prepared statement.
    pub(crate) fn get_metadata(&self, name: &str) -> Option<String> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM metadata WHERE name = ?1")
            .ok()?;
        stmt.query_row(params![name], |row| row.get(0)).ok()
    }

    /// Read the terrain `layer.json` manifest from `metadata`.
    pub(crate) fn get_layer_json(&self) -> Result<String> {
        self.get_metadata("layer.json")
            .ok_or_else(|| anyhow!("Missing 'layer.json' in SQLite metadata table"))
    }

    /// Read the root 3D Tiles `tileset.json` manifest from `metadata`.
    pub(crate) fn get_tileset_json(&self) -> Result<String> {
        self.get_metadata("tileset.json")
            .ok_or_else(|| anyhow!("Missing 'tileset.json' in SQLite metadata table"))
    }

    /// Fetch an external 3D Tiles sub-tileset payload (e.g. `sub/10_x_y.json`) by URI.
    pub(crate) fn get_subtileset(&self, uri: &str) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM subtilesets WHERE uri = ?1")
            .ok()?;
        stmt.query_row(params![uri], |row| row.get(0)).ok()
    }

    /// Fetch a tile blob `(z, x, y)` from the `tiles` table.
    pub(crate) fn get_tile(&self, z: u8, x: u32, y: u32) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
            )
            .ok()?;
        stmt.query_row(params![z as i64, x as i64, y as i64], |row| row.get(0))
            .ok()
    }

    /// Return total number of rows in the `tiles` table (used for startup banner).
    pub(crate) fn tile_count(&self) -> u64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as u64
    }
}

/// Reusable pool of read-only SQLite connections shared across HTTP worker threads.
pub(crate) struct SqlitePool {
    path: PathBuf,
    idle: Mutex<Vec<SqliteTileReader>>,
    max_idle: usize,
}

impl SqlitePool {
    /// Create a pool for `path`, pre-warming `warm` connections up to `max_idle`.
    pub(crate) fn new(path: PathBuf, warm: usize, max_idle: usize) -> Result<Self> {
        let mut idle = Vec::with_capacity(max_idle);
        for _ in 0..warm.min(max_idle) {
            idle.push(SqliteTileReader::open(&path)?);
        }
        Ok(Self {
            path,
            idle: Mutex::new(idle),
            max_idle,
        })
    }

    /// Borrow an idle reader or open a new one; automatically returned on drop.
    pub(crate) fn get(&self) -> Result<PooledReader<'_>> {
        if let Some(reader) = self.idle.lock().unwrap().pop() {
            return Ok(PooledReader {
                pool: self,
                reader: Some(reader),
            });
        }
        let reader = SqliteTileReader::open(&self.path)?;
        Ok(PooledReader {
            pool: self,
            reader: Some(reader),
        })
    }
}

/// RAII guard returning a [`SqliteTileReader`] to its [`SqlitePool`] on drop.
pub(crate) struct PooledReader<'a> {
    pool: &'a SqlitePool,
    reader: Option<SqliteTileReader>,
}

impl Deref for PooledReader<'_> {
    type Target = SqliteTileReader;
    fn deref(&self) -> &Self::Target {
        self.reader.as_ref().unwrap()
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        if let Some(r) = self.reader.take() {
            let mut guard = self.pool.idle.lock().unwrap();
            if guard.len() < self.pool.max_idle {
                guard.push(r);
            }
        }
    }
}

/// Backing storage for a served Terrain or 3D Tiles dataset (directory tree or SQLite archive).
pub(crate) enum ServeSource {
    Dir(PathBuf),
    Sqlite {
        pool: SqlitePool,
        cached_root_json: Option<Arc<String>>,
    },
}

/// Parsed metadata for an offline imagery pyramid.
pub(crate) struct ImageryServeMeta {
    pub(crate) ext: String,
    pub(crate) mime: String,
    pub(crate) projection: String,
    pub(crate) minzoom: u8,
    pub(crate) maxzoom: u8,
    pub(crate) bounds: [f64; 4],
    pub(crate) tile_size: u32,
    pub(crate) tilemapresource_xml: Option<String>,
}

/// Imagery dataset pairing a [`ServeSource`] with its [`ImageryServeMeta`].
pub(crate) struct ImageryServeSource {
    pub(crate) source: ServeSource,
    pub(crate) meta: ImageryServeMeta,
}

/// One named OGC 3D Tiles 1.1 source, served under `/tiles3d/{name}/...`.
pub(crate) struct Tileset3dSource {
    pub(crate) name: String,
    pub(crate) source: ServeSource,
}

/// One named offline imagery source, served under `/imagery/{name}/...`.
pub(crate) struct NamedImagerySource {
    pub(crate) name: String,
    pub(crate) imagery: ImageryServeSource,
}

/// Open a Terrain or 3D Tiles source from a directory or `.sqlite`/`.mbtiles` file.
///
/// Called by [`crate::server::run_server`] at startup.
pub(crate) fn open_serve_source(path: &Path, label: &str, is_3dtiles: bool) -> Result<ServeSource> {
    let sqlite_path = if path.is_dir() {
        let candidate_db = path.join("terrain.sqlite");
        if candidate_db.exists()
            && !path.join("layer.json").exists()
            && !path.join("tileset.json").exists()
        {
            Some(candidate_db)
        } else {
            None
        }
    } else if path.is_file() {
        Some(path.to_path_buf())
    } else {
        return Err(anyhow!(
            "{label} source '{}' does not exist",
            path.display()
        ));
    };

    if let Some(db) = sqlite_path {
        let pool = SqlitePool::new(db.clone(), 4, 32)?;
        let (count, cached_root_json) = {
            let r = pool.get()?;
            let count = r.tile_count();
            let root = if is_3dtiles {
                r.get_tileset_json().ok().map(Arc::new)
            } else {
                r.get_layer_json().ok().map(Arc::new)
            };
            (count, root)
        };
        println!(
            "{label} SQLite archive '{}' ({} tiles indexed, pooled HTTP/1.1 Keep-Alive)",
            db.display(),
            count
        );
        Ok(ServeSource::Sqlite {
            pool,
            cached_root_json,
        })
    } else {
        Ok(ServeSource::Dir(path.to_path_buf()))
    }
}

/// Map an MBTiles `format` or extension string to `(ext, mime)`.
fn imagery_ext_and_mime(raw: &str) -> (String, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "image/jpeg" => ("jpg".to_string(), "image/jpeg".to_string()),
        "png" | "image/png" => ("png".to_string(), "image/png".to_string()),
        _ => ("webp".to_string(), "image/webp".to_string()),
    }
}

/// Extract an attribute value `attr="..."` from a `tilemapresource.xml` snippet.
fn parse_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = xml[start..].find('"')?;
    Some(xml[start..start + end].to_string())
}

/// Open an offline imagery source (`.mbtiles`/`.sqlite` or TMS directory) and extract its
/// [`ImageryServeMeta`].
///
/// Called by [`crate::server::run_server`] at startup.
pub(crate) fn open_imagery_source(path: &Path) -> Result<ImageryServeSource> {
    let sqlite_path = if path.is_dir() {
        let c1 = path.join("imagery.mbtiles");
        let c2 = path.join("imagery.sqlite");
        if c1.exists() && !path.join("tilemapresource.xml").exists() {
            Some(c1)
        } else if c2.exists() && !path.join("tilemapresource.xml").exists() {
            Some(c2)
        } else {
            None
        }
    } else if path.is_file() {
        Some(path.to_path_buf())
    } else {
        return Err(anyhow!(
            "Imagery source '{}' does not exist",
            path.display()
        ));
    };

    if let Some(db) = sqlite_path {
        let pool = SqlitePool::new(db.clone(), 4, 32)?;
        let (count, meta) = {
            let r = pool.get()?;
            let count = r.tile_count();
            let raw_fmt = r
                .get_metadata("format")
                .unwrap_or_else(|| "webp".to_string());
            let (ext, mime) = imagery_ext_and_mime(&raw_fmt);
            let projection = r
                .get_metadata("projection")
                .unwrap_or_else(|| "EPSG:3857".to_string());
            let minzoom = r
                .get_metadata("minzoom")
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(0);
            let maxzoom = r
                .get_metadata("maxzoom")
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(18);
            let tile_size = r
                .get_metadata("tile_size")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(256);
            let bounds = r
                .get_metadata("bounds")
                .and_then(|b| {
                    let nums: Vec<f64> = b
                        .split(',')
                        .filter_map(|p| p.trim().parse::<f64>().ok())
                        .collect();
                    if nums.len() == 4 {
                        Some([nums[0], nums[1], nums[2], nums[3]])
                    } else {
                        None
                    }
                })
                .unwrap_or([-180.0, -85.051_128_78, 180.0, 85.051_128_78]);
            let tilemapresource_xml = r.get_metadata("tilemapresource.xml");
            (
                count,
                ImageryServeMeta {
                    ext,
                    mime,
                    projection,
                    minzoom,
                    maxzoom,
                    bounds,
                    tile_size,
                    tilemapresource_xml,
                },
            )
        };
        println!(
            "Imagery SQLite archive '{}' ({} tiles, {}, {}, z={}..={})",
            db.display(),
            count,
            meta.ext,
            meta.projection,
            meta.minzoom,
            meta.maxzoom
        );
        Ok(ImageryServeSource {
            source: ServeSource::Sqlite {
                pool,
                cached_root_json: None,
            },
            meta,
        })
    } else {
        let xml = std::fs::read_to_string(path.join("tilemapresource.xml")).ok();
        let (ext, mime) = xml
            .as_deref()
            .and_then(|x| parse_xml_attr(x, "extension"))
            .map(|e| imagery_ext_and_mime(&e))
            .unwrap_or_else(|| ("webp".to_string(), "image/webp".to_string()));
        let projection = xml
            .as_deref()
            .and_then(|x| {
                let s = x.find("<SRS>")? + 5;
                let e = x[s..].find("</SRS>")?;
                Some(x[s..s + e].trim().to_string())
            })
            .unwrap_or_else(|| "EPSG:3857".to_string());
        let tile_size = xml
            .as_deref()
            .and_then(|x| parse_xml_attr(x, "width"))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(256);
        let bounds = xml
            .as_deref()
            .and_then(|x| {
                let minx = parse_xml_attr(x, "minx")?.parse::<f64>().ok()?;
                let miny = parse_xml_attr(x, "miny")?.parse::<f64>().ok()?;
                let maxx = parse_xml_attr(x, "maxx")?.parse::<f64>().ok()?;
                let maxy = parse_xml_attr(x, "maxy")?.parse::<f64>().ok()?;
                Some([minx, miny, maxx, maxy])
            })
            .unwrap_or([-180.0, -85.051_128_78, 180.0, 85.051_128_78]);
        let mut minzoom = 255u8;
        let mut maxzoom = 0u8;
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    if let Some(z) = e.file_name().to_str().and_then(|s| s.parse::<u8>().ok()) {
                        minzoom = minzoom.min(z);
                        maxzoom = maxzoom.max(z);
                    }
                }
            }
        }
        if minzoom == 255 {
            minzoom = 0;
            maxzoom = 18;
        }
        println!(
            "Imagery directory '{}' ({}, {}, z={}..={})",
            path.display(),
            ext,
            projection,
            minzoom,
            maxzoom
        );
        Ok(ImageryServeSource {
            source: ServeSource::Dir(path.to_path_buf()),
            meta: ImageryServeMeta {
                ext,
                mime,
                projection,
                minzoom,
                maxzoom,
                bounds,
                tile_size,
                tilemapresource_xml: xml,
            },
        })
    }
}
