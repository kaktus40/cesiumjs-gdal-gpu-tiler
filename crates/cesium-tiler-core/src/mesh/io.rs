//! # OBJ / MTL I/O
//!
//! Line-oriented streaming parsers for Wavefront `.obj` and `.mtl` files.
//!
//! ## Design
//!
//! - Files are read line by line via [`std::io::BufRead`] to keep memory
//!   bounded for multi-gigabyte meshes.
//! - Vertex/UV/normal lines are appended to flat arrays.
//! - Face lines (`f`) are triangulated in fan order at parse time.
//! - Material references (`usemtl`) are resolved against the MTL file loaded
//!   via [`parse_mtl`]; unknown materials are kept as named entries.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use super::types::{MtlMaterial, ObjMesh, ObjNormal, ObjTriangle, ObjUv, ObjVertex};

/// Errors that can occur while parsing an OBJ or MTL file.
#[derive(Debug)]
pub enum MeshIoError {
    /// I/O error while reading the file.
    Io(std::io::Error),
    /// A numeric field could not be parsed.
    ParseNumber { line: usize, field: String },
    /// The file format is invalid.
    InvalidFormat { line: usize, reason: String },
}

impl std::fmt::Display for MeshIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MeshIoError::Io(e) => write!(f, "I/O error: {}", e),
            MeshIoError::ParseNumber { line, field } => {
                write!(f, "line {}: cannot parse number '{}'", line, field)
            }
            MeshIoError::InvalidFormat { line, reason } => {
                write!(f, "line {}: {}", line, reason)
            }
        }
    }
}

impl std::error::Error for MeshIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MeshIoError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for MeshIoError {
    fn from(e: std::io::Error) -> Self {
        MeshIoError::Io(e)
    }
}

/// Parse a single `.obj` file.
///
/// The optional `mtl_path` is loaded if present (relative to the OBJ's
/// directory unless absolute). Materials are stored in [`ObjMesh::materials`].
pub fn parse_obj(path: &Path) -> Result<ObjMesh, MeshIoError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));

    let mut mesh = ObjMesh::default();
    // Track the current material index (-1 = none).
    let mut current_material: i32 = -1;
    // Material name -> index in mesh.materials (populated lazily).
    let mut material_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for (lineno, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let mut parts = line.split_whitespace();
        let keyword = match parts.next() {
            Some(k) => k,
            None => continue,
        };

        match keyword {
            "v" => {
                let x: f32 = parse_f32(parts.next(), lineno + 1, "x")?;
                let y: f32 = parse_f32(parts.next(), lineno + 1, "y")?;
                let z: f32 = parse_f32(parts.next(), lineno + 1, "z")?;
                mesh.vertices.push(ObjVertex { x, y, z });
            }
            "vt" => {
                let u: f32 = parse_f32(parts.next(), lineno + 1, "u")?;
                let v: f32 = parse_f32(parts.next(), lineno + 1, "v")?;
                mesh.uvs.push(ObjUv { u, v });
            }
            "vn" => {
                let x: f32 = parse_f32(parts.next(), lineno + 1, "x")?;
                let y: f32 = parse_f32(parts.next(), lineno + 1, "y")?;
                let z: f32 = parse_f32(parts.next(), lineno + 1, "z")?;
                mesh.normals.push(ObjNormal { x, y, z });
            }
            "f" => {
                // Collect vertex specifiers (v/vt/vn).
                let specs: Vec<&str> = parts.collect();
                if specs.len() < 3 {
                    return Err(MeshIoError::InvalidFormat {
                        line: lineno + 1,
                        reason: "face needs at least 3 vertices".to_string(),
                    });
                }
                // Parse each spec into (v, vt, vn) 0-based.
                let mut parsed: Vec<(i32, i32, i32)> = Vec::with_capacity(specs.len());
                for spec in &specs {
                    parsed.push(parse_face_spec(spec, &mesh));
                }
                // Fan triangulation: (0, i, i+1).
                for i in 1..parsed.len() - 1 {
                    let (v0, vt0, vn0) = parsed[0];
                    let (v1, vt1, vn1) = parsed[i];
                    let (v2, vt2, vn2) = parsed[i + 1];
                    mesh.triangles.push(ObjTriangle {
                        v: [v0, v1, v2],
                        vt: [vt0, vt1, vt2],
                        vn: [vn0, vn1, vn2],
                        material: current_material,
                    });
                }
            }
            "o" | "g" => {
                // Take the rest of the line as the name.
                let name: String = parts.collect::<Vec<_>>().join(" ");
                if !name.is_empty() {
                    mesh.name = Some(name);
                }
            }
            "mtllib" => {
                let mtl_name: String = parts.collect::<Vec<_>>().join(" ");
                if !mtl_name.is_empty() {
                    let mtl_path = base_dir.join(&mtl_name);
                    mesh.mtllib = Some(mtl_path.clone());
                    // Load materials if the file exists.
                    if mtl_path.exists() {
                        let materials = parse_mtl(&mtl_path)?;
                        for m in materials {
                            if !material_index.contains_key(&m.name) {
                                let idx = mesh.materials.len();
                                material_index.insert(m.name.clone(), idx);
                                mesh.materials.push(m);
                            }
                        }
                    }
                }
            }
            "usemtl" => {
                let mat_name: String = parts.collect::<Vec<_>>().join(" ");
                if mat_name.is_empty() {
                    current_material = -1;
                } else {
                    // Insert a placeholder material if not present.
                    let idx = *material_index.entry(mat_name.clone()).or_insert_with(|| {
                        let i = mesh.materials.len();
                        mesh.materials.push(MtlMaterial {
                            name: mat_name.clone(),
                            ..Default::default()
                        });
                        i
                    });
                    current_material = idx as i32;
                }
            }
            // Ignore other directives (s, l, etc.).
            _ => {}
        }
    }

    Ok(mesh)
}

