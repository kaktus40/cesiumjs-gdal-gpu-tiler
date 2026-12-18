//! Strict `cesium-native` (Unreal Engine / Unity) conformance validator for
//! OGC 3D Tiles 1.1 (`tileset.json` + `.glb`) and `quantized-mesh-1.0`
//! (`layer.json` + `.terrain`) archives and unpacked directories.

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

/// Severity level of a validation finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Blocking conformance error likely to fail or misbehave in `cesium-native`.
    Error,
    /// Non-blocking warning (recommended fix for optimal engine compatibility).
    Warn,
}

impl Severity {
    /// Return the uppercase label (`"ERROR"` or `"WARN"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
        }
    }
}

/// Single validation issue detected during strict `cesium-native` inspection.
#[derive(Debug, Clone)]
pub struct ValidationFinding {
    /// Issue severity (`Error` or `Warn`).
    pub severity: Severity,
    /// Tile key, relative URI, or metadata file where the issue occurred.
    pub location: String,
    /// Human-readable diagnostic message.
    pub message: String,
}

/// Aggregated validation report for one archive or unpacked directory.
#[derive(Debug, Default)]
pub struct ValidationReport {
    /// Target path that was validated.
    pub target: String,
    /// Detected profile (`"3dtiles"` or `"terrain"`).
    pub profile: String,
    /// Number of tiles inspected.
    pub checked_tiles: usize,
    /// Count of blocking errors.
    pub errors: usize,
    /// Count of warnings.
    pub warnings: usize,
    /// Detailed findings (capped in display if very large, full count tracked).
    pub findings: Vec<ValidationFinding>,
}

impl ValidationReport {
    /// Create a new empty report for `target` and `profile`.
    pub fn new(target: impl Into<String>, profile: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            profile: profile.into(),
            ..Default::default()
        }
    }

    /// Record a finding and update error/warning counters.
    pub fn push(
        &mut self,
        severity: Severity,
        location: impl Into<String>,
        message: impl Into<String>,
    ) {
        match severity {
            Severity::Error => self.errors += 1,
            Severity::Warn => self.warnings += 1,
        }
        self.findings.push(ValidationFinding {
            severity,
            location: location.into(),
            message: message.into(),
        });
    }

    /// Convert the report into a structured `serde_json::Value` for CI consumption.
    pub fn to_json(&self) -> Value {
        json!({
            "target": self.target,
            "profile": self.profile,
            "checked_tiles": self.checked_tiles,
            "errors": self.errors,
            "warnings": self.warnings,
            "findings": self.findings.iter().map(|f| json!({
                "severity": f.severity.as_str(),
                "location": f.location,
                "message": f.message,
            })).collect::<Vec<_>>()
        })
    }

    /// Print a concise human-readable summary to stdout.
    pub fn print_human(&self) {
        println!(
            "  Strict cesium-native : profile={} | checked={} tiles | errors={} | warnings={}",
            self.profile, self.checked_tiles, self.errors, self.warnings
        );
        for f in self.findings.iter().take(50) {
            println!(
                "    [{}] {}: {}",
                f.severity.as_str(),
                f.location,
                f.message
            );
        }
        if self.findings.len() > 50 {
            println!(
                "    ... ({} more findings omitted; use --json for full report)",
                self.findings.len() - 50
            );
        }
    }
}

fn gunzip_if(data: &[u8]) -> Result<Vec<u8>> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        GzDecoder::new(data)
            .read_to_end(&mut out)
            .context("Invalid gzip stream")?;
        return Ok(out);
    }
    Ok(data.to_vec())
}

fn component_byte_size(component_type: u64) -> Option<usize> {
    match component_type {
        5120 | 5121 => Some(1),
        5122 | 5123 => Some(2),
        5125 | 5126 => Some(4),
        _ => None,
    }
}

fn accessor_element_count(acc_type: &str) -> Option<usize> {
    match acc_type {
        "SCALAR" => Some(1),
        "VEC2" => Some(2),
        "VEC3" => Some(3),
        "VEC4" | "MAT2" => Some(4),
        "MAT3" => Some(9),
        "MAT4" => Some(16),
        _ => None,
    }
}

/// Bounding volume parsed from a 3D Tiles `tile.boundingVolume`.
#[derive(Debug, Clone)]
pub enum TileBounds {
    /// `[west_rad, south_rad, east_rad, north_rad, min_h_m, max_h_m]`.
    Region([f64; 6]),
    /// Oriented bounding box `[cx, cy, cz, xx, xy, xz, yx, yy, yz, zx, zy, zz]`.
    Box([f64; 12]),
}

/// Validate a `tileset.json` document and collect `(uri, optional_bounds)` pairs.
pub fn validate_tileset_json(
    doc: &Value,
    loc: &str,
    findings: &mut Vec<ValidationFinding>,
) -> Vec<(String, Option<TileBounds>)> {
    let mut contents = Vec::new();
    match doc
        .get("asset")
        .and_then(|a| a.get("version"))
        .and_then(Value::as_str)
    {
        Some("1.1") => {}
        Some("1.0") => findings.push(ValidationFinding {
            severity: Severity::Warn,
            location: loc.to_string(),
            message: "asset.version is '1.0'; 3D Tiles 1.1 ('1.1') is recommended for inline GLB/EXT_structural_metadata".to_string(),
        }),
        Some(other) => findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("Unsupported asset.version '{other}'"),
        }),
        None => findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing asset.version".to_string(),
        }),
    }

    if let Some(root) = doc.get("root") {
        validate_tile_node(root, &format!("{loc}#root"), findings, &mut contents);
    } else {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing root tile object".to_string(),
        });
    }
    contents
}

