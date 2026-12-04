//! Optional offline geocoding (`/api/geocode`) and reverse geocoding (`/api/reverse`) endpoints.
//!
//! Served only when `cesium-viewer --geocoder <addresses.sqlite>` is given. The database is
//! produced by the optional enrichment script `script/geocoder (build-geocoder)` and contains:
//! - `addresses (id, label, housenumber, street, postcode, city, lon, lat)`
//! - `addresses_fts` — FTS5 external-content index on `label` (`unicode61 remove_diacritics 2`)
//! - `addresses_trgm` — FTS5 trigram index on the accent-folded `label` (substring / typo fuzzy search)
//! - `addresses_rtree` — R*Tree spatial index `(id, min_lon, max_lon, min_lat, max_lat)`
//!
//! Uses only the statically bundled SQLite (FTS5 + R*Tree enabled): zero GDAL, zero system libs.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const EARTH_MEAN_RADIUS_M: f64 = 6_371_008.8;

/// One geocoding / reverse-geocoding result.
#[derive(Debug, Clone)]
pub struct Hit {
    pub id: i64,
    pub label: String,
    pub housenumber: String,
    pub street: String,
    pub postcode: String,
    pub city: String,
    pub lon: f64,
    pub lat: f64,
    pub distance_m: Option<f64>,
    /// Pre-serialized GeoJSON geometry (for polygon features such as cadastral parcels).
    pub geometry_json: Option<String>,
}

/// Pool of read-only connections to an `addresses.sqlite` geocoder database.
pub struct GeocoderPool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    pub count: u64,
    has_trigram: bool,
    has_wkb: bool,
}

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open geocoder DB '{}'", path.display()))?;
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 1073741824;
         PRAGMA temp_store = MEMORY;",
    );
    Ok(conn)
}

impl GeocoderPool {
    /// Open and validate an `addresses.sqlite` geocoder database.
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
        let format = meta("format").unwrap_or_default();
        if format != "cesium-geocoder" {
            return Err(anyhow!(
                "'{}' is not a cesium-geocoder database (metadata format = '{format}'); \
                 build it with script/geocoder (build-geocoder)",
                path.display()
            ));
        }
        let count = meta("count")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let has_trigram = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='addresses_trgm'",
                [],
                |_| Ok(()),
            )
            .is_ok();
        let has_wkb = conn
            .prepare("PRAGMA table_info(addresses)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == "wkb");
        Ok(Self {
            path: path.to_path_buf(),
            idle: Mutex::new(vec![conn]),
            count,
            has_trigram,
            has_wkb,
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

    /// Accent-insensitive FTS5 prefix search (strict, then relaxed, then trigram fuzzy fallback).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        let limit = limit.clamp(1, 30);
        let Some(strict) = build_fts5_query(query, false) else {
            return Ok(Vec::new());
        };
        let has_trigram = self.has_trigram;
        self.with_conn(|conn| {
            let mut hits = run_fts(conn, &strict, limit)?;
            if hits.is_empty() {
                if let Some(relaxed) = build_fts5_query(query, true) {
                    if relaxed != strict {
                        hits = run_fts(conn, &relaxed, limit)?;
                    }
                }
            }
            if hits.is_empty() && has_trigram {
                hits = run_trigram(conn, query, limit)?;
            }
            Ok(hits)
        })
    }

    /// Nearest address to `(lon, lat)` within `radius_m` (R*Tree window + exact Haversine).
    pub fn reverse(&self, lon: f64, lat: f64, radius_m: f64) -> Result<Option<Hit>> {
        let rad = radius_m.clamp(5.0, 5_000.0);
        let dlat = rad / 111_320.0;
        let dlon = rad / (111_320.0 * lat.to_radians().cos().abs().max(0.05));
        let has_wkb = self.has_wkb;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT a.id, a.label, a.housenumber, a.street, a.postcode, a.city, a.lon, a.lat
                 FROM addresses_rtree r JOIN addresses a ON a.id = r.id
                 WHERE r.max_lon >= ?1 AND r.min_lon <= ?2 AND r.max_lat >= ?3 AND r.min_lat <= ?4
                 LIMIT 2000",
            )?;
            let rows = stmt.query_map(
                params![lon - dlon, lon + dlon, lat - dlat, lat + dlat],
                row_to_hit,
            )?;
            let mut best: Option<Hit> = None;
            let mut best_d = rad;
            for row in rows {
                let mut h = row?;
                let d = haversine_m(lon, lat, h.lon, h.lat);
                if d <= best_d {
                    best_d = d;
                    h.distance_m = Some(d);
                    best = Some(h);
                }
            }
            if let (Some(h), true) = (&mut best, has_wkb) {
                if let Some(wkb) = fetch_wkb(conn, h.id)? {
                    h.geometry_json = wkb_to_geojson(&wkb);
                }
            }
            Ok(best)
        })
    }

    /// Fetch the GeoJSON polygon geometry for a given `addresses.id`, if present.
    pub fn detail_geojson(&self, id: i64) -> Result<Option<String>> {
        if !self.has_wkb {
            return Ok(None);
        }
        self.with_conn(|conn| Ok(fetch_wkb(conn, id)?.and_then(|b| wkb_to_geojson(&b))))
    }
}

