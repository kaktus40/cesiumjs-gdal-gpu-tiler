//! Standalone zero-dependency HTTP/1.1 Keep-Alive test & CesiumJS visualization server (`cesium-viewer`).
//!
//! Serves both:
//! - SQLite / MBTiles single-file archives (`terrain.sqlite` / `.mbtiles`) via statically bundled SQLite
//! - Classic `{z}/{x}/{y}.terrain` + `layer.json` (and OGC 3D Tiles 1.1) directories
//!
//! Automatically sends CORS headers, `Content-Type: application/vnd.quantized-mesh`,
//! and `Content-Encoding: gzip` when tiles are gzipped, plus an embedded CesiumJS 3D viewer at `/`.

use crate::cadastre::{hit_json as parcel_hit_json, CadastrePool};
use crate::geocoder::{hit_json, query_param, GeocoderPool};
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Lightweight read-only SQLite tile reader backed by statically bundled SQLite
/// (zero GDAL, zero system libsqlite3 dependencies).
struct SqliteTileReader {
    conn: Connection,
}

impl SqliteTileReader {
    fn open(db_path: &Path) -> Result<Self> {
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

    fn get_metadata(&self, name: &str) -> Option<String> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM metadata WHERE name = ?1")
            .ok()?;
        stmt.query_row(params![name], |row| row.get(0)).ok()
    }

    fn get_layer_json(&self) -> Result<String> {
        self.get_metadata("layer.json")
            .ok_or_else(|| anyhow!("Missing 'layer.json' in SQLite metadata table"))
    }

    fn get_tileset_json(&self) -> Result<String> {
        self.get_metadata("tileset.json")
            .ok_or_else(|| anyhow!("Missing 'tileset.json' in SQLite metadata table"))
    }

    fn get_subtileset(&self, uri: &str) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM subtilesets WHERE uri = ?1")
            .ok()?;
        stmt.query_row(params![uri], |row| row.get(0)).ok()
    }

    fn get_tile(&self, z: u8, x: u32, y: u32) -> Option<Vec<u8>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
            )
            .ok()?;
        stmt.query_row(params![z as i64, x as i64, y as i64], |row| row.get(0))
            .ok()
    }

    fn tile_count(&self) -> u64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as u64
    }
}

const EMBEDDED_VIEWER_HTML: &str = include_str!("viewer.html");

/// Reusable pool of read-only SQLite connections with prepared-statement cache & mmap.
struct SqlitePool {
    path: PathBuf,
    idle: Mutex<Vec<SqliteTileReader>>,
    max_idle: usize,
}

impl SqlitePool {
    fn new(path: PathBuf, warm: usize, max_idle: usize) -> Result<Self> {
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

    fn get(&self) -> Result<PooledReader<'_>> {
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

struct PooledReader<'a> {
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

enum ServeSource {
    Dir(PathBuf),
    Sqlite {
        pool: SqlitePool,
        cached_root_json: Option<Arc<String>>,
    },
}

struct ImageryServeMeta {
    ext: String,
    mime: String,
    projection: String,
    minzoom: u8,
    maxzoom: u8,
    bounds: [f64; 4],
    tile_size: u32,
    tilemapresource_xml: Option<String>,
}

struct ImageryServeSource {
    source: ServeSource,
    meta: ImageryServeMeta,
}

/// One named OGC 3D Tiles 1.1 source, served under `/tiles3d/{name}/...`.
struct Tileset3dSource {
    name: String,
    source: ServeSource,
}

const KEEP_ALIVE_TIMEOUT_SECS: u64 = 30;
const KEEP_ALIVE_MAX_REQS: usize = 1000;

fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
    keep_alive: bool,
) -> bool {
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=30, max=1000\r\n"
    } else {
        "Connection: close\r\n"
    };
    let cache_hdr = if extra_headers.contains("Cache-Control:") {
        ""
    } else {
        "Cache-Control: no-cache\r\n"
    };
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: Accept, Origin, Content-Type\r\n\
         {cache_hdr}\
         {conn_hdr}\
         {extra_headers}\r\n",
        body.len()
    );
    // Coalesce small responses into a single write syscall to avoid TCP packet splitting
    if body.len() <= 65_536 {
        let mut packet = Vec::with_capacity(header.len() + body.len());
        packet.extend_from_slice(header.as_bytes());
        packet.extend_from_slice(body);
        stream.write_all(&packet).is_ok()
    } else {
        stream.write_all(header.as_bytes()).is_ok() && stream.write_all(body).is_ok()
    }
}

