//! Hierarchical 3D voxel LOD aggregation (`--refine replace`) and OGC 3D Tiles 1.1
//! `tileset.json` tree construction (`build-splats`).
//!
//! Responsibilities:
//! - Clusters dense child Gaussians into coarse parent Gaussians weighted by visual
//!   importance (`opacity * cbrt(volume)`), preserving semi-transparent silhouette fill.
//! - Serializes hierarchical `REPLACE` quadtrees or additive `ADD` node arrays with
//!   ENU-aligned tile transforms (`tile_enu_to_ecef_transform`).

use super::georef::splat_importance;
use super::glb::SplatTileRecord;
use super::math::{mat4_inverse_rigid, mat4_mul, tile_enu_to_ecef_transform};
use super::{Pass1Bounds, SplatRefineMode};
use crate::ellipsoid::geodetic_to_ecef;
use crate::tiling::{GeoBounds, TileCoord};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Serializable OGC 3D Tiles 1.1 node inside `tileset.json`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SplatTileNode {
    /// Tight WGS84 region `[west, south, east, north, minHeight, maxHeight]`.
    pub(super) bounding_volume: SplatRegion,
    /// Screen-space simplification threshold in meters (`0.0` on leaves).
    pub(super) geometric_error: f64,
    /// Refinement strategy (`Some("REPLACE")` or `Some("ADD")`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) refine: Option<&'static str>,
    /// Local ENU-aligned glTF Y-up to WGS84 ECEF 4×4 column-major transform matrix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transform: Option<[f64; 16]>,
    /// Optional content payload reference (`"{z}/{x}/{y}.glb"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<SplatContent>,
    /// Child tile nodes sorted deterministically by `TileCoord`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) children: Vec<SplatTileNode>,
}

/// 3D Tiles `boundingVolume.region` wrapper (`[west, south, east, north, minZ, maxZ]` in radians/meters).
#[derive(Serialize)]
pub(super) struct SplatRegion {
    /// Array `[w_rad, s_rad, e_rad, n_rad, min_m, max_m]`.
    pub(super) region: [f64; 6],
}

/// 3D Tiles `content.uri` wrapper pointing to one `.glb` tile.
#[derive(Serialize)]
pub(super) struct SplatContent {
    /// Relative tile URI (`"{z}/{x}/{y}.glb"`).
    pub(super) uri: String,
}

/// Spatial metadata retained per encoded tile to assemble `tileset.json` after Pass 2.
#[derive(Clone)]
pub(super) struct EncodedMeta {
    /// Center longitude of the tile bounding box in degrees.
    pub(super) center_lon: f64,
    /// Center latitude of the tile bounding box in degrees.
    pub(super) center_lat: f64,
    /// Center WGS84 ECEF coordinates `(X, Y, Z)` of the tile origin.
    pub(super) center: [f64; 3],
    /// Diagonal ECEF span of the tile's Gaussians in meters (drives parent `geometricError`).
    pub(super) diag_m: f64,
    /// Minimum WGS84 height across splats in this tile (meters).
    pub(super) min_alt: f64,
    /// Maximum WGS84 height across splats in this tile (meters).
    pub(super) max_alt: f64,
    /// Relative URI written to `content.uri`.
    pub(super) rel_uri: String,
    /// Direct child tile coordinates (`z + 1`) used when assembling a `REPLACE` subtree.
    pub(super) children_coords: Vec<TileCoord>,
}

/// Convert [`GeoBounds`] + vertical bounds into a 3D Tiles `region` array `[w, s, e, n, minZ, maxZ]`.
#[inline]
pub(super) fn bounds_to_region(b: &GeoBounds, min_z: f64, max_z: f64) -> [f64; 6] {
    [
        b.west.to_radians(),
        b.south.to_radians(),
        b.east.to_radians(),
        b.north.to_radians(),
        min_z,
        max_z,
    ]
}

