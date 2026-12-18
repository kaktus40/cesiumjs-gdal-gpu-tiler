//! HTTP/1.1 request routing and endpoint handlers for `cesium-viewer`.
//!
//! Endpoints served:
//! - `/` & `/index.html`: embedded CesiumJS 3D viewer (`viewer.html`).
//! - `/viewer-config.json`: runtime JSON config (imagery layers, 3D Tilesets, geocoder flag).
//! - `/api/geocode`, `/api/geocode/detail`, `/api/reverse`: offline FTS5 + R*Tree geocoder.
//! - `/imagery/{name}/...`: offline TMS imagery & rasterized vector overlays.
//! - `/tiles3d/{name}/...`: OGC 3D Tiles 1.1 (`tileset.json`, `sub/*.json`, `{z}/{x}/{y}.glb`).
//! - `/layer.json`, `/tiles/layer.json`, `/tiles/{z}/{x}/{y}.terrain`: quantized-mesh-1.0.

use crate::geocoder::{hit_json, query_param, GeocoderPool};
use crate::server::{parse_tile_path_with_ext, parse_tile_rel, send_response};
use crate::sources::{NamedImagerySource, ServeSource, Tileset3dSource};
use anyhow::{anyhow, Result};
use std::net::TcpStream;

const EMBEDDED_VIEWER_HTML: &str = include_str!("viewer.html");

