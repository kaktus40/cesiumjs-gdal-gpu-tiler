//! Bake a postal `address` property into an existing OGC 3D Tiles 1.1 archive.
//!
//! Optional enrichment tool (not part of the workspace binaries). Rust port of the former
//! `enrich_3dtiles_addresses.py`. Post-processes any 3D Tiles pyramid produced by
//! `cesium-tiler build3dtiles` (`.sqlite` archive or static directory) using an
//! `addresses.sqlite` database built by `build-geocoder`. Adds an `address` STRING column
//! to every glTF `EXT_structural_metadata` property table.
//!
//! 1. Pass 1 decodes every `.glb` and computes, per feature, its footprint centroid and
//!    horizontal radius (max distance of its vertices from the centroid).
//! 2. Every address point is assigned to the candidate building minimizing
//!    `distance(address, centroid) - radius` among its `k` nearest centroids, if that
//!    value is `<= --max-gap` meters. A building receiving several addresses keeps the
//!    closest one (plus `(+N)`).
//! 3. Pass 2 rewrites only the tiles containing at least one addressed feature.
//!
//! The input is never modified unless `--in-place` is given.

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const WGS84_A: f64 = 6378137.0;
const WGS84_E2: f64 = 6.69437999014e-3;
const EARTH_R: f64 = 6_371_008.8;

type Key = (i64, i64, i64);

fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S"));
}

#[derive(Parser)]
#[command(
    name = "enrich-3dtiles-addresses",
    about = "Bake an 'address' property into an existing 3D Tiles 1.1 archive (spatial join)."
)]
struct Args {
    /// 3D Tiles .sqlite archive or directory
    #[arg(short, long)]
    input: PathBuf,
    /// addresses.sqlite from build-geocoder
    #[arg(short, long)]
    geocoder: PathBuf,
    /// Output archive/directory (default: <input>_addresses)
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Modify the input archive directly
    #[arg(long)]
    in_place: bool,
    /// Max distance (m) between an address and a building footprint edge
    #[arg(long, default_value_t = 12.0)]
    max_gap: f64,
    /// Candidate buildings per address
    #[arg(short = 'k', long, default_value_t = 8)]
    neighbors: usize,
    /// Worker threads (default: 1/3 of logical cores)
    #[arg(short, long)]
    jobs: Option<usize>,
}

// --------------------------------------------------------------------------- geodesy

fn ecef_to_lonlat(x: f64, y: f64, z: f64) -> (f64, f64) {
    let b = WGS84_A * (1.0 - WGS84_E2).sqrt();
    let ep2 = (WGS84_A * WGS84_A - b * b) / (b * b);
    let p = x.hypot(y);
    let th = (z * WGS84_A).atan2(p * b);
    let lat = (z + ep2 * b * th.sin().powi(3)).atan2(p - WGS84_E2 * WGS84_A * th.cos().powi(3));
    (y.atan2(x).to_degrees(), lat.to_degrees())
}

fn lonlat_to_sphere(lon: f64, lat: f64) -> [f64; 3] {
    let (lo, la) = (lon.to_radians(), lat.to_radians());
    let c = la.cos();
    [
        EARTH_R * c * lo.cos(),
        EARTH_R * c * lo.sin(),
        EARTH_R * la.sin(),
    ]
}

// --------------------------------------------------------------------------- KD-tree

/// Minimal static 3D kd-tree (implicit, median split) with bounded k-NN queries.
struct KdTree {
    pts: Vec<[f64; 3]>,
    idx: Vec<u32>,
}

