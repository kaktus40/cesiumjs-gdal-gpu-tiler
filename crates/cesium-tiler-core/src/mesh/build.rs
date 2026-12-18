//! # Photogrammetric Mesh Build Orchestration
//!
//! This module implements the core of **Increment 3F**: turning a parsed
//! [`ObjMesh`] into a streamable OGC 3D Tiles 1.1 pyramid on disk.
//!
//! ## Pipeline
//!
//! 1. Parse the mesh (already done by [`crate::mesh::io`]).
//! 2. Build an adaptive octree ([`crate::mesh::octree::build_octree`]).
//! 3. For every **leaf** node, extract the sub-mesh (vertices referenced by
//!    its triangles, UVs/normals/materials carried verbatim), optionally
//!    simplify with QEM, encode as `.glb` ([`crate::mesh::glb::encode_mesh_glb`]).
//! 4. Write the `.glb` files under `output/` and a `tileset.json` whose tree
//!    mirrors the octree (bounding volumes, geometric errors, `refine: REPLACE`).
//!
//! ## Scope
//!
//! This first version targets **directory output** and a single input OBJ. SQLite
//! container output and multi-LOD QEM levels are deferred to follow-ups. The
//! geo-referencing transform (ECEF matrix) is left to the caller / tileset
//! consumer; vertices are written in their local frame.

use super::atlas::{build_submesh_atlas, AtlasConfig};
use super::georef::{georeference_mesh, node_region_bounds};
use super::glb::{encode_mesh_glb_with_texture, EmbeddedTexture};
use super::octree::{build_octree, OctreeConfig, OctreeNode};
use super::qem::{simplify, QemConfig};
use super::types::{ObjMesh, ObjTriangle, ObjVertex};
use crate::gdal_io::{read_image_rgba, VerticalDatumMode};
use crate::gzip_fast::{gzip_compress_if_beneficial, GZIP_MIN_SIZE};
use crate::imagery::{encode_drape_texture_with_options, DrapeTextureFormat, Ktx2Options};
use crate::meshopt_codec::MeshCompression;
use crate::splats::UpAxis;
use crate::storage::OutputFormat;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Configuration for [`build_mesh`].
#[derive(Debug, Clone)]
pub struct MeshBuildConfig {
    /// Input OBJ mesh (already parsed).
    pub mesh: ObjMesh,
    /// Output directory (created if missing) or `.sqlite` archive path.
    pub output: PathBuf,
    /// Output container format (`Dir` or `Sqlite`).
    pub output_format: OutputFormat,
    /// Octree configuration.
    pub octree: OctreeConfig,
    /// Geometry compression mode for `.glb` output.
    pub compression: MeshCompression,
    /// Whether to gzip-compress `.glb` files.
    pub gzip: bool,
    /// Optional QEM target triangle ratio per node (default: `Some(0.5)`;
    /// `None` disables QEM and emits leaf tiles only).
    pub qem_ratio: Option<f32>,
    /// Whether to repack per-material textures into a single atlas and remap UVs.
    pub atlas: bool,
    /// Maximum atlas side length in pixels when `atlas` is enabled.
    pub atlas_max_size: u32,
    /// Image codec used when embedding the composited atlas texture (`Jpeg`, `Webp`, or `Ktx2`).
    pub atlas_format: DrapeTextureFormat,
    /// Texture encoding quality (`1..=100`) when `atlas` is enabled.
    pub atlas_quality: u8,
    /// Fine-grained KTX2 encoding options (`Uastc`/`Etc1s`, mipmaps, Zstd level) when `atlas_format == Ktx2`.
    pub ktx2: Ktx2Options,
    /// Optional local placement origin `LON,LAT,ALT` for un-georeferenced meshes.
    pub origin: Option<[f64; 3]>,
    /// Input up-axis convention used when placing local coordinates via `origin`.
    pub up_axis: UpAxis,
    /// Optional source CRS (e.g. `EPSG:2154`) when vertices are already projected.
    pub source_srs: Option<String>,
    /// Vertical datum conversion applied to input altitudes.
    pub vertical_datum: VerticalDatumMode,
    /// Optional geoid raster file or directory.
    pub geoid_grid: Option<PathBuf>,
    /// Constant vertical shift in meters added after geoid conversion.
    pub vertical_shift: f64,
}

