//! Optional offline cadastral parcel search (`/api/parcelle/*`) and draped MVT tiles
//! (`/cadastre/tiles/{z}/{x}/{y}.pbf`).
//!
//! Served when `cesium-viewer --cadastre <cadastre.sqlite>` is given. The database is produced by
//! `cesium-tiler build-cadastre` and contains:
//! - `parcelles (id, idu, label, numero, section, feuille, code_dep, code_com, nom_com,
//!   lon, lat, area_m2, min_lon, max_lon, min_lat, max_lat, wkb)`
//! - `parcelles_fts` — FTS5 external-content index over the searchable attributes
//! - `parcelles_trgm` — FTS5 trigram index on `idu` (substring / typo fuzzy search)
//! - `parcelles_rtree` — R*Tree spatial index `(id, min_lon, max_lon, min_lat, max_lat)`
//! - `tiles` + `metadata` — MBTiles-compatible vector tiles (gzip `pbf`), TMS row order
//!
//! Uses only the statically bundled SQLite: zero GDAL. WKB is parsed directly for exact
//! point-in-polygon reverse lookup and GeoJSON highlight geometry.

use crate::geocoder::{build_fts5_query, haversine_m, json_str};
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One cadastral parcel search / reverse result.
#[derive(Debug, Clone)]
pub struct ParcelHit {
    pub id: i64,
    pub idu: String,
    pub label: String,
    pub numero: String,
    pub section: String,
    pub feuille: String,
    pub code_dep: String,
    pub code_com: String,
    pub nom_com: String,
    pub lon: f64,
    pub lat: f64,
    pub area_m2: f64,
    pub distance_m: Option<f64>,
}

/// Pool of read-only connections to a cadastral database.
pub struct CadastrePool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    pub count: u64,
    pub layer: String,
    pub feature_id: String,
    pub minzoom: u8,
    pub maxzoom: u8,
    pub bounds: [f64; 4],
    has_trigram: bool,
}

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open cadastral DB '{}'", path.display()))?;
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA cache_size = -131072;
         PRAGMA mmap_size = 1073741824;
         PRAGMA temp_store = MEMORY;",
    );
    Ok(conn)
}

