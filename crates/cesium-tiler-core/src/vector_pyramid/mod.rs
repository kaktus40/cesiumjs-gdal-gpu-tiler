//! Generic Mapbox-style vector pyramid generator (MVT `.pbf` or styled RGBA WebP/PNG).
//!
//! Module layout:
//! - `mod`: public style/config types and pyramid build orchestrator (`build_vector_pyramid`).
//! - `ingest`: OGR dataset discovery, `EPSG:3857` reprojection, and feature extraction.
//! - `osm`: native `.osm.pbf` adapter backed by `cesium_osm`.
//! - `rasterize`: Mapbox GL filter evaluation, RGBA rasterizer, and MVT/WebP/PNG encoders.

mod ingest;
mod osm;
mod rasterize;
#[cfg(test)]
mod tests;

pub use rasterize::eval_mapbox_filter;

use crate::gzip_fast::{gzip_compress, gzip_decompress, DEFAULT_GZIP_LEVEL};
use crate::storage::OutputFormat;
use crate::tiling::GeoBounds;
use anyhow::{bail, Context, Result};
use cesium_osm::{read_osm_pbf, OsmBbox, OsmTagFilter};
use ingest::{collect_vector_files, read_vector_features, OpenedVectorInput};
use osm::{is_osm_pbf, osm_feature_to_vector, osm_filter_from_style};
use rasterize::{
    blend_pixel, decode_raster_tile, encode_mvt_zoom_tiles, encode_raster_tile,
    render_raster_zoom_tiles, PNG_TILE_SIZE,
};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Output tile encoding for [`build_vector_pyramid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VectorTileFormat {
    /// Pre-rendered transparent 256x256 RGBA WebP tiles styled from the Mapbox `paint` rules (default).
    #[default]
    Webp,
    /// Pre-rendered transparent 256x256 RGBA PNG tiles styled from the Mapbox `paint` rules.
    Png,
    /// Mapbox Vector Tiles v2.1 (`application/vnd.mapbox-vector-tile`, `.pbf`).
    Mvt,
}

/// Subset of the Mapbox / MapLibre Style Specification v8 used to drive vector pyramiding.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorStyleSpec {
    #[serde(default = "default_style_version")]
    pub version: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub sources: BTreeMap<String, VectorSourceSpec>,
    #[serde(default)]
    pub layers: Vec<VectorStyleLayer>,
}

fn default_style_version() -> u32 {
    8
}

/// One vector source entry inside [`VectorStyleSpec::sources`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorSourceSpec {
    #[serde(rename = "type", default = "default_source_type")]
    pub source_type: String,
    #[serde(default)]
    pub tiles: Vec<PathBuf>,
    #[serde(default)]
    pub minzoom: Option<u8>,
    #[serde(default)]
    pub maxzoom: Option<u8>,
    #[serde(default)]
    pub attribution: Option<String>,
}

fn default_source_type() -> String {
    "vector".to_string()
}

/// One styling / pyramid rule inside [`VectorStyleSpec::layers`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorStyleLayer {
    pub id: String,
    #[serde(rename = "type", default = "default_layer_type")]
    pub layer_type: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(rename = "source-layer", default)]
    pub source_layer: Option<String>,
    #[serde(default)]
    pub minzoom: Option<u8>,
    #[serde(default)]
    pub maxzoom: Option<u8>,
    #[serde(default)]
    pub filter: Option<serde_json::Value>,
    #[serde(default)]
    pub layout: Option<serde_json::Value>,
    #[serde(default)]
    pub paint: VectorPaintSpec,
}

fn default_layer_type() -> String {
    "line".to_string()
}

/// Supported Mapbox `paint` properties for `fill`, `line`, and `circle` layers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VectorPaintSpec {
    #[serde(rename = "fill-color", default)]
    pub fill_color: Option<String>,
    #[serde(rename = "fill-opacity", default)]
    pub fill_opacity: Option<f64>,
    #[serde(rename = "fill-outline-color", default)]
    pub fill_outline_color: Option<String>,
    #[serde(rename = "line-color", default)]
    pub line_color: Option<String>,
    #[serde(rename = "line-width", default)]
    pub line_width: Option<f64>,
    #[serde(rename = "line-opacity", default)]
    pub line_opacity: Option<f64>,
    #[serde(rename = "circle-color", default)]
    pub circle_color: Option<String>,
    #[serde(rename = "circle-radius", default)]
    pub circle_radius: Option<f64>,
    #[serde(rename = "circle-opacity", default)]
    pub circle_opacity: Option<f64>,
    #[serde(rename = "text-color", default)]
    pub text_color: Option<String>,
    #[serde(rename = "text-halo-color", default)]
    pub text_halo_color: Option<String>,
    #[serde(rename = "text-halo-width", default)]
    pub text_halo_width: Option<f64>,
}

/// Configuration for [`build_vector_pyramid`].
#[derive(Debug, Clone)]
pub struct VectorPyramidConfig {
    /// Input vector files or directories (`.shp`, `.gpkg`, `.fgb`, `.geojson`, `.parquet`).
    pub inputs: Vec<PathBuf>,
    /// Optional Mapbox/MapLibre-style JSON configuration file.
    pub style_path: Option<PathBuf>,
    /// Output `.sqlite`/`.mbtiles` (Sqlite format) or directory (Dir format).
    pub output: PathBuf,
    pub output_format: OutputFormat,
    /// Output tile format (`Mvt` `.pbf` or styled `Png`).
    pub tile_format: VectorTileFormat,
    /// Default `source-layer` name when no style file is provided.
    pub layer_name: String,
    /// Optional geographic clip box `(west, south, east, north)` in EPSG:4326 degrees.
    pub bbox: Option<GeoBounds>,
    /// Minimum pyramid zoom level (default: 8).
    pub min_zoom: u8,
    /// Maximum pyramid zoom level (default: 14).
    pub max_zoom: u8,
    /// Tile-space vertex deduplication/simplification threshold in MVT units (default: 1.0).
    pub simplification: f64,
    /// Maximum encoded tile size in bytes (default: 2_000_000).
    pub max_tile_size: u32,
    /// Gzip-compress `.pbf` MVT tiles (default: true; ignored for PNG).
    pub gzip: bool,
    /// Optional attribute allowlist; empty means keep all non-empty attributes (up to 16 per feature).
    pub attributes: Vec<String>,
    /// WebP encoding quality in `1..=100` (default: 55, tuned for flat-color vector overlays).
    pub quality: u8,
    /// Optional Rayon worker thread count.
    pub workers: Option<usize>,
}

impl Default for VectorPyramidConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            style_path: None,
            output: PathBuf::from("./vector.mbtiles"),
            output_format: OutputFormat::Sqlite,
            tile_format: VectorTileFormat::Webp,
            layer_name: "features".to_string(),
            bbox: None,
            min_zoom: 8,
            max_zoom: 14,
            simplification: 1.0,
            max_tile_size: 2_000_000,
            gzip: true,
            attributes: Vec::new(),
            quality: 55,
            workers: None,
        }
    }
}

/// Summary returned by [`build_vector_pyramid`].
#[derive(Debug, Clone)]
pub struct VectorPyramidStats {
    pub files_read: usize,
    pub features_processed: u64,
    pub tiles_written: u64,
    pub tile_bytes: u64,
    pub bounds: GeoBounds,
    pub output_path: PathBuf,
    pub elapsed_secs: f64,
}

#[derive(Clone, Copy)]
pub(super) enum GeomKind {
    Point,
    Line,
    Polygon,
}

pub(super) struct VectorFeature {
    id: u64,
    source_layer: String,
    kind: GeomKind,
    points_merc: Vec<[f64; 2]>,
    lines_merc: Vec<Vec<[f64; 2]>>,
    polygons_merc: Vec<Vec<Vec<[f64; 2]>>>,
    min_mx: f64,
    min_my: f64,
    max_mx: f64,
    max_my: f64,
    attrs: Vec<(String, String)>,
}

fn load_style(cfg: &VectorPyramidConfig) -> Result<(VectorStyleSpec, Option<String>)> {
    if let Some(ref p) = cfg.style_path {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("Failed to read Mapbox style '{}'", p.display()))?;
        let spec: VectorStyleSpec = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid Mapbox style JSON in '{}'", p.display()))?;
        Ok((spec, Some(raw)))
    } else {
        Ok((VectorStyleSpec::default(), None))
    }
}

/// Build a generic Mapbox-style vector pyramid (`mvt` `.pbf` or styled `png`) in MBTiles or directory format.
pub fn build_vector_pyramid(cfg: &VectorPyramidConfig) -> Result<VectorPyramidStats> {
    let started = Instant::now();
    if cfg.min_zoom > cfg.max_zoom {
        bail!(
            "--min-zoom ({}) must be <= --max-zoom ({})",
            cfg.min_zoom,
            cfg.max_zoom
        );
    }

    let (style, raw_style_json) = load_style(cfg)?;
    let style_dir = cfg
        .style_path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(""));

    let mut input_specs: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (src_name, src) in &style.sources {
        for tile_p in &src.tiles {
            let candidate = style_dir.join(tile_p);
            let resolved = if tile_p.is_relative()
                && !style_dir.as_os_str().is_empty()
                && (candidate.exists() || !tile_p.exists())
            {
                candidate
            } else {
                tile_p.clone()
            };
            for f in collect_vector_files(&[resolved])? {
                input_specs.push((f, Some(src_name.clone())));
            }
        }
    }
    if !cfg.inputs.is_empty() {
        let override_layer = if cfg.style_path.is_none() {
            Some(cfg.layer_name.clone())
        } else {
            None
        };
        for f in collect_vector_files(&cfg.inputs)? {
            input_specs.push((f, override_layer.clone()));
        }
    }
    if input_specs.is_empty() {
        bail!("No vector input provided (pass -i/--input or sources[*].tiles in --style)");
    }

    let mut inputs = Vec::with_capacity(input_specs.len());
    let mut osm_paths: Vec<PathBuf> = Vec::new();
    for (path, sl) in &input_specs {
        if is_osm_pbf(path) {
            osm_paths.push(path.clone());
        } else {
            inputs.extend(OpenedVectorInput::open_all(
                path,
                sl.as_deref(),
                &style.layers,
                cfg.min_zoom,
                cfg.max_zoom,
            )?);
        }
    }
    if inputs.is_empty() && osm_paths.is_empty() {
        bail!("No vector layers matched the style/zoom range");
    }

    let is_sqlite = cfg.output_format == OutputFormat::Sqlite;
    let mut conn = if is_sqlite {
        if let Some(parent) = cfg.output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        if cfg.output.exists() {
            std::fs::remove_file(&cfg.output)?;
        }
        let c = Connection::open(&cfg.output)?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA page_size = 16384;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE IF NOT EXISTS tiles (
                 zoom_level INTEGER,
                 tile_column INTEGER,
                 tile_row INTEGER,
                 tile_data BLOB
             );
             CREATE UNIQUE INDEX IF NOT EXISTS tile_index
                 ON tiles (zoom_level, tile_column, tile_row);",
        )?;
        Some(c)
    } else {
        if cfg.output.exists() {
            std::fs::remove_dir_all(&cfg.output)?;
        }
        std::fs::create_dir_all(&cfg.output)?;
        None
    };

    let pool = cfg
        .workers
        .filter(|&w| w > 0)
        .map(|w| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(w)
                .build()
                .context("Failed to build vector pyramid rayon thread pool")
        })
        .transpose()?;

    let mut total_features = 0u64;
    let mut bounds = GeoBounds::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let mut seen_by_z: Vec<HashSet<(u32, u32)>> = vec![HashSet::new(); (cfg.max_zoom as usize) + 1];
    let mut layer_names: HashSet<String> = HashSet::new();
    let ext = match cfg.tile_format {
        VectorTileFormat::Mvt => "pbf",
        VectorTileFormat::Png => "png",
        VectorTileFormat::Webp => "webp",
    };

    enum SourceBatch {
        Ogr(OpenedVectorInput),
        Osm(PathBuf),
    }
    let osm_filter = if osm_paths.is_empty() {
        OsmTagFilter::default()
    } else {
        osm_filter_from_style(&style, &cfg.layer_name, cfg.min_zoom, cfg.max_zoom)
    };
    let all_sources: Vec<SourceBatch> = inputs
        .into_iter()
        .map(SourceBatch::Ogr)
        .chain(osm_paths.into_iter().map(SourceBatch::Osm))
        .collect();
    let total_sources = all_sources.len();

    for (file_idx, src) in all_sources.iter().enumerate() {
        let t0 = Instant::now();
        let (src_path, features): (&Path, Vec<VectorFeature>) = match src {
            SourceBatch::Ogr(input) => {
                layer_names.insert(input.source_layer.clone());
                let feats =
                    read_vector_features(input, cfg, &style, &mut total_features, &mut bounds)?;
                (&input.path, feats)
            }
            SourceBatch::Osm(p) => {
                let osm_bb = cfg.bbox.map(|b| OsmBbox {
                    west: b.west,
                    south: b.south,
                    east: b.east,
                    north: b.north,
                });
                let raw_feats = read_osm_pbf(p, &osm_filter, osm_bb)?;
                let mut vec_feats = Vec::with_capacity(raw_feats.len());
                for f in raw_feats {
                    total_features += 1;
                    layer_names.insert(f.source_layer.clone());
                    if let Some(vf) = osm_feature_to_vector(f, total_features, &mut bounds) {
                        vec_feats.push(vf);
                    }
                }
                (p.as_path(), vec_feats)
            }
        };
        if features.is_empty() {
            continue;
        }

        let mut file_tiles = 0u64;
        for z in cfg.min_zoom..=cfg.max_zoom {
            let tms_max = (1u32 << z) - 1;
            match cfg.tile_format {
                VectorTileFormat::Mvt => {
                    let encoded = match pool.as_ref() {
                        Some(p) => p.install(|| encode_mvt_zoom_tiles(&features, z, &style, cfg)),
                        None => encode_mvt_zoom_tiles(&features, z, &style, cfg),
                    };
                    if encoded.is_empty() {
                        continue;
                    }
                    let (mut fresh, mut border) = (Vec::new(), Vec::new());
                    for (c, raw) in encoded {
                        if seen_by_z[z as usize].contains(&c) {
                            border.push((c, raw));
                        } else {
                            fresh.push((c, raw));
                        }
                    }
                    let gzip = cfg.gzip;
                    let max_sz = cfg.max_tile_size as usize;
                    let compress_fn = |items: Vec<((u32, u32), Vec<u8>)>| {
                        items
                            .into_par_iter()
                            .filter_map(|(coord, raw)| {
                                let data = if gzip {
                                    gzip_compress(&raw, DEFAULT_GZIP_LEVEL).ok()?
                                } else {
                                    raw
                                };
                                (data.len() <= max_sz).then_some((coord, data))
                            })
                            .collect::<Vec<_>>()
                    };
                    let comp_fresh = match pool.as_ref() {
                        Some(p) => p.install(|| compress_fn(fresh)),
                        None => compress_fn(fresh),
                    };
                    if let Some(ref mut c) = conn {
                        let tx = c.unchecked_transaction()?;
                        {
                            let mut ins = tx.prepare_cached(
                                "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1,?2,?3,?4)",
                            )?;
                            for ((tx_c, ty_c), data) in &comp_fresh {
                                ins.execute(params![
                                    z as i64,
                                    *tx_c as i64,
                                    (tms_max - *ty_c) as i64,
                                    data
                                ])?;
                                seen_by_z[z as usize].insert((*tx_c, *ty_c));
                                file_tiles += 1;
                            }
                            if !border.is_empty() {
                                let mut sel = tx.prepare_cached(
                                    "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                                )?;
                                for ((tx_c, ty_c), raw) in border {
                                    let tms_y = tms_max - ty_c;
                                    let prev: Option<Vec<u8>> = sel
                                        .query_row(
                                            params![z as i64, tx_c as i64, tms_y as i64],
                                            |r| r.get(0),
                                        )
                                        .ok();
                                    let mut combined = match prev {
                                        Some(p) if gzip => gzip_decompress(&p).unwrap_or_default(),
                                        Some(p) => p,
                                        None => Vec::new(),
                                    };
                                    combined.extend_from_slice(&raw);
                                    let out = if gzip {
                                        gzip_compress(&combined, DEFAULT_GZIP_LEVEL)?
                                    } else {
                                        combined
                                    };
                                    if out.len() <= max_sz {
                                        ins.execute(params![
                                            z as i64,
                                            tx_c as i64,
                                            tms_y as i64,
                                            &out
                                        ])?;
                                        file_tiles += 1;
                                    }
                                }
                            }
                        }
                        tx.commit()?;
                    } else {
                        for ((tx_c, ty_c), data) in comp_fresh {
                            let tp = cfg
                                .output
                                .join(z.to_string())
                                .join(tx_c.to_string())
                                .join(format!("{ty_c}.{ext}"));
                            if let Some(p) = tp.parent() {
                                std::fs::create_dir_all(p)?;
                            }
                            std::fs::write(&tp, &data)?;
                            seen_by_z[z as usize].insert((tx_c, ty_c));
                            file_tiles += 1;
                        }
                        for ((tx_c, ty_c), raw) in border {
                            let tp = cfg
                                .output
                                .join(z.to_string())
                                .join(tx_c.to_string())
                                .join(format!("{ty_c}.{ext}"));
                            let mut combined = match std::fs::read(&tp).ok() {
                                Some(p) if gzip => gzip_decompress(&p).unwrap_or_default(),
                                Some(p) => p,
                                None => Vec::new(),
                            };
                            combined.extend_from_slice(&raw);
                            let out = if gzip {
                                gzip_compress(&combined, DEFAULT_GZIP_LEVEL)?
                            } else {
                                combined
                            };
                            if out.len() <= max_sz {
                                std::fs::write(&tp, &out)?;
                                file_tiles += 1;
                            }
                        }
                    }
                }
                VectorTileFormat::Png | VectorTileFormat::Webp => {
                    let fmt = cfg.tile_format;
                    let quality = cfg.quality;
                    let pool_ref = pool.as_ref();
                    let mut newly_seen: Vec<(u32, u32)> = Vec::new();
                    render_raster_zoom_tiles(
                        &features,
                        z,
                        &style,
                        fmt,
                        quality,
                        &seen_by_z[z as usize],
                        pool_ref,
                        |enc_fresh, border| {
                            if let Some(ref mut c) = conn {
                                let tx = c.unchecked_transaction()?;
                                {
                                    let mut ins = tx.prepare_cached(
                                        "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1,?2,?3,?4)",
                                    )?;
                                    for ((tx_c, ty_c), enc) in &enc_fresh {
                                        ins.execute(params![
                                            z as i64,
                                            *tx_c as i64,
                                            (tms_max - *ty_c) as i64,
                                            enc
                                        ])?;
                                        newly_seen.push((*tx_c, *ty_c));
                                        file_tiles += 1;
                                    }
                                    if !border.is_empty() {
                                        let mut sel = tx.prepare_cached(
                                            "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                                        )?;
                                        type BorderBlendItem = (u32, u32, Vec<u8>, Option<Vec<u8>>);
                                        let items: Vec<BorderBlendItem> = border
                                            .into_iter()
                                            .map(|((tx_c, ty_c), rgba)| {
                                                let tms_y = tms_max - ty_c;
                                                let prev = sel
                                                    .query_row(
                                                        params![
                                                            z as i64,
                                                            tx_c as i64,
                                                            tms_y as i64
                                                        ],
                                                        |r| r.get::<_, Vec<u8>>(0),
                                                    )
                                                    .ok();
                                                (tx_c, tms_y, rgba, prev)
                                            })
                                            .collect();
                                        let blend_work = |rows: Vec<BorderBlendItem>| {
                                            rows.into_par_iter()
                                                .map(|(tx_c, tms_y, rgba, prev)| {
                                                    let merged = if let Some(mut base) = prev
                                                        .and_then(|b| decode_raster_tile(&b, fmt))
                                                    {
                                                        for (i, px) in rgba
                                                            .as_chunks::<4>()
                                                            .0
                                                            .iter()
                                                            .enumerate()
                                                        {
                                                            if px[3] > 0 {
                                                                let y = (i / PNG_TILE_SIZE) as i32;
                                                                let x = (i % PNG_TILE_SIZE) as i32;
                                                                blend_pixel(
                                                                    &mut base,
                                                                    PNG_TILE_SIZE as i32,
                                                                    x,
                                                                    y,
                                                                    [px[0], px[1], px[2], px[3]],
                                                                );
                                                            }
                                                        }
                                                        base
                                                    } else {
                                                        rgba
                                                    };
                                                    (
                                                        tx_c,
                                                        tms_y,
                                                        encode_raster_tile(&merged, fmt, quality),
                                                    )
                                                })
                                                .collect::<Vec<_>>()
                                        };
                                        let enc_border = match pool_ref {
                                            Some(p) => p.install(|| blend_work(items)),
                                            None => blend_work(items),
                                        };
                                        for (tx_c, tms_y, enc) in &enc_border {
                                            ins.execute(params![
                                                z as i64,
                                                *tx_c as i64,
                                                *tms_y as i64,
                                                enc
                                            ])?;
                                            file_tiles += 1;
                                        }
                                    }
                                }
                                tx.commit()?;
                            } else {
                                for ((tx_c, ty_c), enc) in enc_fresh {
                                    let tp = cfg
                                        .output
                                        .join(z.to_string())
                                        .join(tx_c.to_string())
                                        .join(format!("{ty_c}.{ext}"));
                                    if let Some(p) = tp.parent() {
                                        std::fs::create_dir_all(p)?;
                                    }
                                    std::fs::write(&tp, &enc)?;
                                    newly_seen.push((tx_c, ty_c));
                                    file_tiles += 1;
                                }
                                if !border.is_empty() {
                                    let dir_work =
                                        |rows: Vec<((u32, u32), Vec<u8>)>| -> Result<u64> {
                                            rows.into_par_iter()
                                                .try_fold(
                                                    || 0u64,
                                                    |acc, ((tx_c, ty_c), rgba)| -> Result<u64> {
                                                        let tp = cfg
                                                            .output
                                                            .join(z.to_string())
                                                            .join(tx_c.to_string())
                                                            .join(format!("{ty_c}.{ext}"));
                                                        let prev_rgba =
                                                            std::fs::read(&tp).ok().and_then(|b| {
                                                                decode_raster_tile(&b, fmt)
                                                            });
                                                        let merged =
                                                            if let Some(mut base) = prev_rgba {
                                                                for (i, px) in rgba
                                                                    .as_chunks::<4>()
                                                                    .0
                                                                    .iter()
                                                                    .enumerate()
                                                                {
                                                                    if px[3] > 0 {
                                                                        let y = (i / PNG_TILE_SIZE)
                                                                            as i32;
                                                                        let x = (i % PNG_TILE_SIZE)
                                                                            as i32;
                                                                        blend_pixel(
                                                                            &mut base,
                                                                            PNG_TILE_SIZE as i32,
                                                                            x,
                                                                            y,
                                                                            [
                                                                                px[0], px[1],
                                                                                px[2], px[3],
                                                                            ],
                                                                        );
                                                                    }
                                                                }
                                                                base
                                                            } else {
                                                                rgba
                                                            };
                                                        let enc = encode_raster_tile(
                                                            &merged, fmt, quality,
                                                        );
                                                        std::fs::write(&tp, &enc)?;
                                                        Ok(acc + 1)
                                                    },
                                                )
                                                .try_reduce(|| 0u64, |a, b| Ok(a + b))
                                        };
                                    file_tiles += match pool_ref {
                                        Some(p) => p.install(|| dir_work(border))?,
                                        None => dir_work(border)?,
                                    };
                                }
                            }
                            Ok(())
                        },
                    )?;
                    seen_by_z[z as usize].extend(newly_seen);
                }
            }
        }
        eprintln!(
            "  vector: [{}/{}] '{}' -> {} features, {} tiles in {:.1} s",
            file_idx + 1,
            total_sources,
            src_path.display(),
            features.len(),
            file_tiles,
            t0.elapsed().as_secs_f64()
        );
    }

    if total_features == 0 {
        bail!("No valid vector features found in inputs (check --bbox if specified)");
    }

    let (tiles_written, tile_bytes) = if let Some(ref mut c) = conn {
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get(0))
            .unwrap_or(0);
        let bytes: i64 = c
            .query_row(
                "SELECT COALESCE(SUM(length(tile_data)), 0) FROM tiles",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);

        let name = style.name.clone().unwrap_or_else(|| cfg.layer_name.clone());
        let bounds_s = format!(
            "{:.8},{:.8},{:.8},{:.8}",
            bounds.west, bounds.south, bounds.east, bounds.north
        );
        let (cx, cy) = bounds.center();
        let center_s = format!("{cx:.8},{cy:.8},{}", cfg.max_zoom);
        let mut entries: Vec<(&str, String)> = vec![
            ("name", name),
            (
                "description",
                "Mapbox-style vector tile pyramid generated by cesium-tiler".to_string(),
            ),
            ("version", "1.3".to_string()),
            ("type", "overlay".to_string()),
            ("format", ext.to_string()),
            ("scheme", "tms".to_string()),
            ("minzoom", cfg.min_zoom.to_string()),
            ("maxzoom", cfg.max_zoom.to_string()),
            ("bounds", bounds_s),
            ("center", center_s),
            ("tile_count", count.to_string()),
            ("tile_bytes", bytes.to_string()),
        ];
        if cfg.tile_format == VectorTileFormat::Mvt {
            let vlayers: Vec<serde_json::Value> = layer_names
                .iter()
                .map(|ln| {
                    serde_json::json!({
                        "id": ln,
                        "minzoom": cfg.min_zoom,
                        "maxzoom": cfg.max_zoom,
                    })
                })
                .collect();
            let tj = serde_json::json!({ "vector_layers": vlayers });
            entries.push(("json", tj.to_string()));
        }
        if let Some(raw_style) = raw_style_json {
            entries.push(("style", raw_style));
        }

        let tx = c.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR REPLACE INTO metadata(name, value) VALUES (?1,?2)")?;
            for (k, v) in entries {
                stmt.execute(params![k, v])?;
            }
        }
        tx.commit()?;
        let _ = c.execute_batch("PRAGMA optimize; PRAGMA journal_mode=DELETE;");
        (count.max(0) as u64, bytes.max(0) as u64)
    } else {
        let mut count = 0u64;
        let mut bytes = 0u64;
        fn walk_dir(dir: &Path, ext: &str, count: &mut u64, bytes: &mut u64) -> Result<()> {
            for e in std::fs::read_dir(dir)? {
                let p = e?.path();
                if p.is_dir() {
                    walk_dir(&p, ext, count, bytes)?;
                } else if p.extension().and_then(|s| s.to_str()) == Some(ext) {
                    *count += 1;
                    *bytes += std::fs::metadata(&p)?.len();
                }
            }
            Ok(())
        }
        walk_dir(&cfg.output, ext, &mut count, &mut bytes)?;
        (count, bytes)
    };

    Ok(VectorPyramidStats {
        files_read: total_sources,
        features_processed: total_features,
        tiles_written,
        tile_bytes,
        bounds,
        output_path: cfg.output.clone(),
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}
