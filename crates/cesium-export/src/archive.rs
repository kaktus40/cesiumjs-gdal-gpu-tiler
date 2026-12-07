//! Pure-Rust POSIX USTAR `.tar` / `.tar.gz` streaming archive writer for `cesium-export`
//! (`--archive <FILE.tar[.gz]>`).
//!
//! Allows exporting multi-million-tile pyramids (Terrain, 3D Tiles, Imagery) into a single
//! sequential archive without creating millions of inodes on disk.

use anyhow::{bail, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Streaming POSIX USTAR `.tar` (or `.tar.gz` / `.tgz`) writer with atomic `.tmp` rename.
pub(crate) struct TarWriter {
    writer: Box<dyn Write>,
    tmp_path: PathBuf,
    final_path: PathBuf,
}

impl TarWriter {
    /// Create a new `.tar` / `.tar.gz` archive at `final_path` (writing to a sibling `.tmp`
    /// file until [`Self::finish`] is called).
    pub(crate) fn create(final_path: &Path) -> Result<Self> {
        if let Some(parent) = final_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut tmp_name = final_path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = PathBuf::from(tmp_name);
        let file = File::create(&tmp_path)?;
        let buf = BufWriter::with_capacity(1024 * 1024, file);
        let is_gz = final_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gz") || e.eq_ignore_ascii_case("tgz"));
        let writer: Box<dyn Write> = if is_gz {
            Box::new(GzEncoder::new(buf, Compression::fast()))
        } else {
            Box::new(buf)
        };
        Ok(Self {
            writer,
            tmp_path,
            final_path: final_path.to_path_buf(),
        })
    }

    /// Write one regular file entry `rel_path` with contents `data` into the TAR stream.
    pub(crate) fn write_file(&mut self, rel_path: &str, data: &[u8]) -> Result<()> {
        let clean = rel_path.trim_start_matches("./").trim_start_matches('/');
        let (prefix, name) = split_ustar_path(clean)?;

        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut hdr[100..108], 0o644);
        write_octal(&mut hdr[108..116], 0);
        write_octal(&mut hdr[116..124], 0);
        write_octal(&mut hdr[124..136], data.len() as u64);
        write_octal(&mut hdr[136..148], 0);
        hdr[148..156].fill(b' ');
        hdr[156] = b'0'; // Regular file
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        }

        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let cksum_str = format!("{cksum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum_str.as_bytes());

        self.writer.write_all(&hdr)?;
        self.writer.write_all(data)?;
        let rem = data.len() % 512;
        if rem != 0 {
            let pad = [0u8; 512];
            self.writer.write_all(&pad[..512 - rem])?;
        }
        Ok(())
    }

    /// Finalize the TAR stream (two 512-byte EOF blocks), flush, and atomically rename `.tmp`
    /// to the destination path.
    pub(crate) fn finish(mut self) -> Result<()> {
        let eof = [0u8; 1024];
        self.writer.write_all(&eof)?;
        self.writer.flush()?;
        drop(self.writer);
        std::fs::rename(&self.tmp_path, &self.final_path)?;
        Ok(())
    }
}

/// Split `path` into POSIX USTAR `(prefix <= 155, name <= 100)`.
fn split_ustar_path(path: &str) -> Result<(&str, &str)> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    if path.len() <= 256 {
        if let Some(pos) = path[..path.len().min(155)].rfind('/') {
            let (p, n) = (&path[..pos], &path[pos + 1..]);
            if !n.is_empty() && n.len() <= 100 && p.len() <= 155 {
                return Ok((p, n));
            }
        }
    }
    bail!("Path '{path}' exceeds POSIX USTAR 256-byte limit")
}

/// Format `val` as NUL-terminated octal ASCII right-aligned inside `dst`.
fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len() - 1;
    let s = format!("{val:0width$o}", width = width);
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    dst[..width].copy_from_slice(&bytes[start..start + width]);
    dst[width] = 0;
}
