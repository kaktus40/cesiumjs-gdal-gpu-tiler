//! Format-agnostic streaming entry points for 3D Gaussian Splatting inputs
//! (`.ply` via [`super::ply`] and 32-byte Antimatter15 `.splat` binary streams).

use super::math::{quat_normalize, SH_C0};
pub use super::ply::stream_ply_splats;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

/// Parsed raw Gaussian splat expressed in the asset's source coordinate frame.
#[derive(Debug, Clone)]
pub struct RawSplat {
    /// Center position `(x, y, z)` in source units (meters, projected CRS, or degrees).
    pub pos: [f64; 3],
    /// Strictly positive linear semi-axis radii `(sx, sy, sz)`.
    pub scale: [f32; 3],
    /// Unit orientation quaternion stored in glTF `[x, y, z, w]` component order.
    pub rot: [f32; 4],
    /// Linear post-sigmoid opacity in `[0.0, 1.0]`.
    pub opacity: f32,
    /// Degree-0 DC spherical harmonics `[r, g, b]`.
    pub sh_dc: [f32; 3],
    /// Higher-order SH coefficients interleaved as `[r, g, b]` triplets (length `0`, `3`, `8`, or `15`).
    pub sh_rest: Vec<[f32; 3]>,
}

/// Recursively collect `.ply`, `.splat` or `.spz` files from input paths (files or folders), sorted lexicographically.
pub fn collect_splat_files(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            for entry in std::fs::read_dir(p)? {
                let ep = entry?.path();
                if ep.is_dir() {
                    out.extend(collect_splat_files(&[ep])?);
                } else if is_supported_splat_file(&ep) {
                    out.push(ep);
                }
            }
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            bail!("Splat input '{}' does not exist", p.display());
        }
    }
    out.sort();
    Ok(out)
}

/// Return `true` when `p` has a supported 3DGS file extension (`.ply`, `.splat` or `.spz`).
pub fn is_supported_splat_file(p: &Path) -> bool {
    let low = p.to_string_lossy().to_ascii_lowercase();
    low.ends_with(".ply") || low.ends_with(".splat") || low.ends_with(".spz")
}

/// Return the number of non-DC spherical harmonic coefficient triplets per color channel for `degree`.
#[inline]
pub fn sh_coeffs_per_channel(degree: u8) -> usize {
    match degree {
        0 => 0,
        1 => 3,
        2 => 8,
        _ => 15,
    }
}

/// Dispatch streaming to either the `.ply`, `.splat` or `.spz` decoder based on file extension.
pub fn stream_splat_file_dispatch<F>(path: &Path, max_sh_degree: u8, on_batch: F) -> Result<()>
where
    F: FnMut(&[RawSplat]) -> Result<()>,
{
    let low = path.to_string_lossy().to_ascii_lowercase();
    if low.ends_with(".splat") {
        stream_antimatter_splat(path, on_batch)
    } else if low.ends_with(".ply") {
        stream_ply_splats(path, max_sh_degree, on_batch)
    } else if low.ends_with(".spz") {
        stream_nianticsplat(path, on_batch)
    } else {
        bail!("Unsupported splat extension for '{}'", path.display())
    }
}

/// Stream 32-byte Antimatter15 `.splat` records (`3×f32 pos`, `3×f32 scale`, `4×u8 rgba`, `4×u8 rot_wxyz`)
/// in bounded 8,192-record chunks.
pub fn stream_antimatter_splat<F>(path: &Path, mut on_batch: F) -> Result<()>
where
    F: FnMut(&[RawSplat]) -> Result<()>,
{
    let f = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let total_len = f.metadata()?.len() as usize;
    if total_len == 0 {
        return Ok(());
    }
    let count = total_len / 32;
    let mut r = BufReader::with_capacity(1024 * 1024, f);
    let mut rec = [0u8; 32];
    let mut batch = Vec::with_capacity(8192);

    for _ in 0..count {
        r.read_exact(&mut rec)?;
        let px = f32::from_le_bytes(rec[0..4].try_into().unwrap()) as f64;
        let py = f32::from_le_bytes(rec[4..8].try_into().unwrap()) as f64;
        let pz = f32::from_le_bytes(rec[8..12].try_into().unwrap()) as f64;
        let sx = f32::from_le_bytes(rec[12..16].try_into().unwrap());
        let sy = f32::from_le_bytes(rec[16..20].try_into().unwrap());
        let sz = f32::from_le_bytes(rec[20..24].try_into().unwrap());
        if !(px.is_finite()
            && py.is_finite()
            && pz.is_finite()
            && sx.is_finite()
            && sy.is_finite()
            && sz.is_finite())
        {
            continue;
        }
        let sh_dc = [
            ((rec[24] as f32 / 255.0) - 0.5) / SH_C0,
            ((rec[25] as f32 / 255.0) - 0.5) / SH_C0,
            ((rec[26] as f32 / 255.0) - 0.5) / SH_C0,
        ];
        let opacity = (rec[27] as f32 / 255.0).clamp(0.0, 1.0);
        // .splat stores normalized (w, x, y, z) quantized as round((v * 128) + 128).
        let rot = quat_normalize([
            (rec[29] as f32 - 128.0) / 128.0,
            (rec[30] as f32 - 128.0) / 128.0,
            (rec[31] as f32 - 128.0) / 128.0,
            (rec[28] as f32 - 128.0) / 128.0,
        ]);

        batch.push(RawSplat {
            pos: [px, py, pz],
            scale: [
                sx.abs().clamp(1e-6, 1e4),
                sy.abs().clamp(1e-6, 1e4),
                sz.abs().clamp(1e-6, 1e4),
            ],
            rot,
            opacity,
            sh_dc,
            sh_rest: Vec::new(),
        });
        if batch.len() >= 8192 {
            on_batch(&batch)?;
            batch.clear();
        }
    }

    if !batch.is_empty() {
        on_batch(&batch)?;
    }
    Ok(())
}

