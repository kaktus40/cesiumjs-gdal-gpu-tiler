//! Compact polygon spill serialization and scanline rasterization for MNH pyramids.
//!
//! Rasterizes 2D vegetation polygons (outer ring + optional interior holes) onto either:
//! - a `69×69` South-to-North `SuperTileGrid` halo (for `quantized-mesh-1.0` RTIN meshing), or
//! - a `256×256` North-to-South heightmap grid (for `TerrainRGB` / `Terrarium` PNG tiles).

use crate::imagery::{encode_rgba_tile, encode_rgba_webp_lossless, ImageryTileFormat};
use crate::rtin_cpu::halo_idx;
use crate::terrain_rgb::{encode_terrain_rgb, encode_terrarium, HeightmapEncoding};
use crate::tiling::{GeoBounds, HALO_GRID_SIZE};
use anyhow::Result;
use std::io::{Read, Write};

/// Pixel width/height of `TerrainRGB` / `Terrarium` PNG tiles.
pub const MNH_TILE_PX: usize = 256;

/// Overview aggregation mode when downsampling `2×2` child heightmap tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MnhOverviewMode {
    /// Preserve maximum canopy height across the `2×2` footprint (recommended for MNH).
    #[default]
    Max,
    /// Average canopy height across the `2×2` footprint.
    Mean,
}

/// Compact in-memory and spillable representation of a single polygon with height above ground.
#[derive(Debug, Clone)]
pub struct MnhPolygon {
    /// Minimum longitude in degrees (WGS84).
    pub min_lon: f64,
    /// Minimum latitude in degrees (WGS84).
    pub min_lat: f64,
    /// Maximum longitude in degrees (WGS84).
    pub max_lon: f64,
    /// Maximum latitude in degrees (WGS84).
    pub max_lat: f64,
    /// Height above ground in meters.
    pub height_m: f32,
    /// Rings in WGS84 `(lon, lat)` degrees (`rings[0]` = exterior, `rings[1..]` = holes).
    pub rings: Vec<Vec<(f64, f64)>>,
}

impl MnhPolygon {
    /// Construct a polygon from rings and height, computing its bounding box.
    /// Returns `None` if the exterior ring has fewer than 3 vertices.
    pub fn from_rings(rings: Vec<Vec<(f64, f64)>>, height_m: f32) -> Option<Self> {
        let outer = rings.first()?;
        if outer.len() < 3 || !height_m.is_finite() || height_m <= 0.0 {
            return None;
        }
        let mut min_lon = f64::INFINITY;
        let mut min_lat = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        for &(lon, lat) in outer {
            if lon.is_finite() && lat.is_finite() {
                min_lon = min_lon.min(lon);
                min_lat = min_lat.min(lat);
                max_lon = max_lon.max(lon);
                max_lat = max_lat.max(lat);
            }
        }
        if !min_lon.is_finite() || !max_lon.is_finite() {
            return None;
        }
        Some(Self {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
            height_m,
            rings,
        })
    }

    /// Return `true` if this polygon's bounding box overlaps `bounds`.
    #[inline]
    pub fn intersects_bounds(&self, bounds: &GeoBounds) -> bool {
        self.max_lon >= bounds.west
            && self.min_lon <= bounds.east
            && self.max_lat >= bounds.south
            && self.min_lat <= bounds.north
    }

    /// Serialize this polygon together with its target macro-cell `(mx, my)` into a binary stream.
    pub fn write_record<W: Write>(&self, w: &mut W, mx: u32, my: u32) -> Result<()> {
        w.write_all(&mx.to_le_bytes())?;
        w.write_all(&my.to_le_bytes())?;
        w.write_all(&self.min_lon.to_le_bytes())?;
        w.write_all(&self.min_lat.to_le_bytes())?;
        w.write_all(&self.max_lon.to_le_bytes())?;
        w.write_all(&self.max_lat.to_le_bytes())?;
        w.write_all(&self.height_m.to_le_bytes())?;
        let n_rings = self.rings.len() as u32;
        w.write_all(&n_rings.to_le_bytes())?;
        for ring in &self.rings {
            let n_pts = ring.len() as u32;
            w.write_all(&n_pts.to_le_bytes())?;
            for &(lon, lat) in ring {
                w.write_all(&lon.to_le_bytes())?;
                w.write_all(&lat.to_le_bytes())?;
            }
        }
        Ok(())
    }

