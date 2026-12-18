//! Texture draping & KTX2 (`KHR_texture_basisu`) encoding (`toktx` / `basisu`).
//!
//! Role in the pipeline: encodes roof draping textures and photogrammetric
//! sub-atlases to JPEG, WebP, or KTX2 (`UASTC` / `ETC1S`, optional mipmaps and
//! Zstd supercompression), automatically aligning KTX2 dimensions to multiples
//! of 4 so WebGL S3TC/RGTC/BPTC transcoding succeeds without validation errors.

use super::codec::encode_rgba_rect;
use super::ImageryTileFormat;
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

static KTX2_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Texture format embedded inside draped 3D Tiles `.glb` roofs or mesh atlases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DrapeTextureFormat {
    /// Core glTF 2.0 JPEG (`image/jpeg`).
    #[default]
    Jpeg,
    /// `EXT_texture_webp` (`image/webp`, ~25-30% smaller than JPEG).
    Webp,
    /// `KHR_texture_basisu` (`image/ktx2`, GPU-compressed in VRAM via `toktx` or `basisu`).
    Ktx2,
}

impl DrapeTextureFormat {
    /// Return the glTF MIME type for this texture format.
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Ktx2 => "image/ktx2",
        }
    }

    /// Return the glTF extension name required by this format, if any.
    pub fn extension_name(self) -> Option<&'static str> {
        match self {
            Self::Jpeg => None,
            Self::Webp => Some("EXT_texture_webp"),
            Self::Ktx2 => Some("KHR_texture_basisu"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ktx2Tool {
    Toktx,
    Basisu,
}

/// KTX2 supercompression mode (`KHR_texture_basisu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ktx2Mode {
    /// Automatic selection: `Uastc` when `quality >= 90`, `Etc1s` otherwise.
    #[default]
    Auto,
    /// High-precision UASTC block compression (4x4 BC7-like blocks, optional Zstd supercompression).
    Uastc,
    /// Compact ETC1S / BasisLZ compression with quantizer level mapped from quality (`1..=255`).
    Etc1s,
}

/// Fine-grained KTX2 encoding options (`toktx` / `basisu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ktx2Options {
    /// Supercompression codec (`Auto`, `Uastc`, or `Etc1s`).
    pub mode: Ktx2Mode,
    /// Whether to generate a full mipmap chain inside the `.ktx2` payload (default: `true`).
    pub mipmaps: bool,
    /// Optional Zstandard supercompression level (`1..=22`) applied to UASTC payloads on `toktx`.
    pub zcmp_level: Option<u8>,
}

impl Default for Ktx2Options {
    fn default() -> Self {
        Self {
            mode: Ktx2Mode::Auto,
            mipmaps: true,
            zcmp_level: None,
        }
    }
}

impl Ktx2Options {
    /// Resolve `Auto` into a concrete [`Ktx2Mode`] (`Uastc` vs `Etc1s`) using `quality`.
    pub fn resolve_mode(self, quality: u8) -> Ktx2Mode {
        match self.mode {
            Ktx2Mode::Auto => {
                if quality >= 90 {
                    Ktx2Mode::Uastc
                } else {
                    Ktx2Mode::Etc1s
                }
            }
            concrete => concrete,
        }
    }
}

static KTX2_TOOL_PROBE: OnceLock<Option<Ktx2Tool>> = OnceLock::new();

fn detect_ktx2_tool() -> Option<Ktx2Tool> {
    *KTX2_TOOL_PROBE.get_or_init(|| {
        if Command::new("toktx")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(Ktx2Tool::Toktx);
        }
        if Command::new("basisu")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(Ktx2Tool::Basisu);
        }
        None
    })
}