impl CadastrePool {
    /// Open and validate a `cesium-tiler build-cadastre` database.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = open_conn(path)?;
        let meta = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT value FROM metadata WHERE name = ?1",
                params![name],
                |r| r.get::<_, String>(0),
            )
            .ok()
        };
        let profile = meta("cesium_profile").unwrap_or_default();
        if profile != "cadastre" {
            return Err(anyhow!(
                "'{}' is not a cadastral database (metadata cesium_profile = '{}'); \
                 build it with `cesium-tiler build-cadastre`",
                path.display(),
                if profile.is_empty() {
                    "missing"
                } else {
                    profile.as_str()
                }
            ));
        }
        let count = meta("count")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let layer = meta("layer").unwrap_or_else(|| "parcelles".to_string());
        let feature_id = meta("feature_id").unwrap_or_else(|| "idu".to_string());
        let minzoom = meta("minzoom")
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(0);
        let maxzoom = meta("maxzoom")
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(14);
        let bounds = meta("bounds")
            .and_then(|s| {
                let nums: Vec<f64> = s
                    .split(',')
                    .filter_map(|p| p.trim().parse::<f64>().ok())
                    .collect();
                (nums.len() == 4).then(|| [nums[0], nums[1], nums[2], nums[3]])
            })
            .unwrap_or([-180.0, -90.0, 180.0, 90.0]);
        let has_trigram = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='parcelles_trgm'",
                [],
                |_| Ok(()),
            )
            .is_ok();
        Ok(Self {
            path: path.to_path_buf(),
            idle: Mutex::new(vec![conn]),
            count,
            layer,
            feature_id,
            minzoom,
            maxzoom,
            bounds,
            has_trigram,
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = match self.idle.lock().unwrap().pop() {
            Some(c) => c,
            None => open_conn(&self.path)?,
        };
        let res = f(&conn);
        let mut guard = self.idle.lock().unwrap();
        if guard.len() < 16 {
            guard.push(conn);
        }
        res
    }

    /// Accent-insensitive search over IDU / section / number / commune, plus forgiving fallbacks.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<ParcelHit>> {
        let limit = limit.clamp(1, 30);
        let raw = query.trim();
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            // 1. Exact IDU hit (national PCI identifier) always comes first.
            let mut hits = Vec::new();
            if raw.len() >= 6 {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com,
                            lon, lat, area_m2
                     FROM parcelles WHERE upper(idu) = upper(?1) LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![raw, limit as i64], row_to_hit)?;
                for row in rows {
                    hits.push(row?);
                }
            }

            // 2. FTS5 prefix search, then an alpha/digit-split variant (e.g. "75117000DI0067"
            //    -> "75117000 DI 0067" so it matches the label's section + number tokens).
            if hits.len() < limit {
                for expr in search_expressions(raw) {
                    let found = run_fts(conn, &expr, limit * 4)?;
                    merge_hits(&mut hits, found);
                    if hits.len() >= limit {
                        break;
                    }
                }
            }

            // 3. Last-resort substring scan (bounded) for partial numbers / names.
            if hits.is_empty() {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com,
                            lon, lat, area_m2
                     FROM parcelles
                     WHERE label LIKE '%' || ?1 || '%' OR idu LIKE '%' || ?1 || '%'
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![raw, (limit * 4) as i64], row_to_hit)?;
                for row in rows {
                    hits.push(row?);
                }
            }

            // 4. FTS5 trigram fuzzy fallback on IDU (substring / typo search).
            if hits.is_empty() && self.has_trigram {
                hits = run_trigram(conn, raw, limit)?;
            }

            hits.truncate(limit);
            Ok(hits)
        })
    }

    /// Exact point-in-polygon reverse lookup (R*Tree candidate window + WKB ray casting).
    pub fn reverse(&self, lon: f64, lat: f64) -> Result<Option<ParcelHit>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT p.id, p.idu, p.label, p.numero, p.section, p.feuille, p.code_dep,
                        p.code_com, p.nom_com, p.lon, p.lat, p.area_m2, p.wkb
                 FROM parcelles_rtree r JOIN parcelles p ON p.id = r.id
                 WHERE r.min_lon <= ?1 AND r.max_lon >= ?1 AND r.min_lat <= ?2 AND r.max_lat >= ?2
                 LIMIT 500",
            )?;
            let rows = stmt.query_map(params![lon, lat], |row| {
                let hit = row_to_hit_idx(row, 0)?;
                let wkb: Vec<u8> = row.get(12)?;
                Ok((hit.clone(), wkb))
            })?;
            let mut best: Option<(ParcelHit, f64)> = None;
            for row in rows {
                let (hit, wkb) = row?;
                let Some(geom) = parse_wkb(&wkb) else {
                    continue;
                };
                if !geom.contains(lon, lat) {
                    continue;
                }
                let area = hit.area_m2.max(0.0);
                if best.as_ref().is_none_or(|(_, a)| area < *a) {
                    let mut h = hit.clone();
                    h.distance_m = Some(haversine_m(lon, lat, h.lon, h.lat));
                    best = Some((h, area));
                }
            }
            Ok(best.map(|(h, _)| h))
        })
    }

    /// Full parcel record + GeoJSON geometry, by database `id` or national `idu`.
    pub fn detail(
        &self,
        id: Option<i64>,
        idu: Option<&str>,
    ) -> Result<Option<(ParcelHit, String)>> {
        self.with_conn(|conn| {
            let sql = "SELECT id, idu, label, numero, section, feuille, code_dep, code_com,
                              nom_com, lon, lat, area_m2, wkb
                       FROM parcelles WHERE ";
            let (query, param): (String, rusqlite::types::Value) = match (id, idu) {
                (Some(id), _) => (
                    format!("{sql}id = ?1 LIMIT 1"),
                    rusqlite::types::Value::Integer(id),
                ),
                (None, Some(idu)) => (
                    format!("{sql}upper(idu) = upper(?1) LIMIT 1"),
                    rusqlite::types::Value::Text(idu.to_string()),
                ),
                _ => return Ok(None),
            };
            let mut stmt = conn.prepare_cached(&query)?;
            let mut rows = stmt.query_map(params![param], |row| {
                let hit = row_to_hit_idx(row, 0)?;
                let wkb: Vec<u8> = row.get(12)?;
                Ok((hit, wkb))
            })?;
            let Some(row) = rows.next() else {
                return Ok(None);
            };
            let (hit, wkb) = row?;
            let Some(geom) = parse_wkb(&wkb) else {
                return Ok(None);
            };
            Ok(Some((hit, geom.to_geojson())))
        })
    }

    /// Read one MVT tile (XYZ coordinates) from the MBTiles-compatible `tiles` table.
    pub fn tile(&self, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
        if z < self.minzoom || z > self.maxzoom {
            return Ok(None);
        }
        let n = 1u64 << z;
        if x as u64 >= n || y as u64 >= n {
            return Ok(None);
        }
        let tms_row = (n - 1 - y as u64) as i64;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT tile_data FROM tiles
                 WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
            )?;
            let mut rows = stmt.query(params![z as i64, x as i64, tms_row])?;
            Ok(rows
                .next()?
                .map(|row| row.get::<_, Vec<u8>>(0))
                .transpose()?)
        })
    }
}

