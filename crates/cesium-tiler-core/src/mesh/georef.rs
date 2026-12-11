//! Georeferencing helpers for the `build-mesh` pipeline (`--origin lon,lat,alt` /
//! `--source-srs`), transforming `ObjMesh` vertices from a local/projected frame
//! into WGS84 ECEF meters, mirroring `crate::splats::georef`.
//!
//! ## Beginner's mental model
//!
//! A photogrammetric mesh is often authored in a local metric frame (metres
//! east/north/up around a studio origin) or in a projected CRS such as
//! `EPSG:2154`. CesiumJS requires every vertex of a georeferenced tileset to
//! live in **ECEF** (Earth-Centred, Earth-Fixed) meters. This module performs
//! that conversion in place on an [`ObjMesh`] and reports whether any transform
//! was applied so the caller can emit a `region` bounding volume.

use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::VerticalDatumMode;
use crate::geoid::GeoidModel;
use crate::mesh::types::ObjMesh;
use crate::splats::georef::build_srs_transform;
use crate::splats::math::{ecef_to_geodetic, enu_to_ecef_basis, UpAxis};
use anyhow::{Context, Result};
use gdal_sys as sys;
use std::path::Path;

/// Transform `mesh` vertices in place into WGS84 ECEF meters when `origin` or
/// `source_srs` is provided. Returns `true` when a transform was applied.
pub fn georeference_mesh(
    mesh: &mut ObjMesh,
    origin: Option<[f64; 3]>,
    up_axis: UpAxis,
    source_srs: Option<&str>,
    vertical_datum: VerticalDatumMode,
    geoid_grid: Option<&Path>,
    vertical_shift: f64,
) -> Result<bool> {
    let georeferenced = origin.is_some() || source_srs.is_some();
    if !georeferenced {
        return Ok(false);
    }

    let geoid = if vertical_datum == VerticalDatumMode::Wgs84 || geoid_grid.is_some() {
        Some(GeoidModel::load(geoid_grid).context("load geoid grid")?)
    } else {
        None
    };

    if let Some([lon, lat, alt]) = origin {
        let undul = geoid.as_ref().map_or(0.0, |g| g.undulation_m(lon, lat));
        let origin_ecef = geodetic_to_ecef(lon, lat, alt + undul + vertical_shift);
        let (east, north, up) = enu_to_ecef_basis(lon, lat);
        for v in &mut mesh.vertices {
            let p = [v.x as f64, v.y as f64, v.z as f64];
            let [e, n, u] = up_axis.to_enu_vec(p);
            let ecef = [
                origin_ecef[0] + e * east[0] + n * north[0] + u * up[0],
                origin_ecef[1] + e * east[1] + n * north[1] + u * up[1],
                origin_ecef[2] + e * east[2] + n * north[2] + u * up[2],
            ];
            v.x = ecef[0] as f32;
            v.y = ecef[1] as f32;
            v.z = ecef[2] as f32;
        }
    } else if let Some(srs) = source_srs {
        let ct = build_srs_transform(Some(srs)).context("build source SRS transform")?;
        let n = mesh.vertices.len();
        let mut xs: Vec<f64> = mesh.vertices.iter().map(|v| v.x as f64).collect();
        let mut ys: Vec<f64> = mesh.vertices.iter().map(|v| v.y as f64).collect();
        let mut zs: Vec<f64> = mesh.vertices.iter().map(|v| v.z as f64).collect();
        if !ct.is_null() {
            unsafe {
                sys::OCTTransform(
                    ct,
                    n as i32,
                    xs.as_mut_ptr(),
                    ys.as_mut_ptr(),
                    zs.as_mut_ptr(),
                );
            }
        }
        let mut unduls = vec![0.0f64; n];
        if let Some(g) = geoid.as_ref() {
            g.undulation_batch(&xs, &ys, &mut unduls);
        }
        for (i, v) in mesh.vertices.iter_mut().enumerate() {
            let lon = xs[i];
            let lat = ys[i];
            if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                continue;
            }
            let alt = zs[i] + unduls[i] + vertical_shift;
            let ecef = geodetic_to_ecef(lon, lat, alt);
            v.x = ecef[0] as f32;
            v.y = ecef[1] as f32;
            v.z = ecef[2] as f32;
        }
        if !ct.is_null() {
            unsafe { sys::OCTDestroyCoordinateTransformation(ct) };
        }
    }

    Ok(true)
}

/// Compute a `region` bounding volume `[west, south, east, north, minAlt, maxAlt]`
/// (radians + meters) covering the vertices referenced by `node`'s triangles.
pub fn node_region_bounds(mesh: &ObjMesh, tri_indices: &[usize]) -> Option<[f64; 6]> {
    let mut min_lon = 180.0f64;
    let mut max_lon = -180.0f64;
    let mut min_lat = 90.0f64;
    let mut max_lat = -90.0f64;
    let mut min_alt = f64::INFINITY;
    let mut max_alt = f64::NEG_INFINITY;
    let mut any = false;
    for &ti in tri_indices {
        if ti >= mesh.triangles.len() {
            continue;
        }
        let tri = mesh.triangles[ti];
        for &vi in &tri.v {
            if vi < 0 || vi as usize >= mesh.vertices.len() {
                continue;
            }
            let v = &mesh.vertices[vi as usize];
            let (lon, lat, alt) = ecef_to_geodetic([v.x as f64, v.y as f64, v.z as f64]);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_alt = min_alt.min(alt);
            max_alt = max_alt.max(alt);
            any = true;
        }
    }
    if !any {
        return None;
    }
    Some([
        min_lon.to_radians(),
        min_lat.to_radians(),
        max_lon.to_radians(),
        max_lat.to_radians(),
        min_alt,
        max_alt,
    ])
}