impl KdTree {
    fn new(pts: Vec<[f64; 3]>) -> Self {
        let mut idx: Vec<u32> = (0..pts.len() as u32).collect();
        Self::build(&pts, &mut idx, 0);
        KdTree { pts, idx }
    }
    fn build(pts: &[[f64; 3]], idx: &mut [u32], depth: usize) {
        if idx.len() <= 1 {
            return;
        }
        let d = depth % 3;
        let mid = idx.len() / 2;
        idx.select_nth_unstable_by(mid, |a, b| {
            pts[*a as usize][d].total_cmp(&pts[*b as usize][d])
        });
        let (l, r) = idx.split_at_mut(mid);
        Self::build(pts, l, depth + 1);
        Self::build(pts, &mut r[1..], depth + 1);
    }
    /// k nearest within `ub` (strict), sorted by distance: (dist, point index).
    fn query(&self, q: &[f64; 3], k: usize, ub: f64) -> Vec<(f64, usize)> {
        let mut best: Vec<(f64, usize)> = Vec::with_capacity(k + 1);
        self.rec(&self.idx, 0, q, k, ub * ub, &mut best);
        best.into_iter().map(|(d2, i)| (d2.sqrt(), i)).collect()
    }
    fn rec(
        &self,
        idx: &[u32],
        depth: usize,
        q: &[f64; 3],
        k: usize,
        ub2: f64,
        best: &mut Vec<(f64, usize)>,
    ) {
        if idx.is_empty() {
            return;
        }
        let mid = idx.len() / 2;
        let pi = idx[mid] as usize;
        let p = &self.pts[pi];
        let d2 = (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2);
        let bound = |b: &Vec<(f64, usize)>| {
            if b.len() == k {
                b[k - 1].0.min(ub2)
            } else {
                ub2
            }
        };
        if d2 < bound(best) {
            let pos = best.partition_point(|e| e.0 <= d2);
            best.insert(pos, (d2, pi));
            best.truncate(k);
        }
        let d = depth % 3;
        let diff = q[d] - p[d];
        let (near, far) = if diff < 0.0 {
            (&idx[..mid], &idx[mid + 1..])
        } else {
            (&idx[mid + 1..], &idx[..mid])
        };
        self.rec(near, depth + 1, q, k, ub2, best);
        if diff * diff < bound(best) {
            self.rec(far, depth + 1, q, k, ub2, best);
        }
    }
}

// --------------------------------------------------------------------------- tile storage

fn gunzip_if(data: Vec<u8>) -> Result<(Vec<u8>, bool)> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        GzDecoder::new(&data[..]).read_to_end(&mut out)?;
        Ok((out, true))
    } else {
        Ok((data, false))
    }
}

/// Uniform access to a 3D Tiles SQLite archive or static directory.
struct Archive {
    path: PathBuf,
    con: Option<Connection>,
}