fn search_expressions(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(q) = build_fts5_query(raw, false) {
        out.push(q);
    }
    // Split letter/digit boundaries: "75117000DI0067" -> "75117000 DI 0067".
    let mut split = String::with_capacity(raw.len() + 8);
    let mut prev: Option<char> = None;
    for c in raw.chars() {
        if let Some(p) = prev {
            if p.is_alphanumeric()
                && c.is_alphanumeric()
                && p.is_ascii_digit() != c.is_ascii_digit()
            {
                split.push(' ');
            }
        }
        split.push(c);
        prev = Some(c);
    }
    if split != raw {
        if let Some(q) = build_fts5_query(&split, true) {
            if !out.contains(&q) {
                out.push(q);
            }
        }
    }
    if let Some(q) = build_fts5_query(raw, true) {
        if !out.contains(&q) {
            out.push(q);
        }
    }
    out
}

fn merge_hits(into: &mut Vec<ParcelHit>, found: Vec<ParcelHit>) {
    for hit in found {
        if !into.iter().any(|h| h.id == hit.id) {
            into.push(hit);
        }
    }
}

fn run_fts(conn: &Connection, match_expr: &str, limit: usize) -> Result<Vec<ParcelHit>> {
    let candidates = limit.clamp(40, 400) as i64;
    let mut stmt = conn.prepare_cached(
        "SELECT p.id, p.idu, p.label, p.numero, p.section, p.feuille, p.code_dep,
                p.code_com, p.nom_com, p.lon, p.lat, p.area_m2
         FROM (SELECT rowid FROM parcelles_fts WHERE parcelles_fts MATCH ?1 LIMIT ?2) f
         JOIN parcelles p ON p.id = f.rowid",
    )?;
    let rows = stmt.query_map(params![match_expr, candidates], row_to_hit)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn row_to_hit(r: &rusqlite::Row<'_>) -> rusqlite::Result<ParcelHit> {
    row_to_hit_idx(r, 0)
}

fn row_to_hit_idx(r: &rusqlite::Row<'_>, base: usize) -> rusqlite::Result<ParcelHit> {
    Ok(ParcelHit {
        id: r.get(base)?,
        idu: r.get(base + 1)?,
        label: r.get(base + 2)?,
        numero: r.get::<_, Option<String>>(base + 3)?.unwrap_or_default(),
        section: r.get::<_, Option<String>>(base + 4)?.unwrap_or_default(),
        feuille: r.get::<_, Option<String>>(base + 5)?.unwrap_or_default(),
        code_dep: r.get::<_, Option<String>>(base + 6)?.unwrap_or_default(),
        code_com: r.get::<_, Option<String>>(base + 7)?.unwrap_or_default(),
        nom_com: r.get::<_, Option<String>>(base + 8)?.unwrap_or_default(),
        lon: r.get(base + 9)?,
        lat: r.get(base + 10)?,
        area_m2: r.get::<_, Option<f64>>(base + 11)?.unwrap_or_default(),
        distance_m: None,
    })
}

/// Fold accents/diacritics to ASCII and lowercase, for trigram substring matching.
/// French addresses are the primary target; combining marks are dropped as well.
pub fn fold_fuzzy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let folded = match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
            'ď' | 'đ' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
            'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
            'ř' | 'ŕ' => 'r',
            'ś' | 'š' | 'ş' | 'ŝ' => 's',
            'ť' | 'ţ' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' | 'ŷ' => 'y',
            'ž' | 'ź' | 'ż' => 'z',
            'æ' | 'Æ' => 'a',
            'œ' | 'Œ' => 'o',
            c if ('\u{0300}'..='\u{036f}').contains(&c) => continue,
            c => c,
        };
        out.push(folded.to_ascii_lowercase());
    }
    out
}

