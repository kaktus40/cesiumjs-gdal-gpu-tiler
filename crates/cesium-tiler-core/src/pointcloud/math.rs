//! Coordinate helpers for the point-cloud pipeline (tile XY, bounds->region, ECEF transform).

use crate::tiling::GeoBounds;

/// Convert WGS84 lon/lat to slippy-map tile XY at zoom `z`.
pub(crate) fn lon_lat_to_tile_xy(lon: f64, lat: f64, z: u8) -> (u32, u32) {
    let n = (1u64 << z) as f64;
    let x = ((lon + 180.0) / 360.0 * n).floor() as u32;
    let lat_rad = lat.to_radians();
    let y = ((1.0 - lat_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n).floor() as u32;
    (x, y)
}

/// Convert a tile's geographic bounds + altitude range to an OGC 3D Tiles region.
pub(crate) fn bounds_to_region(b: &GeoBounds, min_z: f64, max_z: f64) -> [f64; 6] {
    [
        b.west.to_radians(),
        b.south.to_radians(),
        b.east.to_radians(),
        b.north.to_radians(),
        min_z,
        max_z,
    ]
}

/// Column-major 4x4 ECEF translation matrix placed on content leaf nodes.
pub(crate) fn tile_ecef_translation_transform(center: [f64; 3]) -> [f64; 16] {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, center[0], center[1],
        center[2], 1.0,
    ]
}
