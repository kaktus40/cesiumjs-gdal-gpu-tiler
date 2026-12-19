//! Imagery metadata extraction and manifest builders (`TMS`, `WMTS`, `TileJSON`) for
//! `cesium-export`.
//!
//! Responsibilities:
//! - Parse MBTiles `metadata` into [`ImageryMeta`] while preserving the source image format
//!   (`webp`, `jpg`, `png`) without transcoding.
//! - Generate OSGeo TMS `tilemapresource.xml`, OGC WMTS `WMTSCapabilities.xml`, and XYZ
//!   `tilejson.json` manifests.
//! - Convert WGS84 bounds to WebMercator (`EPSG:3857`) and flip TMS bottom-up rows to
//!   top-down XYZ/WMTS rows (`tms_to_xyz`).

use crate::{get_metadata, json_quote, parse_bounds4};
use anyhow::{anyhow, Result};
use rusqlite::Connection;

const EARTH_HALF_CIRCUMFERENCE_M: f64 = 20_037_508.342_789_244;
const WGS84_EQUATORIAL_RADIUS_M: f64 = 6_378_137.0;
const WMTS_PITCH_M: f64 = 0.000_28;

/// Normalized imagery pyramid metadata read from an MBTiles `metadata` table.
pub(crate) struct ImageryMeta {
    pub(crate) ext: String,
    pub(crate) mime: String,
    pub(crate) projection: String,
    pub(crate) bounds: [f64; 4],
    pub(crate) tile_size: u32,
    pub(crate) min_zoom: u8,
    pub(crate) max_zoom: u8,
    pub(crate) title: String,
}

/// Escape XML reserved characters in `s` before embedding into TMS or WMTS manifests.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Return `true` when `projection` denotes geographic WGS84 (`EPSG:4326` / `CRS84`).
fn is_geodetic(projection: &str) -> bool {
    let p = projection.to_ascii_uppercase();
    p.contains("4326") || p.contains("CRS84") || p.contains("WGS84")
}

/// Project WGS84 longitude `lon` (degrees) to WebMercator X (metres).
fn mercator_x(lon: f64) -> f64 {
    EARTH_HALF_CIRCUMFERENCE_M * lon / 180.0
}

/// Project WGS84 latitude `lat` (degrees, clamped to WebMercator limits) to WebMercator Y
/// (metres).
fn mercator_y(lat: f64) -> f64 {
    let lat = lat.clamp(-85.05112878, 85.05112878);
    let t = (std::f64::consts::PI / 4.0 + lat.to_radians() / 2.0).tan();
    EARTH_HALF_CIRCUMFERENCE_M * t.ln() / std::f64::consts::PI
}

/// Convert an MBTiles bottom-up TMS row index `tms_y` at zoom `z` to a top-down WMTS/XYZ row
/// index.
///
/// Called per tile in `export_archive` when `--service wmts` or `--service xyz` is selected.
pub(crate) fn tms_to_xyz(z: u8, tms_y: u32) -> u32 {
    let n = 1u64 << z;
    if tms_y as u64 >= n {
        tms_y
    } else {
        (n - 1 - tms_y as u64) as u32
    }
}

/// Read imagery metadata from `conn` given the declared MBTiles `format` string (`fmt_raw`).
///
/// Called by `export_archive` when neither `tileset.json` nor `layer.json` is present.
pub(crate) fn read_imagery_meta(conn: &Connection, fmt_raw: &str) -> Result<ImageryMeta> {
    // Never transcode: the declared source format is the format we publish.
    let (ext, mime) = match fmt_raw.trim().to_ascii_lowercase().as_str() {
        "webp" | "image/webp" => ("webp", "image/webp"),
        "jpg" | "jpeg" | "image/jpeg" => ("jpg", "image/jpeg"),
        "png" | "image/png" => ("png", "image/png"),
        "pbf" | "mvt" | "application/vnd.mapbox-vector-tile" | "application/x-protobuf" => {
            ("pbf", "application/vnd.mapbox-vector-tile")
        }
        other => {
            return Err(anyhow!(
                "Unsupported MBTiles archive format '{other}' (expected terrain, 3D Tiles, pbf/mvt, or webp/jpg/png imagery)"
            ));
        }
    };
    let fallback_bounds = [-180.0, -85.05112878, 180.0, 85.05112878];
    let projection = get_metadata(conn, "projection").unwrap_or_else(|| "EPSG:3857".to_string());
    let bounds = get_metadata(conn, "bounds")
        .map(|v| parse_bounds4(&v, fallback_bounds))
        .unwrap_or(fallback_bounds);
    let tile_size = get_metadata(conn, "tile_size")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(256);
    let min_zoom = get_metadata(conn, "minzoom")
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(0);
    let max_zoom = get_metadata(conn, "maxzoom")
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(22);
    let title = get_metadata(conn, "name")
        .or_else(|| get_metadata(conn, "title"))
        .unwrap_or_else(|| "cesium-tiler imagery".to_string());
    Ok(ImageryMeta {
        ext: ext.to_string(),
        mime: mime.to_string(),
        projection,
        bounds,
        tile_size,
        min_zoom,
        max_zoom,
        title,
    })
}

