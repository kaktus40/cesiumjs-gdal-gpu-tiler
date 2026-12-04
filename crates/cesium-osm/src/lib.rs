//! Standalone, zero-dependency, memory-frugal `.osm.pbf` reader (`OSMData` / `DenseNodes` / `Way`).
//!
//! Designed to be shared across pipelines (`build-vector`, `build3dtiles`, and `build-geocoder`):
//! - Scans PBF `BlobHeader` offsets sequentially, then decompresses & parses `PrimitiveBlock`s
//!   in parallel via Rayon.
//! - Applies [`OsmTagFilter`] directly on `StringTable` slices **before** allocating attribute
//!   strings, keeping only the requested tags.
//! - Uses a 2-pass sparse [`PagedBitset`] + compact `(i64, i32, i32)` (`1e-7` deg) coordinate
//!   table for `Way` geometry resolution instead of storing all planet nodes in a `HashMap`.

use anyhow::{bail, Context, Result};
#[cfg(not(feature = "libdeflate"))]
use flate2::{Decompress, FlushDecompress, Status};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// Geographic bounding box in WGS84 degrees (`EPSG:4326`).
#[derive(Debug, Clone, Copy)]
pub struct OsmBbox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// Geometry filter for an [`OsmTagRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsmGeomFilter {
    Any,
    Point,
    Line,
    Polygon,
}

/// One extraction rule mapping matching OSM tags to a logical `source_layer`.
#[derive(Debug, Clone)]
pub struct OsmTagRule {
    /// Target `source-layer` name (used by Mapbox styles / 3D Tiles / geocoder).
    pub source_layer: String,
    /// Allowed geometry kind.
    pub geometry: OsmGeomFilter,
    /// Required tags: `(key, None)` means key must exist; `(key, Some(vals))` means key must
    /// equal one of `vals`. All entries in `required_tags` must match (AND).
    pub required_tags: Vec<(String, Option<Vec<String>>)>,
    /// Tag keys to retain in `OsmFeature::attrs` (empty = retain none).
    pub keep_tags: Vec<String>,
}

/// Tag-driven filter passed to [`read_osm_pbf`].
#[derive(Debug, Clone, Default)]
pub struct OsmTagFilter {
    pub rules: Vec<OsmTagRule>,
}

impl OsmTagFilter {
    pub fn new(rules: Vec<OsmTagRule>) -> Self {
        Self { rules }
    }

