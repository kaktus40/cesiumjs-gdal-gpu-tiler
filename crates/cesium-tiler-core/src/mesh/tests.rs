//! # Tests for the `mesh` module
//!
//! Unit tests covering the OBJ/MTL parsers (Increment 3A).

use super::io::{parse_mtl, parse_obj};
use super::types::{MtlMaterial, ObjMesh, ObjTriangle, ObjVertex};
use std::io::Write;
use std::path::PathBuf;

/// Helper: write a string to a temp file and return its path.
fn write_temp(name: &str, content: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("cesium_mesh_tests");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(content.as_bytes()).unwrap();
    path
}

#[test]
fn parse_simple_obj_triangle() {
    let content = "\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
vt 0 0\n\
vt 1 0\n\
vt 0 1\n\
vn 0 0 1\n\
f 1/1/1 2/2/1 3/3/1\n";
    let path = write_temp("simple.obj", content);
    let mesh = parse_obj(&path).unwrap();
    assert_eq!(mesh.vertex_count(), 3);
    assert_eq!(mesh.uvs.len(), 3);
    assert_eq!(mesh.normals.len(), 1);
    assert_eq!(mesh.triangle_count(), 1);
    let t = &mesh.triangles[0];
    assert_eq!(t.v, [0, 1, 2]);
    assert_eq!(t.vt, [0, 1, 2]);
    assert_eq!(t.vn, [0, 0, 0]);
}

#[test]
fn parse_obj_fan_triangulates_quad() {
    let content = "\
v 0 0 0\n\
v 1 0 0\n\
v 1 1 0\n\
v 0 1 0\n\
f 1 2 3 4\n";
    let path = write_temp("quad.obj", content);
    let mesh = parse_obj(&path).unwrap();
    assert_eq!(mesh.vertex_count(), 4);
    // A quad fan-triangulates into 2 triangles.
    assert_eq!(mesh.triangle_count(), 2);
}

#[test]
fn parse_obj_negative_indices() {
    let content = "\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
f -3 -2 -1\n";
    let path = write_temp("neg.obj", content);
    let mesh = parse_obj(&path).unwrap();
    assert_eq!(mesh.triangle_count(), 1);
    let t = &mesh.triangles[0];
    assert_eq!(t.v, [0, 1, 2]);
}

#[test]
fn parse_obj_face_without_uv_normal() {
    let content = "\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
f 1 2 3\n";
    let path = write_temp("nouv.obj", content);
    let mesh = parse_obj(&path).unwrap();
    let t = &mesh.triangles[0];
    assert_eq!(t.v, [0, 1, 2]);
    assert_eq!(t.vt, [-1, -1, -1]);
    assert_eq!(t.vn, [-1, -1, -1]);
}

#[test]
fn parse_obj_usemtl_resolves_material() {
    let content = "\
mtllib test.mtl\n\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
usemtl brick\n\
f 1 2 3\n";
    let obj_path = write_temp("mat.obj", content);
    // Write a minimal MTL next to it.
    let mtl_content = "\
newmtl brick\n\
Kd 0.8 0.2 0.1\n\
map_Kd brick.png\n";
    let mtl_path = obj_path.parent().unwrap().join("test.mtl");
    std::fs::write(&mtl_path, mtl_content).unwrap();
    let mesh = parse_obj(&obj_path).unwrap();
    assert_eq!(mesh.materials.len(), 1);
    assert_eq!(mesh.materials[0].name, "brick");
    assert!((mesh.materials[0].kd[0] - 0.8).abs() < 1e-6);
    assert_eq!(mesh.triangles[0].material, 0);
}

#[test]
fn parse_mtl_standalone() {
    let content = "\
newmtl stone\n\
Ka 0.1 0.1 0.1\n\
Kd 0.5 0.5 0.5\n\
Ks 0.2 0.2 0.2\n\
Ns 32\n\
d 0.9\n\
map_Kd stone.png\n";
    let path = write_temp("stone.mtl", content);
    let mats = parse_mtl(&path).unwrap();
    assert_eq!(mats.len(), 1);
    let m = &mats[0];
    assert_eq!(m.name, "stone");
    assert!((m.kd[0] - 0.5).abs() < 1e-6);
    assert!((m.d - 0.9).abs() < 1e-6);
    assert!(m.map_kd.is_some());
}

