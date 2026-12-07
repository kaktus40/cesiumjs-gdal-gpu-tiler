//! Async SQLite/MBTiles + directory tile sink (`ImagerySink`) and bottom-up FIFO quad
//! propagation with crash-safe checkpointing (`propagate_imagery_fifo`).

use super::codec::downsample_quad_rgba;
use super::{
    encode_rgba_tile, ImageryLevelStats, ImageryScheme, ImageryTileFormat, IMAGERY_BATCH_BYTES,
    IMAGERY_BATCH_TILES,
};
use crate::imagery_checkpoint::{ImageryCheckpoint, ImageryFifoEntry, ImageryLevelSnapshot};
use crate::storage::OutputFormat;
use crate::tiling::TileCoord;
use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, sync_channel, SyncSender};
use std::thread::JoinHandle;

pub(super) enum ImgSinkCmd {
    WriteBatch(Vec<(TileCoord, Vec<u8>)>),
    Flush(mpsc::Sender<Result<()>>),
    WriteMeta(Vec<(String, String)>, mpsc::Sender<Result<()>>),
    Shutdown(mpsc::Sender<Result<()>>),
}

pub(super) enum ImagerySink {
    Dir {
        root: PathBuf,
        ext: &'static str,
    },
    Sqlite {
        tx: Option<SyncSender<ImgSinkCmd>>,
        worker: Option<JoinHandle<()>>,
    },
}

impl ImagerySink {
    pub(super) fn open(
        output: &Path,
        format: OutputFormat,
        ext: &'static str,
    ) -> Result<(Self, PathBuf, Option<PathBuf>)> {
        match format {
            OutputFormat::Dir => {
                std::fs::create_dir_all(output)?;
                Ok((
                    Self::Dir {
                        root: output.to_path_buf(),
                        ext,
                    },
                    output.to_path_buf(),
                    None,
                ))
            }
            OutputFormat::Sqlite => {
                let (db_path, work_dir) = if output
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| {
                        e.eq_ignore_ascii_case("mbtiles")
                            || e.eq_ignore_ascii_case("sqlite")
                            || e.eq_ignore_ascii_case("db")
                    }) {
                    let parent = output
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."));
                    std::fs::create_dir_all(parent)?;
                    let stem = output
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("imagery");
                    (output.to_path_buf(), parent.join(format!(".{stem}_work")))
                } else {
                    std::fs::create_dir_all(output)?;
                    (output.join("imagery.mbtiles"), output.to_path_buf())
                };
                std::fs::create_dir_all(&work_dir)?;

                let conn = Connection::open(&db_path).with_context(|| {
                    format!("Failed to open imagery MBTiles '{}'", db_path.display())
                })?;
                conn.execute_batch(
                    "
                    PRAGMA page_size = 4096;
                    PRAGMA journal_mode = WAL;
                    PRAGMA synchronous = NORMAL;
                    PRAGMA temp_store = MEMORY;
                    PRAGMA cache_size = -262144;
                    PRAGMA wal_autocheckpoint = 4000;
                    CREATE TABLE IF NOT EXISTS metadata (
                        name TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS tiles (
                        zoom_level INTEGER NOT NULL,
                        tile_column INTEGER NOT NULL,
                        tile_row INTEGER NOT NULL,
                        tile_data BLOB NOT NULL,
                        PRIMARY KEY (zoom_level, tile_column, tile_row)
                    );
                    ",
                )?;

                let (tx, rx) = sync_channel::<ImgSinkCmd>(16);
                let worker = std::thread::Builder::new()
                    .name("imagery-sqlite-writer".to_string())
                    .spawn(move || {
                        let mut conn = conn;
                        let mut pending: Vec<(TileCoord, Vec<u8>)> =
                            Vec::with_capacity(IMAGERY_BATCH_TILES);
                        let mut pending_bytes = 0usize;
                        let mut sticky_err: Option<String> = None;

                        let flush = |conn: &mut Connection,
                                     pending: &mut Vec<(TileCoord, Vec<u8>)>,
                                     pending_bytes: &mut usize|
                         -> Result<()> {
                            if pending.is_empty() {
                                return Ok(());
                            }
                            pending.sort_unstable_by_key(|(c, _)| (c.z, c.x, c.y));
                            let tx = conn.transaction()?;
                            {
                                let mut stmt = tx.prepare_cached(
                                    "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                                     VALUES (?1, ?2, ?3, ?4)",
                                )?;
                                for (c, d) in pending.iter() {
                                    stmt.execute(params![
                                        c.z as i64,
                                        c.x as i64,
                                        c.y as i64,
                                        d.as_slice()
                                    ])?;
                                }
                            }
                            tx.commit()?;
                            pending.clear();
                            *pending_bytes = 0;
                            Ok(())
                        };

                        while let Ok(cmd) = rx.recv() {
                            match cmd {
                                ImgSinkCmd::WriteBatch(batch) => {
                                    if sticky_err.is_some() {
                                        continue;
                                    }
                                    for (c, d) in batch {
                                        pending_bytes += d.len();
                                        pending.push((c, d));
                                    }
                                    if pending.len() >= IMAGERY_BATCH_TILES
                                        || pending_bytes >= IMAGERY_BATCH_BYTES
                                    {
                                        if let Err(e) = flush(&mut conn, &mut pending, &mut pending_bytes)
                                        {
                                            sticky_err = Some(format!("{e:#}"));
                                        }
                                    }
                                }
                                ImgSinkCmd::Flush(reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes)
                                    };
                                    let _ = reply.send(res);
                                }
                                ImgSinkCmd::WriteMeta(entries, reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes)
                                            .and_then(|()| {
                                                let tx = conn.transaction()?;
                                                {
                                                    let mut stmt = tx.prepare_cached(
                                                        "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                                                    )?;
                                                    for (k, v) in entries {
                                                        stmt.execute(params![k, v])?;
                                                    }
                                                }
                                                tx.commit()?;
                                                let _ = conn.execute_batch(
                                                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                                                );
                                                Ok(())
                                            })
                                    };
                                    let _ = reply.send(res);
                                }
                                ImgSinkCmd::Shutdown(reply) => {
                                    let res = if let Some(ref e) = sticky_err {
                                        Err(anyhow!("Imagery SQLite error: {e}"))
                                    } else {
                                        flush(&mut conn, &mut pending, &mut pending_bytes).map(
                                            |()| {
                                                let _ = conn.execute_batch(
                                                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                                                );
                                            },
                                        )
                                    };
                                    let _ = reply.send(res);
                                    break;
                                }
                            }
                        }
                        let _ = flush(&mut conn, &mut pending, &mut pending_bytes);
                    })?;