    /// Preset for 3D Tiles building extrusion (`building=*` polygons).
    pub fn buildings_3d() -> Self {
        Self::new(vec![OsmTagRule {
            source_layer: "building".to_string(),
            geometry: OsmGeomFilter::Polygon,
            required_tags: vec![("building".to_string(), None)],
            keep_tags: [
                "building",
                "height",
                "building:levels",
                "roof:shape",
                "roof:colour",
                "building:colour",
                "name",
                "addr:housenumber",
                "addr:street",
                "addr:postcode",
                "addr:city",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }])
    }

    /// Preset for offline geocoder POI & address ingestion (`name` or `addr:housenumber`).
    pub fn geocoder_poi() -> Self {
        let keep: Vec<String> = [
            "name",
            "amenity",
            "shop",
            "tourism",
            "leisure",
            "railway",
            "addr:housenumber",
            "addr:street",
            "addr:place",
            "addr:postcode",
            "addr:city",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        Self::new(vec![
            OsmTagRule {
                source_layer: "poi".to_string(),
                geometry: OsmGeomFilter::Any,
                required_tags: vec![("name".to_string(), None)],
                keep_tags: keep.clone(),
            },
            OsmTagRule {
                source_layer: "address".to_string(),
                geometry: OsmGeomFilter::Any,
                required_tags: vec![("addr:housenumber".to_string(), None)],
                keep_tags: keep,
            },
        ])
    }

    /// Evaluate matching rules against an iterator of `(key, value)` tag pairs.
    /// Returns `(matched_source_layers, kept_attrs)` without allocating when nothing matches.
    #[allow(clippy::type_complexity)]
    fn match_tags<'a, I>(
        &self,
        geom: OsmGeomFilter,
        tags: I,
    ) -> Option<(Vec<String>, Vec<(String, String)>)>
    where
        I: Iterator<Item = (&'a str, &'a str)> + Clone,
    {
        if self.rules.is_empty() {
            let attrs = tags
                .take(16)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            return Some((vec!["features".to_string()], attrs));
        }
        let mut layers: Vec<String> = Vec::new();
        let mut keep_keys: Vec<&str> = Vec::new();
        for rule in &self.rules {
            if rule.geometry != OsmGeomFilter::Any && rule.geometry != geom {
                continue;
            }
            let ok = rule.required_tags.iter().all(|(rk, rvals)| {
                tags.clone().any(|(k, v)| {
                    k == rk
                        && match rvals {
                            None => true,
                            Some(vs) => vs.iter().any(|allowed| allowed == v),
                        }
                })
            });
            if ok {
                if !layers.iter().any(|l| l == &rule.source_layer) {
                    layers.push(rule.source_layer.clone());
                }
                for k in &rule.keep_tags {
                    let ks = k.as_str();
                    if !keep_keys.contains(&ks) {
                        keep_keys.push(ks);
                    }
                }
            }
        }
        if layers.is_empty() {
            return None;
        }
        let attrs = if keep_keys.is_empty() {
            Vec::new()
        } else {
            tags.filter(|(k, _)| keep_keys.contains(k))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        Some((layers, attrs))
    }
}

/// Decoded OSM geometry in WGS84 `[lon, lat]` degrees.
#[derive(Debug, Clone)]
pub enum OsmGeom {
    Point([f64; 2]),
    Line(Vec<[f64; 2]>),
    Polygon(Vec<[f64; 2]>),
    MultiPolygon(Vec<Vec<Vec<[f64; 2]>>>),
}

/// One extracted OSM feature ready for `build-vector`, `build3dtiles`, or `build-geocoder`.
#[derive(Debug, Clone)]
pub struct OsmFeature {
    pub id: i64,
    pub source_layer: String,
    pub geom: OsmGeom,
    pub attrs: Vec<(String, String)>,
}

/// Sparse 4096-bit-per-page bitset for 64-bit OSM node IDs.
#[derive(Default)]
struct PagedBitset {
    pages: HashMap<u64, Box<[u64; 64]>>,
}

impl PagedBitset {
    #[inline]
    fn insert(&mut self, id: u64) {
        let page_idx = id >> 12;
        let bit_in_page = (id & 0xFFF) as usize;
        let page = self
            .pages
            .entry(page_idx)
            .or_insert_with(|| Box::new([0u64; 64]));
        page[bit_in_page >> 6] |= 1u64 << (bit_in_page & 63);
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    #[inline]
    fn contains(&self, id: u64) -> bool {
        let page_idx = id >> 12;
        let Some(page) = self.pages.get(&page_idx) else {
            return false;
        };
        let bit_in_page = (id & 0xFFF) as usize;
        (page[bit_in_page >> 6] & (1u64 << (bit_in_page & 63))) != 0
    }
}

/// Sparse `O(1)` coordinate table (256 nodes per 2 KiB page) keyed by 64-bit OSM node ID.
#[derive(Default)]
struct PagedCoords {
    pages: HashMap<u64, Box<[(i32, i32); 256]>>,
}

impl PagedCoords {
    const EMPTY: (i32, i32) = (i32::MIN, i32::MIN);

    #[inline]
    fn insert(&mut self, id: i64, lon_e7: i32, lat_e7: i32) {
        if id < 0 {
            return;
        }
        let uid = id as u64;
        let page = self
            .pages
            .entry(uid >> 8)
            .or_insert_with(|| Box::new([Self::EMPTY; 256]));
        page[(uid & 0xFF) as usize] = (lon_e7, lat_e7);
    }

    #[inline]
    fn get(&self, id: i64) -> Option<(i32, i32)> {
        if id < 0 {
            return None;
        }
        let uid = id as u64;
        let page = self.pages.get(&(uid >> 8))?;
        let val = page[(uid & 0xFF) as usize];
        if val == Self::EMPTY {
            None
        } else {
            Some(val)
        }
    }
}

// --------------------------------------------------------------------------- minimal protobuf wire reader

struct PbReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PbReader<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    fn read_varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        while self.pos < self.buf.len() {
            let b = self.buf[self.pos];
            self.pos += 1;
            out |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift >= 64 {
                bail!("Malformed protobuf varint");
            }
        }
        bail!("Unexpected EOF in protobuf varint")
    }

    #[inline]
    fn read_key(&mut self) -> Result<(u32, u8)> {
        let k = self.read_varint()?;
        Ok(((k >> 3) as u32, (k & 7) as u8))
    }

    #[inline]
    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if self.pos + len > self.buf.len() {
            bail!("Protobuf length-delimited field exceeds buffer");
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    fn skip_field(&mut self, wire_type: u8) -> Result<()> {
        match wire_type {
            0 => {
                self.read_varint()?;
            }
            1 => {
                if self.pos + 8 > self.buf.len() {
                    bail!("Protobuf fixed64 EOF");
                }
                self.pos += 8;
            }
            2 => {
                let len = self.read_varint()? as usize;
                if self.pos + len > self.buf.len() {
                    bail!("Protobuf bytes EOF");
                }
                self.pos += len;
            }
            5 => {
                if self.pos + 4 > self.buf.len() {
                    bail!("Protobuf fixed32 EOF");
                }
                self.pos += 4;
            }
            _ => bail!("Unsupported protobuf wire type {wire_type}"),
        }
        Ok(())
    }
}

#[inline]
fn zigzag64(v: u64) -> i64 {
    ((v >> 1) as i64) ^ (-((v & 1) as i64))
}

#[inline]
fn in_bbox(lon: f64, lat: f64, bbox: Option<OsmBbox>) -> bool {
    match bbox {
        None => true,
        Some(b) => lon >= b.west && lon <= b.east && lat >= b.south && lat <= b.north,
    }
}

#[inline]
fn is_polygon_way_tags<'a, I>(refs: &[i64], tags: I) -> bool
where
    I: Iterator<Item = (&'a str, &'a str)> + Clone,
{
    if refs.len() < 4 || refs.first() != refs.last() {
        return false;
    }
    if tags.clone().any(|(k, v)| k == "area" && v == "no") {
        return false;
    }
    tags.clone().any(|(k, v)| {
        matches!(
            k,
            "building" | "landuse" | "natural" | "leisure" | "amenity" | "boundary"
        ) || (k == "area" && v == "yes")
            || (k == "waterway" && v == "riverbank")
    })
}

#[inline]
fn is_polygon_way(refs: &[i64], tags: &[(String, String)]) -> bool {
    is_polygon_way_tags(refs, tags.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

// --------------------------------------------------------------------------- PBF blob & block decoding

struct BlobIndex {
    offset: u64,
    size: u32,
}

fn scan_osm_data_blobs(file: &File) -> Result<Vec<BlobIndex>> {
    let file_len = file.metadata()?.len();
    let mut rdr = BufReader::with_capacity(64 * 1024, file);
    let mut blobs = Vec::new();
    let mut hdr_len_buf = [0u8; 4];
    let mut hdr_buf = Vec::new();

    while rdr.stream_position()? < file_len {
        rdr.read_exact(&mut hdr_len_buf)?;
        let hdr_len = u32::from_be_bytes(hdr_len_buf) as usize;
        if hdr_len == 0 || hdr_len > 64 * 1024 {
            bail!("Invalid OSM PBF BlobHeader length {hdr_len}");
        }
        hdr_buf.resize(hdr_len, 0);
        rdr.read_exact(&mut hdr_buf)?;
        let mut pb = PbReader::new(&hdr_buf);
        let mut blob_type = "";
        let mut datasize = 0u32;
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            match (fld, wt) {
                (1, 2) => blob_type = std::str::from_utf8(pb.read_bytes()?).unwrap_or(""),
                (3, 0) => datasize = pb.read_varint()? as u32,
                _ => pb.skip_field(wt)?,
            }
        }
        let offset = rdr.stream_position()?;
        if blob_type == "OSMData" && datasize > 0 {
            blobs.push(BlobIndex {
                offset,
                size: datasize,
            });
        }
        rdr.seek(SeekFrom::Current(datasize as i64))?;
    }
    Ok(blobs)
}

struct PbfFile<'a> {
    file: &'a File,
    #[cfg(not(unix))]
    lock: std::sync::Mutex<()>,
}

impl<'a> PbfFile<'a> {
    fn new(file: &'a File) -> Self {
        Self {
            file,
            #[cfg(not(unix))]
            lock: std::sync::Mutex::new(()),
        }
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buf, offset)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _g = self.lock.lock().unwrap();
            let mut f = self.file;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)?;
            Ok(())
        }
    }
}

#[cfg(feature = "libdeflate")]
mod libdeflate_zlib {
    use anyhow::{bail, Result};
    use std::ffi::{c_int, c_void};
    use std::ptr::NonNull;

    #[repr(C)]
    struct LibdeflateDecompressor {
        _private: [u8; 0],
    }

    const LIBDEFLATE_SUCCESS: c_int = 0;
    const LIBDEFLATE_INSUFFICIENT_SPACE: c_int = 3;

    extern "C" {
        fn libdeflate_alloc_decompressor() -> *mut LibdeflateDecompressor;
        fn libdeflate_free_decompressor(decompressor: *mut LibdeflateDecompressor);
        fn libdeflate_zlib_decompress(
            decompressor: *mut LibdeflateDecompressor,
            in_ptr: *const c_void,
            in_nbytes: usize,
            out_ptr: *mut c_void,
            out_nbytes_avail: usize,
            actual_out_nbytes_ret: *mut usize,
        ) -> c_int;
    }