fn fetch_wkb(conn: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT wkb FROM addresses WHERE id = ?1")?;
    let mut rows = stmt.query(params![id])?;
    if let Some(row) = rows.next()? {
        Ok(row.get(0)?)
    } else {
        Ok(None)
    }
}

fn row_to_hit(r: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    Ok(Hit {
        id: r.get(0)?,
        label: r.get(1)?,
        housenumber: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        street: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        postcode: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        city: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        lon: r.get(6)?,
        lat: r.get(7)?,
        distance_m: None,
        geometry_json: None,
    })
}

fn run_fts(conn: &Connection, match_expr: &str, limit: usize) -> Result<Vec<Hit>> {
    // Bounded candidate set (no global ORDER BY rank on 27M rows) re-ranked by label length.
    let candidates = (limit * 10).clamp(40, 200) as i64;
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.label, a.housenumber, a.street, a.postcode, a.city, a.lon, a.lat
         FROM (SELECT rowid FROM addresses_fts WHERE addresses_fts MATCH ?1 LIMIT ?2) f
         JOIN addresses a ON a.id = f.rowid",
    )?;
    let rows = stmt.query_map(params![match_expr, candidates], row_to_hit)?;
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

/// Fold common Latin accents/diacritics to ASCII and lowercase, for trigram substring matching.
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
            c if c.is_ascii() => c,
            c => c,
        };
        out.push(folded.to_ascii_lowercase());
    }
    out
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