/// Merge clustered Gaussians into at most `target_cap` representative Gaussians via
/// adaptive 3D voxel clustering weighted by visual importance (`opacity * cbrt(volume)`).
pub(super) fn voxel_cluster_splats(
    splats: Vec<SplatTileRecord>,
    target_cap: usize,
) -> Vec<SplatTileRecord> {
    if splats.len() <= target_cap {
        return splats;
    }

    let mut min_p = [f64::INFINITY; 3];
    let mut max_p = [f64::NEG_INFINITY; 3];
    for s in &splats {
        for k in 0..3 {
            min_p[k] = min_p[k].min(s.ecef[k]);
            max_p[k] = max_p[k].max(s.ecef[k]);
        }
    }
    let span = (max_p[0] - min_p[0])
        .max(max_p[1] - min_p[1])
        .max(max_p[2] - min_p[2])
        .max(1e-3);

    let base_res = ((target_cap as f64).cbrt() * 1.45).max(4.0);
    let mut best_merged: Option<Vec<SplatTileRecord>> = None;
    // Reuse one HashMap across the three voxel resolutions instead of reallocating each pass.
    let mut buckets: HashMap<(i32, i32, i32), Vec<usize>> =
        HashMap::with_capacity(target_cap.min(splats.len()));

    for factor in [1.2, 0.9, 0.65] {
        let cell = span / (base_res * factor);
        let inv_cell = 1.0 / cell.max(1e-4);
        buckets.clear();
        for (idx, s) in splats.iter().enumerate() {
            let gx = ((s.ecef[0] - min_p[0]) * inv_cell).floor() as i32;
            let gy = ((s.ecef[1] - min_p[1]) * inv_cell).floor() as i32;
            let gz = ((s.ecef[2] - min_p[2]) * inv_cell).floor() as i32;
            buckets.entry((gx, gy, gz)).or_default().push(idx);
        }

        let sh_rest_len = splats.first().map_or(0, |s| s.sh_rest.len());
        let mut merged = Vec::with_capacity(buckets.len());
        for idxs in buckets.values() {
            merged.push(merge_cluster_bucket(&splats, idxs, sh_rest_len));
        }

        let count = merged.len();
        best_merged = Some(merged);
        if count <= target_cap {
            break;
        }
    }

    let mut out = best_merged.unwrap_or(splats);
    if out.len() > target_cap {
        out.select_nth_unstable_by(target_cap, |a, b| b.importance.total_cmp(&a.importance));
        out.truncate(target_cap);
        out.sort_by(|a, b| b.importance.total_cmp(&a.importance));
    }
    out
}

/// Merge one non-empty voxel bucket of Gaussian indices into a single representative splat.
fn merge_cluster_bucket(
    splats: &[SplatTileRecord],
    idxs: &[usize],
    sh_rest_len: usize,
) -> SplatTileRecord {
    if idxs.len() == 1 {
        return splats[idxs[0]].clone();
    }

    let mut w_sum = 0.0f64;
    let mut mean_p = [0.0f64; 3];
    let mut mean_alt = 0.0f64;
    let mut mean_dc = [0.0f64; 3];
    let mut mean_rest = vec![[0.0f64; 3]; sh_rest_len];
    let mut mean_scale = [0.0f64; 3];
    let mut trans = 1.0f64;
    let mut best_idx = idxs[0];
    let mut best_imp = -1.0f32;

    for &i in idxs {
        let s = &splats[i];
        if s.importance > best_imp {
            best_imp = s.importance;
            best_idx = i;
        }
        let w = (s.importance as f64).max(1e-7);
        w_sum += w;
        for k in 0..3 {
            mean_p[k] += s.ecef[k] * w;
            mean_dc[k] += s.sh_dc[k] as f64 * w;
            mean_scale[k] += s.scale[k] as f64 * w;
        }
        mean_alt += s.alt * w;
        for (r_idx, acc) in mean_rest.iter_mut().enumerate() {
            let t = s.sh_rest.get(r_idx).copied().unwrap_or([0.0; 3]);
            for k in 0..3 {
                acc[k] += t[k] as f64 * w;
            }
        }
        trans *= (1.0 - s.opacity as f64).clamp(0.001, 1.0);
    }

    let inv_w = 1.0 / w_sum.max(1e-12);
    for k in 0..3 {
        mean_p[k] *= inv_w;
        mean_scale[k] *= inv_w;
    }
    let mean_alt = mean_alt * inv_w;
    let mut var_p = 0.0f64;
    for &i in idxs {
        let s = &splats[i];
        let w = (s.importance as f64).max(1e-7) * inv_w;
        let dx = s.ecef[0] - mean_p[0];
        let dy = s.ecef[1] - mean_p[1];
        let dz = s.ecef[2] - mean_p[2];
        var_p += w * (dx * dx + dy * dy + dz * dz);
    }
    // Bridge voxel spacing gaps while preserving silhouette tightness.
    let spread_r = (var_p / 3.0).sqrt();
    let scale = [
        (mean_scale[0] * mean_scale[0] + spread_r * spread_r)
            .sqrt()
            .clamp(1e-5, 1e4) as f32,
        (mean_scale[1] * mean_scale[1] + spread_r * spread_r)
            .sqrt()
            .clamp(1e-5, 1e4) as f32,
        (mean_scale[2] * mean_scale[2] + spread_r * spread_r)
            .sqrt()
            .clamp(1e-5, 1e4) as f32,
    ];
    let opacity = (1.0 - trans).clamp(0.01, 0.999) as f32;
    let sh_dc = [
        (mean_dc[0] * inv_w) as f32,
        (mean_dc[1] * inv_w) as f32,
        (mean_dc[2] * inv_w) as f32,
    ];
    let sh_rest = mean_rest
        .into_iter()
        .map(|c| {
            [
                (c[0] * inv_w) as f32,
                (c[1] * inv_w) as f32,
                (c[2] * inv_w) as f32,
            ]
        })
        .collect();
    SplatTileRecord {
        ecef: mean_p,
        alt: mean_alt,
        scale,
        rot_ecef: splats[best_idx].rot_ecef,
        opacity,
        sh_dc,
        sh_rest,
        importance: splat_importance(scale, opacity),
    }
}

