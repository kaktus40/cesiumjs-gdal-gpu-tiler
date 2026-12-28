//! Native pure-Rust high-speed readers for GeoParquet (`.parquet`) and FlatGeobuf (`.fgb`)
//! in `EPSG:4326` / `CRS84`, bypassing GDAL/OGR repeated spatial scans across macro-cells.
//!
//! - **GeoParquet**: reads `geo` metadata + optional `bbox` row-group statistics for O(1) pruning,
//!   projects only needed columns via `ProjectionMask`, and decodes matching row-groups in parallel
//!   across Rayon workers.
//! - **FlatGeobuf**: uses the embedded Hilbert R-tree (`FgbReader::select_bbox`) directly.
//! - Projected or non-WKB files transparently return `Ok(None)` so `tiles3d` falls back to OGR.

use crate::geoid::GeoidModel;
use crate::tiles3d::{
    build_regular_polygon, build_ribbon_polygon, classify_colors, coord_for_lonlat,
    linear_construction_spec, point_construction_spec, ring_signed_area, vegetation_height_m,
    BuildingFeature, DemSampler, LayerKind, VectorFieldMap,
};
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{anyhow, Result};
use arrow::array::{
    Array, ArrayRef, BinaryArray, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array,
    LargeBinaryArray, LargeStringArray, StringArray, UInt16Array, UInt32Array, UInt64Array,
};
use flatgeobuf::{FallibleStreamingIterator, FeatureProperties, FgbReader, GeozeroGeometry};
use geozero::{ColumnValue, GeomProcessor, PropertyProcessor};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use parquet::file::statistics::Statistics;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct RawAttrs {
    hauteur: Option<f64>,
    floors: u16,
    sol_min: Option<f64>,
    sol_max: Option<f64>,
    toit_min: Option<f64>,
    toit_max: Option<f64>,
    usage: String,
    nature: String,
    nature_det: String,
    name: String,
    roof_mat: String,
    wall_mat: String,
    year: String,
}

#[derive(Default)]
struct RawGeoms {
    pts_z: Vec<(f64, f64, f64)>,
    lines_z: Vec<Vec<(f64, f64, f64)>>,
    polys: Vec<Vec<Vec<(f64, f64)>>>,
    z_sum: f64,
    z_cnt: usize,
    // Scratch state for geozero streaming callbacks
    cur_line: Vec<(f64, f64, f64)>,
    cur_ring: Vec<(f64, f64)>,
    cur_poly: Vec<Vec<(f64, f64)>>,
    in_polygon: bool,
    in_line: bool,
}

impl RawGeoms {
    fn clear(&mut self) {
        self.pts_z.clear();
        self.lines_z.clear();
        self.polys.clear();
        self.z_sum = 0.0;
        self.z_cnt = 0;
        self.cur_line.clear();
        self.cur_ring.clear();
        self.cur_poly.clear();
        self.in_polygon = false;
        self.in_line = false;
    }
}

impl GeomProcessor for RawGeoms {
    fn dimensions(&self) -> geozero::CoordDimensions {
        geozero::CoordDimensions::xyz()
    }

    fn xy(&mut self, x: f64, y: f64, _idx: usize) -> geozero::error::Result<()> {
        self.coordinate(x, y, None, None, None, None, 0)
    }

    fn coordinate(
        &mut self,
        x: f64,
        y: f64,
        z: Option<f64>,
        _m: Option<f64>,
        _t: Option<f64>,
        _tm: Option<u64>,
        _idx: usize,
    ) -> geozero::error::Result<()> {
        let z_ok = z.filter(|&v| v.is_finite() && v > -500.0 && v < 9000.0);
        if let Some(zv) = z_ok {
            self.z_sum += zv;
            self.z_cnt += 1;
        }
        if self.in_polygon {
            if let Some(&(lx, ly)) = self.cur_ring.last() {
                if (lx - x).abs() < 1e-11 && (ly - y).abs() < 1e-11 {
                    return Ok(());
                }
            }
            self.cur_ring.push((x, y));
        } else if self.in_line {
            if let Some(&(lx, ly, _)) = self.cur_line.last() {
                if (lx - x).abs() < 1e-9 && (ly - y).abs() < 1e-9 {
                    return Ok(());
                }
            }
            if let Some(zv) = z_ok {
                self.cur_line.push((x, y, zv));
            } else {
                self.cur_line.push((x, y, 0.0));
            }
        } else if let Some(zv) = z_ok {
            self.pts_z.push((x, y, zv));
        }
        Ok(())
    }

    fn point_begin(&mut self, _idx: usize) -> geozero::error::Result<()> {
        self.in_polygon = false;
        self.in_line = false;
        Ok(())
    }

    fn linestring_begin(
        &mut self,
        tagged: bool,
        _size: usize,
        _idx: usize,
    ) -> geozero::error::Result<()> {
        if self.in_polygon {
            self.cur_ring.clear();
        } else if tagged {
            self.in_line = true;
            self.cur_line.clear();
        }
        Ok(())
    }

    fn linestring_end(&mut self, tagged: bool, _idx: usize) -> geozero::error::Result<()> {
        if self.in_polygon {
            if self.cur_ring.len() >= 2 {
                let first = self.cur_ring[0];
                let last = *self.cur_ring.last().unwrap();
                if (first.0 - last.0).abs() < 1e-11 && (first.1 - last.1).abs() < 1e-11 {
                    self.cur_ring.pop();
                }
            }
            if self.cur_ring.len() >= 3 {
                self.cur_poly.push(std::mem::take(&mut self.cur_ring));
            }
            self.cur_ring.clear();
        } else if tagged {
            if self.cur_line.len() >= 2 {
                self.lines_z.push(std::mem::take(&mut self.cur_line));
            }
            self.cur_line.clear();
            self.in_line = false;
        }
        Ok(())
    }

