//! PMTiles v3 (`quantized-mesh-1.0`) DEM sampler for `--dem <FILE.pmtiles|FILE.shards.json>`.
//!
//! Enables `build3dtiles` to drape 2D layers (such as France-wide IGN `zone_de_vegetation`)
//! directly onto sharded PMTiles v3 terrain archives without needing the source `.sqlite` or
//! downloading an extra GDAL raster.

use super::coord_for_lonlat;
use crate::quantized_mesh::{decode_quantized_mesh, DecodedQuantizedMesh};
use crate::tiling::TileCoord;
use anyhow::{anyhow, Result};
use flate2::read::GzDecoder;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// One parsed PMTiles v3 directory entry.
#[derive(Debug, Clone, Copy)]
struct DirEntry {
    tile_id: u64,
    offset: u64,
    length: u32,
    run_length: u32,
}

/// One open `.pmtiles` shard with its header offsets and cached root directory.
struct PmtilesShard {
    file: RefCell<File>,
    leaf_offset: u64,
    data_offset: u64,
    internal_gzip: bool,
    tile_gzip: bool,
    root_entries: Vec<DirEntry>,
}

struct TileCache {
    map: HashMap<TileCoord, DecodedQuantizedMesh>,
    order: VecDeque<TileCoord>,
}

/// Elevation sampler backed by a single `.pmtiles` or sharded `.shards.json` quantized-mesh terrain.
pub(crate) struct TerrainPmtilesSampler {
    pub(crate) path: PathBuf,
    shards: Vec<PmtilesShard>,
    sample_zoom: u8,
    cache: RefCell<TileCache>,
}

impl TerrainPmtilesSampler {
    /// Open a `.pmtiles` or `.shards.json` quantized-mesh-1.0 terrain archive.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let shard_paths = resolve_shard_paths(path)?;
        if shard_paths.is_empty() {
            return Err(anyhow!("No PMTiles shards found in '{}'", path.display()));
        }

        let mut shards = Vec::with_capacity(shard_paths.len());
        let mut max_z = 0u8;
        for sp in &shard_paths {
            let (shard, z_max) = open_shard(sp)?;
            max_z = max_z.max(z_max);
            shards.push(shard);
        }
        let sample_zoom = max_z.clamp(4, 16);

        Ok(Self {
            path: path.to_path_buf(),
            shards,
            sample_zoom,
            cache: RefCell::new(TileCache {
                map: HashMap::with_capacity(64),
                order: VecDeque::with_capacity(64),
            }),
        })
    }

    /// Sample WGS84 ellipsoidal height (meters) at `(lon, lat)` degrees.
    pub(crate) fn sample_lonlat(&self, lon: f64, lat: f64) -> Option<f64> {
        let coord = coord_for_lonlat(self.sample_zoom, lon, lat);
        let mut cache = self.cache.borrow_mut();
        if !cache.map.contains_key(&coord) {
            let bytes = self.get_tile(coord.z, coord.x, coord.y)?;
            let mesh = decode_quantized_mesh(&bytes).ok()?;
            if cache.order.len() >= 64 {
                if let Some(evicted) = cache.order.pop_front() {
                    cache.map.remove(&evicted);
                }
            }
            cache.order.push_back(coord);
            cache.map.insert(coord, mesh);
        }
        let mesh = cache.map.get(&coord)?;
        super::dem::sample_quantized_mesh_lonlat(mesh, coord.bounds(), lon, lat)
    }

    fn get_tile(&self, z: u8, x: u32, y: u32) -> Option<Vec<u8>> {
        let shard_idx = (x as usize) % self.shards.len();
        let shard = &self.shards[shard_idx];
        let tile_id = zxy_to_tile_id(z, x as u64, y as u64);

        let entry = find_entry(&shard.root_entries, tile_id)?;
        let tile_entry = if entry.run_length == 0 {
            let leaf_bytes = read_range(
                &shard.file,
                shard.leaf_offset + entry.offset,
                entry.length as usize,
                shard.internal_gzip,
            )
            .ok()?;
            let leaf_entries = decode_pmtiles_dir(&leaf_bytes).ok()?;
            let sub = find_entry(&leaf_entries, tile_id)?;
            if sub.run_length == 0 {
                return None;
            }
            sub
        } else {
            entry
        };

        if tile_id >= tile_entry.tile_id + tile_entry.run_length as u64 {
            return None;
        }
        read_range(
            &shard.file,
            shard.data_offset + tile_entry.offset,
            tile_entry.length as usize,
            shard.tile_gzip,
        )
        .ok()
    }
}

