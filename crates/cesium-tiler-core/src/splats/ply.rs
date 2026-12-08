//! Streaming `.ply` (`binary_little_endian 1.0` and `ascii 1.0`) 3D Gaussian
//! Splatting reader (`cesium-tiler build-splats`).
//!
//! Responsibilities:
//! - Dynamically parses PLY vertex property tables (`x/y/z`, `f_dc_0..2` or
//!   fallback `red/green/blue`, `f_rest_0..44`, `scale_0..2`, `opacity`, `rot_0..3`).
//! - Converts training-space representations into ratified Khronos
//!   `KHR_gaussian_splatting` baseline values:
//!   - linear positive radii via `exp(scale_i)`,
//!   - linear `[0, 1]` opacity via logistic `sigmoid(opacity)`,
//!   - normalized glTF `[x, y, z, w]` quaternions reordered from `(w, x, y, z)`,
//!   - channel-major planar `f_rest_*` arrays remapped into interleaved RGB SH triplets.

use super::io::{sh_coeffs_per_channel, RawSplat};
use super::math::{quat_normalize, sigmoid, SH_C0};
use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// Encoding wire layout declared by a PLY header `format` directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlyFormat {
    /// Human-readable whitespace-separated ASCII floats/integers per vertex line.
    Ascii,
    /// Packed little-endian IEEE/integer vertex records following `end_header\n`.
    BinaryLittleEndian,
}

/// Scalar type of a single PLY vertex property column.
#[derive(Debug, Clone, Copy)]
enum PlyScalarType {
    /// Signed 8-bit integer (`char` / `int8`).
    Char,
    /// Unsigned 8-bit integer (`uchar` / `uint8`).
    UChar,
    /// Signed 16-bit integer (`short` / `int16`).
    Short,
    /// Unsigned 16-bit integer (`ushort` / `uint16`).
    UShort,
    /// Signed 32-bit integer (`int` / `int32`).
    Int,
    /// Unsigned 32-bit integer (`uint` / `uint32`).
    UInt,
    /// IEEE-754 32-bit float (`float` / `float32`).
    Float,
    /// IEEE-754 64-bit float (`double` / `float64`).
    Double,
}

impl PlyScalarType {
    /// Parse a PLY header scalar type keyword into [`PlyScalarType`].
    fn from_name(s: &str) -> Result<Self> {
        match s {
            "char" | "int8" => Ok(Self::Char),
            "uchar" | "uint8" => Ok(Self::UChar),
            "short" | "int16" => Ok(Self::Short),
            "ushort" | "uint16" => Ok(Self::UShort),
            "int" | "int32" => Ok(Self::Int),
            "uint" | "uint32" => Ok(Self::UInt),
            "float" | "float32" => Ok(Self::Float),
            "double" | "float64" => Ok(Self::Double),
            other => bail!("Unsupported PLY property type '{other}'"),
        }
    }

    /// Return the fixed binary byte width of this PLY scalar type.
    #[inline]
    fn byte_len(self) -> usize {
        match self {
            Self::Char | Self::UChar => 1,
            Self::Short | Self::UShort => 2,
            Self::Int | Self::UInt | Self::Float => 4,
            Self::Double => 8,
        }
    }

    /// Decode a little-endian binary slice matching `self` into an `f64` value.
    #[inline]
    fn read_le_f64(self, b: &[u8]) -> f64 {
        match self {
            Self::Char => (b[0] as i8) as f64,
            Self::UChar => b[0] as f64,
            Self::Short => i16::from_le_bytes(b[0..2].try_into().unwrap()) as f64,
            Self::UShort => u16::from_le_bytes(b[0..2].try_into().unwrap()) as f64,
            Self::Int => i32::from_le_bytes(b[0..4].try_into().unwrap()) as f64,
            Self::UInt => u32::from_le_bytes(b[0..4].try_into().unwrap()) as f64,
            Self::Float => f32::from_le_bytes(b[0..4].try_into().unwrap()) as f64,
            Self::Double => f64::from_le_bytes(b[0..8].try_into().unwrap()),
        }
    }
}

