//! Heterogeneous OGC 3D Tiles 1.1 composer (`combine-tilesets`).
//!
//! Role in the pipeline: assembles multiple independent 3D Tiles 1.1 tilesets
//! (e.g. terrain, buildings, Gaussian splats, BIM/IFC, photogrammetric meshes)
//! into one master `tileset.json` with optional per-child ENU placement
//! (`@lon,lat,height[,yaw,pitch,roll[,scale]]`), configurable `ADD`/`REPLACE`
//! refinement, and optional `--copy-assets` self-contained bundling.

use crate::ellipsoid::geodetic_to_ecef;
use crate::splats::math::enu_to_ecef_basis;
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Optional ENU-to-ECEF placement transform for a child tileset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChildPlacement {
    /// Target WGS84 longitude in degrees.
    pub lon_deg: f64,
    /// Target WGS84 latitude in degrees.
    pub lat_deg: f64,
    /// Target ellipsoidal height in meters.
    pub height_m: f64,
    /// Heading/yaw rotation around local Up (+Z) in degrees.
    pub yaw_deg: f64,
    /// Pitch rotation around local East (+X) in degrees.
    pub pitch_deg: f64,
    /// Roll rotation around local North (+Y) in degrees.
    pub roll_deg: f64,
    /// Uniform scale factor (default `1.0`).
    pub scale: f64,
}

/// Refinement strategy for the combined root and child nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CombineRefine {
    /// Additive refinement (`ADD`): keep parent and render children simultaneously.
    #[default]
    Add,
    /// Replacement refinement (`REPLACE`): swap parent content with children.
    Replace,
}

impl CombineRefine {
    /// Return the 3D Tiles JSON string (`"ADD"` or `"REPLACE"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "ADD",
            Self::Replace => "REPLACE",
        }
    }
}

/// One child tileset specification for [`combine_tilesets`].
#[derive(Debug, Clone)]
pub struct CombineTilesetInput {
    /// Optional human-readable layer label stored in `extras.name` (and folder name with `--copy-assets`).
    pub name: String,
    /// Directory containing `tileset.json` (or direct path to `tileset.json`).
    pub path: PathBuf,
    /// Optional ENU placement transform (`@lon,lat,height[,yaw,pitch,roll[,scale]]`).
    pub placement: Option<ChildPlacement>,
}

/// Summary metrics returned by [`combine_tilesets`].
#[derive(Debug, Clone)]
pub struct CombineStats {
    /// Number of child tilesets linked into the master `tileset.json`.
    pub tileset_count: usize,
    /// Path to the generated master `tileset.json`.
    pub output_tileset: PathBuf,
}

/// Parse a CLI `--input` spec of the form:
/// `[NAME=]PATH[@lon,lat,height[,yaw,pitch,roll[,scale]]]`.
pub fn parse_combine_spec(spec: &str, fallback_index: usize) -> Result<CombineTilesetInput> {
    let (lhs, placement) = match spec.rsplit_once('@') {
        Some((before, coords)) if coords.contains(',') => (before, Some(parse_placement(coords)?)),
        _ => (spec, None),
    };
    let (name, path_str) = match lhs.split_once('=') {
        Some((n, p)) if !n.trim().is_empty() && !p.trim().is_empty() => {
            (n.trim().to_string(), p.trim())
        }
        _ => {
            let p = Path::new(lhs.trim());
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("layer_{fallback_index}"));
            (stem, lhs.trim())
        }
    };
    Ok(CombineTilesetInput {
        name,
        path: PathBuf::from(path_str),
        placement,
    })
}

fn parse_placement(raw: &str) -> Result<ChildPlacement> {
    let vals: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("Invalid placement transform '@{raw}'"))?;
    if !(3..=7).contains(&vals.len()) {
        bail!("Placement '@{raw}' expects 3..=7 numbers: lon,lat,height[,yaw,pitch,roll[,scale]]");
    }
    Ok(ChildPlacement {
        lon_deg: vals[0],
        lat_deg: vals[1],
        height_m: vals[2],
        yaw_deg: vals.get(3).copied().unwrap_or(0.0),
        pitch_deg: vals.get(4).copied().unwrap_or(0.0),
        roll_deg: vals.get(5).copied().unwrap_or(0.0),
        scale: vals.get(6).copied().unwrap_or(1.0),
    })
}

