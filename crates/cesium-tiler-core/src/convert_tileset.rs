//! 3D Tiles 1.1 `implicitTiling` to explicit `tileset.json` converter.
//!
//! Role in the pipeline: materializes OGC 3D Tiles 1.1 implicit quadtree or
//! octree pyramids (`.subtree` availability bitstreams + template URIs) into a
//! standard explicit `tileset.json` hierarchy for engines or tools that do not
//! yet support `implicitTiling`. Empty tiles are pruned automatically.

use crate::implicit_tiling::{level_bit_offset, morton2d, morton3d, ImplicitScheme};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Options for [`convert_implicit_to_explicit`].
#[derive(Debug, Clone)]
pub struct ConvertTilesetConfig {
    /// Input directory containing an implicit 3D Tiles 1.1 `tileset.json`.
    pub input: PathBuf,
    /// Output directory where the explicit `tileset.json` is written.
    pub output: PathBuf,
    /// Optional maximum relative subdivision depth (`0` = root only).
    pub max_depth: Option<u8>,
    /// Copy referenced `.glb` tile payloads into `output` (self-contained).
    pub copy_assets: bool,
}

/// Summary metrics returned by [`convert_implicit_to_explicit`].
#[derive(Debug, Clone)]
pub struct ConvertTilesetStats {
    /// Total explicit tiles emitted (including intermediate nodes).
    pub node_count: usize,
    /// Tiles with content URIs emitted.
    pub content_tiles: usize,
    /// Output `tileset.json` path.
    pub output_tileset: PathBuf,
}

enum Availability {
    Constant(bool),
    Bits(Vec<u8>),
}

impl Availability {
    fn is_set(&self, idx: usize) -> bool {
        match self {
            Self::Constant(v) => *v,
            Self::Bits(bytes) => {
                let b = idx / 8;
                let bit = idx % 8;
                bytes.get(b).is_some_and(|byte| (byte >> bit) & 1 != 0)
            }
        }
    }
}

struct ParsedSubtree {
    tile_avail: Availability,
    content_avail: Availability,
    child_avail: Availability,
}

fn parse_availability(obj: Option<&Value>, bvs: &[Value], bin: &[u8]) -> Result<Availability> {
    let Some(obj) = obj else {
        return Ok(Availability::Constant(false));
    };
    if let Some(c) = obj.get("constant").and_then(Value::as_u64) {
        return Ok(Availability::Constant(c != 0));
    }
    let Some(bitstream_idx) = obj
        .get("bitstream")
        .or_else(|| obj.get("bufferView"))
        .and_then(Value::as_u64)
        .map(|x| x as usize)
    else {
        return Ok(Availability::Constant(false));
    };
    let bv = bvs.get(bitstream_idx).ok_or_else(|| {
        anyhow::anyhow!("Subtree bitstream bufferView {bitstream_idx} out of range")
    })?;
    let off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
    if off.saturating_add(len) > bin.len() {
        bail!("Subtree bufferView[{bitstream_idx}] exceeds BIN chunk");
    }
    Ok(Availability::Bits(bin[off..off + len].to_vec()))
}

fn read_subtree(path: &Path) -> Result<ParsedSubtree> {
    let raw = std::fs::read(path)
        .with_context(|| format!("Failed to read subtree '{}'", path.display()))?;
    if raw.len() < 24 || &raw[0..4] != b"subt" {
        bail!("'{}' is not a valid 3D Tiles .subtree file", path.display());
    }
    let json_len = u64::from_le_bytes(raw[8..16].try_into().unwrap()) as usize;
    let bin_len = u64::from_le_bytes(raw[16..24].try_into().unwrap()) as usize;
    if 24 + json_len + bin_len > raw.len() {
        bail!("Subtree '{}' truncated", path.display());
    }
    let json_val: Value = serde_json::from_slice(&raw[24..24 + json_len])?;
    let bin = &raw[24 + json_len..24 + json_len + bin_len];
    let bvs = json_val
        .get("bufferViews")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let tile_avail = parse_availability(json_val.get("tileAvailability"), bvs, bin)?;
    let content_avail = parse_availability(
        json_val
            .get("contentAvailability")
            .and_then(|v| v.as_array().and_then(|a| a.first()).or(Some(v))),
        bvs,
        bin,
    )?;
    let child_avail = parse_availability(
        json_val
            .get("childSubtreeAvailability")
            .or_else(|| json_val.get("subtreeAvailability")),
        bvs,
        bin,
    )?;

    Ok(ParsedSubtree {
        tile_avail,
        content_avail,
        child_avail,
    })
}