/// Returns `true` if `toktx` (Khronos KTX-Software) or `basisu` is available on `PATH`.
pub fn is_ktx2_encoder_available() -> bool {
    detect_ktx2_tool().is_some()
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn build_ktx2_tool_args(
    tool: Ktx2Tool,
    quality: u8,
    ktx2: Ktx2Options,
    out_ktx2: &std::path::Path,
    in_png: &std::path::Path,
) -> Vec<String> {
    let qlevel = ((quality.clamp(1, 100) as u32 * 255) / 100).clamp(1, 255);
    let mode = ktx2.resolve_mode(quality);
    let mut args = Vec::new();
    match tool {
        Ktx2Tool::Toktx => {
            args.push("--t2".to_string());
            if ktx2.mipmaps {
                args.push("--genmipmap".to_string());
            }
            match mode {
                Ktx2Mode::Uastc => {
                    args.push("--encode".to_string());
                    args.push("uastc".to_string());
                    let uq = ((quality.clamp(1, 100) as u32 * 4) / 100).min(4);
                    args.push("--uastc_quality".to_string());
                    args.push(uq.to_string());
                    if let Some(zcmp) = ktx2.zcmp_level {
                        args.push("--zcmp".to_string());
                        args.push(zcmp.clamp(1, 22).to_string());
                    }
                }
                Ktx2Mode::Etc1s | Ktx2Mode::Auto => {
                    args.push("--encode".to_string());
                    args.push("etc1s".to_string());
                    args.push("--qlevel".to_string());
                    args.push(qlevel.to_string());
                }
            }
            args.push(out_ktx2.to_string_lossy().into_owned());
            args.push(in_png.to_string_lossy().into_owned());
        }
        Ktx2Tool::Basisu => {
            args.push("-ktx2".to_string());
            if ktx2.mipmaps {
                args.push("-mipmap".to_string());
            }
            match mode {
                Ktx2Mode::Uastc => {
                    args.push("-uastc".to_string());
                    let uq = ((quality.clamp(1, 100) as u32 * 4) / 100).min(4);
                    args.push("-uastc_level".to_string());
                    args.push(uq.to_string());
                }
                Ktx2Mode::Etc1s | Ktx2Mode::Auto => {
                    args.push("-q".to_string());
                    args.push(qlevel.to_string());
                }
            }
            args.push("-output_file".to_string());
            args.push(out_ktx2.to_string_lossy().into_owned());
            args.push(in_png.to_string_lossy().into_owned());
        }
    }
    args
}

fn align_up_4(n: usize) -> usize {
    let clamped = n.max(4);
    (clamped + 3) & !3
}

fn resize_rgba_bilinear(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return rgba.to_vec();
    }
    // Precompute X interpolation indices & weights once outside the Y loop.
    let x_lut: Vec<(usize, usize, f32)> = (0..dst_w)
        .map(|x| {
            let sx = if dst_w > 1 {
                (x as f32) * ((src_w - 1) as f32) / ((dst_w - 1) as f32)
            } else {
                0.0
            };
            let x0 = (sx.floor() as usize).min(src_w - 1);
            let x1 = (x0 + 1).min(src_w - 1);
            (x0, x1, sx - (x0 as f32))
        })
        .collect();

    let mut out = vec![0u8; dst_w * dst_h * 4];
    for y in 0..dst_h {
        let sy = if dst_h > 1 {
            (y as f32) * ((src_h - 1) as f32) / ((dst_h - 1) as f32)
        } else {
            0.0
        };
        let y0 = (sy.floor() as usize).min(src_h - 1);
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = sy - (y0 as f32);
        let row0 = &rgba[y0 * src_w * 4..(y0 + 1) * src_w * 4];
        let row1 = &rgba[y1 * src_w * 4..(y1 + 1) * src_w * 4];
        let out_row = &mut out[y * dst_w * 4..(y + 1) * dst_w * 4];

        for (x, &(x0, x1, fx)) in x_lut.iter().enumerate() {
            let (i0, i1, dst_idx) = (x0 * 4, x1 * 4, x * 4);
            for c in 0..4 {
                let p00 = row0[i0 + c] as f32;
                let p10 = row0[i1 + c] as f32;
                let p01 = row1[i0 + c] as f32;
                let p11 = row1[i1 + c] as f32;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                out_row[dst_idx + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Encode a draped roof RGBA texture into JPEG, WebP, or KTX2 (`toktx`/`basisu`) using default KTX2 options.
pub fn encode_drape_texture(
    rgba: &[u8],
    width: usize,
    height: usize,
    format: DrapeTextureFormat,
    quality: u8,
) -> Result<Vec<u8>> {
    encode_drape_texture_with_options(rgba, width, height, format, quality, Ktx2Options::default())
}

/// Encode a draped roof or atlas RGBA texture into JPEG, WebP, or KTX2 with explicit [`Ktx2Options`].
pub fn encode_drape_texture_with_options(
    rgba: &[u8],
    width: usize,
    height: usize,
    format: DrapeTextureFormat,
    quality: u8,
    ktx2: Ktx2Options,
) -> Result<Vec<u8>> {
    match format {
        DrapeTextureFormat::Jpeg => {
            encode_rgba_rect(rgba, width, height, ImageryTileFormat::Jpeg, quality)
        }
        DrapeTextureFormat::Webp => {
            encode_rgba_rect(rgba, width, height, ImageryTileFormat::Webp, quality)
        }
        DrapeTextureFormat::Ktx2 => {
            let tool = detect_ktx2_tool().ok_or_else(|| {
                anyhow!(
                    "KTX2 encoding requested (--drape-format ktx2 / --atlas-format ktx2) but neither 'toktx' (Khronos KTX-Software) nor 'basisu' was found on PATH. Install KTX-Software or use webp / jpeg."
                )
            })?;
            let (kw, kh) = (align_up_4(width), align_up_4(height));
            let ktx2_rgba = resize_rgba_bilinear(rgba, width, height, kw, kh);
            let png_bytes = encode_rgba_rect(&ktx2_rgba, kw, kh, ImageryTileFormat::Png, 100)?;
            let seq = KTX2_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let tmp_dir = std::env::temp_dir();
            let in_png = tmp_dir.join(format!("ct_ktx2_in_{pid}_{seq}.png"));
            let out_ktx2 = tmp_dir.join(format!("ct_ktx2_out_{pid}_{seq}.ktx2"));
            let _guard_in = TempFileGuard(in_png.clone());
            let _guard_out = TempFileGuard(out_ktx2.clone());
            std::fs::write(&in_png, &png_bytes)?;

            let args = build_ktx2_tool_args(tool, quality, ktx2, &out_ktx2, &in_png);
            let bin = match tool {
                Ktx2Tool::Toktx => "toktx",
                Ktx2Tool::Basisu => "basisu",
            };
            let status = Command::new(bin).args(&args).output()?;
            if !status.status.success() {
                let stderr = String::from_utf8_lossy(&status.stderr);
                return Err(anyhow!("KTX2 encoder failed: {}", stderr.trim()));
            }
            Ok(std::fs::read(&out_ktx2)?)
        }
    }
}

#[cfg(test)]
mod ktx2_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn builds_toktx_and_basisu_args_for_uastc_etc1s_and_mipmaps() {
        let out = Path::new("/tmp/out.ktx2");
        let inp = Path::new("/tmp/in.png");

        let uastc_args = build_ktx2_tool_args(
            Ktx2Tool::Toktx,
            78,
            Ktx2Options {
                mode: Ktx2Mode::Uastc,
                mipmaps: true,
                zcmp_level: Some(9),
            },
            out,
            inp,
        );
        assert!(uastc_args.contains(&"--genmipmap".to_string()));
        assert!(uastc_args.windows(2).any(|w| w == ["--encode", "uastc"]));
        assert!(uastc_args.windows(2).any(|w| w == ["--zcmp", "9"]));

        let etc1s_no_mip = build_ktx2_tool_args(
            Ktx2Tool::Toktx,
            95,
            Ktx2Options {
                mode: Ktx2Mode::Etc1s,
                mipmaps: false,
                zcmp_level: None,
            },
            out,
            inp,
        );
        assert!(!etc1s_no_mip.contains(&"--genmipmap".to_string()));
        assert!(etc1s_no_mip.windows(2).any(|w| w == ["--encode", "etc1s"]));

        let basisu_uastc = build_ktx2_tool_args(
            Ktx2Tool::Basisu,
            80,
            Ktx2Options {
                mode: Ktx2Mode::Uastc,
                mipmaps: false,
                zcmp_level: None,
            },
            out,
            inp,
        );
        assert!(basisu_uastc.contains(&"-uastc".to_string()));
        assert!(!basisu_uastc.contains(&"-mipmap".to_string()));
    }

    #[test]
    fn ktx2_align_up_4_resizes_odd_dimensions() {
        let src = vec![128u8; 13 * 10 * 4];
        let (kw, kh) = (align_up_4(13), align_up_4(10));
        assert_eq!((kw, kh), (16, 12));
        let resized = resize_rgba_bilinear(&src, 13, 10, kw, kh);
        assert_eq!(resized.len(), 16 * 12 * 4);
        assert!(resized.iter().all(|&b| b == 128));
    }
}