/// FTS5 trigram substring fallback (accent-insensitive), re-ranked by label length.
fn run_trigram(conn: &Connection, raw: &str, limit: usize) -> Result<Vec<ParcelHit>> {
    let Some(expr) = trigram_match_expr(raw) else {
        return Ok(Vec::new());
    };
    let candidates = (limit * 10).clamp(40, 400) as i64;
    let mut stmt = conn.prepare_cached(
        "SELECT id, idu, label, numero, section, feuille, code_dep, code_com, nom_com, lon, lat, area_m2
         FROM (SELECT rowid FROM parcelles_trgm WHERE parcelles_trgm MATCH ?1 LIMIT ?2) f
         JOIN parcelles p ON p.id = f.rowid",
    )?;
    let rows = stmt.query_map(params![expr, candidates], row_to_hit)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    out.sort_by(|a, b| {
        a.label
            .len()
            .cmp(&b.label.len())
            .then(a.label.cmp(&b.label))
    });
    out.dedup_by(|a, b| a.label == b.label);
    out.truncate(limit);
    Ok(out)
}

/// Longest (>= 3 chars) folded query token, suitable for an FTS5 trigram MATCH.
fn trigram_match_expr(raw: &str) -> Option<String> {
    let mut best = String::new();
    for token in raw.split(|c: char| !c.is_alphanumeric()) {
        let token = fold_fuzzy(token);
        if token.chars().count() >= 3 && token.len() > best.len() {
            best = token;
        }
    }
    (!best.is_empty()).then(|| format!("\"{best}\""))
}

/// Serialize one parcel as a JSON object (without geometry).
pub fn hit_json(h: &ParcelHit) -> String {
    let dist = h
        .distance_m
        .map(|d| format!(",\"distance_m\":{d:.1}"))
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"idu\":{},\"label\":{},\"numero\":{},\"section\":{},\"feuille\":{},\"code_dep\":{},\"code_com\":{},\"nom_com\":{},\"lon\":{:.7},\"lat\":{:.7},\"area_m2\":{:.1}{dist}}}",
        h.id,
        json_str(&h.idu),
        json_str(&h.label),
        json_str(&h.numero),
        json_str(&h.section),
        json_str(&h.feuille),
        json_str(&h.code_dep),
        json_str(&h.code_com),
        json_str(&h.nom_com),
        h.lon,
        h.lat,
        h.area_m2
    )
}

// --- Minimal WKB parser (2D polygons / multipolygons, OGC & ISO, either byte order) ---

#[derive(Debug, Clone)]
enum Geom {
    Polygon(Vec<Vec<(f64, f64)>>),
    MultiPolygon(Vec<Vec<Vec<(f64, f64)>>>),
}

impl Geom {
    fn contains(&self, lon: f64, lat: f64) -> bool {
        match self {
            Geom::Polygon(rings) => polygon_contains(rings, lon, lat),
            Geom::MultiPolygon(polys) => polys.iter().any(|r| polygon_contains(r, lon, lat)),
        }
    }

    fn to_geojson(&self) -> String {
        match self {
            Geom::Polygon(rings) => format!(
                "{{\"type\":\"Polygon\",\"coordinates\":{}}}",
                rings_json(rings)
            ),
            Geom::MultiPolygon(polys) => {
                let parts: Vec<String> = polys.iter().map(|r| rings_json(r)).collect();
                format!(
                    "{{\"type\":\"MultiPolygon\",\"coordinates\":[{}]}}",
                    parts.join(",")
                )
            }
        }
    }
}

fn rings_json(rings: &[Vec<(f64, f64)>]) -> String {
    let mut out = String::from("[");
    for (i, ring) in rings.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('[');
        for (j, (x, y)) in ring.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&format!("[{x:.7},{y:.7}]"));
        }
        out.push(']');
    }
    out.push(']');
    out
}

fn polygon_contains(rings: &[Vec<(f64, f64)>], lon: f64, lat: f64) -> bool {
    let Some(outer) = rings.first() else {
        return false;
    };
    if !point_in_ring(outer, lon, lat) {
        return false;
    }
    !rings
        .iter()
        .skip(1)
        .any(|hole| point_in_ring(hole, lon, lat))
}

