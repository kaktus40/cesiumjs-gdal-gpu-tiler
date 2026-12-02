//! Compact Morton FIFO checkpoint (`.imagery_checkpoint.bin`) for instant `--resume`
//! of imagery pyramids built from JPEG2000 / COG / GeoTIFF sources.
//!
//! Unlike the legacy `build-imagery --resume` path (which re-decodes every cached
//! z_st tile to rebuild the parent FIFO), this snapshot stores the FIFO directly.
//! At most a handful of 256×256 RGBA quads are alive per zoom level, so the whole
//! file stays under ~2 MiB and is written atomically in a few milliseconds.
//!
//! The format is intentionally versioned (`IMCKPT01`) and validated against the
//! current pyramid parameters; a stale or mismatched checkpoint is ignored by the
//! caller, which then falls back to the historical MBTiles-scan resume path.

use crate::tiling::TileCoord;
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"IMCKPT01";

#[derive(Debug, Clone)]
pub struct ImageryLevelSnapshot {
    pub zoom: u8,
    pub tiles_written: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ImageryFifoEntry {
    pub coord: TileCoord,
    pub arrived: u8,
    pub quads: [Option<Vec<u8>>; 4],
}

#[derive(Debug, Clone)]
pub struct ImageryCheckpoint {
    pub z_min: u8,
    pub z_max: u8,
    pub st_depth: u8,
    pub tile_size: u16,
    /// 0 = WebMercator, 1 = Geodetic.
    pub scheme: u8,
    /// 0 = webp, 1 = jpg, 2 = png.
    pub format: u8,
    pub quality: u8,
    pub total_supertiles: u64,
    pub next_idx: u64,
    pub levels: Vec<ImageryLevelSnapshot>,
    pub fifo: Vec<Vec<ImageryFifoEntry>>,
}

fn w8(w: &mut impl Write, v: u8) -> Result<()> {
    Ok(w.write_all(&[v])?)
}
fn w16(w: &mut impl Write, v: u16) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}
fn w32(w: &mut impl Write, v: u32) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}
fn w64(w: &mut impl Write, v: u64) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}

fn r8(r: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}
fn r16(r: &mut impl Read) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}
fn r32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn r64(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

impl ImageryCheckpoint {
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let mut buf = Vec::with_capacity(2 * 1024 * 1024);
        buf.write_all(MAGIC)?;
        w8(&mut buf, self.z_min)?;
        w8(&mut buf, self.z_max)?;
        w8(&mut buf, self.st_depth)?;
        w16(&mut buf, self.tile_size)?;
        w8(&mut buf, self.scheme)?;
        w8(&mut buf, self.format)?;
        w8(&mut buf, self.quality)?;
        w64(&mut buf, self.total_supertiles)?;
        w64(&mut buf, self.next_idx)?;

        w32(&mut buf, self.levels.len() as u32)?;
        for l in &self.levels {
            w8(&mut buf, l.zoom)?;
            w64(&mut buf, l.tiles_written)?;
            w64(&mut buf, l.total_bytes)?;
        }

        for map in &self.fifo {
            w32(&mut buf, map.len() as u32)?;
            for e in map {
                w8(&mut buf, e.coord.z)?;
                w32(&mut buf, e.coord.x)?;
                w32(&mut buf, e.coord.y)?;
                w8(&mut buf, e.arrived)?;
                for q in &e.quads {
                    match q {
                        None => w8(&mut buf, 0)?,
                        Some(bytes) => {
                            w8(&mut buf, 1)?;
                            w32(&mut buf, bytes.len() as u32)?;
                            buf.write_all(bytes)?;
                        }
                    }
                }
            }
        }

        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, &buf)
            .with_context(|| format!("Failed to write imagery checkpoint '{}'", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("Failed to rename imagery checkpoint '{}'", path.display()))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("Failed to read imagery checkpoint '{}'", path.display()))?;
        let mut cur = Cursor::new(data);
        let mut magic = [0u8; 8];
        cur.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(anyhow!(
                "Invalid imagery checkpoint magic in '{}'",
                path.display()
            ));
        }

        let z_min = r8(&mut cur)?;
        let z_max = r8(&mut cur)?;
        let st_depth = r8(&mut cur)?;
        let tile_size = r16(&mut cur)?;
        let scheme = r8(&mut cur)?;
        let format = r8(&mut cur)?;
        let quality = r8(&mut cur)?;
        let total_supertiles = r64(&mut cur)?;
        let next_idx = r64(&mut cur)?;

        let n_levels = r32(&mut cur)? as usize;
        let mut levels = Vec::with_capacity(n_levels);
        for _ in 0..n_levels {
            levels.push(ImageryLevelSnapshot {
                zoom: r8(&mut cur)?,
                tiles_written: r64(&mut cur)?,
                total_bytes: r64(&mut cur)?,
            });
        }

        let mut fifo = Vec::with_capacity(n_levels);
        for _ in 0..n_levels {
            let n = r32(&mut cur)? as usize;
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let z = r8(&mut cur)?;
                let x = r32(&mut cur)?;
                let y = r32(&mut cur)?;
                let arrived = r8(&mut cur)?;
                let mut quads = [None, None, None, None];
                for q in &mut quads {
                    if r8(&mut cur)? != 0 {
                        let len = r32(&mut cur)? as usize;
                        let mut bytes = vec![0u8; len];
                        cur.read_exact(&mut bytes)?;
                        *q = Some(bytes);
                    }
                }
                entries.push(ImageryFifoEntry {
                    coord: TileCoord::new(z, x, y),
                    arrived,
                    quads,
                });
            }
            fifo.push(entries);
        }

        Ok(Self {
            z_min,
            z_max,
            st_depth,
            tile_size,
            scheme,
            format,
            quality,
            total_supertiles,
            next_idx,
            levels,
            fifo,
        })
    }
}