    pub(super) struct ZlibDecompressor {
        ptr: NonNull<LibdeflateDecompressor>,
    }

    // SAFETY: Each Rayon worker owns its own `BlobScratch` (not shared across threads while in use),
    // and `libdeflate_decompressor` has no thread-affine global state.
    unsafe impl Send for ZlibDecompressor {}

    impl Default for ZlibDecompressor {
        fn default() -> Self {
            let ptr = unsafe { libdeflate_alloc_decompressor() };
            Self {
                ptr: NonNull::new(ptr).expect("libdeflate_alloc_decompressor returned null"),
            }
        }
    }

    impl Drop for ZlibDecompressor {
        fn drop(&mut self) {
            unsafe { libdeflate_free_decompressor(self.ptr.as_ptr()) };
        }
    }

    impl ZlibDecompressor {
        pub(super) fn decompress_into(
            &mut self,
            src: &[u8],
            raw_size: usize,
            out: &mut Vec<u8>,
        ) -> Result<()> {
            let mut cap = raw_size.max(src.len().saturating_mul(2)).max(64);
            for _ in 0..8 {
                out.resize(cap, 0);
                let mut actual = 0usize;
                let rc = unsafe {
                    libdeflate_zlib_decompress(
                        self.ptr.as_ptr(),
                        src.as_ptr() as *const c_void,
                        src.len(),
                        out.as_mut_ptr() as *mut c_void,
                        out.len(),
                        &mut actual,
                    )
                };
                if rc == LIBDEFLATE_SUCCESS {
                    out.truncate(actual);
                    return Ok(());
                }
                if rc == LIBDEFLATE_INSUFFICIENT_SPACE {
                    cap = cap.saturating_mul(2);
                    continue;
                }
                bail!("libdeflate_zlib_decompress failed with code {rc}");
            }
            bail!("libdeflate_zlib_decompress exceeded output buffer retries")
        }
    }
}

#[cfg_attr(feature = "libdeflate", derive(Default))]
struct BlobScratch {
    blob_buf: Vec<u8>,
    raw_buf: Vec<u8>,
    #[cfg(feature = "libdeflate")]
    decomp: libdeflate_zlib::ZlibDecompressor,
    #[cfg(not(feature = "libdeflate"))]
    decomp: Decompress,
}

#[cfg(not(feature = "libdeflate"))]
impl Default for BlobScratch {
    fn default() -> Self {
        Self {
            blob_buf: Vec::new(),
            raw_buf: Vec::new(),
            decomp: Decompress::new(true),
        }
    }
}

fn read_decompress_blob_into<'a>(
    pbf: &PbfFile<'_>,
    idx: &BlobIndex,
    scratch: &'a mut BlobScratch,
) -> Result<&'a [u8]> {
    scratch.blob_buf.resize(idx.size as usize, 0);
    pbf.read_exact_at(&mut scratch.blob_buf, idx.offset)?;

    let mut pb = PbReader::new(&scratch.blob_buf);
    let mut raw: Option<(usize, usize)> = None;
    let mut zlib: Option<(usize, usize)> = None;
    let mut raw_size = 0usize;
    while !pb.eof() {
        let (fld, wt) = pb.read_key()?;
        match (fld, wt) {
            (1, 2) => {
                let s = pb.read_bytes()?;
                raw = Some((pb.pos - s.len(), pb.pos));
            }
            (2, 0) => raw_size = pb.read_varint()? as usize,
            (3, 2) => {
                let s = pb.read_bytes()?;
                zlib = Some((pb.pos - s.len(), pb.pos));
            }
            _ => pb.skip_field(wt)?,
        }
    }
    if let Some((start, end)) = raw {
        return Ok(&scratch.blob_buf[start..end]);
    }
    if let Some((start, end)) = zlib {
        #[cfg(feature = "libdeflate")]
        {
            scratch.decomp.decompress_into(
                &scratch.blob_buf[start..end],
                raw_size,
                &mut scratch.raw_buf,
            )?;
        }
        #[cfg(not(feature = "libdeflate"))]
        {
            scratch.raw_buf.clear();
            scratch.raw_buf.reserve(raw_size);
            scratch.decomp.reset(true);
            let status = scratch.decomp.decompress_vec(
                &scratch.blob_buf[start..end],
                &mut scratch.raw_buf,
                FlushDecompress::Finish,
            )?;
            if status != Status::StreamEnd {
                bail!("Incomplete zlib stream in OSM PBF Blob");
            }
        }
        return Ok(&scratch.raw_buf);
    }
    bail!("Unsupported OSM PBF Blob compression (only raw and zlib are supported)")
}

struct ParsedBlock<'a> {
    st_buf: &'a [u8],
    groups: Vec<&'a [u8]>,
    granularity: i64,
    lat_offset: i64,
    lon_offset: i64,
}

impl<'a> ParsedBlock<'a> {
    fn decode_strings(&self, out: &mut Vec<&'a str>) -> Result<()> {
        if !out.is_empty() || self.st_buf.is_empty() {
            return Ok(());
        }
        let mut spb = PbReader::new(self.st_buf);
        while !spb.eof() {
            let (sf, sw) = spb.read_key()?;
            if sf == 1 && sw == 2 {
                out.push(std::str::from_utf8(spb.read_bytes()?).unwrap_or(""));
            } else {
                spb.skip_field(sw)?;
            }
        }
        Ok(())
    }
}

fn parse_primitive_block(buf: &[u8]) -> Result<ParsedBlock<'_>> {
    let mut pb = PbReader::new(buf);
    let mut st_buf: &[u8] = &[];
    let mut groups = Vec::new();
    let mut granularity = 100i64;
    let mut lat_offset = 0i64;
    let mut lon_offset = 0i64;

    while !pb.eof() {
        let (fld, wt) = pb.read_key()?;
        match (fld, wt) {
            (1, 2) => st_buf = pb.read_bytes()?,
            (2, 2) => groups.push(pb.read_bytes()?),
            (17, 0) => granularity = pb.read_varint()? as i64,
            (19, 0) => lat_offset = pb.read_varint()? as i64,
            (20, 0) => lon_offset = pb.read_varint()? as i64,
            _ => pb.skip_field(wt)?,
        }
    }
    Ok(ParsedBlock {
        st_buf,
        groups,
        granularity,
        lat_offset,
        lon_offset,
    })
}

#[derive(Default, Clone, Copy)]
struct BlobKinds {
    has_nodes: bool,
    has_ways: bool,
}

struct PendingWay {
    id: i64,
    source_layer: String,
    refs: Vec<i64>,
    attrs: Vec<(String, String)>,
}

struct PendingRelation {
    id: i64,
    source_layer: String,
    outer_way_ids: Vec<i64>,
    inner_way_ids: Vec<i64>,
    attrs: Vec<(String, String)>,
}