#[test]
fn mesh_bounds_computed() {
    let content = "\
v 0 0 0\n\
v 2 3 4\n\
v 1 1 1\n";
    let path = write_temp("bounds.obj", content);
    let mesh = parse_obj(&path).unwrap();
    let b = mesh.bounds().unwrap();
    assert_eq!(b.min, [0.0, 0.0, 0.0]);
    assert_eq!(b.max, [2.0, 3.0, 4.0]);
    assert!((b.longest_edge() - 4.0).abs() < 1e-6);
    let c = b.center();
    assert!((c[0] - 1.0).abs() < 1e-6);
}

#[test]
fn empty_mesh_has_no_bounds() {
    let mesh = ObjMesh::default();
    assert!(mesh.bounds().is_none());
    assert_eq!(mesh.triangle_count(), 0);
    assert_eq!(mesh.vertex_count(), 0);
}

#[test]
fn parse_obj_skips_comments_and_blanks() {
    let content = "\
# this is a comment\n\
\n\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
\n\
# face below\n\
f 1 2 3\n";
    let path = write_temp("comments.obj", content);
    let mesh = parse_obj(&path).unwrap();
    assert_eq!(mesh.vertex_count(), 3);
    assert_eq!(mesh.triangle_count(), 1);
}

#[test]
fn parse_obj_vertex_normal_spec() {
    let content = "\
v 0 0 0\n\
v 1 0 0\n\
v 0 1 0\n\
vn 0 0 1\n\
f 1//1 2//1 3//1\n";
    let path = write_temp("vn.obj", content);
    let mesh = parse_obj(&path).unwrap();
    let t = &mesh.triangles[0];
    assert_eq!(t.v, [0, 1, 2]);
    assert_eq!(t.vt, [-1, -1, -1]);
    assert_eq!(t.vn, [0, 0, 0]);
}

