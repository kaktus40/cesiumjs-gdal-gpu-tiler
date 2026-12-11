//! # Tests for the `mesh` module
//!
//! Unit tests covering the OBJ/MTL parsers (Increment 3A).

use super::io::{parse_mtl, parse_obj};
use super::types::ObjMesh;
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
