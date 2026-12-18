//! Native ISO-10303-21 STEP / IFC (`IFC2X3` / `IFC4`) BIM ingestion prototype
//! into OGC 3D Tiles 1.1 `.glb` with `EXT_mesh_features` and `EXT_structural_metadata`.
//!
//! Role in the pipeline: delegates STEP tokenization to `step`, resolves
//! hierarchical `IFCLOCALPLACEMENT` chains, triangulates `IFCEXTRUDEDAREASOLID`
//! and `IFCFACETEDBREP` representations, assigns semantic BIM colors, and emits
//! `.glb` payloads via `crate::semantic_glb::encode_semantic_glb`.

mod step;

use crate::ellipsoid::geodetic_to_ecef;
use crate::semantic_glb::{
    encode_semantic_glb, enu_to_ecef_transform, MetadataColumn, SemanticGlbInput,
};
use crate::tiling::TileCoord;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use step::{
    as_list, as_num, as_ref, as_str, cross3, mat4_identity, mat4_mul, mat4_transform_pt,
    mat4_transform_vec, normalize3, parse_step_entities, Mat4, StepEntity,
};

/// Configuration for [`build_ifc_tileset`].
#[derive(Debug, Clone)]
pub struct IfcConfig {
    /// Input `.ifc` (ISO-10303-21 STEP) file path.
    pub input: PathBuf,
    /// Output static 3D Tiles 1.1 directory (`tileset.json` + `{z}/{x}/{y}.glb`).
    pub output: PathBuf,
    /// Local ENU placement origin `[lon_deg, lat_deg, alt_m]` (WGS84).
    pub origin: [f64; 3],
    /// Constant vertical offset in meters added to `origin[2]` (default: `0.0`).
    pub vertical_shift: f64,
    /// Quadtree zoom used to compute the output tile path (default: `17`).
    pub leaf_zoom: u8,
}

impl Default for IfcConfig {
    fn default() -> Self {
        Self {
            input: PathBuf::new(),
            output: PathBuf::from("./output/ifc"),
            origin: [2.2901, 48.8581, 35.0],
            vertical_shift: 0.0,
            leaf_zoom: 17,
        }
    }
}

/// Summary metrics returned by [`build_ifc_tileset`].
#[derive(Debug, Clone)]
pub struct IfcStats {
    /// Number of BIM elements extracted (`IFCWALL`, `IFCSLAB`, `IFCROOF`, etc.).
    pub elements: usize,
    /// Total triangles emitted across all BIM elements.
    pub triangles: usize,
    /// Total `.glb` bytes written.
    pub total_glb_bytes: usize,
}

fn ifc_class_color(kind: &str) -> [u8; 4] {
    match kind {
        "IFCWALL" | "IFCWALLSTANDARDCASE" | "IFCCURTAINWALL" => [226, 222, 212, 255],
        "IFCSLAB" | "IFCFOOTING" => [175, 178, 182, 255],
        "IFCROOF" => [188, 86, 62, 255],
        "IFCCOLUMN" | "IFCBEAM" | "IFCMEMBER" => [135, 148, 162, 255],
        "IFCWINDOW" => [120, 185, 225, 255],
        "IFCDOOR" => [148, 98, 60, 255],
        _ => [190, 196, 204, 255],
    }
}

fn is_bim_element_kind(kind: &str) -> bool {
    matches!(
        kind,
        "IFCWALL"
            | "IFCWALLSTANDARDCASE"
            | "IFCCURTAINWALL"
            | "IFCSLAB"
            | "IFCROOF"
            | "IFCCOLUMN"
            | "IFCBEAM"
            | "IFCMEMBER"
            | "IFCWINDOW"
            | "IFCDOOR"
            | "IFCSTAIR"
            | "IFCRAILING"
            | "IFCFOOTING"
            | "IFCBUILDINGELEMENTPROXY"
    )
}

