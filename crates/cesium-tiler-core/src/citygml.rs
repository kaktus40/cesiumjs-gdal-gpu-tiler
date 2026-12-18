//! Native CityGML 2.0 / 3.0 (`.gml` / `.citygml`) LoD2/LoD3 semantic
//! building ingestion into OGC 3D Tiles 1.1 `.glb` pyramids with
//! `EXT_mesh_features` and `EXT_structural_metadata`.
//!
//! Role in the pipeline: parses `<bldg:Building>` elements and their typed
//! boundary surfaces (`RoofSurface`, `WallSurface`, `GroundSurface`,
//! `ClosureSurface`) using `roxmltree`, triangulates 3D `gml:posList` rings,
//! assigns semantic surface colors, and emits `.glb` tiles carrying
//! per-building/per-surface metadata (`gml_id`, `surface_type`, `function`,
//! `measured_height`) without requiring 3DCityDB or Cesium ion.

use crate::ellipsoid::geodetic_to_ecef;
use crate::gdal_io::DemMetadata;
use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{bail, Context, Result};
use roxmltree::{Document, Node};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Semantic CityGML boundary surface classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceKind {
    /// Roof surface (`bldg:RoofSurface`).
    Roof,
    /// Exterior wall surface (`bldg:WallSurface`).
    Wall,
    /// Ground slab (`bldg:GroundSurface`).
    Ground,
    /// Closure or generic boundary surface.
    Other,
}

impl SurfaceKind {
    /// Return the human-readable semantic label stored in `EXT_structural_metadata`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Roof => "RoofSurface",
            Self::Wall => "WallSurface",
            Self::Ground => "GroundSurface",
            Self::Other => "ClosureSurface",
        }
    }

    /// Default linear RGBA color for visual differentiation in 3D viewers.
    pub fn color_rgba(self) -> [u8; 4] {
        match self {
            Self::Roof => [178, 84, 64, 255],
            Self::Wall => [232, 224, 210, 255],
            Self::Ground => [92, 96, 104, 255],
            Self::Other => [180, 190, 200, 255],
        }
    }
}

/// One parsed CityGML 3D polygon ring with semantic classification.
#[derive(Debug, Clone)]
pub struct CityGmlPolygon {
    /// Semantic surface type.
    pub surface: SurfaceKind,
    /// Exterior ring vertices as `(lon_deg, lat_deg, alt_m)`.
    pub ring: Vec<[f64; 3]>,
}

/// One parsed CityGML `<Building>` with its semantic metadata and 3D surfaces.
#[derive(Debug, Clone)]
pub struct CityGmlBuilding {
    /// `gml:id` identifier.
    pub gml_id: String,
    /// CityGML `function` or `usage` code/text.
    pub function: String,
    /// Declared `measuredHeight` in meters (or computed height span).
    pub measured_height: f32,
    /// All semantic 3D boundary polygons belonging to this building.
    pub polygons: Vec<CityGmlPolygon>,
}

/// Configuration for [`build_citygml_tileset`].
#[derive(Debug, Clone)]
pub struct CityGmlConfig {
    /// Input `.gml` or `.citygml` file (WGS84 `lon lat alt` by default, or projected CRS with `source_srs` / `srsName`).
    pub input: PathBuf,
    /// Output static directory (`tileset.json` + `{z}/{x}/{y}.glb`).
    pub output: PathBuf,
    /// Quadtree zoom level used to partition building tiles (default: `17`).
    pub leaf_zoom: u8,
    /// Optional vertical offset in meters added to parsed Z coordinates (default: `0.0`).
    pub vertical_shift: f64,
    /// Optional source CRS (e.g. `EPSG:2154`, `EPSG:25832`). When `None`, auto-detects XML `srsName` if present.
    pub source_srs: Option<String>,
}

impl Default for CityGmlConfig {
    fn default() -> Self {
        Self {
            input: PathBuf::new(),
            output: PathBuf::from("./output/citygml"),
            leaf_zoom: 17,
            vertical_shift: 0.0,
            source_srs: None,
        }
    }
}

