//! Mapbox GL filter evaluation, 256x256 RGBA software rasterizer, bitmap label renderer,
//! and MVT / WebP / PNG zoom-level tile encoders.

use super::{
    GeomKind, VectorFeature, VectorPaintSpec, VectorPyramidConfig, VectorStyleLayer,
    VectorStyleSpec, VectorTileFormat,
};
use crate::mvt::{clip_rings_to_tile, merc_bounds_to_tile_range, MvtLayerEncoder, MVT_EXTENT};
use anyhow::Result;
use gdal_sys as sys;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::ptr;

pub(super) const PNG_TILE_SIZE: usize = 256;

/// Evaluate a Mapbox GL Style filter expression against a feature's string attributes.
pub fn eval_mapbox_filter(filter: &serde_json::Value, attrs: &[(String, String)]) -> bool {
    let Some(arr) = filter.as_array() else {
        return true;
    };
    let Some(op) = arr.first().and_then(|v| v.as_str()) else {
        return true;
    };
    let get_attr = |k: &str| -> Option<&str> {
        attrs
            .iter()
            .find(|(ak, _)| ak.eq_ignore_ascii_case(k))
            .map(|(_, av)| av.as_str())
    };
    let val_eq = |a: &str, v: &serde_json::Value| -> bool {
        if let Some(s) = v.as_str() {
            a == s
        } else if let Some(n) = v.as_i64() {
            a == n.to_string()
        } else if let Some(f) = v.as_f64() {
            a.parse::<f64>().is_ok_and(|af| (af - f).abs() < 1e-9)
        } else if let Some(b) = v.as_bool() {
            a.eq_ignore_ascii_case(if b { "true" } else { "false" })
        } else {
            false
        }
    };

    match op {
        "all" => arr[1..].iter().all(|sub| eval_mapbox_filter(sub, attrs)),
        "any" => arr[1..].iter().any(|sub| eval_mapbox_filter(sub, attrs)),
        "!" => arr.get(1).is_none_or(|sub| !eval_mapbox_filter(sub, attrs)),
        "has" => arr
            .get(1)
            .and_then(|v| v.as_str())
            .is_some_and(|k| get_attr(k).is_some()),
        "!has" => arr
            .get(1)
            .and_then(|v| v.as_str())
            .is_none_or(|k| get_attr(k).is_none()),
        "==" => match (arr.get(1).and_then(|v| v.as_str()), arr.get(2)) {
            (Some(k), Some(v)) => get_attr(k).is_some_and(|a| val_eq(a, v)),
            _ => true,
        },
        "!=" => match (arr.get(1).and_then(|v| v.as_str()), arr.get(2)) {
            (Some(k), Some(v)) => get_attr(k).is_none_or(|a| !val_eq(a, v)),
            _ => true,
        },
        "in" => match arr.get(1).and_then(|v| v.as_str()) {
            Some(k) => get_attr(k).is_some_and(|a| arr[2..].iter().any(|v| val_eq(a, v))),
            None => true,
        },
        "!in" => match arr.get(1).and_then(|v| v.as_str()) {
            Some(k) => get_attr(k).is_none_or(|a| !arr[2..].iter().any(|v| val_eq(a, v))),
            None => true,
        },
        _ => true,
    }
}

fn parse_css_color(spec: &str, opacity: f64) -> [u8; 4] {
    let s = spec.trim();
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            ) {
                return [r, g, b, alpha];
            }
        } else if hex.len() == 3 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..1], 16),
                u8::from_str_radix(&hex[1..2], 16),
                u8::from_str_radix(&hex[2..3], 16),
            ) {
                return [r * 17, g * 17, b * 17, alpha];
            }
        }
    }
    [245, 158, 11, alpha]
}

