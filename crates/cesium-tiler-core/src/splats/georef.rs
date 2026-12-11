//! Georeferencing mapper transforming local or projected splat coordinates and
//! quaternions into WGS84 ECEF positions and ECEF orientation quaternions.
//!
//! Supports two pipelines selected via [`SplatConfig`]:
//! - **`--origin lon,lat,alt` (`GeoMapper::Origin`)**: treats input vectors as metric
//!   studio coordinates aligned with [`UpAxis`], placing them onto the tangent ENU
//!   plane at the WGS84 origin (including optional [`GeoidModel`] undulation).
//! - **`--source-srs` / `EPSG:4326` (`GeoMapper::GeodeticOrSrs`)**: batch-reprojects
//!   coordinates via GDAL/PROJ and computes local ECEF transforms per splat.

use super::glb::SplatTileRecord;
use super::io::RawSplat;
use super::math::{
    ecef_to_geodetic, enu_to_ecef_basis, enu_to_ecef_quat, quat_mul, quat_normalize,
};
use super::{SplatConfig, UpAxis};
use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::{ensure_gdal_registered, VerticalDatumMode};
use crate::geoid::GeoidModel;
use anyhow::{bail, Result};
use gdal_sys as sys;
use std::ffi::CString;
use std::sync::Arc;

/// Compute visual importance score `opacity * cbrt(sx * sy * sz)` used to rank splats
/// when capping tile budgets or weighting voxel clusters.
#[inline]
pub(super) fn splat_importance(scale: [f32; 3], opacity: f32) -> f32 {
    let avg_r = (scale[0] * scale[1] * scale[2]).max(1e-18).cbrt();
    opacity * avg_r
}

/// Stateful coordinate & orientation transformer mapping [`RawSplat`] batches to WGS84 ECEF.
pub(super) enum GeoMapper {
    /// Local studio frame placed tangent to the WGS84 ellipsoid at `origin`.
    Origin {
        /// World-space ECEF coordinates of the local scene origin `(lon, lat, alt)`.
        origin_ecef: [f64; 3],
        /// Unit East vector in ECEF at the origin.
        east: [f64; 3],
        /// Unit North vector in ECEF at the origin.
        north: [f64; 3],
        /// Unit Up vector in ECEF at the origin.
        up: [f64; 3],
        /// Studio up-axis convention (`Y`, `Z`, or `NegY`).
        up_axis: UpAxis,
        /// Precomputed rotation quaternion mapping source-frame orientations directly to ECEF.
        q_to_ecef: [f32; 4],
    },
    /// Georeferenced input coordinates in `--source-srs` (reprojected via `ct`) or raw WGS84 degrees.
    GeodeticOrSrs {
        /// Optional GDAL `OGRCoordinateTransformationH` converting `source_srs` -> `EPSG:4326`.
        ct: sys::OGRCoordinateTransformationH,
        /// Optional geoid grid applying orthometric -> ellipsoidal height conversion.
        geoid: Option<Arc<GeoidModel>>,
        /// Constant vertical offset in meters added after geoid undulation.
        vertical_shift: f64,
        /// Rotation mapping source-axis quaternions into the local ENU tangent frame.
        q_axis: [f32; 4],
    },
}

unsafe impl Send for GeoMapper {}
unsafe impl Sync for GeoMapper {}

impl Drop for GeoMapper {
    fn drop(&mut self) {
        if let Self::GeodeticOrSrs { ct, .. } = self {
            if !ct.is_null() {
                unsafe { sys::OCTDestroyCoordinateTransformation(*ct) };
            }
        }
    }
}

impl GeoMapper {
    /// Initialize the [`GeoMapper`] according to `cfg.origin`, `cfg.source_srs`, and geoid settings.
    pub(super) fn build(cfg: &SplatConfig) -> Result<Self> {
        let geoid = if cfg.vertical_datum == VerticalDatumMode::Wgs84 || cfg.geoid_grid.is_some() {
            Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
        } else {
            None
        };

        if let Some([lon, lat, alt]) = cfg.origin {
            let undul = geoid.as_ref().map_or(0.0, |g| g.undulation_m(lon, lat));
            let origin_ecef = geodetic_to_ecef(lon, lat, alt + undul + cfg.vertical_shift);
            let (east, north, up) = enu_to_ecef_basis(lon, lat);
            let q_enu_ecef = enu_to_ecef_quat(lon, lat);
            let q_to_ecef = quat_mul(q_enu_ecef, cfg.up_axis.to_enu_quat());
            return Ok(Self::Origin {
                origin_ecef,
                east,
                north,
                up,
                up_axis: cfg.up_axis,
                q_to_ecef,
            });
        }

        let ct = build_srs_transform(cfg.source_srs.as_deref())?;
        Ok(Self::GeodeticOrSrs {
            ct,
            geoid,
            vertical_shift: cfg.vertical_shift,
            q_axis: cfg.up_axis.to_enu_quat(),
        })
    }