/// Summary metrics returned by [`build_citygml_tileset`].
#[derive(Debug, Clone)]
pub struct CityGmlStats {
    /// Number of `<Building>` features parsed.
    pub buildings: usize,
    /// Number of semantic 3D polygons triangulated.
    pub polygons: usize,
    /// Number of `.glb` tiles emitted.
    pub tiles_written: usize,
    /// Total `.glb` bytes written.
    pub total_glb_bytes: usize,
}

fn enu_basis(lon_deg: f64, lat_deg: f64) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let lam = lon_deg.to_radians();
    let phi = lat_deg.to_radians();
    let (sl, cl) = lam.sin_cos();
    let (sp, cp) = phi.sin_cos();
    (
        [-sl, cl, 0.0],
        [-sp * cl, -sp * sl, cp],
        [cp * cl, cp * sl, sp],
    )
}

fn enu_to_ecef_mat4(lon_deg: f64, lat_deg: f64, origin_ecef: [f64; 3]) -> [f64; 16] {
    let (east, north, up) = enu_basis(lon_deg, lat_deg);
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
        origin_ecef[0],
        origin_ecef[1],
        origin_ecef[2],
        1.0,
    ]
}

fn parse_pos_list(text: &str, vertical_shift: f64) -> Vec<[f64; 3]> {
    let nums: Vec<f64> = text
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    let mut ring = Vec::with_capacity(nums.len() / 3);
    for chunk in nums.as_chunks::<3>().0 {
        ring.push([chunk[0], chunk[1], chunk[2] + vertical_shift]);
    }
    if ring.len() >= 2 && ring.first() == ring.last() {
        ring.pop();
    }
    ring
}

fn collect_polygons_recursive(
    node: Node<'_, '_>,
    current_kind: SurfaceKind,
    vertical_shift: f64,
    out: &mut Vec<CityGmlPolygon>,
) {
    let name = node.tag_name().name();
    let kind = match name {
        "RoofSurface" => SurfaceKind::Roof,
        "WallSurface" => SurfaceKind::Wall,
        "GroundSurface" => SurfaceKind::Ground,
        "ClosureSurface" => SurfaceKind::Other,
        _ => current_kind,
    };

    if name == "posList" {
        if let Some(txt) = node.text() {
            let ring = parse_pos_list(txt, vertical_shift);
            if ring.len() >= 3 {
                out.push(CityGmlPolygon {
                    surface: kind,
                    ring,
                });
            }
        }
        return;
    }

    for child in node.children().filter(|c| c.is_element()) {
        collect_polygons_recursive(child, kind, vertical_shift, out);
    }
}

/// Parse CityGML 2.0/3.0 `<Building>` features from XML text.
pub fn parse_citygml_str(xml: &str, vertical_shift: f64) -> Result<Vec<CityGmlBuilding>> {
    let doc = Document::parse(xml).context("Malformed CityGML XML")?;
    let mut buildings = Vec::new();
    for node in doc.descendants().filter(|n| n.is_element()) {
        if node.tag_name().name() != "Building" {
            continue;
        }
        let gml_id = node
            .attribute("id")
            .or_else(|| {
                node.attributes()
                    .find(|a| a.name() == "id")
                    .map(|a| a.value())
            })
            .unwrap_or("building")
            .to_string();

        let mut function = String::from("building");
        let mut measured_height = 0.0f32;
        for child in node.children().filter(|c| c.is_element()) {
            match child.tag_name().name() {
                "function" | "usage" => {
                    if let Some(t) = child.text() {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            function = trimmed.to_string();
                        }
                    }
                }
                "measuredHeight" => {
                    if let Some(t) = child.text() {
                        if let Ok(h) = t.trim().parse::<f32>() {
                            measured_height = h;
                        }
                    }
                }
                _ => {}
            }
        }

        let mut polygons = Vec::new();
        collect_polygons_recursive(node, SurfaceKind::Wall, vertical_shift, &mut polygons);
        if polygons.is_empty() {
            continue;
        }
        if measured_height <= 0.0 {
            let mut min_z = f64::INFINITY;
            let mut max_z = f64::NEG_INFINITY;
            for p in &polygons {
                for &pt in &p.ring {
                    min_z = min_z.min(pt[2]);
                    max_z = max_z.max(pt[2]);
                }
            }
            if min_z.is_finite() && max_z.is_finite() {
                measured_height = (max_z - min_z).max(0.0) as f32;
            }
        }
        buildings.push(CityGmlBuilding {
            gml_id,
            function,
            measured_height,
            polygons,
        });
    }
    Ok(buildings)
}

