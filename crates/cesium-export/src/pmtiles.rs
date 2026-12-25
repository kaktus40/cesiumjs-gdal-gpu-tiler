//! Streaming PMTiles v3 archive writer (`cesium-export --to-pmtiles`) supporting both
//! SQLite/MBTiles and `.tar` / `.tar.gz` inputs, with optional `--shards N` splitting
//! and `<stem>.shards.json` manifest generation.

use crate::gunzip_bytes;
use crate::mysql_pyramid::{for_each_tar_entry, parse_tile_tar_path, parse_tms_xml_meta};
use crate::sharding::{
    json_escape, shard_output_path, strip_output_ext, write_shards_manifest, ShardRecord,
};
use anyhow::{anyhow, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const HEADER_SIZE: usize = 127;
const MAX_ROOT_DIR_BYTES: usize = 16_384 - HEADER_SIZE;

#[derive(Clone, Copy)]
struct DirEntry {
    tile_id: u64,
    offset: u64,
    length: u32,
    run_length: u32,
}

/// Convert `(z, x, y)` to a PMTiles v3 Hilbert-curve `tile_id`.
///
/// Coordinates are masked to `z` bits (`x & (2^z - 1)`, `y & (2^z - 1)`) before the
/// curve walk, matching the official PMTiles reader/writer semantics (`zxyToTileId` in
/// the reference implementations). This is required for Cesium's global-geodetic
/// tiling scheme, where `x` legitimately spans `[0, 2^(z+1))` (two tiles at zoom 0):
/// Paris tiles have `x >= 2^z`, and readers resolve them through the masked id, so the
/// writer must store payloads under that same id. Off-range coordinates therefore map
/// deterministically onto their in-range masked counterpart (`x` modulo `2^z`).
///
/// Regression note (2026-12-11): commit `c8cdfdb` replaced the historical unbounded
/// subtraction `tx = n - 1 - tx` with `saturating_sub`, which collapses every
/// `x >= 2^z` tile onto a handful of ids (decoded `x` constant per zoom: 1023/2047/4095)
/// because the subtraction saturates to 0 mid-walk. Restoring the masked convention
/// (equivalent to wrapping subtraction within `z` bits) fixes retrieval at the
/// announced coordinates without changing subtileset URIs.
pub(crate) fn zxy_to_tile_id(z: u8, x: u32, y: u32) -> u64 {
    if z == 0 {
        return 0;
    }
    let acc = ((1u64 << (2 * z as u32)) - 1) / 3;
    let n = 1u64 << z;
    let mask = n - 1;
    let mut tx = u64::from(x) & mask;
    let mut ty = u64::from(y) & mask;
    let mut d: u64 = 0;
    let mut s = n / 2;
    while s > 0 {
        let rx = u64::from((tx & s) > 0);
        let ry = u64::from((ty & s) > 0);
        d += s * s * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                tx = mask - tx;
                ty = mask - ty;
            }
            std::mem::swap(&mut tx, &mut ty);
        }
        s /= 2;
    }
    acc + d
}