fn read_packed_u32_into(bytes: &[u8], out: &mut Vec<u32>) -> Result<()> {
    out.clear();
    let mut pb = PbReader::new(bytes);
    while !pb.eof() {
        out.push(pb.read_varint()? as u32);
    }
    Ok(())
}

fn read_packed_sint64_into(bytes: &[u8], out: &mut Vec<i64>) -> Result<()> {
    out.clear();
    let mut pb = PbReader::new(bytes);
    while !pb.eof() {
        out.push(zigzag64(pb.read_varint()?));
    }
    Ok(())
}

fn parse_ways_and_rels_in_block(
    block: &ParsedBlock<'_>,
    filter: &OsmTagFilter,
    need_ways: bool,
    need_rels: bool,
) -> Result<(BlobKinds, Vec<PendingWay>, Vec<PendingRelation>)> {
    let mut kinds = BlobKinds::default();
    let mut ways = Vec::new();
    let mut rels = Vec::new();
    let mut strings = Vec::new();
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    let mut refs = Vec::new();
    let mut roles_sid = Vec::new();
    let mut memids = Vec::new();
    let mut types = Vec::new();

    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            match (fld, wt) {
                (1, 2) | (2, 2) => {
                    kinds.has_nodes = true;
                    pb.skip_field(wt)?;
                }
                (3, 2) => {
                    kinds.has_ways = true;
                    if !need_ways {
                        pb.skip_field(wt)?;
                        continue;
                    }
                    block.decode_strings(&mut strings)?;
                    let w_buf = pb.read_bytes()?;
                    let mut wpb = PbReader::new(w_buf);
                    let mut id = 0i64;
                    keys.clear();
                    vals.clear();
                    refs.clear();
                    while !wpb.eof() {
                        let (wf, ww) = wpb.read_key()?;
                        match (wf, ww) {
                            (1, 0) => id = wpb.read_varint()? as i64,
                            (2, 2) => read_packed_u32_into(wpb.read_bytes()?, &mut keys)?,
                            (3, 2) => read_packed_u32_into(wpb.read_bytes()?, &mut vals)?,
                            (8, 2) => read_packed_sint64_into(wpb.read_bytes()?, &mut refs)?,
                            _ => wpb.skip_field(ww)?,
                        }
                    }
                    if refs.len() < 2 || keys.len() != vals.len() {
                        continue;
                    }
                    for i in 1..refs.len() {
                        refs[i] += refs[i - 1];
                    }
                    let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                        Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                    });
                    let poly = is_polygon_way_tags(&refs, tag_iter.clone());
                    let geom_hint = if poly {
                        OsmGeomFilter::Polygon
                    } else {
                        OsmGeomFilter::Line
                    };
                    if let Some((layers, attrs)) = filter.match_tags(geom_hint, tag_iter) {
                        for sl in layers {
                            ways.push(PendingWay {
                                id,
                                source_layer: sl,
                                refs: refs.clone(),
                                attrs: attrs.clone(),
                            });
                        }
                    }
                }
                (4, 2) if need_rels => {
                    block.decode_strings(&mut strings)?;
                    let r_buf = pb.read_bytes()?;
                    let mut rpb = PbReader::new(r_buf);
                    let mut id = 0i64;
                    keys.clear();
                    vals.clear();
                    roles_sid.clear();
                    memids.clear();
                    types.clear();
                    while !rpb.eof() {
                        let (rf, rw) = rpb.read_key()?;
                        match (rf, rw) {
                            (1, 0) => id = rpb.read_varint()? as i64,
                            (2, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut keys)?,
                            (3, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut vals)?,
                            (8, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut roles_sid)?,
                            (9, 2) => read_packed_sint64_into(rpb.read_bytes()?, &mut memids)?,
                            (10, 2) => read_packed_u32_into(rpb.read_bytes()?, &mut types)?,
                            _ => rpb.skip_field(rw)?,
                        }
                    }
                    if keys.len() != vals.len() || memids.is_empty() {
                        continue;
                    }
                    let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                        Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                    });
                    let is_mp = tag_iter
                        .clone()
                        .any(|(k, v)| k == "type" && (v == "multipolygon" || v == "boundary"));
                    if !is_mp {
                        continue;
                    }
                    let Some((layers, attrs)) = filter.match_tags(OsmGeomFilter::Polygon, tag_iter)
                    else {
                        continue;
                    };
                    let mut outer_way_ids = Vec::new();
                    let mut inner_way_ids = Vec::new();
                    let mut cur_mem = 0i64;
                    let n_mems = roles_sid.len().min(memids.len()).min(types.len());
                    for i in 0..n_mems {
                        cur_mem += memids[i];
                        if types[i] != 1 {
                            continue;
                        }
                        let role = strings.get(roles_sid[i] as usize).copied().unwrap_or("");
                        if role == "inner" {
                            inner_way_ids.push(cur_mem);
                        } else if role == "outer" || role.is_empty() {
                            outer_way_ids.push(cur_mem);
                        }
                    }
                    if outer_way_ids.is_empty() {
                        continue;
                    }
                    for sl in layers {
                        rels.push(PendingRelation {
                            id,
                            source_layer: sl,
                            outer_way_ids: outer_way_ids.clone(),
                            inner_way_ids: inner_way_ids.clone(),
                            attrs: attrs.clone(),
                        });
                    }
                }
                _ => pb.skip_field(wt)?,
            }
        }
    }
    Ok((kinds, ways, rels))
}

fn parse_rel_way_refs_in_block(
    block: &ParsedBlock<'_>,
    needed_rel_ways: &PagedBitset,
) -> Result<Vec<(i64, Vec<i64>)>> {
    let mut out = Vec::new();
    let mut refs = Vec::new();
    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            if fld == 3 && wt == 2 {
                let w_buf = pb.read_bytes()?;
                let mut wpb = PbReader::new(w_buf);
                let mut id = 0i64;
                refs.clear();
                while !wpb.eof() {
                    let (wf, ww) = wpb.read_key()?;
                    match (wf, ww) {
                        (1, 0) => id = wpb.read_varint()? as i64,
                        (8, 2) => read_packed_sint64_into(wpb.read_bytes()?, &mut refs)?,
                        _ => wpb.skip_field(ww)?,
                    }
                }
                if id >= 0 && refs.len() >= 2 && needed_rel_ways.contains(id as u64) {
                    for i in 1..refs.len() {
                        refs[i] += refs[i - 1];
                    }
                    out.push((id, refs.clone()));
                }
            } else {
                pb.skip_field(wt)?;
            }
        }
    }
    Ok(out)
}

