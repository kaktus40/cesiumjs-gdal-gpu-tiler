//! Unit & end-to-end tests for 3D Gaussian Splatting (`build-splats`).

use super::io::stream_ply_splats;
use super::math::{
    ecef_to_geodetic, ecef_to_tile_yup_quat, enu_to_ecef_basis, enu_to_ecef_quat, quat_mul,
    quat_normalize, quat_rotate_vec, tile_yup_to_ecef_transform,
};
use super::*;
use rusqlite::Connection;
use std::io::Write;

#[test]
fn enu_to_gltf_quaternion_keeps_up_axis_vertical() {
    let q_ecef = enu_to_ecef_quat(2.35, 48.85);
    let q_to_ecef = quat_mul(q_ecef, UpAxis::Y.to_enu_quat());
    let q_back = ecef_to_tile_yup_quat(2.35, 48.85);
    let q_roundtrip = quat_mul(q_back, q_to_ecef);
    // In tile-local ENU-aligned glTF Y-up, an identity UpAxis::Y rotation maps back cleanly to identity!
    assert!(
        q_roundtrip[3].abs() > 0.9999 && q_roundtrip[0].abs() < 1e-4,
        "expected identity roundtrip, got {q_roundtrip:?}"
    );

    let c = geodetic_to_ecef(2.3522, 48.8566, 123.45);
    let m = tile_yup_to_ecef_transform(2.3522, 48.8566, c);
    let (east, north, up) = enu_to_ecef_basis(2.3522, 48.8566);
    assert!((m[0] - east[0]).abs() < 1e-9);
    assert!((m[4] - up[0]).abs() < 1e-9);
    assert!((m[8] + north[0]).abs() < 1e-9);

    let (lon, lat, alt) = ecef_to_geodetic(c);
    assert!((lon - 2.3522).abs() < 1e-6);
    assert!((lat - 48.8566).abs() < 1e-6);
    assert!((alt - 123.45).abs() < 1e-3);

    // Ensure SH axis test covers arbitrary non-identity input rotation preservation
    let q_test = quat_normalize([0.1, 0.2, 0.3, 0.9]);
    let q_rt = quat_mul(q_back, quat_mul(q_to_ecef, q_test));
    let v_in = quat_rotate_vec(q_test, [0.0, 1.0, 0.0]);
    let v_out = quat_rotate_vec(q_rt, [0.0, 1.0, 0.0]);
    assert!(
        (v_in[0] - v_out[0]).abs() < 1e-4
            && (v_in[1] - v_out[1]).abs() < 1e-4
            && (v_in[2] - v_out[2]).abs() < 1e-4
    );
}

