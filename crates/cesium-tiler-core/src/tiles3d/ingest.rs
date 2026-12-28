//! Reusable OGR vector file reader (`OpenedBatiFile`) for 3D Tiles 1.1 building, vegetation,
//! bridge, tower, and utility ingestion.

use super::dem::{
    build_regular_polygon, build_ribbon_polygon, classify_colors, extract_linestrings_with_z,
    extract_points_with_z, extract_polygons_from_geom, extract_valid_z_mean, get_opt_double,
    get_opt_int, get_opt_string, linear_construction_spec, point_construction_spec,
    vegetation_height_m, DemSampler,
};
use super::mesh::ring_signed_area;
use super::{coord_for_lonlat, BuildingFeature, LayerKind, VectorFieldMap};
use crate::gdal_io::ensure_gdal_registered;
use crate::geoid::GeoidModel;
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{anyhow, Result};
use gdal_sys as sys;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;

const GDAL_OF_READONLY: u32 = 0x00;
const GDAL_OF_VECTOR: u32 = 0x04;

/// Reusable open OGR handle for one BDTOPO vector file (keeps SQLite/GPKG R-tree cache hot across macro-cells!).
pub(super) struct OpenedBatiFile {
    pub(super) path: PathBuf,
    pub(super) kind: LayerKind,
    pub(super) bounds_4326: GeoBounds,
    ds: sys::GDALDatasetH,
    layer: sys::OGRLayerH,
    to_layer_ct: sys::OGRCoordinateTransformationH,
    to_wgs84_ct: sys::OGRCoordinateTransformationH,
}

