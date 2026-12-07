//! Multi-part SQLite/MBTiles pyramid merger (`cesium-tiler merge`).
//!
//! Combines per-department or per-tile-batch SQLite archives into one unified archive:
//! - **Terrain (`quantized-mesh-1.0`)**: merges overlapping department-border tiles at `z_max`,
//!   optionally rebuilds bottom-up overviews (`z_max - 1` down to `min_zoom`), and recomputes `layer.json`.
//! - **OGC 3D Tiles 1.1**: merges `tiles`, `subtilesets` (`sub/*.json`), and `tileset.json`
//!   (`root.children` + union `boundingVolume.region`).
//! - **Imagery MBTiles**: unions `tiles` and updates `minzoom`/`maxzoom`.

use crate::ellipsoid::{enu_to_ecef_normal, oct_encode_normal};
use crate::gzip_fast::{gzip_compress, gzip_decompress};
use crate::quantized_mesh::{
    decode_quantized_mesh, encode_quantized_mesh_with_level, DecodedQuantizedMesh, LayerJson,
};
use crate::rtin_cpu::{
    compute_forced_mask_cpu, halo_idx, rtin_extract_cpu, rtin_propagate_cpu, ErrorMode, RtinConfig,
};
use crate::storage::AvailableTracker;
use crate::tiling::{GeoBounds, TileCoord, HALO_GRID_SIZE, TILE_HALO};
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

/// Configuration for [`merge_pyramids`].
#[derive(Debug, Clone)]
pub struct MergeConfig {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub build_overviews: bool,
    pub min_zoom: u8,
    pub max_error_m: f32,
    pub delete_inputs: bool,
}

/// Summary metrics returned by [`merge_pyramids`].
#[derive(Debug, Clone)]
pub struct MergeStats {
    pub kind: String,
    pub inputs_merged: usize,
    pub tiles_copied: u64,
    pub border_tiles_merged: u64,
    pub overviews_built: u64,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyramidKind {
    Terrain,
    Tiles3d,
    Imagery,
}

fn detect_pyramid_kind(conn: &Connection) -> Result<PyramidKind> {
    let has = |name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM metadata WHERE name = ?1 LIMIT 1",
            params![name],
            |_| Ok(()),
        )
        .is_ok()
    };
    if has("tileset.json") && !has("layer.json") {
        Ok(PyramidKind::Tiles3d)
    } else if has("layer.json") {
        Ok(PyramidKind::Terrain)
    } else if has("format") {
        Ok(PyramidKind::Imagery)
    } else {
        Err(anyhow!(
            "Unrecognized SQLite pyramid: missing 'layer.json', 'tileset.json', and 'format'"
        ))
    }
}

/// Merge multiple per-department SQLite/MBTiles pyramids into a single unified archive.
pub fn merge_pyramids(cfg: &MergeConfig) -> Result<MergeStats> {
    let t0 = Instant::now();
    if cfg.inputs.is_empty() {
        return Err(anyhow!("merge_pyramids requires at least one input SQLite"));
    }

    let first = Connection::open_with_flags(&cfg.inputs[0], OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("Failed to open '{}'", cfg.inputs[0].display()))?;
    let kind = detect_pyramid_kind(&first)?;
    drop(first);

    if let Some(parent) = cfg.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_name = cfg.output.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    let _ = std::fs::remove_file(&tmp_path);

    let mut out_conn = Connection::open(&tmp_path)?;
    out_conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE tiles (
             zoom_level INTEGER NOT NULL,
             tile_column INTEGER NOT NULL,
             tile_row INTEGER NOT NULL,
             tile_data BLOB NOT NULL,
             PRIMARY KEY (zoom_level, tile_column, tile_row)
         ) WITHOUT ROWID;",
    )?;

    let stats = match kind {
        PyramidKind::Terrain => merge_terrain(cfg, &mut out_conn, t0)?,
        PyramidKind::Tiles3d => merge_3dtiles(cfg, &mut out_conn, t0)?,
        PyramidKind::Imagery => merge_imagery(cfg, &mut out_conn, t0)?,
    };

    drop(out_conn);
    std::fs::rename(&tmp_path, &cfg.output)?;

    if cfg.delete_inputs {
        for p in &cfg.inputs {
            let _ = std::fs::remove_file(p);
        }
    }

    Ok(stats)
}