fn validate_tile_node(
    node: &Value,
    loc: &str,
    findings: &mut Vec<ValidationFinding>,
    contents: &mut Vec<(String, Option<TileBounds>)>,
) {
    match node.get("geometricError").and_then(Value::as_f64) {
        Some(ge) if ge.is_finite() && ge >= 0.0 => {}
        Some(ge) => findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("Invalid geometricError ({ge}); must be finite and >= 0"),
        }),
        None => findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing geometricError".to_string(),
        }),
    }

    if let Some(refine) = node.get("refine").and_then(Value::as_str) {
        if refine != "ADD" && refine != "REPLACE" {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Invalid refine '{refine}'; expected ADD or REPLACE"),
            });
        }
    }

    let bounds = parse_bounding_volume(node.get("boundingVolume"), loc, findings);

    let is_implicit = node.get("implicitTiling").is_some();
    if let Some(impl_obj) = node.get("implicitTiling") {
        let scheme = impl_obj
            .get("subdivisionScheme")
            .and_then(Value::as_str)
            .unwrap_or("");
        if scheme != "QUADTREE" && scheme != "OCTREE" {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Invalid implicitTiling.subdivisionScheme '{scheme}'"),
            });
        }
        if let Some(sub_tmpl) = impl_obj
            .get("subtrees")
            .and_then(|s| s.get("uri"))
            .and_then(Value::as_str)
        {
            let root_sub = sub_tmpl
                .replace("{level}", "0")
                .replace("{x}", "0")
                .replace("{y}", "0")
                .replace("{z}", "0");
            contents.push((root_sub, None));
        } else {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: "implicitTiling missing subtrees.uri".to_string(),
            });
        }
    }

    if let Some(uri) = node
        .get("content")
        .and_then(|c| c.get("uri").or_else(|| c.get("url")))
        .and_then(Value::as_str)
    {
        if !is_implicit && !uri.contains("{level}") {
            contents.push((uri.to_string(), bounds));
        }
    }

    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for (i, child) in children.iter().enumerate() {
            validate_tile_node(child, &format!("{loc}.children[{i}]"), findings, contents);
        }
    }
}

fn parse_bounding_volume(
    bv: Option<&Value>,
    loc: &str,
    findings: &mut Vec<ValidationFinding>,
) -> Option<TileBounds> {
    let Some(obj) = bv.and_then(Value::as_object) else {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing boundingVolume".to_string(),
        });
        return None;
    };

    if let Some(arr) = obj.get("region").and_then(Value::as_array) {
        if arr.len() != 6 {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!(
                    "boundingVolume.region must have 6 elements, got {}",
                    arr.len()
                ),
            });
            return None;
        }
        let mut r = [0.0f64; 6];
        for (i, v) in arr.iter().enumerate() {
            let Some(x) = v.as_f64().filter(|x| x.is_finite()) else {
                findings.push(ValidationFinding {
                    severity: Severity::Error,
                    location: loc.to_string(),
                    message: "boundingVolume.region contains non-finite value".to_string(),
                });
                return None;
            };
            r[i] = x;
        }
        let [w, s, e, n, min_h, max_h] = r;
        if w.abs() > std::f64::consts::PI + 1e-6
            || e.abs() > std::f64::consts::PI + 1e-6
            || s.abs() > std::f64::consts::FRAC_PI_2 + 1e-6
            || n.abs() > std::f64::consts::FRAC_PI_2 + 1e-6
        {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!(
                    "boundingVolume.region appears out of radian bounds [{w:.3}, {s:.3}, {e:.3}, {n:.3}]"
                ),
            });
        }
        if s > n || min_h > max_h {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: "boundingVolume.region has south > north or minHeight > maxHeight"
                    .to_string(),
            });
        }
        return Some(TileBounds::Region(r));
    }

    if let Some(arr) = obj.get("box").and_then(Value::as_array) {
        if arr.len() != 12 || arr.iter().any(|v| !v.as_f64().is_some_and(f64::is_finite)) {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: "boundingVolume.box must have 12 finite numbers".to_string(),
            });
            return None;
        }
        let mut b = [0.0f64; 12];
        for (i, v) in arr.iter().enumerate() {
            b[i] = v.as_f64().unwrap_or(0.0);
        }
        return Some(TileBounds::Box(b));
    }

    if let Some(arr) = obj.get("sphere").and_then(Value::as_array) {
        if arr.len() != 4
            || arr.iter().any(|v| !v.as_f64().is_some_and(f64::is_finite))
            || arr[3].as_f64().unwrap_or(-1.0) <= 0.0
        {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: "boundingVolume.sphere must have 4 finite numbers with radius > 0"
                    .to_string(),
            });
        }
        return None;
    }

    findings.push(ValidationFinding {
        severity: Severity::Error,
        location: loc.to_string(),
        message: "boundingVolume must specify region, box, or sphere".to_string(),
    });
    None
}

/// Convert WGS84 ECEF `(x, y, z)` meters to `(lon_rad, lat_rad, height_m)`.
fn ecef_to_geodetic(x: f64, y: f64, z: f64) -> (f64, f64, f64) {
    const A: f64 = 6_378_137.0;
    const E2: f64 = 6.694_379_990_141_316e-3;
    let lon = y.atan2(x);
    let p = (x * x + y * y).sqrt();
    let mut lat = (z / (p * (1.0 - E2))).atan();
    for _ in 0..5 {
        let sin_lat = lat.sin();
        let n = A / (1.0 - E2 * sin_lat * sin_lat).sqrt();
        lat = ((z + E2 * n * sin_lat) / p).atan();
    }
    let sin_lat = lat.sin();
    let n = A / (1.0 - E2 * sin_lat * sin_lat).sqrt();
    let h = if lat.abs() < 1.5 {
        p / lat.cos() - n
    } else {
        z / sin_lat - n * (1.0 - E2)
    };
    (lon, lat, h)
}

