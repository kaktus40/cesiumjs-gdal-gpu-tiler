//! Standalone zero-dependency HTTP/1.1 Keep-Alive test & CesiumJS visualization server.
//!
//! Responsibilities:
//! - Bind the TCP listener and spawn per-connection Keep-Alive worker threads (`run_server`,
//!   `handle_client`).
//! - Coalesce small HTTP/1.1 responses (`send_response`) and parse `{z}/{x}/{y}.{ext}` paths.
//! - Delegate source opening to `sources` and endpoint routing to `routes`.

use crate::geocoder::GeocoderPool;
use crate::routes::dispatch_request;
use crate::sources::{
    open_imagery_source, open_serve_source, NamedImagerySource, ServeSource, Tileset3dSource,
};
use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const KEEP_ALIVE_TIMEOUT_SECS: u64 = 30;
const KEEP_ALIVE_MAX_REQS: usize = 1000;

/// Write an HTTP/1.1 response with CORS headers and optional `keep-alive` framing to `stream`.
///
/// Small payloads (≤ 64 KiB) are coalesced into a single `write_all` call to avoid TCP
/// packet splitting. Returns `false` if the client socket closed.
pub(crate) fn send_response(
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
    if body.len() <= 65_536 {
        let mut packet = Vec::with_capacity(header.len() + body.len());
        packet.extend_from_slice(header.as_bytes());
        packet.extend_from_slice(body);
        stream.write_all(&packet).is_ok()
    } else {
        stream.write_all(header.as_bytes()).is_ok() && stream.write_all(body).is_ok()
    }
}

/// Parse a `{prefix}{z}/{x}/{y}{ext}` URL path (with root `/{z}/{x}/{y}{ext}` fallback when
/// `prefix == "/tiles/"`).
pub(crate) fn parse_tile_path_with_ext(
    path: &str,
    prefix: &str,
    ext: &str,
) -> Option<(u8, u32, u32)> {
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

/// Parse a relative `{z}/{x}/{y}{ext}` path segment (used for 3D Tiles `.glb` requests).
pub(crate) fn parse_tile_rel(rel: &str, ext: &str) -> Option<(u8, u32, u32)> {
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

/// Serve up to `KEEP_ALIVE_MAX_REQS` sequential HTTP/1.1 requests on a single TCP connection,
/// delegating each request to [`dispatch_request`].
fn handle_client(
    stream: TcpStream,
    source: &ServeSource,
    tiles3d: &[Tileset3dSource],
    imageries: &[NamedImagerySource],
    geocoder: Option<&GeocoderPool>,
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
            imageries,
            geocoder,
            viewer_cfg_json,
            keep_alive,
        );
        if !ok || !keep_alive {
            return;
        }
    }
}

