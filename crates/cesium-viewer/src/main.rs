//! Standalone CesiumJS 3D visualization & tile HTTP/1.1 server (`cesium-viewer`).
//!
//! Module layout:
//! - `main`: CLI argument parsing and source flag validation.
//! - `server`: TCP Keep-Alive listener and HTTP response framing.
//! - `routes`: HTTP endpoint routing (Terrain, 3D Tiles 1.1, Imagery, Geocoder API).
//! - `sources`: SQLite connection pool and directory/MBTiles source loaders.
//! - `geocoder`: FTS5 + R*Tree offline address search and reverse geocoding.

mod geocoder;
mod routes;
mod server;
mod sources;

use anyhow::{Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(
    name = "cesium-viewer",
    version,
    about = "Standalone test & CesiumJS 3D visualization HTTP/1.1 server (zero GDAL / zero external SQLite dependencies)"
)]
struct Cli {
    /// Path to a terrain tiles directory or .sqlite/.mbtiles archive
    path: PathBuf,

    /// Optional OGC 3D Tiles 1.1 source(s), repeatable. Each value is `PATH` or `NAME=PATH`
    /// (name defaults to the file/directory stem) and is served at /tiles3d/{name}/tileset.json
    #[arg(long = "tiles3d", value_name = "NAME=PATH")]
    tiles3d: Vec<String>,

    /// Optional Cesium3DTileStyle JSON file applied to loaded 3D Tilesets in the viewer
    #[arg(long = "tiles3d-style", value_name = "FILE.json")]
    tiles3d_style: Option<PathBuf>,

    /// Optional local offline imagery MBTiles/SQLite archive(s) or TMS directory, repeatable.
    /// Each value is `PATH` or `NAME=PATH`; the first is the base layer and any additional
    /// layers (e.g. styled cadastre PNG pyramid) are draped as transparent overlays.
    #[arg(long = "imagery", value_name = "NAME=PATH")]
    imagery: Vec<String>,

    /// Optional offline address database (built by script/geocoder (build-geocoder)) enabling
    /// the search bar (/api/geocode) and click-to-address reverse geocoding (/api/reverse)
    #[arg(long)]
    geocoder: Option<PathBuf>,

    /// Optional custom WMS base imagery URL for the built-in viewer (e.g. https://host/wms)
    #[arg(long)]
    wms_url: Option<String>,

    /// Optional custom WMS layer name (used with --wms-url)
    #[arg(long)]
    wms_layer: Option<String>,

    /// Host address to bind (default: 127.0.0.1, or `[server].host` from cesium-tiler.toml)
    #[arg(long)]
    host: Option<String>,

    /// Port to listen on (default: 8080, or `[server].port` from cesium-tiler.toml)
    #[arg(short, long)]
    port: Option<u16>,

    /// Path to a cesium-tiler.toml configuration file (default: auto-load ./cesium-tiler.toml if present)
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Ignore any ./cesium-tiler.toml in the current directory
    #[arg(long = "no-config", default_value_t = false)]
    no_config: bool,
}

#[derive(Debug, Default)]
struct ServerFileConfig {
    host: Option<String>,
    port: Option<u16>,
    imagery: Option<PathBuf>,
    geocoder: Option<PathBuf>,
    tiles3d: Vec<PathBuf>,
    wms_url: Option<String>,
    wms_layer: Option<String>,
}

fn load_server_section(path: &Path) -> Result<ServerFileConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config '{}'", path.display()))?;
    let mut cfg = ServerFileConfig::default();
    let mut in_server = false;

    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_server = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("server");
            continue;
        }
        if !in_server {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote(v.trim());
        match key.as_str() {
            "host" if !val.is_empty() => cfg.host = Some(val),
            "port" => {
                if let Ok(p) = val.parse::<u16>() {
                    cfg.port = Some(p);
                }
            }
            "imagery" if !val.is_empty() => cfg.imagery = Some(PathBuf::from(val)),
            "geocoder" if !val.is_empty() => cfg.geocoder = Some(PathBuf::from(val)),
            "tiles3d" if !val.is_empty() => cfg.tiles3d.push(PathBuf::from(val)),
            "wms_url" if !val.is_empty() => cfg.wms_url = Some(val),
            "wms_layer" if !val.is_empty() => cfg.wms_layer = Some(val),
            _ => {}
        }
    }
    Ok(cfg)
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn unquote(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();

    let file_cfg = if cli.no_config {
        ServerFileConfig::default()
    } else if let Some(ref p) = cli.config {
        load_server_section(p)?
    } else if Path::new("cesium-tiler.toml").exists() {
        load_server_section(Path::new("cesium-tiler.toml"))?
    } else if Path::new("tin.toml").exists() {
        load_server_section(Path::new("tin.toml"))?
    } else {
        ServerFileConfig::default()
    };

    let host = cli
        .host
        .or(file_cfg.host)
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = cli.port.or(file_cfg.port).unwrap_or(8080);
    let geocoder = cli.geocoder.or(file_cfg.geocoder);
    let wms_url = cli.wms_url.or(file_cfg.wms_url);
    let wms_layer = cli.wms_layer.or(file_cfg.wms_layer);

    let mut imagery_paths: Vec<(String, PathBuf)> = Vec::new();
    for raw in &cli.imagery {
        let (name, path) = match raw.split_once('=') {
            Some((n, p)) if !n.is_empty() && !p.is_empty() => (n.to_string(), PathBuf::from(p)),
            _ => {
                let p = PathBuf::from(raw);
                (default_source_name(&p), p)
            }
        };
        push_unique_source(&mut imagery_paths, name, path);
    }
    if imagery_paths.is_empty() {
        if let Some(p) = file_cfg.imagery {
            push_unique_source(&mut imagery_paths, default_source_name(&p), p);
        }
    }

    let mut tiles3d_paths: Vec<(String, PathBuf)> = Vec::new();
    for raw in &cli.tiles3d {
        let (name, path) = match raw.split_once('=') {
            Some((n, p)) if !n.is_empty() && !p.is_empty() => (n.to_string(), PathBuf::from(p)),
            _ => {
                let p = PathBuf::from(raw);
                (default_source_name(&p), p)
            }
        };
        push_unique_source(&mut tiles3d_paths, name, path);
    }
    for p in &file_cfg.tiles3d {
        push_unique_source(&mut tiles3d_paths, default_source_name(p), p.clone());
    }

    server::run_server(
        &cli.path,
        &tiles3d_paths,
        &imagery_paths,
        geocoder.as_deref(),
        cli.tiles3d_style.as_deref(),
        wms_url.as_deref(),
        wms_layer.as_deref(),
        &host,
        port,
    )
}

fn default_source_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tiles3d".to_string());
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if name.is_empty() {
        name.push_str("tiles3d");
    }
    name
}

fn push_unique_source(list: &mut Vec<(String, PathBuf)>, name: String, path: PathBuf) {
    let mut name = name;
    let mut suffix = 2;
    while list.iter().any(|(n, _)| n == &name) {
        name = format!("{}-{}", default_source_name(&path), suffix);
        suffix += 1;
    }
    list.push((name, path));
}
