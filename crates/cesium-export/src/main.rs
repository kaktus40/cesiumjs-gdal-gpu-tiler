//! Standalone, zero-external-dependency SQLite / MBTiles -> static files exporter (`cesium-export`).
//!
//! Statically embeds SQLite (`rusqlite/bundled`) and pure-Rust gzip (`flate2`):
//! requires NO GDAL, NO system `libsqlite3`, NO `libdeflate`, and NO GPU drivers on the target host.
//! Drop this single executable onto any bare Apache/Nginx web server to unpack terrain
//! (`{z}/{x}/{y}.terrain` + `layer.json`), OGC 3D Tiles 1.1 (`{z}/{x}/{y}.glb` + `tileset.json`),
//! orthoimagery MBTiles 1.3 (`{z}/{x}/{y}.{webp|jpg|png}` + TMS `tilemapresource.xml`,
//! WMTS `WMTSCapabilities.xml` or XYZ `tilejson.json`, always keeping the source image format),
//! draped cadastral MVT (`{z}/{x}/{y}.pbf` + `cadastre.json` + searchable SQLite copy), or
//! offline geocoders (`addresses.sqlite` + `geocoder.json` + optional PostGIS SQL dump).

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use flate2::read::GzDecoder;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::HashSet;
use std::io::{self, BufWriter, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "cesium-export",
    version,
    about = "Standalone zero-dependency SQLite/MBTiles -> static terrain / 3D Tiles / imagery / cadastral MVT / geocoder exporter (no GDAL, no system SQLite)"
)]
struct Cli {
    /// Input SQLite / MBTiles archive path (terrain, 3D Tiles 1.1, imagery or cadastre auto-detected)
    #[arg(short, long)]
    input: PathBuf,

    /// Destination directory for static tiles and root manifest (layer.json / tileset.json /
    /// tilemapresource.xml / WMTSCapabilities.xml / tilejson.json / cadastre.json / geocoder.json)
    #[arg(short, long)]
    output: PathBuf,

    /// Optional minimum zoom level to export
    #[arg(long)]
    min_zoom: Option<u8>,

    /// Optional maximum zoom level to export
    #[arg(long)]
    max_zoom: Option<u8>,

    /// Decompress gzipped tiles during export (only needed if your web server cannot send Content-Encoding: gzip)
    #[arg(long, default_value_t = false)]
    gunzip: bool,

    /// Also write ready-to-use Apache (.htaccess) and Nginx config snippets in the output directory
    #[arg(long, default_value_t = false)]
    web_config: bool,

    /// Number of parallel filesystem writer threads (default: logical_cores - 2)
    #[arg(long)]
    workers: Option<usize>,

    /// Skip files that already exist on disk (resume an interrupted export)
    #[arg(long, default_value_t = false)]
    resume: bool,

    /// Imagery service to publish: TMS rows (default), WMTS GetCapabilities, or XYZ/TileJSON
    #[arg(long, value_enum, default_value = "tms")]
    service: ImageryService,

    /// Public base URL used in WMTS capabilities (default: relative '.')
    #[arg(long)]
    wmts_base_url: Option<String>,

    /// For a `cesium-geocoder` archive, write a standalone PostGIS SQL dump to this file
    #[arg(long, value_name = "FILE.sql")]
    to_postgis: Option<PathBuf>,

    /// For a `cesium-cadastre` archive, write a standalone PostGIS SQL dump to this file
    #[arg(long, value_name = "FILE.sql")]
    to_postgis_cadastre: Option<PathBuf>,

    /// For a `cesium-geocoder` archive, write a standalone MySQL/MariaDB SQL dump (`.sql` or `.sql.gz`)
    #[arg(long, value_name = "FILE.sql[.gz]")]
    to_mysql: Option<PathBuf>,

    /// For a `cesium-cadastre` archive, write a standalone MySQL/MariaDB SQL dump (`.sql` or `.sql.gz`)
    #[arg(long, value_name = "FILE.sql[.gz]")]
    to_mysql_cadastre: Option<PathBuf>,

    /// For a `cesium-cadastre` archive, write a fast `LOAD DATA LOCAL INFILE` TSV + SQL loader into this directory
    #[arg(long, value_name = "DIR")]
    to_mysql_cadastre_tsv: Option<PathBuf>,

    /// Do not copy the cadastral/geocoder SQLite database into the export directory
    #[arg(long, default_value_t = false)]
    no_db_copy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ImageryService {
    /// TMS bottom-up rows with a complete `tilemapresource.xml` (Cesium-compatible default)
    Tms,
    /// WMTS 1.0.0 capabilities with top-down rows and ResourceURL templates
    Wmts,
    /// XYZ top-down rows with a `tilejson.json` manifest
    Xyz,
}

struct ExportStats {
    tiles_exported: u64,
    tiles_skipped: u64,
    total_bytes: u64,
    elapsed_secs: f64,
    interrupted: bool,
    db_copied: bool,
    geocoder_db: bool,
    postgis_sql: bool,
    postgis_cadastre_sql: bool,
    mysql_sql: bool,
    mysql_cadastre_sql: bool,
    mysql_cadastre_tsv: bool,
}

const EARTH_HALF_CIRCUMFERENCE_M: f64 = 20_037_508.342_789_244;
const WGS84_EQUATORIAL_RADIUS_M: f64 = 6_378_137.0;
const WMTS_PITCH_M: f64 = 0.000_28;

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

const APACHE_HTACCESS_CADASTRE_GZIP: &str = r#"# Static draped cadastral MVT configuration for Apache (mod_headers + mod_mime)
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<FilesMatch "\.pbf$">
    ForceType application/vnd.mapbox-vector-tile
    <IfModule mod_headers.c>
        Header set Content-Encoding gzip
        Header set Cache-Control "public, max-age=31536000, immutable"
    </IfModule>
</FilesMatch>

<Files "cadastre.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>
"#;

const NGINX_SNIPPET_CADASTRE_GZIP: &str = r#"# Include this location block inside your Nginx server { ... } block:
# Requires Cesium >= 1.145 (Cesium.MVTDataProvider) with heightReference CLAMP_TO_TERRAIN.
location /cadastre/ {
    alias /path/to/your/exported/cadastre/;
    add_header Access-Control-Allow-Origin "*" always;
    add_header Access-Control-Allow-Headers "Accept, Origin, Content-Type" always;

    location ~* \.pbf$ {
        default_type application/vnd.mapbox-vector-tile;
        add_header Content-Encoding gzip always;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=31536000, immutable" always;
    }

    location = /cadastre/cadastre.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }
}
"#;

fn gunzip_bytes(input: &[u8]) -> Result<Vec<u8>> {
    let mut dec = GzDecoder::new(input);
    let mut out = Vec::with_capacity(input.len() * 2);
    dec.read_to_end(&mut out)?;
    Ok(out)
}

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

fn get_metadata(conn: &Connection, name: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM metadata WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )
    .ok()
}

