//! Pure-Rust Mapbox Vector Tile (MVT v2.1) encoder and Cohen-Sutherland polyline clipper.
//!
//! Designed for streaming high-throughput cadastral parcel boundary tiling without GDAL's
//! single-threaded `MVT` driver or multi-gigabyte temporary FlatGeobuf/SQLite intermediates.

use std::collections::HashMap;
use std::f64::consts::PI;

/// Standard MVT tile coordinate extent (`0..=4096`).
pub const MVT_EXTENT: u32 = 4096;
/// Tile-edge buffer in extent units (`~1.5%` of tile width) so lines crossing tile borders join seamlessly.
const CLIP_BUFFER: f64 = 64.0;
const MAX_MERC_LAT: f64 = 85.051_128_779_806_59;

/// Project WGS84 longitude (degrees) into normalized WebMercator `[0.0, 1.0]` X.
#[inline]
pub fn lon_to_merc_x(lon: f64) -> f64 {
    ((lon + 180.0) / 360.0).clamp(0.0, 1.0)
}

/// Project WGS84 latitude (degrees) into normalized WebMercator `[0.0, 1.0]` Y (XYZ top-down).
#[inline]
pub fn lat_to_merc_y(lat: f64) -> f64 {
    let lat_rad = lat.clamp(-MAX_MERC_LAT, MAX_MERC_LAT).to_radians();
    let y = 0.5 * (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI);
    y.clamp(0.0, 1.0)
}

/// Compute inclusive XYZ tile range `(x0, y0, x1, y1)` at zoom `z` for normalized WebMercator bounds.
#[inline]
pub fn merc_bounds_to_tile_range(
    z: u8,
    min_mx: f64,
    min_my: f64,
    max_mx: f64,
    max_my: f64,
) -> (u32, u32, u32, u32) {
    let n = (1u64 << z) as f64;
    let max_idx = (1u64 << z).saturating_sub(1) as f64;
    let x0 = (min_mx * n).floor().clamp(0.0, max_idx) as u32;
    let x1 = (max_mx * n).floor().clamp(0.0, max_idx) as u32;
    let y0 = (min_my * n).floor().clamp(0.0, max_idx) as u32;
    let y1 = (max_my * n).floor().clamp(0.0, max_idx) as u32;
    (x0, y0, x1, y1)
}

#[inline]
fn outcode(x: f64, y: f64, min_v: f64, max_v: f64) -> u8 {
    let mut code = 0u8;
    if x < min_v {
        code |= 1;
    } else if x > max_v {
        code |= 2;
    }
    if y < min_v {
        code |= 4;
    } else if y > max_v {
        code |= 8;
    }
    code
}

/// Clip a single segment `(x0, y0)-(x1, y1)` against `[min_v, max_v]^2` using Cohen-Sutherland.
#[inline]
fn clip_segment(
    mut x0: f64,
    mut y0: f64,
    mut x1: f64,
    mut y1: f64,
    min_v: f64,
    max_v: f64,
) -> Option<(f64, f64, f64, f64)> {
    let mut c0 = outcode(x0, y0, min_v, max_v);
    let mut c1 = outcode(x1, y1, min_v, max_v);
    loop {
        if (c0 | c1) == 0 {
            return Some((x0, y0, x1, y1));
        }
        if (c0 & c1) != 0 {
            return None;
        }
        let c_out = if c0 != 0 { c0 } else { c1 };
        let dx = x1 - x0;
        let dy = y1 - y0;
        let (x, y) = if (c_out & 8) != 0 {
            let t = (max_v - y0) / dy;
            (x0 + dx * t, max_v)
        } else if (c_out & 4) != 0 {
            let t = (min_v - y0) / dy;
            (x0 + dx * t, min_v)
        } else if (c_out & 2) != 0 {
            let t = (max_v - x0) / dx;
            (max_v, y0 + dy * t)
        } else {
            let t = (min_v - x0) / dx;
            (min_v, y0 + dy * t)
        };
        if c_out == c0 {
            x0 = x;
            y0 = y;
            c0 = outcode(x0, y0, min_v, max_v);
        } else {
            x1 = x;
            y1 = y;
            c1 = outcode(x1, y1, min_v, max_v);
        }
    }
}