fn building_anchor(b: &CityGmlBuilding) -> [f64; 3] {
    let mut sum = [0.0f64; 3];
    let mut cnt = 0usize;
    for p in &b.polygons {
        for &pt in &p.ring {
            sum[0] += pt[0];
            sum[1] += pt[1];
            sum[2] += pt[2];
            cnt += 1;
        }
    }
    if cnt == 0 {
        [0.0; 3]
    } else {
        let inv = 1.0 / cnt as f64;
        [sum[0] * inv, sum[1] * inv, sum[2] * inv]
    }
}

fn compute_normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> [f32; 3] {
    let ux = b[0] - a[0];
    let uy = b[1] - a[1];
    let uz = b[2] - a[2];
    let vx = c[0] - a[0];
    let vy = c[1] - a[1];
    let vz = c[2] - a[2];
    let nx = uy * vz - uz * vy;
    let ny = uz * vx - ux * vz;
    let nz = ux * vy - uy * vx;
    let len = (nx * nx + ny * ny + nz * nz).sqrt();
    if len > 1e-8 {
        [nx / len, ny / len, nz / len]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Encode a tile of CityGML buildings into a `.glb` with `EXT_mesh_features`
/// and `EXT_structural_metadata` (`gml_id`, `surface_type`, `function`, `measured_height`).
pub fn encode_citygml_glb(
    buildings: &[&CityGmlBuilding],
    center_lon: f64,
    center_lat: f64,
    center_ecef: [f64; 3],
) -> Result<Vec<u8>> {
    if buildings.is_empty() {
        bail!("Cannot encode empty CityGML GLB");
    }
    let (east, north, up) = enu_basis(center_lon, center_lat);

    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut colors: Vec<[u8; 4]> = Vec::new();
    let mut feature_ids: Vec<u16> = Vec::new();
    let mut indices: Vec<u32> = Vec::new();

    // Property table rows (one row per semantic surface)
    let mut row_gml_id: Vec<String> = Vec::new();
    let mut row_surface: Vec<String> = Vec::new();
    let mut row_function: Vec<String> = Vec::new();
    let mut row_height: Vec<f32> = Vec::new();

    for b in buildings {
        for poly in &b.polygons {
            if poly.ring.len() < 3 {
                continue;
            }
            let fid = row_gml_id.len() as u16;
            row_gml_id.push(b.gml_id.clone());
            row_surface.push(poly.surface.as_str().to_string());
            row_function.push(b.function.clone());
            row_height.push(b.measured_height);

            let local_pts: Vec<[f32; 3]> = poly
                .ring
                .iter()
                .map(|&[lon, lat, alt]| {
                    let p = geodetic_to_ecef(lon, lat, alt);
                    let dx = p[0] - center_ecef[0];
                    let dy = p[1] - center_ecef[1];
                    let dz = p[2] - center_ecef[2];
                    [
                        (dx * east[0] + dy * east[1] + dz * east[2]) as f32,
                        (dx * up[0] + dy * up[1] + dz * up[2]) as f32,
                        -(dx * north[0] + dy * north[1] + dz * north[2]) as f32,
                    ]
                })
                .collect();

            let nrm = compute_normal(local_pts[0], local_pts[1], local_pts[2]);
            let rgba = poly.surface.color_rgba();
            let base = positions.len() as u32;
            for pt in &local_pts {
                positions.push(*pt);
                normals.push(nrm);
                colors.push(rgba);
                feature_ids.push(fid);
            }
            for k in 1..(local_pts.len() - 1) {
                indices.push(base);
                indices.push(base + k as u32);
                indices.push(base + k as u32 + 1);
            }
        }
    }

    if positions.is_empty() {
        bail!("No valid CityGML triangles in tile");
    }

    let n_verts = positions.len();
    let n_rows = row_gml_id.len();
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut bin = Vec::with_capacity(n_verts * 34 + indices.len() * 4 + n_rows * 48);

    let off_pos = bin.len();
    for &p in &positions {
        for c in 0..3 {
            pmin[c] = pmin[c].min(p[c]);
            pmax[c] = pmax[c].max(p[c]);
            bin.extend_from_slice(&p[c].to_le_bytes());
        }
    }
    let len_pos = bin.len() - off_pos;

    let off_nrm = bin.len();
    for &nrm in &normals {
        for v in &nrm {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    let len_nrm = bin.len() - off_nrm;

    let off_col = bin.len();
    for &c in &colors {
        bin.extend_from_slice(&c);
    }
    let len_col = bin.len() - off_col;

    let off_fid = bin.len();
    for &f in &feature_ids {
        bin.extend_from_slice(&f.to_le_bytes());
    }
    let len_fid = bin.len() - off_fid;
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let off_idx = bin.len();
    for &idx in &indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    let len_idx = bin.len() - off_idx;

    // Pack STRING columns for EXT_structural_metadata
    let mut pack_strings = |vals: &[String]| -> (usize, usize, usize, usize) {
        let off_str = bin.len();
        let mut offsets = Vec::with_capacity(vals.len() + 1);
        offsets.push(0u32);
        for s in vals {
            bin.extend_from_slice(s.as_bytes());
            offsets.push((bin.len() - off_str) as u32);
        }
        let len_str = bin.len() - off_str;
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let off_offsets = bin.len();
        for o in &offsets {
            bin.extend_from_slice(&o.to_le_bytes());
        }
        let len_offsets = bin.len() - off_offsets;
        (off_str, len_str, off_offsets, len_offsets)
    };

    let (id_off, id_len, id_o_off, id_o_len) = pack_strings(&row_gml_id);
    let (sf_off, sf_len, sf_o_off, sf_o_len) = pack_strings(&row_surface);
    let (fn_off, fn_len, fn_o_off, fn_o_len) = pack_strings(&row_function);

    let off_h = bin.len();
    for &h in &row_height {
        bin.extend_from_slice(&h.to_le_bytes());
    }
    let len_h = bin.len() - off_h;

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-citygml" },
        "extensionsUsed": ["EXT_mesh_features", "EXT_structural_metadata"],
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": "citygml_schema",
                    "classes": {
                        "citygml_surface": {
                            "properties": {
                                "gml_id": { "type": "STRING" },
                                "surface_type": { "type": "STRING" },
                                "function": { "type": "STRING" },
                                "measured_height": { "type": "SCALAR", "componentType": "FLOAT32" }
                            }
                        }
                    }
                },
                "propertyTables": [{
                    "name": "citygml_surfaces",
                    "class": "citygml_surface",
                    "count": n_rows,
                    "properties": {
                        "gml_id": { "values": 5, "stringOffsets": 6 },
                        "surface_type": { "values": 7, "stringOffsets": 8 },
                        "function": { "values": 9, "stringOffsets": 10 },
                        "measured_height": { "values": 11 }
                    }
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "materials": [{
            "pbrMetallicRoughness": { "metallicFactor": 0.0, "roughnessFactor": 0.85 },
            "doubleSided": true
        }],
        "meshes": [{
            "primitives": [{
                "mode": 4,
                "attributes": {
                    "POSITION": 0,
                    "NORMAL": 1,
                    "COLOR_0": 2,
                    "_FEATURE_ID_0": 3
                },
                "indices": 4,
                "material": 0,
                "extensions": {
                    "EXT_mesh_features": {
                        "featureIds": [{
                            "featureCount": n_rows,
                            "attribute": 0,
                            "propertyTable": 0
                        }]
                    }
                }
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": off_pos, "byteLength": len_pos, "target": 34962 },
            { "buffer": 0, "byteOffset": off_nrm, "byteLength": len_nrm, "target": 34962 },
            { "buffer": 0, "byteOffset": off_col, "byteLength": len_col, "target": 34962 },
            { "buffer": 0, "byteOffset": off_fid, "byteLength": len_fid, "target": 34962 },
            { "buffer": 0, "byteOffset": off_idx, "byteLength": len_idx, "target": 34963 },
            { "buffer": 0, "byteOffset": id_off, "byteLength": id_len },
            { "buffer": 0, "byteOffset": id_o_off, "byteLength": id_o_len },
            { "buffer": 0, "byteOffset": sf_off, "byteLength": sf_len },
            { "buffer": 0, "byteOffset": sf_o_off, "byteLength": sf_o_len },
            { "buffer": 0, "byteOffset": fn_off, "byteLength": fn_len },
            { "buffer": 0, "byteOffset": fn_o_off, "byteLength": fn_o_len },
            { "buffer": 0, "byteOffset": off_h, "byteLength": len_h }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": n_verts, "type": "VEC3", "min": pmin, "max": pmax },
            { "bufferView": 1, "componentType": 5126, "count": n_verts, "type": "VEC3" },
            { "bufferView": 2, "componentType": 5121, "normalized": true, "count": n_verts, "type": "VEC4" },
            { "bufferView": 3, "componentType": 5123, "count": n_verts, "type": "SCALAR" },
            { "bufferView": 4, "componentType": 5125, "count": indices.len(), "type": "SCALAR" }
        ]
    });

    let mut json_bytes = serde_json::to_vec(&gltf)?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(&0x46546C67u32.to_le_bytes());
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);
    Ok(glb)
}

fn detect_citygml_srs(xml: &str) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    for node in doc.descendants() {
        if let Some(srs) = node.attribute("srsName") {
            let trimmed = srs.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_wgs84_lonlat_srs(srs: &str) -> bool {
    let s = srs.trim();
    s.eq_ignore_ascii_case("EPSG:4326")
        || s.eq_ignore_ascii_case("OGC:CRS84")
        || s.eq_ignore_ascii_case("CRS:84")
        || s.ends_with(":4326")
        || s.ends_with("CRS84")
}

/// Convert a CityGML `.gml`/`.citygml` file into an OGC 3D Tiles 1.1 directory.
pub fn build_citygml_tileset(cfg: &CityGmlConfig) -> Result<CityGmlStats> {
    let xml = std::fs::read_to_string(&cfg.input)
        .with_context(|| format!("Cannot read CityGML '{}'", cfg.input.display()))?;
    let mut buildings = parse_citygml_str(&xml, cfg.vertical_shift)?;
    if buildings.is_empty() {
        bail!(
            "No valid CityGML <Building> elements found in '{}'",
            cfg.input.display()
        );
    }

    if let Some(srs) = cfg
        .source_srs
        .clone()
        .or_else(|| detect_citygml_srs(&xml))
        .filter(|s| !is_wgs84_lonlat_srs(s))
    {
        for b in &mut buildings {
            for p in &mut b.polygons {
                DemMetadata::reproject_xyz_to_4326(&srs, &mut p.ring)?;
            }
        }
    }

    let z = cfg.leaf_zoom.clamp(10, 20);
    let mut by_tile: BTreeMap<TileCoord, Vec<&CityGmlBuilding>> = BTreeMap::new();
    let mut g_bounds = GeoBounds {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };
    let mut g_min_h = f64::INFINITY;
    let mut g_max_h = f64::NEG_INFINITY;
    let mut poly_count = 0usize;

    for b in &buildings {
        poly_count += b.polygons.len();
        for p in &b.polygons {
            for &pt in &p.ring {
                g_bounds.west = g_bounds.west.min(pt[0]);
                g_bounds.south = g_bounds.south.min(pt[1]);
                g_bounds.east = g_bounds.east.max(pt[0]);
                g_bounds.north = g_bounds.north.max(pt[1]);
                g_min_h = g_min_h.min(pt[2]);
                g_max_h = g_max_h.max(pt[2]);
            }
        }
        let anchor = building_anchor(b);
        let deg = TileCoord::tile_deg(z);
        let x = ((anchor[0] + 180.0) / deg)
            .floor()
            .clamp(0.0, (TileCoord::nx(z) - 1) as f64) as u32;
        let y = ((anchor[1] + 90.0) / deg)
            .floor()
            .clamp(0.0, (TileCoord::ny(z) - 1) as f64) as u32;
        by_tile.entry(TileCoord::new(z, x, y)).or_default().push(b);
    }

    std::fs::create_dir_all(&cfg.output)?;
    let mut children = Vec::with_capacity(by_tile.len());
    let mut total_bytes = 0usize;

    for (coord, list) in &by_tile {
        let tb = coord.bounds();
        let (clon, clat) = tb.center();
        let mut min_h = f64::INFINITY;
        let mut max_h = f64::NEG_INFINITY;
        for b in list {
            for p in &b.polygons {
                for &pt in &p.ring {
                    min_h = min_h.min(pt[2]);
                    max_h = max_h.max(pt[2]);
                }
            }
        }
        let mean_h = 0.5 * (min_h + max_h);
        let center_ecef = geodetic_to_ecef(clon, clat, mean_h);
        let glb = encode_citygml_glb(list, clon, clat, center_ecef)?;
        total_bytes += glb.len();

        let rel = format!("{}/{}/{}.glb", coord.z, coord.x, coord.y);
        let dst = cfg.output.join(&rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(&dst, &glb)?;

        children.push(json!({
            "boundingVolume": {
                "region": [
                    tb.west.to_radians(),
                    tb.south.to_radians(),
                    tb.east.to_radians(),
                    tb.north.to_radians(),
                    min_h - 1.0,
                    max_h + 1.0
                ]
            },
            "geometricError": 0.0,
            "refine": "ADD",
            "transform": enu_to_ecef_mat4(clon, clat, center_ecef),
            "content": { "uri": rel }
        }));
    }

    let ts = json!({
        "asset": { "version": "1.1", "generator": "cesium-tiler build-citygml" },
        "geometricError": 256.0,
        "root": {
            "boundingVolume": {
                "region": [
                    g_bounds.west.to_radians(),
                    g_bounds.south.to_radians(),
                    g_bounds.east.to_radians(),
                    g_bounds.north.to_radians(),
                    g_min_h - 1.0,
                    g_max_h + 1.0
                ]
            },
            "geometricError": 256.0,
            "refine": "ADD",
            "children": children
        }
    });
    std::fs::write(
        cfg.output.join("tileset.json"),
        serde_json::to_string_pretty(&ts)?,
    )?;

    Ok(CityGmlStats {
        buildings: buildings.len(),
        polygons: poly_count,
        tiles_written: by_tile.len(),
        total_glb_bytes: total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_citygml_lod2_and_encodes_semantic_glb() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:bldg="http://www.opengis.net/citygml/building/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <cityObjectMember>
    <bldg:Building gml:id="BLDG_001">
      <bldg:function>residential</bldg:function>
      <bldg:measuredHeight>18.5</bldg:measuredHeight>
      <bldg:boundedBy>
        <bldg:WallSurface>
          <bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon>
            <gml:exterior><gml:LinearRing>
              <gml:posList>2.2900 48.8580 35.0 2.2902 48.8580 35.0 2.2902 48.8580 50.0 2.2900 48.8580 50.0</gml:posList>
            </gml:LinearRing></gml:exterior>
          </gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface>
        </bldg:WallSurface>
      </bldg:boundedBy>
      <bldg:boundedBy>
        <bldg:RoofSurface>
          <bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon>
            <gml:exterior><gml:LinearRing>
              <gml:posList>2.2900 48.8580 50.0 2.2902 48.8580 50.0 2.2901 48.8581 53.5</gml:posList>
            </gml:LinearRing></gml:exterior>
          </gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface>
        </bldg:RoofSurface>
      </bldg:boundedBy>
    </bldg:Building>
  </cityObjectMember>
</CityModel>"#;
        let bldgs = parse_citygml_str(xml, 0.0).unwrap();
        assert_eq!(bldgs.len(), 1);
        assert_eq!(bldgs[0].gml_id, "BLDG_001");
        assert_eq!(bldgs[0].polygons.len(), 2);
        assert_eq!(bldgs[0].polygons[0].surface, SurfaceKind::Wall);
        assert_eq!(bldgs[0].polygons[1].surface, SurfaceKind::Roof);

        let refs: Vec<&CityGmlBuilding> = bldgs.iter().collect();
        let center = geodetic_to_ecef(2.2901, 48.85805, 44.0);
        let glb = encode_citygml_glb(&refs, 2.2901, 48.85805, center).unwrap();
        assert_eq!(&glb[..4], b"glTF");
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        assert_eq!(
            doc["extensionsUsed"],
            json!(["EXT_mesh_features", "EXT_structural_metadata"])
        );
        assert_eq!(
            doc["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"],
            2
        );
    }

    #[test]
    fn reprojects_projected_citygml_to_wgs84() {
        let base = std::env::temp_dir().join("cesium_tiler_citygml_l93_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let in_path = base.join("lambert93.gml");
        let out_dir = base.join("tiles");
        // Paris Eiffel-area coordinates in EPSG:2154 (Lambert 93)
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:bldg="http://www.opengis.net/citygml/building/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <gml:boundedBy>
    <gml:Envelope srsName="EPSG:2154"/>
  </gml:boundedBy>
  <cityObjectMember>
    <bldg:Building gml:id="BLDG_L93">
      <bldg:boundedBy>
        <bldg:RoofSurface>
          <bldg:lod2MultiSurface><gml:MultiSurface><gml:surfaceMember><gml:Polygon>
            <gml:exterior><gml:LinearRing>
              <gml:posList>647900.0 6862200.0 50.0 647920.0 6862200.0 50.0 647910.0 6862220.0 55.0</gml:posList>
            </gml:LinearRing></gml:exterior>
          </gml:Polygon></gml:surfaceMember></gml:MultiSurface></bldg:lod2MultiSurface>
        </bldg:RoofSurface>
      </bldg:boundedBy>
    </bldg:Building>
  </cityObjectMember>
</CityModel>"#;
        std::fs::write(&in_path, xml).unwrap();
        let stats = build_citygml_tileset(&CityGmlConfig {
            input: in_path,
            output: out_dir.clone(),
            leaf_zoom: 17,
            vertical_shift: 0.0,
            source_srs: None,
        })
        .unwrap();
        assert_eq!(stats.buildings, 1);
        assert_eq!(stats.tiles_written, 1);

        let ts: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out_dir.join("tileset.json")).unwrap())
                .unwrap();
        let region = ts["root"]["boundingVolume"]["region"].as_array().unwrap();
        let west_deg = region[0].as_f64().unwrap().to_degrees();
        let south_deg = region[1].as_f64().unwrap().to_degrees();
        assert!((2.25..2.35).contains(&west_deg), "west_deg={west_deg}");
        assert!((48.80..48.90).contains(&south_deg), "south_deg={south_deg}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