fn expand_template(tpl: &str, level: u32, x: u32, y: u32, z: u32) -> String {
    let mut out = String::with_capacity(tpl.len() + 16);
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let key = &after[..close];
            match key {
                "level" => {
                    let _ = write!(out, "{level}");
                }
                "x" => {
                    let _ = write!(out, "{x}");
                }
                "y" => {
                    let _ = write!(out, "{y}");
                }
                "z" => {
                    let _ = write!(out, "{z}");
                }
                other => {
                    out.push('{');
                    out.push_str(other);
                    out.push('}');
                }
            }
            rest = &after[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn subdivide_bv(
    root_bv: &Value,
    scheme: ImplicitScheme,
    level: u32,
    x: u32,
    y: u32,
    z: u32,
) -> Value {
    let denom = (1u64 << level) as f64;
    if let Some(arr) = root_bv.get("region").and_then(Value::as_array) {
        if arr.len() == 6 {
            let w = arr[0].as_f64().unwrap_or(0.0);
            let s = arr[1].as_f64().unwrap_or(0.0);
            let e = arr[2].as_f64().unwrap_or(0.0);
            let n = arr[3].as_f64().unwrap_or(0.0);
            let min_h = arr[4].as_f64().unwrap_or(0.0);
            let max_h = arr[5].as_f64().unwrap_or(100.0);
            let dx = (e - w) / denom;
            let dy = (n - s) / denom;
            let (h0, h1) = if scheme == ImplicitScheme::Octree {
                let dz = (max_h - min_h) / denom;
                (min_h + z as f64 * dz, min_h + (z + 1) as f64 * dz)
            } else {
                (min_h, max_h)
            };
            return json!({
                "region": [
                    w + x as f64 * dx,
                    s + y as f64 * dy,
                    w + (x + 1) as f64 * dx,
                    s + (y + 1) as f64 * dy,
                    h0,
                    h1
                ]
            });
        }
    }
    if let Some(arr) = root_bv.get("box").and_then(Value::as_array) {
        if arr.len() == 12 {
            let b: Vec<f64> = arr.iter().filter_map(Value::as_f64).collect();
            if b.len() == 12 {
                let inv = 1.0 / denom;
                let fx = (2.0 * x as f64 + 1.0) * inv - 1.0;
                let fy = (2.0 * y as f64 + 1.0) * inv - 1.0;
                let fz = if scheme == ImplicitScheme::Octree {
                    (2.0 * z as f64 + 1.0) * inv - 1.0
                } else {
                    0.0
                };
                let z_scale = if scheme == ImplicitScheme::Octree {
                    inv
                } else {
                    1.0
                };
                return json!({
                    "box": [
                        b[0] + fx * b[3] + fy * b[6] + fz * b[9],
                        b[1] + fx * b[4] + fy * b[7] + fz * b[10],
                        b[2] + fx * b[5] + fy * b[8] + fz * b[11],
                        b[3] * inv, b[4] * inv, b[5] * inv,
                        b[6] * inv, b[7] * inv, b[8] * inv,
                        b[9] * z_scale, b[10] * z_scale, b[11] * z_scale
                    ]
                });
            }
        }
    }
    root_bv.clone()
}

/// Convert an implicit 3D Tiles 1.1 `tileset.json` + `.subtree` hierarchy into
/// an explicit `tileset.json` hierarchy.
pub fn convert_implicit_to_explicit(cfg: &ConvertTilesetConfig) -> Result<ConvertTilesetStats> {
    let in_ts = if cfg.input.is_file() {
        cfg.input.clone()
    } else {
        cfg.input.join("tileset.json")
    };
    let in_dir = in_ts.parent().unwrap_or_else(|| Path::new("."));
    let raw =
        std::fs::read(&in_ts).with_context(|| format!("Failed to read '{}'", in_ts.display()))?;
    let mut doc: Value = serde_json::from_slice(&raw)?;

    let root = doc
        .get("root")
        .ok_or_else(|| anyhow::anyhow!("'{}' missing root", in_ts.display()))?;
    let imp = root.get("implicitTiling").ok_or_else(|| {
        anyhow::anyhow!("'{}' root has no implicitTiling object", in_ts.display())
    })?;
    let scheme = match imp
        .get("subdivisionScheme")
        .and_then(Value::as_str)
        .unwrap_or("QUADTREE")
    {
        "OCTREE" => ImplicitScheme::Octree,
        _ => ImplicitScheme::Quadtree,
    };
    let subtree_levels = imp
        .get("subtreeLevels")
        .and_then(Value::as_u64)
        .unwrap_or(1) as u8;
    let available_levels = imp
        .get("availableLevels")
        .and_then(Value::as_u64)
        .unwrap_or(subtree_levels as u64) as u8;
    let max_level = cfg
        .max_depth
        .map_or(available_levels.saturating_sub(1), |d| {
            d.min(available_levels.saturating_sub(1))
        });

    let subtree_tpl = imp
        .get("subtrees")
        .and_then(|s| s.get("uri"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("implicitTiling missing subtrees.uri"))?;
    let content_tpl = root
        .get("content")
        .and_then(|c| c.get("uri"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("implicitTiling root missing content.uri template"))?;

    let root_bv = root
        .get("boundingVolume")
        .ok_or_else(|| anyhow::anyhow!("root missing boundingVolume"))?;
    let root_ge = root
        .get("geometricError")
        .and_then(Value::as_f64)
        .unwrap_or(512.0);
    let refine = root
        .get("refine")
        .and_then(Value::as_str)
        .unwrap_or("REPLACE");

    std::fs::create_dir_all(&cfg.output)?;

    struct Ctx<'a> {
        in_dir: &'a Path,
        out_dir: &'a Path,
        scheme: ImplicitScheme,
        subtree_levels: u8,
        max_level: u8,
        subtree_tpl: &'a str,
        content_tpl: &'a str,
        root_bv: &'a Value,
        root_ge: f64,
        refine: &'a str,
        copy_assets: bool,
        created_dirs: HashSet<PathBuf>,
        node_count: usize,
        content_tiles: usize,
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        ctx: &mut Ctx<'_>,
        subtree: &ParsedSubtree,
        sub_root_level: u8,
        level: u8,
        x: u32,
        y: u32,
        z: u32,
        rx: u32,
        ry: u32,
        rz: u32,
    ) -> Result<Option<Value>> {
        if level > ctx.max_level {
            return Ok(None);
        }
        let rel_lvl = level - sub_root_level;
        let bit_idx = level_bit_offset(ctx.scheme, rel_lvl)
            + match ctx.scheme {
                ImplicitScheme::Quadtree => morton2d(rx, ry),
                ImplicitScheme::Octree => morton3d(rx, ry, rz),
            };
        if !subtree.tile_avail.is_set(bit_idx) {
            return Ok(None);
        }

        let mut node = Map::new();
        node.insert(
            "boundingVolume".into(),
            subdivide_bv(ctx.root_bv, ctx.scheme, level as u32, x, y, z),
        );
        node.insert(
            "geometricError".into(),
            json!(ctx.root_ge / (1u64 << level) as f64),
        );
        node.insert("refine".into(), json!(ctx.refine));

        if subtree.content_avail.is_set(bit_idx) {
            let rel_uri = expand_template(ctx.content_tpl, level as u32, x, y, z);
            let src_file = ctx.in_dir.join(&rel_uri);
            if src_file.exists() {
                if ctx.copy_assets {
                    let dst_file = ctx.out_dir.join(&rel_uri);
                    if let Some(p) = dst_file.parent() {
                        if ctx.created_dirs.insert(p.to_path_buf()) {
                            std::fs::create_dir_all(p)?;
                        }
                    }
                    std::fs::copy(&src_file, &dst_file)?;
                }
                node.insert("content".into(), json!({ "uri": rel_uri }));
                ctx.content_tiles += 1;
            }
        }

        let mut children = Vec::new();
        if level < ctx.max_level {
            let next_lvl = level + 1;
            let z_range = if ctx.scheme == ImplicitScheme::Octree {
                2
            } else {
                1
            };
            let next_rel = next_lvl - sub_root_level;
            if next_rel >= ctx.subtree_levels {
                // Step into child subtree at (next_lvl, cx, cy, cz)
                for dz in 0..z_range {
                    for dy in 0..2u32 {
                        for dx in 0..2u32 {
                            let (cx, cy, cz) = (x * 2 + dx, y * 2 + dy, z * 2 + dz);
                            let (crx, cry, crz) = (rx * 2 + dx, ry * 2 + dy, rz * 2 + dz);
                            let child_morton = match ctx.scheme {
                                ImplicitScheme::Quadtree => morton2d(crx, cry),
                                ImplicitScheme::Octree => morton3d(crx, cry, crz),
                            };
                            if !subtree.child_avail.is_set(child_morton) {
                                continue;
                            }
                            let sub_uri =
                                expand_template(ctx.subtree_tpl, next_lvl as u32, cx, cy, cz);
                            let sub_path = ctx.in_dir.join(sub_uri);
                            if sub_path.exists() {
                                let child_sub = read_subtree(&sub_path)?;
                                if let Some(ch) = build_node(
                                    ctx, &child_sub, next_lvl, next_lvl, cx, cy, cz, 0, 0, 0,
                                )? {
                                    children.push(ch);
                                }
                            }
                        }
                    }
                }
            } else {
                for dz in 0..z_range {
                    for dy in 0..2u32 {
                        for dx in 0..2u32 {
                            if let Some(ch) = build_node(
                                ctx,
                                subtree,
                                sub_root_level,
                                next_lvl,
                                x * 2 + dx,
                                y * 2 + dy,
                                z * 2 + dz,
                                rx * 2 + dx,
                                ry * 2 + dy,
                                rz * 2 + dz,
                            )? {
                                children.push(ch);
                            }
                        }
                    }
                }
            }
        }
        if !children.is_empty() {
            node.insert("children".into(), Value::Array(children));
        }

        ctx.node_count += 1;
        Ok(Some(Value::Object(node)))
    }

    let root_sub_uri = expand_template(subtree_tpl, 0, 0, 0, 0);
    let root_sub = read_subtree(&in_dir.join(root_sub_uri))?;
    let mut ctx = Ctx {
        in_dir,
        out_dir: &cfg.output,
        scheme,
        subtree_levels,
        max_level,
        subtree_tpl,
        content_tpl,
        root_bv,
        root_ge,
        refine,
        copy_assets: cfg.copy_assets,
        created_dirs: HashSet::new(),
        node_count: 0,
        content_tiles: 0,
    };

    let explicit_root = build_node(&mut ctx, &root_sub, 0, 0, 0, 0, 0, 0, 0, 0)?
        .ok_or_else(|| anyhow::anyhow!("Root tile is marked unavailable in subtree"))?;
    let node_count = ctx.node_count;
    let content_tiles = ctx.content_tiles;

    doc["asset"]["version"] = json!("1.1");
    doc["asset"]["generator"] = json!("cesium-tiler convert-tileset");
    doc["root"] = explicit_root;

    let out_tileset = cfg.output.join("tileset.json");
    std::fs::write(&out_tileset, serde_json::to_vec_pretty(&doc)?)?;
    Ok(ConvertTilesetStats {
        node_count,
        content_tiles,
        output_tileset: out_tileset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implicit_tiling::encode_quadtree_subtree;

    #[test]
    fn converts_implicit_quadtree_to_explicit_tileset() {
        let tmp = std::env::temp_dir().join("cesium_convert_implicit_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let in_dir = tmp.join("implicit");
        let out_dir = tmp.join("explicit");
        std::fs::create_dir_all(in_dir.join("subtrees")).unwrap();
        std::fs::create_dir_all(in_dir.join("1/1")).unwrap();
        std::fs::write(in_dir.join("1/1/0.glb"), b"glTF_DUMMY").unwrap();

        let sub = encode_quadtree_subtree(2, &[(1, 1, 0)]).unwrap();
        std::fs::write(in_dir.join("subtrees/0.0.0.subtree"), sub).unwrap();

        let ts = json!({
            "asset": { "version": "1.1" },
            "geometricError": 256.0,
            "root": {
                "boundingVolume": {
                    "region": [
                        2.0_f64.to_radians(),
                        48.0_f64.to_radians(),
                        2.1_f64.to_radians(),
                        48.1_f64.to_radians(),
                        0.0,
                        100.0
                    ]
                },
                "geometricError": 256.0,
                "refine": "REPLACE",
                "content": { "uri": "{level}/{x}/{y}.glb" },
                "implicitTiling": {
                    "subdivisionScheme": "QUADTREE",
                    "subtreeLevels": 2,
                    "availableLevels": 2,
                    "subtrees": { "uri": "subtrees/{level}.{x}.{y}.subtree" }
                }
            }
        });
        std::fs::write(
            in_dir.join("tileset.json"),
            serde_json::to_vec(&ts).unwrap(),
        )
        .unwrap();

        let stats = convert_implicit_to_explicit(&ConvertTilesetConfig {
            input: in_dir,
            output: out_dir.clone(),
            max_depth: None,
            copy_assets: true,
        })
        .unwrap();
        assert_eq!(stats.node_count, 2);
        assert_eq!(stats.content_tiles, 1);
        assert!(out_dir.join("1/1/0.glb").exists());

        let out_doc: Value =
            serde_json::from_slice(&std::fs::read(&stats.output_tileset).unwrap()).unwrap();
        assert!(out_doc["root"].get("implicitTiling").is_none());
        assert_eq!(
            out_doc["root"]["children"][0]["content"]["uri"],
            "1/1/0.glb"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