impl OpenedBatiFile {
    pub(super) fn open(path: &Path) -> Result<Option<Self>> {
        ensure_gdal_registered();
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?;
        let c_path = CString::new(path_str)?;
        let kind = LayerKind::from_path(path);

        let ds = unsafe {
            sys::GDALOpenEx(
                c_path.as_ptr(),
                GDAL_OF_VECTOR | GDAL_OF_READONLY,
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        };
        if ds.is_null() {
            return Err(anyhow!("GDALOpenEx failed on '{}'", path.display()));
        }

        let layer = unsafe { sys::GDALDatasetGetLayer(ds, 0) };
        if layer.is_null() {
            unsafe { sys::GDALClose(ds) };
            return Ok(None);
        }

        let mut to_layer_ct = ptr::null_mut();
        let mut to_wgs84_ct = ptr::null_mut();
        unsafe {
            let layer_srs = sys::OGR_L_GetSpatialRef(layer);
            if !layer_srs.is_null() {
                let wgs84 = sys::OSRNewSpatialReference(ptr::null());
                sys::OSRImportFromEPSG(wgs84, 4326);
                sys::OSRSetAxisMappingStrategy(
                    wgs84,
                    sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                );
                let lclone = sys::OSRClone(layer_srs);
                sys::OSRSetAxisMappingStrategy(
                    lclone,
                    sys::OSRAxisMappingStrategy::OAMS_TRADITIONAL_GIS_ORDER,
                );
                if sys::OSRIsSame(lclone, wgs84) == 0 {
                    to_layer_ct = sys::OCTNewCoordinateTransformation(wgs84, lclone);
                    to_wgs84_ct = sys::OCTNewCoordinateTransformation(lclone, wgs84);
                }
                sys::OSRDestroySpatialReference(lclone);
                sys::OSRDestroySpatialReference(wgs84);
            }
        }

        // Read fast metadata extent (bForce=0 first, fallback bForce=1)
        let mut env = sys::OGREnvelope {
            MinX: 0.0,
            MaxX: 0.0,
            MinY: 0.0,
            MaxY: 0.0,
        };
        let got_ext = unsafe {
            sys::OGR_L_GetExtent(layer, &mut env, 0) == 0
                || sys::OGR_L_GetExtent(layer, &mut env, 1) == 0
        };
        let bounds_4326 = if got_ext && env.MaxX > env.MinX && env.MaxY > env.MinY {
            let mut xs = [env.MinX, env.MaxX, env.MinX, env.MaxX];
            let mut ys = [env.MinY, env.MinY, env.MaxY, env.MaxY];
            let mut zs = [0.0_f64; 4];
            if !to_wgs84_ct.is_null() {
                unsafe {
                    sys::OCTTransform(
                        to_wgs84_ct,
                        4,
                        xs.as_mut_ptr(),
                        ys.as_mut_ptr(),
                        zs.as_mut_ptr(),
                    );
                }
            }
            let w = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let e = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let s = ys.iter().copied().fold(f64::INFINITY, f64::min);
            let n = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            GeoBounds::new(w, s, e, n).clamp_global()
        } else {
            GeoBounds::new(-180.0, -90.0, 180.0, 90.0)
        };

        Ok(Some(Self {
            path: path.to_path_buf(),
            kind,
            bounds_4326,
            ds,
            layer,
            to_layer_ct,
            to_wgs84_ct,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn read_macro_cell(
        &self,
        mc: TileCoord,
        clip_bbox: Option<GeoBounds>,
        geoid: Option<&GeoidModel>,
        vertical_shift: f64,
        skirt_depth_m: f64,
        field_map: &VectorFieldMap,
        dem: Option<&DemSampler>,
        drape_opts: super::drape_mesh::DrapeSurfaceOptions,
        out: &mut Vec<BuildingFeature>,
    ) -> Result<()> {
        let mc_b = mc.bounds();
        let query_b = if let Some(cb) = clip_bbox {
            let w = mc_b.west.max(cb.west);
            let s = mc_b.south.max(cb.south);
            let e = mc_b.east.min(cb.east);
            let n = mc_b.north.min(cb.north);
            if w >= e || s >= n {
                return Ok(());
            }
            GeoBounds::new(w, s, e, n)
        } else {
            mc_b
        };

        if !self.bounds_4326.intersects(&query_b) {
            return Ok(());
        }

        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (query_b.west, query_b.south, query_b.east, query_b.north);
        if !self.to_layer_ct.is_null() {
            let mut xs = [query_b.west, query_b.east, query_b.west, query_b.east];
            let mut ys = [query_b.south, query_b.south, query_b.north, query_b.north];
            let mut zs = [0.0_f64; 4];
            unsafe {
                sys::OCTTransform(
                    self.to_layer_ct,
                    4,
                    xs.as_mut_ptr(),
                    ys.as_mut_ptr(),
                    zs.as_mut_ptr(),
                );
            }
            min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
            max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
            max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        }

        let find_first_field = |feat: sys::OGRFeatureH, names: &[String]| -> i32 {
            for name in names {
                if let Ok(cs) = CString::new(name.as_str()) {
                    let idx = unsafe { sys::OGR_F_GetFieldIndex(feat, cs.as_ptr()) };
                    if idx >= 0 {
                        return idx;
                    }
                }
            }
            -1
        };

        let mut field_indices_init = false;
        let mut idx_hauteur = -1;
        let mut idx_alt_sol_min = -1;
        let mut idx_alt_sol_max = -1;
        let mut idx_alt_toit_min = -1;
        let mut idx_alt_toit_max = -1;
        let mut idx_usage = -1;
        let mut idx_nature = -1;
        let mut idx_nature_det = -1;
        let mut idx_name = -1;
        let mut idx_roof_mat = -1;
        let mut idx_wall_mat = -1;
        let mut idx_etages = -1;
        let mut idx_date = -1;

        unsafe {
            sys::OGR_L_SetSpatialFilterRect(self.layer, min_x, min_y, max_x, max_y);
            sys::OGR_L_ResetReading(self.layer);
            let mut polys: Vec<Vec<Vec<(f64, f64)>>> = Vec::new();
            let mut pts_z: Vec<(f64, f64, f64)> = Vec::new();
            let mut lines_z: Vec<Vec<(f64, f64, f64)>> = Vec::new();
            loop {
                let feat = sys::OGR_L_GetNextFeature(self.layer);
                if feat.is_null() {
                    break;
                }
                if !field_indices_init {
                    idx_hauteur = find_first_field(feat, &field_map.height);
                    idx_alt_sol_min = find_first_field(feat, &field_map.ground_min);
                    idx_alt_sol_max = find_first_field(feat, &field_map.ground_max);
                    idx_alt_toit_min = find_first_field(feat, &field_map.roof_min);
                    idx_alt_toit_max = find_first_field(feat, &field_map.roof_max);
                    idx_usage = find_first_field(feat, &field_map.usage);
                    idx_nature = find_first_field(feat, &field_map.nature);
                    idx_nature_det = find_first_field(feat, &field_map.nature_detail);
                    idx_name = find_first_field(feat, &field_map.name);
                    idx_roof_mat = find_first_field(feat, &field_map.roof_material);
                    idx_wall_mat = find_first_field(feat, &field_map.wall_material);
                    idx_etages = find_first_field(feat, &field_map.floors);
                    idx_date = find_first_field(feat, &field_map.year);
                    field_indices_init = true;
                }

                let geom = sys::OGR_F_GetGeometryRef(feat);
                if !geom.is_null() {
                    let raw_date = get_opt_string(feat, idx_date);
                    let year = if raw_date.len() >= 4 {
                        raw_date[..4].to_string()
                    } else {
                        String::new()
                    };

                    if matches!(self.kind, LayerKind::Tower | LayerKind::PointConstruction) {
                        pts_z.clear();
                        extract_points_with_z(geom, self.to_wgs84_ct, &mut pts_z);
                        let nature_raw = get_opt_string(feat, idx_nature);
                        let nature_det = get_opt_string(feat, idx_nature_det);
                        let nature = if !nature_det.is_empty() {
                            nature_det
                        } else if !nature_raw.is_empty() {
                            nature_raw
                        } else if self.kind == LayerKind::Tower {
                            "Tower".to_string()
                        } else {
                            "Construction".to_string()
                        };
                        let hauteur_opt = get_opt_double(feat, idx_hauteur);
                        let (radius_m, sides, h_pt, eaves_ratio, is_wind_turbine) =
                            if self.kind == LayerKind::Tower {
                                (
                                    3.0,
                                    4,
                                    hauteur_opt
                                        .filter(|&h| (3.0..=350.0).contains(&h))
                                        .unwrap_or(25.0),
                                    1.0,
                                    false,
                                )
                            } else {
                                point_construction_spec(&nature, hauteur_opt)
                            };
                        let (roof_rgba, wall_rgba) =
                            classify_colors(self.kind, "", &nature, "", "");
                        for (lon_c, lat_c, z_base_o) in pts_z.drain(..) {
                            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                continue;
                            }
                            if let Some(b) = clip_bbox {
                                if lon_c < b.west
                                    || lon_c > b.east
                                    || lat_c < b.south
                                    || lat_c > b.north
                                {
                                    continue;
                                }
                            }
                            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                            let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                            let z_top = z_base_o + h_pt + geoid_n + vertical_shift;
                            let z_eaves = z_base_o + h_pt * eaves_ratio + geoid_n + vertical_shift;
                            let footprint =
                                vec![build_regular_polygon(lon_c, lat_c, radius_m, sides)];
                            out.push(BuildingFeature {
                                rings: footprint,
                                lon_c,
                                lat_c,
                                z_bot,
                                z_eaves,
                                z_top,
                                approx_area_m2: std::f64::consts::PI * radius_m * radius_m,
                                roof_rgba,
                                wall_rgba,
                                layer_kind: self.kind,
                                usage: "Utility".to_string(),
                                nature: nature.clone(),
                                height_m: h_pt as f32,
                                floors: 0,
                                wall_mat: "Steel".to_string(),
                                roof_mat: String::new(),
                                year: year.clone(),
                                draped_surface: None,
                            });
                            if is_wind_turbine {
                                let m_per_deg_lat = 111_320.0;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let rx = 14.0 / m_per_deg_lon;
                                let ry = 1.2 / m_per_deg_lat;
                                out.push(BuildingFeature {
                                    rings: vec![vec![
                                        (lon_c - rx, lat_c - ry),
                                        (lon_c + rx, lat_c - ry),
                                        (lon_c + rx, lat_c + ry),
                                        (lon_c - rx, lat_c + ry),
                                    ]],
                                    lon_c,
                                    lat_c,
                                    z_bot: z_top - 1.4,
                                    z_eaves: z_top + 1.4,
                                    z_top: z_top + 1.4,
                                    approx_area_m2: 67.2,
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: "Energy".to_string(),
                                    nature: nature.clone(),
                                    height_m: 2.8,
                                    floors: 0,
                                    wall_mat: "Composite".to_string(),
                                    roof_mat: String::new(),
                                    year: year.clone(),
                                    draped_surface: None,
                                });
                            }
                        }
                    } else if self.kind == LayerKind::PowerLine {
                        let nature = get_opt_string(feat, idx_nature);
                        lines_z.clear();
                        extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                        let (roof_rgba, wall_rgba) =
                            classify_colors(self.kind, "PowerLine", &nature, "", "");
                        for line in lines_z.drain(..) {
                            let z_mean_o =
                                line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
                            let pts_2d: Vec<(f64, f64)> =
                                line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                            let Some(ring) = build_ribbon_polygon(&pts_2d, 0.25) else {
                                continue;
                            };
                            let lon_c = ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
                            let lat_c = ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
                            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                continue;
                            }
                            if let Some(b) = clip_bbox {
                                if lon_c < b.west
                                    || lon_c > b.east
                                    || lat_c < b.south
                                    || lat_c > b.north
                                {
                                    continue;
                                }
                            }
                            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                            let z_mid = z_mean_o + geoid_n + vertical_shift;
                            let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                            let approx_area_m2 =
                                ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
                            out.push(BuildingFeature {
                                rings: vec![ring],
                                lon_c,
                                lat_c,
                                z_bot: z_mid - 0.15,
                                z_eaves: z_mid + 0.15,
                                z_top: z_mid + 0.15,
                                approx_area_m2: approx_area_m2.max(1.0),
                                roof_rgba,
                                wall_rgba,
                                layer_kind: self.kind,
                                usage: "PowerLine".to_string(),
                                nature: nature.clone(),
                                height_m: 0.3,
                                floors: 0,
                                wall_mat: "Steel".to_string(),
                                roof_mat: String::new(),
                                year: year.clone(),
                                draped_surface: None,
                            });
                        }
                    } else if self.kind == LayerKind::LinearConstruction {
                        let nature_raw = get_opt_string(feat, idx_nature);
                        let nature_det = get_opt_string(feat, idx_nature_det);
                        let nature = if !nature_det.is_empty() {
                            nature_det
                        } else {
                            nature_raw
                        };
                        if let Some((half_w, h_lin)) = linear_construction_spec(self.kind, &nature)
                        {
                            lines_z.clear();
                            extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                            let (roof_rgba, wall_rgba) =
                                classify_colors(self.kind, "", &nature, "", "");
                            for line in lines_z.drain(..) {
                                let z_base_o =
                                    line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
                                let pts_2d: Vec<(f64, f64)> =
                                    line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                                let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) else {
                                    continue;
                                };
                                let lon_c =
                                    ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
                                let lat_c =
                                    ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
                                if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                    continue;
                                }
                                if let Some(b) = clip_bbox {
                                    if lon_c < b.west
                                        || lon_c > b.east
                                        || lat_c < b.south
                                        || lat_c > b.north
                                    {
                                        continue;
                                    }
                                }
                                let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                                let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                                let z_top = z_base_o + h_lin + geoid_n + vertical_shift;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let approx_area_m2 =
                                    ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
                                out.push(BuildingFeature {
                                    rings: vec![ring],
                                    lon_c,
                                    lat_c,
                                    z_bot,
                                    z_eaves: z_top,
                                    z_top,
                                    approx_area_m2: approx_area_m2.max(1.0),
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: "Infrastructure".to_string(),
                                    nature: nature.clone(),
                                    height_m: h_lin as f32,
                                    floors: 0,
                                    wall_mat: String::new(),
                                    roof_mat: String::new(),
                                    year: year.clone(),
                                    draped_surface: None,
                                });
                            }
                        }
                    } else {
                        let floors = get_opt_int(feat, idx_etages);
                        let hauteur = get_opt_double(feat, idx_hauteur).filter(|&h| h >= 1.5).or(
                            if floors > 0 {
                                Some(floors as f64 * 3.0)
                            } else {
                                None
                            },
                        );
                        let sol_min = get_opt_double(feat, idx_alt_sol_min);
                        let sol_max = get_opt_double(feat, idx_alt_sol_max);
                        let toit_min = get_opt_double(feat, idx_alt_toit_min);
                        let toit_max = get_opt_double(feat, idx_alt_toit_max);

                        let base_ortho = if matches!(
                            self.kind,
                            LayerKind::Structure
                                | LayerKind::SportsField
                                | LayerKind::Vegetation
                                | LayerKind::Cadastre
                        ) {
                            let (mut z_sum, mut z_cnt) = (0.0, 0usize);
                            extract_valid_z_mean(geom, &mut z_sum, &mut z_cnt);
                            if z_cnt > 0 {
                                Some(z_sum / z_cnt as f64)
                            } else {
                                None
                            }
                        } else {
                            sol_min.or(sol_max).or_else(|| {
                                match (toit_min.or(toit_max), hauteur) {
                                    (Some(t), Some(h)) => Some(t - h),
                                    _ => {
                                        // Fallback to 3D geometry vertex Z (e.g. CityGML / 3D GeoJSON)
                                        let (mut z_sum, mut z_cnt) = (0.0, 0usize);
                                        extract_valid_z_mean(geom, &mut z_sum, &mut z_cnt);
                                        if z_cnt > 0 {
                                            Some(z_sum / z_cnt as f64)
                                        } else {
                                            None
                                        }
                                    }
                                }
                            })
                        };

                        let can_sample_dem = dem.is_some()
                            && matches!(
                                self.kind,
                                LayerKind::Cadastre
                                    | LayerKind::Vegetation
                                    | LayerKind::SportsField
                            );
                        if base_ortho.is_some() || can_sample_dem {
                            let nature_raw = get_opt_string(feat, idx_nature);
                            let nature_det = get_opt_string(feat, idx_nature_det);
                            let nature = if !nature_det.is_empty() {
                                nature_det
                            } else {
                                nature_raw
                            };
                            let usage = {
                                let u = get_opt_string(feat, idx_usage);
                                if !u.is_empty() {
                                    u
                                } else {
                                    get_opt_string(feat, idx_name)
                                }
                            };

                            let roof_mat = get_opt_string(feat, idx_roof_mat);
                            let wall_mat = get_opt_string(feat, idx_wall_mat);
                            let (roof_rgba, wall_rgba) =
                                classify_colors(self.kind, &usage, &nature, &roof_mat, &wall_mat);

                            polys.clear();
                            if !self.to_wgs84_ct.is_null() {
                                let cloned = sys::OGR_G_Clone(geom);
                                if !cloned.is_null() {
                                    if sys::OGR_G_Transform(cloned, self.to_wgs84_ct) == 0 {
                                        extract_polygons_from_geom(cloned, &mut polys);
                                    }
                                    sys::OGR_G_DestroyGeometry(cloned);
                                }
                            } else {
                                extract_polygons_from_geom(geom, &mut polys);
                            }
                            if polys.is_empty() && self.kind == LayerKind::Vegetation {
                                lines_z.clear();
                                extract_linestrings_with_z(geom, self.to_wgs84_ct, &mut lines_z);
                                if let Some((half_w, _)) =
                                    linear_construction_spec(self.kind, &nature)
                                {
                                    for line in lines_z.drain(..) {
                                        let pts_2d: Vec<(f64, f64)> =
                                            line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                                        if let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) {
                                            polys.push(vec![ring]);
                                        }
                                    }
                                }
                            }

                            for rings in polys.drain(..) {
                                let ext = &rings[0];
                                let mut sum_lon = 0.0;
                                let mut sum_lat = 0.0;
                                for &(lo, la) in ext {
                                    sum_lon += lo;
                                    sum_lat += la;
                                }
                                let lon_c = sum_lon / ext.len() as f64;
                                let lat_c = sum_lat / ext.len() as f64;

                                // Strict ownership check: guarantees ZERO duplicate objects across macro-cells!
                                if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                                    continue;
                                }
                                if let Some(b) = clip_bbox {
                                    if lon_c < b.west
                                        || lon_c > b.east
                                        || lat_c < b.south
                                        || lat_c > b.north
                                    {
                                        continue;
                                    }
                                }

                                let Some(z_base_o) = base_ortho
                                    .or_else(|| dem.and_then(|d| d.sample_lonlat(lon_c, lat_c)))
                                else {
                                    continue;
                                };

                                let (z_eaves_o, z_top_o) = match self.kind {
                                    LayerKind::SportsField => (z_base_o + 0.45, z_base_o + 0.45),
                                    LayerKind::Cadastre => (z_base_o + 0.35, z_base_o + 0.35),
                                    LayerKind::Vegetation => {
                                        let h_veg = vegetation_height_m(&nature, hauteur);
                                        (z_base_o + h_veg, z_base_o + h_veg)
                                    }
                                    LayerKind::Structure => {
                                        let nl = nature.to_ascii_lowercase();
                                        let thick = if nl.contains("dam")
                                            || nl.contains("barrage")
                                            || nl.contains("dike")
                                            || nl.contains("digue")
                                        {
                                            4.0
                                        } else if nl.contains("bridge")
                                            || nl.contains("pont")
                                            || nl.contains("viaduc")
                                        {
                                            2.2
                                        } else {
                                            1.5
                                        };
                                        (z_base_o + thick, z_base_o + thick)
                                    }
                                    _ => {
                                        let top_o = match (toit_max.or(toit_min), hauteur) {
                                            (Some(t), Some(h)) => t.max(z_base_o + h.min(3.0)),
                                            (Some(t), None) => t.max(z_base_o + 3.0),
                                            (None, Some(h)) => z_base_o + h,
                                            (None, None) => z_base_o + 4.5,
                                        };
                                        let eaves_o = match (toit_min, toit_max) {
                                            (Some(tmin), Some(tmax))
                                                if tmax > tmin + 0.8 && tmin > z_base_o + 1.8 =>
                                            {
                                                tmin
                                            }
                                            _ => top_o,
                                        };
                                        (eaves_o, top_o)
                                    }
                                };
                                if z_top_o <= z_base_o + 0.3 {
                                    continue;
                                }

                                let area_deg2 = ring_signed_area(ext).abs();
                                let m_per_deg_lat = 111_320.0;
                                let m_per_deg_lon =
                                    111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                                let approx_area_m2 = area_deg2 * m_per_deg_lat * m_per_deg_lon;
                                let min_area = if matches!(
                                    self.kind,
                                    LayerKind::Vegetation | LayerKind::Cadastre
                                ) {
                                    0.5
                                } else {
                                    4.0
                                };
                                if approx_area_m2 < min_area {
                                    continue;
                                }

                                let geoid_n = if base_ortho.is_none()
                                    && dem.is_some_and(|d| d.is_wgs84_ellipsoidal())
                                {
                                    0.0
                                } else {
                                    geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c))
                                };
                                let skirt = match self.kind {
                                    LayerKind::SportsField => 0.8,
                                    LayerKind::Cadastre => 0.6,
                                    _ => skirt_depth_m,
                                };
                                let mut z_bot = z_base_o + geoid_n + vertical_shift - skirt;
                                let z_eaves = z_eaves_o + geoid_n + vertical_shift;
                                let mut z_top = z_top_o + geoid_n + vertical_shift;
                                let height_m = (z_top_o - z_base_o) as f32;

                                let draped_surface = super::drape_mesh::maybe_build_draped_surface(
                                    self.kind,
                                    base_ortho,
                                    &rings,
                                    lat_c,
                                    drape_opts,
                                    height_m as f64,
                                    skirt,
                                    geoid_n + vertical_shift,
                                    dem,
                                    &mut z_bot,
                                    &mut z_top,
                                );

                                out.push(BuildingFeature {
                                    rings,
                                    lon_c,
                                    lat_c,
                                    z_bot,
                                    z_eaves,
                                    z_top,
                                    approx_area_m2,
                                    roof_rgba,
                                    wall_rgba,
                                    layer_kind: self.kind,
                                    usage: usage.clone(),
                                    nature: nature.clone(),
                                    height_m,
                                    floors,
                                    wall_mat: wall_mat.clone(),
                                    roof_mat: roof_mat.clone(),
                                    year: year.clone(),
                                    draped_surface,
                                });
                            }
                        }
                    }
                }
                sys::OGR_F_Destroy(feat);
            }
        }
        Ok(())
    }
}

impl Drop for OpenedBatiFile {
    fn drop(&mut self) {
        unsafe {
            if !self.to_layer_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_layer_ct);
            }
            if !self.to_wgs84_ct.is_null() {
                sys::OCTDestroyCoordinateTransformation(self.to_wgs84_ct);
            }
            if !self.ds.is_null() {
                sys::GDALClose(self.ds);
            }
        }
    }
}

// --- Pure-Rust 2D polygon-with-holes ear-clipping triangulator ---