#[allow(clippy::type_complexity)]
fn parse_nodes_in_block(
    block: &ParsedBlock<'_>,
    filter: &OsmTagFilter,
    needed_nodes: &PagedBitset,
    bbox: Option<OsmBbox>,
) -> Result<(Vec<(i64, i32, i32)>, Vec<OsmFeature>)> {
    let mut coords = Vec::new();
    let mut points = Vec::new();
    let has_point_rules = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Point));

    let to_e7 = |raw: i64, off: i64| -> (i32, f64) {
        let nano = off + block.granularity * raw;
        ((nano / 100) as i32, nano as f64 * 1e-9)
    };

    let mut strings = Vec::new();
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    let mut ids = Vec::new();
    let mut lats = Vec::new();
    let mut lons = Vec::new();
    let mut kvs: Vec<i32> = Vec::new();
    let mut tag_pairs: Vec<(&str, &str)> = Vec::new();

    for &g in &block.groups {
        let mut pb = PbReader::new(g);
        while !pb.eof() {
            let (fld, wt) = pb.read_key()?;
            match (fld, wt) {
                (1, 2) => {
                    // Single Node
                    let n_buf = pb.read_bytes()?;
                    let mut npb = PbReader::new(n_buf);
                    let mut id = 0i64;
                    let mut lat_r = 0i64;
                    let mut lon_r = 0i64;
                    keys.clear();
                    vals.clear();
                    while !npb.eof() {
                        let (nf, nw) = npb.read_key()?;
                        match (nf, nw) {
                            (1, 0) => id = zigzag64(npb.read_varint()?),
                            (2, 2) if has_point_rules => {
                                read_packed_u32_into(npb.read_bytes()?, &mut keys)?
                            }
                            (3, 2) if has_point_rules => {
                                read_packed_u32_into(npb.read_bytes()?, &mut vals)?
                            }
                            (8, 0) => lat_r = zigzag64(npb.read_varint()?),
                            (9, 0) => lon_r = zigzag64(npb.read_varint()?),
                            _ => npb.skip_field(nw)?,
                        }
                    }
                    let (lon_e7, lon) = to_e7(lon_r, block.lon_offset);
                    let (lat_e7, lat) = to_e7(lat_r, block.lat_offset);
                    if id >= 0 && needed_nodes.contains(id as u64) {
                        coords.push((id, lon_e7, lat_e7));
                    }
                    if has_point_rules
                        && !keys.is_empty()
                        && keys.len() == vals.len()
                        && in_bbox(lon, lat, bbox)
                    {
                        block.decode_strings(&mut strings)?;
                        let tag_iter = keys.iter().zip(&vals).filter_map(|(&k, &v)| {
                            Some((*strings.get(k as usize)?, *strings.get(v as usize)?))
                        });
                        if let Some((layers, attrs)) =
                            filter.match_tags(OsmGeomFilter::Point, tag_iter)
                        {
                            for sl in layers {
                                points.push(OsmFeature {
                                    id,
                                    source_layer: sl,
                                    geom: OsmGeom::Point([lon, lat]),
                                    attrs: attrs.clone(),
                                });
                            }
                        }
                    }
                }
                (2, 2) => {
                    // DenseNodes
                    let d_buf = pb.read_bytes()?;
                    let mut dpb = PbReader::new(d_buf);
                    ids.clear();
                    lats.clear();
                    lons.clear();
                    kvs.clear();
                    while !dpb.eof() {
                        let (df, dw) = dpb.read_key()?;
                        match (df, dw) {
                            (1, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut ids)?,
                            (8, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut lats)?,
                            (9, 2) => read_packed_sint64_into(dpb.read_bytes()?, &mut lons)?,
                            (10, 2) if has_point_rules => {
                                let mut kpb = PbReader::new(dpb.read_bytes()?);
                                while !kpb.eof() {
                                    kvs.push(kpb.read_varint()? as i32);
                                }
                            }
                            _ => dpb.skip_field(dw)?,
                        }
                    }
                    if has_point_rules && !kvs.is_empty() {
                        block.decode_strings(&mut strings)?;
                    }
                    let (mut cur_id, mut cur_lat, mut cur_lon) = (0i64, 0i64, 0i64);
                    let mut kv_idx = 0usize;
                    for i in 0..ids.len().min(lats.len()).min(lons.len()) {
                        cur_id += ids[i];
                        cur_lat += lats[i];
                        cur_lon += lons[i];
                        let (lon_e7, lon) = to_e7(cur_lon, block.lon_offset);
                        let (lat_e7, lat) = to_e7(cur_lat, block.lat_offset);
                        if cur_id >= 0 && needed_nodes.contains(cur_id as u64) {
                            coords.push((cur_id, lon_e7, lat_e7));
                        }
                        if !has_point_rules || kvs.is_empty() {
                            continue;
                        }
                        if !in_bbox(lon, lat, bbox) {
                            while kv_idx < kvs.len() {
                                let k = kvs[kv_idx];
                                kv_idx += 1;
                                if k == 0 {
                                    break;
                                }
                                if kv_idx < kvs.len() {
                                    kv_idx += 1;
                                }
                            }
                            continue;
                        }
                        tag_pairs.clear();
                        while kv_idx < kvs.len() {
                            let k = kvs[kv_idx];
                            kv_idx += 1;
                            if k == 0 {
                                break;
                            }
                            if kv_idx < kvs.len() {
                                let v = kvs[kv_idx];
                                kv_idx += 1;
                                if let (Some(&ks), Some(&vs)) =
                                    (strings.get(k as usize), strings.get(v as usize))
                                {
                                    tag_pairs.push((ks, vs));
                                }
                            }
                        }
                        if !tag_pairs.is_empty() {
                            if let Some((layers, attrs)) =
                                filter.match_tags(OsmGeomFilter::Point, tag_pairs.iter().copied())
                            {
                                for sl in layers {
                                    points.push(OsmFeature {
                                        id: cur_id,
                                        source_layer: sl,
                                        geom: OsmGeom::Point([lon, lat]),
                                        attrs: attrs.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
                _ => pb.skip_field(wt)?,
            }
        }
    }
    Ok((coords, points))
}

fn resolve_way_batch(
    ways: Vec<PendingWay>,
    coords: &PagedCoords,
    bbox: Option<OsmBbox>,
) -> Vec<OsmFeature> {
    ways.into_par_iter()
        .filter_map(|w| {
            let mut pts = Vec::with_capacity(w.refs.len());
            let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
            for &r in &w.refs {
                let (lon_e7, lat_e7) = coords.get(r)?;
                let lon = lon_e7 as f64 * 1e-7;
                let lat = lat_e7 as f64 * 1e-7;
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                pts.push([lon, lat]);
            }
            if let Some(bb) = bbox {
                if max_lon < bb.west
                    || min_lon > bb.east
                    || max_lat < bb.south
                    || min_lat > bb.north
                {
                    return None;
                }
            }
            let geom = if is_polygon_way(&w.refs, &w.attrs) {
                OsmGeom::Polygon(pts)
            } else {
                OsmGeom::Line(pts)
            };
            Some(OsmFeature {
                id: w.id,
                source_layer: w.source_layer,
                geom,
                attrs: w.attrs,
            })
        })
        .collect()
}

fn stitch_rings(way_ids: &[i64], rel_way_refs: &HashMap<i64, Vec<i64>>) -> Vec<Vec<i64>> {
    let mut segments: Vec<Vec<i64>> = way_ids
        .iter()
        .filter_map(|wid| rel_way_refs.get(wid).cloned())
        .filter(|r| r.len() >= 2)
        .collect();
    let mut rings = Vec::new();
    while let Some(mut cur) = segments.pop() {
        while cur.first() != cur.last() {
            let tail = *cur.last().unwrap();
            if let Some(pos) = segments.iter().position(|s| s.first() == Some(&tail)) {
                let next = segments.swap_remove(pos);
                cur.extend_from_slice(&next[1..]);
            } else if let Some(pos) = segments.iter().position(|s| s.last() == Some(&tail)) {
                let mut next = segments.swap_remove(pos);
                next.reverse();
                cur.extend_from_slice(&next[1..]);
            } else {
                break;
            }
        }
        if cur.len() >= 4 && cur.first() == cur.last() {
            rings.push(cur);
        }
    }
    rings
}

fn ring_contains_point(ring: &[[f64; 2]], pt: [f64; 2]) -> bool {
    let mut inside = false;
    let mut j = ring.len().saturating_sub(1);
    for (i, &[xi, yi]) in ring.iter().enumerate() {
        let [xj, yj] = ring[j];
        if ((yi > pt[1]) != (yj > pt[1]))
            && (pt[0] < (xj - xi) * (pt[1] - yi) / (yj - yi + f64::EPSILON) + xi)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn resolve_relation_batch(
    rels: Vec<PendingRelation>,
    rel_way_refs: &HashMap<i64, Vec<i64>>,
    coords: &PagedCoords,
    bbox: Option<OsmBbox>,
) -> Vec<OsmFeature> {
    rels.into_par_iter()
        .filter_map(|rel| {
            let outer_id_rings = stitch_rings(&rel.outer_way_ids, rel_way_refs);
            if outer_id_rings.is_empty() {
                return None;
            }
            let inner_id_rings = stitch_rings(&rel.inner_way_ids, rel_way_refs);
            let resolve_ring = |node_ids: &[i64]| -> Option<Vec<[f64; 2]>> {
                let mut pts = Vec::with_capacity(node_ids.len());
                for &nid in node_ids {
                    let (lon_e7, lat_e7) = coords.get(nid)?;
                    pts.push([lon_e7 as f64 * 1e-7, lat_e7 as f64 * 1e-7]);
                }
                Some(pts)
            };

            let mut polys: Vec<Vec<Vec<[f64; 2]>>> = Vec::with_capacity(outer_id_rings.len());
            let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
            for r in outer_id_rings {
                let pts = resolve_ring(&r)?;
                for &[lon, lat] in &pts {
                    min_lon = min_lon.min(lon);
                    max_lon = max_lon.max(lon);
                    min_lat = min_lat.min(lat);
                    max_lat = max_lat.max(lat);
                }
                polys.push(vec![pts]);
            }
            if let Some(bb) = bbox {
                if max_lon < bb.west
                    || min_lon > bb.east
                    || max_lat < bb.south
                    || min_lat > bb.north
                {
                    return None;
                }
            }
            for r in inner_id_rings {
                if let Some(pts) = resolve_ring(&r) {
                    if let Some(&first_pt) = pts.first() {
                        if let Some(poly) = polys
                            .iter_mut()
                            .find(|p| ring_contains_point(&p[0], first_pt))
                        {
                            poly.push(pts);
                        }
                    }
                }
            }
            let geom = if polys.len() == 1 && polys[0].len() == 1 {
                OsmGeom::Polygon(
                    polys
                        .into_iter()
                        .next()
                        .unwrap()
                        .into_iter()
                        .next()
                        .unwrap(),
                )
            } else {
                OsmGeom::MultiPolygon(polys)
            };
            Some(OsmFeature {
                id: rel.id,
                source_layer: rel.source_layer,
                geom,
                attrs: rel.attrs,
            })
        })
        .collect()
}

/// Stream an `.osm.pbf` file in batches of up to `batch_size` [`OsmFeature`]s.
///
/// Uses a single shared file handle (`read_exact_at` on Unix), per-thread decompression
/// scratch buffers (`libdeflate` when enabled, reusable `flate2::Decompress` otherwise),
/// lazy `StringTable` decoding, an `O(1)` [`PagedCoords`] lookup table, and `Relation`
/// multipolygon stitching.
pub fn read_osm_pbf_batched<F>(
    path: &Path,
    filter: &OsmTagFilter,
    bbox: Option<OsmBbox>,
    batch_size: usize,
    mut on_batch: F,
) -> Result<()>
where
    F: FnMut(Vec<OsmFeature>) -> Result<()>,
{
    let file = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let blobs = scan_osm_data_blobs(&file)?;
    if blobs.is_empty() {
        return Ok(());
    }
    let pbf = PbfFile::new(&file);
    let batch_size = batch_size.max(1);

    let need_ways = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| r.geometry != OsmGeomFilter::Point);
    let need_rels = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Polygon));
    let has_point_rules = filter.rules.is_empty()
        || filter
            .rules
            .iter()
            .any(|r| matches!(r.geometry, OsmGeomFilter::Any | OsmGeomFilter::Point));

    // Pass 1: parallel scan of matching ways & multipolygon relations + per-blob kind mask.
    let mut pending_ways: Vec<PendingWay> = Vec::new();
    let mut pending_rels: Vec<PendingRelation> = Vec::new();
    let mut blob_kinds: Vec<BlobKinds> = Vec::new();
    if need_ways || need_rels {
        let pass1 = blobs
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_ways_and_rels_in_block(&blk, filter, need_ways, need_rels)
            })
            .collect::<Result<Vec<_>>>()?;
        blob_kinds.reserve(pass1.len());
        for (kinds, ways, rels) in pass1 {
            blob_kinds.push(kinds);
            pending_ways.extend(ways);
            pending_rels.extend(rels);
        }
    }

    // Pass 1b (only if multipolygon relations matched): fetch node refs of member ways.
    let mut rel_way_refs: HashMap<i64, Vec<i64>> = HashMap::new();
    if !pending_rels.is_empty() {
        let mut needed_rel_ways = PagedBitset::default();
        for r in &pending_rels {
            for &wid in r.outer_way_ids.iter().chain(&r.inner_way_ids) {
                if wid >= 0 {
                    needed_rel_ways.insert(wid as u64);
                }
            }
        }
        let way_blobs: Vec<&BlobIndex> = blobs
            .iter()
            .zip(&blob_kinds)
            .filter_map(|(b, k)| if k.has_ways { Some(b) } else { None })
            .collect();
        let rel_way_chunks = way_blobs
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_rel_way_refs_in_block(&blk, &needed_rel_ways)
            })
            .collect::<Result<Vec<_>>>()?;
        for chunk in rel_way_chunks {
            for (wid, refs) in chunk {
                rel_way_refs.insert(wid, refs);
            }
        }
    }

    let mut needed_nodes = PagedBitset::default();
    for w in &pending_ways {
        for &r in &w.refs {
            if r >= 0 {
                needed_nodes.insert(r as u64);
            }
        }
    }
    for refs in rel_way_refs.values() {
        for &r in refs {
            if r >= 0 {
                needed_nodes.insert(r as u64);
            }
        }
    }

    if !has_point_rules && needed_nodes.is_empty() {
        return Ok(());
    }

    // Pass 2: parallel scan of node-bearing blobs into O(1) PagedCoords + streaming POI batches.
    let node_blobs: Vec<&BlobIndex> = if blob_kinds.is_empty() {
        blobs.iter().collect()
    } else {
        blobs
            .iter()
            .zip(&blob_kinds)
            .filter_map(|(b, k)| if k.has_nodes { Some(b) } else { None })
            .collect()
    };
    let mut coords = PagedCoords::default();
    let mut point_buf: Vec<OsmFeature> = Vec::new();
    for blob_chunk in node_blobs.chunks(256) {
        let node_results = blob_chunk
            .par_iter()
            .map_init(BlobScratch::default, |scratch, b| {
                let raw = read_decompress_blob_into(&pbf, b, scratch)?;
                let blk = parse_primitive_block(raw)?;
                parse_nodes_in_block(&blk, filter, &needed_nodes, bbox)
            })
            .collect::<Result<Vec<_>>>()?;

        for (c, pts) in node_results {
            for (id, lon_e7, lat_e7) in c {
                coords.insert(id, lon_e7, lat_e7);
            }
            if !pts.is_empty() {
                point_buf.extend(pts);
                while point_buf.len() >= batch_size {
                    let rest = point_buf.split_off(batch_size);
                    let emit = std::mem::replace(&mut point_buf, rest);
                    on_batch(emit)?;
                }
            }
        }
    }
    if !point_buf.is_empty() {
        on_batch(point_buf)?;
    }
    drop(needed_nodes);

    // Pass 3: resolve ways and multipolygon relations in batches via O(1) PagedCoords.
    while !pending_ways.is_empty() {
        let take = pending_ways.len().min(batch_size);
        let tail = pending_ways.split_off(pending_ways.len() - take);
        let resolved = resolve_way_batch(tail, &coords, bbox);
        if !resolved.is_empty() {
            on_batch(resolved)?;
        }
    }
    while !pending_rels.is_empty() {
        let take = pending_rels.len().min(batch_size);
        let tail = pending_rels.split_off(pending_rels.len() - take);
        let resolved = resolve_relation_batch(tail, &rel_way_refs, &coords, bbox);
        if !resolved.is_empty() {
            on_batch(resolved)?;
        }
    }
    Ok(())
}

/// Read an `.osm.pbf` file using [`OsmTagFilter`] and an optional WGS84 `bbox`.
pub fn read_osm_pbf(
    path: &Path,
    filter: &OsmTagFilter,
    bbox: Option<OsmBbox>,
) -> Result<Vec<OsmFeature>> {
    let mut all = Vec::new();
    read_osm_pbf_batched(path, filter, bbox, usize::MAX, |batch| {
        all.extend(batch);
        Ok(())
    })?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            } else {
                out.push(b | 0x80);
            }
        }
    }

    fn pb_key(out: &mut Vec<u8>, fld: u32, wt: u8) {
        pb_varint(out, ((fld as u64) << 3) | (wt as u64));
    }

    fn pb_bytes(out: &mut Vec<u8>, fld: u32, data: &[u8]) {
        pb_key(out, fld, 2);
        pb_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    fn zig(v: i64) -> u64 {
        ((v << 1) ^ (v >> 63)) as u64
    }

    #[test]
    fn reads_synthetic_osm_pbf_nodes_and_ways_with_tag_filtering() {
        // String table: 0="", 1="building", 2="yes", 3="name", 4="Mairie", 5="amenity", 6="townhall"
        let strs = [
            "", "building", "yes", "name", "Mairie", "amenity", "townhall",
        ];
        let mut st_buf = Vec::new();
        for s in strs {
            pb_bytes(&mut st_buf, 1, s.as_bytes());
        }

        // DenseNodes: id 10 (POI), id 11..14 (square building corners)
        let ids = [10i64, 1, 1, 1, 1];
        let lats = [488_500_000i64, 0, 10_000, 0, -10_000];
        let lons = [23_500_000i64, 10_000, 0, -10_000, 0];
        let kvs = [3i32, 4, 5, 6, 0, 0, 0, 0, 0];
        let mut d_ids = Vec::new();
        let mut d_lats = Vec::new();
        let mut d_lons = Vec::new();
        let mut d_kvs = Vec::new();
        for v in ids {
            pb_varint(&mut d_ids, zig(v));
        }
        for v in lats {
            pb_varint(&mut d_lats, zig(v));
        }
        for v in lons {
            pb_varint(&mut d_lons, zig(v));
        }
        for v in kvs {
            pb_varint(&mut d_kvs, v as u64);
        }
        let mut dense_buf = Vec::new();
        pb_bytes(&mut dense_buf, 1, &d_ids);
        pb_bytes(&mut dense_buf, 8, &d_lats);
        pb_bytes(&mut dense_buf, 9, &d_lons);
        pb_bytes(&mut dense_buf, 10, &d_kvs);

        // Way 100: closed building [11, 12, 13, 14, 11]
        let mut w_keys = Vec::new();
        let mut w_vals = Vec::new();
        let mut w_refs = Vec::new();
        pb_varint(&mut w_keys, 1);
        pb_varint(&mut w_vals, 2);
        for d in [11i64, 1, 1, 1, -3] {
            pb_varint(&mut w_refs, zig(d));
        }
        let mut way_buf = Vec::new();
        pb_key(&mut way_buf, 1, 0);
        pb_varint(&mut way_buf, 100);
        pb_bytes(&mut way_buf, 2, &w_keys);
        pb_bytes(&mut way_buf, 3, &w_vals);
        pb_bytes(&mut way_buf, 8, &w_refs);

        let mut grp_buf = Vec::new();
        pb_bytes(&mut grp_buf, 2, &dense_buf);
        pb_bytes(&mut grp_buf, 3, &way_buf);

        let mut prim_buf = Vec::new();
        pb_bytes(&mut prim_buf, 1, &st_buf);
        pb_bytes(&mut prim_buf, 2, &grp_buf);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&prim_buf).unwrap();
        let z_data = enc.finish().unwrap();

        let mut blob_buf = Vec::new();
        pb_key(&mut blob_buf, 2, 0);
        pb_varint(&mut blob_buf, prim_buf.len() as u64);
        pb_bytes(&mut blob_buf, 3, &z_data);

        let mut hdr_buf = Vec::new();
        pb_bytes(&mut hdr_buf, 1, b"OSMData");
        pb_key(&mut hdr_buf, 3, 0);
        pb_varint(&mut hdr_buf, blob_buf.len() as u64);

        let p = std::env::temp_dir().join(format!("test_osm_{}.osm.pbf", std::process::id()));
        {
            let mut f = File::create(&p).unwrap();
            f.write_all(&(hdr_buf.len() as u32).to_be_bytes()).unwrap();
            f.write_all(&hdr_buf).unwrap();
            f.write_all(&blob_buf).unwrap();
        }

        // 1. Building filter -> only the polygon way
        let bldgs = read_osm_pbf(&p, &OsmTagFilter::buildings_3d(), None).unwrap();
        assert_eq!(bldgs.len(), 1);
        assert!(matches!(bldgs[0].geom, OsmGeom::Polygon(ref ring) if ring.len() == 5));
        assert_eq!(bldgs[0].attrs, vec![("building".into(), "yes".into())]);

        // 2. POI filter -> only the named townhall node
        let pois = read_osm_pbf(&p, &OsmTagFilter::geocoder_poi(), None).unwrap();
        assert_eq!(pois.len(), 1);
        assert!(matches!(pois[0].geom, OsmGeom::Point(_)));
        assert!(pois[0]
            .attrs
            .iter()
            .any(|(k, v)| k == "name" && v == "Mairie"));

        // 3. Batched streaming with batch_size = 1 -> emits each feature in its own batch
        let mut batches = Vec::new();
        read_osm_pbf_batched(&p, &OsmTagFilter::default(), None, 1, |b| {
            batches.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(batches.len(), 2);
        assert!(batches.iter().all(|b| b.len() == 1));

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn reads_multipolygon_relation_with_outer_and_inner_rings() {
        // StringTable: 0="", 1="type", 2="multipolygon", 3="building", 4="yes", 5="outer", 6="inner"
        let strs = [
            "",
            "type",
            "multipolygon",
            "building",
            "yes",
            "outer",
            "inner",
        ];
        let mut st_buf = Vec::new();
        for s in strs {
            pb_bytes(&mut st_buf, 1, s.as_bytes());
        }

        // DenseNodes:
        // 1..4: outer square (0,0)-(0.01,0.01)
        // 5..8: inner hole (0.002,0.002)-(0.008,0.008)
        let ids = [1i64, 1, 1, 1, 1, 1, 1, 1];
        let lats = [0i64, 0, 100_000, 0, -80_000, 0, 60_000, 0];
        let lons = [0i64, 100_000, 0, -100_000, 20_000, 60_000, 0, -60_000];
        let mut d_ids = Vec::new();
        let mut d_lats = Vec::new();
        let mut d_lons = Vec::new();
        for v in ids {
            pb_varint(&mut d_ids, zig(v));
        }
        for v in lats {
            pb_varint(&mut d_lats, zig(v));
        }
        for v in lons {
            pb_varint(&mut d_lons, zig(v));
        }
        let mut dense_buf = Vec::new();
        pb_bytes(&mut dense_buf, 1, &d_ids);
        pb_bytes(&mut dense_buf, 8, &d_lats);
        pb_bytes(&mut dense_buf, 9, &d_lons);

        // Untagged member ways:
        // Way 200 (outer): [1, 2, 3, 4, 1]
        // Way 201 (inner): [5, 6, 7, 8, 5]
        let make_way = |id: u64, deltas: [i64; 5]| -> Vec<u8> {
            let mut w_refs = Vec::new();
            for d in deltas {
                pb_varint(&mut w_refs, zig(d));
            }
            let mut w = Vec::new();
            pb_key(&mut w, 1, 0);
            pb_varint(&mut w, id);
            pb_bytes(&mut w, 8, &w_refs);
            w
        };
        let way200 = make_way(200, [1, 1, 1, 1, -3]);
        let way201 = make_way(201, [5, 1, 1, 1, -3]);

        // Relation 300: type=multipolygon, building=yes, members: way 200 (outer), way 201 (inner)
        let mut r_keys = Vec::new();
        let mut r_vals = Vec::new();
        let mut r_roles = Vec::new();
        let mut r_memids = Vec::new();
        let mut r_types = Vec::new();
        for k in [1u64, 3] {
            pb_varint(&mut r_keys, k);
        }
        for v in [2u64, 4] {
            pb_varint(&mut r_vals, v);
        }
        for r in [5u64, 6] {
            pb_varint(&mut r_roles, r);
        }
        for m in [200i64, 1] {
            pb_varint(&mut r_memids, zig(m));
        }
        for t in [1u64, 1] {
            pb_varint(&mut r_types, t);
        }
        let mut rel_buf = Vec::new();
        pb_key(&mut rel_buf, 1, 0);
        pb_varint(&mut rel_buf, 300);
        pb_bytes(&mut rel_buf, 2, &r_keys);
        pb_bytes(&mut rel_buf, 3, &r_vals);
        pb_bytes(&mut rel_buf, 8, &r_roles);
        pb_bytes(&mut rel_buf, 9, &r_memids);
        pb_bytes(&mut rel_buf, 10, &r_types);

        let mut grp_buf = Vec::new();
        pb_bytes(&mut grp_buf, 2, &dense_buf);
        pb_bytes(&mut grp_buf, 3, &way200);
        pb_bytes(&mut grp_buf, 3, &way201);
        pb_bytes(&mut grp_buf, 4, &rel_buf);

        let mut prim_buf = Vec::new();
        pb_bytes(&mut prim_buf, 1, &st_buf);
        pb_bytes(&mut prim_buf, 2, &grp_buf);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&prim_buf).unwrap();
        let z_data = enc.finish().unwrap();

        let mut blob_buf = Vec::new();
        pb_key(&mut blob_buf, 2, 0);
        pb_varint(&mut blob_buf, prim_buf.len() as u64);
        pb_bytes(&mut blob_buf, 3, &z_data);

        let mut hdr_buf = Vec::new();
        pb_bytes(&mut hdr_buf, 1, b"OSMData");
        pb_key(&mut hdr_buf, 3, 0);
        pb_varint(&mut hdr_buf, blob_buf.len() as u64);

        let p = std::env::temp_dir().join(format!("test_osm_mp_{}.osm.pbf", std::process::id()));
        {
            let mut f = File::create(&p).unwrap();
            f.write_all(&(hdr_buf.len() as u32).to_be_bytes()).unwrap();
            f.write_all(&hdr_buf).unwrap();
            f.write_all(&blob_buf).unwrap();
        }

        let bldgs = read_osm_pbf(&p, &OsmTagFilter::buildings_3d(), None).unwrap();
        assert_eq!(bldgs.len(), 1);
        assert_eq!(bldgs[0].id, 300);
        match &bldgs[0].geom {
            OsmGeom::MultiPolygon(polys) => {
                assert_eq!(polys.len(), 1);
                assert_eq!(polys[0].len(), 2); // 1 outer + 1 inner
            }
            other => panic!("Expected MultiPolygon, got {other:?}"),
        }

        let _ = std::fs::remove_file(&p);
    }
}