fn write_varint(out: &mut Vec<u8>, mut val: u64) {
    while val >= 0x80 {
        out.push(((val & 0x7F) as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

fn gzip_slice(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(
        Vec::with_capacity(data.len() / 2 + 64),
        Compression::default(),
    );
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

fn encode_directory(entries: &[DirEntry]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(entries.len() * 6 + 8);
    write_varint(&mut raw, entries.len() as u64);

    let mut last_id = 0u64;
    for e in entries {
        write_varint(&mut raw, e.tile_id - last_id);
        last_id = e.tile_id;
    }
    for e in entries {
        write_varint(&mut raw, e.run_length as u64);
    }
    for e in entries {
        write_varint(&mut raw, e.length as u64);
    }
    for (i, e) in entries.iter().enumerate() {
        let contiguous = i > 0
            && e.run_length > 0
            && entries[i - 1].run_length > 0
            && e.offset == entries[i - 1].offset + entries[i - 1].length as u64;
        if contiguous {
            write_varint(&mut raw, 0);
        } else {
            write_varint(&mut raw, e.offset + 1);
        }
    }
    raw
}

fn build_directories(entries: &[DirEntry]) -> Result<(Vec<u8>, Vec<u8>)> {
    if entries.is_empty() {
        let empty = gzip_slice(&encode_directory(&[]))?;
        return Ok((empty, Vec::new()));
    }

    let root_gz = gzip_slice(&encode_directory(entries))?;
    if root_gz.len() <= MAX_ROOT_DIR_BYTES {
        return Ok((root_gz, Vec::new()));
    }

    let mut leaf_size = 4096usize;
    loop {
        let mut leaf_buf = Vec::new();
        let mut root_entries = Vec::new();
        for chunk in entries.chunks(leaf_size) {
            let leaf_gz = gzip_slice(&encode_directory(chunk))?;
            let offset = leaf_buf.len() as u64;
            let length = leaf_gz.len() as u32;
            leaf_buf.extend_from_slice(&leaf_gz);
            root_entries.push(DirEntry {
                tile_id: chunk[0].tile_id,
                offset,
                length,
                run_length: 0,
            });
        }
        let root_gz = gzip_slice(&encode_directory(&root_entries))?;
        if root_gz.len() <= MAX_ROOT_DIR_BYTES || leaf_size >= entries.len() {
            return Ok((root_gz, leaf_buf));
        }
        leaf_size *= 2;
    }
}

struct ShardAccumulator {
    final_path: PathBuf,
    tmp_tiles_path: PathBuf,
    tiles_writer: BufWriter<File>,
    tile_offset: u64,
    entries: Vec<DirEntry>,
    min_z: u8,
    max_z: u8,
    has_gzip_tile: bool,
    has_raw_tile: bool,
    tile_type: u8,
}

impl ShardAccumulator {
    fn open(final_path: PathBuf) -> Result<Self> {
        let mut tmp_name = final_path.as_os_str().to_os_string();
        tmp_name.push(".tiles.tmp");
        let tmp_tiles_path = PathBuf::from(tmp_name);
        let file = File::create(&tmp_tiles_path)?;
        Ok(Self {
            final_path,
            tmp_tiles_path,
            tiles_writer: BufWriter::with_capacity(1024 * 1024, file),
            tile_offset: 0,
            entries: Vec::new(),
            min_z: u8::MAX,
            max_z: 0,
            has_gzip_tile: false,
            has_raw_tile: false,
            tile_type: 0,
        })
    }

    fn push_tile(&mut self, z: i64, x: i64, y: i64, data: &[u8], tile_type: u8) -> Result<()> {
        let zu8 = u8::try_from(z).map_err(|_| anyhow!("Zoom {z} out of PMTiles range"))?;
        let xu32 = u32::try_from(x).map_err(|_| anyhow!("X {x} out of PMTiles range"))?;
        let yu32 = u32::try_from(y).map_err(|_| anyhow!("Y {y} out of PMTiles range"))?;
        let len = u32::try_from(data.len()).map_err(|_| anyhow!("Tile exceeds 4 GiB"))?;

        if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
            self.has_gzip_tile = true;
        } else {
            self.has_raw_tile = true;
        }
        if self.tile_type == 0 && tile_type != 0 {
            self.tile_type = tile_type;
        }

        self.tiles_writer.write_all(data)?;
        self.entries.push(DirEntry {
            tile_id: zxy_to_tile_id(zu8, xu32, yu32),
            offset: self.tile_offset,
            length: len,
            run_length: 1,
        });
        self.tile_offset += len as u64;
        self.min_z = self.min_z.min(zu8);
        self.max_z = self.max_z.max(zu8);
        Ok(())
    }

    fn finish(mut self, metadata_json: &str) -> Result<(u64, PathBuf)> {
        self.tiles_writer.flush()?;
        drop(self.tiles_writer);

        self.entries.sort_unstable_by_key(|e| e.tile_id);
        let tile_count = self.entries.len() as u64;
        let (root_gz, leaf_buf) = build_directories(&self.entries)?;
        let meta_gz = gzip_slice(metadata_json.as_bytes())?;

        let root_offset = HEADER_SIZE as u64;
        let root_len = root_gz.len() as u64;
        let meta_offset = root_offset + root_len;
        let meta_len = meta_gz.len() as u64;
        let leaf_offset = meta_offset + meta_len;
        let leaf_len = leaf_buf.len() as u64;
        let tile_data_offset = leaf_offset + leaf_len;
        let tile_data_bytes = self.tile_offset;

        let tile_compression = if self.has_gzip_tile && !self.has_raw_tile {
            2u8
        } else {
            1u8
        };
        let min_z = if tile_count == 0 { 0 } else { self.min_z };
        let max_z = if tile_count == 0 { 0 } else { self.max_z };

        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..7].copy_from_slice(b"PMTiles");
        hdr[7] = 3;
        hdr[8..16].copy_from_slice(&root_offset.to_le_bytes());
        hdr[16..24].copy_from_slice(&root_len.to_le_bytes());
        hdr[24..32].copy_from_slice(&meta_offset.to_le_bytes());
        hdr[32..40].copy_from_slice(&meta_len.to_le_bytes());
        hdr[40..48].copy_from_slice(&leaf_offset.to_le_bytes());
        hdr[48..56].copy_from_slice(&leaf_len.to_le_bytes());
        hdr[56..64].copy_from_slice(&tile_data_offset.to_le_bytes());
        hdr[64..72].copy_from_slice(&tile_data_bytes.to_le_bytes());
        hdr[72..80].copy_from_slice(&tile_count.to_le_bytes());
        hdr[80..88].copy_from_slice(&tile_count.to_le_bytes());
        hdr[88..96].copy_from_slice(&tile_count.to_le_bytes());
        hdr[96] = 1; // clustered = true
        hdr[97] = 2; // internal_compression = gzip
        hdr[98] = tile_compression;
        hdr[99] = self.tile_type;
        hdr[100] = min_z;
        hdr[101] = max_z;
        // Default France/global E7 bounds (-180..180, -85..85); exact bounds are in JSON metadata
        hdr[102..106].copy_from_slice(&(-180_000_000i32).to_le_bytes());
        hdr[106..110].copy_from_slice(&(-850_000_000i32).to_le_bytes());
        hdr[110..114].copy_from_slice(&(180_000_000i32).to_le_bytes());
        hdr[114..118].copy_from_slice(&(850_000_000i32).to_le_bytes());
        hdr[118] = min_z;
        hdr[119..123].copy_from_slice(&(20_000_000i32).to_le_bytes());
        hdr[123..127].copy_from_slice(&(460_000_000i32).to_le_bytes());

        let mut tmp_name = self.final_path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_final = PathBuf::from(tmp_name);
        {
            let mut out = BufWriter::with_capacity(1024 * 1024, File::create(&tmp_final)?);
            out.write_all(&hdr)?;
            out.write_all(&root_gz)?;
            out.write_all(&meta_gz)?;
            out.write_all(&leaf_buf)?;

            let mut tiles_in =
                BufReader::with_capacity(1024 * 1024, File::open(&self.tmp_tiles_path)?);
            let mut copy_buf = vec![0u8; 1024 * 1024];
            loop {
                let n = tiles_in.read(&mut copy_buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&copy_buf[..n])?;
            }
            out.flush()?;
        }
        let _ = std::fs::remove_file(&self.tmp_tiles_path);
        std::fs::rename(&tmp_final, &self.final_path)?;
        Ok((tile_count, self.final_path))
    }
}

struct ShardedPmtilesWriters {
    base_path: PathBuf,
    shards: Vec<ShardAccumulator>,
    metadata: BTreeMap<String, String>,
    subtilesets: BTreeMap<String, Vec<u8>>,
    zoom_ranges: BTreeMap<i64, (i64, i64, i64, i64)>,
    unpack_meta_json: bool,
}

impl ShardedPmtilesWriters {
    fn open(base_path: &Path, shard_count: usize, unpack_meta_json: bool) -> Result<Self> {
        let count = shard_count.max(1);
        if let Some(parent) = base_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut shards = Vec::with_capacity(count);
        for i in 0..count {
            shards.push(ShardAccumulator::open(shard_output_path(
                base_path, i, count,
            ))?);
        }
        Ok(Self {
            base_path: base_path.to_path_buf(),
            shards,
            metadata: BTreeMap::new(),
            subtilesets: BTreeMap::new(),
            zoom_ranges: BTreeMap::new(),
            unpack_meta_json,
        })
    }

    fn add_metadata(&mut self, k: &str, v: &str) {
        self.metadata.insert(k.to_string(), v.to_string());
    }

    fn add_subtileset(&mut self, uri: &str, blob: &[u8]) -> Result<()> {
        let raw = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
            gunzip_bytes(blob)?
        } else {
            blob.to_vec()
        };
        self.subtilesets.insert(uri.to_string(), raw);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn add_tile(
        &mut self,
        z: i64,
        x: i64,
        y: i64,
        blob: &[u8],
        gunzip: bool,
        is_imagery: bool,
        tile_type: u8,
    ) -> Result<()> {
        let owned;
        let data: &[u8] =
            if !is_imagery && gunzip && blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                owned = gunzip_bytes(blob)?;
                &owned
            } else {
                blob
            };
        self.zoom_ranges
            .entry(z)
            .and_modify(|(x0, x1, y0, y1)| {
                *x0 = (*x0).min(x);
                *x1 = (*x1).max(x);
                *y0 = (*y0).min(y);
                *y1 = (*y1).max(y);
            })
            .or_insert((x, x, y, y));
        let idx = (x.rem_euclid(self.shards.len() as i64)) as usize;
        self.shards[idx].push_tile(z, x, y, data, tile_type)
    }

    fn write_meta_sqlite(&self) -> Result<String> {
        let (stem, _) = strip_output_ext(&self.base_path);
        let meta_name = format!("{stem}_meta.sqlite");
        let meta_path = match self.base_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(&meta_name),
            _ => PathBuf::from(&meta_name),
        };
        let mut tmp_name = meta_path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        let _ = std::fs::remove_file(&tmp);

        let conn = Connection::open(&tmp)?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE subtilesets (uri TEXT PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE tile_bounds (
                 uri TEXT PRIMARY KEY,
                 west_deg REAL NOT NULL,
                 south_deg REAL NOT NULL,
                 east_deg REAL NOT NULL,
                 north_deg REAL NOT NULL,
                 min_h REAL NOT NULL,
                 max_h REAL NOT NULL,
                 volume_kind TEXT NOT NULL,
                 volume_json TEXT NOT NULL
             );
             CREATE INDEX idx_tile_bounds_bbox ON tile_bounds (west_deg, south_deg, east_deg, north_deg);",
        )?;
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt_m = tx.prepare("INSERT INTO metadata (name, value) VALUES (?1, ?2)")?;
            for (k, v) in &self.metadata {
                stmt_m.execute(params![k, v])?;
            }
            let mut stmt_s = tx.prepare("INSERT INTO subtilesets (uri, data) VALUES (?1, ?2)")?;
            let mut stmt_b = tx.prepare(
                "INSERT OR REPLACE INTO tile_bounds (uri, west_deg, south_deg, east_deg, north_deg, min_h, max_h, volume_kind, volume_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let mut leaf_bounds = Vec::new();
            if let Some(ts_json) = self.metadata.get("tileset.json") {
                extract_leaf_bounds_from_json(ts_json, &mut leaf_bounds);
            }
            for (uri, val) in &self.subtilesets {
                let gz = gzip_slice(val.as_slice())?;
                stmt_s.execute(params![uri, gz])?;
                if let Ok(text) = std::str::from_utf8(val) {
                    extract_leaf_bounds_from_json(text, &mut leaf_bounds);
                }
            }
            for lb in leaf_bounds {
                stmt_b.execute(params![
                    lb.uri,
                    lb.west_deg,
                    lb.south_deg,
                    lb.east_deg,
                    lb.north_deg,
                    lb.min_h,
                    lb.max_h,
                    lb.volume_kind,
                    lb.volume_json
                ])?;
            }
        }
        tx.commit()?;
        drop(conn);
        std::fs::rename(&tmp, &meta_path)?;
        Ok(meta_name)
    }

    fn build_metadata_json(&self, include_full: bool) -> String {
        if !include_full {
            return "{}".to_string();
        }
        let mut json = String::from("{");
        let mut first = true;
        for (k, v) in &self.metadata {
            if !first {
                json.push(',');
            }
            first = false;
            json.push_str(&format!("\"{}\":\"{}\"", json_escape(k), json_escape(v)));
        }
        if !self.subtilesets.is_empty() {
            // Keep UTF-8 subtilesets out of the single PMTiles JSON blob when large; binary .subtree
            // files and large JSONs are served from <stem>_meta.sqlite / <stem>_meta/.
            let utf8_entries: Vec<(&str, &str)> = self
                .subtilesets
                .iter()
                .filter_map(|(uri, bytes)| {
                    std::str::from_utf8(bytes)
                        .ok()
                        .map(|text| (uri.as_str(), text))
                })
                .collect();
            let total_sub_bytes: usize = utf8_entries.iter().map(|(_, v)| v.len()).sum();
            if !utf8_entries.is_empty() && total_sub_bytes <= 256 * 1024 {
                if !first {
                    json.push(',');
                }
                json.push_str("\"subtilesets\":{");
                for (i, (uri, val)) in utf8_entries.iter().enumerate() {
                    if i > 0 {
                        json.push(',');
                    }
                    json.push_str(&format!(
                        "\"{}\":\"{}\"",
                        json_escape(uri),
                        json_escape(val)
                    ));
                }
                json.push('}');
            }
        }
        json.push('}');
        json
    }

    fn unpack_meta_dir(&self) -> Result<(String, Option<String>)> {
        let (stem, _) = strip_output_ext(&self.base_path);
        let meta_dir_name = format!("{stem}_meta");
        let meta_dir = match self.base_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(&meta_dir_name),
            _ => PathBuf::from(&meta_dir_name),
        };
        write_unpacked_meta_files(
            &meta_dir,
            self.metadata.get("tileset.json").map(String::as_str),
            self.subtilesets
                .iter()
                .map(|(u, b)| (u.as_str(), b.as_slice())),
        )?;
        let tileset_json_rel = if self.metadata.contains_key("tileset.json") {
            Some(format!("{meta_dir_name}/tileset.json"))
        } else {
            None
        };

        Ok((meta_dir_name, tileset_json_rel))
    }

    /// Ensure terrain `layer.json` (and top-level PMTiles metadata) always carries normalized
    /// `bounds`, `minzoom`, `maxzoom`, `scheme: "tms"`, `projection: "EPSG:4326"`, and `available`.
    fn normalize_terrain_layer_json(&mut self) {
        let Some(orig_layer) = self.metadata.get("layer.json").cloned() else {
            return;
        };
        let min_z = self.zoom_ranges.keys().next().copied().unwrap_or(0);
        let max_z = self.zoom_ranges.keys().next_back().copied().unwrap_or(0);
        let bounds_str = if let Some(b) = self.metadata.get("bounds") {
            format!("[{b}]")
        } else if let Some(&(x0, x1, y0, y1)) = self.zoom_ranges.get(&max_z) {
            let cols = 2.0_f64 * (1_u64 << (max_z.clamp(0, 30) as u32)) as f64;
            let rows = (1_u64 << (max_z.clamp(0, 30) as u32)) as f64;
            let w = -180.0 + (x0 as f64 / cols) * 360.0;
            let e = -180.0 + ((x1 + 1) as f64 / cols) * 360.0;
            let s = -90.0 + (y0 as f64 / rows) * 180.0;
            let n = -90.0 + ((y1 + 1) as f64 / rows) * 180.0;
            self.metadata
                .entry("bounds".to_string())
                .or_insert_with(|| format!("{w:.6},{s:.6},{e:.6},{n:.6}"));
            format!("[{w:.6},{s:.6},{e:.6},{n:.6}]")
        } else {
            "[-180,-90,180,90]".to_string()
        };

        self.metadata
            .entry("scheme".to_string())
            .or_insert_with(|| "tms".to_string());
        self.metadata
            .entry("projection".to_string())
            .or_insert_with(|| "EPSG:4326".to_string());
        self.metadata
            .entry("minzoom".to_string())
            .or_insert_with(|| min_z.to_string());
        self.metadata
            .entry("maxzoom".to_string())
            .or_insert_with(|| max_z.to_string());

        let trimmed = orig_layer.trim();
        let Some(prefix) = trimmed.strip_suffix('}') else {
            return;
        };
        let mut extra = String::new();
        if !trimmed.contains("\"scheme\"") {
            extra.push_str(",\"scheme\":\"tms\"");
        }
        if !trimmed.contains("\"projection\"") {
            extra.push_str(",\"projection\":\"EPSG:4326\"");
        }
        if !trimmed.contains("\"minzoom\"") {
            extra.push_str(&format!(",\"minzoom\":{min_z}"));
        }
        if !trimmed.contains("\"maxzoom\"") {
            extra.push_str(&format!(",\"maxzoom\":{max_z}"));
        }
        if !trimmed.contains("\"bounds\"") {
            extra.push_str(&format!(",\"bounds\":{bounds_str}"));
        }
        if !trimmed.contains("\"verticalDatum\"") {
            extra.push_str(",\"verticalDatum\":\"WGS84\"");
        }
        if !trimmed.contains("\"geoidOffsetMeters\"") {
            extra.push_str(",\"geoidOffsetMeters\":0.0");
        }
        if !trimmed.contains("\"available\"") && !self.zoom_ranges.is_empty() {
            use std::fmt::Write as _;
            extra.push_str(",\"available\":[");
            for z in 0..=max_z {
                if z > 0 {
                    extra.push(',');
                }
                if let Some(&(x0, x1, y0, y1)) = self.zoom_ranges.get(&z) {
                    let _ = write!(
                        extra,
                        "[{{\"startX\":{x0},\"startY\":{y0},\"endX\":{x1},\"endY\":{y1}}}]"
                    );
                } else {
                    extra.push_str("[]");
                }
            }
            extra.push(']');
        }
        if !extra.is_empty() {
            let mut updated = prefix.trim_end().to_string();
            if updated == "{" {
                updated.push_str(extra.trim_start_matches(','));
            } else {
                updated.push_str(&extra);
            }
            updated.push('}');
            self.metadata.insert("layer.json".to_string(), updated);
        }
    }

    fn finish(mut self) -> Result<u64> {
        self.normalize_terrain_layer_json();
        let count = self.shards.len();
        let meta_sqlite = if !self.subtilesets.is_empty() {
            Some(self.write_meta_sqlite()?)
        } else {
            None
        };
        let (meta_dir_rel, tileset_json_rel) = if self.unpack_meta_json
            && (self.metadata.contains_key("tileset.json") || !self.subtilesets.is_empty())
        {
            let (dir_rel, ts_rel) = self.unpack_meta_dir()?;
            (Some(dir_rel), ts_rel)
        } else {
            (None, None)
        };
        let meta_full = self.build_metadata_json(true);
        let mut total = 0u64;
        let mut records = Vec::with_capacity(count);

        for (i, acc) in self.shards.into_iter().enumerate() {
            let meta = if i == 0 { &meta_full } else { "{}" };
            let (tiles, final_path) = acc.finish(meta)?;
            total += tiles;
            let (stem, _) = strip_output_ext(&final_path);
            let file_name = final_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            records.push(ShardRecord {
                index: i,
                id: stem,
                file: file_name,
                database: None,
                tiles,
            });
        }

        if count > 1 || meta_sqlite.is_some() || meta_dir_rel.is_some() {
            write_shards_manifest(
                &self.base_path,
                "pmtiles_v3",
                meta_sqlite.as_deref(),
                meta_dir_rel.as_deref(),
                tileset_json_rel.as_deref(),
                &records,
            )?;
        }
        Ok(total)
    }
}