    /// Read the next `(mx, my, MnhPolygon)` record from a binary stream, returning `None` at EOF.
    pub fn read_record<R: Read>(r: &mut R) -> Result<Option<(u32, u32, Self)>> {
        let mut hdr = [0u8; 48];
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mx = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let my = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let min_lon = f64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let min_lat = f64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let max_lon = f64::from_le_bytes(hdr[24..32].try_into().unwrap());
        let max_lat = f64::from_le_bytes(hdr[32..40].try_into().unwrap());
        let height_m = f32::from_le_bytes(hdr[40..44].try_into().unwrap());
        let n_rings = u32::from_le_bytes(hdr[44..48].try_into().unwrap()) as usize;

        let mut rings = Vec::with_capacity(n_rings);
        let mut u32_buf = [0u8; 4];
        let mut pt_buf = [0u8; 16];
        for _ in 0..n_rings {
            r.read_exact(&mut u32_buf)?;
            let n_pts = u32::from_le_bytes(u32_buf) as usize;
            let mut ring = Vec::with_capacity(n_pts);
            for _ in 0..n_pts {
                r.read_exact(&mut pt_buf)?;
                let lon = f64::from_le_bytes(pt_buf[0..8].try_into().unwrap());
                let lat = f64::from_le_bytes(pt_buf[8..16].try_into().unwrap());
                ring.push((lon, lat));
            }
            rings.push(ring);
        }

        Ok(Some((
            mx,
            my,
            Self {
                min_lon,
                min_lat,
                max_lon,
                max_lat,
                height_m,
                rings,
            },
        )))
    }
}

/// Scanline-fill `polys` onto an arbitrary `(cols × rows)` grid where sample `(c, r)` has
/// geographic coordinate `(lon0 + c * d_lon, lat0 + r * d_lat)`.
#[allow(clippy::too_many_arguments)]
fn scanline_rasterize(
    polys: &[&MnhPolygon],
    cols: usize,
    rows: usize,
    lon0: f64,
    d_lon: f64,
    lat0: f64,
    d_lat: f64,
    grid: &mut [f32],
) {
    let min_grid_lon = lon0.min(lon0 + (cols.saturating_sub(1)) as f64 * d_lon);
    let max_grid_lon = lon0.max(lon0 + (cols.saturating_sub(1)) as f64 * d_lon);
    let min_grid_lat = lat0.min(lat0 + (rows.saturating_sub(1)) as f64 * d_lat);
    let max_grid_lat = lat0.max(lat0 + (rows.saturating_sub(1)) as f64 * d_lat);

    let mut xs: Vec<f64> = Vec::with_capacity(32);

    for poly in polys {
        if poly.max_lon < min_grid_lon
            || poly.min_lon > max_grid_lon
            || poly.max_lat < min_grid_lat
            || poly.min_lat > max_grid_lat
        {
            continue;
        }
        let h = poly.height_m;
        for r in 0..rows {
            let y = lat0 + r as f64 * d_lat;
            if y < poly.min_lat || y > poly.max_lat {
                continue;
            }
            xs.clear();
            for ring in &poly.rings {
                let n = ring.len();
                if n < 2 {
                    continue;
                }
                for i in 0..n {
                    let (x0, y0) = ring[i];
                    let (x1, y1) = ring[(i + 1) % n];
                    if (y0 <= y && y1 > y) || (y1 <= y && y0 > y) {
                        let t = (y - y0) / (y1 - y0);
                        xs.push(x0 + t * (x1 - x0));
                    }
                }
            }
            if xs.len() < 2 {
                continue;
            }
            xs.sort_unstable_by(|a, b| a.total_cmp(b));
            let row_base = r * cols;
            for &[x_start, x_end] in xs.as_chunks::<2>().0 {
                if x_end < min_grid_lon || x_start > max_grid_lon {
                    continue;
                }
                let c0_f = ((x_start - lon0) / d_lon).ceil();
                let c1_f = ((x_end - lon0) / d_lon).floor();
                let c0 = (c0_f.max(0.0) as usize).min(cols);
                let c1 = (c1_f.max(-1.0) as isize).min(cols as isize - 1);
                if c1 >= c0 as isize {
                    for c in c0..=(c1 as usize) {
                        let idx = row_base + c;
                        if h > grid[idx] {
                            grid[idx] = h;
                        }
                    }
                }
            }
        }
    }
}