/// Metadata and fixed byte offset for one property column on `element vertex`.
#[derive(Debug, Clone)]
struct PlyProperty {
    /// Column name (e.g. `"x"`, `"f_dc_0"`, `"scale_0"`, `"rot_0"`).
    name: String,
    /// Binary scalar encoding declared in the header.
    ty: PlyScalarType,
    /// Byte offset from the start of each packed binary vertex record.
    offset: usize,
}

/// Parsed PLY file header describing vertex count, binary stride, and property schema.
struct PlyHeader {
    /// ASCII vs. binary little-endian record layout.
    format: PlyFormat,
    /// Total number of vertex records following `end_header`.
    vertex_count: usize,
    /// Total byte stride of one binary vertex record.
    stride: usize,
    /// Ordered column descriptors matching vertex record order.
    props: Vec<PlyProperty>,
}

/// Parse the ASCII header block up to and including `end_header`.
fn parse_ply_header<R: BufRead>(r: &mut R) -> Result<PlyHeader> {
    let mut line = String::new();
    let n = r.read_line(&mut line)?;
    if n == 0 || line.trim() != "ply" {
        bail!("Input is not a valid PLY file (missing 'ply' magic)");
    }

    let mut format: Option<PlyFormat> = None;
    let mut in_vertex = false;
    let mut vertex_count = 0usize;
    let mut props = Vec::new();
    let mut stride = 0usize;

    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            bail!("Unexpected EOF in PLY header");
        }
        let t = line.trim();
        if t == "end_header" {
            break;
        }
        if t.is_empty() || t.starts_with("comment") || t.starts_with("obj_info") {
            continue;
        }
        let parts: Vec<&str> = t.split_whitespace().collect();
        match parts.as_slice() {
            ["format", "ascii", _] => format = Some(PlyFormat::Ascii),
            ["format", "binary_little_endian", _] => format = Some(PlyFormat::BinaryLittleEndian),
            ["format", fmt, _] => bail!("Unsupported PLY format '{fmt}'"),
            ["element", elem, count] => {
                in_vertex = *elem == "vertex";
                if in_vertex {
                    vertex_count = count.parse::<usize>().context("Invalid PLY vertex count")?;
                }
            }
            ["property", "list", ..] if in_vertex => {
                bail!("List properties on PLY vertices are not supported for 3DGS");
            }
            ["property", ty_name, prop_name] if in_vertex => {
                let ty = PlyScalarType::from_name(ty_name)?;
                props.push(PlyProperty {
                    name: (*prop_name).to_string(),
                    ty,
                    offset: stride,
                });
                stride += ty.byte_len();
            }
            _ => {}
        }
    }

    Ok(PlyHeader {
        format: format.ok_or_else(|| anyhow!("Missing PLY format line"))?,
        vertex_count,
        stride,
        props,
    })
}

/// Pre-resolved column index lookup table enabling branch-free per-vertex extraction.
struct PlySchema {
    /// Column indices for 3D position (`x`, `y`, `z`).
    ix: usize,
    /// Column index for `y`.
    iy: usize,
    /// Column index for `z`.
    iz: usize,
    /// Column indices for degree-0 SH (`f_dc_0`, `f_dc_1`, `f_dc_2`).
    fdc: Option<[usize; 3]>,
    /// Fallback RGB column indices `(index, is_uchar)` for un-trained PLY exports.
    rgb: Option<[(usize, bool); 3]>,
    /// Ordered column indices for planar higher-order SH (`f_rest_0..44`).
    f_rest: Vec<usize>,
    /// Column indices for log-scales (`scale_0..2`).
    scale: Option<[usize; 3]>,
    /// Column index for raw logit `opacity`.
    opacity: Option<usize>,
    /// Column indices for raw `(w, x, y, z)` quaternion (`rot_0..3`).
    rot: Option<[usize; 4]>,
}