#[test]
fn parse_mtl_tr_keyword() {
    let content = "\
newmtl glass\n\
Kd 1 1 1\n\
Tr 0.3\n";
    let path = write_temp("tr.mtl", content);
    let mats = parse_mtl(&path).unwrap();
    // Tr 0.3 means 30% transparent -> d = 0.7
    assert!((mats[0].d - 0.7).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// Octree tests (Increment 3B)
// ---------------------------------------------------------------------------

use super::octree::{build_octree, OctreeConfig};

fn make_grid_mesh(nx: usize, ny: usize) -> ObjMesh {
    // Build a simple grid of triangles (2 per cell) with distinct vertices.
    let mut mesh = ObjMesh::default();
    for iy in 0..=ny {
        for ix in 0..=nx {
            mesh.vertices.push(ObjVertex {
                x: ix as f32,
                y: iy as f32,
                z: 0.0,
            });
        }
    }
    let stride = nx + 1;
    for iy in 0..ny {
        for ix in 0..nx {
            let i0 = iy * stride + ix;
            let i1 = i0 + 1;
            let i2 = i0 + stride;
            let i3 = i2 + 1;
            // Triangle 1
            mesh.triangles.push(ObjTriangle {
                v: [i0 as i32, i1 as i32, i2 as i32],
                vt: [-1, -1, -1],
                vn: [-1, -1, -1],
                material: -1,
            });
            // Triangle 2
            mesh.triangles.push(ObjTriangle {
                v: [i1 as i32, i3 as i32, i2 as i32],
                vt: [-1, -1, -1],
                vn: [-1, -1, -1],
                material: -1,
            });
        }
    }
    mesh
}

#[test]
fn octree_root_contains_all_triangles() {
    let mesh = make_grid_mesh(4, 4); // 16 cells * 2 = 32 triangles
    let cfg = OctreeConfig {
        max_triangles_per_node: 8,
        max_depth: 4,
        min_node_size: 0.5,
    };
    let root = build_octree(&mesh, &cfg);
    // Root interior nodes have empty triangle_indices; leaves hold them.
    // Count total triangle references across leaves (may include overlaps).
    fn count_leaves(node: &super::octree::OctreeNode) -> usize {
        if node.is_leaf {
            return node.triangle_indices.len();
        }
        node.children.iter().map(count_leaves).sum()
    }
    let total = count_leaves(&root);
    // At least all triangles must be covered (overlaps may inflate count).
    assert!(total >= mesh.triangle_count());
}

#[test]
fn octree_leaves_respect_threshold() {
    let mesh = make_grid_mesh(8, 8); // 64 cells * 2 = 128 triangles
    let cfg = OctreeConfig {
        max_triangles_per_node: 16,
        max_depth: 6,
        min_node_size: 0.5,
    };
    let root = build_octree(&mesh, &cfg);
    fn check(node: &super::octree::OctreeNode, threshold: usize) {
        if node.is_leaf {
            assert!(
                node.triangle_indices.len() <= threshold,
                "leaf has {} tris > {}",
                node.triangle_indices.len(),
                threshold
            );
        } else {
            for c in &node.children {
                check(c, threshold);
            }
        }
    }
    check(&root, 16);
}

#[test]
fn octree_single_triangle_is_leaf() {
    let mesh = make_grid_mesh(1, 1); // 2 triangles
    let cfg = OctreeConfig {
        max_triangles_per_node: 100,
        max_depth: 8,
        min_node_size: 0.5,
    };
    let root = build_octree(&mesh, &cfg);
    assert!(root.is_leaf);
    assert_eq!(root.triangle_count(), 2);
}

#[test]
fn octree_max_depth_respected() {
    let mesh = make_grid_mesh(16, 16); // 256 cells * 2 = 512 triangles
    let cfg = OctreeConfig {
        max_triangles_per_node: 1,
        max_depth: 3,
        min_node_size: 0.01,
    };
    let root = build_octree(&mesh, &cfg);
    assert!(root.max_depth() <= 3);
}

#[test]
fn octree_node_count_and_leaf_count() {
    let mesh = make_grid_mesh(2, 2);
    let cfg = OctreeConfig::default();
    let root = build_octree(&mesh, &cfg);
    assert!(root.node_count() >= 1);
    assert!(root.leaf_count() >= 1);
}

#[test]
fn octree_empty_mesh() {
    let mesh = ObjMesh::default();
    let cfg = OctreeConfig::default();
    let root = build_octree(&mesh, &cfg);
    assert!(root.is_leaf);
    assert_eq!(root.triangle_count(), 0);
}

#[test]
fn octree_geometric_error_positive() {
    let mesh = make_grid_mesh(2, 2);
    let cfg = OctreeConfig::default();
    let root = build_octree(&mesh, &cfg);
    assert!(root.geometric_error >= 0.0);
}

#[test]
fn octree_bounds_cover_mesh() {
    let mesh = make_grid_mesh(3, 3);
    let cfg = OctreeConfig::default();
    let root = build_octree(&mesh, &cfg);
    let mb = mesh.bounds().unwrap();
    assert!(root.bounds.min[0] <= mb.min[0] + 1e-6);
    assert!(root.bounds.max[0] >= mb.max[0] - 1e-6);
}

// ---------------------------------------------------------------------------
// QEM tests (Increment 3C)
// ---------------------------------------------------------------------------

use super::qem::{simplify, simplify_lod_levels, QemConfig};

#[test]
fn qem_reduces_triangle_count() {
    let mesh = make_grid_mesh(4, 4); // 32 triangles
    let cfg = QemConfig {
        target_triangles: 8,
    };
    let simplified = simplify(&mesh, &cfg);
    assert!(
        simplified.triangle_count() <= 8 + 4, // allow some slack
        "got {} triangles, expected ~8",
        simplified.triangle_count()
    );
    assert!(simplified.triangle_count() < mesh.triangle_count());
}

#[test]
fn qem_noop_if_already_small() {
    let mesh = make_grid_mesh(1, 1); // 2 triangles
    let cfg = QemConfig {
        target_triangles: 100,
    };
    let simplified = simplify(&mesh, &cfg);
    assert_eq!(simplified.triangle_count(), mesh.triangle_count());
}

#[test]
fn qem_preserves_vertex_count_positive() {
    let mesh = make_grid_mesh(3, 3);
    let cfg = QemConfig {
        target_triangles: 4,
    };
    let simplified = simplify(&mesh, &cfg);
    assert!(!simplified.vertices.is_empty());
    assert!(!simplified.triangles.is_empty());
}

#[test]
fn qem_lod_levels_decreasing() {
    let mesh = make_grid_mesh(4, 4);
    let levels = simplify_lod_levels(&mesh, &[1.0, 0.5, 0.25]);
    assert_eq!(levels.len(), 3);
    // First level is the original.
    assert_eq!(levels[0].triangle_count(), mesh.triangle_count());
    // Subsequent levels have fewer or equal triangles.
    assert!(levels[1].triangle_count() <= levels[0].triangle_count());
    assert!(levels[2].triangle_count() <= levels[1].triangle_count());
}

#[test]
fn qem_empty_mesh() {
    let mesh = ObjMesh::default();
    let cfg = QemConfig {
        target_triangles: 4,
    };
    let simplified = simplify(&mesh, &cfg);
    assert_eq!(simplified.triangle_count(), 0);
}

#[test]
fn qem_materials_preserved() {
    // Build a mesh with a material.
    let mut mesh = make_grid_mesh(2, 2);
    mesh.materials.push(MtlMaterial {
        name: "mat0".to_string(),
        ..Default::default()
    });
    for t in &mut mesh.triangles {
        t.material = 0;
    }
    let cfg = QemConfig {
        target_triangles: 2,
    };
    let simplified = simplify(&mesh, &cfg);
    assert!(!simplified.materials.is_empty());
}

#[test]
fn glb_encode_nonempty() {
    use crate::mesh::glb::encode_mesh_glb;
    use crate::mesh::types::{ObjMesh, ObjTriangle, ObjUv, ObjVertex};
    use crate::meshopt_codec::MeshCompression;
    let mut m = ObjMesh::default();
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 1.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    });
    m.uvs.push(ObjUv { u: 0.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 1.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 0.0, v: 1.0 });
    m.triangles.push(ObjTriangle {
        v: [0, 1, 2],
        vt: [0, 1, 2],
        vn: [-1, -1, -1],
        material: -1,
    });
    let glb = encode_mesh_glb(&m, MeshCompression::None).unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    assert!(glb.len() > 12);
}