/// Route one parsed HTTP request (`method`, `path`, `query`) to the appropriate endpoint
/// handler and write the HTTP response to `stream`.
///
/// Called in a Keep-Alive loop by `server::handle_client`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_request(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    query: &str,
    source: &ServeSource,
    tiles3d: &[Tileset3dSource],
    imageries: &[NamedImagerySource],
    geocoder: Option<&GeocoderPool>,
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

    if path == "/api/geocode" || path == "/api/geocode/detail" || path == "/api/reverse" {
        return handle_geocoder(stream, method, path, query, geocoder, keep_alive);
    }

    if let Some(rest) = path.strip_prefix("/imagery/") {
        return handle_imagery(stream, method, rest, imageries, keep_alive);
    }

    let tiles3d_alias = path == "/tileset.json" && tiles3d.len() == 1;
    if let Some(rest) = path
        .strip_prefix("/tiles3d/")
        .or_else(|| tiles3d_alias.then_some("tileset.json"))
    {
        if let Some(ok) = handle_tiles3d(stream, method, rest, tiles3d, keep_alive) {
            return ok;
        }
    }

    if path == "/layer.json" || path == "/tiles/layer.json" {
        return handle_layer_json(stream, method, source, keep_alive);
    }

    if let Some((z, x, y)) = parse_tile_path_with_ext(path, "/tiles/", ".terrain") {
        return handle_terrain_tile(stream, method, source, z, x, y, keep_alive);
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

/// Handle `/api/geocode`, `/api/geocode/detail`, and `/api/reverse` queries against
/// [`GeocoderPool`].
fn handle_geocoder(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    query: &str,
    geocoder: Option<&GeocoderPool>,
    keep_alive: bool,
) -> bool {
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
    } else if path == "/api/geocode/detail" {
        match query_param(query, "id").and_then(|v| v.parse::<i64>().ok()) {
            Some(id) => geo.detail_geojson(id).map(|g| match g {
                Some(gj) => format!("{{\"geometry\":{gj}}}"),
                None => "{\"geometry\":null}".to_string(),
            }),
            None => Err(anyhow!("Expected numeric id query parameter")),
        }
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
    match result {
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
    }
}

/// Handle `/imagery/{name}/tilemapresource.xml` and `/imagery/{name}/{z}/{x}/{y}.{ext}`
/// requests (with single-source `/imagery/{z}/{x}/{y}.{ext}` fallback).
fn handle_imagery(
    stream: &mut TcpStream,
    method: &str,
    rest: &str,
    imageries: &[NamedImagerySource],
    keep_alive: bool,
) -> bool {
    if imageries.is_empty() {
        return send_response(
            stream,
            "404 Not Found",
            "text/plain",
            "",
            b"No offline imagery loaded",
            keep_alive,
        );
    }
    let (named, rel) = match rest.split_once('/') {
        Some((name, tail)) => match imageries.iter().find(|i| i.name == name) {
            Some(n) => (n, tail),
            None if imageries.len() == 1 => (&imageries[0], rest),
            None => {
                return send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"Unknown imagery source",
                    keep_alive,
                )
            }
        },
        None if imageries.len() == 1 => (&imageries[0], rest),
        None => {
            return send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Unknown imagery source",
                keep_alive,
            )
        }
    };
    let img = &named.imagery;
    if rel == "tilemapresource.xml" {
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
    let sub_path = format!("/{rel}");
    let dot_ext = format!(".{}", img.meta.ext);
    let parsed_img = parse_tile_path_with_ext(&sub_path, "/", &dot_ext)
        .or_else(|| parse_tile_path_with_ext(&sub_path, "/", ".webp"))
        .or_else(|| parse_tile_path_with_ext(&sub_path, "/", ".jpg"))
        .or_else(|| parse_tile_path_with_ext(&sub_path, "/", ".jpeg"))
        .or_else(|| parse_tile_path_with_ext(&sub_path, "/", ".png"));
    if let Some((z, x, y)) = parsed_img {
        let tile_opt = match &img.source {
            ServeSource::Dir(dir) => {
                std::fs::read(dir.join(format!("{z}/{x}/{y}.{}", img.meta.ext))).ok()
            }
            ServeSource::Sqlite { pool, .. } => pool.get().ok().and_then(|r| r.get_tile(z, x, y)),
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
                "Cache-Control: no-store\r\n",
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
    send_response(
        stream,
        "404 Not Found",
        "text/plain",
        "",
        b"Not Found",
        keep_alive,
    )
}

/// Handle `/tiles3d/{name}/tileset.json`, `sub/*.json`, and `{z}/{x}/{y}.glb` requests.
/// Returns `None` if `rest` does not match a known 3D Tiles artifact path.
fn handle_tiles3d(
    stream: &mut TcpStream,
    method: &str,
    rest: &str,
    tiles3d: &[Tileset3dSource],
    keep_alive: bool,
) -> Option<bool> {
    let (ts, rel) = match rest.split_once('/') {
        Some((name, tail)) => match tiles3d.iter().find(|t| t.name == name) {
            Some(ts) => (ts, tail),
            None if tiles3d.len() == 1 => (&tiles3d[0], rest),
            None => {
                return Some(send_response(
                    stream,
                    "404 Not Found",
                    "text/plain",
                    "",
                    b"Unknown 3D Tiles source",
                    keep_alive,
                ))
            }
        },
        None if tiles3d.len() == 1 => (&tiles3d[0], rest),
        None => {
            return Some(send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Unknown 3D Tiles source",
                keep_alive,
            ))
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
        return Some(match json_res {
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
        });
    }

    if rel.ends_with(".json") {
        let sub_opt = match src3d {
            ServeSource::Dir(dir) => std::fs::read(dir.join(rel)).ok(),
            ServeSource::Sqlite { pool, .. } => pool.get().ok().and_then(|r| r.get_subtileset(rel)),
        };
        return Some(if let Some(bytes) = sub_opt {
            let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
            let extra = if is_gzip {
                "Content-Encoding: gzip\r\nCache-Control: no-store\r\n"
            } else {
                "Cache-Control: no-store\r\n"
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
        });
    }

    if rel.ends_with(".subtree") && !rel.contains("..") && !rel.starts_with('/') {
        let sub_opt = match src3d {
            ServeSource::Dir(dir) => std::fs::read(dir.join(rel)).ok(),
            ServeSource::Sqlite { .. } => None,
        };
        return Some(if let Some(bytes) = sub_opt {
            let body = if method == "HEAD" {
                &[][..]
            } else {
                &bytes[..]
            };
            send_response(
                stream,
                "200 OK",
                "application/octet-stream",
                "Cache-Control: no-store\r\n",
                body,
                keep_alive,
            )
        } else {
            send_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Subtree not found",
                keep_alive,
            )
        });
    }

    if rel.ends_with(".glb") && !rel.contains("..") && !rel.starts_with('/') {
        let tile_opt = if let Some((z, x, y)) = parse_tile_rel(rel, ".glb") {
            match src3d {
                ServeSource::Dir(dir) => std::fs::read(dir.join(format!("{z}/{x}/{y}.glb"))).ok(),
                ServeSource::Sqlite { pool, .. } => {
                    pool.get().ok().and_then(|r| r.get_tile(z, x, y))
                }
            }
        } else {
            match src3d {
                ServeSource::Dir(dir) => std::fs::read(dir.join(rel)).ok(),
                ServeSource::Sqlite { .. } => None,
            }
        };
        return Some(if let Some(bytes) = tile_opt {
            let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
            let extra = if is_gzip {
                "Content-Encoding: gzip\r\nCache-Control: no-store\r\n"
            } else {
                "Cache-Control: no-store\r\n"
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
        });
    }

    None
}

/// Serve `/layer.json` or `/tiles/layer.json` from the active Terrain `source`.
fn handle_layer_json(
    stream: &mut TcpStream,
    method: &str,
    source: &ServeSource,
    keep_alive: bool,
) -> bool {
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
    match json_res {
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
    }
}

/// Serve a quantized-mesh-1.0 `/tiles/{z}/{x}/{y}.terrain` tile from `source`.
fn handle_terrain_tile(
    stream: &mut TcpStream,
    method: &str,
    source: &ServeSource,
    z: u8,
    x: u32,
    y: u32,
    keep_alive: bool,
) -> bool {
    let tile_opt = match source {
        ServeSource::Dir(dir) => {
            let p = dir.join(format!("{z}/{x}/{y}.terrain"));
            std::fs::read(p).ok()
        }
        ServeSource::Sqlite { pool, .. } => pool.get().ok().and_then(|r| r.get_tile(z, x, y)),
    };

    if let Some(bytes) = tile_opt {
        let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
        let extra = if is_gzip {
            "Content-Encoding: gzip\r\nCache-Control: no-store\r\n"
        } else {
            "Cache-Control: no-store\r\n"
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
    }
}