fn parse_tile_path_with_ext(path: &str, prefix: &str, ext: &str) -> Option<(u8, u32, u32)> {
    let clean = path.strip_prefix(prefix).or_else(|| {
        if prefix == "/tiles/" {
            path.strip_prefix('/')
        } else {
            None
        }
    })?;
    let no_ext = clean.strip_suffix(ext)?;
    let mut parts = no_ext.split('/');
    let z = parts.next()?.parse::<u8>().ok()?;
    let x = parts.next()?.parse::<u32>().ok()?;
    let y = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((z, x, y))
}

fn parse_tile_rel(rel: &str, ext: &str) -> Option<(u8, u32, u32)> {
    let no_ext = rel.strip_suffix(ext)?;
    let mut parts = no_ext.split('/');
    let z = parts.next()?.parse::<u8>().ok()?;
    let x = parts.next()?.parse::<u32>().ok()?;
    let y = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((z, x, y))
}

fn handle_client(
    stream: TcpStream,
    source: &ServeSource,
    tiles3d: &[Tileset3dSource],
    imagery: Option<&ImageryServeSource>,
    geocoder: Option<&GeocoderPool>,
    cadastre: Option<&CadastrePool>,
    viewer_cfg_json: &str,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(KEEP_ALIVE_TIMEOUT_SECS)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::with_capacity(8192, stream);
    let mut req_line = String::new();
    let mut header_line = String::new();

    for req_idx in 0..KEEP_ALIVE_MAX_REQS {
        req_line.clear();
        match reader.read_line(&mut req_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = req_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut tokens = trimmed.split_whitespace();
        let method = tokens.next().unwrap_or("").to_string();
        let raw_target = tokens.next().unwrap_or("/");
        let version = tokens.next().unwrap_or("HTTP/1.1");
        let (path, query) = match raw_target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (raw_target.to_string(), String::new()),
        };

        // Drain request headers and check Connection: close / keep-alive
        let mut client_wants_close = version.eq_ignore_ascii_case("HTTP/1.0");
        loop {
            header_line.clear();
            match reader.read_line(&mut header_line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let h = header_line.trim();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("connection") {
                            let val = v.trim();
                            if val.eq_ignore_ascii_case("close") {
                                client_wants_close = true;
                            } else if val.eq_ignore_ascii_case("keep-alive") {
                                client_wants_close = false;
                            }
                        }
                    }
                }
            }
        }

        let keep_alive = !client_wants_close && (req_idx + 1 < KEEP_ALIVE_MAX_REQS);
        let ok = dispatch_request(
            &mut write_stream,
            &method,
            &path,
            &query,
            source,
            tiles3d,
            imagery,
            geocoder,
            cadastre,
            viewer_cfg_json,
            keep_alive,
        );
        if !ok || !keep_alive {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_request(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    query: &str,
    source: &ServeSource,
    tiles3d: &[Tileset3dSource],
    imagery: Option<&ImageryServeSource>,
    geocoder: Option<&GeocoderPool>,
    cadastre: Option<&CadastrePool>,
    viewer_cfg_json: &str,
    keep_alive: bool,
) -> bool {
    if method == "OPTIONS" {
        return send_response(stream, "204 No Content", "text/plain", "", &[], keep_alive);
    }
    if method != "GET" && method != "HEAD" {
        return send_response(
            stream,
            "405 Method Not Allowed",
            "text/plain",
            "",
            b"Method Not Allowed",
            keep_alive,
        );
    }

    if path == "/" || path == "/index.html" {
        let body = if method == "HEAD" {
            &[][..]
        } else {
            EMBEDDED_VIEWER_HTML.as_bytes()
        };
        return send_response(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            "",
            body,
            keep_alive,
        );
    }

    if path == "/viewer-config.json" {
        let body = if method == "HEAD" {
            &[][..]
        } else {
            viewer_cfg_json.as_bytes()
        };
        return send_response(stream, "200 OK", "application/json", "", body, keep_alive);
    }

    // Optional offline geocoding endpoints (/api/geocode?q=..&limit=8, /api/reverse?lon=..&lat=..&radius=..)
    if path == "/api/geocode" || path == "/api/reverse" {
        let Some(geo) = geocoder else {
            return send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Geocoder not enabled (start cesium-viewer with --geocoder <addresses.sqlite>)",
                keep_alive,
            );
        };
        let result: Result<String> = if path == "/api/geocode" {
            let q = query_param(query, "q").unwrap_or_default();
            let limit = query_param(query, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(8);
            geo.search(&q, limit).map(|hits| {
                format!(
                    "[{}]",
                    hits.iter().map(hit_json).collect::<Vec<_>>().join(",")
                )
            })
        } else {
            let num = |k: &str| query_param(query, k).and_then(|v| v.parse::<f64>().ok());
            match (num("lon"), num("lat")) {
                (Some(lon), Some(lat)) if lon.is_finite() && lat.is_finite() => geo
                    .reverse(lon, lat, num("radius").unwrap_or(150.0))
                    .map(|h| {
                        h.map(|h| hit_json(&h))
                            .unwrap_or_else(|| "null".to_string())
                    }),
                _ => Err(anyhow!("Expected numeric lon & lat query parameters")),
            }
        };
        return match result {
            Ok(json) => {
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    json.as_bytes()
                };
                send_response(
                    stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    "",
                    body,
                    keep_alive,
                )
            }
            Err(e) => {
                let msg = format!("Bad request: {e}");
                send_response(
                    stream,
                    "400 Bad Request",
                    "text/plain",
                    "",
                    msg.as_bytes(),
                    keep_alive,
                )
            }
        };
    }

    // Optional local offline imagery endpoints (/imagery/tilemapresource.xml, /imagery/{z}/{x}/{y}.{ext})
    if let Some(img) = imagery {
        if path == "/imagery/tilemapresource.xml" {
            return if let Some(ref xml) = img.meta.tilemapresource_xml {
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    xml.as_bytes()
                };
                send_response(stream, "200 OK", "application/xml", "", body, keep_alive)
            } else {
                send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"tilemapresource.xml not found",
                    keep_alive,
                )
            };
        }
        let dot_ext = format!(".{}", img.meta.ext);
        let parsed_img = parse_tile_path_with_ext(path, "/imagery/", &dot_ext)
            .or_else(|| parse_tile_path_with_ext(path, "/imagery/", ".webp"))
            .or_else(|| parse_tile_path_with_ext(path, "/imagery/", ".jpg"))
            .or_else(|| parse_tile_path_with_ext(path, "/imagery/", ".jpeg"))
            .or_else(|| parse_tile_path_with_ext(path, "/imagery/", ".png"));
        if let Some((z, x, y)) = parsed_img {
            let tile_opt = match &img.source {
                ServeSource::Dir(dir) => {
                    std::fs::read(dir.join(format!("{z}/{x}/{y}.{}", img.meta.ext))).ok()
                }
                ServeSource::Sqlite { pool, .. } => {
                    pool.get().ok().and_then(|r| r.get_tile(z, x, y))
                }
            };
            return if let Some(bytes) = tile_opt {
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    &bytes[..]
                };
                send_response(
                    stream,
                    "200 OK",
                    &img.meta.mime,
                    "Cache-Control: public, max-age=3600\r\n",
                    body,
                    keep_alive,
                )
            } else {
                send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"Imagery tile not found",
                    keep_alive,
                )
            };
        }
    }

    // Optional cadastral parcel API + draped Mapbox Vector Tiles
    if let Some(cad) = cadastre {
        if let Some(rel) = path.strip_prefix("/cadastre/tiles/") {
            if let Some((z, x, y)) = parse_tile_rel(rel, ".pbf") {
                return match cad.tile(z, x, y) {
                    Ok(Some(bytes)) => {
                        let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
                        let extra = if is_gzip {
                            "Content-Encoding: gzip\r\nCache-Control: public, max-age=3600\r\n"
                        } else {
                            "Cache-Control: public, max-age=3600\r\n"
                        };
                        let body = if method == "HEAD" {
                            &[][..]
                        } else {
                            &bytes[..]
                        };
                        send_response(
                            stream,
                            "200 OK",
                            "application/vnd.mapbox-vector-tile",
                            extra,
                            body,
                            keep_alive,
                        )
                    }
                    _ => send_response(
                        stream,
                        "404 Not Found",
                        "text/plain",
                        "",
                        b"Cadastral tile not found",
                        keep_alive,
                    ),
                };
            }
        }

        if path == "/api/parcelle/search"
            || path == "/api/parcelle/reverse"
            || path == "/api/parcelle/detail"
        {
            let result: Result<String> = if path == "/api/parcelle/search" {
                let q = query_param(query, "q").unwrap_or_default();
                let limit = query_param(query, "limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(8);
                cad.search(&q, limit).map(|hits| {
                    format!(
                        "{{\"results\":[{}]}}",
                        hits.iter()
                            .map(parcel_hit_json)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                })
            } else if path == "/api/parcelle/reverse" {
                let num = |k: &str| query_param(query, k).and_then(|v| v.parse::<f64>().ok());
                match (num("lon"), num("lat")) {
                    (Some(lon), Some(lat)) if lon.is_finite() && lat.is_finite() => {
                        cad.reverse(lon, lat).map(|p| {
                            format!(
                                "{{\"parcel\":{}}}",
                                p.map(|p| parcel_hit_json(&p))
                                    .unwrap_or_else(|| "null".to_string())
                            )
                        })
                    }
                    _ => Err(anyhow!("Expected numeric lon & lat query parameters")),
                }
            } else {
                let id = query_param(query, "id").and_then(|v| v.parse::<i64>().ok());
                let idu = query_param(query, "idu");
                match (id, idu.as_deref()) {
                    (None, None) => Err(anyhow!("Expected an 'id' or 'idu' query parameter")),
                    _ => cad.detail(id, idu.as_deref()).map(|found| match found {
                        Some((hit, geometry)) => format!(
                            "{{\"parcel\":{},\"geometry\":{}}}",
                            parcel_hit_json(&hit),
                            geometry
                        ),
                        None => "{\"parcel\":null}".to_string(),
                    }),
                }
            };
            return match result {
                Ok(json) => {
                    let body = if method == "HEAD" {
                        &[][..]
                    } else {
                        json.as_bytes()
                    };
                    send_response(
                        stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        "",
                        body,
                        keep_alive,
                    )
                }
                Err(e) => {
                    let msg = format!("Bad request: {e}");
                    send_response(
                        stream,
                        "400 Bad Request",
                        "text/plain",
                        "",
                        msg.as_bytes(),
                        keep_alive,
                    )
                }
            };
        }
    }

    // Optional OGC 3D Tiles 1.1 endpoints, one mount point per named source:
    // /tiles3d/{name}/tileset.json, /tiles3d/{name}/sub/*.json, /tiles3d/{name}/{z}/{x}/{y}.glb
    let tiles3d_alias = path == "/tileset.json" && tiles3d.len() == 1;
    if let Some(rest) = path
        .strip_prefix("/tiles3d/")
        .or_else(|| tiles3d_alias.then_some("tileset.json"))
    {
        let (ts, rel) = match rest.split_once('/') {
            Some((name, tail)) => match tiles3d.iter().find(|t| t.name == name) {
                Some(ts) => (ts, tail),
                None if tiles3d.len() == 1 => (&tiles3d[0], rest),
                None => {
                    return send_response(
                        stream,
                        "404 Not Found",
                        "text/plain",
                        "",
                        b"Unknown 3D Tiles source",
                        keep_alive,
                    )
                }
            },
            None if tiles3d.len() == 1 => (&tiles3d[0], rest),
            None => {
                return send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"Unknown 3D Tiles source",
                    keep_alive,
                )
            }
        };
        let src3d = &ts.source;

        if rel == "tileset.json" {
            let json_res: Result<String> = match src3d {
                ServeSource::Dir(dir) => {
                    std::fs::read_to_string(dir.join("tileset.json")).map_err(|e| anyhow!("{e}"))
                }
                ServeSource::Sqlite {
                    pool,
                    cached_root_json,
                } => {
                    if let Some(cached) = cached_root_json {
                        Ok((**cached).clone())
                    } else {
                        pool.get().and_then(|r| r.get_tileset_json())
                    }
                }
            };
            return match json_res {
                Ok(json) => {
                    let body = if method == "HEAD" {
                        &[][..]
                    } else {
                        json.as_bytes()
                    };
                    send_response(stream, "200 OK", "application/json", "", body, keep_alive)
                }
                Err(_) => send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"tileset.json not found",
                    keep_alive,
                ),
            };
        }

        if rel.ends_with(".json") {
            let sub_opt = match src3d {
                ServeSource::Dir(dir) => std::fs::read(dir.join(rel)).ok(),
                ServeSource::Sqlite { pool, .. } => {
                    pool.get().ok().and_then(|r| r.get_subtileset(rel))
                }
            };
            return if let Some(bytes) = sub_opt {
                let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
                let extra = if is_gzip {
                    "Content-Encoding: gzip\r\nCache-Control: public, max-age=3600\r\n"
                } else {
                    "Cache-Control: public, max-age=3600\r\n"
                };
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    &bytes[..]
                };
                send_response(
                    stream,
                    "200 OK",
                    "application/json",
                    extra,
                    body,
                    keep_alive,
                )
            } else {
                send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"Sub-tileset not found",
                    keep_alive,
                )
            };
        }

        if let Some((z, x, y)) = parse_tile_rel(rel, ".glb") {
            let tile_opt = match src3d {
                ServeSource::Dir(dir) => std::fs::read(dir.join(format!("{z}/{x}/{y}.glb"))).ok(),
                ServeSource::Sqlite { pool, .. } => {
                    pool.get().ok().and_then(|r| r.get_tile(z, x, y))
                }
            };
            return if let Some(bytes) = tile_opt {
                let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
                let extra = if is_gzip {
                    "Content-Encoding: gzip\r\nCache-Control: public, max-age=3600\r\n"
                } else {
                    "Cache-Control: public, max-age=3600\r\n"
                };
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    &bytes[..]
                };
                send_response(
                    stream,
                    "200 OK",
                    "model/gltf-binary",
                    extra,
                    body,
                    keep_alive,
                )
            } else {
                send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"3D Tile not found",
                    keep_alive,
                )
            };
        }
    }

    if path == "/layer.json" || path == "/tiles/layer.json" {
        let json_res: Result<String> = match source {
            ServeSource::Dir(dir) => {
                std::fs::read_to_string(dir.join("layer.json")).map_err(|e| anyhow!("{e}"))
            }
            ServeSource::Sqlite {
                pool,
                cached_root_json,
            } => {
                if let Some(cached) = cached_root_json {
                    Ok((**cached).clone())
                } else {
                    pool.get().and_then(|r| r.get_layer_json())
                }
            }
        };
        return match json_res {
            Ok(json) => {
                let body = if method == "HEAD" {
                    &[][..]
                } else {
                    json.as_bytes()
                };
                send_response(stream, "200 OK", "application/json", "", body, keep_alive)
            }
            Err(_) => send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"layer.json not found",
                keep_alive,
            ),
        };
    }

    if let Some((z, x, y)) = parse_tile_path_with_ext(path, "/tiles/", ".terrain") {
        let tile_opt = match source {
            ServeSource::Dir(dir) => {
                let p = dir.join(format!("{z}/{x}/{y}.terrain"));
                std::fs::read(p).ok()
            }
            ServeSource::Sqlite { pool, .. } => pool.get().ok().and_then(|r| r.get_tile(z, x, y)),
        };

        return if let Some(bytes) = tile_opt {
            let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
            let extra = if is_gzip {
                "Content-Encoding: gzip\r\nCache-Control: public, max-age=3600\r\n"
            } else {
                "Cache-Control: public, max-age=3600\r\n"
            };
            let body = if method == "HEAD" {
                &[][..]
            } else {
                &bytes[..]
            };
            send_response(
                stream,
                "200 OK",
                "application/vnd.quantized-mesh",
                extra,
                body,
                keep_alive,
            )
        } else {
            send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Tile not found",
                keep_alive,
            )
        };
    }

    send_response(
        stream,
        "404 Not Found",
        "text/plain",
        "",
        b"Not Found",
        keep_alive,
    )
}

