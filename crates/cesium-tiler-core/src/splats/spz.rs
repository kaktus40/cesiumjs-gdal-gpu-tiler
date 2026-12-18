//! SPZ v3 encoder/decoder for `KHR_gaussian_splatting_compression_spz_2`
//! (Niantic `NGSP` packed Gaussian format, gzip-compressed).
//!
//! Role in the pipeline: [`super::glb::encode_splats_glb`] embeds the blob
//! produced here as the first `bufferView` of every splat tile GLB. CesiumJS
//! 1.140 (`GltfSpzLoader`) reads `bufferView` 0 directly, decodes it with the
//! `@spz-loader/core` WASM wrapper in `UNSPECIFIED` coordinate mode (an
//! identity conversion), then assigns the decoded arrays verbatim to the
//! `POSITION`, `KHR_gaussian_splatting:SCALE/ROTATION`, `COLOR_0`, and
//! `SH_DEGREE_*` attributes (`processSpz`/`kOe` in the bundle). Raw glTF
//! attributes are still emitted alongside as a degraded POINTS fallback for
//! viewers without the SPZ extension.
//!
//! Format invariants (CesiumGS/spz v3, `load-spz.cc`):
//! - The payload is `gzip(header || positions || alphas || colors || scales
//!   || rotations || sh)` with non-interleaved attribute blocks.
//! - The 16-byte little-endian header is `{magic "NGSP", version=3,
//!   numPoints, shDegree, fractionalBits, flags=0, reserved=0}`.
//! - Positions are signed 24-bit fixed point (3 bytes/component, LE) scaled
//!   by `2^fractionalBits`; decoders accept any header value, so this encoder
//!   adapts `fractionalBits` per tile to the local coordinate extent instead
//!   of Niantic's fixed 12 (range ±2048 m), targeting ~0.25 mm resolution.
//! - Scales are stored as `u8 = clamp(round((ln(scale) + 10) * 16))`;
//!   the wrapper applies `exp` on decode, yielding linear radii in meters.
//! - Alphas are stored as `u8 = clamp(round(sigmoid(logit) * 255))`; the
//!   wrapper applies the sigmoid on decode, yielding linear opacity `[0, 1]`.
//! - Colors are the SH degree-0 (DC) coefficients mapped with the wide
//!   `0.15` factor (`u8 = clamp(round(dc * 0.15 * 255 + 127.5))`); the wrapper
//!   maps back with `dc * 0.282 + 0.5` to `COLOR_0` RGB.
//! - Rotations use the v3 "smallest-three" packing (4 bytes/splat): the
//!   largest quaternion component index (2 bits) followed by the three
//!   remaining components as `(signBit << 9) | magnitude10`, packed
//!   most-significant-first by ascending component index.
//! - Higher SH bands (degree >= 1) use 8-bit coefficients bucket-quantized
//!   to 5 bits (degree 1) or 4 bits (degrees 2-3) for better gzip ratios.
//!
//! Coordinate convention: this module is an identity codec. Callers pass
//! tile-local glTF LUF values (`east, up, -north`) and CesiumJS consumes the
//! decoded values as LUF unchanged, because it loads SPZ with
//! `coordinateSystem: "UNSPECIFIED"` (Niantic's converter is the identity
//! when either side is `UNSPECIFIED`).

use super::math::{quat_normalize, sigmoid};
use anyhow::{bail, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::{Read, Write};

/// SPZ DC color scale factor (wide-gamut mapping, see module docs).
const SPZ_COLOR_SCALE: f32 = 0.15;
/// `1/sqrt(2)`, the smallest-three magnitude normalization bound.
const SQRT1_2: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// Signed 24-bit position magnitude limit (`2^23`).
const FIXED24_LIMIT: f32 = 8_388_608.0;
/// Default fractional bits (Niantic value, ~0.25 mm resolution).
const DEFAULT_FRACTIONAL_BITS: u32 = 12;
/// Minimum fractional bits (coarsest admissible resolution, widest range).
const MIN_FRACTIONAL_BITS: u32 = 4;

/// One Gaussian prepared for SPZ packing, in tile-local glTF LUF meters.
///
/// All fields mirror the in-memory Niantic `GaussianCloud` semantics, so the
/// caller performs the linear/log domain conversions documented per field.
#[derive(Debug, Clone)]
pub struct SpzSplat<'a> {
    /// Tile-local position `(east, up, -north)` in meters (glTF LUF).
    pub position: [f32; 3],
    /// Natural logarithm of the linear semi-axis radii in meters;
    /// stored as `round((ln(scale) + 10) * 16)` clamped to `[0, 255]`.
    pub scale_log: [f32; 3],
    /// Unit quaternion `[x, y, z, w]` in tile-local glTF LUF orientation.
    pub rotation: [f32; 4],
    /// Raw opacity logit (pre-sigmoid); stored after sigmoid as `u8`.
    pub opacity_logit: f32,
    /// SH degree-0 (DC) RGB coefficients (raw `f_dc_*` values).
    pub sh_dc: [f32; 3],
    /// Higher-order SH RGB triplets, channel-fastest per coefficient,
    /// `0`, `3`, `8`, or `15` entries for degrees `0..=3`.
    pub sh_rest: &'a [[f32; 3]],
}