/// Indexed 3D Tiles leaf bounding volume stored in `<stem>_meta.sqlite` (`tile_bounds`).
struct LeafBoundRow {
    uri: String,
    west_deg: f64,
    south_deg: f64,
    east_deg: f64,
    north_deg: f64,
    min_h: f64,
    max_h: f64,
    volume_kind: &'static str,
    volume_json: String,
}

/// Convert an ECEF `(x, y, z)` center + bounding half-extent to approximate WGS84 `(w, s, e, n, min_h, max_h)`.
fn ecef_box_to_wgs84_bounds(box12: &[f64; 12]) -> (f64, f64, f64, f64, f64, f64) {
    let (cx, cy, cz) = (box12[0], box12[1], box12[2]);
    let hx = (box12[3].abs() + box12[6].abs() + box12[9].abs()).max(1.0);
    let hy = (box12[4].abs() + box12[7].abs() + box12[10].abs()).max(1.0);
    let hz = (box12[5].abs() + box12[8].abs() + box12[11].abs()).max(1.0);
    let r_xy = (cx * cx + cy * cy).sqrt().max(1.0);
    let r = (r_xy * r_xy + cz * cz).sqrt();
    let lon = cy.atan2(cx).to_degrees();
    let lat = (cz / r).asin().to_degrees();
    let h = r - 6_378_137.0;
    let d_lat = (hz.max(hx).max(hy) / 111_320.0).max(1e-6);
    let d_lon = (d_lat / lat.to_radians().cos().abs().max(0.1)).min(180.0);
    let dh = hz.max(hx).max(hy);
    (
        lon - d_lon,
        lat - d_lat,
        lon + d_lon,
        lat + d_lat,
        h - dh,
        h + dh,
    )
}

