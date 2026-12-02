//! WGS84 ellipsoid math, ECEF conversion, oct-encoded normals, bounding spheres,
//! and Cesium horizon occlusion point calculation.

/// WGS84 semi-major axis (equatorial radius) in meters.
pub const WGS84_A: f64 = 6_378_137.0;
/// WGS84 semi-minor axis (polar radius) in meters.
pub const WGS84_B: f64 = 6_356_752.314_245_179;
pub const WGS84_A2: f64 = WGS84_A * WGS84_A;
pub const WGS84_B2: f64 = WGS84_B * WGS84_B;
pub const ONE_OVER_RADII: [f64; 3] = [1.0 / WGS84_A, 1.0 / WGS84_A, 1.0 / WGS84_B];

/// Convert geodetic coordinates (longitude deg, latitude deg, ellipsoidal height m)
/// to WGS84 ECEF Cartesian3 coordinates (meters).
pub fn geodetic_to_ecef(lon_deg: f64, lat_deg: f64, height_m: f64) -> [f64; 3] {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();
    let cos_lat = lat.cos();
    let nx = cos_lat * lon.cos();
    let ny = cos_lat * lon.sin();
    let nz = lat.sin();

    let kx = WGS84_A2 * nx;
    let ky = WGS84_A2 * ny;
    let kz = WGS84_B2 * nz;
    let gamma = (nx * kx + ny * ky + nz * kz).sqrt();

    [
        kx / gamma + height_m * nx,
        ky / gamma + height_m * ny,
        kz / gamma + height_m * nz,
    ]
}

/// Transform a local East-North-Up (ENU) normal at `(lon_deg, lat_deg)` into a unit WGS84 ECEF normal.
pub fn enu_to_ecef_normal(lon_deg: f64, lat_deg: f64, enu: [f64; 3]) -> [f32; 3] {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();
    let (sin_lon, cos_lon) = lon.sin_cos();
    let (sin_lat, cos_lat) = lat.sin_cos();

    let east = [-sin_lon, cos_lon, 0.0];
    let north = [-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat];
    let up = [cos_lat * cos_lon, cos_lat * sin_lon, sin_lat];

    let x = enu[0] * east[0] + enu[1] * north[0] + enu[2] * up[0];
    let y = enu[0] * east[1] + enu[1] * north[1] + enu[2] * up[1];
    let z = enu[0] * east[2] + enu[1] * north[2] + enu[2] * up[2];

    let len = (x * x + y * y + z * z).sqrt();
    if len > 1e-12 {
        [(x / len) as f32, (y / len) as f32, (z / len) as f32]
    } else {
        [up[0] as f32, up[1] as f32, up[2] as f32]
    }
}

/// Oct-encode a unit 3D vector into 2 bytes matching Cesium `AttributeCompression.octEncode`.
pub fn oct_encode_normal(n: [f32; 3]) -> [u8; 2] {
    let l1 = n[0].abs() + n[1].abs() + n[2].abs();
    let (mut x, mut y) = if l1 > 1e-12 {
        (n[0] / l1, n[1] / l1)
    } else {
        (0.0, 0.0)
    };
    if n[2] < 0.0 {
        let ox = x;
        let oy = y;
        x = (1.0 - oy.abs()) * if ox >= 0.0 { 1.0 } else { -1.0 };
        y = (1.0 - ox.abs()) * if oy >= 0.0 { 1.0 } else { -1.0 };
    }
    let bx = ((x.clamp(-1.0, 1.0) * 0.5 + 0.5) * 255.0).round() as u8;
    let by = ((y.clamp(-1.0, 1.0) * 0.5 + 0.5) * 255.0).round() as u8;
    [bx, by]
}