impl Archive {
    fn open(path: &Path, writable: bool) -> Result<Self> {
        let con = if path.is_dir() {
            None
        } else {
            let fl = if writable {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            };
            Some(Connection::open_with_flags(
                path,
                fl | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?)
        };
        Ok(Archive {
            path: path.to_path_buf(),
            con,
        })
    }
    fn is_dir(&self) -> bool {
        self.con.is_none()
    }
    fn root_tileset(&self) -> Result<Value> {
        match &self.con {
            None => Ok(serde_json::from_slice(&std::fs::read(
                self.path.join("tileset.json"),
            )?)?),
            Some(c) => {
                let s: Option<String> = c
                    .query_row(
                        "SELECT value FROM metadata WHERE name = 'tileset.json'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                let s = s.ok_or_else(|| {
                    anyhow!(
                        "'{}' has no tileset.json metadata (not a 3D Tiles archive?)",
                        self.path.display()
                    )
                })?;
                Ok(serde_json::from_str(&s)?)
            }
        }
    }
    fn subtileset(&self, uri: &str) -> Result<Option<Value>> {
        let data = match &self.con {
            None => std::fs::read(self.path.join(uri)).ok(),
            Some(c) => c
                .query_row("SELECT data FROM subtilesets WHERE uri = ?", [uri], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()?,
        };
        match data {
            None => Ok(None),
            Some(d) => Ok(Some(serde_json::from_slice(&gunzip_if(d)?.0)?)),
        }
    }
    fn get_tile(&self, k: Key) -> Result<Option<Vec<u8>>> {
        Ok(match &self.con {
            None => std::fs::read(self.path.join(format!("{}/{}/{}.glb", k.0, k.1, k.2))).ok(),
            Some(c) => c
                .prepare_cached("SELECT tile_data FROM tiles WHERE zoom_level=? AND tile_column=? AND tile_row=?")?
                .query_row(params![k.0, k.1, k.2], |r| r.get(0))
                .optional()?,
        })
    }
}

/// POSIX-style os.path.normpath on '/'-separated relative paths.
fn normpath(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(l) if *l != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    if out.is_empty() {
        ".".into()
    } else {
        out.join("/")
    }
}

fn join(base: &str, uri: &str) -> String {
    if base.is_empty() {
        normpath(uri)
    } else {
        normpath(&format!("{base}/{uri}"))
    }
}

fn dirname(p: &str) -> String {
    p.rsplit_once('/')
        .map(|(d, _)| d.to_string())
        .unwrap_or_default()
}

/// Map (z, x, y) -> ECEF translation of the tile's transform, walking all sub-tilesets.
fn collect_tile_centers(arc: &Archive) -> Result<HashMap<Key, [f64; 3]>> {
    fn walk(
        arc: &Archive,
        node: &Value,
        base: &str,
        out: &mut HashMap<Key, [f64; 3]>,
    ) -> Result<()> {
        if let Some(uri) = node
            .get("content")
            .and_then(|c| c.get("uri"))
            .and_then(|u| u.as_str())
        {
            let full = join(base, uri);
            if uri.ends_with(".json") {
                if let Some(sub) = arc.subtileset(&full)? {
                    walk(arc, &sub["root"], &dirname(&full), out)?;
                }
            } else if uri.ends_with(".glb") {
                let parts: Vec<&str> = full[..full.len() - 4].split('/').collect();
                let parts = &parts[parts.len().saturating_sub(3)..];
                let tr = node.get("transform").and_then(|t| t.as_array());
                if let (Some(tr), 3) = (tr, parts.len()) {
                    let p: Result<Vec<i64>, _> = parts.iter().map(|s| s.parse::<i64>()).collect();
                    if let (Ok(p), true) = (p, tr.len() >= 15) {
                        let f = |i: usize| tr[i].as_f64().unwrap_or(0.0);
                        out.insert((p[0], p[1], p[2]), [f(12), f(13), f(14)]);
                    }
                }
            }
        }
        if let Some(ch) = node.get("children").and_then(|c| c.as_array()) {
            for c in ch {
                walk(arc, c, base, out)?;
            }
        }
        Ok(())
    }
    let mut out = HashMap::new();
    walk(arc, &arc.root_tileset()?["root"], "", &mut out)?;
    Ok(out)
}

// --------------------------------------------------------------------------- GLB helpers

struct Glb {
    gltf: Value,
    bin: Vec<u8>,
    gz: bool,
}

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        d.get(o..o + 4)
            .ok_or_else(|| anyhow!("truncated GLB"))?
            .try_into()?,
    ))
}

fn parse_glb(raw: Vec<u8>) -> Result<Glb> {
    let (data, gz) = gunzip_if(raw)?;
    if !data.starts_with(b"glTF") {
        bail!("not a GLB");
    }
    let jlen = u32_at(&data, 12)? as usize;
    let gltf: Value = serde_json::from_slice(
        data.get(20..20 + jlen)
            .ok_or_else(|| anyhow!("truncated GLB"))?,
    )?;
    let off = 20 + jlen;
    let blen = u32_at(&data, off)? as usize;
    let bin = data
        .get(off + 8..off + 8 + blen)
        .ok_or_else(|| anyhow!("truncated GLB"))?
        .to_vec();
    Ok(Glb { gltf, bin, gz })
}

