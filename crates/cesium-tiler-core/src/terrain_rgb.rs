//! Lightweight `TerrainRGB` (Mapbox) and `Terrarium` (Mapzen) PNG heightmap pyramid exporter.
//!
//! Produces 256×256 24-bit RGB-encoded PNG tiles in an MBTiles/SQLite archive (or directory tree)
//! compatible with `cesium-export --to-pmtiles` and decoded client-side as `HeightmapTerrainData`
//! by `cesium-pmtiles@0.6.2+`. `cesium-tiler build --terrain-format quantized-mesh` remains the
//! nominal path for native `quantized-mesh-1.0` terrain.

use crate::flatten_poly::SpatialFlattenIndex;
use crate::gdal_io::{DemMetadata, MultiZoneDemReader, SuperTileGrid, VerticalDatumMode};
use crate::geoid::GeoidModel;
use crate::imagery::{encode_rgba_tile, ImageryTileFormat};
use crate::pyramid::{LevelStats, PyramidConfig, PyramidStats};
use crate::storage::OutputFormat;
use crate::tiling::{tiles_for_bounds, TileCoord};
use crate::vrt::prepare_systematic_vrt;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const TILE_PX: usize = 256;

/// Heightmap RGB encoding scheme for PNG terrain tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeightmapEncoding {
    /// Mapbox Terrain-RGB: `height_m = -10000.0 + (R * 65536 + G * 256 + B) * 0.1`.
    TerrainRgb,
    /// Mapzen Terrarium: `height_m = (R * 256 + G + B / 256.0) - 32768.0`.
    Terrarium,
}

impl HeightmapEncoding {
    /// Canonical metadata string stored in MBTiles `metadata.encoding`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TerrainRgb => "terrain-rgb",
            Self::Terrarium => "terrarium",
        }
    }
}

/// Encode a height in meters into Mapbox Terrain-RGB (`0.1 m` resolution, `-10000 m` base).
#[inline]
pub fn encode_terrain_rgb(height_m: f32) -> [u8; 3] {
    let v = ((height_m as f64 + 10_000.0) * 10.0)
        .round()
        .clamp(0.0, 16_777_215.0) as u32;
    [
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
    ]
}

/// Decode a Mapbox Terrain-RGB pixel back to meters.
#[inline]
pub fn decode_terrain_rgb(rgb: [u8; 3]) -> f32 {
    let v = ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32);
    (-10_000.0 + v as f64 * 0.1) as f32
}

/// Encode a height in meters into Mapzen Terrarium (`1/256 m` resolution, `-32768 m` base).
#[inline]
pub fn encode_terrarium(height_m: f32) -> [u8; 3] {
    let shifted = (height_m as f64 + 32_768.0).clamp(0.0, 65_535.996_093_75);
    let int_part = shifted.floor() as u32;
    let frac = ((shifted - int_part as f64) * 256.0)
        .floor()
        .clamp(0.0, 255.0) as u8;
    [
        ((int_part >> 8) & 0xFF) as u8,
        (int_part & 0xFF) as u8,
        frac,
    ]
}

/// Decode a Mapzen Terrarium pixel back to meters.
#[inline]
pub fn decode_terrarium(rgb: [u8; 3]) -> f32 {
    ((rgb[0] as f64) * 256.0 + rgb[1] as f64 + (rgb[2] as f64) / 256.0 - 32_768.0) as f32
}

/// Resample a 1-tile `SuperTileGrid` (`69×69`, South→North with 2-sample halo) into a
/// 256×256 top-down PNG encoded with `TerrainRGB` or `Terrarium`.
pub fn encode_supertile_heightmap_png(
    grid: &SuperTileGrid,
    encoding: HeightmapEncoding,
) -> Result<Vec<u8>> {
    let side = grid.side_samples;
    let core_span = (side - 5) as f64;
    let mut rgba = vec![0u8; TILE_PX * TILE_PX * 4];

    for py in 0..TILE_PX {
        // py=0 is North (top of PNG), corresponding to grid row = side - 3
        let sy = 2.0 + (1.0 - py as f64 / (TILE_PX - 1) as f64) * core_span;
        let r0 = (sy.floor() as usize).min(side - 2);
        let r1 = r0 + 1;
        let fy = sy - r0 as f64;

        for px in 0..TILE_PX {
            let sx = 2.0 + (px as f64 / (TILE_PX - 1) as f64) * core_span;
            let c0 = (sx.floor() as usize).min(side - 2);
            let c1 = c0 + 1;
            let fx = sx - c0 as f64;

            let h00 = grid.heights[r0 * side + c0] as f64;
            let h10 = grid.heights[r0 * side + c1] as f64;
            let h01 = grid.heights[r1 * side + c0] as f64;
            let h11 = grid.heights[r1 * side + c1] as f64;

            let dst = (py * TILE_PX + px) * 4;
            if h00.is_finite() && h10.is_finite() && h01.is_finite() && h11.is_finite() {
                let h0 = h00 + fx * (h10 - h00);
                let h1 = h01 + fx * (h11 - h01);
                let h = (h0 + fy * (h1 - h0)) as f32;
                let rgb = match encoding {
                    HeightmapEncoding::TerrainRgb => encode_terrain_rgb(h),
                    HeightmapEncoding::Terrarium => encode_terrarium(h),
                };
                rgba[dst] = rgb[0];
                rgba[dst + 1] = rgb[1];
                rgba[dst + 2] = rgb[2];
                rgba[dst + 3] = 255;
            }
        }
    }

    encode_rgba_tile(&rgba, TILE_PX, ImageryTileFormat::Png, 100)
}