#[inline]
pub(super) fn blend_pixel(rgba: &mut [u8], size: i32, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || x >= size || y < 0 || y >= size || color[3] == 0 {
        return;
    }
    let idx = ((y * size + x) * 4) as usize;
    let sa = color[3] as f32 / 255.0;
    let da = rgba[idx + 3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return;
    }
    for c in 0..3 {
        let sc = color[c] as f32 / 255.0;
        let dc = rgba[idx + c] as f32 / 255.0;
        let out_c = (sc * sa + dc * da * (1.0 - sa)) / out_a;
        rgba[idx + c] = (out_c * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_thick_line(
    rgba: &mut [u8],
    size: i32,
    mut x0: i32,
    mut y0: i32,
    x1: i32,
    y1: i32,
    width: f64,
    color: [u8; 4],
) {
    let r = ((width - 1.0) * 0.5).round().max(0.0) as i32;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        for oy in -r..=r {
            for ox in -r..=r {
                if ox * ox + oy * oy <= r * r + r {
                    blend_pixel(rgba, size, x0 + ox, y0 + oy, color);
                }
            }
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

fn attr_str(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
        .filter(|s| !s.is_empty())
}

fn extract_text_field(
    layout: Option<&serde_json::Value>,
    attrs: &[(String, String)],
) -> Option<String> {
    let tf = layout?.get("text-field")?;
    if let Some(arr) = tf.as_array() {
        if arr.len() >= 2 && arr[0].as_str() == Some("get") {
            return arr[1].as_str().and_then(|k| attr_str(attrs, k));
        }
    }
    if let Some(s) = tf.as_str() {
        if let Some(inner) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
            return attr_str(attrs, inner);
        }
        return attr_str(attrs, s).or_else(|| (!s.is_empty()).then(|| s.to_string()));
    }
    None
}

fn fold_label_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'A',
        'ç' | 'Ç' => 'C',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'E',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'I',
        'ñ' | 'Ñ' => 'N',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'O',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'U',
        'ý' | 'ÿ' | 'Ý' => 'Y',
        c => c.to_ascii_uppercase(),
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match fold_label_char(ch) {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bitmap_label(
    rgba: &mut [u8],
    size: i32,
    cx: i32,
    cy: i32,
    text: &str,
    scale: i32,
    color: [u8; 4],
    halo: Option<[u8; 4]>,
    halo_w: i32,
) {
    let chars: Vec<char> = text.chars().take(28).collect();
    if chars.is_empty() {
        return;
    }
    let adv = 6 * scale;
    let total_w = chars.len() as i32 * adv - scale;
    let total_h = 7 * scale;
    let x0 = cx - total_w / 2;
    let y0 = cy - total_h / 2;
    if x0 + total_w < 0 || x0 >= size || y0 + total_h < 0 || y0 >= size {
        return;
    }
    let draw_pass = |buf: &mut [u8], c: [u8; 4], ox: i32, oy: i32| {
        for (idx, &ch) in chars.iter().enumerate() {
            let g = glyph_5x7(ch);
            let gx = x0 + idx as i32 * adv + ox;
            for (row, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                blend_pixel(
                                    buf,
                                    size,
                                    gx + col * scale + sx,
                                    y0 + row as i32 * scale + oy + sy,
                                    c,
                                );
                            }
                        }
                    }
                }
            }
        }
    };
    if let (Some(hc), true) = (halo, halo_w > 0) {
        for oy in -halo_w..=halo_w {
            for ox in -halo_w..=halo_w {
                if ox * ox + oy * oy <= halo_w * halo_w + 1 {
                    draw_pass(rgba, hc, ox, oy);
                }
            }
        }
    }
    draw_pass(rgba, color, 0, 0);
}

fn fill_polygon_rings(rgba: &mut [u8], size: i32, rings: &[Vec<(i32, i32)>], color: [u8; 4]) {
    let mut min_y = size;
    let mut max_y = -1;
    for ring in rings {
        for &(_, y) in ring {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    min_y = min_y.max(0);
    max_y = max_y.min(size - 1);
    let mut xs = Vec::with_capacity(32);
    for y in min_y..=max_y {
        xs.clear();
        let yf = y as f64 + 0.5;
        for ring in rings {
            if ring.len() < 3 {
                continue;
            }
            for i in 0..ring.len() {
                let (x0, y0) = ring[i];
                let (x1, y1) = ring[(i + 1) % ring.len()];
                let y0f = y0 as f64;
                let y1f = y1 as f64;
                if (y0f <= yf && y1f > yf) || (y1f <= yf && y0f > yf) {
                    let x = x0 as f64 + (yf - y0f) * (x1 - x0) as f64 / (y1f - y0f);
                    xs.push(x.round() as i32);
                }
            }
        }
        xs.sort_unstable();
        for pair in xs.as_chunks::<2>().0 {
            let x_start = pair[0].max(0);
            let x_end = pair[1].min(size - 1);
            for x in x_start..=x_end {
                blend_pixel(rgba, size, x, y, color);
            }
        }
    }
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(&out[crc_start..]).to_be_bytes());
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut out = Vec::with_capacity(rgba.len() / 8 + 128);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8);
    ihdr.push(6);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    let row_bytes = width as usize * 4;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for y in 0..height as usize {
        let _ = encoder.write_all(&[0]);
        let _ = encoder.write_all(&rgba[y * row_bytes..(y + 1) * row_bytes]);
    }
    let idat = encoder.finish().unwrap_or_default();
    write_png_chunk(&mut out, b"IDAT", &idat);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn decode_rgba_png(png: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    if png.len() < 8 || png[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return None;
    }
    let mut p = 8usize;
    let mut idat = Vec::new();
    while p + 12 <= png.len() {
        let len = u32::from_be_bytes([png[p], png[p + 1], png[p + 2], png[p + 3]]) as usize;
        let ctype = &png[p + 4..p + 8];
        p += 8;
        if p + len + 4 > png.len() {
            return None;
        }
        if ctype == b"IDAT" {
            idat.extend_from_slice(&png[p..p + len]);
        }
        p += len + 4;
    }
    let mut dec = flate2::read::ZlibDecoder::new(&idat[..]);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).ok()?;
    let row = PNG_TILE_SIZE * 4;
    if raw.len() != PNG_TILE_SIZE * (row + 1) {
        return None;
    }
    let mut rgba = Vec::with_capacity(PNG_TILE_SIZE * row);
    for y in 0..PNG_TILE_SIZE {
        let start = y * (row + 1) + 1;
        rgba.extend_from_slice(&raw[start..start + row]);
    }
    Some(rgba)
}

pub(super) fn encode_raster_tile(rgba: &[u8], fmt: VectorTileFormat, quality: u8) -> Vec<u8> {
    match fmt {
        VectorTileFormat::Webp => crate::imagery::encode_rgba_tile(
            rgba,
            PNG_TILE_SIZE,
            crate::imagery::ImageryTileFormat::Webp,
            quality.clamp(1, 100),
        )
        .unwrap_or_else(|_| encode_rgba_png(PNG_TILE_SIZE as u32, PNG_TILE_SIZE as u32, rgba)),
        _ => encode_rgba_png(PNG_TILE_SIZE as u32, PNG_TILE_SIZE as u32, rgba),
    }
}

pub(super) fn decode_raster_tile(bytes: &[u8], fmt: VectorTileFormat) -> Option<Vec<u8>> {
    if fmt != VectorTileFormat::Webp {
        return decode_rgba_png(bytes);
    }
    static DEC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = DEC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let vpath = CString::new(format!("/vsimem/ct_vec_dec_{seq}.webp")).ok()?;
    unsafe {
        let fp = sys::VSIFileFromMemBuffer(
            vpath.as_ptr(),
            bytes.as_ptr() as *mut u8,
            bytes.len() as u64,
            0,
        );
        if fp.is_null() {
            return None;
        }
        sys::VSIFCloseL(fp);
        let ds = sys::GDALOpenEx(vpath.as_ptr(), 0x02, ptr::null(), ptr::null(), ptr::null());
        if ds.is_null() {
            sys::VSIUnlink(vpath.as_ptr());
            return None;
        }
        let bands = sys::GDALGetRasterCount(ds);
        let w = sys::GDALGetRasterXSize(ds) as usize;
        let h = sys::GDALGetRasterYSize(ds) as usize;
        if w != PNG_TILE_SIZE || h != PNG_TILE_SIZE || (bands != 3 && bands != 4) {
            sys::GDALClose(ds);
            sys::VSIUnlink(vpath.as_ptr());
            return None;
        }
        let mut rgba = vec![255u8; w * h * 4];
        for b in 1..=bands {
            let rb = sys::GDALGetRasterBand(ds, b);
            let err = sys::GDALRasterIO(
                rb,
                sys::GDALRWFlag::GF_Read,
                0,
                0,
                w as i32,
                h as i32,
                rgba.as_mut_ptr().add((b - 1) as usize) as *mut std::ffi::c_void,
                w as i32,
                h as i32,
                1 as sys::GDALDataType::Type,
                4,
                (w * 4) as i32,
            );
            if err != sys::CPLErr::CE_None {
                sys::GDALClose(ds);
                sys::VSIUnlink(vpath.as_ptr());
                return None;
            }
        }
        sys::GDALClose(ds);
        sys::VSIUnlink(vpath.as_ptr());
        Some(rgba)
    }
}

pub(super) fn encode_mvt_zoom_tiles(
    features: &[VectorFeature],
    z: u8,
    style: &VectorStyleSpec,
    cfg: &VectorPyramidConfig,
) -> Vec<((u32, u32), Vec<u8>)> {
    let mut tile_index: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, f) in features.iter().enumerate() {
        let (x0, y0, x1, y1) = merc_bounds_to_tile_range(z, f.min_mx, f.min_my, f.max_mx, f.max_my);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                tile_index.entry((tx, ty)).or_default().push(idx);
            }
        }
    }

    let active_layers: Vec<&VectorStyleLayer> = style
        .layers
        .iter()
        .filter(|l| z >= l.minzoom.unwrap_or(0) && z <= l.maxzoom.unwrap_or(24))
        .collect();
    let entries: Vec<((u32, u32), Vec<usize>)> = tile_index.into_iter().collect();
    let max_uncompressed = (cfg.max_tile_size as usize).saturating_mul(2).max(65_536);

    entries
        .into_par_iter()
        .filter_map(|((tx, ty), indices)| {
            let mut encoders: BTreeMap<&str, MvtLayerEncoder<'_>> = BTreeMap::new();
            let scale = (1u64 << z) as f64;
            let ext = MVT_EXTENT as f64;

            for &idx in &indices {
                let f = &features[idx];
                let mut matched_layers: Vec<&str> = Vec::new();
                if active_layers.is_empty() {
                    if style.layers.is_empty() {
                        matched_layers.push(f.source_layer.as_str());
                    }
                } else {
                    for l in &active_layers {
                        let sl = l.source_layer.as_deref().unwrap_or(f.source_layer.as_str());
                        if sl == f.source_layer
                            && l.filter
                                .as_ref()
                                .is_none_or(|flt| eval_mapbox_filter(flt, &f.attrs))
                        {
                            matched_layers.push(sl);
                        }
                    }
                }
                matched_layers.sort_unstable();
                matched_layers.dedup();

                for sl in matched_layers {
                    let enc = encoders
                        .entry(sl)
                        .or_insert_with(|| MvtLayerEncoder::new(sl));
                    if enc.approx_bytes() >= max_uncompressed {
                        continue;
                    }
                    let attr_refs: Vec<(&str, &str)> = f
                        .attrs
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    match f.kind {
                        GeomKind::Point => {
                            let pts: Vec<(i32, i32)> = f
                                .points_merc
                                .iter()
                                .filter_map(|p| {
                                    let px = ((p[0] * scale - tx as f64) * ext).round() as i32;
                                    let py = ((p[1] * scale - ty as f64) * ext).round() as i32;
                                    (-64..=4160)
                                        .contains(&px)
                                        .then_some(())
                                        .filter(|_| (-64..=4160).contains(&py))
                                        .map(|_| (px, py))
                                })
                                .collect();
                            enc.add_multipoint(f.id, &pts, &attr_refs);
                        }
                        GeomKind::Line => {
                            let lines =
                                clip_rings_to_tile(&f.lines_merc, z, tx, ty, cfg.simplification);
                            enc.add_multilinestring(f.id, &lines, &attr_refs);
                        }
                        GeomKind::Polygon => {
                            let mut polys = Vec::with_capacity(f.polygons_merc.len());
                            for poly in &f.polygons_merc {
                                let rings: Vec<Vec<(i32, i32)>> = poly
                                    .iter()
                                    .map(|r| {
                                        r.iter()
                                            .map(|p| {
                                                (
                                                    ((p[0] * scale - tx as f64) * ext).round()
                                                        as i32,
                                                    ((p[1] * scale - ty as f64) * ext).round()
                                                        as i32,
                                                )
                                            })
                                            .collect()
                                    })
                                    .collect();
                                polys.push(rings);
                            }
                            enc.add_multipolygon(f.id, &polys, &attr_refs);
                        }
                    }
                }
            }

            let mut tile_bytes = Vec::new();
            for (_, enc) in encoders {
                tile_bytes.extend_from_slice(&enc.finish_tile());
            }
            if tile_bytes.is_empty() {
                None
            } else {
                Some(((tx, ty), tile_bytes))
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_raster_zoom_tiles(
    features: &[VectorFeature],
    z: u8,
    style: &VectorStyleSpec,
    fmt: VectorTileFormat,
    quality: u8,
    seen_tiles: &HashSet<(u32, u32)>,
    pool: Option<&rayon::ThreadPool>,
    mut on_chunk: impl FnMut(Vec<((u32, u32), Vec<u8>)>, Vec<((u32, u32), Vec<u8>)>) -> Result<()>,
) -> Result<()> {
    if features.is_empty() {
        return Ok(());
    }
    let default_layer = VectorStyleLayer {
        id: "default".to_string(),
        layer_type: "line".to_string(),
        source: None,
        source_layer: None,
        minzoom: None,
        maxzoom: None,
        filter: None,
        layout: None,
        paint: VectorPaintSpec {
            fill_color: Some("#f59e0b".to_string()),
            fill_opacity: Some(0.35),
            fill_outline_color: Some("#f59e0b".to_string()),
            line_color: Some("#f59e0b".to_string()),
            line_width: Some(1.5),
            line_opacity: Some(0.92),
            circle_color: Some("#f59e0b".to_string()),
            circle_radius: Some(3.0),
            circle_opacity: Some(0.92),
            text_color: None,
            text_halo_color: None,
            text_halo_width: None,
        },
    };
    let sl_name = features[0].source_layer.as_str();
    let active_layers: Vec<&VectorStyleLayer> = if style.layers.is_empty() {
        vec![&default_layer]
    } else {
        style
            .layers
            .iter()
            .filter(|l| {
                z >= l.minzoom.unwrap_or(0)
                    && z <= l.maxzoom.unwrap_or(24)
                    && l.source_layer
                        .as_deref()
                        .is_none_or(|sl| sl.eq_ignore_ascii_case(sl_name))
            })
            .collect()
    };
    if active_layers.is_empty() {
        return Ok(());
    }

    let mut tile_index: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, f) in features.iter().enumerate() {
        let (x0, y0, x1, y1) = merc_bounds_to_tile_range(z, f.min_mx, f.min_my, f.max_mx, f.max_my);
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                tile_index.entry((tx, ty)).or_default().push(idx);
            }
        }
    }

    enum PreparedKind {
        Fill {
            fill_c: [u8; 4],
            outline_c: Option<[u8; 4]>,
        },
        Circle {
            c: [u8; 4],
            r: i32,
        },
        Symbol {
            text_c: [u8; 4],
            halo_c: Option<[u8; 4]>,
            halo_w: i32,
            scale: i32,
        },
        Line {
            line_c: [u8; 4],
            lw: f64,
        },
    }
    struct PreparedLayer<'a> {
        layer: &'a VectorStyleLayer,
        kind: PreparedKind,
    }
    let prepared_layers: Vec<PreparedLayer<'_>> = active_layers
        .iter()
        .map(|&layer| {
            let kind = match layer.layer_type.as_str() {
                "fill" => PreparedKind::Fill {
                    fill_c: parse_css_color(
                        layer.paint.fill_color.as_deref().unwrap_or("#38bdf8"),
                        layer.paint.fill_opacity.unwrap_or(0.45),
                    ),
                    outline_c: layer
                        .paint
                        .fill_outline_color
                        .as_deref()
                        .map(|oc| parse_css_color(oc, 0.95)),
                },
                "circle" => PreparedKind::Circle {
                    c: parse_css_color(
                        layer.paint.circle_color.as_deref().unwrap_or("#f59e0b"),
                        layer.paint.circle_opacity.unwrap_or(0.92),
                    ),
                    r: layer.paint.circle_radius.unwrap_or(3.0).round().max(1.0) as i32,
                },
                "symbol" => {
                    let text_sz = layer
                        .layout
                        .as_ref()
                        .and_then(|l| l.get("text-size"))
                        .and_then(|v| v.as_f64())
                        .unwrap_or(11.0);
                    PreparedKind::Symbol {
                        text_c: parse_css_color(
                            layer.paint.text_color.as_deref().unwrap_or("#1f2937"),
                            1.0,
                        ),
                        halo_c: layer
                            .paint
                            .text_halo_color
                            .as_deref()
                            .map(|c| parse_css_color(c, 0.95)),
                        halo_w: layer
                            .paint
                            .text_halo_width
                            .unwrap_or(1.5)
                            .round()
                            .clamp(0.0, 3.0) as i32,
                        scale: if text_sz >= 14.0 { 2 } else { 1 },
                    }
                }
                _ => PreparedKind::Line {
                    line_c: parse_css_color(
                        layer.paint.line_color.as_deref().unwrap_or("#f59e0b"),
                        layer.paint.line_opacity.unwrap_or(0.92),
                    ),
                    lw: layer.paint.line_width.unwrap_or(1.5),
                },
            };
            PreparedLayer { layer, kind }
        })
        .collect();

    let entries: Vec<((u32, u32), Vec<usize>)> = tile_index.into_iter().collect();
    let scale = (1u64 << z) as f64;
    let sz = PNG_TILE_SIZE as i32;
    let to_px = |p: &[f64; 2], tx: u32, ty: u32| -> (i32, i32) {
        (
            ((p[0] * scale - tx as f64) * sz as f64).round() as i32,
            ((p[1] * scale - ty as f64) * sz as f64).round() as i32,
        )
    };

    let ring_to_px = |ring: &[[f64; 2]], tx: u32, ty: u32| -> Vec<(i32, i32)> {
        let mut out = Vec::with_capacity(ring.len().min(512));
        for p in ring {
            let pt = to_px(p, tx, ty);
            if out.last().copied() != Some(pt) {
                out.push(pt);
            }
        }
        out
    };

    const RASTER_CHUNK_TILES: usize = 2048;
    for chunk in entries.chunks(RASTER_CHUNK_TILES) {
        let render_chunk = || {
            chunk
                .par_iter()
                .filter_map(|((tx, ty), indices)| {
                    let tx = *tx;
                    let ty = *ty;
                    let mut rgba = vec![0u8; PNG_TILE_SIZE * PNG_TILE_SIZE * 4];
                    let mut drew = false;
                    for pl in &prepared_layers {
                        let layer = pl.layer;
                        for &idx in indices {
                            let f = &features[idx];
                            if let Some(sl) = layer.source_layer.as_deref() {
                                if sl != f.source_layer {
                                    continue;
                                }
                            }
                            if let Some(ref flt) = layer.filter {
                                if !eval_mapbox_filter(flt, &f.attrs) {
                                    continue;
                                }
                            }
                            match pl.kind {
                                PreparedKind::Fill { fill_c, outline_c } => {
                                    for poly in &f.polygons_merc {
                                        let rings: Vec<Vec<(i32, i32)>> =
                                            poly.iter().map(|r| ring_to_px(r, tx, ty)).collect();
                                        fill_polygon_rings(&mut rgba, sz, &rings, fill_c);
                                        drew = true;
                                        if let Some(oc) = outline_c {
                                            for ring in &rings {
                                                for w in ring.windows(2) {
                                                    draw_thick_line(
                                                        &mut rgba, sz, w[0].0, w[0].1, w[1].0,
                                                        w[1].1, 1.0, oc,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                PreparedKind::Circle { c, r } => {
                                    for p in &f.points_merc {
                                        let (cx, cy) = to_px(p, tx, ty);
                                        for oy in -r..=r {
                                            for ox in -r..=r {
                                                if ox * ox + oy * oy <= r * r {
                                                    blend_pixel(&mut rgba, sz, cx + ox, cy + oy, c);
                                                }
                                            }
                                        }
                                        drew = true;
                                    }
                                }
                                PreparedKind::Symbol {
                                    text_c,
                                    halo_c,
                                    halo_w,
                                    scale,
                                } => {
                                    if let Some(text) =
                                        extract_text_field(layer.layout.as_ref(), &f.attrs)
                                    {
                                        for p in &f.points_merc {
                                            let (cx, cy) = to_px(p, tx, ty);
                                            draw_bitmap_label(
                                                &mut rgba, sz, cx, cy, &text, scale, text_c,
                                                halo_c, halo_w,
                                            );
                                            drew = true;
                                        }
                                        for poly in &f.polygons_merc {
                                            let Some(outer) = poly.first() else {
                                                continue;
                                            };
                                            if outer.is_empty() {
                                                continue;
                                            }
                                            let (mut min_x, mut max_x, mut min_y, mut max_y) =
                                                (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
                                            for p in outer {
                                                let (px, py) = to_px(p, tx, ty);
                                                min_x = min_x.min(px);
                                                max_x = max_x.max(px);
                                                min_y = min_y.min(py);
                                                max_y = max_y.max(py);
                                            }
                                            if max_x - min_x >= 16 && max_y - min_y >= 10 {
                                                let cx = (min_x + max_x) / 2;
                                                let cy = (min_y + max_y) / 2;
                                                draw_bitmap_label(
                                                    &mut rgba, sz, cx, cy, &text, scale, text_c,
                                                    halo_c, halo_w,
                                                );
                                                drew = true;
                                            }
                                        }
                                    }
                                }
                                PreparedKind::Line { line_c, lw } => {
                                    for line in &f.lines_merc {
                                        let pts = ring_to_px(line, tx, ty);
                                        for w in pts.windows(2) {
                                            draw_thick_line(
                                                &mut rgba, sz, w[0].0, w[0].1, w[1].0, w[1].1, lw,
                                                line_c,
                                            );
                                            drew = true;
                                        }
                                    }
                                    for poly in &f.polygons_merc {
                                        for ring in poly {
                                            let pts = ring_to_px(ring, tx, ty);
                                            for w in pts.windows(2) {
                                                draw_thick_line(
                                                    &mut rgba, sz, w[0].0, w[0].1, w[1].0, w[1].1,
                                                    lw, line_c,
                                                );
                                                drew = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !drew {
                        return None;
                    }
                    if seen_tiles.contains(&(tx, ty)) {
                        Some((true, (tx, ty), rgba))
                    } else {
                        Some((false, (tx, ty), encode_raster_tile(&rgba, fmt, quality)))
                    }
                })
                .collect::<Vec<_>>()
        };
        let rendered = match pool {
            Some(p) => p.install(render_chunk),
            None => render_chunk(),
        };
        if rendered.is_empty() {
            continue;
        }
        let (mut fresh_enc, mut border_rgba) = (Vec::new(), Vec::new());
        for (is_border, coord, data) in rendered {
            if is_border {
                border_rgba.push((coord, data));
            } else {
                fresh_enc.push((coord, data));
            }
        }
        on_chunk(fresh_enc, border_rgba)?;
    }
    Ok(())
}