/// Validate one GLB tile against `cesium-native` strict glTF 2.0 + 3D Tiles 1.1 rules.
pub fn validate_glb_bytes(
    raw: &[u8],
    loc: &str,
    expected_bounds: Option<&TileBounds>,
) -> Vec<ValidationFinding> {
    let mut findings = Vec::new();
    let data = match gunzip_if(raw) {
        Ok(d) => d,
        Err(e) => {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Failed to decompress GLB: {e}"),
            });
            return findings;
        }
    };

    if data.len() < 12 || &data[..4] != b"glTF" {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Invalid GLB magic header (expected 'glTF')".to_string(),
        });
        return findings;
    }

    let version = u32::from_le_bytes(data[4..8].try_into().unwrap_or([0; 4]));
    let total_len = u32::from_le_bytes(data[8..12].try_into().unwrap_or([0; 4])) as usize;
    if version != 2 || total_len > data.len() || total_len < 12 {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!(
                "Invalid GLB header (version={version}, declared_len={total_len}, actual_len={})",
                data.len()
            ),
        });
        return findings;
    }

    let mut off = 12usize;
    let mut gltf_json: Option<Value> = None;
    let mut bin: &[u8] = &[];
    while off + 8 <= total_len {
        let clen = u32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4])) as usize;
        let ctype = &data[off + 4..off + 8];
        let body_end = off + 8 + clen;
        if body_end > total_len {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: "GLB chunk extends past declared GLB length".to_string(),
            });
            return findings;
        }
        let body = &data[off + 8..body_end];
        if ctype == b"JSON" {
            match serde_json::from_slice::<Value>(body) {
                Ok(v) => gltf_json = Some(v),
                Err(e) => {
                    findings.push(ValidationFinding {
                        severity: Severity::Error,
                        location: loc.to_string(),
                        message: format!("Malformed GLB JSON chunk: {e}"),
                    });
                    return findings;
                }
            }
        } else if ctype == b"BIN\0" {
            bin = body;
        }
        off = body_end;
    }

    let Some(g) = gltf_json else {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing GLB JSON chunk".to_string(),
        });
        return findings;
    };

    // Validate bufferViews bounds against BIN chunk.
    let empty_arr = Vec::new();
    let bvs = g
        .get("bufferViews")
        .and_then(Value::as_array)
        .unwrap_or(&empty_arr);
    for (idx, bv) in bvs.iter().enumerate() {
        let buf_idx = bv.get("buffer").and_then(Value::as_u64).unwrap_or(0);
        let byte_off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let byte_len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
        if buf_idx == 0 && byte_off.saturating_add(byte_len) > bin.len() {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!(
                    "bufferView[{idx}] out of BIN bounds (offset={byte_off}, len={byte_len}, bin={})",
                    bin.len()
                ),
            });
        }
    }

    // Validate accessors against bufferViews.
    let accessors = g
        .get("accessors")
        .and_then(Value::as_array)
        .unwrap_or(&empty_arr);
    for (idx, acc) in accessors.iter().enumerate() {
        let Some(comp) = acc
            .get("componentType")
            .and_then(Value::as_u64)
            .and_then(component_byte_size)
        else {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("accessor[{idx}] has invalid or missing componentType"),
            });
            continue;
        };
        let Some(elems) = acc
            .get("type")
            .and_then(Value::as_str)
            .and_then(accessor_element_count)
        else {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("accessor[{idx}] has invalid or missing type"),
            });
            continue;
        };
        let count = acc.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
        if let Some(bv_idx) = acc
            .get("bufferView")
            .and_then(Value::as_u64)
            .map(|x| x as usize)
        {
            if let Some(bv) = bvs.get(bv_idx) {
                let acc_off = acc.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let bv_len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
                let stride = bv
                    .get("byteStride")
                    .and_then(Value::as_u64)
                    .map(|x| x as usize)
                    .unwrap_or(comp * elems);
                let needed = if count == 0 {
                    0
                } else {
                    acc_off + (count - 1) * stride + comp * elems
                };
                if needed > bv_len {
                    findings.push(ValidationFinding {
                        severity: Severity::Error,
                        location: loc.to_string(),
                        message: format!(
                            "accessor[{idx}] exceeds bufferView[{bv_idx}] (needed={needed}, bv_len={bv_len})"
                        ),
                    });
                }
            } else {
                findings.push(ValidationFinding {
                    severity: Severity::Error,
                    location: loc.to_string(),
                    message: format!("accessor[{idx}] references missing bufferView[{bv_idx}]"),
                });
            }
        }
    }

    // Validate EXT_structural_metadata schema and propertyTables.
    let prop_tables = g
        .get("extensions")
        .and_then(|e| e.get("EXT_structural_metadata"))
        .and_then(|m| m.get("propertyTables"))
        .and_then(Value::as_array);
    let schema_classes = g
        .get("extensions")
        .and_then(|e| e.get("EXT_structural_metadata"))
        .and_then(|m| m.get("schema"))
        .and_then(|s| s.get("classes"))
        .and_then(Value::as_object);

    if let Some(tables) = prop_tables {
        for (ti, tbl) in tables.iter().enumerate() {
            let class_name = tbl.get("class").and_then(Value::as_str).unwrap_or("");
            if schema_classes.is_none_or(|c| !c.contains_key(class_name)) {
                findings.push(ValidationFinding {
                    severity: Severity::Error,
                    location: loc.to_string(),
                    message: format!(
                        "EXT_structural_metadata.propertyTables[{ti}] references undefined schema class '{class_name}'"
                    ),
                });
            }
            if let Some(props) = tbl.get("properties").and_then(Value::as_object) {
                for (pname, pval) in props {
                    for key in ["values", "stringOffsets", "arrayOffsets"] {
                        if let Some(bv_idx) =
                            pval.get(key).and_then(Value::as_u64).map(|x| x as usize)
                        {
                            if bv_idx >= bvs.len() {
                                findings.push(ValidationFinding {
                                    severity: Severity::Error,
                                    location: loc.to_string(),
                                    message: format!(
                                        "propertyTables[{ti}].properties.{pname}.{key} references invalid bufferView[{bv_idx}]"
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // Validate EXT_mesh_features against primitive attributes & propertyTables.
    let meshes = g
        .get("meshes")
        .and_then(Value::as_array)
        .unwrap_or(&empty_arr);
    for (mi, mesh) in meshes.iter().enumerate() {
        let prims = mesh
            .get("primitives")
            .and_then(Value::as_array)
            .unwrap_or(&empty_arr);
        for (pi, prim) in prims.iter().enumerate() {
            let attrs = prim.get("attributes").and_then(Value::as_object);
            let pos_count = attrs
                .and_then(|a| a.get("POSITION"))
                .and_then(Value::as_u64)
                .and_then(|i| accessors.get(i as usize))
                .and_then(|acc| acc.get("count"))
                .and_then(Value::as_u64);
            if let Some(fids) = prim
                .get("extensions")
                .and_then(|e| e.get("EXT_mesh_features"))
                .and_then(|f| f.get("featureIds"))
                .and_then(Value::as_array)
            {
                for (fi, fid) in fids.iter().enumerate() {
                    if let Some(pt_idx) = fid
                        .get("propertyTable")
                        .and_then(Value::as_u64)
                        .map(|x| x as usize)
                    {
                        if prop_tables.is_none_or(|t| pt_idx >= t.len()) {
                            findings.push(ValidationFinding {
                                severity: Severity::Error,
                                location: loc.to_string(),
                                message: format!(
                                    "mesh[{mi}].prim[{pi}].featureIds[{fi}] references missing propertyTable[{pt_idx}]"
                                ),
                            });
                        }
                    }
                    if let Some(attr_idx) = fid.get("attribute").and_then(Value::as_u64) {
                        let attr_name = format!("_FEATURE_ID_{attr_idx}");
                        let fid_count = attrs
                            .and_then(|a| a.get(&attr_name))
                            .and_then(Value::as_u64)
                            .and_then(|i| accessors.get(i as usize))
                            .and_then(|acc| acc.get("count"))
                            .and_then(Value::as_u64);
                        match (fid_count, pos_count) {
                            (None, _) => findings.push(ValidationFinding {
                                severity: Severity::Error,
                                location: loc.to_string(),
                                message: format!(
                                    "mesh[{mi}].prim[{pi}] declares EXT_mesh_features attribute {attr_name} but it is missing from primitive attributes"
                                ),
                            }),
                            (Some(fc), Some(pc)) if fc != pc => findings.push(ValidationFinding {
                                severity: Severity::Error,
                                location: loc.to_string(),
                                message: format!(
                                    "mesh[{mi}].prim[{pi}] {attr_name} count ({fc}) != POSITION count ({pc})"
                                ),
                            }),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // Validate KHR_gaussian_splatting / KHR_gaussian_splatting_compression_spz_2 payloads.
    check_splat_spz_extensions(&g, bin, bvs, loc, &mut findings);

    // Optional boundingVolume containment check (when POSITION is FLOAT VEC3 + node translation).
    if let Some(bounds) = expected_bounds {
        check_glb_bounds(&g, bin, bvs, accessors, bounds, loc, &mut findings);
    }

    findings
}

fn check_splat_spz_extensions(
    g: &Value,
    bin: &[u8],
    bvs: &[Value],
    loc: &str,
    findings: &mut Vec<ValidationFinding>,
) {
    let mut push_err = |msg: String| {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: msg,
        });
    };
    let Some(meshes) = g.get("meshes").and_then(Value::as_array) else {
        return;
    };
    let ext_used: Vec<&str> = g
        .get("extensionsUsed")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    for (mi, mesh) in meshes.iter().enumerate() {
        let Some(prims) = mesh.get("primitives").and_then(Value::as_array) else {
            continue;
        };
        for (pi, prim) in prims.iter().enumerate() {
            let Some(exts) = prim.get("extensions") else {
                continue;
            };
            let khr_gs = exts.get("KHR_gaussian_splatting");
            let spz_ext = khr_gs
                .and_then(|gs| gs.get("extensions"))
                .and_then(|e| e.get("KHR_gaussian_splatting_compression_spz_2"))
                .or_else(|| exts.get("KHR_gaussian_splatting_compression_spz_2"));
            if khr_gs.is_some() && !ext_used.contains(&"KHR_gaussian_splatting") {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] uses KHR_gaussian_splatting missing from extensionsUsed"
                ));
            }
            let Some(spz_obj) = spz_ext else {
                continue;
            };
            if !ext_used.contains(&"KHR_gaussian_splatting_compression_spz_2") {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] uses KHR_gaussian_splatting_compression_spz_2 missing from extensionsUsed"
                ));
            }
            let Some(bv_idx) = spz_obj
                .get("bufferView")
                .and_then(Value::as_u64)
                .map(|x| x as usize)
            else {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] SPZ extension missing integer bufferView"
                ));
                continue;
            };
            let Some(bv) = bvs.get(bv_idx) else {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] SPZ bufferView {bv_idx} out of range"
                ));
                continue;
            };
            let off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            if off.saturating_add(len) > bin.len() {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] SPZ bufferView[{bv_idx}] exceeds GLB BIN"
                ));
                continue;
            }
            let slice = &bin[off..off + len];
            let mut raw = Vec::new();
            let decoded: &[u8] = if slice.starts_with(b"NGSP") {
                slice
            } else {
                let mut gz = flate2::read::GzDecoder::new(slice);
                if let Err(e) = std::io::Read::read_to_end(&mut gz, &mut raw) {
                    push_err(format!("mesh[{mi}].prim[{pi}] SPZ gzip decode failed: {e}"));
                    continue;
                }
                &raw
            };
            if decoded.len() < 16 || &decoded[0..4] != b"NGSP" {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] SPZ bufferView[{bv_idx}] missing NGSP header"
                ));
                continue;
            }
            let version = u32::from_le_bytes(decoded[4..8].try_into().unwrap());
            let num_points = u32::from_le_bytes(decoded[8..12].try_into().unwrap()) as usize;
            let sh_degree = decoded[12];
            if !(2..=3).contains(&version) || num_points == 0 {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] invalid SPZ version={version} numPoints={num_points}"
                ));
                continue;
            }
            let sh_dim = match sh_degree {
                0 => 0usize,
                1 => 3,
                2 => 8,
                3 => 15,
                _ => {
                    push_err(format!(
                        "mesh[{mi}].prim[{pi}] invalid SPZ shDegree={sh_degree}"
                    ));
                    continue;
                }
            };
            let rot_bytes = if version >= 3 { 4 } else { 3 };
            let expected = 16 + num_points * (9 + 1 + 3 + 3 + rot_bytes + sh_dim * 3);
            if decoded.len() < expected {
                push_err(format!(
                    "mesh[{mi}].prim[{pi}] SPZ payload truncated: {} < {expected} bytes",
                    decoded.len()
                ));
            }
        }
    }

    // Warn on large node.translation (> 100 km) that can cause float32 precision jitter.
    if let Some(nodes) = g.get("nodes").and_then(Value::as_array) {
        for (ni, node) in nodes.iter().enumerate() {
            if let Some(arr) = node.get("translation").and_then(Value::as_array) {
                if let (Some(tx), Some(ty), Some(tz)) = (
                    arr.first().and_then(Value::as_f64),
                    arr.get(1).and_then(Value::as_f64),
                    arr.get(2).and_then(Value::as_f64),
                ) {
                    let mag = (tx * tx + ty * ty + tz * tz).sqrt();
                    if mag > 100_000.0 {
                        findings.push(ValidationFinding {
                            severity: Severity::Warn,
                            location: loc.to_string(),
                            message: format!(
                                "node[{ni}].translation magnitude is {mag:.0} m (> 100 km); push large translations to tileset.json transform to prevent float32 precision jitter"
                            ),
                        });
                    }
                }
            }
        }
    }

    // Warn on KTX2 textures with levelCount == 1 (missing mipmaps -> WebGL shimmering).
    const KTX2_MAGIC: [u8; 12] = [
        0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
    ];
    if let Some(images) = g.get("images").and_then(Value::as_array) {
        for (ii, img) in images.iter().enumerate() {
            if let Some(bv_idx) = img.get("bufferView").and_then(Value::as_u64) {
                if let Some(bv) = bvs.get(bv_idx as usize) {
                    let off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if off.saturating_add(len) <= bin.len() && len >= 44 {
                        let slice = &bin[off..off + len];
                        if slice.starts_with(&KTX2_MAGIC) {
                            let level_count = u32::from_le_bytes(slice[40..44].try_into().unwrap());
                            if level_count == 1 {
                                findings.push(ValidationFinding {
                                    severity: Severity::Warn,
                                    location: loc.to_string(),
                                    message: format!(
                                        "images[{ii}] KTX2 texture has levelCount == 1 (no mipmaps), which can cause texture shimmering in WebGL — remove --no-ktx2-mipmaps"
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

fn check_glb_bounds(
    g: &Value,
    bin: &[u8],
    bvs: &[Value],
    accessors: &[Value],
    bounds: &TileBounds,
    loc: &str,
    findings: &mut Vec<ValidationFinding>,
) {
    let nodes = g.get("nodes").and_then(Value::as_array);
    let meshes = g.get("meshes").and_then(Value::as_array);
    let (Some(nodes), Some(meshes)) = (nodes, meshes) else {
        return;
    };
    let rtc = g
        .get("extensions")
        .and_then(|ext| ext.get("CESIUM_RTC"))
        .and_then(|r| r.get("center"))
        .and_then(Value::as_array)
        .and_then(|a| {
            Some([
                a.first()?.as_f64()?,
                a.get(1)?.as_f64()?,
                a.get(2)?.as_f64()?,
            ])
        });

    for node in nodes {
        let Some(mesh_idx) = node.get("mesh").and_then(Value::as_u64).map(|x| x as usize) else {
            continue;
        };
        let Some(mesh) = meshes.get(mesh_idx) else {
            continue;
        };
        let trans = node
            .get("translation")
            .and_then(Value::as_array)
            .and_then(|a| {
                Some([
                    a.first()?.as_f64()?,
                    a.get(1)?.as_f64()?,
                    a.get(2)?.as_f64()?,
                ])
            })
            .or(rtc)
            .unwrap_or([0.0, 0.0, 0.0]);
        // Only check when node has an ECEF-scale translation (> 100 km from origin).
        if (trans[0] * trans[0] + trans[1] * trans[1] + trans[2] * trans[2]).sqrt() < 100_000.0 {
            continue;
        }
        let Some(prims) = mesh.get("primitives").and_then(Value::as_array) else {
            continue;
        };
        for prim in prims {
            let Some(pos_idx) = prim
                .get("attributes")
                .and_then(|a| a.get("POSITION"))
                .and_then(Value::as_u64)
                .map(|x| x as usize)
            else {
                continue;
            };
            let Some(acc) = accessors.get(pos_idx) else {
                continue;
            };
            if acc.get("componentType").and_then(Value::as_u64) != Some(5126)
                || acc.get("type").and_then(Value::as_str) != Some("VEC3")
            {
                continue;
            }
            let Some(bv_idx) = acc
                .get("bufferView")
                .and_then(Value::as_u64)
                .map(|x| x as usize)
            else {
                continue;
            };
            let Some(bv) = bvs.get(bv_idx) else {
                continue;
            };
            let count = acc.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
            let base = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize
                + acc.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let stride = bv
                .get("byteStride")
                .and_then(Value::as_u64)
                .map(|x| x as usize)
                .unwrap_or(12);
            let step = (count / 64).max(1);
            let mut out_of_bounds = 0usize;
            for i in (0..count).step_by(step) {
                let off = base + i * stride;
                if off + 12 > bin.len() {
                    break;
                }
                let vx = f32::from_le_bytes(bin[off..off + 4].try_into().unwrap_or([0; 4])) as f64;
                let vy =
                    f32::from_le_bytes(bin[off + 4..off + 8].try_into().unwrap_or([0; 4])) as f64;
                let vz =
                    f32::from_le_bytes(bin[off + 8..off + 12].try_into().unwrap_or([0; 4])) as f64;
                // glTF Y-up -> Cesium Z-up conversion is standard for ECEF tiles (Y-up -> Z-up: x, -z, y)
                // Check raw ECEF + translation norm vs region: handle both direct ECEF and Y-up RTC.
                let (ex, ey, ez) = (trans[0] + vx, trans[1] - vz, trans[2] + vy);
                let outside = match bounds {
                    TileBounds::Region([w, s, e, n, min_h, max_h]) => {
                        let (lon, lat, h) = ecef_to_geodetic(ex, ey, ez);
                        lon < w - 1e-4
                            || lon > e + 1e-4
                            || lat < s - 1e-4
                            || lat > n + 1e-4
                            || h < min_h - 5.0
                            || h > max_h + 5.0
                    }
                    TileBounds::Box(b) => {
                        let dx = ex - b[0];
                        let dy = ey - b[1];
                        let dz = ez - b[2];
                        let axes = [[b[3], b[4], b[5]], [b[6], b[7], b[8]], [b[9], b[10], b[11]]];
                        axes.iter().any(|ax| {
                            let len2 = ax[0] * ax[0] + ax[1] * ax[1] + ax[2] * ax[2];
                            if len2 <= 0.0 {
                                false
                            } else {
                                let proj = (dx * ax[0] + dy * ax[1] + dz * ax[2]).abs();
                                proj > len2 + 5.0 * len2.sqrt()
                            }
                        })
                    }
                };
                if outside {
                    out_of_bounds += 1;
                }
            }
            if out_of_bounds > 0 {
                findings.push(ValidationFinding {
                    severity: Severity::Warn,
                    location: loc.to_string(),
                    message: format!(
                        "{out_of_bounds} sampled vertices fall outside tile boundingVolume"
                    ),
                });
                return;
            }
        }
    }
}

/// Validate a `quantized-mesh-1.0` `.terrain` tile against `cesium-native` rules.
pub fn validate_terrain_bytes(
    raw: &[u8],
    loc: &str,
    declared_extensions: &HashSet<String>,
) -> Vec<ValidationFinding> {
    let mut findings = Vec::new();
    let data = match gunzip_if(raw) {
        Ok(d) => d,
        Err(e) => {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Failed to decompress .terrain tile: {e}"),
            });
            return findings;
        }
    };

    // 88-byte QuantizedMeshHeader + 4-byte vertexCount.
    if data.len() < 92 {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("Truncated .terrain tile ({} bytes < 92)", data.len()),
        });
        return findings;
    }

    let read_f64 =
        |off: usize| -> f64 { f64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8])) };
    let read_f32 =
        |off: usize| -> f32 { f32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4])) };
    let read_u32 =
        |off: usize| -> u32 { u32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4])) };

    for off in [0, 8, 16, 32, 40, 48, 56, 64, 72, 80] {
        if !read_f64(off).is_finite() {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Non-finite f64 in QuantizedMeshHeader at offset {off}"),
            });
            return findings;
        }
    }
    let min_h = read_f32(24);
    let max_h = read_f32(28);
    if !min_h.is_finite() || !max_h.is_finite() || min_h > max_h {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("Invalid header heights min={min_h}, max={max_h}"),
        });
    }
    let bs_radius = read_f64(56);
    if bs_radius <= 0.0 {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("boundingSphereRadius must be > 0, got {bs_radius}"),
        });
    }

    let vertex_count = read_u32(88);
    if vertex_count < 3 {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("vertexCount ({vertex_count}) < 3"),
        });
        return findings;
    }

    let mut off = 92usize;
    let vertex_bytes = (vertex_count as usize).saturating_mul(6);
    if off + vertex_bytes + 4 > data.len() {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Truncated vertexData section".to_string(),
        });
        return findings;
    }
    off += vertex_bytes;

    let is_u32 = vertex_count > 65_536;
    if is_u32 && !off.is_multiple_of(4) {
        off += 4 - (off % 4);
    } else if !is_u32 && !off.is_multiple_of(2) {
        off += 1;
    }
    if off + 4 > data.len() {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Missing triangleCount in IndexData".to_string(),
        });
        return findings;
    }
    let tri_count = read_u32(off) as usize;
    off += 4;
    if tri_count == 0 {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "triangleCount == 0".to_string(),
        });
        return findings;
    }
    let idx_elem = if is_u32 { 4 } else { 2 };
    let idx_bytes = tri_count.saturating_mul(3).saturating_mul(idx_elem);
    if off + idx_bytes > data.len() {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Truncated triangle index buffer".to_string(),
        });
        return findings;
    }

    // Decode high-water-mark indices to ensure all indices < vertex_count.
    let mut highest = 0u32;
    for i in 0..(tri_count * 3) {
        let code = if is_u32 {
            read_u32(off + i * 4)
        } else {
            u16::from_le_bytes(
                data[off + i * 2..off + i * 2 + 2]
                    .try_into()
                    .unwrap_or([0; 2]),
            ) as u32
        };
        if code > highest {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("High-water-mark index underflow at index {i} (code={code} > highest={highest})"),
            });
            return findings;
        }
        let idx = highest - code;
        if idx >= vertex_count {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Triangle vertex index {idx} >= vertexCount {vertex_count}"),
            });
            return findings;
        }
        if code == 0 {
            highest += 1;
        }
    }
    off += idx_bytes;

    // Skip 4 edge index lists (west, south, east, north) and verify they stay in bounds.
    for edge in ["west", "south", "east", "north"] {
        if off + 4 > data.len() {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Missing {edge} edge index count"),
            });
            return findings;
        }
        let cnt = read_u32(off) as usize;
        off += 4;
        let bytes = cnt.saturating_mul(idx_elem);
        if off + bytes > data.len() {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Truncated {edge} edge indices"),
            });
            return findings;
        }
        off += bytes;
    }

    // Parse extension headers to verify declared extensions exist.
    let mut found_exts = HashSet::new();
    while off + 5 <= data.len() {
        let ext_id = data[off];
        let ext_len = read_u32(off + 1) as usize;
        off += 5;
        if off + ext_len > data.len() {
            findings.push(ValidationFinding {
                severity: Severity::Error,
                location: loc.to_string(),
                message: format!("Truncated extension id={ext_id} payload"),
            });
            break;
        }
        match ext_id {
            1 => {
                found_exts.insert("octvertexnormals");
            }
            2 => {
                found_exts.insert("watermask");
            }
            4 => {
                found_exts.insert("metadata");
            }
            _ => {}
        }
        off += ext_len;
    }

    for req in ["octvertexnormals", "watermask"] {
        if declared_extensions.contains(req) && !found_exts.contains(req) {
            findings.push(ValidationFinding {
                severity: Severity::Warn,
                location: loc.to_string(),
                message: format!("layer.json declares '{req}' but extension is absent in tile"),
            });
        }
    }

    findings
}