fn resolve_shard_paths(path: &Path) -> Result<Vec<PathBuf>> {
    let name_lc = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name_lc.ends_with(".shards.json") {
        let raw = std::fs::read_to_string(path)?;
        let val: serde_json::Value = serde_json::from_str(&raw)?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let shards = val["shards"].as_array().ok_or_else(|| {
            anyhow!(
                "Invalid .shards.json '{}': missing 'shards' array",
                path.display()
            )
        })?;
        let mut indexed: Vec<(u64, PathBuf)> = Vec::with_capacity(shards.len());
        for s in shards {
            let idx = s["index"].as_u64().unwrap_or(indexed.len() as u64);
            let file = s["file"]
                .as_str()
                .ok_or_else(|| anyhow!("Invalid shard entry in '{}'", path.display()))?;
            indexed.push((idx, parent.join(file)));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, p)| p).collect())
    } else {
        Ok(vec![path.to_path_buf()])
    }
}

fn open_shard(path: &Path) -> Result<(PmtilesShard, u8)> {
    let mut file = File::open(path)?;
    let mut hdr = [0u8; 127];
    file.read_exact(&mut hdr)?;
    if &hdr[0..7] != b"PMTiles" || hdr[7] != 3 {
        return Err(anyhow!(
            "'{}' is not a valid PMTiles v3 file",
            path.display()
        ));
    }
    let root_offset = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let root_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap()) as usize;
    let leaf_offset = u64::from_le_bytes(hdr[40..48].try_into().unwrap());
    let data_offset = u64::from_le_bytes(hdr[56..64].try_into().unwrap());
    let internal_gzip = hdr[97] == 2;
    let tile_gzip = hdr[98] == 2;
    let max_zoom = hdr[101];

    let cell = RefCell::new(file);
    let root_bytes = read_range(&cell, root_offset, root_len, internal_gzip)?;
    let root_entries = decode_pmtiles_dir(&root_bytes)?;

    Ok((
        PmtilesShard {
            file: cell,
            leaf_offset,
            data_offset,
            internal_gzip,
            tile_gzip,
            root_entries,
        },
        max_zoom,
    ))
}