                Ok((
                    Self::Sqlite {
                        tx: Some(tx),
                        worker: Some(worker),
                    },
                    work_dir,
                    Some(db_path),
                ))
            }
        }
    }

    pub(super) fn write_batch(&mut self, tiles: Vec<(TileCoord, Vec<u8>)>) -> Result<()> {
        if tiles.is_empty() {
            return Ok(());
        }
        match self {
            Self::Dir { root, ext } => {
                tiles
                    .par_iter()
                    .try_for_each(|(coord, data)| -> Result<()> {
                        let dest =
                            root.join(format!("{}/{}/{}.{}", coord.z, coord.x, coord.y, ext));
                        if let Some(p) = dest.parent() {
                            std::fs::create_dir_all(p)?;
                        }
                        let tmp = dest.with_extension(format!("{ext}.tmp"));
                        std::fs::write(&tmp, data)?;
                        std::fs::rename(&tmp, &dest)?;
                        Ok(())
                    })
            }
            Self::Sqlite { tx, .. } => tx
                .as_ref()
                .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                .send(ImgSinkCmd::WriteBatch(tiles))
                .map_err(|_| anyhow!("Imagery SQLite writer thread terminated")),
        }
    }

    /// Force pending SQLite tiles to disk. Called before every FIFO checkpoint so
    /// `--resume` never sees a checkpoint ahead of the committed MBTiles state.
    pub(super) fn flush(&mut self) -> Result<()> {
        match self {
            Self::Dir { .. } => Ok(()),
            Self::Sqlite { tx, .. } => {
                let (rtx, rrx) = mpsc::channel();
                tx.as_ref()
                    .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                    .send(ImgSinkCmd::Flush(rtx))
                    .map_err(|_| anyhow!("Imagery SQLite writer thread terminated"))?;
                rrx.recv()
                    .map_err(|_| anyhow!("Imagery SQLite writer terminated before reply"))?
            }
        }
    }

    pub(super) fn write_metadata(
        &mut self,
        entries: Vec<(String, String)>,
        tms_xml: &str,
    ) -> Result<()> {
        match self {
            Self::Dir { root, .. } => {
                let tmp = root.join("tilemapresource.xml.tmp");
                let dst = root.join("tilemapresource.xml");
                std::fs::write(&tmp, tms_xml)?;
                std::fs::rename(&tmp, &dst)?;
                Ok(())
            }
            Self::Sqlite { tx, .. } => {
                let (rtx, rrx) = mpsc::channel();
                tx.as_ref()
                    .ok_or_else(|| anyhow!("Imagery SQLite writer closed"))?
                    .send(ImgSinkCmd::WriteMeta(entries, rtx))
                    .map_err(|_| anyhow!("Imagery SQLite writer thread terminated"))?;
                rrx.recv()
                    .map_err(|_| anyhow!("Imagery SQLite writer terminated before reply"))?
            }
        }
    }
}