impl Default for MeshBuildConfig {
    fn default() -> Self {
        Self {
            mesh: ObjMesh::default(),
            output: PathBuf::from("./output/mesh"),
            output_format: OutputFormat::Dir,
            octree: OctreeConfig::default(),
            compression: MeshCompression::Quantize,
            gzip: false,
            qem_ratio: Some(0.5),
            atlas: false,
            atlas_max_size: 2048,
            atlas_format: DrapeTextureFormat::Jpeg,
            atlas_quality: 80,
            ktx2: Ktx2Options::default(),
            origin: None,
            up_axis: UpAxis::Y,
            source_srs: None,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
        }
    }
}

/// Summary metrics returned by [`build_mesh`].
#[derive(Debug, Clone)]
pub struct MeshBuildStats {
    pub leaves_written: u64,
    pub total_bytes: u64,
    pub node_count: usize,
    pub leaf_count: usize,
    pub max_depth: u32,
    pub elapsed_secs: f64,
}

/// Build an OGC 3D Tiles 1.1 mesh pyramid (directory output) from a parsed
/// [`ObjMesh`].
pub fn build_mesh(cfg: &MeshBuildConfig) -> Result<MeshBuildStats> {
    let t0 = Instant::now();
    if cfg.mesh.triangles.is_empty() {
        bail!("build-mesh requires a non-empty mesh");
    }

    let is_sqlite = cfg.output_format == OutputFormat::Sqlite;
    if !is_sqlite {
        fs::create_dir_all(&cfg.output)
            .with_context(|| format!("Cannot create output dir '{}'", cfg.output.display()))?;
    } else if let Some(parent) = cfg.output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    // Georeference vertices into WGS84 ECEF when requested.
    let mut mesh = cfg.mesh.clone();
    let georeferenced = georeference_mesh(
        &mut mesh,
        cfg.origin,
        cfg.up_axis,
        cfg.source_srs.as_deref(),
        cfg.vertical_datum,
        cfg.geoid_grid.as_deref(),
        cfg.vertical_shift,
    )?;

    // Decode per-material textures once when `--atlas` is enabled; each octree
    // node will crop, optionally downsample (for interior LODs), and pack only
    // the materials & UV regions it actually references.
    let decoded_textures: Vec<Option<(u32, u32, Vec<u8>)>> = if cfg.atlas {
        let base_dir = mesh
            .mtllib
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        mesh.materials
            .iter_mut()
            .map(|mat| {
                std::mem::take(&mut mat.embedded_rgba).or_else(|| {
                    mat.map_kd.as_ref().and_then(|rel| {
                        let direct = Path::new(rel);
                        if direct.exists() {
                            read_image_rgba(direct)
                        } else {
                            read_image_rgba(&base_dir.join(rel))
                        }
                    })
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let octree = build_octree(&mesh, &cfg.octree);

    let mut collected: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut leaves_written = 0u64;

    // Recursive emission. Returns the tileset JSON value for this node.
    #[allow(clippy::too_many_arguments)]
    fn emit_node(
        node: &OctreeNode,
        mesh: &ObjMesh,
        cfg: &MeshBuildConfig,
        output: &Path,
        prefix: &str,
        total_bytes: &mut u64,
        leaves_written: &mut u64,
        georeferenced: bool,
        decoded_textures: &[Option<(u32, u32, Vec<u8>)>],
        collected: &mut Vec<(String, Vec<u8>)>,
    ) -> Result<serde_json::Value> {
        let b = &node.bounds;
        let cx = (b.min[0] + b.max[0]) * 0.5;
        let cy = (b.min[1] + b.max[1]) * 0.5;
        let cz = (b.min[2] + b.max[2]) * 0.5;
        let hx = (b.max[0] - b.min[0]) * 0.5;
        let hy = (b.max[1] - b.min[1]) * 0.5;
        let hz = (b.max[2] - b.min[2]) * 0.5;

        // Collect the triangle indices covered by this node (leaves store them
        // directly; interior nodes aggregate their descendants).
        let node_tris = collect_node_triangles(node);

        // Only emit a content payload when there is geometry to encode. Leaves
        // always carry content; interior nodes carry a simplified LOD mesh when
        // QEM is enabled, giving a true multi-LOD REPLACE pyramid.
        let emit_content = node.is_leaf || cfg.qem_ratio.is_some();

        // Recurse children first (so interior nodes can both carry a simplified
        // LOD mesh and reference their children).
        let mut children: Vec<serde_json::Value> = Vec::new();
        if !node.is_leaf {
            for (i, child) in node.children.iter().enumerate() {
                let child_prefix = if prefix.is_empty() {
                    format!("{}", i)
                } else {
                    format!("{}/{}", prefix, i)
                };
                let child_val = emit_node(
                    child,
                    mesh,
                    cfg,
                    output,
                    &child_prefix,
                    total_bytes,
                    leaves_written,
                    georeferenced,
                    decoded_textures,
                    collected,
                )?;
                children.push(child_val);
            }
        }

        // Optionally write a content payload.
        let content_uri = if emit_content && !node_tris.is_empty() {
            let mut sub = extract_submesh(mesh, &node_tris);
            if let Some(ratio) = cfg.qem_ratio {
                let target = ((sub.triangle_count() as f32) * ratio).max(1.0) as usize;
                sub = simplify(
                    &sub,
                    &QemConfig {
                        target_triangles: target,
                    },
                );
            }
            if sub.vertices.is_empty() || sub.triangles.is_empty() {
                None
            } else {
                let node_tex = if !decoded_textures.is_empty() {
                    let atlas_cfg = AtlasConfig {
                        max_size: cfg.atlas_max_size,
                        allow_rotation: true,
                    };
                    let downsample_shift = if node.is_leaf { 0 } else { 1 };
                    if let Some(sa) = build_submesh_atlas(
                        &mut sub,
                        decoded_textures,
                        &atlas_cfg,
                        downsample_shift,
                    ) {
                        let bytes = encode_drape_texture_with_options(
                            &sa.rgba,
                            sa.width as usize,
                            sa.height as usize,
                            cfg.atlas_format,
                            cfg.atlas_quality,
                            cfg.ktx2,
                        )
                        .context("encode per-tile sub-atlas texture")?;
                        Some(EmbeddedTexture {
                            bytes,
                            format: cfg.atlas_format,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let glb = encode_mesh_glb_with_texture(&sub, cfg.compression, node_tex.as_ref())
                    .context("encode mesh glb")?;
                let payload = if cfg.gzip {
                    gzip_compress_if_beneficial(&glb, 9, GZIP_MIN_SIZE)?
                } else {
                    glb
                };
                let uri = format!("{}.glb", prefix);
                if cfg.output_format != OutputFormat::Sqlite {
                    let file_path = output.join(&uri);
                    if let Some(parent) = file_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&file_path, &payload)
                        .with_context(|| format!("Cannot write '{}'", file_path.display()))?;
                } else {
                    collected.push((uri.clone(), payload.clone()));
                }
                *total_bytes += payload.len() as u64;
                *leaves_written += 1;
                Some(uri)
            }
        } else {
            None
        };

        let bounding_volume = if georeferenced {
            if let Some(region) = node_region_bounds(mesh, &node_tris) {
                json!({ "region": [region[0], region[1], region[2], region[3], region[4], region[5]] })
            } else {
                json!({ "box": [cx, cy, cz, hx, 0.0, 0.0, 0.0, hy, 0.0, 0.0, 0.0, hz] })
            }
        } else {
            json!({ "box": [cx, cy, cz, hx, 0.0, 0.0, 0.0, hy, 0.0, 0.0, 0.0, hz] })
        };
        let mut obj = json!({
            "boundingVolume": bounding_volume,
            "geometricError": node.geometric_error,
            "refine": "REPLACE"
        });
        if let Some(uri) = content_uri {
            obj["content"] = json!({ "uri": uri });
        }
        if !children.is_empty() {
            obj["children"] = json!(children);
        }
        Ok(obj)
    }

    let root_val = emit_node(
        &octree,
        &mesh,
        cfg,
        &cfg.output,
        "root",
        &mut total_bytes,
        &mut leaves_written,
        georeferenced,
        &decoded_textures,
        &mut collected,
    )?;

    let tileset = json!({
        "asset": { "version": "1.1", "gltfUpAxis": "Y" },
        "geometricError": octree.geometric_error,
        "root": root_val
    });
    let tileset_str = serde_json::to_string_pretty(&tileset)?;
    if cfg.output_format == OutputFormat::Sqlite {
        use rusqlite::params;
        let conn = rusqlite::Connection::open(&cfg.output).context("Cannot open sqlite output")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mesh_tiles (key TEXT PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS metadata (name TEXT PRIMARY KEY, value TEXT);",
        )?;
        for (k, v) in &collected {
            conn.execute(
                "INSERT OR REPLACE INTO mesh_tiles (key, data) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO metadata (name, value) VALUES ('tileset.json', ?1)",
            params![tileset_str],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO metadata (name, value) VALUES ('name', 'cesium-tiler-mesh')",
            [],
        )?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    } else {
        fs::write(cfg.output.join("tileset.json"), &tileset_str)
            .context("Cannot write tileset.json")?;
    }

    Ok(MeshBuildStats {
        leaves_written,
        total_bytes,
        node_count: octree.node_count(),
        leaf_count: octree.leaf_count(),
        max_depth: octree.max_depth(),
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

/// Collect all triangle indices covered by `node` (its own for leaves, or the
/// union of its descendants for interior nodes).
fn collect_node_triangles(node: &OctreeNode) -> Vec<usize> {
    if node.is_leaf {
        return node.triangle_indices.clone();
    }
    let mut out = Vec::new();
    for c in &node.children {
        out.extend(collect_node_triangles(c));
    }
    out
}

/// Extract a sub-mesh containing only the triangles listed in `tri_indices`.
///
/// Vertices referenced by those triangles are remapped to a compact index space;
/// UVs, normals and materials are carried over verbatim (indices remain valid
/// because the full arrays are copied).
fn extract_submesh(mesh: &ObjMesh, tri_indices: &[usize]) -> ObjMesh {
    let mut vert_map: HashMap<i32, u32> = HashMap::new();
    let mut new_vertices: Vec<ObjVertex> = Vec::new();
    let mut new_triangles: Vec<ObjTriangle> = Vec::with_capacity(tri_indices.len());

    for &ti in tri_indices {
        if ti >= mesh.triangles.len() {
            continue;
        }
        let tri = mesh.triangles[ti];
        let mut new_tri = tri;
        for slot in 0..3 {
            let vi = tri.v[slot];
            if vi < 0 {
                continue;
            }
            let new_idx = *vert_map.entry(vi).or_insert_with(|| {
                let idx = new_vertices.len() as u32;
                if (vi as usize) < mesh.vertices.len() {
                    new_vertices.push(mesh.vertices[vi as usize]);
                } else {
                    new_vertices.push(ObjVertex {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    });
                }
                idx
            });
            new_tri.v[slot] = new_idx as i32;
        }
        new_triangles.push(new_tri);
    }

    ObjMesh {
        vertices: new_vertices,
        uvs: mesh.uvs.clone(),
        normals: mesh.normals.clone(),
        triangles: new_triangles,
        materials: mesh.materials.clone(),
        name: mesh.name.clone(),
        mtllib: mesh.mtllib.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::io::parse_obj;
    use crate::mesh::types::ObjMesh;
    use std::io::Write;

    fn sample_mesh() -> ObjMesh {
        let content = "v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nvt 1 1\nf 1/1 2/2 3/3\nf 2/2 4/4 3/3\n";
        let dir = std::env::temp_dir().join("cesium_mesh_build_tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.obj");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        parse_obj(&path).unwrap()
    }

    #[test]
    fn build_mesh_writes_tileset() {
        let mesh = sample_mesh();
        let dir = std::env::temp_dir().join("mesh_build_test");
        let _ = fs::remove_dir_all(&dir);
        let cfg = MeshBuildConfig {
            mesh,
            output: dir.clone(),
            output_format: OutputFormat::Dir,
            octree: OctreeConfig {
                max_triangles_per_node: 1,
                max_depth: 2,
                min_node_size: 0.1,
            },
            compression: MeshCompression::None,
            gzip: false,
            qem_ratio: Some(0.5),
            atlas: false,
            atlas_max_size: 2048,
            atlas_format: DrapeTextureFormat::Jpeg,
            atlas_quality: 80,
            ktx2: Ktx2Options::default(),
            origin: None,
            up_axis: UpAxis::Y,
            source_srs: None,
            vertical_datum: VerticalDatumMode::Wgs84,
            geoid_grid: None,
            vertical_shift: 0.0,
        };
        let stats = build_mesh(&cfg).unwrap();
        assert!(stats.leaves_written >= 1);
        assert!(dir.join("tileset.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_submesh_remmaps() {
        let mesh = sample_mesh();
        let sub = extract_submesh(&mesh, &[0]);
        assert_eq!(sub.triangle_count(), 1);
        assert!(sub.vertex_count() <= 3);
    }

    #[test]
    fn build_mesh_with_atlas_embeds_webp_texture_in_glb() {
        let dir = std::env::temp_dir().join("cesium_mesh_atlas_embed_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Write a tiny 8x8 PPM texture referenced by an MTL material.
        let mut ppm = b"P6\n8 8\n255\n".to_vec();
        for i in 0..(8 * 8) {
            ppm.extend_from_slice(&[((i * 19) % 255) as u8, 120, 60]);
        }
        fs::write(dir.join("tex.ppm"), ppm).unwrap();
        fs::write(
            dir.join("mesh.mtl"),
            "newmtl mat0\nKd 1.0 1.0 1.0\nmap_Kd tex.ppm\n",
        )
        .unwrap();
        let obj_path = dir.join("mesh.obj");
        fs::write(
            &obj_path,
            "mtllib mesh.mtl\nusemtl mat0\n\
             v 0 0 0\nv 10 0 0\nv 0 10 0\nv 10 10 0\n\
             vt 0 0\nvt 1 0\nvt 0 1\nvt 1 1\n\
             f 1/1 2/2 3/3\nf 2/2 4/4 3/3\n",
        )
        .unwrap();

        let mesh = parse_obj(&obj_path).unwrap();
        let out_dir = dir.join("out");
        let cfg = MeshBuildConfig {
            mesh,
            output: out_dir.clone(),
            qem_ratio: None,
            atlas: true,
            atlas_max_size: 256,
            atlas_format: DrapeTextureFormat::Webp,
            atlas_quality: 80,
            ktx2: Ktx2Options::default(),
            ..Default::default()
        };
        let stats = build_mesh(&cfg).unwrap();
        assert_eq!(stats.leaves_written, 1);

        let glb = fs::read(out_dir.join("root.glb")).unwrap();
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        assert_eq!(json["images"][0]["mimeType"], "image/webp");
        assert!(json["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"]["index"] == 0);
        let used = json["extensionsUsed"].as_array().unwrap();
        assert!(used.iter().any(|v| v == "EXT_texture_webp"));
        let _ = fs::remove_dir_all(&dir);
    }
}
