//! Cesium Geodetic TMS tiling scheme (`EPSG:4326`, 2×1 tiles at zoom 0).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Number of vertices per side of a tile (64 intervals).
pub const TILE_GRID_SIZE: usize = 65;
/// Number of intervals (cells) per side of a tile.
pub const TILE_CELLS: usize = 64;
/// Halo pixels on each side of the 65×65 grid.
pub const TILE_HALO: usize = 2;
/// Total grid width/height including halo (`65 + 2*2 = 69`).
pub const HALO_GRID_SIZE: usize = TILE_GRID_SIZE + 2 * TILE_HALO;
/// Maximum vertices per tile (`65 * 65 = 4225`).
pub const TILE_VERTICES_MAX: usize = TILE_GRID_SIZE * TILE_GRID_SIZE;
/// Maximum triangles per tile (`64 * 64 * 2 = 8192`).
pub const TILE_TRIANGLES_MAX: usize = TILE_CELLS * TILE_CELLS * 2;

/// Geographic bounding box in EPSG:4326 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GeoBounds {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl GeoBounds {
    pub fn new(west: f64, south: f64, east: f64, north: f64) -> Self {
        Self {
            west,
            south,
            east,
            north,
        }
    }

    pub fn width_deg(&self) -> f64 {
        self.east - self.west
    }

    pub fn height_deg(&self) -> f64 {
        self.north - self.south
    }

    pub fn center(&self) -> (f64, f64) {
        (
            0.5 * (self.west + self.east),
            0.5 * (self.south + self.north),
        )
    }

    pub fn intersects(&self, other: &GeoBounds) -> bool {
        self.west < other.east
            && self.east > other.west
            && self.south < other.north
            && self.north > other.south
    }

    pub fn clamp_global(&self) -> Self {
        Self {
            west: self.west.clamp(-180.0, 180.0),
            south: self.south.clamp(-90.0, 90.0),
            east: self.east.clamp(-180.0, 180.0),
            north: self.north.clamp(-90.0, 90.0),
        }
    }

    /// Approximate local grid spacing `(dx_m, dy_m)` in meters at tile center latitude.
    pub fn sample_spacing_meters(&self) -> (f32, f32) {
        const R_EARTH: f64 = 6_378_137.0;
        let (_, lat_c) = self.center();
        let dlon_rad = (self.width_deg() / TILE_CELLS as f64).to_radians();
        let dlat_rad = (self.height_deg() / TILE_CELLS as f64).to_radians();
        let cos_lat = lat_c.to_radians().cos().abs().max(1e-4);
        let dx = (R_EARTH * cos_lat * dlon_rad) as f32;
        let dy = (R_EARTH * dlat_rad) as f32;
        (dx, dy)
    }
}

/// Cesium Geodetic TMS tile coordinate (`y = 0` at south pole, `2^(z+1)` cols × `2^z` rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TileCoord {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileCoord {
    pub fn new(z: u8, x: u32, y: u32) -> Self {
        Self { z, x, y }
    }

    /// Number of tiles along X (longitude) at zoom `z`: `2^(z+1)`.
    pub fn nx(z: u8) -> u32 {
        1u32 << (z as u32 + 1)
    }

    /// Number of tiles along Y (latitude) at zoom `z`: `2^z`.
    pub fn ny(z: u8) -> u32 {
        1u32 << (z as u32)
    }

    /// Angular span of one tile in degrees (`180 / 2^z`).
    pub fn tile_deg(z: u8) -> f64 {
        180.0 / (1u64 << (z as u64)) as f64
    }

    pub fn bounds(&self) -> GeoBounds {
        let deg = Self::tile_deg(self.z);
        let west = -180.0 + self.x as f64 * deg;
        let south = -90.0 + self.y as f64 * deg;
        GeoBounds {
            west,
            south,
            east: west + deg,
            north: south + deg,
        }
    }

    pub fn parent(&self) -> Option<TileCoord> {
        if self.z == 0 {
            None
        } else {
            Some(TileCoord {
                z: self.z - 1,
                x: self.x / 2,
                y: self.y / 2,
            })
        }
    }

    /// Returns the 4 children in quadrant order: `[SW(0,0), SE(1,0), NW(0,1), NE(1,1)]`.
    pub fn children(&self) -> [TileCoord; 4] {
        let cz = self.z + 1;
        let cx = self.x * 2;
        let cy = self.y * 2;
        [
            TileCoord::new(cz, cx, cy),
            TileCoord::new(cz, cx + 1, cy),
            TileCoord::new(cz, cx, cy + 1),
            TileCoord::new(cz, cx + 1, cy + 1),
        ]
    }

    pub fn rel_path(&self) -> PathBuf {
        PathBuf::from(format!("{}/{}/{}.terrain", self.z, self.x, self.y))
    }
}