    fn polygon_begin(
        &mut self,
        _tagged: bool,
        _size: usize,
        _idx: usize,
    ) -> geozero::error::Result<()> {
        self.in_polygon = true;
        self.in_line = false;
        self.cur_poly.clear();
        Ok(())
    }

    fn polygon_end(&mut self, _tagged: bool, _idx: usize) -> geozero::error::Result<()> {
        if !self.cur_poly.is_empty() {
            self.polys.push(std::mem::take(&mut self.cur_poly));
        }
        self.cur_poly.clear();
        self.in_polygon = false;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_raw_feature_into(
    kind: LayerKind,
    attrs: &RawAttrs,
    geoms: &mut RawGeoms,
    mc: TileCoord,
    clip_bbox: Option<GeoBounds>,
    geoid: Option<&GeoidModel>,
    vertical_shift: f64,
    skirt_depth_m: f64,
    dem: Option<&DemSampler>,
    drape_opts: crate::tiles3d::drape_mesh::DrapeSurfaceOptions,
    out: &mut Vec<BuildingFeature>,
) {
    let hauteur = attrs.hauteur.filter(|&h| h >= 1.5).or(if attrs.floors > 0 {
        Some(attrs.floors as f64 * 3.0)
    } else {
        None
    });
    let nature = if !attrs.nature_det.is_empty() {
        attrs.nature_det.clone()
    } else if !attrs.nature.is_empty() {
        attrs.nature.clone()
    } else if kind == LayerKind::Tower {
        "Tower".to_string()
    } else {
        String::new()
    };
    let usage = if !attrs.usage.is_empty() {
        attrs.usage.clone()
    } else {
        attrs.name.clone()
    };

    if matches!(kind, LayerKind::Tower | LayerKind::PointConstruction) {
        let (radius_m, sides, h_pt, eaves_ratio, is_wind_turbine) = if kind == LayerKind::Tower {
            (
                3.0,
                4,
                attrs
                    .hauteur
                    .filter(|&h| (3.0..=350.0).contains(&h))
                    .unwrap_or(25.0),
                1.0,
                false,
            )
        } else {
            point_construction_spec(&nature, attrs.hauteur)
        };
        let (roof_rgba, wall_rgba) = classify_colors(kind, "", &nature, "", "");
        for (lon_c, lat_c, z_base_o) in geoms.pts_z.drain(..) {
            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                continue;
            }
            if let Some(b) = clip_bbox {
                if lon_c < b.west || lon_c > b.east || lat_c < b.south || lat_c > b.north {
                    continue;
                }
            }
            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
            let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
            let z_top = z_base_o + h_pt + geoid_n + vertical_shift;
            let z_eaves = z_base_o + h_pt * eaves_ratio + geoid_n + vertical_shift;
            out.push(BuildingFeature {
                rings: vec![build_regular_polygon(lon_c, lat_c, radius_m, sides)],
                lon_c,
                lat_c,
                z_bot,
                z_eaves,
                z_top,
                approx_area_m2: std::f64::consts::PI * radius_m * radius_m,
                roof_rgba,
                wall_rgba,
                layer_kind: kind,
                usage: "Utility".to_string(),
                nature: nature.clone(),
                height_m: h_pt as f32,
                floors: 0,
                wall_mat: "Steel".to_string(),
                roof_mat: String::new(),
                year: attrs.year.clone(),
                draped_surface: None,
            });
            if is_wind_turbine {
                let m_per_deg_lat = 111_320.0;
                let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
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
                    layer_kind: kind,
                    usage: "Energy".to_string(),
                    nature: nature.clone(),
                    height_m: 2.8,
                    floors: 0,
                    wall_mat: "Composite".to_string(),
                    roof_mat: String::new(),
                    year: attrs.year.clone(),
                    draped_surface: None,
                });
            }
        }
        return;
    }

    if kind == LayerKind::PowerLine {
        let (roof_rgba, wall_rgba) = classify_colors(kind, "PowerLine", &nature, "", "");
        for line in geoms.lines_z.drain(..) {
            let z_mean_o = line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
            let pts_2d: Vec<(f64, f64)> = line.iter().map(|&(lo, la, _)| (lo, la)).collect();
            let Some(ring) = build_ribbon_polygon(&pts_2d, 0.25) else {
                continue;
            };
            let lon_c = ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
            let lat_c = ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
            if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                continue;
            }
            if let Some(b) = clip_bbox {
                if lon_c < b.west || lon_c > b.east || lat_c < b.south || lat_c > b.north {
                    continue;
                }
            }
            let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
            let z_mid = z_mean_o + geoid_n + vertical_shift;
            let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
            let approx_area_m2 = ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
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
                layer_kind: kind,
                usage: "PowerLine".to_string(),
                nature: nature.clone(),
                height_m: 0.3,
                floors: 0,
                wall_mat: "Steel".to_string(),
                roof_mat: String::new(),
                year: attrs.year.clone(),
                draped_surface: None,
            });
        }
        return;
    }

    if kind == LayerKind::LinearConstruction {
        if let Some((half_w, h_lin)) = linear_construction_spec(kind, &nature) {
            let (roof_rgba, wall_rgba) = classify_colors(kind, "", &nature, "", "");
            for line in geoms.lines_z.drain(..) {
                let z_base_o = line.iter().map(|p| p.2).sum::<f64>() / line.len() as f64;
                let pts_2d: Vec<(f64, f64)> = line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) else {
                    continue;
                };
                let lon_c = ring.iter().map(|p| p.0).sum::<f64>() / ring.len() as f64;
                let lat_c = ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
                if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
                    continue;
                }
                if let Some(b) = clip_bbox {
                    if lon_c < b.west || lon_c > b.east || lat_c < b.south || lat_c > b.north {
                        continue;
                    }
                }
                let geoid_n = geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c));
                let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                let z_top = z_base_o + h_lin + geoid_n + vertical_shift;
                let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                let approx_area_m2 = ring_signed_area(&ring).abs() * 111_320.0 * m_per_deg_lon;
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
                    layer_kind: kind,
                    usage: "Infrastructure".to_string(),
                    nature: nature.clone(),
                    height_m: h_lin as f32,
                    floors: 0,
                    wall_mat: String::new(),
                    roof_mat: String::new(),
                    year: attrs.year.clone(),
                    draped_surface: None,
                });
            }
        }
        return;
    }

    let z_mean_opt = (geoms.z_cnt > 0).then_some(geoms.z_sum / geoms.z_cnt as f64);
    let base_ortho = if matches!(
        kind,
        LayerKind::Structure | LayerKind::SportsField | LayerKind::Vegetation | LayerKind::Cadastre
    ) {
        z_mean_opt
    } else {
        attrs.sol_min.or(attrs.sol_max).or_else(|| {
            match (attrs.toit_min.or(attrs.toit_max), hauteur) {
                (Some(t), Some(h)) => Some(t - h),
                _ => z_mean_opt,
            }
        })
    };
    let can_sample_dem = dem.is_some()
        && matches!(
            kind,
            LayerKind::Cadastre | LayerKind::Vegetation | LayerKind::SportsField
        );
    if base_ortho.is_none() && !can_sample_dem {
        return;
    }

    if geoms.polys.is_empty() && kind == LayerKind::Vegetation {
        if let Some((half_w, _)) = linear_construction_spec(kind, &nature) {
            for line in geoms.lines_z.drain(..) {
                let pts_2d: Vec<(f64, f64)> = line.iter().map(|&(lo, la, _)| (lo, la)).collect();
                if let Some(ring) = build_ribbon_polygon(&pts_2d, half_w) {
                    geoms.polys.push(vec![ring]);
                }
            }
        }
    }

    let (roof_rgba, wall_rgba) =
        classify_colors(kind, &usage, &nature, &attrs.roof_mat, &attrs.wall_mat);

    for rings in geoms.polys.drain(..) {
        let ext = &rings[0];
        let mut sum_lon = 0.0;
        let mut sum_lat = 0.0;
        for &(lo, la) in ext {
            sum_lon += lo;
            sum_lat += la;
        }
        let lon_c = sum_lon / ext.len() as f64;
        let lat_c = sum_lat / ext.len() as f64;
        if coord_for_lonlat(mc.z, lon_c, lat_c) != mc {
            continue;
        }
        if let Some(b) = clip_bbox {
            if lon_c < b.west || lon_c > b.east || lat_c < b.south || lat_c > b.north {
                continue;
            }
        }
        let Some(z_base_o) = base_ortho.or_else(|| dem.and_then(|d| d.sample_lonlat(lon_c, lat_c)))
        else {
            continue;
        };
        let (z_eaves_o, z_top_o) = match kind {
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
                } else if nl.contains("bridge") || nl.contains("pont") || nl.contains("viaduc") {
                    2.2
                } else {
                    1.5
                };
                (z_base_o + thick, z_base_o + thick)
            }
            _ => {
                let top_o = match (attrs.toit_max.or(attrs.toit_min), hauteur) {
                    (Some(t), Some(h)) => t.max(z_base_o + h.min(3.0)),
                    (Some(t), None) => t.max(z_base_o + 3.0),
                    (None, Some(h)) => z_base_o + h,
                    (None, None) => z_base_o + 4.5,
                };
                let eaves_o = match (attrs.toit_min, attrs.toit_max) {
                    (Some(tmin), Some(tmax)) if tmax > tmin + 0.8 && tmin > z_base_o + 1.8 => tmin,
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
        let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
        let approx_area_m2 = area_deg2 * m_per_deg_lat * m_per_deg_lon;
        let min_area = if matches!(kind, LayerKind::Vegetation | LayerKind::Cadastre) {
            0.5
        } else {
            4.0
        };
        if approx_area_m2 < min_area {
            continue;
        }
        let geoid_n = if base_ortho.is_none() && dem.is_some_and(|d| d.is_wgs84_ellipsoidal()) {
            0.0
        } else {
            geoid.map_or(0.0, |g| g.undulation_m(lon_c, lat_c))
        };
        let skirt = match kind {
            LayerKind::SportsField => 0.8,
            LayerKind::Cadastre => 0.6,
            _ => skirt_depth_m,
        };
        let mut z_bot = z_base_o + geoid_n + vertical_shift - skirt;
        let z_eaves = z_eaves_o + geoid_n + vertical_shift;
        let mut z_top = z_top_o + geoid_n + vertical_shift;
        let height_m = (z_top_o - z_base_o) as f32;
        let draped_surface = crate::tiles3d::drape_mesh::maybe_build_draped_surface(
            kind,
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
            layer_kind: kind,
            usage: usage.clone(),
            nature: nature.clone(),
            height_m,
            floors: attrs.floors,
            wall_mat: attrs.wall_mat.clone(),
            roof_mat: attrs.roof_mat.clone(),
            year: attrs.year.clone(),
            draped_surface,
        });
    }
}