/// Run strict `cesium-native` validation on an unpacked directory (`tileset.json` or `layer.json`).
pub fn validate_directory(dir: &Path, sample_limit: usize) -> Result<ValidationReport> {
    let tileset_path = dir.join("tileset.json");
    if tileset_path.exists() {
        let mut report = ValidationReport::new(dir.display().to_string(), "3dtiles");
        let raw = std::fs::read(&tileset_path)?;
        let doc: Value = serde_json::from_slice(&raw)
            .with_context(|| format!("Invalid JSON in {}", tileset_path.display()))?;
        let mut findings = Vec::new();
        let contents = validate_tileset_json(&doc, "tileset.json", &mut findings);
        for f in findings {
            report.push(f.severity, f.location, f.message);
        }

        let mut to_check: Vec<_> = if sample_limit == 0 {
            contents
        } else {
            contents.into_iter().take(sample_limit).collect()
        };
        if doc
            .get("root")
            .and_then(|r| r.get("implicitTiling"))
            .is_some()
        {
            let mut glb_files = Vec::new();
            collect_files_with_ext(dir, "glb", &mut glb_files);
            if sample_limit > 0 && glb_files.len() > sample_limit {
                glb_files.truncate(sample_limit);
            }
            for p in glb_files {
                let rel = p.strip_prefix(dir).unwrap_or(&p).display().to_string();
                to_check.push((rel, None));
            }
        }
        let tile_findings: Vec<(usize, Vec<ValidationFinding>)> = to_check
            .par_iter()
            .map(|(uri, bounds)| {
                let target = dir.join(uri);
                if !target.exists() {
                    return (
                        1,
                        vec![ValidationFinding {
                            severity: Severity::Error,
                            location: uri.clone(),
                            message: "Referenced content URI does not exist on disk".to_string(),
                        }],
                    );
                }
                if uri.ends_with(".json") {
                    if let Ok(bytes) = std::fs::read(&target) {
                        if let Ok(sub) = serde_json::from_slice::<Value>(&bytes) {
                            let mut sub_f = Vec::new();
                            validate_tileset_json(&sub, uri, &mut sub_f);
                            return (1, sub_f);
                        }
                    }
                    return (1, Vec::new());
                }
                if uri.ends_with(".subtree") {
                    match std::fs::read(&target) {
                        Ok(bytes) => return (1, validate_subtree_bytes(&bytes, uri)),
                        Err(e) => {
                            return (
                                1,
                                vec![ValidationFinding {
                                    severity: Severity::Error,
                                    location: uri.clone(),
                                    message: format!("Cannot read .subtree: {e}"),
                                }],
                            );
                        }
                    }
                }
                if uri.ends_with(".glb") {
                    match std::fs::read(&target) {
                        Ok(bytes) => (1, validate_glb_bytes(&bytes, uri, bounds.as_ref())),
                        Err(e) => (
                            1,
                            vec![ValidationFinding {
                                severity: Severity::Error,
                                location: uri.clone(),
                                message: format!("Cannot read GLB: {e}"),
                            }],
                        ),
                    }
                } else {
                    (0, Vec::new())
                }
            })
            .collect();

        for (cnt, fs) in tile_findings {
            report.checked_tiles += cnt;
            for f in fs {
                report.push(f.severity, f.location, f.message);
            }
        }
        return Ok(report);
    }

    let layer_path = dir.join("layer.json");
    if layer_path.exists() {
        let mut report = ValidationReport::new(dir.display().to_string(), "terrain");
        let raw = std::fs::read(&layer_path)?;
        let doc: Value = serde_json::from_slice(&raw)
            .with_context(|| format!("Invalid JSON in {}", layer_path.display()))?;
        let exts = validate_layer_json(&doc, "layer.json", &mut report);

        // Collect .terrain files under z/x/y.terrain.
        let mut terrain_files = Vec::new();
        collect_files_with_ext(dir, "terrain", &mut terrain_files);
        if sample_limit > 0 && terrain_files.len() > sample_limit {
            terrain_files.truncate(sample_limit);
        }
        let tile_findings: Vec<Vec<ValidationFinding>> = terrain_files
            .par_iter()
            .map(|p| {
                let rel = p.strip_prefix(dir).unwrap_or(p).display().to_string();
                match std::fs::read(p) {
                    Ok(bytes) => validate_terrain_bytes(&bytes, &rel, &exts),
                    Err(e) => vec![ValidationFinding {
                        severity: Severity::Error,
                        location: rel,
                        message: format!("Cannot read .terrain: {e}"),
                    }],
                }
            })
            .collect();
        report.checked_tiles = terrain_files.len();
        for fs in tile_findings {
            for f in fs {
                report.push(f.severity, f.location, f.message);
            }
        }
        return Ok(report);
    }

    anyhow::bail!(
        "Directory '{}' contains neither tileset.json nor layer.json",
        dir.display()
    )
}