fn json_quote(s: &str) -> String {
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

fn parse_bounds4(raw: &str, fallback: [f64; 4]) -> [f64; 4] {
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

fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn is_geodetic(projection: &str) -> bool {
    let p = projection.to_ascii_uppercase();
    p.contains("4326") || p.contains("CRS84") || p.contains("WGS84")
}

fn mercator_x(lon: f64) -> f64 {
    EARTH_HALF_CIRCUMFERENCE_M * lon / 180.0
}

fn mercator_y(lat: f64) -> f64 {
    let lat = lat.clamp(-85.05112878, 85.05112878);
    let t = (std::f64::consts::PI / 4.0 + lat.to_radians() / 2.0).tan();
    EARTH_HALF_CIRCUMFERENCE_M * t.ln() / std::f64::consts::PI
}

/// MBTiles rows are bottom-up (TMS); WMTS / XYZ rows are top-down.
fn tms_to_xyz(z: u8, tms_y: u32) -> u32 {
    let n = 1u64 << z;
    if tms_y as u64 >= n {
        tms_y
    } else {
        (n - 1 - tms_y as u64) as u32
    }
}

struct ImageryMeta {
    ext: String,
    mime: String,
    projection: String,
    bounds: [f64; 4],
    tile_size: u32,
    min_zoom: u8,
    max_zoom: u8,
    title: String,
}

fn read_imagery_meta(conn: &Connection, fmt_raw: &str) -> Result<ImageryMeta> {
    // Never transcode: the declared source format is the format we publish.
    let (ext, mime) = match fmt_raw.trim().to_ascii_lowercase().as_str() {
        "webp" | "image/webp" => ("webp", "image/webp"),
        "jpg" | "jpeg" | "image/jpeg" => ("jpg", "image/jpeg"),
        "png" | "image/png" => ("png", "image/png"),
        other => {
            return Err(anyhow!(
                "Unsupported MBTiles archive format '{other}' (expected terrain, 3D Tiles, or webp/jpg/png imagery)"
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

fn build_tms_xml(meta: &ImageryMeta, min_zoom: u8, max_zoom: u8) -> String {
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

fn build_wmts_capabilities(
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

fn build_tilejson(meta: &ImageryMeta, min_zoom: u8, max_zoom: u8) -> String {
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

fn is_geocoder_archive(conn: &Connection) -> bool {
    get_metadata(conn, "format").as_deref() == Some("cesium-geocoder")
        || get_metadata(conn, "cesium_profile").as_deref() == Some("geocoder")
}

/// Escape a value for PostgreSQL `COPY ... FROM STDIN` text format.
fn mysql_tsv_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
    out
}

/// Export a `cesium-cadastre` SQLite archive as `parcelles.tsv` + `load_parcelles.sql`
/// for fast `LOAD DATA LOCAL INFILE` bulk import into MySQL 8+ / MariaDB 10.6+.
fn write_mysql_cadastre_tsv(conn: &Connection, out_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let has_address: bool = conn
        .prepare("PRAGMA table_info(parcelles)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .any(|c| c == "address");

    let sql = if has_address {
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb
         FROM parcelles ORDER BY id"
    } else {
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, '' AS address, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb
         FROM parcelles ORDER BY id"
    };
    let mut stmt = conn.prepare(sql)?;

    let tsv_path = out_dir.join("parcelles.tsv");
    let tsv_tmp = out_dir.join("parcelles.tsv.tmp");
    let mut w = BufWriter::new(std::fs::File::create(&tsv_tmp)?);
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            row.get::<_, Option<String>>(9)?.unwrap_or_default(),
            row.get::<_, f64>(10)?,
            row.get::<_, f64>(11)?,
            row.get::<_, f64>(12)?,
            row.get::<_, f64>(13)?,
            row.get::<_, f64>(14)?,
            row.get::<_, f64>(15)?,
            row.get::<_, f64>(16)?,
            row.get::<_, Vec<u8>>(17)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            idu,
            label,
            numero,
            section,
            feuille,
            code_dep,
            code_com,
            nom_com,
            address,
            lon,
            lat,
            area_m2,
            min_lon,
            max_lon,
            min_lat,
            max_lat,
            wkb,
        ) = row?;
        writeln!(
            w,
            "{id}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{lon}\t{lat}\t{area_m2}\t{min_lon}\t{max_lon}\t{min_lat}\t{max_lat}\t{}",
            mysql_tsv_escape(&idu),
            mysql_tsv_escape(&label),
            mysql_tsv_escape(&numero),
            mysql_tsv_escape(&section),
            mysql_tsv_escape(&feuille),
            mysql_tsv_escape(&code_dep),
            mysql_tsv_escape(&code_com),
            mysql_tsv_escape(&nom_com),
            mysql_tsv_escape(&address),
            hex::encode(&wkb)
        )?;
    }
    w.flush()?;
    drop(w);
    std::fs::rename(&tsv_tmp, &tsv_path)?;

    let loader_sql = out_dir.join("load_parcelles.sql");
    std::fs::write(
        &loader_sql,
        "-- Fast MySQL 8+ / MariaDB 10.6+ bulk loader generated by cesium-export.\n\
         -- Run from this directory: mysql --local-infile=1 your_db < load_parcelles.sql\n\
         SET NAMES utf8mb4;\n\
         CREATE TABLE IF NOT EXISTS parcelles (\n\
             id BIGINT PRIMARY KEY,\n\
             idu VARCHAR(64) NOT NULL,\n\
             label TEXT NOT NULL,\n\
             numero VARCHAR(32) NOT NULL DEFAULT '',\n\
             section VARCHAR(32) NOT NULL DEFAULT '',\n\
             feuille VARCHAR(32) NOT NULL DEFAULT '',\n\
             code_dep VARCHAR(16) NOT NULL DEFAULT '',\n\
             code_com VARCHAR(16) NOT NULL DEFAULT '',\n\
             nom_com VARCHAR(255) NOT NULL DEFAULT '',\n\
             address TEXT NOT NULL,\n\
             lon DOUBLE NOT NULL,\n\
             lat DOUBLE NOT NULL,\n\
             area_m2 DOUBLE NOT NULL DEFAULT 0,\n\
             min_lon DOUBLE NOT NULL,\n\
             max_lon DOUBLE NOT NULL,\n\
             min_lat DOUBLE NOT NULL,\n\
             max_lat DOUBLE NOT NULL,\n\
             geom GEOMETRY NOT NULL /*!80003 SRID 4326 */\n\
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;\n\n\
         LOAD DATA LOCAL INFILE 'parcelles.tsv'\n\
         INTO TABLE parcelles\n\
         CHARACTER SET utf8mb4\n\
         FIELDS TERMINATED BY '\\t' ESCAPED BY '\\\\'\n\
         LINES TERMINATED BY '\\n'\n\
         (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address,\n\
          lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, @wkb_hex)\n\
         SET geom = ST_GeomFromWKB(UNHEX(@wkb_hex), 4326);\n\n\
         ALTER TABLE parcelles\n\
             ADD INDEX idx_parcelles_idu (idu),\n\
             ADD INDEX idx_parcelles_commune (code_dep, code_com, section, numero),\n\
             ADD INDEX idx_parcelles_bbox (min_lon, max_lon, min_lat, max_lat),\n\
             ADD SPATIAL INDEX idx_parcelles_geom (geom),\n\
             ADD FULLTEXT INDEX ft_parcelles_search (idu, label, nom_com, address);\n",
    )?;
    Ok(())
}

fn pg_copy_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// Open a buffered SQL writer, transparently gzip-compressing when `final_path` ends with `.gz`.
fn open_sql_writer(tmp: &Path, final_path: &Path) -> Result<Box<dyn Write>> {
    let file = std::fs::File::create(tmp)?;
    let buf = BufWriter::new(file);
    let is_gz = final_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"));
    if is_gz {
        Ok(Box::new(flate2::write::GzEncoder::new(
            buf,
            flate2::Compression::fast(),
        )))
    } else {
        Ok(Box::new(buf))
    }
}

fn mysql_str_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
    out
}

fn write_mysql_sql(conn: &Connection, path: &Path) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, label, housenumber, street, postcode, city, lon, lat
         FROM addresses ORDER BY id",
    )?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let mut w = open_sql_writer(&tmp, path)?;
    writeln!(
        w,
        "-- MySQL 8+ / MariaDB 10.6+ dump generated by cesium-export from a cesium-geocoder archive.\n\
         -- Coordinates are WGS84 (EPSG:4326). Restore with: mysql your_db < this_file.sql\n\
         SET NAMES utf8mb4;\n\
         SET autocommit = 0;\n\
         START TRANSACTION;\n\n\
         CREATE TABLE IF NOT EXISTS addresses (\n\
             id BIGINT PRIMARY KEY,\n\
             label TEXT NOT NULL,\n\
             housenumber VARCHAR(64) NOT NULL DEFAULT '',\n\
             street VARCHAR(255) NOT NULL DEFAULT '',\n\
             postcode VARCHAR(32) NOT NULL DEFAULT '',\n\
             city VARCHAR(255) NOT NULL DEFAULT '',\n\
             lon DOUBLE NOT NULL,\n\
             lat DOUBLE NOT NULL,\n\
             geom POINT NOT NULL,\n\
             SPATIAL INDEX addresses_geom_spx (geom),\n\
             FULLTEXT INDEX addresses_label_ftx (label)\n\
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;\n"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, f64>(6)?,
            row.get::<_, f64>(7)?,
        ))
    })?;
    let mut count = 0usize;
    for row in rows {
        let (id, label, housenumber, street, postcode, city, lon, lat) = row?;
        if count.is_multiple_of(2000) {
            if count > 0 {
                writeln!(w, ";")?;
            }
            writeln!(
                w,
                "INSERT INTO addresses (id, label, housenumber, street, postcode, city, lon, lat, geom) VALUES"
            )?;
        } else {
            writeln!(w, ",")?;
        }
        write!(
            w,
            "({id},'{}','{}','{}','{}','{}',{lon},{lat},ST_GeomFromText('POINT({lon} {lat})',4326))",
            mysql_str_escape(&label),
            mysql_str_escape(&housenumber),
            mysql_str_escape(&street),
            mysql_str_escape(&postcode),
            mysql_str_escape(&city),
        )?;
        count += 1;
    }
    if count > 0 {
        writeln!(w, ";")?;
    }
    writeln!(w, "\nCOMMIT;\nSET autocommit = 1;")?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn write_mysql_cadastre_sql(conn: &Connection, path: &Path) -> Result<()> {
    let has_address = conn
        .prepare("PRAGMA table_info(parcelles)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .any(|c| c == "address");
    let sql = if has_address {
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb
         FROM parcelles ORDER BY id"
    } else {
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, '' AS address, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb
         FROM parcelles ORDER BY id"
    };
    let mut stmt = conn.prepare(sql)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let mut w = open_sql_writer(&tmp, path)?;
    writeln!(
        w,
        "-- MySQL 8+ / MariaDB 10.6+ dump generated by cesium-export from a cesium-cadastre archive.\n\
         -- Coordinates are WGS84 (EPSG:4326). Restore with: mysql your_db < this_file.sql\n\
         SET NAMES utf8mb4;\n\
         SET autocommit = 0;\n\
         START TRANSACTION;\n\n\
         CREATE TABLE IF NOT EXISTS parcelles (\n\
             id BIGINT PRIMARY KEY,\n\
             idu VARCHAR(64) NOT NULL,\n\
             label TEXT NOT NULL,\n\
             numero VARCHAR(32) NOT NULL DEFAULT '',\n\
             section VARCHAR(32) NOT NULL DEFAULT '',\n\
             feuille VARCHAR(32) NOT NULL DEFAULT '',\n\
             code_dep VARCHAR(16) NOT NULL DEFAULT '',\n\
             code_com VARCHAR(16) NOT NULL DEFAULT '',\n\
             nom_com VARCHAR(255) NOT NULL DEFAULT '',\n\
             address TEXT NOT NULL,\n\
             lon DOUBLE NOT NULL,\n\
             lat DOUBLE NOT NULL,\n\
             area_m2 DOUBLE NOT NULL DEFAULT 0,\n\
             min_lon DOUBLE NOT NULL,\n\
             max_lon DOUBLE NOT NULL,\n\
             min_lat DOUBLE NOT NULL,\n\
             max_lat DOUBLE NOT NULL,\n\
             geom GEOMETRY NOT NULL,\n\
             INDEX parcelles_idu_idx (idu),\n\
             SPATIAL INDEX parcelles_geom_spx (geom),\n\
             FULLTEXT INDEX parcelles_search_ftx (label, address)\n\
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;\n"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            row.get::<_, Option<String>>(9)?.unwrap_or_default(),
            row.get::<_, f64>(10)?,
            row.get::<_, f64>(11)?,
            row.get::<_, f64>(12)?,
            row.get::<_, f64>(13)?,
            row.get::<_, f64>(14)?,
            row.get::<_, f64>(15)?,
            row.get::<_, f64>(16)?,
            row.get::<_, Vec<u8>>(17)?,
        ))
    })?;
    let mut count = 0usize;
    for row in rows {
        let (
            id,
            idu,
            label,
            numero,
            section,
            feuille,
            code_dep,
            code_com,
            nom_com,
            address,
            lon,
            lat,
            area_m2,
            min_lon,
            max_lon,
            min_lat,
            max_lat,
            wkb,
        ) = row?;
        let hex = hex_encode(&wkb);
        if count.is_multiple_of(1000) {
            if count > 0 {
                writeln!(w, ";")?;
            }
            writeln!(
                w,
                "INSERT INTO parcelles (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, address, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, geom) VALUES"
            )?;
        } else {
            writeln!(w, ",")?;
        }
        write!(
            w,
            "({id},'{}','{}','{}','{}','{}','{}','{}','{}','{}',{lon},{lat},{area_m2},{min_lon},{max_lon},{min_lat},{max_lat},ST_GeomFromWKB(UNHEX('{hex}'),4326))",
            mysql_str_escape(&idu),
            mysql_str_escape(&label),
            mysql_str_escape(&numero),
            mysql_str_escape(&section),
            mysql_str_escape(&feuille),
            mysql_str_escape(&code_dep),
            mysql_str_escape(&code_com),
            mysql_str_escape(&nom_com),
            mysql_str_escape(&address),
        )?;
        count += 1;
    }
    if count > 0 {
        writeln!(w, ";")?;
    }
    writeln!(w, "\nCOMMIT;\nSET autocommit = 1;")?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn write_postgis_sql(conn: &Connection, path: &Path) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, label, housenumber, street, postcode, city, lon, lat
         FROM addresses ORDER BY id",
    )?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let mut w = open_sql_writer(&tmp, path)?;
    writeln!(
        w,
        "-- PostGIS dump generated by cesium-export from a cesium-geocoder archive.\n\
         -- Coordinates are WGS84 (EPSG:4326). Restore with: psql -d your_db -f this_file.sql\n\
         CREATE EXTENSION IF NOT EXISTS postgis;\n\
         CREATE EXTENSION IF NOT EXISTS pg_trgm;\n"
    )?;
    writeln!(
        w,
        "CREATE TABLE IF NOT EXISTS addresses (\n\
             id bigint PRIMARY KEY,\n\
             label text NOT NULL,\n\
             housenumber text NOT NULL DEFAULT '',\n\
             street text NOT NULL DEFAULT '',\n\
             postcode text NOT NULL DEFAULT '',\n\
             city text NOT NULL DEFAULT '',\n\
             lon double precision NOT NULL,\n\
             lat double precision NOT NULL,\n\
             geom geometry(Point, 4326) NOT NULL\n\
         );\n"
    )?;
    writeln!(
        w,
        "CREATE INDEX IF NOT EXISTS addresses_geom_gix ON addresses USING gist (geom);\n\
         CREATE INDEX IF NOT EXISTS addresses_label_gin ON addresses USING gin (to_tsvector('french'::regconfig, coalesce(label, '')));\n\
         CREATE INDEX IF NOT EXISTS addresses_label_trgm ON addresses USING gin (label gin_trgm_ops);\n"
    )?;
    writeln!(
        w,
        "COPY addresses (id, label, housenumber, street, postcode, city, lon, lat, geom) FROM STDIN;"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, f64>(6)?,
            row.get::<_, f64>(7)?,
        ))
    })?;
    for row in rows {
        let (id, label, housenumber, street, postcode, city, lon, lat) = row?;
        writeln!(
            w,
            "{id}\t{}\t{}\t{}\t{}\t{}\t{lon}\t{lat}\tSRID=4326;POINT({lon} {lat})",
            pg_copy_escape(&label),
            pg_copy_escape(&housenumber),
            pg_copy_escape(&street),
            pg_copy_escape(&postcode),
            pg_copy_escape(&city),
        )?;
    }
    writeln!(w, "\\.\n\nANALYZE addresses;")?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn write_postgis_cadastre_sql(conn: &Connection, path: &Path) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb
         FROM parcelles ORDER BY id",
    )?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let mut w = open_sql_writer(&tmp, path)?;
    writeln!(
        w,
        "-- PostGIS dump generated by cesium-export from a cesium-cadastre archive.\n\
         -- Coordinates are WGS84 (EPSG:4326). Restore with: psql -d your_db -f this_file.sql\n\
         CREATE EXTENSION IF NOT EXISTS postgis;\n\
         CREATE EXTENSION IF NOT EXISTS pg_trgm;\n"
    )?;
    writeln!(
        w,
        "CREATE TABLE IF NOT EXISTS parcelles (\n\
             id bigint PRIMARY KEY,\n\
             idu text NOT NULL,\n\
             label text NOT NULL,\n\
             numero text NOT NULL DEFAULT '',\n\
             section text NOT NULL DEFAULT '',\n\
             feuille text NOT NULL DEFAULT '',\n\
             code_dep text NOT NULL DEFAULT '',\n\
             code_com text NOT NULL DEFAULT '',\n\
             nom_com text NOT NULL DEFAULT '',\n\
             lon double precision NOT NULL,\n\
             lat double precision NOT NULL,\n\
             area_m2 double precision NOT NULL DEFAULT 0,\n\
             min_lon double precision NOT NULL,\n\
             max_lon double precision NOT NULL,\n\
             min_lat double precision NOT NULL,\n\
             max_lat double precision NOT NULL,\n\
             geom geometry(Polygon, 4326) NOT NULL\n\
         );\n"
    )?;
    writeln!(
        w,
        "CREATE INDEX IF NOT EXISTS parcelles_idu_idx ON parcelles (idu);\n\
         CREATE INDEX IF NOT EXISTS parcelles_idu_upper_idx ON parcelles (upper(idu));\n\
         CREATE INDEX IF NOT EXISTS parcelles_geom_gix ON parcelles USING gist (geom);\n\
         CREATE INDEX IF NOT EXISTS parcelles_label_gin ON parcelles USING gin (to_tsvector('french'::regconfig, coalesce(label, '')));\n\
         CREATE INDEX IF NOT EXISTS parcelles_label_trgm ON parcelles USING gin (label gin_trgm_ops);\n\
         CREATE INDEX IF NOT EXISTS parcelles_idu_trgm ON parcelles USING gin (idu gin_trgm_ops);\n"
    )?;
    writeln!(
        w,
        "COPY parcelles (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, geom) FROM STDIN;"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            row.get::<_, f64>(9)?,
            row.get::<_, f64>(10)?,
            row.get::<_, f64>(11)?,
            row.get::<_, f64>(12)?,
            row.get::<_, f64>(13)?,
            row.get::<_, f64>(14)?,
            row.get::<_, f64>(15)?,
            row.get::<_, Vec<u8>>(16)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            idu,
            label,
            numero,
            section,
            feuille,
            code_dep,
            code_com,
            nom_com,
            lon,
            lat,
            area_m2,
            min_lon,
            max_lon,
            min_lat,
            max_lat,
            wkb,
        ) = row?;
        // Convert WKB to PostGIS EWKB format
        let ewkb_hex = format!("\\x{}", hex::encode(&wkb));
        writeln!(
            w,
            "{id}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{lon}\t{lat}\t{area_m2}\t{min_lon}\t{max_lon}\t{min_lat}\t{max_lat}\t{}",
            pg_copy_escape(&idu),
            pg_copy_escape(&label),
            pg_copy_escape(&numero),
            pg_copy_escape(&section),
            pg_copy_escape(&feuille),
            pg_copy_escape(&code_dep),
            pg_copy_escape(&code_com),
            pg_copy_escape(&nom_com),
            ewkb_hex,
        )?;
    }
    writeln!(w, "\\.\n\nANALYZE parcelles;")?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn export_geocoder(cli: &Cli, started: Instant) -> Result<Option<ExportStats>> {
    let conn = Connection::open_with_flags(
        &cli.input,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open SQLite archive '{}'", cli.input.display()))?;
    if !is_geocoder_archive(&conn) {
        return Ok(None);
    }

    std::fs::create_dir_all(&cli.output)?;
    let meta = |name: &str| get_metadata(&conn, name).unwrap_or_default();
    let count = meta("count")
        .parse::<u64>()
        .ok()
        .or_else(|| {
            conn.query_row("SELECT COUNT(*) FROM addresses", [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|v| v.max(0) as u64)
        })
        .unwrap_or(0);
    let bounds = get_metadata(&conn, "bounds")
        .map(|v| parse_bounds4(&v, [-180.0, -85.0, 180.0, 85.0]))
        .unwrap_or([-180.0, -85.0, 180.0, 85.0]);
    let manifest = format!(
        "{{\"type\":\"geocoder\",\"format\":\"cesium-geocoder\",\"url\":\"addresses.sqlite\",\"count\":{},\"bounds\":[{:.8},{:.8},{:.8},{:.8}],\"version\":{},\"sources\":{},\"created\":{},\"tables\":{{\"addresses\":\"addresses\",\"fts\":\"addresses_fts\",\"rtree\":\"addresses_rtree\"}}}}",
        count,
        bounds[0],
        bounds[1],
        bounds[2],
        bounds[3],
        json_quote(&meta("version")),
        json_quote(&meta("sources")),
        json_quote(&meta("created")),
    );
    write_atomic(&cli.output.join("geocoder.json"), manifest.as_bytes())?;

    let db_copied = if !cli.no_db_copy {
        let dst = cli.output.join("addresses.sqlite");
        if !(cli.resume && dst.exists()) {
            std::fs::copy(&cli.input, &dst).with_context(|| {
                format!("Failed to copy geocoder database to '{}'", dst.display())
            })?;
        }
        true
    } else {
        false
    };

    let mut postgis_sql = false;
    if let Some(path) = &cli.to_postgis {
        if !(cli.resume && path.exists()) {
            write_postgis_sql(&conn, path)?;
        }
        postgis_sql = true;
    }
    let mut mysql_sql = false;
    if let Some(path) = &cli.to_mysql {
        if !(cli.resume && path.exists()) {
            write_mysql_sql(&conn, path)?;
        }
        mysql_sql = true;
    }

    if cli.web_config {
        let ht = r#"# Static offline geocoder configuration for Apache
<IfModule mod_headers.c>
    Header set Access-Control-Allow-Origin "*"
    Header set Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
    Header set Access-Control-Allow-Headers "Accept, Origin, Content-Type"
</IfModule>

<Files "geocoder.json">
    ForceType application/json
    <IfModule mod_headers.c>
        Header set Cache-Control "public, max-age=3600"
    </IfModule>
</Files>

<Files "addresses.sqlite">
    ForceType application/vnd.sqlite3
</Files>
"#;
        std::fs::write(cli.output.join(".htaccess"), ht)?;
        let nginx = r#"# Include this location block inside your Nginx server { ... } block:
location /geocoder/ {
    alias /path/to/your/exported/geocoder/;
    add_header Access-Control-Allow-Origin "*" always;

    location = /geocoder/geocoder.json {
        default_type application/json;
        add_header Access-Control-Allow-Origin "*" always;
        add_header Cache-Control "public, max-age=3600" always;
    }

    location ~* \.sqlite$ {
        default_type application/vnd.sqlite3;
        add_header Access-Control-Allow-Origin "*" always;
    }
}
"#;
        std::fs::write(cli.output.join("nginx_geocoder.conf"), nginx)?;
    }

    Ok(Some(ExportStats {
        tiles_exported: 0,
        tiles_skipped: 0,
        total_bytes: 0,
        elapsed_secs: started.elapsed().as_secs_f64(),
        interrupted: false,
        db_copied,
        geocoder_db: db_copied,
        postgis_sql,
        postgis_cadastre_sql: false,
        mysql_sql,
        mysql_cadastre_sql: false,
        mysql_cadastre_tsv: false,
    }))
}

fn export_archive(cli: &Cli, cancel_flag: &Arc<AtomicBool>) -> Result<ExportStats> {
    let t0 = Instant::now();
    // Geocoder archives have no `tiles` table: handle them before any pyramid logic.
    if let Some(stats) = export_geocoder(cli, t0)? {
        return Ok(stats);
    }
    std::fs::create_dir_all(&cli.output)?;

    let conn = Connection::open_with_flags(
        &cli.input,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open SQLite archive '{}'", cli.input.display()))?;
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;
         PRAGMA temp_store = MEMORY;",
    );
    if cli.to_postgis.is_some() && !is_geocoder_archive(&conn) {
        return Err(anyhow!(
            "--to-postgis requires a cesium-geocoder archive (format='cesium-geocoder')"
        ));
    }
    if cli.to_mysql.is_some() && !is_geocoder_archive(&conn) {
        return Err(anyhow!(
            "--to-mysql requires a cesium-geocoder archive (format='cesium-geocoder')"
        ));
    }

    let z_min = cli.min_zoom.unwrap_or(0) as i64;
    let z_max = cli.max_zoom.unwrap_or(255) as i64;
    let total_in_db: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tiles WHERE zoom_level >= ?1 AND zoom_level <= ?2",
            params![z_min, z_max],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;

    // Cadastral DBs are MBTiles-compatible but carry their own profile marker and a `format`
    // metadata key; detect them before the generic imagery branch.
    let is_cadastre = get_metadata(&conn, "cesium_profile").as_deref() == Some("cadastre");

    if cli.to_postgis_cadastre.is_some() && !is_cadastre {
        return Err(anyhow!(
            "--to-postgis-cadastre requires a cesium-cadastre archive (cesium_profile='cadastre')"
        ));
    }
    if (cli.to_mysql_cadastre.is_some() || cli.to_mysql_cadastre_tsv.is_some()) && !is_cadastre {
        return Err(anyhow!(
            "--to-mysql-cadastre / --to-mysql-cadastre-tsv require a cesium-cadastre archive (cesium_profile='cadastre')"
        ));
    }
    let is_3dtiles = !is_cadastre
        && get_metadata(&conn, "tileset.json").is_some()
        && get_metadata(&conn, "layer.json").is_none();
    let is_terrain = !is_cadastre && get_metadata(&conn, "layer.json").is_some();

    let (is_imagery, manifest_name, manifest_content, tile_ext, imagery_mime) = if is_cadastre {
        let meta = |name: &str| get_metadata(&conn, name).unwrap_or_default();
        let layer = {
            let v = meta("layer");
            if v.is_empty() {
                "parcelles".to_string()
            } else {
                v
            }
        };
        let feature_id = {
            let v = meta("feature_id");
            if v.is_empty() {
                "idu".to_string()
            } else {
                v
            }
        };
        let minzoom = meta("minzoom").parse::<u8>().unwrap_or(0);
        let maxzoom = meta("maxzoom").parse::<u8>().unwrap_or(14);
        let count = meta("count").parse::<u64>().unwrap_or(0);
        let bounds = meta("bounds");
        let bounds_parts: Vec<&str> = bounds.split(',').map(str::trim).collect();
        let bounds_json =
            if bounds_parts.len() == 4 && bounds_parts.iter().all(|p| p.parse::<f64>().is_ok()) {
                format!("[{}]", bounds_parts.join(","))
            } else {
                "[-180.0,-85.0,180.0,85.0]".to_string()
            };
        let manifest = format!(
            "{{\"type\":\"cadastre\",\"url\":\"/{{z}}/{{x}}/{{y}}.pbf\",\"layer\":{},\"featureId\":{},\"minzoom\":{},\"maxzoom\":{},\"bounds\":{},\"count\":{},\"tileScheme\":\"xyz\",\"sourceScheme\":\"tms\"}}",
            json_quote(&layer),
            json_quote(&feature_id),
            minzoom,
            maxzoom,
            bounds_json,
            count
        );
        (
            false,
            "cadastre.json",
            manifest,
            "pbf".to_string(),
            "application/vnd.mapbox-vector-tile".to_string(),
        )
    } else if is_3dtiles {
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

    // 1. Write root manifest atomically
    write_atomic(&cli.output.join(manifest_name), manifest_content.as_bytes())?;

    // 1b. Export optional 3D Tiles external sub-tilesets (sub/*.json)
    if is_3dtiles {
        if let Ok(mut sub_stmt) = conn.prepare("SELECT uri, data FROM subtilesets") {
            if let Ok(mut srows) = sub_stmt.query([]) {
                while let Ok(Some(row)) = srows.next() {
                    let uri: String = row.get(0)?;
                    let blob: Vec<u8> = row.get(1)?;
                    let dest = cli.output.join(&uri);
                    if let Some(p) = dest.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    let data = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                        gunzip_bytes(&blob)?
                    } else {
                        blob
                    };
                    std::fs::write(&dest, data)?;
                }
            }
        }
    }

    // 2. Optional Apache (.htaccess) & Nginx configuration snippets
    if cli.web_config {
        if is_cadastre {
            let ht = if cli.gunzip {
                APACHE_HTACCESS_CADASTRE_GZIP
                    .replace("        Header set Content-Encoding gzip\n", "")
            } else {
                APACHE_HTACCESS_CADASTRE_GZIP.to_string()
            };
            std::fs::write(cli.output.join(".htaccess"), ht)?;
            let nginx = if cli.gunzip {
                NGINX_SNIPPET_CADASTRE_GZIP
                    .replace("        add_header Content-Encoding gzip always;\n", "")
            } else {
                NGINX_SNIPPET_CADASTRE_GZIP.to_string()
            };
            std::fs::write(cli.output.join("nginx_cadastre.conf"), nginx)?;
        } else if is_3dtiles {
            let ht = if cli.gunzip {
                APACHE_HTACCESS_3DTILES_GZIP
                    .replace("        Header set Content-Encoding gzip\n", "")
            } else {
                APACHE_HTACCESS_3DTILES_GZIP.to_string()
            };
            std::fs::write(cli.output.join(".htaccess"), ht)?;
            std::fs::write(
                cli.output.join("nginx_3dtiles.conf"),
                NGINX_SNIPPET_3DTILES_GZIP,
            )?;
        } else if is_imagery {
            let manifest_mime = if manifest_name.ends_with(".json") {
                "application/json"
            } else {
                "application/xml"
            };
            let service_label = match cli.service {
                ImageryService::Tms => "TMS",
                ImageryService::Wmts => "WMTS",
                ImageryService::Xyz => "XYZ",
            };
            let ht = format!(
                "# Static {service_label} orthoimagery (.{tile_ext}) configuration for Apache\n\
                 <IfModule mod_headers.c>\n\
                     Header set Access-Control-Allow-Origin \"*\"\n\
                     Header set Access-Control-Allow-Methods \"GET, HEAD, OPTIONS\"\n\
                     Header set Access-Control-Allow-Headers \"Accept, Origin, Content-Type\"\n\
                 </IfModule>\n\n\
                 <FilesMatch \"\\.{tile_ext}$\">\n\
                     ForceType {imagery_mime}\n\
                     <IfModule mod_headers.c>\n\
                         Header set Cache-Control \"public, max-age=31536000, immutable\"\n\
                     </IfModule>\n\
                 </FilesMatch>\n\n\
                 <Files \"{manifest_name}\">\n\
                     ForceType {manifest_mime}\n\
                     <IfModule mod_headers.c>\n\
                         Header set Cache-Control \"public, max-age=3600\"\n\
                     </IfModule>\n\
                 </Files>\n"
            );
            let nginx = format!(
                "# Include this location block inside your Nginx server {{ ... }} block:\n\
                 location /imagery/ {{\n\
                     alias /path/to/your/exported/imagery/;\n\
                     add_header Access-Control-Allow-Origin \"*\" always;\n\
                     add_header Access-Control-Allow-Headers \"Accept, Origin, Content-Type\" always;\n\n\
                     location ~* \\.{tile_ext}$ {{\n\
                         default_type {imagery_mime};\n\
                         add_header Access-Control-Allow-Origin \"*\" always;\n\
                         add_header Cache-Control \"public, max-age=31536000, immutable\" always;\n\
                     }}\n\n\
                     location = /imagery/{manifest_name} {{\n\
                         default_type {manifest_mime};\n\
                         add_header Access-Control-Allow-Origin \"*\" always;\n\
                         add_header Cache-Control \"public, max-age=3600\" always;\n\
                     }}\n\
                 }}\n"
            );
            std::fs::write(cli.output.join(".htaccess"), ht)?;
            std::fs::write(cli.output.join("nginx_imagery.conf"), nginx)?;
        } else {
            let htaccess = if cli.gunzip {
                APACHE_HTACCESS_RAW
            } else {
                APACHE_HTACCESS_GZIP
            };
            std::fs::write(cli.output.join(".htaccess"), htaccess)?;
            std::fs::write(cli.output.join("nginx_terrain.conf"), NGINX_SNIPPET_GZIP)?;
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
                       tiles_exported: &mut u64,
                       tiles_skipped: &mut u64,
                       total_bytes: &mut u64|
     -> Result<()> {
        if chunk.is_empty() {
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
        let invert_y =
            is_cadastre || matches!(cli.service, ImageryService::Wmts | ImageryService::Xyz);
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
            &mut tiles_exported,
            &mut tiles_skipped,
            &mut total_bytes,
        )?;
    }
    if is_tty && wrote_tty_line {
        let _ = writeln!(io::stderr());
    }

    // The cadastral DB contains the FTS5 / R*Tree search indexes and the original MBTiles
    // tables. Copying it makes the static export self-contained for `cesium-viewer`.
    let db_copied = if is_cadastre && !cli.no_db_copy {
        let dst = cli.output.join("cadastre.sqlite");
        if !(cli.resume && dst.exists()) {
            std::fs::copy(&cli.input, &dst).with_context(|| {
                format!("Failed to copy cadastral database to '{}'", dst.display())
            })?;
        }
        true
    } else {
        false
    };

    let mut postgis_cadastre_sql = false;
    let mut mysql_cadastre_sql = false;
    let mut mysql_cadastre_tsv = false;
    if is_cadastre {
        if let Some(path) = &cli.to_postgis_cadastre {
            if !(cli.resume && path.exists()) {
                write_postgis_cadastre_sql(&conn, path)?;
            }
            postgis_cadastre_sql = true;
        }
        if let Some(path) = &cli.to_mysql_cadastre {
            if !(cli.resume && path.exists()) {
                write_mysql_cadastre_sql(&conn, path)?;
            }
            mysql_cadastre_sql = true;
        }
        if let Some(dir) = &cli.to_mysql_cadastre_tsv {
            if !(cli.resume && dir.join("parcelles.tsv").exists()) {
                write_mysql_cadastre_tsv(&conn, dir)?;
            }
            mysql_cadastre_tsv = true;
        }
    }

    Ok(ExportStats {
        tiles_exported,
        tiles_skipped,
        total_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        interrupted,
        db_copied,
        geocoder_db: false,
        postgis_sql: false,
        postgis_cadastre_sql,
        mysql_sql: false,
        mysql_cadastre_sql,
        mysql_cadastre_tsv,
    })
}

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
        } else if stats.db_copied {
            println!(
                "  Cadastral search DB: '{}'",
                cli.output.join("cadastre.sqlite").display()
            );
        }
        if stats.postgis_sql {
            if let Some(path) = &cli.to_postgis {
                println!("  PostGIS SQL dump: '{}'", path.display());
            }
        }
        if stats.postgis_cadastre_sql {
            if let Some(path) = &cli.to_postgis_cadastre {
                println!("  PostGIS SQL dump (cadastre): '{}'", path.display());
            }
        }
        if stats.mysql_sql {
            if let Some(path) = &cli.to_mysql {
                println!("  MySQL/MariaDB SQL dump: '{}'", path.display());
            }
        }
        if stats.mysql_cadastre_sql {
            if let Some(path) = &cli.to_mysql_cadastre {
                println!("  MySQL/MariaDB SQL dump (cadastre): '{}'", path.display());
            }
        }
        if stats.mysql_cadastre_tsv {
            if let Some(dir) = &cli.to_mysql_cadastre_tsv {
                println!("  MySQL/MariaDB bulk TSV (cadastre): '{}'", dir.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    #[test]
    fn standalone_export_unpacks_terrain_sqlite_and_web_configs() {
        let tmp = std::env::temp_dir().join("tin_export_standalone_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("sample.sqlite");
        let out_dir = tmp.join("www");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata VALUES ('layer.json', '{\"format\":\"quantized-mesh-1.0\"}')",
            [],
        )
        .unwrap();

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"synthetic-terrain-payload").unwrap();
        let gz = enc.finish().unwrap();
        conn.execute(
            "INSERT INTO tiles VALUES (10, 512, 384, ?1)",
            params![gz.as_slice()],
        )
        .unwrap();
        drop(conn);

        let cli = Cli {
            input: db_path,
            output: out_dir.clone(),
            min_zoom: None,
            max_zoom: None,
            gunzip: true,
            web_config: true,
            workers: Some(2),
            resume: false,
            service: ImageryService::Tms,
            wmts_base_url: None,
            to_postgis: None,
            to_postgis_cadastre: None,
            to_mysql: None,
            to_mysql_cadastre: None,
            to_mysql_cadastre_tsv: None,
            no_db_copy: false,
        };
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);
        assert!(out_dir.join("layer.json").exists());
        assert!(out_dir.join(".htaccess").exists());
        assert!(out_dir.join("nginx_terrain.conf").exists());
        assert_eq!(
            std::fs::read(out_dir.join("10/512/384.terrain")).unwrap(),
            b"synthetic-terrain-payload"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn standalone_export_unpacks_imagery_mbtiles_and_web_configs() {
        let tmp = std::env::temp_dir().join("tin_export_imagery_standalone_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("ortho.mbtiles");
        let out_dir = tmp.join("www_imagery");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute("INSERT INTO metadata VALUES ('format', 'webp')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO metadata VALUES ('projection', 'EPSG:3857')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata VALUES ('bounds', '2.0,48.5,2.6,49.0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tiles VALUES (12, 2075, 2689, ?1)",
            params![b"RIFF\x00\x00\x00\x00WEBP".as_slice()],
        )
        .unwrap();
        drop(conn);

        let cli = Cli {
            input: db_path,
            output: out_dir.clone(),
            min_zoom: None,
            max_zoom: None,
            gunzip: true,
            web_config: true,
            workers: Some(2),
            resume: false,
            service: ImageryService::Tms,
            wmts_base_url: None,
            to_postgis: None,
            to_postgis_cadastre: None,
            to_mysql: None,
            to_mysql_cadastre: None,
            to_mysql_cadastre_tsv: None,
            no_db_copy: false,
        };
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);
        assert!(out_dir.join("tilemapresource.xml").exists());
        assert!(out_dir.join(".htaccess").exists());
        assert!(out_dir.join("nginx_imagery.conf").exists());
        assert_eq!(
            std::fs::read(out_dir.join("12/2075/2689.webp")).unwrap(),
            b"RIFF\x00\x00\x00\x00WEBP"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn standalone_export_unpacks_cadastre_mvt_in_xyz_order() {
        let tmp = std::env::temp_dir().join("tin_export_cadastre_standalone_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let db_path = tmp.join("cadastre.sqlite");
        let out_dir = tmp.join("www_cadastre");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
        )
        .unwrap();
        for (k, v) in [
            ("cesium_profile", "cadastre"),
            ("format", "mbtiles"),
            ("layer", "parcelles"),
            ("feature_id", "idu"),
            ("minzoom", "0"),
            ("maxzoom", "14"),
            ("bounds", "2.0,48.5,2.6,49.0"),
            ("count", "42"),
        ] {
            conn.execute("INSERT INTO metadata VALUES (?1, ?2)", params![k, v])
                .unwrap();
        }
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"synthetic-mvt-payload").unwrap();
        let gz = enc.finish().unwrap();
        // TMS row 1 at z=2 -> XYZ y=2.
        conn.execute(
            "INSERT INTO tiles VALUES (2, 2, 1, ?1)",
            params![gz.as_slice()],
        )
        .unwrap();
        drop(conn);

        let cli = Cli {
            input: db_path,
            output: out_dir.clone(),
            min_zoom: None,
            max_zoom: None,
            gunzip: true,
            web_config: true,
            workers: Some(2),
            resume: false,
            service: ImageryService::Tms,
            wmts_base_url: None,
            to_postgis: None,
            to_postgis_cadastre: None,
            to_mysql: None,
            to_mysql_cadastre: None,
            to_mysql_cadastre_tsv: None,
            no_db_copy: false,
        };
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);
        assert!(stats.db_copied);
        assert!(out_dir.join("cadastre.sqlite").exists());
        assert_eq!(
            std::fs::read(out_dir.join("2/2/2.pbf")).unwrap(),
            b"synthetic-mvt-payload"
        );
        let manifest = std::fs::read_to_string(out_dir.join("cadastre.json")).unwrap();
        assert!(manifest.contains("\"featureId\":\"idu\""));
        assert!(manifest.contains("\"count\":42"));
        assert!(manifest.contains("\"tileScheme\":\"xyz\""));
        assert!(out_dir.join(".htaccess").exists());
        assert!(out_dir.join("nginx_cadastre.conf").exists());
        let ht = std::fs::read_to_string(out_dir.join(".htaccess")).unwrap();
        assert!(ht.contains("application/vnd.mapbox-vector-tile"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn make_webp_archive(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
        )
        .unwrap();
        for (k, v) in [
            ("format", "webp"),
            ("projection", "EPSG:3857"),
            ("bounds", "2.0,48.5,2.6,49.0"),
            ("minzoom", "10"),
            ("maxzoom", "12"),
        ] {
            conn.execute("INSERT INTO metadata VALUES (?1, ?2)", params![k, v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO tiles VALUES (12, 2075, 2689, ?1)",
            params![b"RIFFWEBP".as_slice()],
        )
        .unwrap();
    }

    fn cli_for(input: PathBuf, output: PathBuf, service: ImageryService) -> Cli {
        Cli {
            input,
            output,
            min_zoom: None,
            max_zoom: None,
            gunzip: false,
            web_config: true,
            workers: Some(2),
            resume: false,
            service,
            wmts_base_url: None,
            to_postgis: None,
            to_postgis_cadastre: None,
            to_mysql: None,
            to_mysql_cadastre: None,
            to_mysql_cadastre_tsv: None,
            no_db_copy: false,
        }
    }

    #[test]
    fn standalone_export_writes_complete_tms_resource() {
        let tmp = std::env::temp_dir().join("tin_export_tms_complete_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("ortho.mbtiles");
        make_webp_archive(&db_path);

        let out_dir = tmp.join("www_tms");
        let cli = cli_for(db_path, out_dir.clone(), ImageryService::Tms);
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);

        let xml = std::fs::read_to_string(out_dir.join("tilemapresource.xml")).unwrap();
        assert!(xml.contains("<Origin"));
        assert!(xml.contains("<TileSets profile=\"global-mercator\">"));
        assert!(xml.contains("mime-type=\"image/webp\""));
        assert!(xml.contains("<TileSet href=\"10\""));
        assert!(xml.contains("<TileSet href=\"12\""));
        assert!(xml.contains("units-per-pixel="));
        // TMS keeps the MBTiles bottom-up row.
        assert_eq!(
            std::fs::read(out_dir.join("12/2075/2689.webp")).unwrap(),
            b"RIFFWEBP"
        );
        let ht = std::fs::read_to_string(out_dir.join(".htaccess")).unwrap();
        assert!(ht.contains("ForceType application/xml"));
        assert!(ht.contains("tilemapresource.xml"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn standalone_export_writes_wmts_capabilities_in_xyz_order() {
        let tmp = std::env::temp_dir().join("tin_export_wmts_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("ortho.mbtiles");
        make_webp_archive(&db_path);

        let out_dir = tmp.join("www_wmts");
        let mut cli = cli_for(db_path, out_dir.clone(), ImageryService::Wmts);
        cli.wmts_base_url = Some("https://example.com/imagery".to_string());
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);
        assert!(!out_dir.join("tilemapresource.xml").exists());

        let xml = std::fs::read_to_string(out_dir.join("WMTSCapabilities.xml")).unwrap();
        assert!(xml.contains("<ows:ServiceType>OGC WMTS</ows:ServiceType>"));
        assert!(xml.contains("<Format>image/webp</Format>"));
        assert!(xml.contains("<TileMatrixSet>EPSG:3857</TileMatrixSet>"));
        assert!(xml.contains("<ScaleDenominator>"));
        assert!(xml.contains("<MatrixWidth>4096</MatrixWidth>"));
        assert!(xml.contains(
            "template=\"https://example.com/imagery/EPSG:3857/{TileMatrix}/{TileCol}/{TileRow}.webp\""
        ));
        // WMTS row 2689 at z=12 -> top-down row 1406.
        assert_eq!(
            std::fs::read(out_dir.join("12/2075/1406.webp")).unwrap(),
            b"RIFFWEBP"
        );
        let nginx = std::fs::read_to_string(out_dir.join("nginx_imagery.conf")).unwrap();
        assert!(nginx.contains("application/xml"));
        assert!(nginx.contains("WMTSCapabilities.xml"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn standalone_export_writes_tilejson_in_xyz_order() {
        let tmp = std::env::temp_dir().join("tin_export_xyz_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("ortho.mbtiles");
        make_webp_archive(&db_path);

        let out_dir = tmp.join("www_xyz");
        let cli = cli_for(db_path, out_dir.clone(), ImageryService::Xyz);
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 1);

        let json = std::fs::read_to_string(out_dir.join("tilejson.json")).unwrap();
        assert!(json.contains("\"tilejson\":\"3.0.0\""));
        assert!(json.contains("\"tiles\":[\"./{z}/{x}/{y}.webp\"]"));
        assert!(json.contains("\"format\":\"image/webp\""));
        assert!(json.contains("\"scheme\":\"xyz\""));
        assert_eq!(
            std::fs::read(out_dir.join("12/2075/1406.webp")).unwrap(),
            b"RIFFWEBP"
        );
        let ht = std::fs::read_to_string(out_dir.join(".htaccess")).unwrap();
        assert!(ht.contains("ForceType application/json"));
        assert!(ht.contains("tilejson.json"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn standalone_export_geocoder_keeps_sqlite_and_writes_postgis_sql() {
        let tmp = std::env::temp_dir().join("tin_export_geocoder_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("addresses.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE addresses (
                 id INTEGER PRIMARY KEY, label TEXT NOT NULL, housenumber TEXT NOT NULL,
                 street TEXT NOT NULL, postcode TEXT NOT NULL, city TEXT NOT NULL,
                 lon REAL NOT NULL, lat REAL NOT NULL
             );",
        )
        .unwrap();
        for (k, v) in [
            ("format", "cesium-geocoder"),
            ("version", "1"),
            ("count", "2"),
            ("bounds", "2.0,48.5,2.6,49.0"),
            ("sources", "test-source"),
            ("created", "2026-01-01"),
        ] {
            conn.execute("INSERT INTO metadata VALUES (?1, ?2)", params![k, v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO addresses VALUES (1, ?1, '12', 'Rue A', '75001', 'Paris', 2.2, 48.6)",
            params!["Rue \\ Test"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO addresses VALUES (2, 'Avenue B', '', 'Avenue B', '69001', 'Lyon', 3.0, 45.7)",
            [],
        )
        .unwrap();
        drop(conn);

        let out_dir = tmp.join("www_geocoder");
        let sql_path = tmp.join("addresses_postgis.sql");
        let mysql_path = tmp.join("addresses_mysql.sql");
        let source_db = db_path.clone();
        let mut cli = cli_for(db_path, out_dir.clone(), ImageryService::Tms);
        cli.to_postgis = Some(sql_path.clone());
        cli.to_mysql = Some(mysql_path.clone());
        let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(stats.tiles_exported, 0);
        assert!(stats.db_copied);
        assert!(stats.postgis_sql);
        assert!(stats.mysql_sql);

        let manifest = std::fs::read_to_string(out_dir.join("geocoder.json")).unwrap();
        assert!(manifest.contains("\"type\":\"geocoder\""));
        assert!(manifest.contains("\"count\":2"));
        assert!(manifest.contains("\"sources\":\"test-source\""));
        assert_eq!(
            std::fs::read(out_dir.join("addresses.sqlite")).unwrap(),
            std::fs::read(&source_db).unwrap()
        );
        assert!(out_dir.join(".htaccess").exists());
        assert!(out_dir.join("nginx_geocoder.conf").exists());

        let sql = std::fs::read_to_string(&sql_path).unwrap();
        assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS postgis"));
        assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS pg_trgm"));
        assert!(sql.contains("geometry(Point, 4326)"));
        assert!(sql.contains("USING gist (geom)"));
        assert!(sql.contains("to_tsvector('french'::regconfig"));
        assert!(sql.contains("USING gin (label gin_trgm_ops)"));

        let mysql = std::fs::read_to_string(&mysql_path).unwrap();
        assert!(mysql.contains("CREATE TABLE IF NOT EXISTS addresses"));
        assert!(mysql.contains("SPATIAL INDEX addresses_geom_spx"));
        assert!(mysql.contains("FULLTEXT INDEX addresses_label_ftx"));
        assert!(mysql.contains("ST_GeomFromText('POINT("));
        assert!(sql.contains("SRID=4326;POINT(2.2 48.6)"));
        assert!(sql.contains("Rue \\\\ Test"));
        assert!(sql.contains("\\.\n"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
