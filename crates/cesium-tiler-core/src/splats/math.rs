//! Coordinate frames, quaternion math, activation functions, and WGS84 geodesy
//! helpers for 3D Gaussian Splatting (`build-splats`).

use std::f32::consts::FRAC_1_SQRT_2;

/// Zero-order spherical harmonics basis constant $Y_0^0 = \frac{1}{2\sqrt{\pi}}$.
pub const SH_C0: f32 = 0.282_094_8_f32;

/// Rotation quaternion `[x, y, z, w]` mapping ECEF `(X, Y, Z)` into glTF Y-up `(X, Z, -Y)`
/// (`-90°` around `+X`, inverse of CesiumJS's automatic `Y_UP_TO_Z_UP` glTF conversion).
pub const Q_ECEF_TO_GLTF_YUP: [f32; 4] = [-FRAC_1_SQRT_2, 0.0, 0.0, FRAC_1_SQRT_2];

/// Input scene up-axis convention when placing an un-georeferenced splat asset
/// with `--origin lon,lat,alt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpAxis {
    /// Standard right-handed Y-up (`X=right, Y=up, Z=back`; Three.js / Nerfstudio / RealityScan).
    #[default]
    Y,
    /// Local ENU Z-up (`X=east, Y=north, Z=up`).
    Z,
    /// OpenCV / COLMAP camera-world Y-down (`X=right, Y=down, Z=forward`).
    NegY,
}

impl UpAxis {
    /// Convert an input position `[x, y, z]` into local meters `(east, north, up)`.
    #[inline]
    pub fn to_enu_vec(self, p: [f64; 3]) -> [f64; 3] {
        match self {
            Self::Y => [p[0], -p[2], p[1]],
            Self::Z => p,
            Self::NegY => [p[0], p[2], -p[1]],
        }
    }

    /// Quaternion `[x, y, z, w]` rotating vectors from the `UpAxis` frame into local ENU.
    #[inline]
    pub fn to_enu_quat(self) -> [f32; 4] {
        match self {
            Self::Y => [FRAC_1_SQRT_2, 0.0, 0.0, FRAC_1_SQRT_2],
            Self::Z => [0.0, 0.0, 0.0, 1.0],
            Self::NegY => [-FRAC_1_SQRT_2, 0.0, 0.0, FRAC_1_SQRT_2],
        }
    }
}

