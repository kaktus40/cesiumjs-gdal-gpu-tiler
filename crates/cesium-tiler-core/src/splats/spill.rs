//! Out-of-core 64-shard binary disk spill management for bounded-RAM splat tiling.
//!
//! Responsibilities:
//! - Maps `(lon, lat)` onto Cesium `EPSG:4326` quadtree tile coordinates.
//! - Routes splats to one of 64 ancestor-aligned spill shards so Pass 2 can load and
//!   merge an entire spatial subtree independently with strictly bounded heap RAM.
//! - Guarantees automatic cleanup of temporary `.splat_spill_*` scratch directories via RAII.

use super::glb::SplatTileRecord;
use crate::tiling::TileCoord;
use std::path::PathBuf;

/// Number of ancestor-aligned out-of-core disk shards used during streaming ingestion.
pub(super) const NUM_SHARDS: usize = 64;

/// RAII cleanup guard removing the temporary disk spill directory on normal exit or panic.
pub(super) struct SpillDirGuard(pub(super) PathBuf);

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Compute Cesium `EPSG:4326` geodetic TMS `(tx, ty)` tile coordinates at zoom `z`.
#[inline]
pub(super) fn tile_coord_for_lonlat(lon: f64, lat: f64, z: u8) -> (u32, u32) {
    let ny = 1u32 << z;
    let nx = ny << 1;
    let tx = (((lon + 180.0) / 360.0) * nx as f64)
        .floor()
        .clamp(0.0, (nx - 1) as f64) as u32;
    let ty = (((lat + 90.0) / 180.0) * ny as f64)
        .floor()
        .clamp(0.0, (ny - 1) as f64) as u32;
    (tx, ty)
}

/// Hash a tile coordinate's root-level ancestor at `min_z` into `0..NUM_SHARDS`, ensuring every
/// child leaf of a coarse parent lands in the exact same spill file for Pass 2 LOD aggregation.
#[inline]
pub(super) fn ancestor_shard_index(coord: TileCoord, min_z: u8) -> usize {
    let dz = coord.z.saturating_sub(min_z);
    let ax = coord.x >> dz;
    let ay = coord.y >> dz;
    ((ax.wrapping_mul(73_856_093) ^ ay.wrapping_mul(19_349_663)) as usize) % NUM_SHARDS
}

/// Return the fixed binary byte width (`92 + 12 * sh_rest_len`) of one spilled splat record
/// (84 legacy bytes + 8 bytes for the cached WGS84 altitude).
#[inline]
pub(super) fn spill_record_byte_len(sh_rest_len: usize) -> usize {
    92 + sh_rest_len * 12
}

/// Serialize `(coord, rec)` into a compact little-endian spill record inside `buf`.
pub(super) fn write_spill_record(
    buf: &mut Vec<u8>,
    coord: TileCoord,
    rec: &SplatTileRecord,
    sh_rest_len: usize,
) {
    buf.push(coord.z);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&coord.x.to_le_bytes());
    buf.extend_from_slice(&coord.y.to_le_bytes());
    for v in rec.ecef {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for v in rec.scale {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for v in rec.rot_ecef {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf.extend_from_slice(&rec.opacity.to_le_bytes());
    for v in rec.sh_dc {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf.extend_from_slice(&rec.importance.to_le_bytes());
    buf.extend_from_slice(&rec.alt.to_le_bytes());
    for i in 0..sh_rest_len {
        let t = rec.sh_rest.get(i).copied().unwrap_or([0.0; 3]);
        for v in t {
            buf.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// Deserialize a fixed-stride slice created by [`write_spill_record`] back into `(TileCoord, SplatTileRecord)`.
pub(super) fn read_spill_record(b: &[u8], sh_rest_len: usize) -> (TileCoord, SplatTileRecord) {
    let z = b[0];
    let tx = u32::from_le_bytes(b[4..8].try_into().unwrap());
    let ty = u32::from_le_bytes(b[8..12].try_into().unwrap());
    let f64_at = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let f32_at = |o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let ecef = [f64_at(12), f64_at(20), f64_at(28)];
    let scale = [f32_at(36), f32_at(40), f32_at(44)];
    let rot_ecef = [f32_at(48), f32_at(52), f32_at(56), f32_at(60)];
    let opacity = f32_at(64);
    let sh_dc = [f32_at(68), f32_at(72), f32_at(76)];
    let importance = f32_at(80);
    let alt = f64::from_le_bytes(b[84..92].try_into().unwrap());
    let mut sh_rest = Vec::with_capacity(sh_rest_len);
    for i in 0..sh_rest_len {
        let o = 92 + i * 12;
        sh_rest.push([f32_at(o), f32_at(o + 4), f32_at(o + 8)]);
    }
    (
        TileCoord::new(z, tx, ty),
        SplatTileRecord {
            ecef,
            alt,
            scale,
            rot_ecef,
            opacity,
            sh_dc,
            sh_rest,
            importance,
        },
    )
}