impl Drop for ImagerySink {
    fn drop(&mut self) {
        if let Self::Sqlite { tx, worker } = self {
            if let Some(sender) = tx.take() {
                let (rtx, rrx) = mpsc::channel();
                if sender.send(ImgSinkCmd::Shutdown(rtx)).is_ok() {
                    let _ = rrx.recv();
                }
            }
            if let Some(h) = worker.take() {
                let _ = h.join();
            }
        }
    }
}

/// Generate a standard OSGeo TMS `tilemapresource.xml` directly consumable by CesiumJS
pub(super) struct ImgFifoSlot {
    pub(super) quads: [Option<Vec<u8>>; 4],
    pub(super) arrived: u8,
}

#[inline]
pub(super) fn imagery_scheme_code(scheme: ImageryScheme) -> u8 {
    match scheme {
        ImageryScheme::WebMercator => 0,
        ImageryScheme::Geodetic => 1,
    }
}

#[inline]
pub(super) fn imagery_format_code(format: ImageryTileFormat) -> u8 {
    match format.ext() {
        "webp" => 0,
        "jpg" => 1,
        _ => 2,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_imagery_checkpoint(
    path: &Path,
    z_min: u8,
    z_max: u8,
    st_depth: usize,
    tile_size: u32,
    scheme: ImageryScheme,
    format: ImageryTileFormat,
    quality: u8,
    total_supertiles: usize,
    next_idx: usize,
    level_stats: &[ImageryLevelStats],
    fifo: &[HashMap<TileCoord, ImgFifoSlot>],
) -> Result<()> {
    let levels = level_stats
        .iter()
        .map(|s| ImageryLevelSnapshot {
            zoom: s.zoom,
            tiles_written: s.tiles_written,
            total_bytes: s.total_bytes,
        })
        .collect();
    let snapshot = fifo
        .iter()
        .map(|map| {
            map.iter()
                .map(|(&coord, slot)| ImageryFifoEntry {
                    coord,
                    arrived: slot.arrived,
                    quads: slot.quads.clone(),
                })
                .collect()
        })
        .collect();
    ImageryCheckpoint {
        z_min,
        z_max,
        st_depth: st_depth as u8,
        tile_size: tile_size as u16,
        scheme: imagery_scheme_code(scheme),
        format: imagery_format_code(format),
        quality,
        total_supertiles: total_supertiles as u64,
        next_idx: next_idx as u64,
        levels,
        fifo: snapshot,
    }
    .save_atomic(path)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn propagate_imagery_fifo(
    st_coord: TileCoord,
    root_rgba: Option<Vec<u8>>,
    z_min: u8,
    tile_size: usize,
    tile_format: ImageryTileFormat,
    quality: u8,
    expected_maps: &[HashMap<TileCoord, u8>],
    fifo: &mut [HashMap<TileCoord, ImgFifoSlot>],
    level_stats: &mut [ImageryLevelStats],
    sink: &mut ImagerySink,
) -> Result<()> {
    let mut cur_coord = st_coord;
    let mut cur_rgba = root_rgba;
    while cur_coord.z > z_min {
        let parent = cur_coord.parent().unwrap();
        let q_idx = ((cur_coord.y & 1) as usize) * 2 + (cur_coord.x & 1) as usize;
        let expected = *expected_maps[parent.z as usize].get(&parent).unwrap_or(&4);
        let arrived = {
            let slot = fifo[parent.z as usize]
                .entry(parent)
                .or_insert_with(|| ImgFifoSlot {
                    quads: [None, None, None, None],
                    arrived: 0,
                });
            slot.quads[q_idx] = cur_rgba;
            slot.arrived += 1;
            slot.arrived
        };
        if arrived < expected {
            break;
        }
        let completed = fifo[parent.z as usize].remove(&parent).unwrap();
        let parent_rgba = downsample_quad_rgba(
            [
                &completed.quads[0],
                &completed.quads[1],
                &completed.quads[2],
                &completed.quads[3],
            ],
            tile_size,
        );
        if let Some(ref buf) = parent_rgba {
            let encoded = encode_rgba_tile(buf, tile_size, tile_format, quality)?;
            level_stats[parent.z as usize].tiles_written += 1;
            level_stats[parent.z as usize].total_bytes += encoded.len() as u64;
            sink.write_batch(vec![(parent, encoded)])?;
        }
        cur_rgba = parent_rgba;
        cur_coord = parent;
    }
    Ok(())
}
