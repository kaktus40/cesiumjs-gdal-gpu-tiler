//! Low-level OSM PBF wire reader, positional blob I/O, and zlib decompression.
//!
//! Responsibilities:
//! - Sequential `BlobHeader` index scan (`scan_osm_data_blobs`).
//! - Lock-free positional blob reads (`PbfFile::read_exact_at` via `FileExt` on Unix).
//! - Per-thread scratch buffer & zlib decompression (`BlobScratch`, using `libdeflate` when
//!   enabled or reusable `flate2::Decompress` otherwise).
//! - Zero-copy protobuf cursor (`PbReader`) and lazy `StringTable` `PrimitiveBlock` header
//!   extraction (`ParsedBlock`).

use anyhow::{bail, Result};
#[cfg(not(feature = "libdeflate"))]
use flate2::{Decompress, FlushDecompress, Status};
use std::fs::File;
use std::io::{BufReader, Read, Seek as _, SeekFrom};

/// Cursor over an in-memory protobuf wire buffer.
pub(crate) struct PbReader<'a> {
    buf: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> PbReader<'a> {
    /// Wrap `buf` at offset `0`.
    #[inline]
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Return `true` when all bytes in `buf` have been consumed.
    #[inline]
    pub(crate) fn eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    /// Decode an unsigned LEB128 varint (up to 64 bits).
    #[inline]
    pub(crate) fn read_varint(&mut self) -> Result<u64> {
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

    /// Read the next `(field_number, wire_type)` tag from the protobuf stream.
    #[inline]
    pub(crate) fn read_key(&mut self) -> Result<(u32, u8)> {
        let k = self.read_varint()?;
        Ok(((k >> 3) as u32, (k & 7) as u8))
    }

    /// Read a length-delimited (`wire_type = 2`) byte slice without copying.
    #[inline]
    pub(crate) fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if self.pos + len > self.buf.len() {
            bail!("Protobuf length-delimited field exceeds buffer");
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    /// Advance past an unhandled protobuf field according to `wire_type`.
    pub(crate) fn skip_field(&mut self, wire_type: u8) -> Result<()> {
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

/// Decode a protobuf zigzag-encoded signed 64-bit integer (`sint64`).
#[inline]
pub(crate) fn zigzag64(v: u64) -> i64 {
    ((v >> 1) as i64) ^ (-((v & 1) as i64))
}

/// Decode a packed `repeated uint32` / `int32` field into `out` (clearing `out` first to reuse
/// its heap allocation).
pub(crate) fn read_packed_u32_into(bytes: &[u8], out: &mut Vec<u32>) -> Result<()> {
    out.clear();
    let mut pb = PbReader::new(bytes);
    while !pb.eof() {
        out.push(pb.read_varint()? as u32);
    }
    Ok(())
}

/// Decode a packed `repeated sint64` field into `out` (clearing `out` first to reuse its heap
/// allocation).
pub(crate) fn read_packed_sint64_into(bytes: &[u8], out: &mut Vec<i64>) -> Result<()> {
    out.clear();
    let mut pb = PbReader::new(bytes);
    while !pb.eof() {
        out.push(zigzag64(pb.read_varint()?));
    }
    Ok(())
}

/// Byte range of one `"OSMData"` `Blob` inside the `.osm.pbf` file.
pub(crate) struct BlobIndex {
    pub(crate) offset: u64,
    pub(crate) size: u32,
}

/// Sequentially scan `BlobHeader` frames in `file` and return the byte offsets of all
/// `"OSMData"` blobs.
///
/// Executed once at the start of [`crate::read_osm_pbf_batched`] before parallel passes.
pub(crate) fn scan_osm_data_blobs(file: &File) -> Result<Vec<BlobIndex>> {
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

/// Shared `.osm.pbf` handle supporting parallel positional reads across Rayon workers.
pub(crate) struct PbfFile<'a> {
    file: &'a File,
    #[cfg(not(unix))]
    lock: std::sync::Mutex<()>,
}

impl<'a> PbfFile<'a> {
    /// Wrap an already-opened read-only `File`.
    pub(crate) fn new(file: &'a File) -> Self {
        Self {
            file,
            #[cfg(not(unix))]
            lock: std::sync::Mutex::new(()),
        }
    }

    /// Fill `buf` from `offset` (lock-free `pread` via `FileExt::read_exact_at` on Unix).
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

#[cfg(all(feature = "libdeflate", feature = "flate2-fallback"))]
#[allow(dead_code)]
fn _use_flate2() {
    // Keep `flate2` referenced when workspace feature unification enables both
    // `libdeflate` and `flate2-fallback`, avoiding an unused-dependency warning.
    let _ = flate2::Compression::default();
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
        /// Decompress a zlib payload `src` into `out`, growing `out` if `raw_size` was missing
        /// or underestimated.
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

/// Per-Rayon-worker reusable buffers and zlib decompressor state (`map_init`).
#[cfg_attr(feature = "libdeflate", derive(Default))]
pub(crate) struct BlobScratch {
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

/// Read blob `idx` from `pbf` into `scratch` and return a slice of its decompressed
/// `PrimitiveBlock` bytes (zero-copy when `raw`, decompressed into `scratch.raw_buf` when `zlib`).
pub(crate) fn read_decompress_blob_into<'a>(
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

/// Top-level `PrimitiveBlock` metadata with a lazily-decoded `StringTable` slice.
pub(crate) struct ParsedBlock<'a> {
    st_buf: &'a [u8],
    pub(crate) groups: Vec<&'a [u8]>,
    pub(crate) granularity: i64,
    pub(crate) lat_offset: i64,
    pub(crate) lon_offset: i64,
}

impl<'a> ParsedBlock<'a> {
    /// Lazily decode UTF-8 `StringTable` entries into `out` only if `out` is still empty.
    ///
    /// Allows Pass 1 to skip `StringTable` decoding completely on node-only blobs, and Pass 2
    /// to skip it when no point rules are active.
    pub(crate) fn decode_strings(&self, out: &mut Vec<&'a str>) -> Result<()> {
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

/// Parse the top-level fields of a decompressed `PrimitiveBlock` buffer without decoding its
/// `StringTable` strings yet.
pub(crate) fn parse_primitive_block(buf: &[u8]) -> Result<ParsedBlock<'_>> {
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