/// Build an OSGeo TMS 1.0.0 `tilemapresource.xml` manifest compatible with CesiumJS
/// `TileMapServiceImageryProvider`.
///
/// - `meta`: parsed imagery metadata (`bounds`, `projection`, `tile_size`, `ext`, `mime`).
/// - `min_zoom`, `max_zoom`: exported zoom range.
pub(crate) fn build_tms_xml(meta: &ImageryMeta, min_zoom: u8, max_zoom: u8) -> String {
    let geodetic = is_geodetic(&meta.projection);
    let [w, s, e, n] = meta.bounds;
    let (minx, miny, maxx, maxy) = if geodetic {
        (w, s, e, n)
    } else {
        (mercator_x(w), mercator_y(s), mercator_x(e), mercator_y(n))
    };
    let (ox, oy) = if geodetic {
        (-180.0, -90.0)
    } else {
        (-EARTH_HALF_CIRCUMFERENCE_M, -EARTH_HALF_CIRCUMFERENCE_M)
    };
    // Cesium's TileMapServiceImageryProvider only unprojects metre BoundingBox values
    // for the `global-mercator` / `global-geodetic` profiles (gdal2tiles profiles
    // are interpreted as degrees). Keep the standard OSGeo TMS profile names.
    let profile = if geodetic {
        "global-geodetic"
    } else {
        "global-mercator"
    };
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <TileMap version=\"1.0.0\" tilemapservice=\"http://tms.osgeo.org/1.0.0\">\n\
           <Title>{}</Title>\n\
           <SRS>{}</SRS>\n\
           <BoundingBox minx=\"{minx:.8}\" miny=\"{miny:.8}\" maxx=\"{maxx:.8}\" maxy=\"{maxy:.8}\"/>\n\
           <Origin x=\"{ox:.8}\" y=\"{oy:.8}\"/>\n\
           <TileFormat width=\"{}\" height=\"{}\" mime-type=\"{}\" extension=\"{}\"/>\n\
           <TileSets profile=\"{profile}\">\n",
        xml_escape(&meta.title),
        xml_escape(&meta.projection),
        meta.tile_size,
        meta.tile_size,
        meta.mime,
        meta.ext,
    );
    for z in min_zoom..=max_zoom {
        let count = 1u64 << z;
        let upp = if geodetic {
            180.0 / (meta.tile_size as f64 * count as f64)
        } else {
            2.0 * EARTH_HALF_CIRCUMFERENCE_M / (meta.tile_size as f64 * count as f64)
        };
        xml.push_str(&format!(
            "    <TileSet href=\"{z}\" units-per-pixel=\"{upp:.12}\" order=\"{z}\"/>\n"
        ));
    }
    xml.push_str("  </TileSets>\n</TileMap>\n");
    xml
}