/// Rasterize a decoded `quantized-mesh-1.0` tile onto a 65×65 regular elevation grid.
fn rasterize_mesh_to_65x65(dec: &DecodedQuantizedMesh) -> ([f32; 65 * 65], [bool; 65 * 65]) {
    let mut heights = [0.0f32; 65 * 65];
    let mut valid = [false; 65 * 65];
    let span = dec.header.maximum_height - dec.header.minimum_height;
    let vh = |idx: usize| -> f32 {
        dec.header.minimum_height + (dec.height[idx] as f32 / 32767.0) * span
    };

    for tri in dec.indices.as_chunks::<3>().0 {
        let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        let (x0, y0, h0) = (
            dec.u[i0] as f32 / 32767.0 * 64.0,
            dec.v[i0] as f32 / 32767.0 * 64.0,
            vh(i0),
        );
        let (x1, y1, h1) = (
            dec.u[i1] as f32 / 32767.0 * 64.0,
            dec.v[i1] as f32 / 32767.0 * 64.0,
            vh(i1),
        );
        let (x2, y2, h2) = (
            dec.u[i2] as f32 / 32767.0 * 64.0,
            dec.v[i2] as f32 / 32767.0 * 64.0,
            vh(i2),
        );

        let area = (y1 - y2) * (x0 - x2) + (x2 - x1) * (y0 - y2);
        if area.abs() < 1e-6 {
            continue;
        }
        let inv_area = 1.0 / area;

        let gx_min = (x0.min(x1).min(x2).floor() as isize).clamp(0, 64) as usize;
        let gx_max = (x0.max(x1).max(x2).ceil() as isize).clamp(0, 64) as usize;
        let gy_min = (y0.min(y1).min(y2).floor() as isize).clamp(0, 64) as usize;
        let gy_max = (y0.max(y1).max(y2).ceil() as isize).clamp(0, 64) as usize;

        for gy in gy_min..=gy_max {
            let py = gy as f32;
            for gx in gx_min..=gx_max {
                let px = gx as f32;
                let w0 = ((y1 - y2) * (px - x2) + (x2 - x1) * (py - y2)) * inv_area;
                let w1 = ((y2 - y0) * (px - x2) + (x0 - x2) * (py - y2)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 {
                    let idx = gy * 65 + gx;
                    heights[idx] = w0 * h0 + w1 * h1 + w2 * h2;
                    valid[idx] = true;
                }
            }
        }
    }
    (heights, valid)
}

#[allow(clippy::too_many_arguments)]
fn encode_65x65_to_quantized_mesh(
    grid: &[f32; 65 * 65],
    z: u8,
    x: u32,
    y: u32,
    max_error_m: f32,
    include_normals: bool,
    watermask: Option<&crate::quantized_mesh::WatermaskPayload>,
    gzip: bool,
) -> Result<Vec<u8>> {
    let bounds = TileCoord::new(z, x, y).bounds();
    let mut h_halo = [0.0f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
    let e_res = [0.0f32; 65 * 65];
    let halo = TILE_HALO as isize;
    for gy in -halo..=(64 + halo) {
        let cy = gy.clamp(0, 64) as usize;
        for gx in -halo..=(64 + halo) {
            let cx = gx.clamp(0, 64) as usize;
            h_halo[halo_idx(gx, gy)] = grid[cy * 65 + cx];
        }
    }
    let center_lat = 0.5 * (bounds.south + bounds.north);
    let dx_m = (bounds.width_deg().to_radians() * 6_378_137.0 * center_lat.to_radians().cos()
        / 64.0)
        .max(1.0) as f32;
    let dy_m = (bounds.height_deg().to_radians() * 6_378_137.0 / 64.0).max(1.0) as f32;
    let forced = compute_forced_mask_cpu(&h_halo, dx_m, dy_m, &RtinConfig::default());
    let errs = rtin_propagate_cpu(&h_halo, &e_res, &forced, ErrorMode::Max);
    let mut mesh = rtin_extract_cpu(&h_halo, &errs, &bounds, max_error_m.max(0.01));

    if include_normals && !mesh.u.is_empty() {
        mesh.oct_normals.clear();
        mesh.oct_normals.reserve(mesh.u.len());
        for (&(gx, gy), &h) in mesh.grid_xy.iter().zip(mesh.height_m.iter()) {
            let gxu = gx as usize;
            let gyu = gy as usize;
            let hl = if gxu > 0 { grid[gyu * 65 + gxu - 1] } else { h };
            let hr = if gxu < 64 {
                grid[gyu * 65 + gxu + 1]
            } else {
                h
            };
            let hd = if gyu > 0 {
                grid[(gyu - 1) * 65 + gxu]
            } else {
                h
            };
            let hu = if gyu < 64 {
                grid[(gyu + 1) * 65 + gxu]
            } else {
                h
            };
            let nx = -(hr - hl)
                / (if gxu > 0 && gxu < 64 {
                    2.0 * dx_m
                } else {
                    dx_m
                });
            let ny = -(hu - hd)
                / (if gyu > 0 && gyu < 64 {
                    2.0 * dy_m
                } else {
                    dy_m
                });
            let len = (nx * nx + ny * ny + 1.0).sqrt();
            let lon = bounds.west + (gxu as f64 / 64.0) * bounds.width_deg();
            let lat = bounds.south + (gyu as f64 / 64.0) * bounds.height_deg();
            let n_ecef = enu_to_ecef_normal(
                lon,
                lat,
                [(nx / len) as f64, (ny / len) as f64, (1.0 / len) as f64],
            );
            mesh.oct_normals.push(oct_encode_normal(n_ecef));
        }
    }

    encode_quantized_mesh_with_level(&mesh, &bounds, include_normals, watermask, None, gzip, 6)
}

fn merge_terrain_border_tiles(
    blob_a: &[u8],
    blob_b: &[u8],
    z: u8,
    x: u32,
    y: u32,
    max_error_m: f32,
) -> Result<Vec<u8>> {
    let dec_a = decode_quantized_mesh(blob_a)?;
    let dec_b = decode_quantized_mesh(blob_b)?;
    let flat_a = (dec_a.header.maximum_height - dec_a.header.minimum_height).abs() < 1e-3
        && dec_a.u.len() <= 9;
    let flat_b = (dec_b.header.maximum_height - dec_b.header.minimum_height).abs() < 1e-3
        && dec_b.u.len() <= 9;

    if flat_a && !flat_b {
        return Ok(blob_b.to_vec());
    }
    if flat_b && !flat_a {
        return Ok(blob_a.to_vec());
    }

    let (ga, va) = rasterize_mesh_to_65x65(&dec_a);
    let (gb, vb) = rasterize_mesh_to_65x65(&dec_b);
    let mut merged = [0.0f32; 65 * 65];
    for i in 0..65 * 65 {
        let a_ok = va[i] && ga[i].abs() > 1e-3;
        let b_ok = vb[i] && gb[i].abs() > 1e-3;
        merged[i] = match (a_ok, b_ok) {
            (true, false) => ga[i],
            (false, true) => gb[i],
            (true, true) => 0.5 * (ga[i] + gb[i]),
            (false, false) => {
                if va[i] {
                    ga[i]
                } else {
                    gb[i]
                }
            }
        };
    }
    let gzip = (blob_a.len() >= 2 && blob_a[0] == 0x1f && blob_a[1] == 0x8b)
        || (blob_b.len() >= 2 && blob_b[0] == 0x1f && blob_b[1] == 0x8b);
    let normals = dec_a.oct_normals.is_some() || dec_b.oct_normals.is_some();
    let wm = dec_a.watermask.or(dec_b.watermask);
    encode_65x65_to_quantized_mesh(&merged, z, x, y, max_error_m, normals, wm.as_ref(), gzip)
}

fn merge_terrain(cfg: &MergeConfig, out_conn: &mut Connection, t0: Instant) -> Result<MergeStats> {
    let mut z_max_global: u8 = 0;
    for p in &cfg.inputs {
        let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let zmax: i64 = c
            .query_row("SELECT COALESCE(MAX(zoom_level), 0) FROM tiles", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        z_max_global = z_max_global.max(zmax as u8);
    }

    let mut tiles_copied = 0u64;
    let mut border_tiles_merged = 0u64;
    let mut detected_normals = false;
    let mut detected_watermask = false;
    let mut detected_gzip = true;

    for p in &cfg.inputs {
        let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !detected_watermask {
            if let Ok(lj) = c.query_row(
                "SELECT value FROM metadata WHERE name = 'layer.json' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            ) {
                if lj.contains("watermask") {
                    detected_watermask = true;
                }
            }
        }
        let sql = if cfg.build_overviews {
            format!("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles WHERE zoom_level = {z_max_global}")
        } else {
            "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles".to_string()
        };
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query([])?;

        let tx = out_conn.unchecked_transaction()?;
        {
            let mut select_existing = tx.prepare(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3 LIMIT 1",
            )?;
            let mut upsert = tx.prepare(
                "REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
            )?;

            while let Some(row) = rows.next()? {
                let z = row.get::<_, i64>(0)? as u8;
                let x = row.get::<_, i64>(1)? as u32;
                let y = row.get::<_, i64>(2)? as u32;
                let blob: Vec<u8> = row.get(3)?;
                if tiles_copied == 0 {
                    detected_gzip = blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b;
                    if let Ok(dec) = decode_quantized_mesh(&blob) {
                        detected_normals = dec.oct_normals.is_some();
                    }
                }

                let existing: Option<Vec<u8>> = select_existing
                    .query_row(params![z as i64, x as i64, y as i64], |r| r.get(0))
                    .ok();

                if let Some(prev) = existing {
                    let merged =
                        merge_terrain_border_tiles(&prev, &blob, z, x, y, cfg.max_error_m)?;
                    upsert.execute(params![z as i64, x as i64, y as i64, merged])?;
                    border_tiles_merged += 1;
                } else {
                    upsert.execute(params![z as i64, x as i64, y as i64, blob])?;
                    tiles_copied += 1;
                }
            }
        }
        tx.commit()?;
    }

    // Build bottom-up overviews from z_max_global - 1 down to cfg.min_zoom
    let mut overviews_built = 0u64;
    if cfg.build_overviews && z_max_global > cfg.min_zoom {
        for z in (cfg.min_zoom..z_max_global).rev() {
            let child_z = z + 1;
            let parents: Vec<(u32, u32)> = {
                let mut stmt = out_conn.prepare(
                    "SELECT DISTINCT (tile_column / 2) AS px, (tile_row / 2) AS py
                     FROM tiles WHERE zoom_level = ?1",
                )?;
                let iter = stmt.query_map(params![child_z as i64], |r| {
                    Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32))
                })?;
                iter.collect::<rusqlite::Result<Vec<_>>>()?
            };

            let level_err = cfg.max_error_m * (1u64 << (z_max_global - z)) as f32;
            let tx = out_conn.unchecked_transaction()?;
            {
                let mut get_child = tx.prepare(
                    "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3 LIMIT 1",
                )?;
                let mut insert_parent = tx.prepare(
                    "REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
                )?;

                for (px, py) in parents {
                    let mut pgrid = [0.0f32; 65 * 65];
                    for dy in 0..2u32 {
                        for dx in 0..2u32 {
                            let cx = px * 2 + dx;
                            let cy = py * 2 + dy;
                            if let Ok(cblob) = get_child
                                .query_row(params![child_z as i64, cx as i64, cy as i64], |r| {
                                    r.get::<_, Vec<u8>>(0)
                                })
                            {
                                if let Ok(dec) = decode_quantized_mesh(&cblob) {
                                    let (cgrid, _) = rasterize_mesh_to_65x65(&dec);
                                    for j in 0..=32usize {
                                        for i in 0..=32usize {
                                            let py_idx = dy as usize * 32 + j;
                                            let px_idx = dx as usize * 32 + i;
                                            pgrid[py_idx * 65 + px_idx] =
                                                cgrid[(j * 2) * 65 + (i * 2)];
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let encoded = encode_65x65_to_quantized_mesh(
                        &pgrid,
                        z,
                        px,
                        py,
                        level_err,
                        detected_normals,
                        None,
                        detected_gzip,
                    )?;
                    insert_parent.execute(params![z as i64, px as i64, py as i64, encoded])?;
                    overviews_built += 1;
                }
            }
            tx.commit()?;
        }
    }

    // Recompute layer.json availability & bounds
    let min_z = if cfg.build_overviews {
        cfg.min_zoom
    } else {
        out_conn
            .query_row("SELECT COALESCE(MIN(zoom_level), 0) FROM tiles", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as u8
    };
    let mut bounds = GeoBounds::new(180.0, 90.0, -180.0, -90.0);
    let mut available = Vec::with_capacity((z_max_global - min_z + 1) as usize);
    for z in min_z..=z_max_global {
        let mut cov = AvailableTracker::default();
        let mut stmt =
            out_conn.prepare("SELECT tile_column, tile_row FROM tiles WHERE zoom_level = ?1")?;
        let mut rows = stmt.query(params![z as i64])?;
        while let Some(r) = rows.next()? {
            let tx = r.get::<_, i64>(0)? as u32;
            let ty = r.get::<_, i64>(1)? as u32;
            cov.insert(tx, ty);
            if z == z_max_global {
                let tb = TileCoord::new(z, tx, ty).bounds();
                bounds.west = bounds.west.min(tb.west);
                bounds.south = bounds.south.min(tb.south);
                bounds.east = bounds.east.max(tb.east);
                bounds.north = bounds.north.max(tb.north);
            }
        }
        available.push(cov.to_ranges());
    }
    if bounds.west > bounds.east {
        bounds = GeoBounds::new(-180.0, -90.0, 180.0, 90.0);
    }

    let layer = LayerJson::new(
        bounds,
        min_z,
        z_max_global,
        available,
        detected_normals,
        detected_watermask,
        None,
    );
    let layer_json = serde_json::to_string_pretty(&layer)?;
    out_conn.execute(
        "REPLACE INTO metadata (name, value) VALUES ('layer.json', ?1)",
        params![layer_json],
    )?;

    Ok(MergeStats {
        kind: "terrain".to_string(),
        inputs_merged: cfg.inputs.len(),
        tiles_copied,
        border_tiles_merged,
        overviews_built,
        min_zoom: min_z,
        max_zoom: z_max_global,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

fn merge_json_children(base: &mut serde_json::Value, extra: &serde_json::Value) {
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(arr) = base.pointer("/root/children").and_then(|v| v.as_array()) {
        for child in arr {
            if let Some(uri) = child.pointer("/content/uri").and_then(|v| v.as_str()) {
                seen.insert(uri.to_string());
            }
        }
    }
    let extra_children = extra
        .pointer("/root/children")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(target_arr) = base
        .pointer_mut("/root/children")
        .and_then(|v| v.as_array_mut())
    {
        for child in extra_children {
            let key = child
                .pointer("/content/uri")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if key.as_ref().is_none_or(|k| seen.insert(k.clone())) {
                target_arr.push(child);
            }
        }
    }

    // Union root boundingVolume.region [w, s, e, n, minH, maxH] if present
    if let (Some(er), Some(br)) = (
        extra
            .pointer("/root/boundingVolume/region")
            .and_then(|v| v.as_array()),
        base.pointer_mut("/root/boundingVolume/region")
            .and_then(|v| v.as_array_mut()),
    ) {
        if br.len() == 6 && er.len() == 6 {
            for idx in [0usize, 1, 4] {
                if let (Some(bv), Some(ev)) = (br[idx].as_f64(), er[idx].as_f64()) {
                    br[idx] = serde_json::json!(bv.min(ev));
                }
            }
            for idx in [2usize, 3, 5] {
                if let (Some(bv), Some(ev)) = (br[idx].as_f64(), er[idx].as_f64()) {
                    br[idx] = serde_json::json!(bv.max(ev));
                }
            }
        }
    }
}

fn merge_3dtiles(cfg: &MergeConfig, out_conn: &mut Connection, t0: Instant) -> Result<MergeStats> {
    out_conn
        .execute_batch("CREATE TABLE subtilesets (uri TEXT PRIMARY KEY, data BLOB NOT NULL);")?;

    let mut tiles_copied = 0u64;
    let mut border_tiles_merged = 0u64;
    let mut min_z = u8::MAX;
    let mut max_z = 0u8;
    let mut merged_root: Option<serde_json::Value> = None;
    let mut sub_map: HashMap<String, Vec<u8>> = HashMap::new();

    for p in &cfg.inputs {
        let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if let Ok(ts_raw) = c.query_row(
            "SELECT value FROM metadata WHERE name = 'tileset.json' LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            if let Ok(ts_val) = serde_json::from_str::<serde_json::Value>(&ts_raw) {
                match &mut merged_root {
                    None => merged_root = Some(ts_val),
                    Some(base) => merge_json_children(base, &ts_val),
                }
            }
        }

        if let Ok(mut sstmt) = c.prepare("SELECT uri, data FROM subtilesets") {
            let mut srows = sstmt.query([])?;
            while let Some(row) = srows.next()? {
                let uri: String = row.get(0)?;
                let data: Vec<u8> = row.get(1)?;
                if let Some(prev) = sub_map.get_mut(&uri) {
                    let dec_a = if prev.len() >= 2 && prev[0] == 0x1f && prev[1] == 0x8b {
                        gzip_decompress(prev)?
                    } else {
                        prev.clone()
                    };
                    let dec_b = if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
                        gzip_decompress(&data)?
                    } else {
                        data
                    };
                    if let (Ok(mut va), Ok(vb)) = (
                        serde_json::from_slice::<serde_json::Value>(&dec_a),
                        serde_json::from_slice::<serde_json::Value>(&dec_b),
                    ) {
                        merge_json_children(&mut va, &vb);
                        let merged_bytes = serde_json::to_vec(&va)?;
                        *prev = gzip_compress(&merged_bytes, 6)?;
                        border_tiles_merged += 1;
                    }
                } else {
                    sub_map.insert(uri, data);
                }
            }
        }

        let mut stmt =
            c.prepare("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles")?;
        let mut rows = stmt.query([])?;
        let tx = out_conn.unchecked_transaction()?;
        {
            let mut ins = tx.prepare(
                "INSERT OR IGNORE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
            )?;
            while let Some(r) = rows.next()? {
                let z = r.get::<_, i64>(0)? as u8;
                let x = r.get::<_, i64>(1)?;
                let y = r.get::<_, i64>(2)?;
                let blob: Vec<u8> = r.get(3)?;
                min_z = min_z.min(z);
                max_z = max_z.max(z);
                if ins.execute(params![z as i64, x, y, blob])? > 0 {
                    tiles_copied += 1;
                }
            }
        }
        tx.commit()?;
    }

    let tx = out_conn.unchecked_transaction()?;
    {
        let mut ins_sub = tx.prepare("REPLACE INTO subtilesets (uri, data) VALUES (?1, ?2)")?;
        for (uri, data) in sub_map {
            ins_sub.execute(params![uri, data])?;
        }
    }
    tx.commit()?;

    if let Some(root) = merged_root {
        out_conn.execute(
            "REPLACE INTO metadata (name, value) VALUES ('tileset.json', ?1)",
            params![serde_json::to_string_pretty(&root)?],
        )?;
    }

    Ok(MergeStats {
        kind: "3dtiles".to_string(),
        inputs_merged: cfg.inputs.len(),
        tiles_copied,
        border_tiles_merged,
        overviews_built: 0,
        min_zoom: if tiles_copied == 0 { 0 } else { min_z },
        max_zoom: max_z,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

fn merge_imagery(cfg: &MergeConfig, out_conn: &mut Connection, t0: Instant) -> Result<MergeStats> {
    let mut tiles_copied = 0u64;
    let mut min_z = u8::MAX;
    let mut max_z = 0u8;

    let first = Connection::open_with_flags(&cfg.inputs[0], OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if let Ok(mut mstmt) = first.prepare("SELECT name, value FROM metadata") {
        let mut mrows = mstmt.query([])?;
        while let Some(r) = mrows.next()? {
            let k: String = r.get(0)?;
            let v: String = r.get(1)?;
            out_conn.execute(
                "REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
    }
    drop(first);

    for p in &cfg.inputs {
        let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt =
            c.prepare("SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles")?;
        let mut rows = stmt.query([])?;
        let tx = out_conn.unchecked_transaction()?;
        {
            let mut ins = tx.prepare(
                "INSERT OR IGNORE INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
            )?;
            while let Some(r) = rows.next()? {
                let z = r.get::<_, i64>(0)? as u8;
                let x = r.get::<_, i64>(1)?;
                let y = r.get::<_, i64>(2)?;
                let blob: Vec<u8> = r.get(3)?;
                min_z = min_z.min(z);
                max_z = max_z.max(z);
                if ins.execute(params![z as i64, x, y, blob])? > 0 {
                    tiles_copied += 1;
                }
            }
        }
        tx.commit()?;
    }

    if tiles_copied > 0 {
        out_conn.execute(
            "REPLACE INTO metadata (name, value) VALUES ('minzoom', ?1)",
            params![min_z.to_string()],
        )?;
        out_conn.execute(
            "REPLACE INTO metadata (name, value) VALUES ('maxzoom', ?1)",
            params![max_z.to_string()],
        )?;
    }

    Ok(MergeStats {
        kind: "imagery".to_string(),
        inputs_merged: cfg.inputs.len(),
        tiles_copied,
        border_tiles_merged: 0,
        overviews_built: 0,
        min_zoom: if tiles_copied == 0 { 0 } else { min_z },
        max_zoom: max_z,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtin_cpu::ExtractedTileMesh;

    fn make_synthetic_terrain_tile(z: u8, x: u32, y: u32, height_m: f32) -> Vec<u8> {
        let bounds = TileCoord::new(z, x, y).bounds();
        let mesh = ExtractedTileMesh {
            u: vec![0, 32767, 32767, 0],
            v: vec![0, 0, 32767, 32767],
            height_q: vec![0, 0, 0, 0],
            grid_xy: vec![(0, 0), (64, 0), (64, 64), (0, 64)],
            height_m: vec![height_m, height_m + 5.0, height_m + 10.0, height_m + 2.0],
            oct_normals: Vec::new(),
            indices: vec![0, 1, 2, 0, 2, 3],
            min_height: height_m,
            max_height: height_m + 10.0,
        };
        encode_quantized_mesh_with_level(&mesh, &bounds, false, None, None, true, 6).unwrap()
    }

    #[test]
    fn merge_terrain_combines_border_and_builds_overviews() {
        let tmp = std::env::temp_dir().join("tin_merge_terrain_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let p1 = tmp.join("dept_a.sqlite");
        let p2 = tmp.join("dept_b.sqlite");
        let out = tmp.join("merged.sqlite");

        for (path, x0, h) in [(&p1, 512u32, 100.0f32), (&p2, 513u32, 200.0f32)] {
            let c = Connection::open(path).unwrap();
            c.execute_batch(
                "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
            )
            .unwrap();
            c.execute(
                "INSERT INTO metadata VALUES ('layer.json', '{\"format\":\"quantized-mesh-1.0\"}')",
                [],
            )
            .unwrap();
            let blob = make_synthetic_terrain_tile(10, x0, 384, h);
            c.execute(
                "INSERT INTO tiles VALUES (10, ?1, 384, ?2)",
                params![x0 as i64, blob],
            )
            .unwrap();
        }
        // Add an overlapping border tile on (10, 513, 384) in dept_a with flat 0m
        {
            let c = Connection::open(&p1).unwrap();
            let flat = make_synthetic_terrain_tile(10, 513, 384, 0.0);
            c.execute("INSERT INTO tiles VALUES (10, 513, 384, ?1)", params![flat])
                .unwrap();
        }

        let stats = merge_pyramids(&MergeConfig {
            inputs: vec![p1, p2],
            output: out.clone(),
            build_overviews: true,
            min_zoom: 8,
            max_error_m: 1.0,
            delete_inputs: false,
        })
        .unwrap();

        assert_eq!(stats.kind, "terrain");
        assert_eq!(stats.border_tiles_merged, 1);
        assert!(stats.overviews_built >= 2);
        let oc = Connection::open(&out).unwrap();
        let z8_count: i64 = oc
            .query_row("SELECT COUNT(*) FROM tiles WHERE zoom_level = 8", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(z8_count, 1);
        let layer: String = oc
            .query_row(
                "SELECT value FROM metadata WHERE name = 'layer.json'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(layer.contains("quantized-mesh-1.0"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_3dtiles_unions_tileset_and_subtilesets() {
        let tmp = std::env::temp_dir().join("tin_merge_3dtiles_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let p1 = tmp.join("dept_a.sqlite");
        let p2 = tmp.join("dept_b.sqlite");
        let out = tmp.join("merged_3d.sqlite");

        for (path, uri, x0) in [
            (&p1, "sub/10_512_384.json", 512i64),
            (&p2, "sub/10_513_384.json", 513i64),
        ] {
            let c = Connection::open(path).unwrap();
            c.execute_batch(
                "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE subtilesets (uri TEXT PRIMARY KEY, data BLOB NOT NULL);
                 CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
            )
            .unwrap();
            let ts = format!(
                "{{\"asset\":{{\"version\":\"1.1\"}},\"root\":{{\"children\":[{{\"content\":{{\"uri\":\"{uri}\"}}}}]}}}}"
            );
            c.execute(
                "INSERT INTO metadata VALUES ('tileset.json', ?1)",
                params![ts],
            )
            .unwrap();
            c.execute(
                "INSERT INTO subtilesets VALUES (?1, ?2)",
                params![uri, b"{\"root\":{\"children\":[]}}".as_slice()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO tiles VALUES (10, ?1, 384, ?2)",
                params![x0, b"glb-bytes".as_slice()],
            )
            .unwrap();
        }

        let stats = merge_pyramids(&MergeConfig {
            inputs: vec![p1, p2],
            output: out.clone(),
            build_overviews: false,
            min_zoom: 0,
            max_error_m: 1.0,
            delete_inputs: false,
        })
        .unwrap();

        assert_eq!(stats.kind, "3dtiles");
        assert_eq!(stats.tiles_copied, 2);
        let oc = Connection::open(&out).unwrap();
        let ts: String = oc
            .query_row(
                "SELECT value FROM metadata WHERE name = 'tileset.json'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ts.contains("sub/10_512_384.json"));
        assert!(ts.contains("sub/10_513_384.json"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