/// Logistic sigmoid converting raw `.ply` logit opacity into linear alpha `[0, 1]`.
#[inline]
pub fn sigmoid(x: f32) -> f32 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// IEC 61966-2-1 sRGB to linear transfer for core glTF `COLOR_0` fallback attributes.
#[inline]
pub fn srgb_to_linear(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Normalize quaternion `[x, y, z, w]` to unit length; defaults to identity if degenerate.
#[inline]
pub fn quat_normalize(q: [f32; 4]) -> [f32; 4] {
    let n2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if n2 > 1e-24 && n2.is_finite() {
        let inv = n2.sqrt().recip();
        [q[0] * inv, q[1] * inv, q[2] * inv, q[3] * inv]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Conjugate (inverse for unit quaternions) of `[x, y, z, w]`.
#[inline]
pub fn quat_conj(q: [f32; 4]) -> [f32; 4] {
    [-q[0], -q[1], -q[2], q[3]]
}

/// Hamilton product `a * b` for quaternions stored in glTF `[x, y, z, w]` order.
#[inline]
pub fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    quat_normalize([
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ])
}

/// Rotate 3D vector `v` by unit quaternion `q` (`[x, y, z, w]`).
#[inline]
pub fn quat_rotate_vec(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let [qx, qy, qz, qw] = q;
    let tx = 2.0 * (qy * v[2] - qz * v[1]);
    let ty = 2.0 * (qz * v[0] - qx * v[2]);
    let tz = 2.0 * (qx * v[1] - qy * v[0]);
    [
        v[0] + qw * tx + (qy * tz - qz * ty),
        v[1] + qw * ty + (qz * tx - qx * tz),
        v[2] + qw * tz + (qx * ty - qy * tx),
    ]
}

/// Convert an orthonormal 3×3 rotation matrix (columns `c0`, `c1`, `c2`) to a unit `[x, y, z, w]` quaternion.
pub fn rot_mat3_to_quat(c0: [f64; 3], c1: [f64; 3], c2: [f64; 3]) -> [f32; 4] {
    let m00 = c0[0];
    let m10 = c0[1];
    let m20 = c0[2];
    let m01 = c1[0];
    let m11 = c1[1];
    let m21 = c1[2];
    let m02 = c2[0];
    let m12 = c2[1];
    let m22 = c2[2];

    let trace = m00 + m11 + m22;
    let (x, y, z, w) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        ((m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s)
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        (0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s)
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        ((m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s)
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        ((m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s)
    };
    quat_normalize([x as f32, y as f32, z as f32, w as f32])
}

/// Compute local `(east, north, up)` unit basis vectors in WGS84 ECEF at `(lon_deg, lat_deg)`.
#[inline]
pub fn enu_to_ecef_basis(lon_deg: f64, lat_deg: f64) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let (sin_lon, cos_lon) = lon_deg.to_radians().sin_cos();
    let (sin_lat, cos_lat) = lat_deg.to_radians().sin_cos();
    let east = [-sin_lon, cos_lon, 0.0];
    let north = [-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat];
    let up = [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat];
    (east, north, up)
}

/// Quaternion `[x, y, z, w]` rotating local ENU vectors into WGS84 ECEF at `(lon_deg, lat_deg)`.
#[inline]
pub fn enu_to_ecef_quat(lon_deg: f64, lat_deg: f64) -> [f32; 4] {
    let (east, north, up) = enu_to_ecef_basis(lon_deg, lat_deg);
    rot_mat3_to_quat(east, north, up)
}

/// Column-major 4×4 Z-up ENU-to-ECEF transform matrix at `(lon_deg, lat_deg, center_ecef)`
/// matching CesiumJS `Transforms.eastNorthUpToFixedFrame`.
///
/// glTF `.glb` payloads store splats in local ENU glTF Y-up `(east, up, -north)`;
/// CesiumJS automatically applies `Y_UP_TO_Z_UP` (`(x, y, z) -> (x, -z, y)`) to restore
/// Z-up ENU `(east, north, up)` before multiplying by this `tile.transform`.
#[inline]
pub fn tile_enu_to_ecef_transform(lon_deg: f64, lat_deg: f64, center_ecef: [f64; 3]) -> [f64; 16] {
    let (east, north, up) = enu_to_ecef_basis(lon_deg, lat_deg);
    [
        east[0],
        east[1],
        east[2],
        0.0,
        north[0],
        north[1],
        north[2],
        0.0,
        up[0],
        up[1],
        up[2],
        0.0,
        center_ecef[0],
        center_ecef[1],
        center_ecef[2],
        1.0,
    ]
}

/// Column-major 4×4 matrix product `a * b`.
#[inline]
pub fn mat4_mul(a: [f64; 16], b: [f64; 16]) -> [f64; 16] {
    let mut out = [0.0_f64; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

/// Exact inverse `[R^T | -R^T * t; 0 1]` of a rigid column-major 4×4 SE(3) matrix
/// (orthonormal 3×3 rotation plus translation), used to compute child-relative 3D Tiles transforms.
#[inline]
pub fn mat4_inverse_rigid(m: [f64; 16]) -> [f64; 16] {
    let (r00, r10, r20) = (m[0], m[1], m[2]);
    let (r01, r11, r21) = (m[4], m[5], m[6]);
    let (r02, r12, r22) = (m[8], m[9], m[10]);
    let (tx, ty, tz) = (m[12], m[13], m[14]);
    let itx = -(r00 * tx + r10 * ty + r20 * tz);
    let ity = -(r01 * tx + r11 * ty + r21 * tz);
    let itz = -(r02 * tx + r12 * ty + r22 * tz);
    [
        r00, r01, r02, 0.0, r10, r11, r12, 0.0, r20, r21, r22, 0.0, itx, ity, itz, 1.0,
    ]
}

/// Quaternion `[x, y, z, w]` rotating WGS84 ECEF directions into a tile's local glTF Y-up `(east, up, -north)` frame.
#[inline]
pub fn ecef_to_tile_yup_quat(lon_deg: f64, lat_deg: f64) -> [f32; 4] {
    let q_yup_to_ecef = quat_mul(enu_to_ecef_quat(lon_deg, lat_deg), UpAxis::Y.to_enu_quat());
    quat_conj(q_yup_to_ecef)
}

/// Convert WGS84 ECEF `[X, Y, Z]` (meters) back to `(lon_deg, lat_deg, alt_m)` via Bowring's formula.
pub fn ecef_to_geodetic(ecef: [f64; 3]) -> (f64, f64, f64) {
    use crate::ellipsoid::{WGS84_A, WGS84_B};
    let (x, y, z) = (ecef[0], ecef[1], ecef[2]);
    let p = (x * x + y * y).sqrt();
    if p < 1e-9 && z.abs() < 1e-9 {
        return (0.0, 0.0, -WGS84_A);
    }
    let e2 = (WGS84_A * WGS84_A - WGS84_B * WGS84_B) / (WGS84_A * WGS84_A);
    let ep2 = (WGS84_A * WGS84_A - WGS84_B * WGS84_B) / (WGS84_B * WGS84_B);
    let theta = (z * WGS84_A).atan2(p * WGS84_B);
    let (st, ct) = theta.sin_cos();
    let lat = (z + ep2 * WGS84_B * st * st * st).atan2(p - e2 * WGS84_A * ct * ct * ct);
    let lon = y.atan2(x);
    let (sl, cl) = lat.sin_cos();
    let n = WGS84_A / (1.0 - e2 * sl * sl).sqrt();
    let alt = if cl.abs() > 1e-6 {
        p / cl - n
    } else {
        z.abs() - WGS84_B
    };
    (lon.to_degrees(), lat.to_degrees(), alt)
}