/// Lightweight zero-dependency scanner extracting leaf tile `content.uri` + `boundingVolume`
/// (`region` or `box`) pairs from `tileset.json` / `sub/*.json` for out-of-frustum sensor queries.
fn extract_leaf_bounds_from_json(json_text: &str, out: &mut Vec<LeafBoundRow>) {
    let bytes = json_text.as_bytes();
    let mut pos = 0usize;
    while let Some(rel_idx) = json_text[pos..].find("\"boundingVolume\"") {
        let bv_start = pos + rel_idx;
        let window_end = (bv_start + 1024).min(bytes.len());
        let window = &json_text[bv_start..window_end];

        // Extract nearby "uri":"..." within the same tile object
        let uri_opt = window
            .find("\"uri\"")
            .and_then(|u_off| window[u_off + 5..].split('"').nth(1))
            .map(str::to_string);

        if let Some(uri) = uri_opt {
            if !uri.ends_with(".json") {
                if let Some(r_off) = window.find("\"region\"") {
                    if let (Some(lb), Some(rb)) =
                        (window[r_off..].find('['), window[r_off..].find(']'))
                    {
                        if rb > lb {
                            let arr = &window[r_off + lb + 1..r_off + rb];
                            let vals: Vec<f64> = arr
                                .split(',')
                                .filter_map(|s| s.trim().parse::<f64>().ok())
                                .collect();
                            if vals.len() == 6 && vals.iter().all(|v| v.is_finite()) {
                                out.push(LeafBoundRow {
                                    uri,
                                    west_deg: vals[0].to_degrees(),
                                    south_deg: vals[1].to_degrees(),
                                    east_deg: vals[2].to_degrees(),
                                    north_deg: vals[3].to_degrees(),
                                    min_h: vals[4],
                                    max_h: vals[5],
                                    volume_kind: "region",
                                    volume_json: format!("[{}]", arr.trim()),
                                });
                            }
                        }
                    }
                } else if let Some(b_off) = window.find("\"box\"") {
                    if let (Some(lb), Some(rb)) =
                        (window[b_off..].find('['), window[b_off..].find(']'))
                    {
                        if rb > lb {
                            let arr = &window[b_off + lb + 1..b_off + rb];
                            let vals: Vec<f64> = arr
                                .split(',')
                                .filter_map(|s| s.trim().parse::<f64>().ok())
                                .collect();
                            if vals.len() == 12 && vals.iter().all(|v| v.is_finite()) {
                                let box12: [f64; 12] = vals.try_into().unwrap();
                                let (w, s, e, n, min_h, max_h) = ecef_box_to_wgs84_bounds(&box12);
                                out.push(LeafBoundRow {
                                    uri,
                                    west_deg: w,
                                    south_deg: s,
                                    east_deg: e,
                                    north_deg: n,
                                    min_h,
                                    max_h,
                                    volume_kind: "box",
                                    volume_json: format!("[{}]", arr.trim()),
                                });
                            }
                        }
                    }
                }
            }
        }
        pos = bv_start + 16;
    }
}

