//! Native ISO-10303-21 STEP / IFC (`IFC2X3` / `IFC4`) BIM ingestion prototype
//! into OGC 3D Tiles 1.1 `.glb` with `EXT_mesh_features` and `EXT_structural_metadata`.
//!
//! Role in the pipeline: parses STEP entities directly in pure Rust without
//! requiring `IfcOpenShell`, resolves hierarchical `IFCLOCALPLACEMENT` chains,
//! triangulates `IFCEXTRUDEDAREASOLID` and `IFCFACETEDBREP` representations,
//! assigns semantic BIM class colors, and emits georeferenced 3D Tiles 1.1.

use crate::ellipsoid::geodetic_to_ecef;
use crate::tiling::TileCoord;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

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

#[derive(Debug, Clone)]
enum StepVal {
    Null,
    Ref(u64),
    Num(f64),
    Str(String),
    Enum,
    List(Vec<StepVal>),
}

#[derive(Debug, Clone)]
struct StepEntity {
    kind: String,
    args: Vec<StepVal>,
}

type Mat4 = [[f64; 4]; 4];

fn mat4_identity() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = (0..4).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

fn mat4_transform_pt(m: &Mat4, p: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
        m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
        m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
    ]
}

fn mat4_transform_vec(m: &Mat4, v: [f64; 3]) -> [f64; 3] {
    normalize3([
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ])
}

fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 1e-12 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn strip_step_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            in_str = !in_str;
            out.push('\'');
            i += 1;
        } else if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn parse_step_args(s: &str) -> Vec<StepVal> {
    let bytes = s.as_bytes();
    let mut i = 0usize;

    fn skip_ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    fn parse_val(b: &[u8], i: &mut usize) -> StepVal {
        skip_ws(b, i);
        if *i >= b.len() {
            return StepVal::Null;
        }
        match b[*i] {
            b'$' | b'*' => {
                *i += 1;
                StepVal::Null
            }
            b'(' => {
                *i += 1;
                let mut items = Vec::new();
                loop {
                    skip_ws(b, i);
                    if *i >= b.len() {
                        break;
                    }
                    if b[*i] == b')' {
                        *i += 1;
                        break;
                    }
                    items.push(parse_val(b, i));
                    skip_ws(b, i);
                    if *i < b.len() && b[*i] == b',' {
                        *i += 1;
                    }
                }
                StepVal::List(items)
            }
            b'\'' => {
                *i += 1;
                let mut text = String::new();
                while *i < b.len() {
                    if b[*i] == b'\'' {
                        if *i + 1 < b.len() && b[*i + 1] == b'\'' {
                            text.push('\'');
                            *i += 2;
                            continue;
                        }
                        *i += 1;
                        break;
                    }
                    text.push(b[*i] as char);
                    *i += 1;
                }
                StepVal::Str(text)
            }
            b'.' => {
                *i += 1;
                while *i < b.len() && b[*i] != b'.' {
                    *i += 1;
                }
                if *i < b.len() {
                    *i += 1;
                }
                StepVal::Enum
            }
            b'#' => {
                *i += 1;
                let start = *i;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    *i += 1;
                }
                let id = std::str::from_utf8(&b[start..*i])
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                StepVal::Ref(id)
            }
            _ => {
                let start = *i;
                let mut depth = 0i32;
                while *i < b.len() {
                    match b[*i] {
                        b'(' => depth += 1,
                        b')' if depth == 0 => break,
                        b')' => depth -= 1,
                        b',' if depth == 0 => break,
                        _ => {}
                    }
                    *i += 1;
                }
                let tok = String::from_utf8_lossy(&b[start..*i]).trim().to_string();
                if let Ok(num) = tok.parse::<f64>() {
                    StepVal::Num(num)
                } else {
                    StepVal::Enum
                }
            }
        }
    }

    let mut out = Vec::new();
    while i < bytes.len() {
        skip_ws(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        out.push(parse_val(bytes, &mut i));
        skip_ws(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        } else {
            break;
        }
    }
    out
}