/// Recursively construct a `REPLACE` subtree rooted at `coord` from `meta_map`,
/// encoding descendant transforms relative to their parent (`inv(T_parent) * T_child`)
/// so CesiumJS's inherited transform matrix chain stays exact at WGS84 ECEF scale.
fn build_replace_node(
    coord: TileCoord,
    meta_map: &BTreeMap<TileCoord, EncodedMeta>,
    leaf_z: u8,
    parent_world_inv: Option<[f64; 16]>,
) -> Option<SplatTileNode> {
    let m = meta_map.get(&coord)?;
    let world = tile_enu_to_ecef_transform(m.center_lon, m.center_lat, m.center);
    let local = match parent_world_inv {
        Some(pinv) => mat4_mul(pinv, world),
        None => world,
    };
    let world_inv = mat4_inverse_rigid(world);
    let b = coord.bounds();
    let children: Vec<SplatTileNode> = m
        .children_coords
        .iter()
        .filter_map(|&cc| build_replace_node(cc, meta_map, leaf_z, Some(world_inv)))
        .collect();
    let geom_err = if coord.z >= leaf_z || children.is_empty() {
        0.0
    } else {
        (m.diag_m / 16.0).max(1.0)
    };
    Some(SplatTileNode {
        bounding_volume: SplatRegion {
            region: bounds_to_region(&b, m.min_alt - 1.0, m.max_alt + 1.0),
        },
        geometric_error: geom_err,
        refine: Some("REPLACE"),
        transform: Some(local),
        content: Some(SplatContent {
            uri: m.rel_uri.clone(),
        }),
        children,
    })
}

/// Build the full OGC 3D Tiles 1.1 `tileset.json` value for `Replace` or `Add` refinement.
pub(super) fn assemble_tileset_json(
    refine: SplatRefineMode,
    bounds: &Pass1Bounds,
    min_z: u8,
    leaf_z: u8,
    replace_meta: &BTreeMap<TileCoord, EncodedMeta>,
    add_nodes: Vec<SplatTileNode>,
) -> serde_json::Value {
    let gb = bounds.gb;
    let g_min_z = bounds.min_z;
    let g_max_z = bounds.max_z;
    let root_p0 = geodetic_to_ecef(gb[0], gb[1], g_min_z);
    let root_p1 = geodetic_to_ecef(gb[2], gb[3], g_max_z);
    let rdx = root_p1[0] - root_p0[0];
    let rdy = root_p1[1] - root_p0[1];
    let rdz = root_p1[2] - root_p0[2];
    let root_diag = (rdx * rdx + rdy * rdy + rdz * rdz).sqrt().max(4.0);
    let root_geom_err = (root_diag / 4.0).max(2.0);
    let root_region = bounds_to_region(
        &GeoBounds::new(gb[0], gb[1], gb[2], gb[3]),
        g_min_z - 2.0,
        g_max_z + 2.0,
    );

    let root_node = match refine {
        SplatRefineMode::Replace => {
            let children = replace_meta
                .keys()
                .filter(|c| c.z == min_z)
                .copied()
                .filter_map(|c| build_replace_node(c, replace_meta, leaf_z, None))
                .collect();
            SplatTileNode {
                bounding_volume: SplatRegion {
                    region: root_region,
                },
                geometric_error: root_geom_err,
                refine: Some("REPLACE"),
                transform: None,
                content: None,
                children,
            }
        }
        SplatRefineMode::Add => SplatTileNode {
            bounding_volume: SplatRegion {
                region: root_region,
            },
            geometric_error: root_geom_err,
            refine: Some("ADD"),
            transform: None,
            content: None,
            children: add_nodes,
        },
    };

    serde_json::json!({
        "asset": {
            "version": "1.1",
            "gltfUpAxis": "Y",
            "generator": "cesium-tiler build-splats (KHR_gaussian_splatting)"
        },
        "extensionsUsed": [
            "KHR_gaussian_splatting",
            "KHR_gaussian_splatting_compression_spz_2",
            "3DTILES_content_gltf"
        ],
        "extensionsRequired": ["3DTILES_content_gltf"],
        "extensions": {
            "3DTILES_content_gltf": {
                "extensionsUsed": [
                    "KHR_gaussian_splatting",
                    "KHR_gaussian_splatting_compression_spz_2"
                ],
                "extensionsRequired": [
                    "KHR_gaussian_splatting",
                    "KHR_gaussian_splatting_compression_spz_2"
                ]
            }
        },
        "geometricError": root_geom_err * 2.0,
        "root": root_node
    })
}