fn tile_type_from_ext(ext: &str) -> u8 {
    match ext.to_ascii_lowercase().as_str() {
        "pbf" | "mvt" => 1,
        "png" => 2,
        "jpg" | "jpeg" => 3,
        "webp" => 4,
        _ => 0,
    }
}

/// Safely write `tileset.json` and all `sub/*.json` / `.subtree` entries into `meta_dir`.
fn write_unpacked_meta_files<'a, I>(
    meta_dir: &Path,
    tileset_json: Option<&str>,
    subtilesets: I,
) -> Result<u64>
where
    I: IntoIterator<Item = (&'a str, &'a [u8])>,
{
    std::fs::create_dir_all(meta_dir)?;
    let mut written = 0u64;
    if let Some(ts) = tileset_json {
        std::fs::write(meta_dir.join("tileset.json"), ts.as_bytes())?;
        written += 1;
    }
    for (uri, bytes) in subtilesets {
        let rel = Path::new(uri.trim_start_matches('/'));
        if rel.as_os_str().is_empty()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(anyhow!("Unsafe subtileset relative path '{uri}'"));
        }
        let dst = meta_dir.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dst, bytes)?;
        written += 1;
    }
    Ok(written)
}

/// Unpack `tileset.json`, `sub/*.json`, and `.subtree` payloads from a `<stem>_meta.sqlite`
/// (or full 3D Tiles `.sqlite`) into `out_dir` without touching `.glb` tiles, and update any
/// sibling `<stem>.shards.json` with `meta_dir` / `tileset_json`.
pub(crate) fn unpack_meta_sqlite_only(
    conn: &Connection,
    input_path: &Path,
    out_dir: &Path,
) -> Result<u64> {
    let tileset_json: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'tileset.json'",
            [],
            |r| r.get(0),
        )
        .ok();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT uri, data FROM subtilesets ORDER BY uri") {
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let uri: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            let raw = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
                gunzip_bytes(&blob)?
            } else {
                blob
            };
            entries.push((uri, raw));
        }
    }
    if tileset_json.is_none() && entries.is_empty() {
        return Err(anyhow!(
            "No 'tileset.json' metadata or 'subtilesets' rows found in '{}'",
            input_path.display()
        ));
    }

    let written = write_unpacked_meta_files(
        out_dir,
        tileset_json.as_deref(),
        entries.iter().map(|(u, b)| (u.as_str(), b.as_slice())),
    )?;

    // If input is <stem>_meta.sqlite and <stem>.shards.json sits next to it, wire meta_dir/tileset_json.
    if let Some(stem) = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix("_meta"))
    {
        let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
        let shards_path = parent.join(format!("{stem}.shards.json"));
        if shards_path.exists() {
            if let Ok(orig) = std::fs::read_to_string(&shards_path) {
                let trimmed = orig.trim();
                if let Some(prefix) = trimmed.strip_suffix('}') {
                    let meta_rel = out_dir
                        .strip_prefix(parent)
                        .unwrap_or(out_dir)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let mut extra = String::new();
                    if !trimmed.contains("\"meta_dir\"") {
                        extra.push_str(&format!(",\"meta_dir\":\"{}\"", json_escape(&meta_rel)));
                    }
                    if tileset_json.is_some() && !trimmed.contains("\"tileset_json\"") {
                        let ts_rel = if meta_rel.is_empty() {
                            "tileset.json".to_string()
                        } else {
                            format!("{meta_rel}/tileset.json")
                        };
                        extra.push_str(&format!(",\"tileset_json\":\"{}\"", json_escape(&ts_rel)));
                    }
                    if !extra.is_empty() {
                        let updated = format!("{}{extra}}}", prefix.trim_end());
                        std::fs::write(&shards_path, updated)?;
                    }
                }
            }
        }
    }

    Ok(written)
}