/// Rasterize `polys` onto a `69×69` South-to-North RTIN halo grid (`x, y ∈ [-2..=66]`,
/// matching `rtin_cpu::halo_idx`).
pub fn rasterize_polygons_halo_69(polys: &[&MnhPolygon], bounds: &GeoBounds) -> Vec<f32> {
    let mut grid = vec![0.0_f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
    let d_lon = (bounds.east - bounds.west) / 64.0;
    let d_lat = (bounds.north - bounds.south) / 64.0;
    let lon0 = bounds.west - 2.0 * d_lon;
    let lat0 = bounds.south - 2.0 * d_lat;

    scanline_rasterize(
        polys,
        HALO_GRID_SIZE,
        HALO_GRID_SIZE,
        lon0,
        d_lon,
        lat0,
        d_lat,
        &mut grid,
    );

    // Ensure halo_idx convention matches (y=-2..=66 row-major):
    debug_assert_eq!(halo_idx(-2, -2), 0);
    grid
}

/// Rasterize `polys` onto a `256×256` North-to-South heightmap grid (`py=0` is North).
pub fn rasterize_polygons_256(polys: &[&MnhPolygon], bounds: &GeoBounds) -> Vec<f32> {
    let mut grid = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];
    let d_lon = (bounds.east - bounds.west) / (MNH_TILE_PX - 1) as f64;
    let d_lat = -(bounds.north - bounds.south) / (MNH_TILE_PX - 1) as f64;
    scanline_rasterize(
        polys,
        MNH_TILE_PX,
        MNH_TILE_PX,
        bounds.west,
        d_lon,
        bounds.north,
        d_lat,
        &mut grid,
    );
    grid
}

fn encode_heightmap_rgba(rgba: &[u8], tile_format: ImageryTileFormat) -> Result<Vec<u8>> {
    match tile_format {
        ImageryTileFormat::Webp => encode_rgba_webp_lossless(rgba, MNH_TILE_PX, MNH_TILE_PX),
        _ => encode_rgba_tile(rgba, MNH_TILE_PX, ImageryTileFormat::Png, 100),
    }
}