/// Inclusive tile range matching Cesium `layer.json` `available` rectangle objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TileRange {
    pub start_x: u32,
    pub start_y: u32,
    pub end_x: u32,
    pub end_y: u32,
}

impl TileRange {
    pub fn width(&self) -> u32 {
        self.end_x - self.start_x + 1
    }

    pub fn height(&self) -> u32 {
        self.end_y - self.start_y + 1
    }

    pub fn count(&self) -> u64 {
        self.width() as u64 * self.height() as u64
    }

    pub fn iter(&self, z: u8) -> impl Iterator<Item = TileCoord> {
        let sx = self.start_x;
        let ex = self.end_x;
        let sy = self.start_y;
        let ey = self.end_y;
        (sy..=ey).flat_map(move |y| (sx..=ex).map(move |x| TileCoord::new(z, x, y)))
    }
}

/// Compute Cesium Geodetic TMS `z_max` from source pixel spacing in degrees.
///
/// Formula: `espacement(z) = 180 / (2^z * 64)`, so `z_max = ceil(log2(180 / (64 * pixel_deg)))`.
pub fn compute_max_zoom(pixel_size_deg: f64) -> u8 {
    if pixel_size_deg <= 0.0 || !pixel_size_deg.is_finite() {
        return 0;
    }
    let ratio = 180.0 / (TILE_CELLS as f64 * pixel_size_deg);
    if ratio <= 1.0 {
        0
    } else {
        ratio.log2().ceil().clamp(0.0, 22.0) as u8
    }
}

/// Compute inclusive tile range at zoom `z` covering `bounds`.
pub fn tiles_for_bounds(z: u8, bounds: &GeoBounds) -> TileRange {
    let clamped = bounds.clamp_global();
    let deg = TileCoord::tile_deg(z);
    let max_x = TileCoord::nx(z) - 1;
    let max_y = TileCoord::ny(z) - 1;
    let eps = 1e-12;

    let start_x = (((clamped.west + 180.0) / deg).floor().max(0.0) as u32).min(max_x);
    let end_x = ((((clamped.east - eps) + 180.0) / deg).floor().max(0.0) as u32)
        .min(max_x)
        .max(start_x);
    let start_y = (((clamped.south + 90.0) / deg).floor().max(0.0) as u32).min(max_y);
    let end_y = ((((clamped.north - eps) + 90.0) / deg).floor().max(0.0) as u32)
        .min(max_y)
        .max(start_y);

    TileRange {
        start_x,
        start_y,
        end_x,
        end_y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geodetic_zoom0_has_two_tiles() {
        assert_eq!(TileCoord::nx(0), 2);
        assert_eq!(TileCoord::ny(0), 1);
        let w = TileCoord::new(0, 0, 0).bounds();
        let e = TileCoord::new(0, 1, 0).bounds();
        assert_eq!(w, GeoBounds::new(-180.0, -90.0, 0.0, 90.0));
        assert_eq!(e, GeoBounds::new(0.0, -90.0, 180.0, 90.0));
    }

    #[test]
    fn max_zoom_matches_geodetic_spec() {
        // 15 arc-seconds = 1/240 deg -> 180 / (64 / 240) = 675 -> ceil(log2(675)) = 10
        assert_eq!(compute_max_zoom(15.0 / 3600.0), 10);
        // 30 arc-seconds = 1/120 deg -> 337.5 -> ceil(log2(337.5)) = 9
        assert_eq!(compute_max_zoom(30.0 / 3600.0), 9);
        // 1 arc-second -> 10125 -> ceil(log2(10125)) = 14
        assert_eq!(compute_max_zoom(1.0 / 3600.0), 14);
    }

    #[test]
    fn parent_children_roundtrip() {
        let p = TileCoord::new(5, 17, 11);
        for c in p.children() {
            assert_eq!(c.parent(), Some(p));
        }
    }
}