fn collect_files_with_ext(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_with_ext(&p, ext, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(p);
        }
    }
}

fn validate_subtree_bytes(data: &[u8], loc: &str) -> Vec<ValidationFinding> {
    let mut findings = Vec::new();
    if data.len() < 24 || &data[0..4] != b"subt" {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: "Invalid .subtree magic header (expected 'subt')".to_string(),
        });
        return findings;
    }
    let ver = u32::from_le_bytes(data[4..8].try_into().unwrap_or([0; 4]));
    let jlen = u64::from_le_bytes(data[8..16].try_into().unwrap_or([0; 8])) as usize;
    let blen = u64::from_le_bytes(data[16..24].try_into().unwrap_or([0; 8])) as usize;
    if ver != 1 || 24 + jlen + blen != data.len() {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!(
                "Invalid .subtree header (version={ver}, json={jlen}, bin={blen}, total={})",
                data.len()
            ),
        });
        return findings;
    }
    if let Err(e) = serde_json::from_slice::<Value>(&data[24..24 + jlen]) {
        findings.push(ValidationFinding {
            severity: Severity::Error,
            location: loc.to_string(),
            message: format!("Malformed .subtree JSON chunk: {e}"),
        });
    }
    findings
}

fn validate_layer_json(doc: &Value, loc: &str, report: &mut ValidationReport) -> HashSet<String> {
    if doc.get("format").and_then(Value::as_str) != Some("quantized-mesh-1.0") {
        report.push(
            Severity::Error,
            loc,
            "layer.json format must be 'quantized-mesh-1.0'",
        );
    }
    if doc
        .get("bounds")
        .and_then(Value::as_array)
        .is_none_or(|b| b.len() != 4)
    {
        report.push(
            Severity::Error,
            loc,
            "layer.json missing 4-element bounds array",
        );
    }
    if let Some(avail) = doc.get("available").and_then(Value::as_array) {
        if avail.is_empty() {
            report.push(
                Severity::Error,
                loc,
                "layer.json missing non-empty 'available' pyramid array",
            );
        } else if avail[0].as_array().is_some_and(Vec::is_empty) {
            report.push(
                Severity::Warn,
                loc,
                "layer.json available[0] is empty (minzoom > 0): CesiumJS Globe may render blank at Fit Extent — rebuild terrain with --min-zoom 0",
            );
        }
    } else {
        report.push(
            Severity::Error,
            loc,
            "layer.json missing non-empty 'available' pyramid array",
        );
    }
    doc.get("extensions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Run strict `cesium-native` validation on a SQLite archive (3D Tiles or Terrain).
pub fn validate_sqlite(
    path: &Path,
    profile: &str,
    sample_limit: usize,
) -> Result<ValidationReport> {
    let mut report = ValidationReport::new(path.display().to_string(), profile);
    let con = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut exts = HashSet::new();
    if profile == "3dtiles" {
        if let Ok(ts_raw) = con.query_row(
            "SELECT value FROM metadata WHERE name='tileset.json'",
            [],
            |r| r.get::<_, String>(0),
        ) {
            match serde_json::from_str::<Value>(&ts_raw) {
                Ok(doc) => {
                    let mut fs = Vec::new();
                    validate_tileset_json(&doc, "metadata[tileset.json]", &mut fs);
                    for f in fs {
                        report.push(f.severity, f.location, f.message);
                    }
                }
                Err(e) => report.push(
                    Severity::Error,
                    "metadata[tileset.json]",
                    format!("Invalid tileset.json: {e}"),
                ),
            }
        } else {
            report.push(
                Severity::Error,
                "metadata",
                "Missing tileset.json entry in metadata table",
            );
        }
    } else if profile == "terrain" {
        if let Ok(lj_raw) = con.query_row(
            "SELECT value FROM metadata WHERE name='layer.json'",
            [],
            |r| r.get::<_, String>(0),
        ) {
            match serde_json::from_str::<Value>(&lj_raw) {
                Ok(doc) => exts = validate_layer_json(&doc, "metadata[layer.json]", &mut report),
                Err(e) => report.push(
                    Severity::Error,
                    "metadata[layer.json]",
                    format!("Invalid layer.json: {e}"),
                ),
            }
        }
    }

    let sql = if sample_limit == 0 {
        "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles".to_string()
    } else {
        format!(
            "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles LIMIT {sample_limit}"
        )
    };
    let mut stmt = con.prepare(&sql)?;
    let rows: Vec<(i64, i64, i64, Vec<u8>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    report.checked_tiles = rows.len();
    let per_tile: Vec<Vec<ValidationFinding>> = rows
        .par_iter()
        .map(|(z, x, y, blob)| {
            let loc = format!("{z}/{x}/{y}");
            match profile {
                "3dtiles" => validate_glb_bytes(blob, &loc, None),
                "terrain" => validate_terrain_bytes(blob, &loc, &exts),
                _ => Vec::new(),
            }
        })
        .collect();
    for fs in per_tile {
        for f in fs {
            report.push(f.severity, f.location, f.message);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn make_glb(json_val: &Value, bin: &[u8]) -> Vec<u8> {
        let mut json_bytes = serde_json::to_vec(json_val).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let mut bin_bytes = bin.to_vec();
        while !bin_bytes.len().is_multiple_of(4) {
            bin_bytes.push(0);
        }
        let total = 12 + 8 + json_bytes.len() + 8 + bin_bytes.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bin_bytes);
        out
    }

    #[test]
    fn validates_clean_glb_and_detects_broken_metadata() {
        let mut bin = Vec::new();
        for _ in 0..3 {
            bin.extend_from_slice(&0.0f32.to_le_bytes());
            bin.extend_from_slice(&0.0f32.to_le_bytes());
            bin.extend_from_slice(&0.0f32.to_le_bytes());
        }
        let good = json!({
            "asset": {"version": "2.0"},
            "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 36}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}]
        });
        let glb = make_glb(&good, &bin);
        assert!(validate_glb_bytes(&glb, "good.glb", None).is_empty());

        let broken = json!({
            "asset": {"version": "2.0"},
            "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 36}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
            "meshes": [{
                "primitives": [{
                    "attributes": {"POSITION": 0},
                    "extensions": {
                        "EXT_mesh_features": {
                            "featureIds": [{"featureCount": 1, "attribute": 0, "propertyTable": 0}]
                        }
                    }
                }]
            }]
        });
        let bad_glb = make_glb(&broken, &bin);
        let findings = validate_glb_bytes(&bad_glb, "bad.glb", None);
        assert!(findings.len() >= 2);
        assert!(findings.iter().all(|f| f.severity == Severity::Error));
    }

    #[test]
    fn validates_terrain_tile_and_detects_truncation() {
        let mut raw = vec![0u8; 92];
        // BoundingSphereRadius = 100.0 at offset 56.
        raw[56..64].copy_from_slice(&100.0f64.to_le_bytes());
        // vertexCount = 3 at offset 88.
        raw[88..92].copy_from_slice(&3u32.to_le_bytes());
        // u, v, h (3 * 3 * 2 = 18 bytes).
        raw.extend_from_slice(&[0u8; 18]);
        // triangleCount = 1 (u32), followed by 3 u16 HWM codes (0, 0, 0) -> indices 0, 1, 2.
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&[0u8; 6]);
        // 4 edge index counts = 0.
        raw.extend_from_slice(&[0u8; 16]);

        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&raw).unwrap();
        let compressed = gz.finish().unwrap();

        let exts = HashSet::new();
        assert!(validate_terrain_bytes(&compressed, "0/0/0.terrain", &exts).is_empty());

        let trunc = validate_terrain_bytes(&raw[..40], "bad.terrain", &exts);
        assert_eq!(trunc.len(), 1);
        assert_eq!(trunc[0].severity, Severity::Error);
    }

    #[test]
    fn warns_on_silent_failure_pitfalls() {
        // 1. layer.json with empty available[0]
        let mut rep = ValidationReport::default();
        let layer = json!({
            "format": "quantized-mesh-1.0",
            "bounds": [0.0, 0.0, 1.0, 1.0],
            "available": [[], [{"startX": 0, "startY": 0, "endX": 0, "endY": 0}]]
        });
        validate_layer_json(&layer, "layer.json", &mut rep);
        assert_eq!(rep.errors, 0);
        assert_eq!(rep.warnings, 1);
        assert!(rep.findings[0].message.contains("available[0]"));

        // 2. GLB with large node.translation + 1-mip KTX2
        let mut bin = Vec::new();
        for _ in 0..3 {
            bin.extend_from_slice(&0.0f32.to_le_bytes());
            bin.extend_from_slice(&0.0f32.to_le_bytes());
            bin.extend_from_slice(&0.0f32.to_le_bytes());
        }
        let ktx_off = bin.len();
        let mut ktx = vec![0u8; 48];
        ktx[0..12].copy_from_slice(&[
            0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
        ]);
        ktx[40..44].copy_from_slice(&1u32.to_le_bytes());
        bin.extend_from_slice(&ktx);

        let doc = json!({
            "asset": {"version": "2.0"},
            "nodes": [{"mesh": 0, "translation": [4200000.0, 170000.0, 4700000.0]}],
            "images": [{"bufferView": 1, "mimeType": "image/ktx2"}],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": ktx_off, "byteLength": 48}
            ],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}]
        });
        let glb = make_glb(&doc, &bin);
        let findings = validate_glb_bytes(&glb, "warn.glb", None);
        assert!(findings
            .iter()
            .any(|f| f.severity == Severity::Warn && f.message.contains("100 km")));
        assert!(findings
            .iter()
            .any(|f| f.severity == Severity::Warn && f.message.contains("levelCount == 1")));
    }
}