struct IfcResolver<'a> {
    entities: &'a BTreeMap<u64, StepEntity>,
}

impl<'a> IfcResolver<'a> {
    fn eval_point3(&self, id: u64) -> Option<[f64; 3]> {
        let ent = self.entities.get(&id)?;
        let coords = as_list(ent.args.first());
        Some([
            as_num(coords.first()).unwrap_or(0.0),
            as_num(coords.get(1)).unwrap_or(0.0),
            as_num(coords.get(2)).unwrap_or(0.0),
        ])
    }

    fn eval_dir3(&self, id: u64) -> Option<[f64; 3]> {
        let ent = self.entities.get(&id)?;
        let ratios = as_list(ent.args.first());
        Some(normalize3([
            as_num(ratios.first()).unwrap_or(0.0),
            as_num(ratios.get(1)).unwrap_or(0.0),
            as_num(ratios.get(2)).unwrap_or(0.0),
        ]))
    }

    fn eval_axis2_placement(&self, id: u64) -> Mat4 {
        let Some(ent) = self.entities.get(&id) else {
            return mat4_identity();
        };
        let loc = as_ref(ent.args.first())
            .and_then(|pid| self.eval_point3(pid))
            .unwrap_or([0.0, 0.0, 0.0]);
        if ent.kind == "IFCAXIS2PLACEMENT2D" {
            let rx = as_ref(ent.args.get(1))
                .and_then(|did| self.eval_dir3(did))
                .unwrap_or([1.0, 0.0, 0.0]);
            let x = normalize3([rx[0], rx[1], 0.0]);
            let y = [-x[1], x[0], 0.0];
            return [
                [x[0], y[0], 0.0, loc[0]],
                [x[1], y[1], 0.0, loc[1]],
                [0.0, 0.0, 1.0, loc[2]],
                [0.0, 0.0, 0.0, 1.0],
            ];
        }
        let z = as_ref(ent.args.get(1))
            .and_then(|did| self.eval_dir3(did))
            .unwrap_or([0.0, 0.0, 1.0]);
        let ref_x = as_ref(ent.args.get(2))
            .and_then(|did| self.eval_dir3(did))
            .unwrap_or_else(|| {
                if z[2].abs() < 0.99 {
                    [0.0, 0.0, 1.0]
                } else {
                    [1.0, 0.0, 0.0]
                }
            });
        let y = normalize3(cross3(z, ref_x));
        let x = normalize3(cross3(y, z));
        [
            [x[0], y[0], z[0], loc[0]],
            [x[1], y[1], z[1], loc[1]],
            [x[2], y[2], z[2], loc[2]],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    fn eval_local_placement(&self, id: u64, seen: &mut HashSet<u64>) -> Mat4 {
        if !seen.insert(id) {
            return mat4_identity();
        }
        let Some(ent) = self.entities.get(&id) else {
            return mat4_identity();
        };
        if ent.kind != "IFCLOCALPLACEMENT" {
            return self.eval_axis2_placement(id);
        }
        let parent = as_ref(ent.args.first())
            .map(|pid| self.eval_local_placement(pid, seen))
            .unwrap_or_else(mat4_identity);
        let rel = as_ref(ent.args.get(1))
            .map(|rid| self.eval_axis2_placement(rid))
            .unwrap_or_else(mat4_identity);
        mat4_mul(&parent, &rel)
    }

    fn eval_profile_2d(&self, id: u64) -> Option<Vec<[f64; 2]>> {
        let ent = self.entities.get(&id)?;
        let raw_pts: Vec<[f64; 2]> = match ent.kind.as_str() {
            "IFCRECTANGLEPROFILEDEF" => {
                let hx = as_num(ent.args.get(3))? * 0.5;
                let hy = as_num(ent.args.get(4))? * 0.5;
                let pos = as_ref(ent.args.get(2))
                    .map(|pid| self.eval_axis2_placement(pid))
                    .unwrap_or_else(mat4_identity);
                [[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]]
                    .into_iter()
                    .map(|p| {
                        let q = mat4_transform_pt(&pos, [p[0], p[1], 0.0]);
                        [q[0], q[1]]
                    })
                    .collect()
            }
            "IFCCIRCLEPROFILEDEF" => {
                let r = as_num(ent.args.get(3))?;
                let pos = as_ref(ent.args.get(2))
                    .map(|pid| self.eval_axis2_placement(pid))
                    .unwrap_or_else(mat4_identity);
                (0..12)
                    .map(|k| {
                        let a = (k as f64) * std::f64::consts::TAU / 12.0;
                        let q = mat4_transform_pt(&pos, [r * a.cos(), r * a.sin(), 0.0]);
                        [q[0], q[1]]
                    })
                    .collect()
            }
            "IFCARBITRARYCLOSEDPROFILEDEF" => {
                let curve_id = as_ref(ent.args.get(2))?;
                let curve = self.entities.get(&curve_id)?;
                if curve.kind == "IFCPOLYLINE" {
                    let mut pts: Vec<[f64; 2]> = as_list(curve.args.first())
                        .iter()
                        .filter_map(|v| as_ref(Some(v)).and_then(|pid| self.eval_point3(pid)))
                        .map(|p| [p[0], p[1]])
                        .collect();
                    if pts.len() >= 2 && pts.first() == pts.last() {
                        pts.pop();
                    }
                    pts
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        (raw_pts.len() >= 3).then_some(raw_pts)
    }

    fn collect_solid_or_brep_meshes(
        &self,
        item_id: u64,
        placement: &Mat4,
        positions: &mut Vec<[f32; 3]>,
        normals: &mut Vec<[f32; 3]>,
        indices: &mut Vec<u32>,
    ) {
        let Some(ent) = self.entities.get(&item_id) else {
            return;
        };
        match ent.kind.as_str() {
            "IFCEXTRUDEDAREASOLID" => {
                let (Some(prof_id), Some(depth)) =
                    (as_ref(ent.args.first()), as_num(ent.args.get(3)))
                else {
                    return;
                };
                if depth.abs() < 1e-6 {
                    return;
                }
                let Some(ring2d) = self.eval_profile_2d(prof_id) else {
                    return;
                };
                let solid_m = as_ref(ent.args.get(1))
                    .map(|pid| self.eval_axis2_placement(pid))
                    .unwrap_or_else(mat4_identity);
                let dir = as_ref(ent.args.get(2))
                    .and_then(|did| self.eval_dir3(did))
                    .unwrap_or([0.0, 0.0, 1.0]);
                let xf = mat4_mul(placement, &solid_m);
                let ext = [dir[0] * depth, dir[1] * depth, dir[2] * depth];
                let ring_tuples: Vec<(f64, f64)> = ring2d.iter().map(|&[x, y]| (x, y)).collect();
                let (merged_pts, tris) =
                    crate::tiles3d::triangulate_polygon_with_holes(&[ring_tuples]);
                if tris.is_empty() {
                    return;
                }
                let bot_cap: Vec<[f64; 3]> = merged_pts
                    .iter()
                    .map(|&(x, y)| mat4_transform_pt(&xf, [x, y, 0.0]))
                    .collect();
                let top_cap: Vec<[f64; 3]> = merged_pts
                    .iter()
                    .map(|&(x, y)| mat4_transform_pt(&xf, [x + ext[0], y + ext[1], ext[2]]))
                    .collect();
                let n_top = mat4_transform_vec(&xf, dir);
                let n_bot = [-n_top[0], -n_top[1], -n_top[2]];
                for (pts, nrm, flip) in [(&bot_cap, n_bot, true), (&top_cap, n_top, false)] {
                    let base = positions.len() as u32;
                    for &p in pts {
                        positions.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                        normals.push([nrm[0] as f32, nrm[1] as f32, nrm[2] as f32]);
                    }
                    for &ch in &tris {
                        if flip {
                            indices.extend_from_slice(&[
                                base + ch[0] as u32,
                                base + ch[2] as u32,
                                base + ch[1] as u32,
                            ]);
                        } else {
                            indices.extend_from_slice(&[
                                base + ch[0] as u32,
                                base + ch[1] as u32,
                                base + ch[2] as u32,
                            ]);
                        }
                    }
                }
                let n_ring = ring2d.len();
                let bot: Vec<[f64; 3]> = ring2d
                    .iter()
                    .map(|&[x, y]| mat4_transform_pt(&xf, [x, y, 0.0]))
                    .collect();
                let top: Vec<[f64; 3]> = ring2d
                    .iter()
                    .map(|&[x, y]| mat4_transform_pt(&xf, [x + ext[0], y + ext[1], ext[2]]))
                    .collect();
                for i in 0..n_ring {
                    let j = (i + 1) % n_ring;
                    let (a, b, c, d) = (bot[i], bot[j], top[j], top[i]);
                    let n = normalize3(cross3(
                        [b[0] - a[0], b[1] - a[1], b[2] - a[2]],
                        [d[0] - a[0], d[1] - a[1], d[2] - a[2]],
                    ));
                    let base = positions.len() as u32;
                    for p in [a, b, c, d] {
                        positions.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                        normals.push([n[0] as f32, n[1] as f32, n[2] as f32]);
                    }
                    indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base,
                        base + 2,
                        base + 3,
                    ]);
                }
            }
            "IFCFACETEDBREP" => {
                let Some(shell) = as_ref(ent.args.first()).and_then(|id| self.entities.get(&id))
                else {
                    return;
                };
                for face_val in as_list(shell.args.first()) {
                    let Some(face) = as_ref(Some(face_val)).and_then(|id| self.entities.get(&id))
                    else {
                        continue;
                    };
                    for bound_val in as_list(face.args.first()) {
                        let Some(ploop) = as_ref(Some(bound_val))
                            .and_then(|id| self.entities.get(&id))
                            .and_then(|b| as_ref(b.args.first()))
                            .and_then(|lid| self.entities.get(&lid))
                        else {
                            continue;
                        };
                        let pts: Vec<[f64; 3]> = as_list(ploop.args.first())
                            .iter()
                            .filter_map(|v| as_ref(Some(v)).and_then(|pid| self.eval_point3(pid)))
                            .map(|p| mat4_transform_pt(placement, p))
                            .collect();
                        if pts.len() < 3 {
                            continue;
                        }
                        let n = normalize3(cross3(
                            [
                                pts[1][0] - pts[0][0],
                                pts[1][1] - pts[0][1],
                                pts[1][2] - pts[0][2],
                            ],
                            [
                                pts[2][0] - pts[0][0],
                                pts[2][1] - pts[0][1],
                                pts[2][2] - pts[0][2],
                            ],
                        ));
                        let base = positions.len() as u32;
                        for &p in &pts {
                            positions.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                            normals.push([n[0] as f32, n[1] as f32, n[2] as f32]);
                        }
                        for k in 1..(pts.len() as u32 - 1) {
                            indices.extend_from_slice(&[base, base + k, base + k + 1]);
                        }
                    }
                }
            }
            "IFCSHAPEREPRESENTATION" => {
                for item_v in as_list(ent.args.get(3)) {
                    if let Some(sub_id) = as_ref(Some(item_v)) {
                        self.collect_solid_or_brep_meshes(
                            sub_id, placement, positions, normals, indices,
                        );
                    }
                }
            }
            "IFCPRODUCTDEFINITIONSHAPE" => {
                for rep_v in as_list(ent.args.get(2)) {
                    if let Some(rep_id) = as_ref(Some(rep_v)) {
                        self.collect_solid_or_brep_meshes(
                            rep_id, placement, positions, normals, indices,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// Convert an ISO-10303-21 `.ifc` BIM file into an OGC 3D Tiles 1.1 directory.
pub fn build_ifc_tileset(cfg: &IfcConfig) -> Result<IfcStats> {
    let raw = std::fs::read_to_string(&cfg.input)
        .with_context(|| format!("Cannot read IFC '{}'", cfg.input.display()))?;
    let entities = parse_step_entities(&raw);
    let res = IfcResolver {
        entities: &entities,
    };

    let (mut pos_enu, mut nrm_enu, mut colors, mut fids, mut indices) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut row_gid, mut row_cls, mut row_nam) = (Vec::new(), Vec::new(), Vec::new());

    for ent in entities.values() {
        if !is_bim_element_kind(&ent.kind) {
            continue;
        }
        let Some(rep_id) = as_ref(ent.args.get(6)) else {
            continue;
        };
        let mut seen = HashSet::new();
        let placement = as_ref(ent.args.get(5))
            .map(|pid| res.eval_local_placement(pid, &mut seen))
            .unwrap_or_else(mat4_identity);

        let v_start = pos_enu.len();
        res.collect_solid_or_brep_meshes(
            rep_id,
            &placement,
            &mut pos_enu,
            &mut nrm_enu,
            &mut indices,
        );
        if pos_enu.len() == v_start {
            continue;
        }

        let fid = row_gid.len() as u16;
        let color = ifc_class_color(&ent.kind);
        for _ in v_start..pos_enu.len() {
            colors.push(color);
            fids.push(fid);
        }
        row_gid.push(as_str(ent.args.first()));
        row_cls.push(ent.kind.clone());
        let name = as_str(ent.args.get(2));
        row_nam.push(if name.is_empty() {
            ent.kind.clone()
        } else {
            name
        });
    }

    if row_gid.is_empty() || indices.is_empty() {
        bail!(
            "No triangulatable BIM geometry found in '{}'",
            cfg.input.display()
        );
    }

    // ENU -> glTF Y-up: X=east, Y=up (Z_enu), Z=-north (-Y_enu)
    let positions: Vec<[f32; 3]> = pos_enu.iter().map(|p| [p[0], p[2], -p[1]]).collect();
    let normals: Vec<[f32; 3]> = nrm_enu.iter().map(|n| [n[0], n[2], -n[1]]).collect();
    let columns = [
        MetadataColumn::Strings {
            name: "global_id",
            values: &row_gid,
        },
        MetadataColumn::Strings {
            name: "ifc_class",
            values: &row_cls,
        },
        MetadataColumn::Strings {
            name: "name",
            values: &row_nam,
        },
    ];
    let glb = encode_semantic_glb(&SemanticGlbInput {
        generator: "cesium-tiler build-ifc",
        schema_id: "ifc_schema",
        class_name: "ifc_element",
        table_name: "ifc_elements",
        positions: &positions,
        normals: &normals,
        colors: &colors,
        feature_ids: &fids,
        indices: &indices,
        columns: &columns,
        metallic_factor: 0.05,
        roughness_factor: 0.8,
    })?;

    let [clon, clat, calt] = [
        cfg.origin[0],
        cfg.origin[1],
        cfg.origin[2] + cfg.vertical_shift,
    ];
    let z = cfg.leaf_zoom.clamp(10, 20);
    let deg = TileCoord::tile_deg(z);
    let x = ((clon + 180.0) / deg)
        .floor()
        .clamp(0.0, (TileCoord::nx(z) - 1) as f64) as u32;
    let y = ((clat + 90.0) / deg)
        .floor()
        .clamp(0.0, (TileCoord::ny(z) - 1) as f64) as u32;

    std::fs::create_dir_all(cfg.output.join(format!("{z}/{x}")))?;
    let rel_uri = format!("{z}/{x}/{y}.glb");
    std::fs::write(cfg.output.join(&rel_uri), &glb)?;

    let (mut min_e, mut min_n, mut min_u) = (f64::INFINITY, f64::INFINITY, f64::INFINITY);
    let (mut max_e, mut max_n, mut max_u) =
        (f64::NEG_INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &p in &pos_enu {
        min_e = min_e.min(p[0] as f64);
        min_n = min_n.min(p[1] as f64);
        min_u = min_u.min(p[2] as f64);
        max_e = max_e.max(p[0] as f64);
        max_n = max_n.max(p[1] as f64);
        max_u = max_u.max(p[2] as f64);
    }
    let m_per_lat = 111_320.0;
    let m_per_lon = 111_320.0 * clat.to_radians().cos().abs().max(1e-4);
    let region = [
        (clon + min_e / m_per_lon).to_radians(),
        (clat + min_n / m_per_lat).to_radians(),
        (clon + max_e / m_per_lon).to_radians(),
        (clat + max_n / m_per_lat).to_radians(),
        calt + min_u - 1.0,
        calt + max_u + 1.0,
    ];

    let origin_ecef = geodetic_to_ecef(clon, clat, calt);
    let ts = json!({
        "asset": { "version": "1.1", "generator": "cesium-tiler build-ifc" },
        "geometricError": 128.0,
        "root": {
            "boundingVolume": { "region": region },
            "geometricError": 128.0,
            "refine": "ADD",
            "children": [{
                "boundingVolume": { "region": region },
                "transform": enu_to_ecef_transform(clon, clat, origin_ecef),
                "geometricError": 0.0,
                "refine": "ADD",
                "content": { "uri": rel_uri }
            }]
        }
    });
    std::fs::write(
        cfg.output.join("tileset.json"),
        serde_json::to_string_pretty(&ts)?,
    )?;

    Ok(IfcStats {
        elements: row_gid.len(),
        triangles: indices.len() / 3,
        total_glb_bytes: glb.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_step_ifc_and_emits_semantic_3dtiles() {
        let ifc = r#"ISO-10303-21;
DATA;
#1=IFCCARTESIANPOINT((0.,0.,0.));
#2=IFCDIRECTION((0.,0.,1.));
#3=IFCDIRECTION((1.,0.,0.));
#4=IFCAXIS2PLACEMENT3D(#1,#2,#3);
#5=IFCLOCALPLACEMENT($,#4);
#6=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,8.,0.3);
#7=IFCEXTRUDEDAREASOLID(#6,#4,#2,3.2);
#8=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#7));
#9=IFCPRODUCTDEFINITIONSHAPE($,$,(#8));
#10=IFCWALLSTANDARDCASE('0W1',$,'South Wall',$,$,#5,#9,$);
#11=IFCCARTESIANPOINT((0.,0.,3.2));
#12=IFCAXIS2PLACEMENT3D(#11,#2,#3);
#13=IFCLOCALPLACEMENT(#5,#12);
#14=IFCRECTANGLEPROFILEDEF(.AREA.,$,#4,8.4,6.4);
#15=IFCEXTRUDEDAREASOLID(#14,#4,#2,0.25);
#16=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#15));
#17=IFCPRODUCTDEFINITIONSHAPE($,$,(#16));
#18=IFCSLAB('0S1',$,'Roof Slab',$,$,#13,#17,$);
ENDSEC;
END-ISO-10303-21;"#;

        let base = std::env::temp_dir().join("cesium_tiler_ifc_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let in_path = base.join("sample.ifc");
        let out_dir = base.join("tiles");
        std::fs::write(&in_path, ifc).unwrap();

        let stats = build_ifc_tileset(&IfcConfig {
            input: in_path,
            output: out_dir.clone(),
            origin: [2.2901, 48.8581, 35.0],
            vertical_shift: 0.0,
            leaf_zoom: 17,
        })
        .unwrap();
        assert_eq!(stats.elements, 2);
        assert!(stats.triangles >= 24);
        assert!(out_dir.join("tileset.json").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