/// Export a SQLite/MBTiles pyramid to one or more PMTiles v3 archives (`--shards N`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_pyramid_pmtiles(
    conn: &Connection,
    path: &Path,
    z_min: i64,
    z_max: i64,
    gunzip: bool,
    is_imagery: bool,
    tile_ext: &str,
    extra_meta: &[(&str, &str)],
    shard_count: usize,
    unpack_meta_json: bool,
) -> Result<u64> {
    let mut writers = ShardedPmtilesWriters::open(path, shard_count, unpack_meta_json)?;
    let mut meta_stmt = conn.prepare("SELECT name, value FROM metadata ORDER BY name")?;
    let meta_rows =
        meta_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in meta_rows {
        let (k, v) = row?;
        writers.add_metadata(&k, &v);
    }
    for &(k, v) in extra_meta {
        writers
            .metadata
            .entry(k.to_string())
            .or_insert_with(|| v.to_string());
    }

    if let Ok(mut sub_stmt) = conn.prepare("SELECT uri, data FROM subtilesets ORDER BY uri") {
        let mut srows = sub_stmt.query([])?;
        while let Some(row) = srows.next()? {
            let uri: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            writers.add_subtileset(&uri, &blob)?;
        }
    }

    let tt = tile_type_from_ext(tile_ext);
    let mut stmt = conn.prepare(
        "SELECT zoom_level, tile_column, tile_row, tile_data
         FROM tiles
         WHERE zoom_level >= ?1 AND zoom_level <= ?2",
    )?;
    let mut rows = stmt.query(params![z_min, z_max])?;
    while let Some(row) = rows.next()? {
        let z = row.get::<_, i64>(0)?;
        let x = row.get::<_, i64>(1)?;
        let y = row.get::<_, i64>(2)?;
        let blob: Vec<u8> = row.get(3)?;
        writers.add_tile(z, x, y, &blob, gunzip, is_imagery, tt)?;
    }

    writers.finish()
}