impl PlySchema {
    /// Resolve standard 3DGS property indices from parsed header columns.
    fn from_props(props: &[PlyProperty]) -> Result<Self> {
        let find = |name: &str| props.iter().position(|p| p.name == name);
        let ix = find("x").ok_or_else(|| anyhow!("PLY vertex missing 'x'"))?;
        let iy = find("y").ok_or_else(|| anyhow!("PLY vertex missing 'y'"))?;
        let iz = find("z").ok_or_else(|| anyhow!("PLY vertex missing 'z'"))?;

        let fdc = match (find("f_dc_0"), find("f_dc_1"), find("f_dc_2")) {
            (Some(a), Some(b), Some(c)) => Some([a, b, c]),
            _ => None,
        };
        let rgb = match (find("red"), find("green"), find("blue")) {
            (Some(a), Some(b), Some(c)) => Some([
                (a, matches!(props[a].ty, PlyScalarType::UChar)),
                (b, matches!(props[b].ty, PlyScalarType::UChar)),
                (c, matches!(props[c].ty, PlyScalarType::UChar)),
            ]),
            _ => None,
        };

        let mut f_rest = Vec::new();
        for idx in 0..45 {
            if let Some(p) = find(&format!("f_rest_{idx}")) {
                f_rest.push(p);
            } else {
                break;
            }
        }

        let scale = match (find("scale_0"), find("scale_1"), find("scale_2")) {
            (Some(a), Some(b), Some(c)) => Some([a, b, c]),
            _ => None,
        };
        let opacity = find("opacity");
        let rot = match (find("rot_0"), find("rot_1"), find("rot_2"), find("rot_3")) {
            (Some(a), Some(b), Some(c), Some(d)) => Some([a, b, c, d]),
            _ => None,
        };

        Ok(Self {
            ix,
            iy,
            iz,
            fdc,
            rgb,
            f_rest,
            scale,
            opacity,
            rot,
        })
    }

    /// Convert one decoded row of `f64` scalars into a normalized [`RawSplat`],
    /// returning `None` if coordinates, scale, SH DC, or opacity contain non-finite floats.
    fn build_splat(&self, vals: &[f64], target_sh_coeffs: usize) -> Option<RawSplat> {
        let pos = [vals[self.ix], vals[self.iy], vals[self.iz]];
        if !pos.iter().all(|v| v.is_finite()) {
            return None;
        }

        let sh_dc = self.decode_sh_dc(vals)?;
        let sh_rest = self.decode_sh_rest(vals, target_sh_coeffs);
        let scale = self.decode_linear_scale(vals)?;
        let opacity = self.decode_linear_opacity(vals)?;
        let rot = if let Some([rw, rx, ry, rz]) = self.rot {
            // Standard 3DGS PLY stores quaternions as (w, x, y, z) -> glTF [x, y, z, w].
            quat_normalize([
                vals[rx] as f32,
                vals[ry] as f32,
                vals[rz] as f32,
                vals[rw] as f32,
            ])
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };

        Some(RawSplat {
            pos,
            scale,
            rot,
            opacity,
            sh_dc,
            sh_rest,
        })
    }

    /// Decode degree-0 spherical harmonic RGB color from `f_dc_0..2` or RGB fallback.
    fn decode_sh_dc(&self, vals: &[f64]) -> Option<[f32; 3]> {
        let sh_dc = if let Some([a, b, c]) = self.fdc {
            [vals[a] as f32, vals[b] as f32, vals[c] as f32]
        } else if let Some(rgb) = self.rgb {
            let mut out = [0.0f32; 3];
            for (k, &(idx, is_u8)) in rgb.iter().enumerate() {
                let c = if is_u8 {
                    vals[idx] as f32 / 255.0
                } else {
                    vals[idx] as f32
                };
                out[k] = (c.clamp(0.0, 1.0) - 0.5) / SH_C0;
            }
            out
        } else {
            [0.0, 0.0, 0.0]
        };
        sh_dc.iter().all(|v| v.is_finite()).then_some(sh_dc)
    }

    /// Remap channel-major planar `f_rest_*` scalars into interleaved RGB triplets.
    fn decode_sh_rest(&self, vals: &[f64], target_sh_coeffs: usize) -> Vec<[f32; 3]> {
        let k_file = self.f_rest.len() / 3;
        let k_take = target_sh_coeffs.min(k_file);
        let mut sh_rest = Vec::with_capacity(target_sh_coeffs);
        for j in 0..k_take {
            let t = [
                vals[self.f_rest[j]] as f32,
                vals[self.f_rest[k_file + j]] as f32,
                vals[self.f_rest[2 * k_file + j]] as f32,
            ];
            sh_rest.push(if t.iter().all(|v| v.is_finite()) {
                t
            } else {
                [0.0; 3]
            });
        }
        sh_rest.resize(target_sh_coeffs, [0.0; 3]);
        sh_rest
    }