/// Build an OGC WMTS 1.0.0 `WMTSCapabilities.xml` manifest for `--service wmts`.
///
/// - `meta`: parsed imagery metadata.
/// - `min_zoom`, `max_zoom`: exported zoom range.
/// - `base_url`: optional public base URL (defaults to relative `"."`).
pub(crate) fn build_wmts_capabilities(
    meta: &ImageryMeta,
    min_zoom: u8,
    max_zoom: u8,
    base_url: Option<&str>,
) -> String {
    let trimmed = base_url.unwrap_or("").trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        ".".to_string()
    } else {
        trimmed.to_string()
    };
    let base_xml = xml_escape(&base);
    let get_url = format!("{base_xml}/?");
    let geodetic = is_geodetic(&meta.projection);
    let matrix_set = if geodetic { "EPSG:4326" } else { "EPSG:3857" };
    let supported_crs = if geodetic {
        "urn:ogc:def:crs:EPSG::4326"
    } else {
        "urn:ogc:def:crs:EPSG::3857"
    };
    let top_left = if geodetic {
        "-180.0 90.0".to_string()
    } else {
        format!(
            "{:.8} {:.8}",
            -EARTH_HALF_CIRCUMFERENCE_M, EARTH_HALF_CIRCUMFERENCE_M
        )
    };
    let [w, s, e, n] = meta.bounds;
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <Capabilities xmlns=\"http://www.opengis.net/wmts/1.0\"\n\
           xmlns:ows=\"http://www.opengis.net/ows/1.1\"\n\
           xmlns:xlink=\"http://www.w3.org/1999/xlink\"\n\
           xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"\n\
           xsi:schemaLocation=\"http://www.opengis.net/wmts/1.0 http://schemas.opengis.net/wmts/1.0/wmtsGetCapabilities_response.xsd\"\n\
           version=\"1.0.0\">\n\
           <ows:ServiceIdentification>\n\
             <ows:Title>{}</ows:Title>\n\
             <ows:Abstract>Offline imagery pyramid exported by cesium-export</ows:Abstract>\n\
             <ows:ServiceType>OGC WMTS</ows:ServiceType>\n\
             <ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion>\n\
           </ows:ServiceIdentification>\n\
           <ows:ServiceProvider>\n\
             <ows:ProviderName>cesium-tiler</ows:ProviderName>\n\
             <ows:ServiceContact><ows:IndividualName>cesium-export</ows:IndividualName></ows:ServiceContact>\n\
           </ows:ServiceProvider>\n\
           <ows:OperationsMetadata>\n\
             <ows:Operation name=\"GetCapabilities\">\n\
               <ows:DCP><ows:HTTP><ows:Get xlink:href=\"{get_url}\"/></ows:HTTP></ows:DCP>\n\
             </ows:Operation>\n\
             <ows:Operation name=\"GetTile\">\n\
               <ows:DCP><ows:HTTP><ows:Get xlink:href=\"{get_url}\"/></ows:HTTP></ows:DCP>\n\
             </ows:Operation>\n\
           </ows:OperationsMetadata>\n\
           <Contents>\n\
             <Layer>\n\
               <ows:Title>{}</ows:Title>\n\
               <ows:Identifier>imagery</ows:Identifier>\n\
               <ows:WGS84BoundingBox>\n\
                 <ows:LowerCorner>{w:.8} {s:.8}</ows:LowerCorner>\n\
                 <ows:UpperCorner>{e:.8} {n:.8}</ows:UpperCorner>\n\
               </ows:WGS84BoundingBox>\n\
               <Style isDefault=\"true\"><ows:Identifier>default</ows:Identifier></Style>\n\
               <Format>{}</Format>\n\
               <TileMatrixSetLink><TileMatrixSet>{matrix_set}</TileMatrixSet></TileMatrixSetLink>\n\
               <ResourceURL format=\"{}\" resourceType=\"tile\" template=\"{base_xml}/{matrix_set}/{{TileMatrix}}/{{TileCol}}/{{TileRow}}.{}\"/>\n\
             </Layer>\n\
             <TileMatrixSet>\n\
               <ows:Identifier>{matrix_set}</ows:Identifier>\n\
               <ows:SupportedCRS>{supported_crs}</ows:SupportedCRS>\n",
        xml_escape(&meta.title),
        xml_escape(&meta.title),
        meta.mime,
        meta.mime,
        meta.ext,
    );
    for z in min_zoom..=max_zoom {
        let count = 1u64 << z;
        let (scale, width, height) = if geodetic {
            let upp_deg = 180.0 / (meta.tile_size as f64 * count as f64);
            let upp_m = upp_deg * (std::f64::consts::PI / 180.0) * WGS84_EQUATORIAL_RADIUS_M;
            (upp_m / WMTS_PITCH_M, count * 2, count)
        } else {
            let upp_m = 2.0 * EARTH_HALF_CIRCUMFERENCE_M / (meta.tile_size as f64 * count as f64);
            (upp_m / WMTS_PITCH_M, count, count)
        };
        xml.push_str(&format!(
            "      <TileMatrix>\n\
               <ows:Identifier>{z}</ows:Identifier>\n\
               <ScaleDenominator>{scale:.6}</ScaleDenominator>\n\
               <TopLeftCorner>{top_left}</TopLeftCorner>\n\
               <TileWidth>{}</TileWidth>\n\
               <TileHeight>{}</TileHeight>\n\
               <MatrixWidth>{width}</MatrixWidth>\n\
               <MatrixHeight>{height}</MatrixHeight>\n\
             </TileMatrix>\n",
            meta.tile_size, meta.tile_size,
        ));
    }
    xml.push_str("    </TileMatrixSet>\n  </Contents>\n</Capabilities>\n");
    xml
}

/// Build a TileJSON 3.0.0 `tilejson.json` manifest for `--service xyz`.
pub(crate) fn build_tilejson(meta: &ImageryMeta, min_zoom: u8, max_zoom: u8) -> String {
    format!(
        "{{\"tilejson\":\"3.0.0\",\"type\":\"image\",\"name\":{},\"tiles\":[\"./{{z}}/{{x}}/{{y}}.{}\"],\"minzoom\":{},\"maxzoom\":{},\"bounds\":[{:.8},{:.8},{:.8},{:.8}],\"format\":{},\"scheme\":\"xyz\"}}",
        json_quote(&meta.title),
        meta.ext,
        min_zoom,
        max_zoom,
        meta.bounds[0],
        meta.bounds[1],
        meta.bounds[2],
        meta.bounds[3],
        json_quote(&meta.mime),
    )
}