/// Pre-encode a uniform `0.0 m` 256×256 tile so empty tiles require zero re-encoding.
pub fn encode_uniform_zero_tile(
    encoding: HeightmapEncoding,
    tile_format: ImageryTileFormat,
) -> Result<Vec<u8>> {
    let rgb = match encoding {
        HeightmapEncoding::TerrainRgb => encode_terrain_rgb(0.0),
        HeightmapEncoding::Terrarium => encode_terrarium(0.0),
    };
    let mut rgba = Vec::with_capacity(MNH_TILE_PX * MNH_TILE_PX * 4);
    for _ in 0..(MNH_TILE_PX * MNH_TILE_PX) {
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    encode_heightmap_rgba(&rgba, tile_format)
}

/// Encode a `256×256` heightmap grid into a `TerrainRGB` or `Terrarium` PNG or lossless WebP tile.
pub fn encode_heightmap_256_tile(
    heights: &[f32],
    encoding: HeightmapEncoding,
    tile_format: ImageryTileFormat,
    zero_tile: &[u8],
) -> Result<Vec<u8>> {
    if heights.iter().all(|&h| h == 0.0) {
        return Ok(zero_tile.to_vec());
    }
    let mut rgba = vec![0u8; MNH_TILE_PX * MNH_TILE_PX * 4];
    for (i, &h) in heights.iter().enumerate() {
        let rgb = match encoding {
            HeightmapEncoding::TerrainRgb => encode_terrain_rgb(h),
            HeightmapEncoding::Terrarium => encode_terrarium(h),
        };
        let dst = i * 4;
        rgba[dst] = rgb[0];
        rgba[dst + 1] = rgb[1];
        rgba[dst + 2] = rgb[2];
        rgba[dst + 3] = 255;
    }
    encode_heightmap_rgba(&rgba, tile_format)
}

/// Downsample four `256×256` child heightmaps (`[SW, SE, NW, NE]`) into one `256×256` parent.
/// Note: rows are North-to-South (`py=0` is North), so `NW`/`NE` occupy `py in 0..128` and
/// `SW`/`SE` occupy `py in 128..256`.
pub fn downsample_256(children: [&[f32]; 4], mode: MnhOverviewMode) -> Vec<f32> {
    let mut out = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];
    for py in 0..MNH_TILE_PX {
        let qy = if py < 128 { 1 } else { 0 }; // 1 = North (NW/NE), 0 = South (SW/SE)
        let ly = (py % 128) * 2;
        for px in 0..MNH_TILE_PX {
            let qx = if px < 128 { 0 } else { 1 };
            let lx = (px % 128) * 2;
            let child = children[qy * 2 + qx];
            let a = child[ly * MNH_TILE_PX + lx];
            let b = child[ly * MNH_TILE_PX + lx + 1];
            let c = child[(ly + 1) * MNH_TILE_PX + lx];
            let d = child[(ly + 1) * MNH_TILE_PX + lx + 1];
            out[py * MNH_TILE_PX + px] = match mode {
                MnhOverviewMode::Max => a.max(b).max(c).max(d),
                MnhOverviewMode::Mean => 0.25 * (a + b + c + d),
            };
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn add_base_dem_grid(
    grid: &mut [f32],
    cols: usize,
    rows: usize,
    lon0: f64,
    d_lon: f64,
    lat0: f64,
    d_lat: f64,
    mut sample: impl FnMut(f64, f64) -> Option<f64>,
) {
    for r in 0..rows {
        let lat = lat0 + r as f64 * d_lat;
        let row_base = r * cols;
        for c in 0..cols {
            let lon = lon0 + c as f64 * d_lon;
            if let Some(z) = sample(lon, lat) {
                if z.is_finite() {
                    grid[row_base + c] += z as f32;
                }
            }
        }
    }
}

/// Add base DEM elevation (meters) onto a `69×69` South-to-North RTIN halo grid (`MNT + MNH = MNS`).
pub fn add_base_dem_halo_69(
    grid: &mut [f32],
    bounds: &GeoBounds,
    sample: impl FnMut(f64, f64) -> Option<f64>,
) {
    let d_lon = (bounds.east - bounds.west) / 64.0;
    let d_lat = (bounds.north - bounds.south) / 64.0;
    add_base_dem_grid(
        grid,
        HALO_GRID_SIZE,
        HALO_GRID_SIZE,
        bounds.west - 2.0 * d_lon,
        d_lon,
        bounds.south - 2.0 * d_lat,
        d_lat,
        sample,
    );
}

/// Add base DEM elevation (meters) onto a `256×256` North-to-South heightmap grid (`MNT + MNH = MNS`).
pub fn add_base_dem_256(
    grid: &mut [f32],
    bounds: &GeoBounds,
    sample: impl FnMut(f64, f64) -> Option<f64>,
) {
    let d_lon = (bounds.east - bounds.west) / (MNH_TILE_PX - 1) as f64;
    let d_lat = -(bounds.north - bounds.south) / (MNH_TILE_PX - 1) as f64;
    add_base_dem_grid(
        grid,
        MNH_TILE_PX,
        MNH_TILE_PX,
        bounds.west,
        d_lon,
        bounds.north,
        d_lat,
        sample,
    );
}