/// Decode a 2-byte Cesium oct-encoded normal back to a unit 3D vector.
pub fn oct_decode_normal(oct: [u8; 2]) -> [f32; 3] {
    let mut x = (oct[0] as f32 / 255.0) * 2.0 - 1.0;
    let mut y = (oct[1] as f32 / 255.0) * 2.0 - 1.0;
    let z = 1.0 - x.abs() - y.abs();
    if z < 0.0 {
        let ox = x;
        let oy = y;
        x = (1.0 - oy.abs()) * if ox >= 0.0 { 1.0 } else { -1.0 };
        y = (1.0 - ox.abs()) * if oy >= 0.0 { 1.0 } else { -1.0 };
    }
    let len = (x * x + y * y + z * z).sqrt();
    if len > 1e-12 {
        [x / len, y / len, z / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

/// Compute a tight enclosing bounding sphere `(center, radius)` in ECEF meters.
pub fn compute_bounding_sphere(points: &[[f64; 3]]) -> ([f64; 3], f64) {
    if points.is_empty() {
        return ([0.0; 3], 0.0);
    }
    let mut min_p = [f64::INFINITY; 3];
    let mut max_p = [f64::NEG_INFINITY; 3];
    for p in points {
        for k in 0..3 {
            if p[k] < min_p[k] {
                min_p[k] = p[k];
            }
            if p[k] > max_p[k] {
                max_p[k] = p[k];
            }
        }
    }
    let center = [
        0.5 * (min_p[0] + max_p[0]),
        0.5 * (min_p[1] + max_p[1]),
        0.5 * (min_p[2] + max_p[2]),
    ];
    let mut max_r2 = 0.0_f64;
    for p in points {
        let dx = p[0] - center[0];
        let dy = p[1] - center[1];
        let dz = p[2] - center[2];
        let r2 = dx * dx + dy * dy + dz * dz;
        if r2 > max_r2 {
            max_r2 = r2;
        }
    }
    (center, max_r2.sqrt())
}

/// Compute Cesium's Horizon Occlusion Point in ellipsoid-scaled ECEF coordinates.
///
/// Follows Cesium `EllipsoidalOccluder.computeHorizonCullingPoint`.
/// Never returns `[0, 0, 0]` (center of Earth), which would cause CesiumJS 3D mode to
/// permanently horizon-cull root tiles (`z = 0`, `z = 1`). When a tile spans >= 90° across
/// the globe (`denom <= 1e-4`), clamps the culling point far above the tile center (`1e4 * dir`)
/// so the entire visible hemisphere remains unculled.
pub fn compute_horizon_occlusion_point(points: &[[f64; 3]], tile_center: [f64; 3]) -> [f64; 3] {
    const MAX_UNCULLED_MAG: f64 = 1.0e4;

    let mut dir = [
        tile_center[0] * ONE_OVER_RADII[0],
        tile_center[1] * ONE_OVER_RADII[1],
        tile_center[2] * ONE_OVER_RADII[2],
    ];
    let dir_len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
    if dir_len < 1e-12 {
        return [MAX_UNCULLED_MAG, 0.0, 0.0];
    }
    dir[0] /= dir_len;
    dir[1] /= dir_len;
    dir[2] /= dir_len;

    let mut max_magnitude = 1.0_f64;

    for p in points {
        let q = [
            p[0] * ONE_OVER_RADII[0],
            p[1] * ONE_OVER_RADII[1],
            p[2] * ONE_OVER_RADII[2],
        ];
        let mag_sq = q[0] * q[0] + q[1] * q[1] + q[2] * q[2];
        let mag = mag_sq.sqrt();
        if mag < 1e-12 {
            continue;
        }
        let u = [q[0] / mag, q[1] / mag, q[2] / mag];

        let clamped_mag_sq = mag_sq.max(1.0);
        let clamped_mag = clamped_mag_sq.sqrt();
        let cos_alpha = (u[0] * dir[0] + u[1] * dir[1] + u[2] * dir[2]).clamp(-1.0, 1.0);
        let sin_alpha = (1.0 - cos_alpha * cos_alpha).max(0.0).sqrt();
        let cos_beta = (1.0 / clamped_mag).clamp(-1.0, 1.0);
        let sin_beta = (clamped_mag_sq - 1.0).max(0.0).sqrt() * cos_beta;
        let denom = cos_alpha * cos_beta - sin_alpha * sin_beta;
        let magnitude = if denom <= 1e-4 {
            // Tile spans past 90° (e.g. z=0 hemisphere or z=1 quadrant): place occlusion point
            // far along tile normal so CesiumJS 3D mode never falsely culls the root tile!
            MAX_UNCULLED_MAG
        } else {
            (1.0 / denom).min(MAX_UNCULLED_MAG)
        };

        if magnitude > max_magnitude {
            max_magnitude = magnitude;
        }
    }

    if !max_magnitude.is_finite() || max_magnitude < 1.0 {
        max_magnitude = MAX_UNCULLED_MAG;
    }

    [
        dir[0] * max_magnitude,
        dir[1] * max_magnitude,
        dir[2] * max_magnitude,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oct_encode_decode_roundtrip() {
        let samples = [
            [1.0_f32, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
            [0.57735, 0.57735, 0.57735],
            [-0.4, 0.6, -0.69282],
        ];
        for n in samples {
            let oct = oct_encode_normal(n);
            let dec = oct_decode_normal(oct);
            let dot = n[0] * dec[0] + n[1] * dec[1] + n[2] * dec[2];
            assert!(
                dot > 0.999,
                "oct roundtrip error for {n:?} -> {dec:?} (dot={dot})"
            );
        }
    }

    #[test]
    fn ecef_equator_and_pole() {
        let eq = geodetic_to_ecef(0.0, 0.0, 0.0);
        assert!((eq[0] - WGS84_A).abs() < 1e-3);
        assert!(eq[1].abs() < 1e-6);
        assert!(eq[2].abs() < 1e-6);

        let pole = geodetic_to_ecef(0.0, 90.0, 100.0);
        assert!(pole[0].abs() < 1e-6);
        assert!((pole[2] - (WGS84_B + 100.0)).abs() < 1e-3);
    }

    #[test]
    fn hemisphere_root_tile_hop_is_visible_in_cesium_3d() {
        // Exact CesiumJS EllipsoidalOccluder.isScaledSpacePointVisible formula
        let is_visible = |hop: [f64; 3], cam_lon: f64, cam_lat: f64, cam_alt: f64| -> bool {
            let cam_ecef = geodetic_to_ecef(cam_lon, cam_lat, cam_alt);
            let cam = [
                cam_ecef[0] * ONE_OVER_RADII[0],
                cam_ecef[1] * ONE_OVER_RADII[1],
                cam_ecef[2] * ONE_OVER_RADII[2],
            ];
            let cam_sq = cam[0] * cam[0] + cam[1] * cam[1] + cam[2] * cam[2];
            let vh_sq = cam_sq - 1.0;
            let vt = [hop[0] - cam[0], hop[1] - cam[1], hop[2] - cam[2]];
            let vt_dot_vc = -(vt[0] * cam[0] + vt[1] * cam[1] + vt[2] * cam[2]);
            let vt_sq = vt[0] * vt[0] + vt[1] * vt[1] + vt[2] * vt[2];
            let occluded = vt_dot_vc > vh_sq && (vt_dot_vc * vt_dot_vc) / vt_sq > vh_sq;
            !occluded
        };

        // Eastern hemisphere root tile 0/1/0: lon in [0, 180], lat in [-90, 90]
        let mut pts = Vec::new();
        for j in 0..=8 {
            let lat = -90.0 + j as f64 * 22.5;
            for i in 0..=8 {
                let lon = i as f64 * 22.5;
                pts.push(geodetic_to_ecef(lon, lat, 0.0));
            }
        }
        let center = geodetic_to_ecef(90.0, 0.0, 0.0);
        let hop = compute_horizon_occlusion_point(&pts, center);
        let mag = (hop[0] * hop[0] + hop[1] * hop[1] + hop[2] * hop[2]).sqrt();
        assert!(
            mag >= 1.0,
            "HOP must never collapse to Earth center [0,0,0], got {hop:?}"
        );
        // Must be visible from France (Alps), Paris, Réunion, and orbital altitude!
        assert!(
            is_visible(hop, 6.3, 44.8, 10_000.0),
            "0/1/0 culled over Alps!"
        );
        assert!(
            is_visible(hop, 2.35, 48.85, 500_000.0),
            "0/1/0 culled over Paris!"
        );
        assert!(
            is_visible(hop, 55.5, -21.1, 20_000.0),
            "0/1/0 culled over Réunion!"
        );

        // Quadrant tile 1/2/1 at h = -10 m (sub-ellipsoid): must still be visible from low corner!
        let mut pts_q = Vec::new();
        for j in 0..=8 {
            let lat = j as f64 * 11.25;
            for i in 0..=8 {
                let lon = i as f64 * 11.25;
                pts_q.push(geodetic_to_ecef(lon, lat, -10.0));
            }
        }
        let hop_q = compute_horizon_occlusion_point(&pts_q, geodetic_to_ecef(45.0, 45.0, -10.0));
        let mag_q = (hop_q[0] * hop_q[0] + hop_q[1] * hop_q[1] + hop_q[2] * hop_q[2]).sqrt();
        assert!(mag_q >= 1.99, "1/2/1 HOP magnitude too small: {mag_q}");
        assert!(
            is_visible(hop_q, 0.5, 0.5, 500.0),
            "1/2/1 culled at low corner!"
        );
        assert!(
            is_visible(hop_q, 2.35, 48.85, 500.0),
            "1/2/1 culled over Paris!"
        );
    }
}