fn parse_step_entities(src: &str) -> BTreeMap<u64, StepEntity> {
    let clean = strip_step_comments(src);
    let mut map = BTreeMap::new();
    let mut cur = String::new();
    let mut in_str = false;

    for ch in clean.chars() {
        if ch == '\'' {
            in_str = !in_str;
            cur.push(ch);
        } else if ch == ';' && !in_str {
            let stmt = cur.trim();
            if let Some(rest) = stmt.strip_prefix('#') {
                if let Some((id_str, rhs)) = rest.split_once('=') {
                    if let Ok(id) = id_str.trim().parse::<u64>() {
                        let rhs = rhs.trim();
                        if let Some(open) = rhs.find('(') {
                            if let Some(close) = rhs.rfind(')') {
                                let kind = rhs[..open].trim().to_ascii_uppercase();
                                let args = parse_step_args(&rhs[open + 1..close]);
                                map.insert(id, StepEntity { kind, args });
                            }
                        }
                    }
                }
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    map
}

fn as_ref(v: Option<&StepVal>) -> Option<u64> {
    match v {
        Some(StepVal::Ref(id)) => Some(*id),
        _ => None,
    }
}

fn as_num(v: Option<&StepVal>) -> Option<f64> {
    match v {
        Some(StepVal::Num(x)) => Some(*x),
        _ => None,
    }
}

fn as_str(v: Option<&StepVal>) -> String {
    match v {
        Some(StepVal::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

fn as_list(v: Option<&StepVal>) -> &[StepVal] {
    match v {
        Some(StepVal::List(items)) => items,
        _ => &[],
    }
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
                let Some(prof_id) = as_ref(ent.args.first()) else {
                    return;
                };
                let Some(ring2d) = self.eval_profile_2d(prof_id) else {
                    return;
                };
                let solid_m = as_ref(ent.args.get(1))
                    .map(|pid| self.eval_axis2_placement(pid))
                    .unwrap_or_else(mat4_identity);
                let dir = as_ref(ent.args.get(2))
                    .and_then(|did| self.eval_dir3(did))
                    .unwrap_or([0.0, 0.0, 1.0]);
                let depth = as_num(ent.args.get(3)).unwrap_or(0.0);
                if depth.abs() < 1e-6 {
                    return;
                }
                let xf = mat4_mul(placement, &solid_m);
                let ext = [dir[0] * depth, dir[1] * depth, dir[2] * depth];
                let ring_2d_tuples: Vec<(f64, f64)> = ring2d.iter().map(|&[x, y]| (x, y)).collect();
                let (merged_pts, tris) =
                    crate::tiles3d::triangulate_polygon_with_holes(&[ring_2d_tuples]);
                if tris.is_empty() {
                    return;
                }
                let n_ring = ring2d.len();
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
                // Bottom & top caps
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
                // Side walls along original ring
                let bot: Vec<[f64; 3]> = ring2d
                    .iter()
                    .map(|&[x, y]| mat4_transform_pt(&xf, [x, y, 0.0]))
                    .collect();
                let top: Vec<[f64; 3]> = ring2d
                    .iter()
                    .map(|&[x, y]| mat4_transform_pt(&xf, [x + ext[0], y + ext[1], ext[2]]))
                    .collect();
                // Side walls
                for i in 0..n_ring {
                    let j = (i + 1) % n_ring;
                    let a = bot[i];
                    let b = bot[j];
                    let c = top[j];
                    let d = top[i];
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
                let Some(shell_id) = as_ref(ent.args.first()) else {
                    return;
                };
                let Some(shell) = self.entities.get(&shell_id) else {
                    return;
                };
                for face_val in as_list(shell.args.first()) {
                    let Some(face_id) = as_ref(Some(face_val)) else {
                        continue;
                    };
                    let Some(face) = self.entities.get(&face_id) else {
                        continue;
                    };
                    for bound_val in as_list(face.args.first()) {
                        let Some(bound_id) = as_ref(Some(bound_val)) else {
                            continue;
                        };
                        let Some(bound) = self.entities.get(&bound_id) else {
                            continue;
                        };
                        let Some(loop_id) = as_ref(bound.args.first()) else {
                            continue;
                        };
                        let Some(ploop) = self.entities.get(&loop_id) else {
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

fn enu_to_ecef_transform(lon_deg: f64, lat_deg: f64, alt_m: f64) -> [f64; 16] {
    let lam = lon_deg.to_radians();
    let phi = lat_deg.to_radians();
    let (sl, cl) = lam.sin_cos();
    let (sp, cp) = phi.sin_cos();
    let east = [-sl, cl, 0.0];
    let north = [-sp * cl, -sp * sl, cp];
    let up = [cp * cl, cp * sl, sp];
    let c = geodetic_to_ecef(lon_deg, lat_deg, alt_m);
    [
        east[0], east[1], east[2], 0.0, north[0], north[1], north[2], 0.0, up[0], up[1], up[2],
        0.0, c[0], c[1], c[2], 1.0,
    ]
}

struct IfcMeshData {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    colors: Vec<[u8; 4]>,
    feature_ids: Vec<u16>,
    indices: Vec<u32>,
    row_gid: Vec<String>,
    row_cls: Vec<String>,
    row_nam: Vec<String>,
}

fn write_ifc_glb(m: &IfcMeshData) -> Result<Vec<u8>> {
    let n_verts = m.positions.len();
    let n_rows = m.row_gid.len();
    let mut pmin = [f32::INFINITY; 3];
    let mut pmax = [f32::NEG_INFINITY; 3];
    let mut bin = Vec::with_capacity(n_verts * 32 + m.indices.len() * 4);

    // glTF Y-up: X=east, Y=up (Z_enu), Z=-north (-Y_enu)
    let off_pos = bin.len();
    for &p in &m.positions {
        let gp = [p[0], p[2], -p[1]];
        for k in 0..3 {
            pmin[k] = pmin[k].min(gp[k]);
            pmax[k] = pmax[k].max(gp[k]);
            bin.extend_from_slice(&gp[k].to_le_bytes());
        }
    }
    let len_pos = bin.len() - off_pos;

    let off_nrm = bin.len();
    for &n in &m.normals {
        for v in [n[0], n[2], -n[1]] {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    let len_nrm = bin.len() - off_nrm;

    let off_col = bin.len();
    for &c in &m.colors {
        bin.extend_from_slice(&c);
    }
    let len_col = bin.len() - off_col;

    let off_fid = bin.len();
    for &fid in &m.feature_ids {
        bin.extend_from_slice(&fid.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let len_fid = n_verts * 2;

    let off_idx = bin.len();
    for &idx in &m.indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    let len_idx = bin.len() - off_idx;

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

    let (gid_off, gid_len, gid_o_off, gid_o_len) = pack_strings(&m.row_gid);
    let (cls_off, cls_len, cls_o_off, cls_o_len) = pack_strings(&m.row_cls);
    let (nam_off, nam_len, nam_o_off, nam_o_len) = pack_strings(&m.row_nam);

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-ifc" },
        "extensionsUsed": ["EXT_mesh_features", "EXT_structural_metadata"],
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": "ifc_schema",
                    "classes": {
                        "ifc_element": {
                            "properties": {
                                "global_id": { "type": "STRING" },
                                "ifc_class": { "type": "STRING" },
                                "name": { "type": "STRING" }
                            }
                        }
                    }
                },
                "propertyTables": [{
                    "name": "ifc_elements",
                    "class": "ifc_element",
                    "count": n_rows,
                    "properties": {
                        "global_id": { "values": 5, "stringOffsets": 6 },
                        "ifc_class": { "values": 7, "stringOffsets": 8 },
                        "name": { "values": 9, "stringOffsets": 10 }
                    }
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "materials": [{
            "pbrMetallicRoughness": { "metallicFactor": 0.05, "roughnessFactor": 0.8 },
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
            { "buffer": 0, "byteOffset": gid_off, "byteLength": gid_len },
            { "buffer": 0, "byteOffset": gid_o_off, "byteLength": gid_o_len },
            { "buffer": 0, "byteOffset": cls_off, "byteLength": cls_len },
            { "buffer": 0, "byteOffset": cls_o_off, "byteLength": cls_o_len },
            { "buffer": 0, "byteOffset": nam_off, "byteLength": nam_len },
            { "buffer": 0, "byteOffset": nam_o_off, "byteLength": nam_o_len }
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": n_verts, "type": "VEC3", "min": pmin, "max": pmax },
            { "bufferView": 1, "componentType": 5126, "count": n_verts, "type": "VEC3" },
            { "bufferView": 2, "componentType": 5121, "normalized": true, "count": n_verts, "type": "VEC4" },
            { "bufferView": 3, "componentType": 5123, "count": n_verts, "type": "SCALAR" },
            { "bufferView": 4, "componentType": 5125, "count": m.indices.len(), "type": "SCALAR" }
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

/// Convert an ISO-10303-21 `.ifc` BIM file into an OGC 3D Tiles 1.1 directory.
pub fn build_ifc_tileset(cfg: &IfcConfig) -> Result<IfcStats> {
    let raw = std::fs::read_to_string(&cfg.input)
        .with_context(|| format!("Cannot read IFC '{}'", cfg.input.display()))?;
    let entities = parse_step_entities(&raw);
    let res = IfcResolver {
        entities: &entities,
    };

    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut colors = Vec::new();
    let mut feature_ids = Vec::new();
    let mut indices = Vec::new();
    let mut row_gid = Vec::new();
    let mut row_cls = Vec::new();
    let mut row_nam = Vec::new();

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

        let v_start = positions.len();
        res.collect_solid_or_brep_meshes(
            rep_id,
            &placement,
            &mut positions,
            &mut normals,
            &mut indices,
        );
        if positions.len() == v_start {
            continue;
        }

        let fid = row_gid.len() as u16;
        let color = ifc_class_color(&ent.kind);
        for _ in v_start..positions.len() {
            colors.push(color);
            feature_ids.push(fid);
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

    let mesh_data = IfcMeshData {
        positions,
        normals,
        colors,
        feature_ids,
        indices,
        row_gid,
        row_cls,
        row_nam,
    };
    let glb = write_ifc_glb(&mesh_data)?;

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
    for &p in &mesh_data.positions {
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

    let ts = json!({
        "asset": { "version": "1.1", "generator": "cesium-tiler build-ifc" },
        "geometricError": 128.0,
        "root": {
            "boundingVolume": { "region": region },
            "geometricError": 128.0,
            "refine": "ADD",
            "children": [{
                "boundingVolume": { "region": region },
                "transform": enu_to_ecef_transform(clon, clat, calt),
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
        elements: mesh_data.row_gid.len(),
        triangles: mesh_data.indices.len() / 3,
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
