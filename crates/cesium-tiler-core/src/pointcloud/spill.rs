//! Disk spill helpers for the point-cloud pipeline (64 ancestor-aligned shards).

use super::LasPoint;
use crate::pointcloud::io::{read_f64_le, read_u16_le, read_u32_le};
use crate::tiling::TileCoord;
use std::path::PathBuf;

pub(crate) const NUM_SHARDS: usize = 64;

pub(crate) struct SpillDirGuard(pub(crate) PathBuf);

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[inline]
pub(crate) fn ancestor_shard_index(coord: TileCoord, min_z: u8) -> usize {
    let dz = coord.z.saturating_sub(min_z);
    let ax = coord.x >> dz;
    let ay = coord.y >> dz;
    ((ax.wrapping_mul(73_856_093) ^ ay.wrapping_mul(19_349_663)) as usize) % NUM_SHARDS
}

#[inline]
pub(crate) fn encode_spill_record(buf: &mut Vec<u8>, coord: TileCoord, p: &LasPoint) {
    buf.push(coord.z);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&coord.x.to_le_bytes());
    buf.extend_from_slice(&coord.y.to_le_bytes());
    buf.extend_from_slice(&p.lon.to_le_bytes());
    buf.extend_from_slice(&p.lat.to_le_bytes());
    buf.extend_from_slice(&p.z_m.to_le_bytes());
    buf.extend_from_slice(&p.rgb);
    buf.push(p.classification);
    buf.extend_from_slice(&p.intensity.to_le_bytes());
    buf.push(p.return_number);
    buf.push(p.number_of_returns);
    buf.push(p.user_data);
    buf.extend_from_slice(&[0u8; 1]);
    buf.extend_from_slice(&p.point_source_id.to_le_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&p.gps_time.to_le_bytes());
}

#[inline]
pub(crate) fn decode_spill_record(b: &[u8]) -> (TileCoord, LasPoint) {
    let z = b[0];
    let tx = read_u32_le(&b[4..8]);
    let ty = read_u32_le(&b[8..12]);
    let lon = read_f64_le(&b[12..20]);
    let lat = read_f64_le(&b[20..28]);
    let z_m = read_f64_le(&b[28..36]);
    let rgb = [b[36], b[37], b[38]];
    let classification = b[39];
    let intensity = read_u16_le(&b[40..42]);
    let return_number = b[42];
    let number_of_returns = b[43];
    let user_data = b[44];
    let point_source_id = read_u16_le(&b[46..48]);
    let gps_time = read_f64_le(&b[56..64]);
    (
        TileCoord::new(z, tx, ty),
        LasPoint {
            lon,
            lat,
            z_m,
            rgb,
            classification,
            intensity,
            return_number,
            number_of_returns,
            user_data,
            point_source_id,
            gps_time,
        },
    )
}