/// Clip normalized WebMercator `[0, 1]` rings to tile `(z, tx, ty)` in integer MVT coordinates.
pub fn clip_rings_to_tile(
    rings: &[Vec<[f64; 2]>],
    z: u8,
    tx: u32,
    ty: u32,
    simplification: f64,
) -> Vec<Vec<(i32, i32)>> {
    let scale = (1u64 << z) as f64;
    let origin_x = tx as f64;
    let origin_y = ty as f64;
    let ext = MVT_EXTENT as f64;
    let min_v = -CLIP_BUFFER;
    let max_v = ext + CLIP_BUFFER;
    let min_step_sq = if simplification > 0.0 {
        (simplification * simplification) as i64
    } else {
        0
    };

    let mut out_lines: Vec<Vec<(i32, i32)>> = Vec::new();
    for ring in rings {
        if ring.len() < 2 {
            continue;
        }
        let mut current: Vec<(i32, i32)> = Vec::new();
        for w in ring.windows(2) {
            let x0 = (w[0][0] * scale - origin_x) * ext;
            let y0 = (w[0][1] * scale - origin_y) * ext;
            let x1 = (w[1][0] * scale - origin_x) * ext;
            let y1 = (w[1][1] * scale - origin_y) * ext;
            let Some((cx0, cy0, cx1, cy1)) = clip_segment(x0, y0, x1, y1, min_v, max_v) else {
                if current.len() >= 2 {
                    out_lines.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
                continue;
            };
            let p0 = (cx0.round() as i32, cy0.round() as i32);
            let p1 = (cx1.round() as i32, cy1.round() as i32);
            if p0 == p1 {
                continue;
            }
            if let Some(&last) = current.last() {
                if last == p0 {
                    if !should_skip(last, p1, min_step_sq) {
                        current.push(p1);
                    }
                } else {
                    if current.len() >= 2 {
                        out_lines.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                    current.push(p0);
                    current.push(p1);
                }
            } else {
                current.push(p0);
                current.push(p1);
            }
        }
        if current.len() >= 2 {
            out_lines.push(current);
        }
    }
    out_lines
}

#[inline]
fn should_skip(prev: (i32, i32), next: (i32, i32), min_step_sq: i64) -> bool {
    if min_step_sq <= 0 {
        return false;
    }
    let dx = (next.0 - prev.0) as i64;
    let dy = (next.1 - prev.1) as i64;
    dx * dx + dy * dy < min_step_sq
}

#[inline]
fn zigzag(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

#[inline]
fn write_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
fn write_tag(buf: &mut Vec<u8>, field_number: u32, wire_type: u8) {
    write_varint(buf, ((field_number as u64) << 3) | (wire_type as u64));
}

fn write_bytes_field(buf: &mut Vec<u8>, field_number: u32, data: &[u8]) {
    write_tag(buf, field_number, 2);
    write_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

fn write_packed_u32_field(buf: &mut Vec<u8>, field_number: u32, vals: &[u32]) {
    if vals.is_empty() {
        return;
    }
    let mut tmp = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        write_varint(&mut tmp, v as u64);
    }
    write_bytes_field(buf, field_number, &tmp);
}

fn encode_linestring_commands(lines: &[Vec<(i32, i32)>], out: &mut Vec<u32>) {
    out.clear();
    let mut cur_x = 0i32;
    let mut cur_y = 0i32;
    for pts in lines {
        if pts.len() < 2 {
            continue;
        }
        // MoveTo(1)
        out.push((1 << 3) | 1);
        out.push(zigzag(pts[0].0 - cur_x));
        out.push(zigzag(pts[0].1 - cur_y));
        cur_x = pts[0].0;
        cur_y = pts[0].1;

        // LineTo(pts.len() - 1)
        let count = (pts.len() - 1) as u32;
        out.push((count << 3) | 2);
        for &(x, y) in &pts[1..] {
            out.push(zigzag(x - cur_x));
            out.push(zigzag(y - cur_y));
            cur_x = x;
            cur_y = y;
        }
    }
}

/// Pure-Rust MVT v2.1 single-layer encoder with per-tile string interning.
pub struct MvtLayerEncoder<'a> {
    name: &'a str,
    keys: Vec<&'a str>,
    key_map: HashMap<&'a str, u32>,
    values: Vec<String>,
    value_map: HashMap<String, u32>,
    features_buf: Vec<u8>,
    cmd_scratch: Vec<u32>,
    tag_scratch: Vec<u32>,
    feature_count: usize,
}

impl<'a> MvtLayerEncoder<'a> {
    /// Create a new MVT v2.1 layer encoder for the given layer name (e.g. `"parcelles"`).
    pub fn new(name: &'a str) -> Self {
        Self {
            name,
            keys: Vec::new(),
            key_map: HashMap::new(),
            values: Vec::new(),
            value_map: HashMap::new(),
            features_buf: Vec::with_capacity(4096),
            cmd_scratch: Vec::with_capacity(64),
            tag_scratch: Vec::with_capacity(16),
            feature_count: 0,
        }
    }

    #[inline]
    fn intern_key(&mut self, key: &'a str) -> u32 {
        if let Some(&idx) = self.key_map.get(key) {
            return idx;
        }
        let idx = self.keys.len() as u32;
        self.keys.push(key);
        self.key_map.insert(key, idx);
        idx
    }

    #[inline]
    fn intern_value(&mut self, val: &str) -> u32 {
        if let Some(&idx) = self.value_map.get(val) {
            return idx;
        }
        let idx = self.values.len() as u32;
        let owned = val.to_owned();
        self.values.push(owned.clone());
        self.value_map.insert(owned, idx);
        idx
    }

    /// Add one `MultiPoint` feature with key-value string attributes.
    pub fn add_multipoint(&mut self, id: u64, pts: &[(i32, i32)], attrs: &[(&'a str, &str)]) {
        if pts.is_empty() {
            return;
        }
        self.cmd_scratch.clear();
        let count = pts.len() as u32;
        self.cmd_scratch.push((count << 3) | 1); // MoveTo(count)
        let mut cur_x = 0i32;
        let mut cur_y = 0i32;
        for &(x, y) in pts {
            self.cmd_scratch.push(zigzag(x - cur_x));
            self.cmd_scratch.push(zigzag(y - cur_y));
            cur_x = x;
            cur_y = y;
        }
        self.push_feature(id, 1, attrs);
    }

    /// Add one `MultiPolygon` feature (each polygon is a slice of rings: outer first, then holes).
    pub fn add_multipolygon(
        &mut self,
        id: u64,
        polygons: &[Vec<Vec<(i32, i32)>>],
        attrs: &[(&'a str, &str)],
    ) {
        self.cmd_scratch.clear();
        let mut cur_x = 0i32;
        let mut cur_y = 0i32;
        for poly in polygons {
            for (r_idx, ring) in poly.iter().enumerate() {
                if ring.len() < 3 {
                    continue;
                }
                let want_cw = r_idx == 0;
                let signed_area2: i64 = ring
                    .windows(2)
                    .map(|w| (w[0].0 as i64 * w[1].1 as i64) - (w[1].0 as i64 * w[0].1 as i64))
                    .sum::<i64>()
                    + (ring[ring.len() - 1].0 as i64 * ring[0].1 as i64)
                    - (ring[0].0 as i64 * ring[ring.len() - 1].1 as i64);
                if signed_area2 == 0 {
                    continue;
                }
                let is_cw = signed_area2 > 0; // Y-down MVT screen coordinates
                let ordered: Vec<(i32, i32)> = if is_cw == want_cw {
                    ring.clone()
                } else {
                    ring.iter().copied().rev().collect()
                };
                // Strip closing duplicate if present
                let end = if ordered.len() > 3 && ordered.first() == ordered.last() {
                    ordered.len() - 1
                } else {
                    ordered.len()
                };
                if end < 3 {
                    continue;
                }
                // MoveTo(1)
                self.cmd_scratch.push((1 << 3) | 1);
                self.cmd_scratch.push(zigzag(ordered[0].0 - cur_x));
                self.cmd_scratch.push(zigzag(ordered[0].1 - cur_y));
                cur_x = ordered[0].0;
                cur_y = ordered[0].1;
                // LineTo(end - 1)
                let count = (end - 1) as u32;
                self.cmd_scratch.push((count << 3) | 2);
                for &(x, y) in &ordered[1..end] {
                    self.cmd_scratch.push(zigzag(x - cur_x));
                    self.cmd_scratch.push(zigzag(y - cur_y));
                    cur_x = x;
                    cur_y = y;
                }
                // ClosePath(1)
                self.cmd_scratch.push((1 << 3) | 7);
            }
        }
        if self.cmd_scratch.is_empty() {
            return;
        }
        self.push_feature(id, 3, attrs);
    }

    /// Add one `MultiLineString` feature with key-value string attributes.
    pub fn add_multilinestring(
        &mut self,
        id: u64,
        lines: &[Vec<(i32, i32)>],
        attrs: &[(&'a str, &str)],
    ) {
        encode_linestring_commands(lines, &mut self.cmd_scratch);
        if self.cmd_scratch.is_empty() {
            return;
        }
        self.push_feature(id, 2, attrs);
    }

    fn push_feature(&mut self, id: u64, geom_type: u64, attrs: &[(&'a str, &str)]) {
        self.tag_scratch.clear();
        for &(k, v) in attrs {
            if v.is_empty() {
                continue;
            }
            let ki = self.intern_key(k);
            let vi = self.intern_value(v);
            self.tag_scratch.push(ki);
            self.tag_scratch.push(vi);
        }

        let mut feat_buf = Vec::with_capacity(32 + self.cmd_scratch.len() * 2);
        // optional uint64 id = 1
        write_tag(&mut feat_buf, 1, 0);
        write_varint(&mut feat_buf, id);
        // repeated uint32 tags = 2 [packed = true]
        write_packed_u32_field(&mut feat_buf, 2, &self.tag_scratch);
        // optional GeomType type = 3 (POINT=1, LINESTRING=2, POLYGON=3)
        write_tag(&mut feat_buf, 3, 0);
        write_varint(&mut feat_buf, geom_type);
        // repeated uint32 geometry = 4 [packed = true]
        write_packed_u32_field(&mut feat_buf, 4, &self.cmd_scratch);

        // Append Feature as Layer field 2
        write_bytes_field(&mut self.features_buf, 2, &feat_buf);
        self.feature_count += 1;
    }

    /// Number of encoded features in this layer.
    pub fn feature_count(&self) -> usize {
        self.feature_count
    }

    /// Approximate uncompressed encoded byte length so far.
    pub fn approx_bytes(&self) -> usize {
        self.features_buf.len()
    }

    /// Finish encoding and wrap into a `Tile { repeated Layer layers = 3; }` Protobuf payload.
    pub fn finish_tile(self) -> Vec<u8> {
        if self.feature_count == 0 {
            return Vec::new();
        }
        let mut layer_buf = Vec::with_capacity(self.features_buf.len() + 256);
        // required uint32 version = 15 (2)
        write_tag(&mut layer_buf, 15, 0);
        write_varint(&mut layer_buf, 2);
        // required string name = 1
        write_bytes_field(&mut layer_buf, 1, self.name.as_bytes());
        // repeated Feature features = 2
        layer_buf.extend_from_slice(&self.features_buf);
        // repeated string keys = 3
        for k in self.keys {
            write_bytes_field(&mut layer_buf, 3, k.as_bytes());
        }
        // repeated Value values = 4 (optional string string_value = 1)
        let mut val_msg = Vec::with_capacity(64);
        for v in self.values {
            val_msg.clear();
            write_bytes_field(&mut val_msg, 1, v.as_bytes());
            write_bytes_field(&mut layer_buf, 4, &val_msg);
        }
        // optional uint32 extent = 5 (4096)
        write_tag(&mut layer_buf, 5, 0);
        write_varint(&mut layer_buf, MVT_EXTENT as u64);

        let mut tile_buf = Vec::with_capacity(layer_buf.len() + 8);
        write_bytes_field(&mut tile_buf, 3, &layer_buf);
        tile_buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gzip_fast::{gzip_compress, gzip_decompress, DEFAULT_GZIP_LEVEL};

    #[test]
    fn cohen_sutherland_clips_and_preserves_inside_segments() {
        // Tile (z=14, tx=8270, ty=5640)
        let z = 14;
        let tx = 8270;
        let ty = 5640;
        let scale = (1u64 << z) as f64;
        let mx_in = (tx as f64 + 0.5) / scale;
        let my_in = (ty as f64 + 0.5) / scale;
        let mx_out = (tx as f64 + 2.5) / scale;
        let my_out = (ty as f64 + 0.5) / scale;

        let clipped = clip_rings_to_tile(&[vec![[mx_in, my_in], [mx_out, my_out]]], z, tx, ty, 1.0);
        assert_eq!(clipped.len(), 1);
        assert_eq!(clipped[0].len(), 2);
        assert_eq!(clipped[0][0], (2048, 2048));
        assert_eq!(clipped[0][1], (4096 + CLIP_BUFFER as i32, 2048));

        // Completely outside tile
        let far = (tx as f64 + 5.0) / scale;
        let clipped_far =
            clip_rings_to_tile(&[vec![[far, my_in], [far + 0.001, my_in]]], z, tx, ty, 1.0);
        assert!(clipped_far.is_empty());
    }

    #[test]
    fn mvt_encoder_produces_valid_protobuf_and_gzip_roundtrip() {
        let mut enc = MvtLayerEncoder::new("parcelles");
        let lines = vec![vec![(100, 100), (200, 100), (200, 200), (100, 100)]];
        enc.add_multilinestring(42, &lines, &[("idu", "75101000AB0001"), ("code_dep", "75")]);
        assert_eq!(enc.feature_count(), 1);
        let raw = enc.finish_tile();
        assert!(!raw.is_empty());
        // Tile field 3 (wire type 2 -> 0x1a)
        assert_eq!(raw[0], (3 << 3) | 2);
        // Layer name "parcelles" is embedded in the encoded tile
        assert!(raw.windows(b"parcelles".len()).any(|w| w == b"parcelles"));
        assert!(raw
            .windows(b"75101000AB0001".len())
            .any(|w| w == b"75101000AB0001"));

        let gz = gzip_compress(&raw, DEFAULT_GZIP_LEVEL).expect("gzip");
        let back = gzip_decompress(&gz).expect("gunzip");
        assert_eq!(back, raw);
    }
}