/// Stream a `.tar` / `.tar.gz` pyramid into one or more PMTiles v3 archives (`--shards N`).
pub(crate) fn write_tar_pyramid_pmtiles(
    tar_path: &Path,
    pmtiles_path: &Path,
    z_min: i64,
    z_max: i64,
    gunzip: bool,
    shard_count: usize,
    unpack_meta_json: bool,
) -> Result<u64> {
    let mut writers = ShardedPmtilesWriters::open(pmtiles_path, shard_count, unpack_meta_json)?;

    for_each_tar_entry(tar_path, |rel, buf| {
        if matches!(rel, "layer.json" | "tileset.json" | "tilemapresource.xml") {
            let text =
                std::str::from_utf8(buf).map_err(|e| anyhow!("Invalid UTF-8 in '{rel}': {e}"))?;
            writers.add_metadata(rel, text);
            if rel == "tilemapresource.xml" {
                for (k, v) in parse_tms_xml_meta(text) {
                    writers.add_metadata(&k, &v);
                }
            }
        } else if (rel.starts_with("sub/") && rel.ends_with(".json")) || rel.ends_with(".subtree") {
            writers.add_subtileset(rel, buf)?;
        } else if let Some((z, x, y, is_imagery, ext)) = parse_tile_tar_path(rel) {
            if z >= z_min && z <= z_max {
                writers.add_tile(z, x, y, buf, gunzip, is_imagery, tile_type_from_ext(ext))?;
            }
        }
        Ok(())
    })?;

    writers.finish()
}