fn point_in_ring(ring: &[(f64, f64)], x: f64, y: f64) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let (xi, yi) = ring[i];
        let (xj, yj) = ring[j];
        let intersects = ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

struct WkbReader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> WkbReader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let out = self.b.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self, le: bool) -> Option<u32> {
        let b = self.take(4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    fn f64(&mut self, le: bool) -> Option<f64> {
        let b = self.take(8)?;
        let arr = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        Some(if le {
            f64::from_le_bytes(arr)
        } else {
            f64::from_be_bytes(arr)
        })
    }
}

fn parse_wkb(bytes: &[u8]) -> Option<Geom> {
    let mut r = WkbReader::new(bytes);
    parse_geom(&mut r, 0)
}

fn parse_geom(r: &mut WkbReader<'_>, depth: usize) -> Option<Geom> {
    if depth > 4 {
        return None;
    }
    let order = r.u8()?;
    let le = order == 1;
    let raw = r.u32(le)?;
    let mut base = raw;
    let mut is_z = false;
    if base & 0x8000_0000 != 0 {
        is_z = true;
        base &= 0x7fff_ffff;
    }
    if base & 0x4000_0000 != 0 {
        base &= 0xbfff_ffff;
    }
    let has_srid = base & 0x2000_0000 != 0;
    base &= 0xdfff_ffff;
    if base >= 1000 {
        is_z = true;
        base %= 1000;
    }
    if has_srid {
        let _ = r.u32(le)?;
    }
    let dims = if is_z { 3 } else { 2 };
    match base {
        3 => {
            let nrings = r.u32(le)? as usize;
            if nrings > 1_000_000 {
                return None;
            }
            let mut rings = Vec::with_capacity(nrings);
            for _ in 0..nrings {
                let npts = r.u32(le)? as usize;
                if npts > 10_000_000 {
                    return None;
                }
                let mut ring = Vec::with_capacity(npts);
                for _ in 0..npts {
                    let x = r.f64(le)?;
                    let y = r.f64(le)?;
                    for _ in 2..dims {
                        let _ = r.f64(le)?;
                    }
                    ring.push((x, y));
                }
                rings.push(ring);
            }
            Some(Geom::Polygon(rings))
        }
        6 => {
            let n = r.u32(le)? as usize;
            if n > 1_000_000 {
                return None;
            }
            let mut polys = Vec::with_capacity(n);
            for _ in 0..n {
                match parse_geom(r, depth + 1)? {
                    Geom::Polygon(rings) => polys.push(rings),
                    Geom::MultiPolygon(mut nested) => polys.append(&mut nested),
                }
            }
            Some(Geom::MultiPolygon(polys))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le_u32(v: u32) -> [u8; 4] {
        v.to_le_bytes()
    }

    fn polygon_wkb(rings: &[&[(f64, f64)]]) -> Vec<u8> {
        let mut b = Vec::new();
        b.push(1);
        b.extend_from_slice(&le_u32(3));
        b.extend_from_slice(&le_u32(rings.len() as u32));
        for ring in rings {
            b.extend_from_slice(&le_u32(ring.len() as u32));
            for (x, y) in *ring {
                b.extend_from_slice(&x.to_le_bytes());
                b.extend_from_slice(&y.to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn wkb_contains_and_geojson() {
        let outer: &[(f64, f64)] = &[
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
            (0.0, 0.0),
        ];
        let hole: &[(f64, f64)] = &[(4.0, 4.0), (6.0, 4.0), (6.0, 6.0), (4.0, 6.0), (4.0, 4.0)];
        let wkb = polygon_wkb(&[outer, hole]);
        let g = parse_wkb(&wkb).unwrap();
        assert!(g.contains(1.0, 1.0));
        assert!(!g.contains(5.0, 5.0));
        assert!(!g.contains(11.0, 1.0));
        assert!(g.to_geojson().starts_with("{\"type\":\"Polygon\""));
    }

    #[test]
    fn alpha_digit_split_query() {
        let exprs = search_expressions("75117000DI0067");
        // The whole identifier is searched first, then the letter/digit boundaries are split
        // so partial queries such as "DI0067" can reach the label's section / number tokens.
        assert!(exprs.iter().any(|e| e.contains("\"75117000DI0067\"")));
        assert!(exprs
            .iter()
            .any(|e| e.contains("\"75117000\"") && e.contains("\"DI\"") && e.contains("\"0067\"")));
    }
}
