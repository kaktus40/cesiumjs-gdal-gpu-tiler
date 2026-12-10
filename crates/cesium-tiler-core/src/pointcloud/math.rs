//! Coordinate helpers for the point-cloud pipeline (tile XY, bounds->region, ECEF transform).

use crate::tiling::GeoBounds;

/// Convert WGS84 lon/lat to slippy-map tile XY at zoom `z`.
pub(crate) fn lon_lat_to_tile_xy(lon: f64, lat: f64, z: u8) -> (u32, u32) {
    let nx = crate::tiling::TileCoord::nx(z);
    let ny = crate::tiling::TileCoord::ny(z);
    let tx = (((lon + 180.0) / 360.0) * nx as f64)
        .floor()
        .clamp(0.0, (nx - 1) as f64) as u32;
    let ty = (((lat + 90.0) / 180.0) * ny as f64)
        .floor()
        .clamp(0.0, (ny - 1) as f64) as u32;
    (tx, ty)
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