/// Stream 32-byte Niantic `.spz` records (`3×f32 pos`, `3×f32 scale`, `4×u8 rgba`, `4×u8 rot_qwxyz`)
/// in bounded 8,192-record chunks.
pub fn stream_nianticsplat<F>(path: &Path, mut on_batch: F) -> Result<()>
where
    F: FnMut(&[RawSplat]) -> Result<()>,
{
    // Niantic SPZ v2 format: each record is 32 bytes:
    //   bytes 0-3   : x position (f32 LE)
    //   bytes 4-7   : y position (f32 LE)
    //   bytes 8-11  : z position (f32 LE)
    //   bytes 12-15 : x scale   (f32 LE, strictly positive)
    //   bytes 16-19 : y scale   (f32 LE, strictly positive)
    //   bytes 20-23 : z scale   (f32 LE, strictly positive)
    //   bytes 24-27 : rgba color (4×u8, normalized to [0,1] via /255)
    //   bytes 28-31 : quaternion (4×u8, encoded as round((v * 128) + 128), same as .splat format)
    let f = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let total_len = f.metadata()?.len() as usize;
    if total_len == 0 {
        return Ok(());
    }
    let count = total_len / 32;
    let mut r = BufReader::with_capacity(1024 * 1024, f);
    let mut rec = [0u8; 32];
    let mut batch = Vec::with_capacity(8192);

    for _ in 0..count {
        r.read_exact(&mut rec)?;
        // Positions are f32 LE, 4 bytes each.
        let px = f32::from_le_bytes(rec[0..4].try_into().unwrap()) as f64;
        let py = f32::from_le_bytes(rec[4..8].try_into().unwrap()) as f64;
        let pz = f32::from_le_bytes(rec[8..12].try_into().unwrap()) as f64;
        let sx = f32::from_le_bytes(rec[12..16].try_into().unwrap());
        let sy = f32::from_le_bytes(rec[16..20].try_into().unwrap());
        let sz = f32::from_le_bytes(rec[20..24].try_into().unwrap());
        if !(px.is_finite()
            && py.is_finite()
            && pz.is_finite()
            && sx.is_finite()
            && sy.is_finite()
            && sz.is_finite())
        {
            continue;
        }
        let r_val = rec[24] as f32 / 255.0;
        let g_val = rec[25] as f32 / 255.0;
        let b_val = rec[26] as f32 / 255.0;
        let a_val = rec[27] as f32 / 255.0;
        // Decode quaternion from 4 u8 values, same encoding as .splat: (v * 128) + 128.
        let qw = (rec[28] as f32 - 128.0) / 128.0;
        let qx = (rec[29] as f32 - 128.0) / 128.0;
        let qy = (rec[30] as f32 - 128.0) / 128.0;
        let qz = (rec[31] as f32 - 128.0) / 128.0;
        let rot = quat_normalize([qw, qx, qy, qz]);

        batch.push(RawSplat {
            pos: [px, py, pz],
            scale: [
                sx.abs().clamp(1e-6, 1e4),
                sy.abs().clamp(1e-6, 1e4),
                sz.abs().clamp(1e-6, 1e4),
            ],
            rot,
            opacity: a_val,
            sh_dc: [r_val, g_val, b_val],
            sh_rest: Vec::new(),
        });
        if batch.len() >= 8192 {
            on_batch(&batch)?;
            batch.clear();
        }
    }

    if !batch.is_empty() {
        on_batch(&batch)?;
    }
    Ok(())
}