/// Restored FIFO state per zoom level: `(arrived_mask, 4_quad_buffers)`.
pub type RestoredFifoLevel = HashMap<TileCoord, (u8, [Option<Vec<u8>>; 4])>;

/// Convert a serialized FIFO snapshot back into the live hash-map representation.
pub fn fifo_from_snapshot(snapshot: &[Vec<ImageryFifoEntry>]) -> Vec<RestoredFifoLevel> {
    snapshot
        .iter()
        .map(|entries| {
            let mut map = HashMap::with_capacity(entries.len());
            for e in entries {
                map.insert(e.coord, (e.arrived, e.quads.clone()));
            }
            map
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_round_trip_preserves_fifo_quads() {
        let path = std::env::temp_dir().join(format!("imagery_ckpt_{}.bin", std::process::id()));
        let ckpt = ImageryCheckpoint {
            z_min: 0,
            z_max: 14,
            st_depth: 3,
            tile_size: 256,
            scheme: 0,
            format: 0,
            quality: 80,
            total_supertiles: 188_995,
            next_idx: 37_720,
            levels: vec![ImageryLevelSnapshot {
                zoom: 14,
                tiles_written: 37_613,
                total_bytes: 400_000_000,
            }],
            fifo: vec![vec![ImageryFifoEntry {
                coord: TileCoord::new(13, 4_096, 3_072),
                arrived: 2,
                quads: [
                    Some(vec![7u8; 256 * 256 * 4]),
                    None,
                    Some(vec![9u8; 256 * 256 * 4]),
                    None,
                ],
            }]],
        };
        ckpt.save_atomic(&path).unwrap();
        let loaded = ImageryCheckpoint::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        assert_eq!(loaded.next_idx, 37_720);
        assert_eq!(loaded.total_supertiles, 188_995);
        assert_eq!(loaded.levels[0].tiles_written, 37_613);
        assert_eq!(loaded.fifo[0].len(), 1);
        assert_eq!(loaded.fifo[0][0].arrived, 2);
        assert!(loaded.fifo[0][0].quads[0]
            .as_ref()
            .is_some_and(|q| q.len() == 256 * 256 * 4));
        assert!(loaded.fifo[0][0].quads[1].is_none());
    }
}