    /// Exponentiate and clamp raw `.ply` log-scales into positive linear Gaussian radii.
    fn decode_linear_scale(&self, vals: &[f64]) -> Option<[f32; 3]> {
        if let Some([a, b, c]) = self.scale {
            let sx = (vals[a] as f32).exp();
            let sy = (vals[b] as f32).exp();
            let sz = (vals[c] as f32).exp();
            if !(sx.is_finite() && sy.is_finite() && sz.is_finite()) {
                return None;
            }
            Some([
                sx.clamp(1e-6, 1e4),
                sy.clamp(1e-6, 1e4),
                sz.clamp(1e-6, 1e4),
            ])
        } else {
            Some([0.05, 0.05, 0.05])
        }
    }

    /// Apply logistic [`sigmoid`] to convert raw logit `opacity` into `[0.0, 1.0]`.
    fn decode_linear_opacity(&self, vals: &[f64]) -> Option<f32> {
        if let Some(idx) = self.opacity {
            let op = vals[idx] as f32;
            op.is_finite().then(|| sigmoid(op).clamp(0.0, 1.0))
        } else {
            Some(1.0)
        }
    }
}

/// Stream valid Gaussian splats in bounded 8,192-record chunks from a `.ply` file
/// (`binary_little_endian` or `ascii`) without loading the full point set into RAM.
pub fn stream_ply_splats<F>(path: &Path, max_sh_degree: u8, mut on_batch: F) -> Result<()>
where
    F: FnMut(&[RawSplat]) -> Result<()>,
{
    let f = File::open(path).with_context(|| format!("Failed to open '{}'", path.display()))?;
    let mut r = BufReader::with_capacity(1024 * 1024, f);
    let hdr = parse_ply_header(&mut r)?;
    if hdr.vertex_count == 0 {
        return Ok(());
    }
    let schema = PlySchema::from_props(&hdr.props)?;
    let target_sh_coeffs = sh_coeffs_per_channel(max_sh_degree);

    let mut batch = Vec::with_capacity(8192);
    let mut vals = vec![0.0f64; hdr.props.len()];

    match hdr.format {
        PlyFormat::BinaryLittleEndian => {
            let mut rec = vec![0u8; hdr.stride];
            for _ in 0..hdr.vertex_count {
                r.read_exact(&mut rec)?;
                for (i, prop) in hdr.props.iter().enumerate() {
                    let s = prop.offset;
                    vals[i] = prop.ty.read_le_f64(&rec[s..s + prop.ty.byte_len()]);
                }
                if let Some(sp) = schema.build_splat(&vals, target_sh_coeffs) {
                    batch.push(sp);
                    if batch.len() >= 8192 {
                        on_batch(&batch)?;
                        batch.clear();
                    }
                }
            }
        }
        PlyFormat::Ascii => {
            let mut line = String::new();
            for _ in 0..hdr.vertex_count {
                line.clear();
                loop {
                    if r.read_line(&mut line)? == 0 {
                        bail!("Unexpected EOF while reading ASCII PLY vertices");
                    }
                    if !line.trim().is_empty() {
                        break;
                    }
                }
                let mut toks = line.split_whitespace();
                for v in vals.iter_mut() {
                    let tok = toks
                        .next()
                        .ok_or_else(|| anyhow!("Truncated vertex row in ASCII PLY"))?;
                    *v = tok
                        .parse::<f64>()
                        .with_context(|| format!("Invalid ASCII float '{tok}'"))?;
                }
                if let Some(sp) = schema.build_splat(&vals, target_sh_coeffs) {
                    batch.push(sp);
                    if batch.len() >= 8192 {
                        on_batch(&batch)?;
                        batch.clear();
                    }
                }
            }
        }
    }

    if !batch.is_empty() {
        on_batch(&batch)?;
    }
    Ok(())
}