#[test]
fn binary_and_ascii_ply_plus_splat_readers_decode_sh_scale_rot_opacity() {
    let tmp = std::env::temp_dir().join("cesium_splats_io_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Binary little-endian PLY with SH degree 1 (planar f_rest_0..8)
    let bin_ply = tmp.join("scene.ply");
    let mut header = String::from(
        "ply\n\
         format binary_little_endian 1.0\n\
         element vertex 2\n\
         property float x\n\
         property float y\n\
         property float z\n\
         property float f_dc_0\n\
         property float f_dc_1\n\
         property float f_dc_2\n",
    );
    for i in 0..9 {
        header.push_str(&format!("property float f_rest_{i}\n"));
    }
    header.push_str(
        "property float opacity\n\
         property float scale_0\n\
         property float scale_1\n\
         property float scale_2\n\
         property float rot_0\n\
         property float rot_1\n\
         property float rot_2\n\
         property float rot_3\n\
         end_header\n",
    );
    let mut bytes = header.into_bytes();
    for k in 0..2 {
        let mut rec = Vec::new();
        // pos: (k, 2.0, -1.0)
        rec.extend_from_slice(&(k as f32).to_le_bytes());
        rec.extend_from_slice(&2.0f32.to_le_bytes());
        rec.extend_from_slice(&(-1.0f32).to_le_bytes());
        // f_dc
        rec.extend_from_slice(&0.5f32.to_le_bytes());
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        rec.extend_from_slice(&(-0.5f32).to_le_bytes());
        // planar f_rest_0..8: R=(0.1,0.2,0.3), G=(0.4,0.5,0.6), B=(0.7,0.8,0.9)
        for v in [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        // opacity logit=0 -> sigmoid(0)=0.5
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        // log scales -> exp(0)=1, exp(ln(2))=2, exp(ln(0.5))=0.5
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        rec.extend_from_slice(&2.0f32.ln().to_le_bytes());
        rec.extend_from_slice(&0.5f32.ln().to_le_bytes());
        // rot (w, x, y, z) = (0, 2, 0, 0) -> normalized glTF [1, 0, 0, 0]
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        rec.extend_from_slice(&2.0f32.to_le_bytes());
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        rec.extend_from_slice(&0.0f32.to_le_bytes());
        bytes.extend_from_slice(&rec);
    }
    std::fs::write(&bin_ply, bytes).unwrap();

    let mut out = Vec::new();
    stream_ply_splats(&bin_ply, 1, |b| {
        out.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(out.len(), 2);
    assert!((out[0].opacity - 0.5).abs() < 1e-5);
    assert!((out[0].scale[0] - 1.0).abs() < 1e-5);
    assert!((out[0].scale[1] - 2.0).abs() < 1e-5);
    assert!((out[0].scale[2] - 0.5).abs() < 1e-5);
    assert_eq!(out[0].rot, [1.0, 0.0, 0.0, 0.0]);
    assert_eq!(out[0].sh_rest.len(), 3);
    // Planar f_rest remapped cleanly into RGB triplets
    assert!((out[0].sh_rest[0][0] - 0.1).abs() < 1e-6);
    assert!((out[0].sh_rest[0][1] - 0.4).abs() < 1e-6);
    assert!((out[0].sh_rest[0][2] - 0.7).abs() < 1e-6);

    // 2. Antimatter15 32-byte .splat
    let splat_file = tmp.join("mini.splat");
    let mut sb = Vec::new();
    for v in [1.0f32, 2.0, 3.0, 0.25, 0.5, 0.75] {
        sb.extend_from_slice(&v.to_le_bytes());
    }
    sb.extend_from_slice(&[255u8, 128, 0, 255]); // RGBA
    sb.extend_from_slice(&[255u8, 128, 128, 128]); // w=1, x=y=z=0
    std::fs::write(&splat_file, sb).unwrap();
    let mut s_out = Vec::new();
    io::stream_antimatter_splat(&splat_file, |b| {
        s_out.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(s_out.len(), 1);
    assert!((s_out[0].opacity - 1.0).abs() < 1e-5);
    assert!((s_out[0].rot[3] - 1.0).abs() < 1e-2);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn builds_splats_3dtiles_replace_and_add_with_khr_gaussian_splatting() {
    let tmp = std::env::temp_dir().join("cesium_splats_e2e_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let ply_path = tmp.join("mini_scene.ply");
    {
        let mut f = std::io::BufWriter::new(File::create(&ply_path).unwrap());
        let n = 400usize;
        writeln!(
            f,
            "ply\nformat ascii 1.0\nelement vertex {n}\n\
             property float x\nproperty float y\nproperty float z\n\
             property float f_dc_0\nproperty float f_dc_1\nproperty float f_dc_2\n\
             property float opacity\n\
             property float scale_0\nproperty float scale_1\nproperty float scale_2\n\
             property float rot_0\nproperty float rot_1\nproperty float rot_2\nproperty float rot_3\n\
             end_header"
        )
        .unwrap();
        for i in 0..n {
            let x = (i % 20) as f32 * 45.0; // ~900 m span -> multiple z=16/17 tiles
            let y = 5.0 + (i % 5) as f32;
            let z = (i / 20) as f32 * 45.0;
            writeln!(
                f,
                "{x} {y} {z} 0.4 -0.1 -0.3 2.0 -0.5 -0.8 -0.5 1.0 0.0 0.0 0.0"
            )
            .unwrap();
        }
    }

    let db_replace = tmp.join("splats_replace.sqlite");
    let stats_r = build_splats_pyramid(&SplatConfig {
        inputs: vec![ply_path.clone()],
        output: db_replace.clone(),
        origin: Some([2.3522, 48.8566, 40.0]),
        up_axis: UpAxis::Y,
        vertical_datum: VerticalDatumMode::Preserve,
        leaf_zoom: 17,
        lod_levels: 3,
        max_splats_per_tile: 80,
        sh_degree: 0,
        refine: SplatRefineMode::Replace,
        gzip: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(stats_r.splats_total, 400);
    assert!(stats_r.tiles_written >= 3);

    let conn = Connection::open(&db_replace).unwrap();
    let ts_str: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'tileset.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let ts: serde_json::Value = serde_json::from_str(&ts_str).unwrap();
    assert_eq!(ts["extensionsUsed"][0], "KHR_gaussian_splatting");
    assert_eq!(ts["root"]["refine"], "REPLACE");

    let glb: Vec<u8> = conn
        .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let g: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
    assert_eq!(g["extensionsUsed"][0], "KHR_gaussian_splatting");
    let prim = &g["meshes"][0]["primitives"][0];
    assert_eq!(prim["mode"], 0);
    assert!(prim["attributes"]["POSITION"].is_number());
    assert!(prim["attributes"]["COLOR_0"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:SCALE"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:ROTATION"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:OPACITY"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:SH_DEGREE_0_COEF_0"].is_number());
    assert_eq!(
        prim["extensions"]["KHR_gaussian_splatting"]["kernel"],
        "ellipse"
    );

    // Verify ADD mode too
    let db_add = tmp.join("splats_add.sqlite");
    let stats_a = build_splats_pyramid(&SplatConfig {
        inputs: vec![ply_path],
        output: db_add,
        origin: Some([2.3522, 48.8566, 40.0]),
        leaf_zoom: 17,
        lod_levels: 2,
        refine: SplatRefineMode::Add,
        gzip: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(stats_a.splats_total, 400);
    assert!(stats_a.tiles_written >= 1);

    drop(conn);
    let _ = std::fs::remove_dir_all(&tmp);
}