/// FTS5 trigram substring fallback (accent-insensitive), re-ranked by label length.
fn run_trigram(conn: &Connection, raw: &str, limit: usize) -> Result<Vec<Hit>> {
    let Some(expr) = trigram_match_expr(raw) else {
        return Ok(Vec::new());
    };
    let candidates = (limit * 10).clamp(40, 400) as i64;
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.label, a.housenumber, a.street, a.postcode, a.city, a.lon, a.lat
         FROM (SELECT rowid FROM addresses_trgm WHERE addresses_trgm MATCH ?1 LIMIT ?2) f
         JOIN addresses a ON a.id = f.rowid",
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

/// Build a safe FTS5 MATCH expression: every token is quoted (neutralizing FTS5 operators);
/// the last token is a prefix (`*`), or every token >= 3 chars when `prefix_all`.
pub fn build_fts5_query(raw: &str, prefix_all: bool) -> Option<String> {
    let tokens: Vec<&str> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .take(12)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let last = tokens.len() - 1;
    Some(
        tokens
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == last || (prefix_all && t.chars().count() >= 3) {
                    format!("\"{t}\"*")
                } else {
                    format!("\"{t}\"")
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Great-circle Haversine distance in meters.
pub fn haversine_m(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon * 0.5).sin().powi(2);
    2.0 * EARTH_MEAN_RADIUS_M * a.clamp(0.0, 1.0).sqrt().asin()
}

/// Minimal JSON string escaper.
pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Serialize one hit as a JSON object.
pub fn hit_json(h: &Hit) -> String {
    let dist = h
        .distance_m
        .map(|d| format!(",\"distance_m\":{d:.1}"))
        .unwrap_or_default();
    let geom = h
        .geometry_json
        .as_deref()
        .map(|g| format!(",\"geometry\":{g}"))
        .unwrap_or_default();
    format!(
        "{{\"id\":{},\"label\":{},\"housenumber\":{},\"street\":{},\"postcode\":{},\"city\":{},\"lon\":{:.7},\"lat\":{:.7}{dist}{geom}}}",
        h.id,
        json_str(&h.label),
        json_str(&h.housenumber),
        json_str(&h.street),
        json_str(&h.postcode),
        json_str(&h.city),
        h.lon,
        h.lat
    )
}

struct WkbReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WkbReader<'a> {
    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn read_u32(&mut self, le: bool) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(self.pos..self.pos + 4)?.try_into().ok()?;
        self.pos += 4;
        Some(if le {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }

    fn read_f64(&mut self, le: bool) -> Option<f64> {
        let bytes: [u8; 8] = self.data.get(self.pos..self.pos + 8)?.try_into().ok()?;
        self.pos += 8;
        Some(if le {
            f64::from_le_bytes(bytes)
        } else {
            f64::from_be_bytes(bytes)
        })
    }

    fn read_header(&mut self) -> Option<(bool, u32, usize)> {
        let le = match self.read_u8()? {
            1 => true,
            0 => false,
            _ => return None,
        };
        let raw_type = self.read_u32(le)?;
        let has_srid = (raw_type & 0x2000_0000) != 0;
        let has_ewkb_z = (raw_type & 0x8000_0000) != 0;
        let has_ewkb_m = (raw_type & 0x4000_0000) != 0;
        if has_srid {
            self.read_u32(le)?;
        }
        let iso = raw_type & 0x0FFF_FFFF;
        let base_type = iso % 1000;
        let iso_dim = iso / 1000; // 0=XY, 1=Z, 2=M, 3=ZM
        let extra_dims = if has_ewkb_z || has_ewkb_m {
            usize::from(has_ewkb_z) + usize::from(has_ewkb_m)
        } else {
            match iso_dim {
                1 | 2 => 1,
                3 => 2,
                _ => 0,
            }
        };
        Some((le, base_type, 2 + extra_dims))
    }

    fn read_polygon_rings(&mut self, le: bool, dims: usize) -> Option<String> {
        let num_rings = self.read_u32(le)? as usize;
        if num_rings == 0 || num_rings > 100_000 {
            return None;
        }
        let mut out = String::from("[");
        for r_idx in 0..num_rings {
            if r_idx > 0 {
                out.push(',');
            }
            let num_pts = self.read_u32(le)? as usize;
            if num_pts == 0 || num_pts > 1_000_000 {
                return None;
            }
            out.push('[');
            for p_idx in 0..num_pts {
                if p_idx > 0 {
                    out.push(',');
                }
                let x = self.read_f64(le)?;
                let y = self.read_f64(le)?;
                for _ in 2..dims {
                    self.read_f64(le)?;
                }
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                use std::fmt::Write;
                let _ = write!(out, "[{x:.7},{y:.7}]");
            }
            out.push(']');
        }
        out.push(']');
        Some(out)
    }
}

/// Convert a WKB/EWKB `Polygon` or `MultiPolygon` into a GeoJSON geometry string.
pub fn wkb_to_geojson(bytes: &[u8]) -> Option<String> {
    let mut r = WkbReader {
        data: bytes,
        pos: 0,
    };
    let (le, base_type, dims) = r.read_header()?;
    match base_type {
        3 => {
            let rings = r.read_polygon_rings(le, dims)?;
            Some(format!("{{\"type\":\"Polygon\",\"coordinates\":{rings}}}"))
        }
        6 => {
            let num_polys = r.read_u32(le)? as usize;
            if num_polys == 0 || num_polys > 100_000 {
                return None;
            }
            let mut out = String::from("{\"type\":\"MultiPolygon\",\"coordinates\":[");
            for i in 0..num_polys {
                if i > 0 {
                    out.push(',');
                }
                let (p_le, p_type, p_dims) = r.read_header()?;
                if p_type != 3 {
                    return None;
                }
                out.push_str(&r.read_polygon_rings(p_le, p_dims)?);
            }
            out.push_str("]}");
            Some(out)
        }
        _ => None,
    }
}

/// Decode an `application/x-www-form-urlencoded` component (`+` -> space, `%XX`).
pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Look up a query-string parameter (decoded).
pub fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (url_decode(k) == key).then(|| url_decode(v))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_and_url_helpers() {
        assert_eq!(
            build_fts5_query("12 rue de l'Église", false).unwrap(),
            "\"12\" \"rue\" \"de\" \"l\" \"Église\"*"
        );
        assert_eq!(build_fts5_query(" \"*()- ", false), None);
        assert_eq!(url_decode("rue+de%20l%27%C3%89glise"), "rue de l'Église");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(
            query_param("q=gap+05&limit=8", "q").as_deref(),
            Some("gap 05")
        );
        assert_eq!(query_param("q=gap&limit=8", "limit").as_deref(), Some("8"));
        assert!((haversine_m(2.0, 48.0, 2.0, 48.001) - 111.2).abs() < 0.5);
    }

    #[test]
    fn search_and_reverse_on_tiny_db() {
        let p = std::env::temp_dir().join(format!("viewer_geocoder_{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(
                "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO metadata VALUES ('format','cesium-geocoder'),('count','2');
                 CREATE TABLE addresses (id INTEGER PRIMARY KEY, label TEXT NOT NULL, housenumber TEXT,
                   street TEXT, postcode TEXT, city TEXT, lon REAL NOT NULL, lat REAL NOT NULL);
                 INSERT INTO addresses VALUES (1,'12 bis Rue de l''Église, Gap','12 bis','Rue de l''Église','','Gap',6.0791,44.5592);
                 INSERT INTO addresses VALUES (2,'1 Place de la République, Paris','1','Place de la République','','Paris',2.3638,48.8676);
                 CREATE VIRTUAL TABLE addresses_fts USING fts5(label, content='addresses', content_rowid='id',
                   tokenize='unicode61 remove_diacritics 2');
                 INSERT INTO addresses_fts(addresses_fts) VALUES('rebuild');
                 CREATE VIRTUAL TABLE addresses_rtree USING rtree(id, min_lon, max_lon, min_lat, max_lat);
                 INSERT INTO addresses_rtree SELECT id, lon, lon, lat, lat FROM addresses;",
            )
            .unwrap();
            c.execute_batch(
                "CREATE VIRTUAL TABLE addresses_trgm USING fts5(label, content='', tokenize='trigram');",
            )
            .unwrap();
            let labels: Vec<(i64, String)> = c
                .prepare("SELECT id,label FROM addresses")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            let mut ins = c
                .prepare("INSERT INTO addresses_trgm(rowid,label) VALUES(?1,?2)")
                .unwrap();
            for (id, label) in labels {
                ins.execute(rusqlite::params![id, fold_fuzzy(&label)])
                    .unwrap();
            }
        }
        let g = GeocoderPool::open(&p).unwrap();
        assert_eq!(g.count, 2);
        let hits = g.search("12 rue eglis", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].city, "Gap");
        assert_eq!(g.search("republique par", 5).unwrap()[0].city, "Paris");
        // Substring typo: "eglis" is not a FTS prefix of "Église" but matches the trigram index.
        assert_eq!(g.search("eglis", 5).unwrap()[0].city, "Gap");
        assert!(g.search("eglis", 5).unwrap()[0].label.contains("Église"));
        let r = g.reverse(6.07912, 44.55921, 100.0).unwrap().unwrap();
        assert!(r.distance_m.unwrap() < 5.0);
        assert!(g.reverse(6.2, 44.6, 100.0).unwrap().is_none());
        assert!(hit_json(&r).contains("\"distance_m\""));
        assert!(g.detail_geojson(1).unwrap().is_none());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn wkb_polygon_to_geojson_roundtrip() {
        let mut wkb = Vec::new();
        wkb.push(1u8); // little-endian
        wkb.extend_from_slice(&3u32.to_le_bytes()); // Polygon
        wkb.extend_from_slice(&1u32.to_le_bytes()); // 1 ring
        let ring = [
            (2.0f64, 48.0f64),
            (2.001, 48.0),
            (2.001, 48.001),
            (2.0, 48.0),
        ];
        wkb.extend_from_slice(&(ring.len() as u32).to_le_bytes());
        for (x, y) in ring {
            wkb.extend_from_slice(&x.to_le_bytes());
            wkb.extend_from_slice(&y.to_le_bytes());
        }
        let gj = wkb_to_geojson(&wkb).expect("valid polygon WKB");
        assert!(gj.starts_with("{\"type\":\"Polygon\",\"coordinates\":[[[2.0000000,48.0000000],"));
        assert!(gj.ends_with("[2.0000000,48.0000000]]]}"));

        // Point WKB (type 1) returns None
        let mut pt = vec![1u8];
        pt.extend_from_slice(&1u32.to_le_bytes());
        pt.extend_from_slice(&2.0f64.to_le_bytes());
        pt.extend_from_slice(&48.0f64.to_le_bytes());
        assert!(wkb_to_geojson(&pt).is_none());
    }
}