/// Parse a single-quoted MySQL string literal starting right after the opening `'`.
/// Returns `(unescaped_string, rest_after_closing_quote)`.
fn parse_mysql_quoted(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\'' {
            return Some((out, &s[idx + 1..]));
        }
        if ch == '\\' {
            let (_, esc) = chars.next()?;
            match esc {
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                '0' => out.push('\0'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    None
}

fn decode_hex_into(hex: &str, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(anyhow!("Odd hex length in SQL dump"));
    }
    out.reserve(bytes.len() / 2);
    let hex_val = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(anyhow!("Invalid hex char in SQL dump")),
        }
    };
    for pair in bytes.as_chunks::<2>().0 {
        out.push((hex_val(pair[0])? << 4) | hex_val(pair[1])?);
    }
    Ok(())
}

fn stream_sql_reader_to_pmtiles<R: BufRead>(
    mut reader: R,
    writers: &mut ShardedPmtilesWriters,
    z_min: i64,
    z_max: i64,
    gunzip: bool,
) -> Result<()> {
    let mut line = String::with_capacity(65_536);
    let mut blob = Vec::with_capacity(65_536);
    let mut is_imagery = false;
    let mut tile_type = 0u8;

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("REPLACE INTO metadata (name, value) VALUES ('") {
            if let Some((key, after_key)) = parse_mysql_quoted(rest) {
                if let Some(after_comma) = after_key.strip_prefix(",'") {
                    if let Some((val, _)) = parse_mysql_quoted(after_comma) {
                        if key == "format" {
                            let tt = tile_type_from_ext(&val);
                            if tt != 0 {
                                is_imagery = true;
                                tile_type = tt;
                            }
                        }
                        writers.add_metadata(&key, &val);
                        if key == "tilemapresource.xml" {
                            for (mk, mv) in parse_tms_xml_meta(&val) {
                                writers.add_metadata(&mk, &mv);
                            }
                        }
                    }
                }
            }
        } else if let Some(rest) =
            trimmed.strip_prefix("REPLACE INTO subtilesets (uri, data) VALUES ('")
        {
            if let Some((uri, after_uri)) = parse_mysql_quoted(rest) {
                if let Some(hex_part) = after_uri.strip_prefix(",X'") {
                    if let Some(hex_end) = hex_part.find('\'') {
                        decode_hex_into(&hex_part[..hex_end], &mut blob)?;
                        writers.add_subtileset(&uri, &blob)?;
                    }
                }
            }
        } else if let Some(inner) = trimmed.strip_prefix('(') {
            if let Some(hex_idx) = inner.find(",X'") {
                let coords = &inner[..hex_idx];
                let mut parts = coords.split(',');
                if let (Some(zs), Some(xs), Some(ys), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                {
                    if let (Ok(z), Ok(x), Ok(y)) = (
                        zs.trim().parse::<i64>(),
                        xs.trim().parse::<i64>(),
                        ys.trim().parse::<i64>(),
                    ) {
                        if z >= z_min && z <= z_max {
                            let hex_start = &inner[hex_idx + 3..];
                            if let Some(hex_end) = hex_start.find('\'') {
                                decode_hex_into(&hex_start[..hex_end], &mut blob)?;
                                writers.add_tile(z, x, y, &blob, gunzip, is_imagery, tile_type)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Stream a MariaDB `.sql` or `.sql.gz` pyramid dump directly into one or more
/// PMTiles v3 archives (`--shards N`).
pub(crate) fn write_sql_pyramid_pmtiles(
    sql_path: &Path,
    pmtiles_path: &Path,
    z_min: i64,
    z_max: i64,
    gunzip: bool,
    shard_count: usize,
    unpack_meta_json: bool,
) -> Result<u64> {
    let mut writers = ShardedPmtilesWriters::open(pmtiles_path, shard_count, unpack_meta_json)?;
    let file = File::open(sql_path)?;
    let lower = sql_path.to_string_lossy().to_ascii_lowercase();
    if lower.ends_with(".gz") {
        let dec = GzDecoder::new(BufReader::with_capacity(1024 * 1024, file));
        stream_sql_reader_to_pmtiles(
            BufReader::with_capacity(1024 * 1024, dec),
            &mut writers,
            z_min,
            z_max,
            gunzip,
        )?;
    } else {
        stream_sql_reader_to_pmtiles(
            BufReader::with_capacity(1024 * 1024, file),
            &mut writers,
            z_min,
            z_max,
            gunzip,
        )?;
    }
    writers.finish()
}