#[test]
fn glb_encode_quantized() {
    use crate::mesh::glb::encode_mesh_glb;
    use crate::mesh::types::{ObjMesh, ObjTriangle, ObjUv, ObjVertex};
    use crate::meshopt_codec::MeshCompression;
    let mut m = ObjMesh::default();
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 1.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    });
    m.uvs.push(ObjUv { u: 0.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 1.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 0.0, v: 1.0 });
    m.triangles.push(ObjTriangle {
        v: [0, 1, 2],
        vt: [0, 1, 2],
        vn: [-1, -1, -1],
        material: -1,
    });
    let glb = encode_mesh_glb(&m, MeshCompression::Quantize).unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    let s = String::from_utf8_lossy(&glb);
    assert!(s.contains("KHR_mesh_quantization"));
}

#[test]
fn glb_encode_meshopt() {
    use crate::mesh::glb::encode_mesh_glb;
    use crate::mesh::types::{ObjMesh, ObjTriangle, ObjUv, ObjVertex};
    use crate::meshopt_codec::MeshCompression;
    let mut m = ObjMesh::default();
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 1.0,
        y: 0.0,
        z: 0.0,
    });
    m.vertices.push(ObjVertex {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    });
    m.uvs.push(ObjUv { u: 0.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 1.0, v: 0.0 });
    m.uvs.push(ObjUv { u: 0.0, v: 1.0 });
    m.triangles.push(ObjTriangle {
        v: [0, 1, 2],
        vt: [0, 1, 2],
        vn: [-1, -1, -1],
        material: -1,
    });
    let glb = encode_mesh_glb(&m, MeshCompression::Meshopt).unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    let s = String::from_utf8_lossy(&glb);
    assert!(s.contains("EXT_meshopt_compression"));
}

#[test]
fn glb_empty_mesh_errors() {
    use crate::mesh::glb::encode_mesh_glb;
    use crate::mesh::types::ObjMesh;
    use crate::meshopt_codec::MeshCompression;
    let m = ObjMesh::default();
    assert!(encode_mesh_glb(&m, MeshCompression::None).is_err());
}