    /// Filter raw splats by `min_opacity` and transform each into `(lon, lat, alt, SplatTileRecord)`.
    pub(super) fn transform_batch(
        &self,
        raw: &[RawSplat],
        min_opacity: f32,
        min_importance: f32,
        out: &mut Vec<(f64, f64, f64, SplatTileRecord)>,
    ) {
        out.clear();
        out.reserve(raw.len());
        match self {
            Self::Origin {
                origin_ecef,
                east,
                north,
                up,
                up_axis,
                q_to_ecef,
            } => {
                for s in raw {
                    if s.opacity < min_opacity {
                        continue;
                    }
                    let imp = splat_importance(s.scale, s.opacity);
                    if imp < min_importance {
                        continue;
                    }
                    let [e, n, u] = up_axis.to_enu_vec(s.pos);
                    let ecef = [
                        origin_ecef[0] + e * east[0] + n * north[0] + u * up[0],
                        origin_ecef[1] + e * east[1] + n * north[1] + u * up[1],
                        origin_ecef[2] + e * east[2] + n * north[2] + u * up[2],
                    ];
                    let (lon, lat, alt) = ecef_to_geodetic(ecef);
                    out.push((
                        lon,
                        lat,
                        alt,
                        SplatTileRecord {
                            ecef,
                            alt,
                            scale: s.scale,
                            rot_ecef: quat_mul(*q_to_ecef, s.rot),
                            opacity: s.opacity,
                            sh_dc: s.sh_dc,
                            sh_rest: s.sh_rest.clone(),
                            importance: imp,
                        },
                    ));
                }
            }
            Self::GeodeticOrSrs {
                ct,
                geoid,
                vertical_shift,
                q_axis,
            } => {
                let mut xs: Vec<f64> = raw.iter().map(|s| s.pos[0]).collect();
                let mut ys: Vec<f64> = raw.iter().map(|s| s.pos[1]).collect();
                let mut zs: Vec<f64> = raw.iter().map(|s| s.pos[2]).collect();
                if !ct.is_null() {
                    unsafe {
                        sys::OCTTransform(
                            *ct,
                            raw.len() as i32,
                            xs.as_mut_ptr(),
                            ys.as_mut_ptr(),
                            zs.as_mut_ptr(),
                        );
                    }
                }
                // Batch geoid lookup for the whole raw batch.
                let mut unduls = vec![0.0f64; raw.len()];
                if let Some(g) = geoid.as_ref() {
                    g.undulation_batch(&xs, &ys, &mut unduls);
                }
                for (i, s) in raw.iter().enumerate() {
                    if s.opacity < min_opacity {
                        continue;
                    }
                    let imp = splat_importance(s.scale, s.opacity);
                    if imp < min_importance {
                        continue;
                    }
                    let (lon, lat) = (xs[i], ys[i]);
                    if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                        continue;
                    }
                    let undul = unduls[i];
                    let alt = zs[i] + undul + *vertical_shift;
                    let ecef = geodetic_to_ecef(lon, lat, alt);
                    let q_enu_ecef = enu_to_ecef_quat(lon, lat);
                    let rot_ecef = quat_normalize(quat_mul(q_enu_ecef, quat_mul(*q_axis, s.rot)));
                    out.push((
                        lon,
                        lat,
                        alt,
                        SplatTileRecord {
                            ecef,
                            alt,
                            scale: s.scale,
                            rot_ecef,
                            opacity: s.opacity,
                            sh_dc: s.sh_dc,
                            sh_rest: s.sh_rest.clone(),
                            importance: imp,
                        },
                    ));
                }
            }
        }
    }
}

/// Construct a GDAL/OSR coordinate transformation from `source_srs` into traditional GIS-order `EPSG:4326`.
pub fn build_srs_transform(source_srs: Option<&str>) -> Result<sys::OGRCoordinateTransformationH> {
    let Some(srs) = source_srs else {
        return Ok(std::ptr::null_mut());
    };
    ensure_gdal_registered();
    let c_srs = CString::new(srs)?;
    unsafe {
        let src = sys::OSRNewSpatialReference(std::ptr::null());
        if sys::OSRSetFromUserInput(src, c_srs.as_ptr()) != 0 {
            sys::OSRDestroySpatialReference(src);
            bail!("Invalid source CRS '{}' for build-splats", srs);
        }
        sys::OSRSetAxisMappingStrategy(
            src,
            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
        );
        let dst = sys::OSRNewSpatialReference(std::ptr::null());
        sys::OSRImportFromEPSG(dst, 4326);
        sys::OSRSetAxisMappingStrategy(
            dst,
            sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
        );
        let ct = if sys::OSRIsSame(src, dst) != 0 {
            std::ptr::null_mut()
        } else {
            sys::OCTNewCoordinateTransformation(src, dst)
        };
        sys::OSRDestroySpatialReference(src);
        sys::OSRDestroySpatialReference(dst);
        Ok(ct)
    }
}