// --------------------------------------------------------------------------- Pure-Rust WKB Parser

fn parse_wkb_into(bytes: &[u8], out: &mut RawGeoms) -> bool {
    let mut pos = 0usize;
    parse_wkb_geom(bytes, &mut pos, out)
}

fn read_u32_wkb(bytes: &[u8], pos: &mut usize, le: bool) -> Option<u32> {
    let slice = bytes.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(if le {
        u32::from_le_bytes(slice.try_into().ok()?)
    } else {
        u32::from_be_bytes(slice.try_into().ok()?)
    })
}

fn read_f64_wkb(bytes: &[u8], pos: &mut usize, le: bool) -> Option<f64> {
    let slice = bytes.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(if le {
        f64::from_le_bytes(slice.try_into().ok()?)
    } else {
        f64::from_be_bytes(slice.try_into().ok()?)
    })
}

fn parse_wkb_geom(bytes: &[u8], pos: &mut usize, out: &mut RawGeoms) -> bool {
    let Some(&endian) = bytes.get(*pos) else {
        return false;
    };
    *pos += 1;
    let le = match endian {
        1 => true,
        0 => false,
        _ => return false,
    };
    let Some(raw_type) = read_u32_wkb(bytes, pos, le) else {
        return false;
    };
    let ewkb_z = (raw_type & 0x8000_0000) != 0;
    let ewkb_m = (raw_type & 0x4000_0000) != 0;
    let ewkb_srid = (raw_type & 0x2000_0000) != 0;
    if ewkb_srid && read_u32_wkb(bytes, pos, le).is_none() {
        return false;
    }
    let iso_type = raw_type & 0x0fff;
    let base_type = iso_type % 1000;
    let has_z = ewkb_z || matches!(iso_type / 1000, 1 | 3);
    let has_m = ewkb_m || matches!(iso_type / 1000, 2 | 3);

    match base_type {
        1 => {
            let Some(x) = read_f64_wkb(bytes, pos, le) else {
                return false;
            };
            let Some(y) = read_f64_wkb(bytes, pos, le) else {
                return false;
            };
            let z = if has_z {
                read_f64_wkb(bytes, pos, le)
            } else {
                None
            };
            if has_m && read_f64_wkb(bytes, pos, le).is_none() {
                return false;
            }
            if let Some(zv) = z.filter(|&v| v.is_finite() && v > -500.0 && v < 9000.0) {
                out.z_sum += zv;
                out.z_cnt += 1;
                out.pts_z.push((x, y, zv));
            }
            true
        }
        2 => {
            let Some(n) = read_u32_wkb(bytes, pos, le) else {
                return false;
            };
            let mut line: Vec<(f64, f64, f64)> = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let Some(x) = read_f64_wkb(bytes, pos, le) else {
                    return false;
                };
                let Some(y) = read_f64_wkb(bytes, pos, le) else {
                    return false;
                };
                let z = if has_z {
                    read_f64_wkb(bytes, pos, le)
                } else {
                    None
                };
                if has_m && read_f64_wkb(bytes, pos, le).is_none() {
                    return false;
                }
                let zv = z
                    .filter(|&v| v.is_finite() && v > -500.0 && v < 9000.0)
                    .unwrap_or(0.0);
                if z.is_some_and(|v| v.is_finite() && v > -500.0 && v < 9000.0) {
                    out.z_sum += zv;
                    out.z_cnt += 1;
                }
                if let Some(&(lx, ly, _)) = line.last() {
                    if (lx - x).abs() < 1e-9 && (ly - y).abs() < 1e-9 {
                        continue;
                    }
                }
                line.push((x, y, zv));
            }
            if line.len() >= 2 {
                out.lines_z.push(line);
            }
            true
        }
        3 => {
            let Some(n_rings) = read_u32_wkb(bytes, pos, le) else {
                return false;
            };
            let mut rings = Vec::with_capacity(n_rings as usize);
            for _ in 0..n_rings {
                let Some(n_pts) = read_u32_wkb(bytes, pos, le) else {
                    return false;
                };
                let mut ring: Vec<(f64, f64)> = Vec::with_capacity(n_pts as usize);
                for _ in 0..n_pts {
                    let Some(x) = read_f64_wkb(bytes, pos, le) else {
                        return false;
                    };
                    let Some(y) = read_f64_wkb(bytes, pos, le) else {
                        return false;
                    };
                    let z = if has_z {
                        read_f64_wkb(bytes, pos, le)
                    } else {
                        None
                    };
                    if has_m && read_f64_wkb(bytes, pos, le).is_none() {
                        return false;
                    }
                    if let Some(zv) = z.filter(|&v| v.is_finite() && v > -500.0 && v < 9000.0) {
                        out.z_sum += zv;
                        out.z_cnt += 1;
                    }
                    if let Some(&(lx, ly)) = ring.last() {
                        if (lx - x).abs() < 1e-11 && (ly - y).abs() < 1e-11 {
                            continue;
                        }
                    }
                    ring.push((x, y));
                }
                if ring.len() >= 2 {
                    let first = ring[0];
                    let last = *ring.last().unwrap();
                    if (first.0 - last.0).abs() < 1e-11 && (first.1 - last.1).abs() < 1e-11 {
                        ring.pop();
                    }
                }
                if ring.len() >= 3 {
                    rings.push(ring);
                }
            }
            if !rings.is_empty() {
                out.polys.push(rings);
            }
            true
        }
        4..=7 => {
            let Some(n_sub) = read_u32_wkb(bytes, pos, le) else {
                return false;
            };
            for _ in 0..n_sub {
                if !parse_wkb_geom(bytes, pos, out) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

// --------------------------------------------------------------------------- GeoParquet Native Source

fn is_geographic_geoparquet_crs(crs_val: Option<&serde_json::Value>) -> bool {
    let Some(v) = crs_val else {
        return true; // GeoParquet spec: omitted CRS means OGC:CRS84 (WGS84 lon/lat)
    };
    if let Some(s) = v.as_str() {
        let up = s.to_ascii_uppercase();
        return up.contains("CRS84") || up.contains("4326");
    }
    if let Some(id) = v.get("id") {
        let code = id.get("code").and_then(|c| {
            c.as_str()
                .map(|s| s.to_string())
                .or_else(|| c.as_u64().map(|n| n.to_string()))
        });
        if let Some(c) = code {
            return c.eq_ignore_ascii_case("CRS84") || c == "4326";
        }
    }
    false
}

fn col_idx_ci(name_to_idx: &HashMap<String, usize>, candidates: &[String]) -> Option<usize> {
    for c in candidates {
        if let Some(&idx) = name_to_idx.get(&c.to_ascii_lowercase()) {
            return Some(idx);
        }
    }
    None
}

fn arrow_opt_f64(arr: Option<&ArrayRef>, row: usize) -> Option<f64> {
    let a = arr?;
    if a.is_null(row) {
        return None;
    }
    let v = if let Some(f) = a.as_any().downcast_ref::<Float64Array>() {
        f.value(row)
    } else if let Some(f) = a.as_any().downcast_ref::<Float32Array>() {
        f.value(row) as f64
    } else if let Some(i) = a.as_any().downcast_ref::<Int64Array>() {
        i.value(row) as f64
    } else {
        a.as_any().downcast_ref::<Int32Array>()?.value(row) as f64
    };
    (v.is_finite() && v > -9000.0 && v < 9000.0).then_some(v)
}

fn arrow_opt_u16(arr: Option<&ArrayRef>, row: usize) -> u16 {
    let Some(a) = arr else {
        return 0;
    };
    if a.is_null(row) {
        return 0;
    }
    let v: i64 = if let Some(i) = a.as_any().downcast_ref::<Int64Array>() {
        i.value(row)
    } else if let Some(i) = a.as_any().downcast_ref::<Int32Array>() {
        i.value(row) as i64
    } else if let Some(i) = a.as_any().downcast_ref::<Int16Array>() {
        i.value(row) as i64
    } else if let Some(i) = a.as_any().downcast_ref::<UInt32Array>() {
        i.value(row) as i64
    } else if let Some(i) = a.as_any().downcast_ref::<UInt16Array>() {
        i.value(row) as i64
    } else if let Some(i) = a.as_any().downcast_ref::<UInt64Array>() {
        i.value(row) as i64
    } else {
        0
    };
    v.clamp(0, u16::MAX as i64) as u16
}

fn arrow_opt_str(arr: Option<&ArrayRef>, row: usize) -> String {
    let Some(a) = arr else {
        return String::new();
    };
    if a.is_null(row) {
        return String::new();
    }
    if let Some(s) = a.as_any().downcast_ref::<StringArray>() {
        s.value(row).to_string()
    } else if let Some(s) = a.as_any().downcast_ref::<LargeStringArray>() {
        s.value(row).to_string()
    } else {
        String::new()
    }
}

pub(crate) struct NativeParquetSource {
    pub(crate) path: PathBuf,
    pub(crate) kind: LayerKind,
    pub(crate) bounds_4326: GeoBounds,
    geom_col: String,
    row_group_bounds: Vec<Option<GeoBounds>>,
}

impl NativeParquetSource {
    pub(crate) fn open(path: &Path) -> Result<Option<Self>> {
        let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
        let Some(geo_raw) = builder.schema().metadata().get("geo") else {
            return Ok(None);
        };
        let geo: serde_json::Value = serde_json::from_str(geo_raw)?;
        let geom_col = geo
            .get("primary_column")
            .and_then(|v| v.as_str())
            .unwrap_or("geometry")
            .to_string();
        let col_meta = geo.get("columns").and_then(|c| c.get(&geom_col));
        let encoding = col_meta
            .and_then(|c| c.get("encoding"))
            .and_then(|v| v.as_str())
            .unwrap_or("WKB");
        if !encoding.eq_ignore_ascii_case("WKB") {
            return Ok(None);
        }
        if !is_geographic_geoparquet_crs(col_meta.and_then(|c| c.get("crs"))) {
            return Ok(None);
        }

        let pq_meta = builder.metadata();
        let schema_descr = pq_meta.file_metadata().schema_descr();
        let mut col_paths: HashMap<String, usize> = HashMap::new();
        for (i, col) in schema_descr.columns().iter().enumerate() {
            col_paths.insert(col.path().string().to_ascii_lowercase(), i);
        }
        let bbox_cols = (
            col_paths.get("bbox.xmin").copied(),
            col_paths.get("bbox.ymin").copied(),
            col_paths.get("bbox.xmax").copied(),
            col_paths.get("bbox.ymax").copied(),
        );

        let mut row_group_bounds = Vec::with_capacity(pq_meta.num_row_groups());
        let mut agg = GeoBounds::new(
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for rg in pq_meta.row_groups() {
            let rg_b = match bbox_cols {
                (Some(ix0), Some(iy0), Some(ix1), Some(iy1)) => {
                    let stat_f64 = |idx: usize, is_max: bool| -> Option<f64> {
                        match rg.column(idx).statistics()? {
                            Statistics::Double(s) => {
                                Some(if is_max { *s.max_opt()? } else { *s.min_opt()? })
                            }
                            Statistics::Float(s) => {
                                Some(if is_max { *s.max_opt()? } else { *s.min_opt()? } as f64)
                            }
                            _ => None,
                        }
                    };
                    match (
                        stat_f64(ix0, false),
                        stat_f64(iy0, false),
                        stat_f64(ix1, true),
                        stat_f64(iy1, true),
                    ) {
                        (Some(w), Some(s), Some(e), Some(n)) => {
                            let b = GeoBounds::new(w, s, e, n);
                            agg.west = agg.west.min(w);
                            agg.south = agg.south.min(s);
                            agg.east = agg.east.max(e);
                            agg.north = agg.north.max(n);
                            Some(b)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            row_group_bounds.push(rg_b);
        }

        let bounds_4326 = col_meta
            .and_then(|c| c.get("bbox"))
            .and_then(|b| b.as_array())
            .and_then(|a| {
                if a.len() >= 6 {
                    Some(GeoBounds::new(
                        a[0].as_f64()?,
                        a[1].as_f64()?,
                        a[3].as_f64()?,
                        a[4].as_f64()?,
                    ))
                } else if a.len() >= 4 {
                    Some(GeoBounds::new(
                        a[0].as_f64()?,
                        a[1].as_f64()?,
                        a[2].as_f64()?,
                        a[3].as_f64()?,
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                if agg.west.is_finite() {
                    agg
                } else {
                    GeoBounds::new(-180.0, -90.0, 180.0, 90.0)
                }
            });

        Ok(Some(Self {
            path: path.to_path_buf(),
            kind: LayerKind::from_path(path),
            bounds_4326,
            geom_col,
            row_group_bounds,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_macro_cell(
        &self,
        mc: TileCoord,
        clip_bbox: Option<GeoBounds>,
        geoid: Option<&GeoidModel>,
        vertical_shift: f64,
        skirt_depth_m: f64,
        field_map: &VectorFieldMap,
        dem: Option<&DemSampler>,
        drape_opts: crate::tiles3d::drape_mesh::DrapeSurfaceOptions,
        out: &mut Vec<BuildingFeature>,
    ) -> Result<()> {
        let mc_b = mc.bounds();
        let query_b = if let Some(b) = clip_bbox {
            let w = mc_b.west.max(b.west);
            let s = mc_b.south.max(b.south);
            let e = mc_b.east.min(b.east);
            let n = mc_b.north.min(b.north);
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

        let matching_rgs: Vec<usize> = self
            .row_group_bounds
            .iter()
            .enumerate()
            .filter_map(|(i, opt_b)| match opt_b {
                Some(b) if !b.intersects(&query_b) => None,
                _ => Some(i),
            })
            .collect();
        if matching_rgs.is_empty() {
            return Ok(());
        }

        let probe = ParquetRecordBatchReaderBuilder::try_new(File::open(&self.path)?)?;
        let arrow_schema = probe.schema().clone();
        let pq_schema = probe.parquet_schema();
        let mut root_idx: HashMap<String, usize> = HashMap::new();
        for (i, f) in arrow_schema.fields().iter().enumerate() {
            root_idx.insert(f.name().to_ascii_lowercase(), i);
        }
        let Some(&geom_root_idx) = root_idx.get(&self.geom_col.to_ascii_lowercase()) else {
            return Err(anyhow!(
                "GeoParquet '{}' missing geometry column '{}'",
                self.path.display(),
                self.geom_col
            ));
        };

        let i_h = col_idx_ci(&root_idx, &field_map.height);
        let i_smin = col_idx_ci(&root_idx, &field_map.ground_min);
        let i_smax = col_idx_ci(&root_idx, &field_map.ground_max);
        let i_tmin = col_idx_ci(&root_idx, &field_map.roof_min);
        let i_tmax = col_idx_ci(&root_idx, &field_map.roof_max);
        let i_usage = col_idx_ci(&root_idx, &field_map.usage);
        let i_nat = col_idx_ci(&root_idx, &field_map.nature);
        let i_natd = col_idx_ci(&root_idx, &field_map.nature_detail);
        let i_name = col_idx_ci(&root_idx, &field_map.name);
        let i_rmat = col_idx_ci(&root_idx, &field_map.roof_material);
        let i_wmat = col_idx_ci(&root_idx, &field_map.wall_material);
        let i_fl = col_idx_ci(&root_idx, &field_map.floors);
        let i_yr = col_idx_ci(&root_idx, &field_map.year);

        let mut needed_roots: Vec<usize> = [
            Some(geom_root_idx),
            i_h,
            i_smin,
            i_smax,
            i_tmin,
            i_tmax,
            i_usage,
            i_nat,
            i_natd,
            i_name,
            i_rmat,
            i_wmat,
            i_fl,
            i_yr,
        ]
        .into_iter()
        .flatten()
        .collect();
        needed_roots.sort_unstable();
        needed_roots.dedup();
        let mask = ProjectionMask::roots(pq_schema, needed_roots);
        let lookup_name = |opt_root: Option<usize>| -> Option<String> {
            opt_root.map(|idx| arrow_schema.field(idx).name().clone())
        };
        let col_names = (
            arrow_schema.field(geom_root_idx).name().clone(),
            lookup_name(i_h),
            lookup_name(i_smin),
            lookup_name(i_smax),
            lookup_name(i_tmin),
            lookup_name(i_tmax),
            lookup_name(i_usage),
            lookup_name(i_nat),
            lookup_name(i_natd),
            lookup_name(i_name),
            lookup_name(i_rmat),
            lookup_name(i_wmat),
            lookup_name(i_fl),
            lookup_name(i_yr),
        );

        let dem_path = dem.map(|d| d.path());
        let per_rg: Result<Vec<Vec<BuildingFeature>>> = matching_rgs
            .par_iter()
            .map_init(
                || dem_path.and_then(|p| DemSampler::open(p).ok()),
                |local_dem, &rg_idx| {
                    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&self.path)?)?
                        .with_projection(mask.clone())
                        .with_row_groups(vec![rg_idx])
                        .with_batch_size(8192)
                        .build()?;
                    let mut local_out = Vec::new();
                    let mut geoms = RawGeoms::default();
                    for batch_res in reader {
                        let batch = batch_res?;
                        let g_col = batch
                            .column_by_name(&col_names.0)
                            .ok_or_else(|| anyhow!("Missing projected geometry column"))?;
                        let c_h = col_names.1.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_smin = col_names.2.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_smax = col_names.3.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_tmin = col_names.4.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_tmax = col_names.5.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_usage = col_names.6.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_nat = col_names.7.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_natd = col_names.8.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_name = col_names.9.as_deref().and_then(|n| batch.column_by_name(n));
                        let c_rmat = col_names
                            .10
                            .as_deref()
                            .and_then(|n| batch.column_by_name(n));
                        let c_wmat = col_names
                            .11
                            .as_deref()
                            .and_then(|n| batch.column_by_name(n));
                        let c_fl = col_names
                            .12
                            .as_deref()
                            .and_then(|n| batch.column_by_name(n));
                        let c_yr = col_names
                            .13
                            .as_deref()
                            .and_then(|n| batch.column_by_name(n));

                        let bin_arr = g_col.as_any().downcast_ref::<BinaryArray>();
                        let lbin_arr = g_col.as_any().downcast_ref::<LargeBinaryArray>();
                        for row in 0..batch.num_rows() {
                            if g_col.is_null(row) {
                                continue;
                            }
                            let wkb = if let Some(b) = bin_arr {
                                b.value(row)
                            } else if let Some(b) = lbin_arr {
                                b.value(row)
                            } else {
                                continue;
                            };
                            geoms.clear();
                            if !parse_wkb_into(wkb, &mut geoms) {
                                continue;
                            }
                            let raw_date = arrow_opt_str(c_yr, row);
                            let year = if raw_date.len() >= 4 {
                                raw_date[..4].to_string()
                            } else {
                                String::new()
                            };
                            let attrs = RawAttrs {
                                hauteur: arrow_opt_f64(c_h, row),
                                floors: arrow_opt_u16(c_fl, row),
                                sol_min: arrow_opt_f64(c_smin, row),
                                sol_max: arrow_opt_f64(c_smax, row),
                                toit_min: arrow_opt_f64(c_tmin, row),
                                toit_max: arrow_opt_f64(c_tmax, row),
                                usage: arrow_opt_str(c_usage, row),
                                nature: arrow_opt_str(c_nat, row),
                                nature_det: arrow_opt_str(c_natd, row),
                                name: arrow_opt_str(c_name, row),
                                roof_mat: arrow_opt_str(c_rmat, row),
                                wall_mat: arrow_opt_str(c_wmat, row),
                                year,
                            };
                            emit_raw_feature_into(
                                self.kind,
                                &attrs,
                                &mut geoms,
                                mc,
                                clip_bbox,
                                geoid,
                                vertical_shift,
                                skirt_depth_m,
                                local_dem.as_ref(),
                                drape_opts,
                                &mut local_out,
                            );
                        }
                    }
                    Ok(local_out)
                },
            )
            .collect();

        for chunk in per_rg? {
            out.extend(chunk);
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------- FlatGeobuf Native Source

struct FgbPropCollector<'a> {
    field_map: &'a VectorFieldMap,
    attrs: RawAttrs,
}

impl PropertyProcessor for FgbPropCollector<'_> {
    fn property(
        &mut self,
        _idx: usize,
        name: &str,
        value: &ColumnValue,
    ) -> geozero::error::Result<bool> {
        let lc = name.to_ascii_lowercase();
        let as_f64 = || -> Option<f64> {
            let v = match *value {
                ColumnValue::Double(d) => d,
                ColumnValue::Float(f) => f as f64,
                ColumnValue::Int(i) => i as f64,
                ColumnValue::Long(l) => l as f64,
                ColumnValue::Short(s) => s as f64,
                _ => return None,
            };
            (v.is_finite() && v > -9000.0 && v < 9000.0).then_some(v)
        };
        let as_str = || -> String {
            match value {
                ColumnValue::String(s) => (*s).to_string(),
                _ => String::new(),
            }
        };
        let matches_any = |list: &[String]| list.iter().any(|k| k.eq_ignore_ascii_case(&lc));
        if matches_any(&self.field_map.height) {
            self.attrs.hauteur = as_f64();
        } else if matches_any(&self.field_map.ground_min) {
            self.attrs.sol_min = as_f64();
        } else if matches_any(&self.field_map.ground_max) {
            self.attrs.sol_max = as_f64();
        } else if matches_any(&self.field_map.roof_min) {
            self.attrs.toit_min = as_f64();
        } else if matches_any(&self.field_map.roof_max) {
            self.attrs.toit_max = as_f64();
        } else if matches_any(&self.field_map.usage) {
            if self.attrs.usage.is_empty() {
                self.attrs.usage = as_str();
            }
        } else if matches_any(&self.field_map.nature) {
            if self.attrs.nature.is_empty() {
                self.attrs.nature = as_str();
            }
        } else if matches_any(&self.field_map.nature_detail) {
            if self.attrs.nature_det.is_empty() {
                self.attrs.nature_det = as_str();
            }
        } else if matches_any(&self.field_map.name) {
            if self.attrs.name.is_empty() {
                self.attrs.name = as_str();
            }
        } else if matches_any(&self.field_map.roof_material) {
            if self.attrs.roof_mat.is_empty() {
                self.attrs.roof_mat = as_str();
            }
        } else if matches_any(&self.field_map.wall_material) {
            if self.attrs.wall_mat.is_empty() {
                self.attrs.wall_mat = as_str();
            }
        } else if matches_any(&self.field_map.floors) {
            let v: i64 = match *value {
                ColumnValue::Int(i) => i as i64,
                ColumnValue::Long(l) => l,
                ColumnValue::Short(s) => s as i64,
                _ => 0,
            };
            self.attrs.floors = v.clamp(0, u16::MAX as i64) as u16;
        } else if matches_any(&self.field_map.year) && self.attrs.year.is_empty() {
            let raw = as_str();
            if raw.len() >= 4 {
                self.attrs.year = raw[..4].to_string();
            }
        }
        Ok(false)
    }
}

pub(crate) struct NativeFgbSource {
    pub(crate) path: PathBuf,
    pub(crate) kind: LayerKind,
    pub(crate) bounds_4326: GeoBounds,
}

impl NativeFgbSource {
    pub(crate) fn open(path: &Path) -> Result<Option<Self>> {
        let mut reader = BufReader::new(File::open(path)?);
        let fgb = FgbReader::open(&mut reader)?;
        let header = fgb.header();
        if let Some(crs) = header.crs() {
            let code = crs.code();
            if code != 0 && code != 4326 {
                return Ok(None); // Projected FGB -> fall back to OGR
            }
        }
        let bounds_4326 = if let Some(env) = header.envelope() {
            let vec: Vec<f64> = env.iter().collect();
            if vec.len() >= 4 && vec[0].is_finite() && vec[2] >= vec[0] {
                GeoBounds::new(vec[0], vec[1], vec[2], vec[3])
            } else {
                GeoBounds::new(-180.0, -90.0, 180.0, 90.0)
            }
        } else {
            GeoBounds::new(-180.0, -90.0, 180.0, 90.0)
        };
        Ok(Some(Self {
            path: path.to_path_buf(),
            kind: LayerKind::from_path(path),
            bounds_4326,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_macro_cell(
        &self,
        mc: TileCoord,
        clip_bbox: Option<GeoBounds>,
        geoid: Option<&GeoidModel>,
        vertical_shift: f64,
        skirt_depth_m: f64,
        field_map: &VectorFieldMap,
        dem: Option<&DemSampler>,
        drape_opts: crate::tiles3d::drape_mesh::DrapeSurfaceOptions,
        out: &mut Vec<BuildingFeature>,
    ) -> Result<()> {
        let mc_b = mc.bounds();
        let query_b = if let Some(b) = clip_bbox {
            let w = mc_b.west.max(b.west);
            let s = mc_b.south.max(b.south);
            let e = mc_b.east.min(b.east);
            let n = mc_b.north.min(b.north);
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

        let mut reader = BufReader::new(File::open(&self.path)?);
        let fgb = FgbReader::open(&mut reader)?;
        let mut iter = fgb.select_bbox(query_b.west, query_b.south, query_b.east, query_b.north)?;
        let mut geoms = RawGeoms::default();
        while let Some(feat) = iter.next()? {
            geoms.clear();
            let mut props = FgbPropCollector {
                field_map,
                attrs: RawAttrs::default(),
            };
            feat.process_properties(&mut props)?;
            feat.process_geom(&mut geoms)?;
            emit_raw_feature_into(
                self.kind,
                &props.attrs,
                &mut geoms,
                mc,
                clip_bbox,
                geoid,
                vertical_shift,
                skirt_depth_m,
                dem,
                drape_opts,
                out,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wkb_parser_handles_polygon_z_and_linestring_z() {
        // WKB PolygonZ (type 1003, LE), 1 ring of 4 points at Z=120.0
        let mut wkb = Vec::new();
        wkb.push(1u8); // LE
        wkb.extend_from_slice(&1003u32.to_le_bytes()); // PolygonZ
        wkb.extend_from_slice(&1u32.to_le_bytes()); // 1 ring
        wkb.extend_from_slice(&4u32.to_le_bytes()); // 4 pts
        for (x, y) in [
            (2.0_f64, 48.0_f64),
            (2.001_f64, 48.0_f64),
            (2.001_f64, 48.001_f64),
            (2.0_f64, 48.0_f64),
        ] {
            wkb.extend_from_slice(&x.to_le_bytes());
            wkb.extend_from_slice(&y.to_le_bytes());
            wkb.extend_from_slice(&120.0f64.to_le_bytes());
        }
        let mut geoms = RawGeoms::default();
        assert!(parse_wkb_into(&wkb, &mut geoms));
        assert_eq!(geoms.polys.len(), 1);
        assert_eq!(geoms.polys[0][0].len(), 3);
        assert_eq!(geoms.z_cnt, 4);
        assert!(((geoms.z_sum / geoms.z_cnt as f64) - 120.0).abs() < 1e-9);
    }
}