/// Decoded SPZ cloud returned by [`decode_spz_v3`], in Niantic cloud domains
/// (log scales, logit alphas, raw DC coefficients, `[x, y, z, w]` rotations).
#[derive(Debug, Clone, Default)]
pub struct SpzCloud {
    /// Number of Gaussians in the blob.
    pub num_points: usize,
    /// SH degree declared in the header.
    pub sh_degree: u8,
    /// Fractional fixed-point bits declared in the header.
    pub fractional_bits: u8,
    /// Tile-local positions in meters, `num_points * 3`.
    pub positions: Vec<f32>,
    /// Log scales (natural log of meters), `num_points * 3`.
    pub scales_log: Vec<f32>,
    /// Unit quaternions `[x, y, z, w]`, `num_points * 4`.
    pub rotations: Vec<f32>,
    /// Opacity logits (inverse sigmoid of the stored byte / 255).
    pub alphas_logit: Vec<f32>,
    /// Raw SH DC coefficients, `num_points * 3`.
    pub colors_dc: Vec<f32>,
    /// Higher-order SH coefficients, `num_points * sh_dim * 3`.
    pub sh: Vec<f32>,
}

/// Round and clamp a float to the SPZ `u8` domain (Niantic `toUint8`).
#[inline]
fn to_u8(x: f32) -> u8 {
    x.round().clamp(0.0, 255.0) as u8
}

/// Number of higher-order SH coefficients per channel for `degree`
/// (0 when the degree has no band beyond DC).
#[inline]
fn sh_dim_for_degree(degree: u8) -> usize {
    match degree {
        0 => 0,
        1 => 3,
        2 => 8,
        _ => 15,
    }
}

/// Pick the largest `fractionalBits` whose signed 24-bit fixed-point range
/// still covers `max_abs_m` (meters), starting from Niantic's 12 for
/// ~0.25 mm resolution and coarsening for very large tiles.
fn choose_fractional_bits(max_abs_m: f32) -> u8 {
    let mut bits = DEFAULT_FRACTIONAL_BITS;
    while bits > MIN_FRACTIONAL_BITS && max_abs_m * (1u32 << bits) as f32 >= FIXED24_LIMIT {
        bits -= 1;
    }
    bits as u8
}

/// Niantic `quantizeSH`: round to the nearest multiple of `bucket`
/// (8 for degree 1, 16 for degrees 2-3) around the 128 center.
#[inline]
fn quantize_sh(x: f32, bucket: i32) -> u8 {
    let q = (x * 128.0).round() as i32 + 128;
    let q = (q + bucket / 2) / bucket * bucket;
    q.clamp(0, 255) as u8
}

/// Niantic `unquantizeSH`.
#[inline]
fn unquantize_sh(x: u8) -> f32 {
    (x as f32 - 128.0) / 128.0
}

/// Pack one unit quaternion `[x, y, z, w]` with the v3 smallest-three scheme.
fn pack_rotation_smallest_three(rotation: [f32; 4]) -> [u8; 4] {
    let q = quat_normalize(rotation);
    let mut i_largest = 0usize;
    for i in 1..4 {
        if q[i].abs() > q[i_largest].abs() {
            i_largest = i;
        }
    }
    // -q is the same rotation; force the largest component positive so its
    // sign never needs to be stored (folded into the other sign bits).
    let negate = q[i_largest] < 0.0;
    let mut comp: u32 = i_largest as u32;
    for (i, &v) in q.iter().enumerate() {
        if i != i_largest {
            let negbit = u32::from((v < 0.0) ^ negate);
            let mag = (511.0 * (v.abs() / SQRT1_2) + 0.5) as u32;
            comp = (comp << 10) | (negbit << 9) | mag.min(511);
        }
    }
    comp.to_le_bytes()
}