/// Read an accessor as f64 values (row-major, `ncomp` per element, tightly packed).
fn read_accessor(g: &Glb, idx: usize) -> Result<(Vec<f64>, usize)> {
    let acc = &g.gltf["accessors"][idx];
    let bv = &g.gltf["bufferViews"][acc["bufferView"]
        .as_u64()
        .ok_or_else(|| anyhow!("no bufferView"))? as usize];
    let ncomp = match acc["type"].as_str() {
        Some("SCALAR") => 1,
        Some("VEC2") => 2,
        Some("VEC3") => 3,
        Some("VEC4") => 4,
        t => bail!("unsupported accessor type {t:?}"),
    };
    let count = acc["count"].as_u64().unwrap_or(0) as usize * ncomp;
    let start =
        (bv["byteOffset"].as_u64().unwrap_or(0) + acc["byteOffset"].as_u64().unwrap_or(0)) as usize;
    let (size, f): (usize, fn(&[u8]) -> f64) = match acc["componentType"].as_u64() {
        Some(5120) => (1, |b| b[0] as i8 as f64),
        Some(5121) => (1, |b| b[0] as f64),
        Some(5122) => (2, |b| i16::from_le_bytes([b[0], b[1]]) as f64),
        Some(5123) => (2, |b| u16::from_le_bytes([b[0], b[1]]) as f64),
        Some(5125) => (4, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        Some(5126) => (4, |b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        t => bail!("unsupported componentType {t:?}"),
    };
    let bytes = g
        .bin
        .get(start..start + count * size)
        .ok_or_else(|| anyhow!("accessor out of range"))?;
    Ok((bytes.chunks_exact(size).map(f).collect(), ncomp))
}

struct Footprints {
    lon: Vec<f64>,
    lat: Vec<f64>,
    rad: Vec<f32>,
}

/// Per-feature centroid lon/lat and horizontal radius (m) of a GLB tile.
fn feature_footprints(raw: Vec<u8>, c: [f64; 3]) -> Result<Footprints> {
    let g = parse_glb(raw)?;
    let prim = &g.gltf["meshes"][0]["primitives"][0];
    let ip = prim["attributes"]["POSITION"]
        .as_u64()
        .ok_or_else(|| anyhow!("no POSITION"))? as usize;
    let iff = prim["attributes"]["_FEATURE_ID_0"]
        .as_u64()
        .ok_or_else(|| anyhow!("no _FEATURE_ID_0"))? as usize;
    let (pos, pc) = read_accessor(&g, ip)?;
    let (fid, _) = read_accessor(&g, iff)?;
    if pc != 3 {
        bail!("POSITION is not VEC3");
    }
    let nfeat = g.gltf["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"]
        .as_u64()
        .ok_or_else(|| anyhow!("no property table"))? as usize;
    let nv = pos.len() / 3;
    let fid: Vec<usize> = fid.iter().map(|&v| v as usize).collect();
    if fid.len() < nv || fid.iter().take(nv).any(|&f| f >= nfeat) {
        bail!("feature id out of range");
    }
    // glTF Y-up -> ECEF Z-up offsets (inverse of [dx, dz, -dy])
    let e: Vec<[f64; 3]> = (0..nv)
        .map(|i| {
            [
                pos[3 * i] + c[0],
                -pos[3 * i + 2] + c[1],
                pos[3 * i + 1] + c[2],
            ]
        })
        .collect();
    let mut cnt = vec![0f64; nfeat];
    let mut cen = vec![[0f64; 3]; nfeat];
    for (v, &f) in e.iter().zip(&fid) {
        cnt[f] += 1.0;
        for k in 0..3 {
            cen[f][k] += v[k];
        }
    }
    for (cc, n) in cen.iter_mut().zip(&cnt) {
        let n = if *n == 0.0 { 1.0 } else { *n };
        cc.iter_mut().for_each(|x| *x /= n);
    }
    let up: Vec<[f64; 3]> = cen
        .iter()
        .map(|p| {
            let mut n = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            if n == 0.0 {
                n = 1.0;
            }
            [p[0] / n, p[1] / n, p[2] / n]
        })
        .collect();
    let mut rad = vec![0f64; nfeat];
    for (v, &f) in e.iter().zip(&fid) {
        let d = [v[0] - cen[f][0], v[1] - cen[f][1], v[2] - cen[f][2]];
        let u = up[f];
        let dot = d[0] * u[0] + d[1] * u[1] + d[2] * u[2];
        let h = ((d[0] - dot * u[0]).powi(2)
            + (d[1] - dot * u[1]).powi(2)
            + (d[2] - dot * u[2]).powi(2))
        .sqrt();
        if h > rad[f] {
            rad[f] = h;
        }
    }
    let (lon, lat) = cen.iter().map(|p| ecef_to_lonlat(p[0], p[1], p[2])).unzip();
    Ok(Footprints {
        lon,
        lat,
        rad: rad.into_iter().map(|r| r as f32).collect(),
    })
}

fn add_address_property(raw: Vec<u8>, labels: &[String]) -> Result<Vec<u8>> {
    let Glb {
        mut gltf,
        mut bin,
        gz,
    } = parse_glb(raw)?;
    let count =
        gltf["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"].as_u64();
    if count != Some(labels.len() as u64) {
        bail!("feature count mismatch");
    }
    let mut push = |gltf: &mut Value, payload: &[u8]| -> Result<usize> {
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let off = bin.len();
        bin.extend_from_slice(if payload.is_empty() { &[0] } else { payload });
        let bvs = gltf["bufferViews"]
            .as_array_mut()
            .ok_or_else(|| anyhow!("no bufferViews"))?;
        bvs.push(json!({"buffer": 0, "byteOffset": off, "byteLength": payload.len().max(1)}));
        Ok(bvs.len() - 1)
    };
    let mut values = Vec::new();
    let mut offsets = Vec::with_capacity(4 * (labels.len() + 1));
    offsets.extend_from_slice(&0u32.to_le_bytes());
    for s in labels {
        values.extend_from_slice(s.as_bytes());
        offsets.extend_from_slice(&(values.len() as u32).to_le_bytes());
    }
    let bv_vals = push(&mut gltf, &values)?;
    let bv_offs = push(&mut gltf, &offsets)?;
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    let ext = &mut gltf["extensions"]["EXT_structural_metadata"];
    let cls = ext["propertyTables"][0]["class"]
        .as_str()
        .ok_or_else(|| anyhow!("no class"))?
        .to_string();
    ext["schema"]["classes"][&cls]["properties"]["address"] = json!({"type": "STRING"});
    ext["propertyTables"][0]["properties"]["address"] =
        json!({"values": bv_vals, "stringOffsets": bv_offs});
    gltf["buffers"][0]["byteLength"] = json!(bin.len());

    let mut js = serde_json::to_vec(&gltf)?;
    while js.len() % 4 != 0 {
        js.push(b' ');
    }
    let total = 12 + 8 + js.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    for v in [0x46546C67u32, 2, total as u32, js.len() as u32, 0x4E4F534A] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&js);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E4942u32.to_le_bytes());
    out.extend_from_slice(&bin);
    if gz {
        let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
        e.write_all(&out)?;
        Ok(e.finish()?)
    } else {
        Ok(out)
    }
}