fn read_range(cell: &RefCell<File>, offset: u64, len: usize, gunzip: bool) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    {
        let mut f = cell.borrow_mut();
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(&mut buf)?;
    }
    if gunzip && buf.len() >= 2 && buf[0] == 0x1f && buf[1] == 0x8b {
        let mut dec = GzDecoder::new(buf.as_slice());
        let mut out = Vec::new();
        dec.read_to_end(&mut out)?;
        Ok(out)
    } else {
        Ok(buf)
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() || shift >= 64 {
            return Err(anyhow!("Truncated PMTiles varint"));
        }
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

fn decode_pmtiles_dir(buf: &[u8]) -> Result<Vec<DirEntry>> {
    let mut pos = 0usize;
    let n = read_varint(buf, &mut pos)? as usize;
    let mut tile_ids = Vec::with_capacity(n);
    let mut acc = 0u64;
    for _ in 0..n {
        acc += read_varint(buf, &mut pos)?;
        tile_ids.push(acc);
    }
    let mut run_lengths = Vec::with_capacity(n);
    for _ in 0..n {
        run_lengths.push(read_varint(buf, &mut pos)? as u32);
    }
    let mut lengths = Vec::with_capacity(n);
    for _ in 0..n {
        lengths.push(read_varint(buf, &mut pos)? as u32);
    }
    let mut entries = Vec::with_capacity(n);
    let mut prev_offset = 0u64;
    let mut prev_len = 0u64;
    for i in 0..n {
        let raw_off = read_varint(buf, &mut pos)?;
        let offset = if raw_off == 0 && i > 0 {
            prev_offset + prev_len
        } else {
            raw_off.saturating_sub(1)
        };
        prev_offset = offset;
        prev_len = lengths[i] as u64;
        entries.push(DirEntry {
            tile_id: tile_ids[i],
            offset,
            length: lengths[i],
            run_length: run_lengths[i],
        });
    }
    Ok(entries)
}

fn find_entry(entries: &[DirEntry], tile_id: u64) -> Option<DirEntry> {
    if entries.is_empty() {
        return None;
    }
    let idx = entries.partition_point(|e| e.tile_id <= tile_id);
    if idx == 0 {
        None
    } else {
        Some(entries[idx - 1])
    }
}

/// Convert `(z, x, y)` to a PMTiles v3 Hilbert `tile_id` (matching `cesium-export::pmtiles`).
fn zxy_to_tile_id(z: u8, x: u64, y: u64) -> u64 {
    if z == 0 {
        return 0;
    }
    let base = ((1u64 << (2 * z as u32)) - 1) / 3;
    let n = 1u64 << (z as u32);
    let mask = n - 1;
    let mut tx = x & mask;
    let mut ty = y & mask;
    let mut d = 0u64;
    let mut s = n >> 1;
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
        s >>= 1;
    }
    base + d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quantized_mesh::encode_quantized_mesh_with_level;
    use crate::rtin_cpu::{rtin_extract_cpu, rtin_propagate_cpu, ErrorMode, RtinConfig};
    use crate::tiling::{HALO_GRID_SIZE, TILE_GRID_SIZE};

    fn write_varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    #[test]
    fn hilbert_zxy_to_tile_id_matches_cesium_export() {
        assert_eq!(zxy_to_tile_id(0, 0, 0), 0);
        assert_eq!(zxy_to_tile_id(2, 3, 3), 15);
        // Geodetic overrange x >= 2^z wraps modulo 2^z cleanly without underflow
        assert_eq!(zxy_to_tile_id(2, 4 + 3, 3), 15);
        assert_eq!(
            zxy_to_tile_id(16, 1023, 50556),
            zxy_to_tile_id(16, 65536 + 1023, 50556)
        );
    }

    #[test]
    fn pmtiles_sampler_reads_quantized_mesh_from_single_and_sharded_archive() {
        let tmp = std::env::temp_dir().join(format!("cesium_pmtiles_dem_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Build one flat 123.0 m quantized-mesh tile at z=4 covering Paris (2.35, 48.85)
        let coord = coord_for_lonlat(4, 2.35, 48.85);
        let h_halo = vec![123.0_f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
        let e_res = vec![0.0_f32; TILE_GRID_SIZE * TILE_GRID_SIZE];
        let forced = vec![0u32; TILE_GRID_SIZE * TILE_GRID_SIZE];
        let errs = rtin_propagate_cpu(&h_halo, &e_res, &forced, ErrorMode::Max);
        let mesh = rtin_extract_cpu(&h_halo, &errs, &coord.bounds(), 0.5);
        let _ = RtinConfig::default();
        let tile_bytes =
            encode_quantized_mesh_with_level(&mesh, &coord.bounds(), false, None, None, true, 6)
                .unwrap();

        let tile_id = zxy_to_tile_id(coord.z, coord.x as u64, coord.y as u64);
        let mut dir_bytes = Vec::new();
        write_varint(&mut dir_bytes, 1);
        write_varint(&mut dir_bytes, tile_id);
        write_varint(&mut dir_bytes, 1); // run_length
        write_varint(&mut dir_bytes, tile_bytes.len() as u64);
        write_varint(&mut dir_bytes, 1); // offset + 1 (0)

        let mut hdr = [0u8; 127];
        hdr[0..7].copy_from_slice(b"PMTiles");
        hdr[7] = 3;
        let root_off = 127u64;
        let root_len = dir_bytes.len() as u64;
        let data_off = root_off + root_len;
        hdr[8..16].copy_from_slice(&root_off.to_le_bytes());
        hdr[16..24].copy_from_slice(&root_len.to_le_bytes());
        hdr[40..48].copy_from_slice(&data_off.to_le_bytes());
        hdr[56..64].copy_from_slice(&data_off.to_le_bytes());
        hdr[97] = 1; // uncompressed directory
        hdr[98] = 2; // gzip tile
        hdr[100] = 4; // min_zoom
        hdr[101] = 4; // max_zoom

        let pmtiles_path = tmp.join("dem_p0.pmtiles");
        let mut blob = Vec::new();
        blob.extend_from_slice(&hdr);
        blob.extend_from_slice(&dir_bytes);
        blob.extend_from_slice(&tile_bytes);
        std::fs::write(&pmtiles_path, blob).unwrap();

        let shards_path = tmp.join("dem.shards.json");
        std::fs::write(
            &shards_path,
            r#"{"shards":[{"index":0,"file":"dem_p0.pmtiles"}]}"#,
        )
        .unwrap();

        let s1 = TerrainPmtilesSampler::open(&pmtiles_path).unwrap();
        let h1 = s1.sample_lonlat(2.35, 48.85).unwrap();
        assert!((h1 - 123.0).abs() < 0.1, "expected ~123.0, got {h1}");

        let s2 = TerrainPmtilesSampler::open(&shards_path).unwrap();
        let h2 = s2.sample_lonlat(2.35, 48.85).unwrap();
        assert!((h2 - 123.0).abs() < 0.1, "expected ~123.0, got {h2}");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