/// Unpack one v3 smallest-three quaternion back to `[x, y, z, w]`.
fn unpack_rotation_smallest_three(r: [u8; 4]) -> [f32; 4] {
    let mut comp = u32::from_le_bytes(r);
    let i_largest = (comp >> 30) as usize;
    let mut rotation = [0.0f32; 4];
    let mut sum_squares = 0.0f32;
    for i in (0..4).rev() {
        if i != i_largest {
            let mag = comp & 0x1ff;
            let negbit = (comp >> 9) & 1;
            comp >>= 10;
            rotation[i] = SQRT1_2 * mag as f32 / 511.0;
            if negbit == 1 {
                rotation[i] = -rotation[i];
            }
            sum_squares += rotation[i] * rotation[i];
        }
    }
    rotation[i_largest] = (1.0 - sum_squares).max(0.0).sqrt();
    rotation
}

/// Encode `splats` into a gzip-compressed SPZ v3 blob.
///
/// Inputs are tile-local glTF LUF values (see [`SpzSplat`]); `sh_degree`
/// selects how many `sh_rest` triplets are packed (`0..=3`, clamped).
/// Positions are fixed-point encoded with an extent-adaptive
/// `fractionalBits` (see module docs); coordinates outside the signed
/// 24-bit range at the minimum resolution are saturated.
pub fn encode_spz_v3(splats: &[SpzSplat<'_>], sh_degree: u8) -> Result<Vec<u8>> {
    if splats.is_empty() {
        bail!("Cannot encode empty SPZ payload");
    }
    let degree = sh_degree.min(3);
    let sh_dim = sh_dim_for_degree(degree);
    let n = splats.len();

    let max_abs = splats
        .iter()
        .flat_map(|s| s.position.iter())
        .fold(
            0.0f32,
            |m, &v| if v.is_finite() { m.max(v.abs()) } else { m },
        );
    let fractional_bits = choose_fractional_bits(max_abs);
    let fixed_scale = (1u32 << u32::from(fractional_bits)) as f32;

    let mut raw: Vec<u8> = Vec::with_capacity(16 + n * (9 + 1 + 3 + 3 + 4 + sh_dim * 3));

    // Header: magic, version=3, numPoints, shDegree, fractionalBits, flags, reserved.
    raw.extend_from_slice(&0x5053_474eu32.to_le_bytes());
    raw.extend_from_slice(&3u32.to_le_bytes());
    raw.extend_from_slice(&(n as u32).to_le_bytes());
    raw.push(degree);
    raw.push(fractional_bits);
    raw.push(0); // flags: no antialiased (mip-splat) opt-in
    raw.push(0); // reserved

    // Positions: signed 24-bit fixed point, 3 bytes per component (LE).
    for s in splats {
        for &v in &s.position {
            let fixed = (v * fixed_scale)
                .round()
                .clamp(-FIXED24_LIMIT, FIXED24_LIMIT - 1.0);
            raw.extend_from_slice(&(fixed as i32).to_le_bytes()[..3]);
        }
    }
    // Alphas: u8 after sigmoid of the logit.
    for s in splats {
        raw.push(to_u8(sigmoid(s.opacity_logit) * 255.0));
    }
    // Colors: wide DC mapping with the 0.15 factor.
    for s in splats {
        for &dc in &s.sh_dc {
            raw.push(to_u8(dc * (SPZ_COLOR_SCALE * 255.0) + 0.5 * 255.0));
        }
    }
    // Scales: (ln(scale) + 10) * 16.
    for s in splats {
        for &log_scale in &s.scale_log {
            raw.push(to_u8((log_scale + 10.0) * 16.0));
        }
    }
    // Rotations: smallest-three quaternions.
    for s in splats {
        raw.extend_from_slice(&pack_rotation_smallest_three(s.rotation));
    }
    // Higher SH bands: degree-1 coefficients coarser-bucketed than the rest.
    if degree > 0 {
        for s in splats {
            for (coef, triplet) in s.sh_rest.iter().take(sh_dim).enumerate() {
                let bucket = if coef < 3 { 8 } else { 16 };
                for &v in triplet {
                    raw.push(quantize_sh(v, bucket));
                }
            }
            // Missing triplets (short sh_rest) pad with zeros (unquantize = 0).
            for _ in s.sh_rest.len().min(sh_dim)..sh_dim {
                raw.extend_from_slice(&[128, 128, 128]);
            }
        }
    }

    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::default());
    encoder.write_all(&raw)?;
    Ok(encoder.finish()?)
}