fn open_serve_source(path: &Path, label: &str, is_3dtiles: bool) -> Result<ServeSource> {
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

fn imagery_ext_and_mime(raw: &str) -> (String, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "image/jpeg" => ("jpg".to_string(), "image/jpeg".to_string()),
        "png" | "image/png" => ("png".to_string(), "image/png".to_string()),
        _ => ("webp".to_string(), "image/webp".to_string()),
    }
}

fn parse_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = xml[start..].find('"')?;
    Some(xml[start..start + end].to_string())
}

fn open_imagery_source(path: &Path) -> Result<ImageryServeSource> {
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

/// Start the built-in Cesium quantized-mesh (+ optional 3D Tiles 1.1, offline imagery & geocoder) HTTP server.
#[allow(clippy::too_many_arguments)]
pub fn run_server(
    path: &Path,
    tiles3d_paths: &[(String, PathBuf)],
    imagery_path: Option<&Path>,
    geocoder_path: Option<&Path>,
    cadastre_path: Option<&Path>,
    wms_url: Option<&str>,
    wms_layer: Option<&str>,
    host: &str,
    port: u16,
) -> Result<()> {
    let source = open_serve_source(path, "Terrain", false)?;
    let mut tiles3d: Vec<Tileset3dSource> = Vec::with_capacity(tiles3d_paths.len());
    for (name, p) in tiles3d_paths {
        let src = open_serve_source(p, &format!("3D Tiles [{name}]"), true)?;
        tiles3d.push(Tileset3dSource {
            name: name.clone(),
            source: src,
        });
    }
    let imagery = match imagery_path {
        Some(p) => Some(open_imagery_source(p)?),
        None => None,
    };

    let geocoder = match geocoder_path {
        Some(p) => {
            let g = GeocoderPool::open(p)?;
            println!(
                "Geocoder SQLite '{}' ({} addresses, FTS5 + R*Tree)",
                p.display(),
                g.count
            );
            Some(g)
        }
        None => None,
    };

    let cadastre = match cadastre_path {
        Some(p) => {
            let c = CadastrePool::open(p)?;
            println!(
                "Cadastre SQLite '{}' ({} parcelles, FTS5 + R*Tree + MVT z={}..={})",
                p.display(),
                c.count,
                c.minzoom,
                c.maxzoom
            );
            Some(c)
        }
        None => None,
    };

    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut cfg_parts: Vec<String> = Vec::new();
    if let (Some(u), Some(l)) = (wms_url, wms_layer) {
        cfg_parts.push(format!(
            "\"wmsUrl\":\"{}\",\"wmsLayer\":\"{}\"",
            esc(u),
            esc(l)
        ));
    }
    if let Some(ref img) = imagery {
        let b = img.meta.bounds;
        cfg_parts.push(format!(
            "\"localImagery\":{{\"url\":\"/imagery/{{z}}/{{x}}/{{reverseY}}.{}\",\"projection\":\"{}\",\"minzoom\":{},\"maxzoom\":{},\"tileSize\":{},\"bounds\":[{:.8},{:.8},{:.8},{:.8}]}}",
            esc(&img.meta.ext),
            esc(&img.meta.projection),
            img.meta.minzoom,
            img.meta.maxzoom,
            img.meta.tile_size,
            b[0],
            b[1],
            b[2],
            b[3]
        ));
    }
    if geocoder.is_some() {
        cfg_parts.push("\"hasGeocoder\":true".to_string());
    }
    if !tiles3d.is_empty() {
        let items: Vec<String> = tiles3d
            .iter()
            .map(|t| {
                format!(
                    "{{\"name\":\"{}\",\"url\":\"/tiles3d/{}/tileset.json\"}}",
                    esc(&t.name),
                    esc(&t.name)
                )
            })
            .collect();
        cfg_parts.push(format!("\"tilesets3d\":[{}]", items.join(",")));
    }
    if let Some(ref cad) = cadastre {
        let b = cad.bounds;
        cfg_parts.push(format!(
            "\"cadastre\":{{\"url\":\"/cadastre/tiles/{{z}}/{{x}}/{{y}}.pbf\",\"layer\":\"{}\",\"featureId\":\"{}\",\"minzoom\":{},\"maxzoom\":{},\"bounds\":[{:.8},{:.8},{:.8},{:.8}],\"count\":{}}}",
            esc(&cad.layer),
            esc(&cad.feature_id),
            cad.minzoom,
            cad.maxzoom,
            b[0],
            b[1],
            b[2],
            b[3],
            cad.count
        ));
    }
    let viewer_cfg = format!("{{{}}}", cfg_parts.join(","));

    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)
        .with_context(|| format!("Failed to bind HTTP server on {addr}"))?;

    println!("Serving quantized-mesh-1.0 on http://{addr}/ (HTTP/1.1 Keep-Alive + SQLite pool)");
    println!("  CesiumJS 3D viewer : http://{addr}/");
    println!("  layer.json         : http://{addr}/tiles/layer.json");
    println!("  Tiles URL template : http://{addr}/tiles/{{z}}/{{x}}/{{y}}.terrain");
    for t in &tiles3d {
        println!(
            "  3D Tiles [{name}]    : http://{addr}/tiles3d/{name}/tileset.json",
            name = t.name
        );
    }
    if let Some(ref img) = imagery {
        println!(
            "  Offline imagery    : http://{addr}/imagery/{{z}}/{{x}}/{{y}}.{} ({}, z={}..={})",
            img.meta.ext, img.meta.projection, img.meta.minzoom, img.meta.maxzoom
        );
    }
    if geocoder.is_some() {
        println!(
            "  Geocoder API       : http://{addr}/api/geocode?q=... | /api/reverse?lon=..&lat=.."
        );
    }
    if let Some(ref cad) = cadastre {
        println!(
            "  Cadastre MVT       : http://{addr}/cadastre/tiles/{{z}}/{{x}}/{{y}}.pbf (z={}..={}, {} parcelles)",
            cad.minzoom, cad.maxzoom, cad.count
        );
        println!("  Parcel API         : http://{addr}/api/parcelle/search|reverse|detail");
    }
    if let (Some(u), Some(l)) = (wms_url, wms_layer) {
        println!("  Custom WMS layer   : {l} ({u})");
    }
    println!("Press Ctrl-C to stop.");

    let src = Arc::new(source);
    let src3d = Arc::new(tiles3d);
    let src_img = imagery.map(Arc::new);
    let src_geo = geocoder.map(Arc::new);
    let src_cad = cadastre.map(Arc::new);
    let vcfg = Arc::new(viewer_cfg);
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let s = Arc::clone(&src);
                let s3 = Arc::clone(&src3d);
                let si = src_img.as_ref().map(Arc::clone);
                let sg = src_geo.as_ref().map(Arc::clone);
                let sc = src_cad.as_ref().map(Arc::clone);
                let vc = Arc::clone(&vcfg);
                std::thread::spawn(move || {
                    handle_client(
                        stream,
                        &s,
                        &s3,
                        si.as_deref(),
                        sg.as_deref(),
                        sc.as_deref(),
                        &vc,
                    )
                });
            }
            Err(e) => {
                log::warn!("HTTP accept error: {e}");
            }
        }
    }
    Ok(())
}
