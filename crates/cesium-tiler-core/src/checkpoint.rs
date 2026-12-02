//! Compact Morton FIFO checkpointing (`.tin_checkpoint.bin`) for instant, zero-recomputation
//! `--resume` after `Ctrl-C` or power interruption.
//!
//! Because Morton (Z-order) traversal keeps at most ~3 waiting sibling slots per zoom level,
//! the entire pyramid state fits in ~200–500 KiB and writes atomically in < 1 ms!

use crate::gpu::HALO_STRIDE;
use crate::pyramid::LevelStats;
use crate::storage::AvailableTracker;
use crate::tiling::{TileCoord, TILE_VERTICES_MAX};
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"TINCKPT1";

pub struct CheckpointPayload {
    pub h_halo: Vec<f32>,
    pub e_res: Vec<f32>,
}

pub struct CheckpointSlot {
    pub quads: [Option<CheckpointPayload>; 4],
    pub arrived: u8,
}

pub struct PyramidCheckpoint {
    pub z_min: u8,
    pub z_max: u8,
    pub st_depth: u8,
    pub total_supertiles: u64,
    pub next_supertile_idx: usize,
    pub peak_fifo_tiles: usize,
    pub level_stats: Vec<LevelStats>,
    pub available: Vec<AvailableTracker>,
    pub fifo: Vec<HashMap<TileCoord, CheckpointSlot>>,
}

fn write_u8(w: &mut impl Write, v: u8) -> Result<()> {
    Ok(w.write_all(&[v])?)
}
fn write_u32(w: &mut impl Write, v: u32) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}
fn write_u64(w: &mut impl Write, v: u64) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}
fn write_f32(w: &mut impl Write, v: f32) -> Result<()> {
    Ok(w.write_all(&v.to_le_bytes())?)
}

fn read_u8(r: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}
fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_u64(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn read_f32(r: &mut impl Read) -> Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}

impl PyramidCheckpoint {
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let mut buf = Vec::with_capacity(256 * 1024);
        buf.write_all(MAGIC)?;
        write_u8(&mut buf, self.z_min)?;
        write_u8(&mut buf, self.z_max)?;
        write_u8(&mut buf, self.st_depth)?;
        write_u64(&mut buf, self.total_supertiles)?;
        write_u64(&mut buf, self.next_supertile_idx as u64)?;
        write_u64(&mut buf, self.peak_fifo_tiles as u64)?;

        let num_levels = (self.z_max as usize) + 1;
        write_u32(&mut buf, num_levels as u32)?;
        for z in 0..num_levels {
            let st = &self.level_stats[z];
            write_u8(&mut buf, st.zoom)?;
            write_u64(&mut buf, st.tiles_written)?;
            write_u64(&mut buf, st.total_vertices)?;
            write_u64(&mut buf, st.total_triangles)?;
            write_u64(&mut buf, st.total_bytes)?;
            write_f32(&mut buf, st.error_threshold)?;

            let rows = self.available[z].rows();
            write_u32(&mut buf, rows.len() as u32)?;
            for (&y, spans) in rows {
                write_u32(&mut buf, y)?;
                write_u32(&mut buf, spans.len() as u32)?;
                for &(sx, ex) in spans {
                    write_u32(&mut buf, sx)?;
                    write_u32(&mut buf, ex)?;
                }
            }
        }

        // Write FIFO maps
        for map in self.fifo.iter().take(num_levels) {
            write_u32(&mut buf, map.len() as u32)?;
            for (coord, slot) in map {
                write_u8(&mut buf, coord.z)?;
                write_u32(&mut buf, coord.x)?;
                write_u32(&mut buf, coord.y)?;
                write_u8(&mut buf, slot.arrived)?;
                for q in &slot.quads {
                    match q {
                        None => write_u8(&mut buf, 0)?,
                        Some(p) => {
                            write_u8(&mut buf, 1)?;
                            buf.write_all(bytemuck::cast_slice(&p.h_halo))?;
                            buf.write_all(bytemuck::cast_slice(&p.e_res))?;
                        }
                    }
                }
            }
        }

        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, &buf)
            .with_context(|| format!("Failed to write checkpoint '{}'", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("Failed to rename checkpoint '{}'", path.display()))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("Failed to read checkpoint '{}'", path.display()))?;
        let mut cur = std::io::Cursor::new(data);
        let mut magic = [0u8; 8];
        cur.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(anyhow!("Invalid checkpoint magic in '{}'", path.display()));
        }

        let z_min = read_u8(&mut cur)?;
        let z_max = read_u8(&mut cur)?;
        let st_depth = read_u8(&mut cur)?;
        let total_supertiles = read_u64(&mut cur)?;
        let next_supertile_idx = read_u64(&mut cur)? as usize;
        let peak_fifo_tiles = read_u64(&mut cur)? as usize;

        let num_levels = read_u32(&mut cur)? as usize;
        let mut level_stats = Vec::with_capacity(num_levels);
        let mut available = Vec::with_capacity(num_levels);

        for _ in 0..num_levels {
            let zoom = read_u8(&mut cur)?;
            let tiles_written = read_u64(&mut cur)?;
            let total_vertices = read_u64(&mut cur)?;
            let total_triangles = read_u64(&mut cur)?;
            let total_bytes = read_u64(&mut cur)?;
            let error_threshold = read_f32(&mut cur)?;
            level_stats.push(LevelStats {
                zoom,
                tiles_written,
                total_vertices,
                total_triangles,
                total_bytes,
                error_threshold,
            });

            let n_rows = read_u32(&mut cur)? as usize;
            let mut tr = AvailableTracker::default();
            for _ in 0..n_rows {
                let y = read_u32(&mut cur)?;
                let n_spans = read_u32(&mut cur)? as usize;
                for _ in 0..n_spans {
                    let sx = read_u32(&mut cur)?;
                    let ex = read_u32(&mut cur)?;
                    tr.insert_span(y, sx, ex);
                }
            }
            available.push(tr);
        }

        let mut fifo = Vec::with_capacity(num_levels);
        for _ in 0..num_levels {
            let n_entries = read_u32(&mut cur)? as usize;
            let mut map = HashMap::with_capacity(n_entries);
            for _ in 0..n_entries {
                let cz = read_u8(&mut cur)?;
                let cx = read_u32(&mut cur)?;
                let cy = read_u32(&mut cur)?;
                let arrived = read_u8(&mut cur)?;
                let mut quads: [Option<CheckpointPayload>; 4] = [None, None, None, None];
                for q in &mut quads {
                    let present = read_u8(&mut cur)?;
                    if present != 0 {
                        let mut h_bytes = vec![0u8; HALO_STRIDE * 4];
                        let mut e_bytes = vec![0u8; TILE_VERTICES_MAX * 4];
                        cur.read_exact(&mut h_bytes)?;
                        cur.read_exact(&mut e_bytes)?;
                        let h_halo = bytemuck::cast_slice::<u8, f32>(&h_bytes).to_vec();
                        let e_res = bytemuck::cast_slice::<u8, f32>(&e_bytes).to_vec();
                        *q = Some(CheckpointPayload { h_halo, e_res });
                    }
                }
                map.insert(
                    TileCoord::new(cz, cx, cy),
                    CheckpointSlot { quads, arrived },
                );
            }
            fifo.push(map);
        }

        Ok(Self {
            z_min,
            z_max,
            st_depth,
            total_supertiles,
            next_supertile_idx,
            peak_fifo_tiles,
            level_stats,
            available,
            fifo,
        })
    }
}