/// Decode a gzip-compressed or raw `NGSP` SPZ blob (versions 2-3 accepted; v1
/// float16 positions are rejected) into Niantic cloud domains.
///
/// This is the reference decoder used by unit tests and `.spz` input streaming,
/// mirroring `unpackGaussians` with an identity coordinate conversion.
pub fn decode_spz_v3(blob: &[u8]) -> Result<SpzCloud> {
    let owned;
    let raw: &[u8] = if blob.starts_with(b"NGSP") {
        blob
    } else {
        use flate2::read::GzDecoder;
        let mut buf = Vec::new();
        GzDecoder::new(blob).read_to_end(&mut buf)?;
        owned = buf;
        &owned
    };
    if raw.len() < 16 {
        bail!("SPZ payload too short: {} bytes", raw.len());
    }
    let magic = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    if magic != 0x5053_474e {
        bail!("SPZ header not found (magic {magic:#010x})");
    }
    let version = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if !(2..=3).contains(&version) {
        bail!("Unsupported SPZ version {version} (expected 2 or 3)");
    }
    let num_points = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
    if num_points > 10_000_000 {
        bail!("SPZ payload declares too many points: {num_points}");
    }
    let sh_degree = raw[12].min(3);
    let fractional_bits = raw[13].min(23);
    let sh_dim = sh_dim_for_degree(sh_degree);
    let rotation_bytes = if version >= 3 { 4 } else { 3 };
    let expected = 16 + num_points * (9 + 1 + 3 + 3 + rotation_bytes + sh_dim * 3);
    if raw.len() < expected {
        bail!(
            "SPZ payload truncated: {} bytes available, {expected} expected",
            raw.len()
        );
    }

    let mut cursor = 16usize;
    let take = |cursor: &mut usize, len: usize| -> &[u8] {
        let slice = &raw[*cursor..*cursor + len];
        *cursor += len;
        slice
    };

    let pos_block = take(&mut cursor, num_points * 9).to_vec();
    let alpha_block = take(&mut cursor, num_points).to_vec();
    let color_block = take(&mut cursor, num_points * 3).to_vec();
    let scale_block = take(&mut cursor, num_points * 3).to_vec();
    let rot_block = take(&mut cursor, num_points * rotation_bytes).to_vec();
    let sh_block = take(&mut cursor, num_points * sh_dim * 3).to_vec();

    let fixed_scale = 1.0f32 / (1u32 << u32::from(fractional_bits)) as f32;
    let mut positions = Vec::with_capacity(num_points * 3);
    for chunk in pos_block.as_chunks::<3>().0 {
        let mut fixed =
            i32::from(chunk[0]) | (i32::from(chunk[1]) << 8) | (i32::from(chunk[2]) << 16);
        if fixed & 0x80_0000 != 0 {
            fixed -= 1 << 24;
        }
        positions.push(fixed as f32 * fixed_scale);
    }

    let alphas_logit = alpha_block
        .iter()
        .map(|&b| {
            let p = (f32::from(b) / 255.0).clamp(1.0 / 255.0, 254.0 / 255.0);
            (p / (1.0 - p)).ln()
        })
        .collect();
    let colors_dc = color_block
        .iter()
        .map(|&b| ((f32::from(b) / 255.0) - 0.5) / SPZ_COLOR_SCALE)
        .collect();
    let scales_log = scale_block
        .iter()
        .map(|&b| f32::from(b) / 16.0 - 10.0)
        .collect();

    let mut rotations = Vec::with_capacity(num_points * 4);
    if version >= 3 {
        for chunk in rot_block.as_chunks::<4>().0 {
            rotations.extend_from_slice(&unpack_rotation_smallest_three([
                chunk[0], chunk[1], chunk[2], chunk[3],
            ]));
        }
    } else {
        // v2 first-three packing: xyz bytes rescaled to [-1, 1], w derived.
        for chunk in rot_block.as_chunks::<3>().0 {
            let q: Vec<f32> = chunk
                .iter()
                .map(|&b| (f32::from(b) / 127.5) - 1.0)
                .collect();
            let sum_sq = q[0] * q[0] + q[1] * q[1] + q[2] * q[2];
            rotations.push(q[0]);
            rotations.push(q[1]);
            rotations.push(q[2]);
            rotations.push((1.0 - sum_sq).max(0.0).sqrt());
        }
    }

    let sh = sh_block.iter().map(|&b| unquantize_sh(b)).collect();

    Ok(SpzCloud {
        num_points,
        sh_degree,
        fractional_bits,
        positions,
        scales_log,
        rotations,
        alphas_logit,
        colors_dc,
        sh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three degree-1 splats covering varied quaternions (including a
    /// negative-largest-component case that exercises the sign fold) plus
    /// mid-range opacities; assertions use each field's quantization step
    /// (position 1/4096 m, scale-log 1/16, DC 1/(0.15*255), SH bucket 8/128)
    /// rounded up to a safe tolerance.
    #[test]
    fn spz_v3_degree1_round_trip_within_quantization_steps() {
        let rest = [
            [[0.10, -0.20, 0.30], [0.05, 0.0, -0.05], [0.25, -0.15, 0.10]],
            [[-0.30, 0.20, 0.0], [0.10, 0.10, -0.10], [0.0, 0.05, -0.25]],
            [[0.0, 0.0, 0.0], [0.20, -0.20, 0.20], [-0.05, 0.15, -0.10]],
        ];
        let rotations = [
            [0.0, 0.0, 0.0, 1.0],
            quat_normalize([0.2, -0.3, 0.4, 0.8]),
            quat_normalize([-0.5, -0.5, -0.5, -0.5]),
        ];
        let splats: Vec<SpzSplat<'_>> = (0..3)
            .map(|i| SpzSplat {
                position: [1.25 + i as f32, -2.5 - i as f32, 3.75],
                scale_log: [-1.0 + i as f32 * 0.5, 0.0, 1.5 - i as f32 * 0.25],
                rotation: rotations[i],
                opacity_logit: [0.0, 2.0, -2.0][i],
                sh_dc: [0.5 - i as f32 * 0.3, -0.4, 0.2 + i as f32 * 0.1],
                sh_rest: &rest[i],
            })
            .collect();
        let cloud = decode_spz_v3(&encode_spz_v3(&splats, 1).unwrap()).unwrap();
        assert_eq!(cloud.num_points, 3);
        assert_eq!(cloud.sh_degree, 1);
        assert_eq!(cloud.fractional_bits, DEFAULT_FRACTIONAL_BITS as u8);
        for (i, s) in splats.iter().enumerate() {
            for c in 0..3 {
                assert!((cloud.positions[i * 3 + c] - s.position[c]).abs() < 0.001);
                assert!((cloud.scales_log[i * 3 + c] - s.scale_log[c]).abs() < 0.04);
                assert!((cloud.colors_dc[i * 3 + c] - s.sh_dc[c]).abs() < 0.02);
                for m in 0..3 {
                    let decoded = cloud.sh[(i * 3 + m) * 3 + c];
                    assert!((decoded - s.sh_rest[m][c]).abs() < 0.04);
                }
            }
            assert!((cloud.alphas_logit[i] - s.opacity_logit).abs() < 0.15);
            let dot: f32 = (0..4)
                .map(|c| cloud.rotations[i * 4 + c] * s.rotation[c])
                .sum();
            assert!(
                dot.abs() > 0.999,
                "rotation drift at splat {i}: |dot|={dot}"
            );
        }
    }

    /// A 3000 m extent overflows the default 12-bit fraction (range
    /// +/-2048 m), so the encoder must coarsen to 11 bits and still
    /// reproduce the coordinate within the coarser 1/2048 m step.
    #[test]
    fn spz_v3_fractional_bits_adapt_to_extent_and_reject_garbage() {
        let splats = [SpzSplat {
            position: [3000.0, -12.25, 0.5],
            scale_log: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            opacity_logit: 0.0,
            sh_dc: [0.0, 0.0, 0.0],
            sh_rest: &[],
        }];
        let cloud = decode_spz_v3(&encode_spz_v3(&splats, 0).unwrap()).unwrap();
        assert_eq!(cloud.fractional_bits, 11);
        assert!((cloud.positions[0] - 3000.0).abs() < 0.001);
        assert!((cloud.positions[1] + 12.25).abs() < 0.001);
        assert!(encode_spz_v3(&[], 0).is_err());
        assert!(decode_spz_v3(b"not a gzip stream").is_err());
        assert!(decode_spz_v3(
            &GzEncoder::new(Vec::new(), Compression::default())
                .finish()
                .unwrap()
        )
        .is_err());
    }
}