/// Build a 3D Tiles 4x4 column-major ENU-to-ECEF transform matrix for [`ChildPlacement`].
pub fn placement_to_transform(p: ChildPlacement) -> [f64; 16] {
    let (e, n, u) = enu_to_ecef_basis(p.lon_deg, p.lat_deg);
    let t = geodetic_to_ecef(p.lon_deg, p.lat_deg, p.height_m);

    // Z (yaw) * X (pitch) * Y (roll) in local ENU, then mapped into ECEF via [e, n, u].
    let (sy, cy) = p.yaw_deg.to_radians().sin_cos();
    let (sp, cp) = p.pitch_deg.to_radians().sin_cos();
    let (sr, cr) = p.roll_deg.to_radians().sin_cos();

    // Rz(yaw) * Rx(pitch) * Ry(roll)
    let r_enu = [
        [cy * cr - sy * sp * sr, -sy * cp, cy * sr + sy * sp * cr],
        [sy * cr + cy * sp * sr, cy * cp, sy * sr - cy * sp * cr],
        [-cp * sr, sp, cp * cr],
    ];

    let mut m = [0.0f64; 16];
    for col in 0..3 {
        let vx = r_enu[0][col] * p.scale;
        let vy = r_enu[1][col] * p.scale;
        let vz = r_enu[2][col] * p.scale;
        m[col * 4] = e[0] * vx + n[0] * vy + u[0] * vz;
        m[col * 4 + 1] = e[1] * vx + n[1] * vy + u[1] * vz;
        m[col * 4 + 2] = e[2] * vx + n[2] * vy + u[2] * vz;
    }
    m[12] = t[0];
    m[13] = t[1];
    m[14] = t[2];
    m[15] = 1.0;
    m
}

fn resolve_tileset_file(p: &Path) -> Result<PathBuf> {
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    let candidate = p.join("tileset.json");
    if candidate.exists() {
        return Ok(candidate);
    }
    bail!("Input '{}' does not contain a tileset.json", p.display());
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let out = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &out)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &out)?;
        }
    }
    Ok(())
}