/// Initialize an MBTiles SQLite archive with `metadata` and `tiles` tables for PNG heightmaps.
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_heightmap_mbtiles(
    path: &Path,
    name: &str,
    tile_format: &str,
    encoding: HeightmapEncoding,
    bounds_csv: &str,
    z_min: u8,
    z_max: u8,
    vdatum_label: &str,
    geoid_off: f64,
) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row));",
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["name", name],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["format", tile_format],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["encoding", encoding.as_str()],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["scheme", "tms"],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["projection", "EPSG:4326"],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["bounds", bounds_csv],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["minzoom", z_min.to_string()],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["maxzoom", z_max.to_string()],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["verticalDatum", vdatum_label],
    )?;
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        params!["geoidOffsetMeters", format!("{geoid_off:.3}")],
    )?;
    Ok(conn)
}

/// Build a complete `TerrainRGB` or `Terrarium` PNG heightmap pyramid across `min_zoom..=max_zoom`.
pub fn build_terrain_rgb_pyramid(
    cfg: &PyramidConfig,
    encoding: HeightmapEncoding,
) -> Result<PyramidStats> {
    let t0 = Instant::now();
    let work_dir = match cfg.output_format {
        OutputFormat::Dir => cfg.output_dir.clone(),
        OutputFormat::Sqlite => {
            let parent = cfg
                .output_dir
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let stem = cfg
                .output_dir
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("terrain");
            parent.join(format!(".{stem}_work"))
        }
    };
    let prepared_vrt = prepare_systematic_vrt(&cfg.inputs, &work_dir, cfg.source_srs.as_deref())?;
    let meta = DemMetadata::open(&prepared_vrt.vrt_path)?;
    let zone_metas: Vec<DemMetadata> = if prepared_vrt.zone_vrts.len() > 1 {
        prepared_vrt
            .zone_vrts
            .iter()
            .map(|(zp, _)| DemMetadata::open(zp))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![meta.clone()]
    };
    let zone_metas_arc = Arc::new(zone_metas);

    let z_max = cfg
        .max_zoom
        .unwrap_or_else(|| crate::tiling::compute_max_zoom(meta.pixel_size_deg));
    let z_min = cfg.min_zoom.min(z_max);

    let geoid_model: Option<Arc<GeoidModel>> =
        if cfg.vertical_datum == VerticalDatumMode::Wgs84 || cfg.geoid_grid.is_some() {
            Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
        } else {
            None
        };
    let geoid_info = geoid_model.as_ref().map(|g| g.summary().to_string());
    let flatten_index: Option<Arc<SpatialFlattenIndex>> =
        if cfg.flatten_polygon.is_some() || cfg.flatten_zone.is_some() {
            Some(SpatialFlattenIndex::load_combined(
                cfg.flatten_polygon.as_deref(),
                cfg.flatten_zone.as_deref(),
                &prepared_vrt.active_bounds_4326,
                cfg.flatten_blend_m,
                cfg.flatten_datum,
            )?)
        } else {
            None
        };

    let mut coords: Vec<TileCoord> = Vec::new();
    for z in z_min..=z_max {
        let mut z_coords: Vec<TileCoord> = Vec::new();
        for b in &prepared_vrt.active_bounds_4326 {
            let r = tiles_for_bounds(z, b);
            for y in r.start_y..=r.end_y {
                for x in r.start_x..=r.end_x {
                    z_coords.push(TileCoord::new(z, x, y));
                }
            }
        }
        z_coords.sort_unstable_by_key(|c| (c.z, c.x, c.y));
        z_coords.dedup();
        coords.extend(z_coords);
    }

    let tiles: Vec<(TileCoord, Vec<u8>)> = coords
        .par_iter()
        .filter_map(|&coord| {
            let mut reader = MultiZoneDemReader::new(
                &zone_metas_arc,
                geoid_model.clone(),
                cfg.vertical_shift,
                cfg.nodata_fill,
            );
            let mut grid = reader
                .read_supertile_grid(coord.z, coord.x, coord.y, 1)
                .ok()??;
            if let Some(ref fl) = flatten_index {
                fl.apply_to_grid(
                    &mut grid.heights,
                    Some(&mut grid.valid),
                    grid.side_samples,
                    &coord.bounds(),
                    geoid_model.as_deref(),
                    cfg.vertical_shift,
                );
            }
            encode_supertile_heightmap_png(&grid, encoding)
                .ok()
                .map(|png| (coord, png))
        })
        .collect();

    let (vdatum_label, geoid_off) = match cfg.vertical_datum {
        VerticalDatumMode::Wgs84 => ("WGS84", 0.0_f64),
        VerticalDatumMode::Preserve => {
            let mid_lon = 0.5 * (meta.bounds_4326.west + meta.bounds_4326.east);
            let mid_lat = 0.5 * (meta.bounds_4326.south + meta.bounds_4326.north);
            let n_m = geoid_model
                .as_ref()
                .map(|g| g.undulation_m(mid_lon, mid_lat))
                .or_else(|| {
                    GeoidModel::load(cfg.geoid_grid.as_deref())
                        .ok()
                        .map(|g| g.undulation_m(mid_lon, mid_lat))
                })
                .map(|u| ((u + cfg.vertical_shift) * 1000.0).round() / 1000.0)
                .unwrap_or(0.0);
            ("orthometric", n_m)
        }
    };
    let bounds_csv = format!(
        "{},{},{},{}",
        meta.bounds_4326.west,
        meta.bounds_4326.south,
        meta.bounds_4326.east,
        meta.bounds_4326.north
    );

    let mut level_counts: std::collections::BTreeMap<u8, (u64, u64)> =
        std::collections::BTreeMap::new();
    match cfg.output_format {
        OutputFormat::Sqlite => {
            let mut conn = init_heightmap_mbtiles(
                &cfg.output_dir,
                encoding.as_str(),
                "png",
                encoding,
                &bounds_csv,
                z_min,
                z_max,
                vdatum_label,
                geoid_off,
            )?;
            let tx = conn.transaction()?;
            {
                let mut t = tx.prepare(
                    "INSERT INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (coord, png) in &tiles {
                    t.execute(params![coord.z as i64, coord.x as i64, coord.y as i64, png])?;
                    let e = level_counts.entry(coord.z).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += png.len() as u64;
                }
            }
            tx.commit()?;
        }
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output_dir)?;
            for (coord, png) in &tiles {
                let dir = cfg
                    .output_dir
                    .join(coord.z.to_string())
                    .join(coord.x.to_string());
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join(format!("{}.png", coord.y)), png)?;
                let e = level_counts.entry(coord.z).or_insert((0, 0));
                e.0 += 1;
                e.1 += png.len() as u64;
            }
            let tj = serde_json::json!({
                "tilejson": "2.2.0",
                "format": "png",
                "encoding": encoding.as_str(),
                "scheme": "tms",
                "projection": "EPSG:4326",
                "minzoom": z_min,
                "maxzoom": z_max,
                "bounds": [meta.bounds_4326.west, meta.bounds_4326.south, meta.bounds_4326.east, meta.bounds_4326.north],
                "verticalDatum": vdatum_label,
                "geoidOffsetMeters": geoid_off,
                "tiles": ["{z}/{x}/{y}.png"],
            });
            std::fs::write(
                cfg.output_dir.join("tilejson.json"),
                serde_json::to_string_pretty(&tj)?,
            )?;
        }
    }

    let levels = level_counts
        .into_iter()
        .rev()
        .map(|(zoom, (tiles_written, total_bytes))| LevelStats {
            zoom,
            tiles_written,
            total_vertices: 0,
            total_triangles: 0,
            total_bytes,
            error_threshold: 0.0,
        })
        .collect();

    Ok(PyramidStats {
        min_zoom: z_min,
        max_zoom: z_max,
        bounds: meta.bounds_4326,
        backend: format!("CPU ({} PNG heightmap)", encoding.as_str()),
        geoid_info,
        metadata_availability: None,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        peak_fifo_tiles: 0,
        interrupted: false,
        completed_supertiles: tiles.len(),
        total_supertiles: coords.len(),
        vrt: prepared_vrt,
        levels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_rgb_and_terrarium_roundtrip_heights() {
        for h in [-420.5_f32, 0.0, 48.2, 1842.7, 8848.8] {
            let rgb = encode_terrain_rgb(h);
            let dec = decode_terrain_rgb(rgb);
            assert!((dec - h).abs() <= 0.11, "terrain-rgb {h} -> {dec}");

            let tr = encode_terrarium(h);
            let tdec = decode_terrarium(tr);
            assert!((tdec - h).abs() <= 0.01, "terrarium {h} -> {tdec}");
        }
    }

    #[test]
    fn encodes_256x256_heightmap_png() {
        let side = 69usize;
        let grid = SuperTileGrid {
            side_samples: side,
            heights: vec![123.4_f32; side * side],
            valid: vec![1_u8; side * side],
        };
        let png = encode_supertile_heightmap_png(&grid, HeightmapEncoding::TerrainRgb).unwrap();
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
    }
}