/// Start the built-in Cesium quantized-mesh (+ optional 3D Tiles 1.1, offline imagery &
/// geocoder) HTTP/1.1 server.
///
/// Parameters:
/// - `path`: terrain directory or `.sqlite`/`.mbtiles` archive.
/// - `tiles3d_paths`: list of `(name, path)` pairs for OGC 3D Tiles 1.1 layers.
/// - `imagery_paths`: list of `(name, path)` pairs for offline imagery / vector-raster overlays.
/// - `geocoder_path`: optional `addresses.sqlite` database for `/api/geocode` & `/api/reverse`.
/// - `wms_url`, `wms_layer`: optional external WMS overlay injected into `/viewer-config.json`.
/// - `host`, `port`: bind address.
#[allow(clippy::too_many_arguments)]
pub fn run_server(
    path: &Path,
    tiles3d_paths: &[(String, PathBuf)],
    imagery_paths: &[(String, PathBuf)],
    geocoder_path: Option<&Path>,
    tiles3d_style_path: Option<&Path>,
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
    let mut imageries: Vec<NamedImagerySource> = Vec::with_capacity(imagery_paths.len());
    for (name, p) in imagery_paths {
        let imagery = open_imagery_source(p)?;
        imageries.push(NamedImagerySource {
            name: name.clone(),
            imagery,
        });
    }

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

    let session_ver = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut cfg_parts: Vec<String> = Vec::new();
    if let (Some(u), Some(l)) = (wms_url, wms_layer) {
        cfg_parts.push(format!(
            "\"wmsUrl\":\"{}\",\"wmsLayer\":\"{}\"",
            esc(u),
            esc(l)
        ));
    }
    if !imageries.is_empty() {
        let fmt_img = |n: &NamedImagerySource| {
            let img = &n.imagery;
            let b = img.meta.bounds;
            format!(
                "{{\"name\":\"{}\",\"url\":\"/imagery/{}/{{z}}/{{x}}/{{reverseY}}.{}?v={}\",\"projection\":\"{}\",\"minzoom\":{},\"maxzoom\":{},\"tileSize\":{},\"bounds\":[{:.8},{:.8},{:.8},{:.8}]}}",
                esc(&n.name),
                esc(&n.name),
                esc(&img.meta.ext),
                session_ver,
                esc(&img.meta.projection),
                img.meta.minzoom,
                img.meta.maxzoom,
                img.meta.tile_size,
                b[0],
                b[1],
                b[2],
                b[3]
            )
        };
        let items: Vec<String> = imageries.iter().map(fmt_img).collect();
        cfg_parts.push(format!("\"localImageries\":[{}]", items.join(",")));
        cfg_parts.push(format!("\"localImagery\":{}", fmt_img(&imageries[0])));
    }
    if geocoder.is_some() {
        cfg_parts.push("\"hasGeocoder\":true".to_string());
    }
    if !tiles3d.is_empty() {
        let items: Vec<String> = tiles3d
            .iter()
            .map(|t| {
                format!(
                    "{{\"name\":\"{}\",\"url\":\"/tiles3d/{}/tileset.json?v={}\"}}",
                    esc(&t.name),
                    esc(&t.name),
                    session_ver
                )
            })
            .collect();
        cfg_parts.push(format!("\"tilesets3d\":[{}]", items.join(",")));
    }
    if let Some(style_path) = tiles3d_style_path {
        let raw_style = std::fs::read_to_string(style_path)
            .with_context(|| format!("Failed to read 3D Tiles style '{}'", style_path.display()))?;
        let trimmed = raw_style.trim();
        if !trimmed.starts_with('{') {
            anyhow::bail!(
                "--tiles3d-style '{}' must contain a JSON object",
                style_path.display()
            );
        }
        cfg_parts.push(format!("\"tiles3dStyle\":{trimmed}"));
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
    for n in &imageries {
        let img = &n.imagery;
        println!(
            "  Imagery [{name}]     : http://{addr}/imagery/{name}/{{z}}/{{x}}/{{y}}.{} ({}, z={}..={})",
            img.meta.ext,
            img.meta.projection,
            img.meta.minzoom,
            img.meta.maxzoom,
            name = n.name
        );
    }
    if geocoder.is_some() {
        println!(
            "  Geocoder API       : http://{addr}/api/geocode?q=... | /api/reverse?lon=..&lat=.."
        );
    }
    if let (Some(u), Some(l)) = (wms_url, wms_layer) {
        println!("  Custom WMS layer   : {l} ({u})");
    }
    println!("Press Ctrl-C to stop.");

    let src = Arc::new(source);
    let src3d = Arc::new(tiles3d);
    let src_img = Arc::new(imageries);
    let src_geo = geocoder.map(Arc::new);
    let vcfg = Arc::new(viewer_cfg);
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let s = Arc::clone(&src);
                let s3 = Arc::clone(&src3d);
                let si = Arc::clone(&src_img);
                let sg = src_geo.as_ref().map(Arc::clone);
                let vc = Arc::clone(&vcfg);
                std::thread::spawn(move || handle_client(stream, &s, &s3, &si, sg.as_deref(), &vc));
            }
            Err(e) => {
                log::warn!("HTTP accept error: {e}");
            }
        }
    }
    Ok(())
}