fn relative_uri(from_dir: &Path, target_file: &Path) -> String {
    let from_abs = std::fs::canonicalize(from_dir).unwrap_or_else(|_| from_dir.to_path_buf());
    let tgt_abs = std::fs::canonicalize(target_file).unwrap_or_else(|_| target_file.to_path_buf());
    let fc: Vec<_> = from_abs.components().collect();
    let tc: Vec<_> = tgt_abs.components().collect();
    let common = fc.iter().zip(tc.iter()).take_while(|(a, b)| a == b).count();
    let mut parts = Vec::new();
    for _ in common..fc.len() {
        parts.push("..".to_string());
    }
    for c in &tc[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

/// Assemble multiple heterogeneous 3D Tiles 1.1 tilesets into one master
/// `tileset.json` inside `output_dir`.
pub fn combine_tilesets(
    inputs: &[CombineTilesetInput],
    output_dir: &Path,
    refine: CombineRefine,
    copy_assets: bool,
) -> Result<CombineStats> {
    if inputs.is_empty() {
        bail!("combine_tilesets requires at least one tileset input");
    }
    std::fs::create_dir_all(output_dir)?;

    let mut children = Vec::with_capacity(inputs.len());
    let mut union_region: Option<[f64; 6]> = None;
    let mut max_ge = 0.0f64;
    let mut fallback_bv: Option<Value> = None;

    for (idx, item) in inputs.iter().enumerate() {
        let ts_path = resolve_tileset_file(&item.path)?;
        let raw = std::fs::read(&ts_path)
            .with_context(|| format!("Cannot read '{}'", ts_path.display()))?;
        let doc: Value = serde_json::from_slice(&raw)
            .with_context(|| format!("Invalid JSON in '{}'", ts_path.display()))?;
        let root = doc
            .get("root")
            .ok_or_else(|| anyhow::anyhow!("'{}' missing root object", ts_path.display()))?;
        let bv = root.get("boundingVolume").cloned().ok_or_else(|| {
            anyhow::anyhow!("'{}' missing root.boundingVolume", ts_path.display())
        })?;
        if fallback_bv.is_none() {
            fallback_bv = Some(bv.clone());
        }

        if let Some(p) = item.placement {
            let lon_r = p.lon_deg.to_radians();
            let lat_r = p.lat_deg.to_radians();
            let pad = 0.001;
            let r = [
                lon_r - pad,
                lat_r - pad,
                lon_r + pad,
                lat_r + pad,
                p.height_m - 50.0,
                p.height_m + 200.0,
            ];
            union_region = Some(match union_region {
                None => r,
                Some(u) => [
                    u[0].min(r[0]),
                    u[1].min(r[1]),
                    u[2].max(r[2]),
                    u[3].max(r[3]),
                    u[4].min(r[4]),
                    u[5].max(r[5]),
                ],
            });
        } else if let Some(arr) = bv.get("region").and_then(Value::as_array) {
            if arr.len() == 6 {
                let r = [
                    arr[0].as_f64().unwrap_or(0.0),
                    arr[1].as_f64().unwrap_or(0.0),
                    arr[2].as_f64().unwrap_or(0.0),
                    arr[3].as_f64().unwrap_or(0.0),
                    arr[4].as_f64().unwrap_or(0.0),
                    arr[5].as_f64().unwrap_or(100.0),
                ];
                union_region = Some(match union_region {
                    None => r,
                    Some(u) => [
                        u[0].min(r[0]),
                        u[1].min(r[1]),
                        u[2].max(r[2]),
                        u[3].max(r[3]),
                        u[4].min(r[4]),
                        u[5].max(r[5]),
                    ],
                });
            }
        }

        let ge = root
            .get("geometricError")
            .and_then(Value::as_f64)
            .unwrap_or(512.0);
        max_ge = max_ge.max(ge);

        let uri = if copy_assets {
            let src_dir = ts_path.parent().unwrap_or_else(|| Path::new("."));
            let safe_name: String = item
                .name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let rel_folder = format!("subtiles/{idx}_{safe_name}");
            let dst_dir = output_dir.join(&rel_folder);
            copy_dir_recursive(src_dir, &dst_dir)?;
            let ts_name = ts_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("tileset.json");
            format!("{rel_folder}/{ts_name}")
        } else {
            relative_uri(output_dir, &ts_path)
        };

        let mut child = Map::new();
        child.insert("boundingVolume".into(), bv);
        child.insert("geometricError".into(), json!(ge));
        child.insert("refine".into(), json!(refine.as_str()));
        child.insert("content".into(), json!({ "uri": uri }));
        child.insert("extras".into(), json!({ "name": item.name }));
        if let Some(p) = item.placement {
            let tf = placement_to_transform(p);
            child.insert("transform".into(), json!(tf));
        }
        children.push(Value::Object(child));
    }

    let root_bv = match union_region {
        Some(r) => json!({ "region": r }),
        None => fallback_bv.unwrap_or_else(|| json!({ "region": [0, 0, 0.001, 0.001, 0, 100] })),
    };

    let out_doc = json!({
        "asset": {
            "version": "1.1",
            "generator": "cesium-tiler combine-tilesets"
        },
        "geometricError": (max_ge * 2.0).max(1024.0),
        "root": {
            "boundingVolume": root_bv,
            "geometricError": (max_ge * 2.0).max(1024.0),
            "refine": refine.as_str(),
            "children": children
        }
    });

    let out_tileset = output_dir.join("tileset.json");
    std::fs::write(&out_tileset, serde_json::to_vec_pretty(&out_doc)?)?;
    Ok(CombineStats {
        tileset_count: inputs.len(),
        output_tileset: out_tileset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_heterogeneous_tilesets_and_placement_transform() {
        let tmp = std::env::temp_dir().join("cesium_combine_tilesets_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let a_dir = tmp.join("buildings");
        let b_dir = tmp.join("ifc");
        let out_dir = tmp.join("combined");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();

        let ts_a = json!({
            "asset": { "version": "1.1" },
            "geometricError": 256.0,
            "root": {
                "boundingVolume": { "region": [0.039, 0.852, 0.040, 0.853, 0.0, 80.0] },
                "geometricError": 256.0,
                "refine": "ADD"
            }
        });
        let ts_b = json!({
            "asset": { "version": "1.1" },
            "geometricError": 128.0,
            "root": {
                "boundingVolume": { "box": [0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 10.0] },
                "geometricError": 128.0,
                "refine": "REPLACE"
            }
        });
        std::fs::write(
            a_dir.join("tileset.json"),
            serde_json::to_vec(&ts_a).unwrap(),
        )
        .unwrap();
        std::fs::write(
            b_dir.join("tileset.json"),
            serde_json::to_vec(&ts_b).unwrap(),
        )
        .unwrap();

        let spec_a = parse_combine_spec(&format!("buildings={}", a_dir.display()), 0).unwrap();
        let spec_b = parse_combine_spec(
            &format!("ifc={}@2.2945,48.8584,35.0,45.0", b_dir.display()),
            1,
        )
        .unwrap();
        let stats =
            combine_tilesets(&[spec_a, spec_b], &out_dir, CombineRefine::Add, true).unwrap();
        assert_eq!(stats.tileset_count, 2);

        let doc: Value =
            serde_json::from_slice(&std::fs::read(&stats.output_tileset).unwrap()).unwrap();
        assert_eq!(doc["root"]["children"].as_array().unwrap().len(), 2);
        assert!(
            doc["root"]["children"][1]["transform"]
                .as_array()
                .unwrap()
                .len()
                == 16
        );
        assert!(out_dir.join("subtiles/0_buildings/tileset.json").exists());
        assert!(out_dir.join("subtiles/1_ifc/tileset.json").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