// --------------------------------------------------------------------------- main

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), t)?;
        }
    }
    Ok(())
}

fn ro(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let jobs = args.jobs.unwrap_or_else(|| {
        (std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            / 3)
        .max(1)
    });
    // SAFETY: plain libc call lowering our own priority.
    #[cfg(unix)]
    unsafe {
        libc::nice(5);
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build_global()?;

    let src = &args.input;
    let geo_path = &args.geocoder;
    if !src.exists() || !geo_path.exists() {
        bail!("input or geocoder path does not exist");
    }
    let gcon = ro(geo_path)?;
    let fmt: Option<String> = gcon
        .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
            r.get(0)
        })
        .optional()?;
    if fmt.as_deref() != Some("cesium-geocoder") {
        bail!("'{}' is not a cesium-geocoder database", geo_path.display());
    }

    let t0 = Instant::now();
    let arc = Archive::open(src, false)?;
    log("Reading tileset hierarchy…");
    let centers = collect_tile_centers(&arc)?;
    let mut keys: Vec<Key> = centers.keys().copied().collect();
    keys.sort();
    log(&format!("{} tiles referenced", keys.len()));

    // ---- Pass 1: feature footprints
    let done = std::sync::atomic::AtomicUsize::new(0);
    let res: Vec<Vec<(Key, Footprints)>> = keys
        .par_chunks(64)
        .map(|chunk| -> Result<Vec<(Key, Footprints)>> {
            let a = Archive::open(src, false)?;
            let mut out = Vec::new();
            for &k in chunk {
                if let Some(raw) = a.get_tile(k)? {
                    if let Ok(fp) = feature_footprints(raw, centers[&k]) {
                        out.push((k, fp));
                    }
                }
            }
            let d = done.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed) + chunk.len();
            print!("\r  pass 1: {d}/{} tiles", keys.len());
            std::io::stdout().flush().ok();
            Ok(out)
        })
        .collect::<Result<_>>()?;
    println!();
    let (mut tile_keys, mut tile_n) = (Vec::new(), Vec::new());
    let (mut f_tile, mut f_fid, mut f_rad, mut pts) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut w, mut s, mut e, mut n) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for (k, fp) in res.into_iter().flatten() {
        let ti = tile_keys.len() as u32;
        tile_keys.push(k);
        tile_n.push(fp.lon.len());
        for i in 0..fp.lon.len() {
            f_tile.push(ti);
            f_fid.push(i as u32);
            f_rad.push(fp.rad[i]);
            pts.push(lonlat_to_sphere(fp.lon[i], fp.lat[i]));
            (w, e, s, n) = (
                w.min(fp.lon[i]),
                e.max(fp.lon[i]),
                s.min(fp.lat[i]),
                n.max(fp.lat[i]),
            );
        }
    }
    if tile_keys.is_empty() {
        bail!("No decodable tiles found");
    }
    let nf = f_tile.len();
    log(&format!("{nf} features indexed; building KD-tree…"));
    let tree = KdTree::new(pts);

    // ---- Assignment: address -> best building
    let m = 0.01;
    let mut best_score = vec![f32::INFINITY; nf];
    let mut best_addr = vec![0i64; nf];
    let mut extra = vec![0i32; nf];
    let reach = f_rad.iter().fold(0f32, |a, &b| a.max(b)) as f64 + args.max_gap;
    let ub = reach.min(250.0);
    let k = args.neighbors.max(1);
    let mut st = gcon.prepare(
        "SELECT a.id, a.lon, a.lat FROM addresses_rtree r JOIN addresses a ON a.id = r.id \
         WHERE r.max_lon >= ? AND r.min_lon <= ? AND r.max_lat >= ? AND r.min_lat <= ?",
    )?;
    let mut rows = st.query(params![w - m, e + m, s - m, n + m])?;
    let (mut total_addr, mut assigned) = (0usize, 0usize);
    loop {
        let mut batch: Vec<(i64, f64, f64)> = Vec::with_capacity(500_000);
        while batch.len() < 500_000 {
            match rows.next()? {
                Some(r) => batch.push((r.get(0)?, r.get(1)?, r.get(2)?)),
                None => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        let hits: Vec<Option<(usize, f32)>> = batch
            .par_iter()
            .map(|&(_, lon, lat)| {
                let mut best: Option<(usize, f64)> = None;
                for (d, i) in tree.query(&lonlat_to_sphere(lon, lat), k, ub) {
                    let sc = d - f_rad[i] as f64;
                    if best.is_none_or(|(_, b)| sc < b) {
                        best = Some((i, sc));
                    }
                }
                best.map(|(i, sc)| (i, sc as f32))
                    .filter(|&(_, sc)| sc as f64 <= args.max_gap)
            })
            .collect();
        total_addr += batch.len();
        for (h, &(aid, _, _)) in hits.iter().zip(&batch) {
            let Some((b, sv)) = *h else { continue };
            assigned += 1;
            if best_score[b] == f32::INFINITY {
                (best_score[b], best_addr[b]) = (sv, aid);
            } else {
                extra[b] += 1;
                if sv < best_score[b] {
                    (best_score[b], best_addr[b]) = (sv, aid);
                }
            }
        }
        print!("\r  join: {total_addr} addresses -> {assigned} matched");
        std::io::stdout().flush().ok();
    }
    println!();
    drop(rows);
    drop(st);
    drop(tree);
    let addressed: Vec<usize> = (0..nf).filter(|&i| best_score[i] < f32::INFINITY).collect();
    log(&format!(
        "{} / {nf} features receive an address",
        addressed.len()
    ));
    if addressed.is_empty() {
        bail!("No address matched any building (different areas?)");
    }

    // ---- Output target
    let dst = if args.in_place {
        src.clone()
    } else {
        let d = args.output.clone().unwrap_or_else(|| {
            let stem = src.file_stem().unwrap_or_default().to_string_lossy();
            let ext = src
                .extension()
                .map(|x| format!(".{}", x.to_string_lossy()))
                .unwrap_or_default();
            src.with_file_name(format!("{stem}_addresses{ext}"))
        });
        if d.exists() {
            bail!("Output '{}' already exists", d.display());
        }
        log(&format!(
            "Copying '{}' -> '{}'…",
            src.display(),
            d.display()
        ));
        if arc.is_dir() {
            copy_dir(src, &d)?;
        } else {
            std::fs::copy(src, &d).context("copying archive")?;
        }
        d
    };
    drop(arc);

    // ---- Pass 2: rewrite tiles with addressed features (grouped per tile, stable order)
    let mut per_tile: Vec<Vec<usize>> = vec![Vec::new(); tile_keys.len()];
    for &i in &addressed {
        per_tile[f_tile[i] as usize].push(i);
    }
    let jobs_list: Vec<usize> = (0..tile_keys.len())
        .filter(|&t| !per_tile[t].is_empty())
        .collect();
    let out_arc = Archive::open(&dst, true)?;
    let mut written = 0usize;
    for group in jobs_list.chunks(32 * jobs) {
        let res: Vec<(Key, Vec<u8>)> = group
            .par_chunks(32)
            .map(|chunk| -> Result<Vec<(Key, Vec<u8>)>> {
                let a = Archive::open(src, false)?;
                let geo = ro(geo_path)?;
                let mut q = geo.prepare_cached("SELECT label FROM addresses WHERE id = ?")?;
                let mut out = Vec::new();
                for &ti in chunk {
                    let key = tile_keys[ti];
                    let Some(raw) = a.get_tile(key)? else {
                        continue;
                    };
                    let mut labels = vec![String::new(); tile_n[ti]];
                    for &f in &per_tile[ti] {
                        let s: String = q
                            .query_row([best_addr[f]], |r| r.get(0))
                            .optional()?
                            .unwrap_or_default();
                        labels[f_fid[f] as usize] = if !s.is_empty() && extra[f] > 0 {
                            format!("{s} (+{})", extra[f])
                        } else {
                            s
                        };
                    }
                    match add_address_property(raw, &labels) {
                        Ok(d) => out.push((key, d)),
                        Err(e) => eprintln!("\n  warning: tile {key:?} skipped ({e})"),
                    }
                }
                Ok(out)
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        match &out_arc.con {
            None => {
                for ((z, x, y), data) in &res {
                    let p = dst.join(format!("{z}/{x}/{y}.glb"));
                    let tmp = p.with_extension("glb.tmp");
                    std::fs::write(&tmp, data)?;
                    std::fs::rename(&tmp, &p)?;
                }
            }
            Some(c) => {
                let tx = c.unchecked_transaction()?;
                {
                    let mut up = tx.prepare_cached(
                        "UPDATE tiles SET tile_data=? WHERE zoom_level=? AND tile_column=? AND tile_row=?",
                    )?;
                    for ((z, x, y), data) in &res {
                        up.execute(params![data, z, x, y])?;
                    }
                }
                tx.commit()?;
            }
        }
        written += res.len();
        print!("\r  pass 2: {written}/{} tiles rewritten", jobs_list.len());
        std::io::stdout().flush().ok();
    }
    println!();
    if let Some(c) = &out_arc.con {
        let name = geo_path.file_name().unwrap_or_default().to_string_lossy();
        c.execute(
            "INSERT OR REPLACE INTO metadata (name, value) VALUES ('address_enrichment', ?)",
            [format!(
                "{name}; max_gap={} m; {} features",
                fmt_py_float(args.max_gap),
                addressed.len()
            )],
        )?;
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    }
    log(&format!(
        "Done in {:.1} s -> '{}'",
        t0.elapsed().as_secs_f64(),
        dst.display()
    ));
    log(&format!(
        "View it with: cesium-viewer <terrain> --tiles3d {} --geocoder {}",
        dst.display(),
        geo_path.display()
    ));
    Ok(())
}

/// Format a float like Python's `str(float)` (e.g. 12.0 -> "12.0").
fn fmt_py_float(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}