/// Parse a `.mtl` file into a list of materials.
pub fn parse_mtl(path: &Path) -> Result<Vec<MtlMaterial>, MeshIoError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut materials: Vec<MtlMaterial> = Vec::new();
    let mut current: Option<MtlMaterial> = None;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));

    for (lineno, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let mut parts = line.split_whitespace();
        let keyword = match parts.next() {
            Some(k) => k,
            None => continue,
        };

        match keyword {
            "newmtl" => {
                if let Some(m) = current.take() {
                    materials.push(m);
                }
                let name: String = parts.collect::<Vec<_>>().join(" ");
                current = Some(MtlMaterial {
                    name,
                    ..Default::default()
                });
            }
            _ => {
                // Ensure a current material exists.
                if current.is_none() {
                    current = Some(MtlMaterial::default());
                }
                let m = current.as_mut().unwrap();
                match keyword {
                    "Ka" => {
                        m.ka[0] = parse_f32(parts.next(), lineno + 1, "Ka.r")?;
                        m.ka[1] = parse_f32(parts.next(), lineno + 1, "Ka.g")?;
                        m.ka[2] = parse_f32(parts.next(), lineno + 1, "Ka.b")?;
                    }
                    "Kd" => {
                        m.kd[0] = parse_f32(parts.next(), lineno + 1, "Kd.r")?;
                        m.kd[1] = parse_f32(parts.next(), lineno + 1, "Kd.g")?;
                        m.kd[2] = parse_f32(parts.next(), lineno + 1, "Kd.b")?;
                    }
                    "Ks" => {
                        m.ks[0] = parse_f32(parts.next(), lineno + 1, "Ks.r")?;
                        m.ks[1] = parse_f32(parts.next(), lineno + 1, "Ks.g")?;
                        m.ks[2] = parse_f32(parts.next(), lineno + 1, "Ks.b")?;
                    }
                    "Ns" => {
                        m.ns = parse_f32(parts.next(), lineno + 1, "Ns")?;
                    }
                    "d" | "Tr" => {
                        let val = parse_f32(parts.next(), lineno + 1, "d/Tr")?;
                        if keyword == "d" {
                            m.d = val;
                        } else {
                            // Tr is transparency (0 = opaque), convert to d.
                            m.d = 1.0 - val;
                        }
                    }
                    "map_Kd" => {
                        let tex: String = parts.collect::<Vec<_>>().join(" ");
                        if !tex.is_empty() {
                            m.map_kd = Some(base_dir.join(tex));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(m) = current.take() {
        materials.push(m);
    }

    Ok(materials)
}

/// Parse a face vertex specifier `v`, `v/vt`, `v//vn`, or `v/vt/vn`.
/// Returns 0-based indices; `-1` means "absent".
fn parse_face_spec(spec: &str, mesh: &ObjMesh) -> (i32, i32, i32) {
    let mut v_idx: i32 = -1;
    let mut vt_idx: i32 = -1;
    let mut vn_idx: i32 = -1;

    let parts: Vec<&str> = spec.split('/').collect();
    if !parts.is_empty() && !parts[0].is_empty() {
        if let Ok(n) = parts[0].parse::<i32>() {
            v_idx = if n > 0 {
                n - 1
            } else if n < 0 {
                mesh.vertices.len() as i32 + n
            } else {
                -1
            };
        }
    }
    if parts.len() > 1 && !parts[1].is_empty() {
        if let Ok(n) = parts[1].parse::<i32>() {
            vt_idx = if n > 0 {
                n - 1
            } else if n < 0 {
                mesh.uvs.len() as i32 + n
            } else {
                -1
            };
        }
    }
    if parts.len() > 2 && !parts[2].is_empty() {
        if let Ok(n) = parts[2].parse::<i32>() {
            vn_idx = if n > 0 {
                n - 1
            } else if n < 0 {
                mesh.normals.len() as i32 + n
            } else {
                -1
            };
        }
    }

    (v_idx, vt_idx, vn_idx)
}

fn parse_f32(val: Option<&str>, line: usize, field: &str) -> Result<f32, MeshIoError> {
    let s = val.ok_or_else(|| MeshIoError::InvalidFormat {
        line,
        reason: format!("missing field '{}'", field),
    })?;
    s.parse::<f32>().map_err(|_| MeshIoError::ParseNumber {
        line,
        field: s.to_string(),
    })
}
