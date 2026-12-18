//! Unit & end-to-end tests for 3D Gaussian Splatting (`build-splats`).

use super::io::stream_ply_splats;
use super::math::{
    ecef_to_geodetic, ecef_to_tile_yup_quat, enu_to_ecef_basis, enu_to_ecef_quat,
    mat4_inverse_rigid, mat4_mul, quat_mul, quat_normalize, quat_rotate_vec,
    tile_enu_to_ecef_transform,
};
use super::*;
use crate::ellipsoid::geodetic_to_ecef;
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
    let m = tile_enu_to_ecef_transform(2.3522, 48.8566, c);
    let (east, north, up) = enu_to_ecef_basis(2.3522, 48.8566);
    assert!((m[0] - east[0]).abs() < 1e-9);
    assert!((m[4] - north[0]).abs() < 1e-9);
    assert!((m[8] - up[0]).abs() < 1e-9);

    // Simulate CesiumJS Y_UP_TO_Z_UP ((x, y, z) -> (x, -z, y)) applied to [east, up, -north]
    let (gx, gy, gz) = (10.0_f64, 5.0_f64, -7.0_f64); // 10m E, 5m U, 7m N
    let (zx, zy, zz) = (gx, -gz, gy); // (10m E, 7m N, 5m U)
    let wx = m[0] * zx + m[4] * zy + m[8] * zz + m[12];
    let wy = m[1] * zx + m[5] * zy + m[9] * zz + m[13];
    let wz = m[2] * zx + m[6] * zy + m[10] * zz + m[14];
    for k in 0..3 {
        let exp = c[k] + 10.0 * east[k] + 7.0 * north[k] + 5.0 * up[k];
        let got = [wx, wy, wz][k];
        assert!((got - exp).abs() < 1e-9);
    }

    // Check rigid inverse transform composition matches child world transform
    let c2 = geodetic_to_ecef(2.3530, 48.8570, 130.0);
    let m2 = tile_enu_to_ecef_transform(2.3530, 48.8570, c2);
    let rel = mat4_mul(mat4_inverse_rigid(m), m2);
    let recomposed = mat4_mul(m, rel);
    for i in 0..16 {
        assert!((recomposed[i] - m2[i]).abs() < 1e-7);
    }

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
fn spz_reader_decodes_records_and_dispatches_by_extension() {
    let tmp = std::env::temp_dir().join("cesium_spz_io_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 32-byte Niantic .spz record layout (pos f32 x3, scale f32 x3, rgba u8 x4, rot u8 x4).
    let spz_file = tmp.join("mini.spz");
    let mut sb = Vec::new();
    for v in [1.0f32, 2.0, 3.0, 0.25, 0.5, 0.75] {
        sb.extend_from_slice(&v.to_le_bytes());
    }
    sb.extend_from_slice(&[255u8, 128, 0, 200]); // RGBA
    sb.extend_from_slice(&[255u8, 128, 128, 128]); // (w, x, y, z) quantized
    std::fs::write(&spz_file, sb).unwrap();

    let mut s_out = Vec::new();
    io::stream_nianticsplat(&spz_file, |b| {
        s_out.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(s_out.len(), 1);
    assert!((s_out[0].pos[0] - 1.0).abs() < 1e-5);
    assert!((s_out[0].pos[1] - 2.0).abs() < 1e-5);
    assert!((s_out[0].pos[2] - 3.0).abs() < 1e-5);
    assert!((s_out[0].scale[0] - 0.25).abs() < 1e-5);
    assert!((s_out[0].scale[1] - 0.5).abs() < 1e-5);
    assert!((s_out[0].scale[2] - 0.75).abs() < 1e-5);
    // .spz stores normalised RGB directly in sh_dc (not divided by SH_C0).
    assert!((s_out[0].sh_dc[0] - 1.0).abs() < 1e-5);
    assert!((s_out[0].sh_dc[1] - 128.0 / 255.0).abs() < 1e-4);
    assert!((s_out[0].sh_dc[2] - 0.0).abs() < 1e-5);
    // Opacity is the raw alpha channel.
    assert!((s_out[0].opacity - 200.0 / 255.0).abs() < 1e-5);

    // stream_splat_file_dispatch routes .spz to the Niantic reader.
    let mut d_out = Vec::new();
    io::stream_splat_file_dispatch(&spz_file, 0, |b| {
        d_out.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(d_out.len(), 1);

    // collect_splat_files picks up .spz inputs.
    let collected = io::collect_splat_files(std::slice::from_ref(&tmp)).unwrap();
    assert!(collected.iter().any(|p| p.extension().unwrap() == "spz"));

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
    // CesiumJS 1.145 only recognises the GLB as a Gaussian splat when the
    // 3DTILES_content_gltf extension is declared on the tileset (and required).
    assert!(ts["extensionsUsed"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("3DTILES_content_gltf")));
    assert!(ts["extensionsRequired"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("3DTILES_content_gltf")));
    assert_eq!(ts["root"]["refine"], "REPLACE");

    let glb: Vec<u8> = conn
        .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let g: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
    assert_eq!(g["extensionsUsed"][0], "KHR_gaussian_splatting");
    assert!(g["extensionsUsed"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(
            "KHR_gaussian_splatting_compression_spz_2"
        )));
    let prim = &g["meshes"][0]["primitives"][0];
    assert_eq!(prim["mode"], 0);
    assert!(prim["attributes"]["POSITION"].is_number());
    assert!(prim["attributes"]["COLOR_0"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:SCALE"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:ROTATION"].is_number());
    assert!(prim["attributes"]["KHR_gaussian_splatting:OPACITY"].is_number());
    // Loader workaround (CesiumJS 1.140): the raw degree-0 DC attribute is
    // omitted while the SPZ blob is present — the DC travels in the SPZ
    // `colors` block, and the 1.140 SPZ router misroutes a degree-0 SH
    // attribute decoded from SPZ (band-offset indexed by degree-1), yielding
    // NaN colours and invisible splats. `COLOR_0` stays as POINTS fallback.
    assert!(
        prim["attributes"]["KHR_gaussian_splatting:SH_DEGREE_0_COEF_0"].is_null(),
        "unexpected raw SH_DEGREE_0_COEF_0 attribute in SPZ mode"
    );
    assert_eq!(
        prim["extensions"]["KHR_gaussian_splatting"]["extensions"]
            ["KHR_gaussian_splatting_compression_spz_2"]["bufferView"],
        0
    );
    // BufferView 0 holds the SPZ v3 blob: it must decode, declare the same
    // point count as POSITION, and reproduce the raw positions within the
    // fixed-point resolution. CesiumJS reads bufferView 0 directly.
    let bin_off = 20 + jlen + 8;
    let bv0 = &g["bufferViews"][0];
    assert_eq!(
        bv0.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0),
        0
    );
    let spz_len = bv0["byteLength"].as_u64().unwrap() as usize;
    let cloud = super::spz::decode_spz_v3(&glb[bin_off..bin_off + spz_len]).unwrap();
    let pos_acc_idx = prim["attributes"]["POSITION"].as_u64().unwrap() as usize;
    let pos_cnt = g["accessors"][pos_acc_idx]["count"].as_u64().unwrap() as usize;
    assert_eq!(cloud.num_points, pos_cnt);
    assert_eq!(cloud.sh_degree, 0);
    let pos_bv =
        &g["bufferViews"][g["accessors"][pos_acc_idx]["bufferView"].as_u64().unwrap() as usize];
    let pos_off = bin_off + pos_bv["byteOffset"].as_u64().unwrap() as usize;
    for i in 0..pos_cnt {
        for c in 0..3 {
            let raw = f32::from_le_bytes(
                glb[pos_off + (i * 3 + c) * 4..pos_off + (i * 3 + c) * 4 + 4]
                    .try_into()
                    .unwrap(),
            );
            assert!(
                (cloud.positions[i * 3 + c] - raw).abs() < 0.002,
                "SPZ position drift at splat {i} component {c}"
            );
        }
        assert!(cloud.alphas_logit[i].is_finite());
        let q_norm: f32 = (0..4)
            .map(|c| cloud.rotations[i * 4 + c].powi(2))
            .sum::<f32>()
            .sqrt();
        assert!(
            (q_norm - 1.0).abs() < 0.02,
            "SPZ quaternion not unit: {q_norm}"
        );
    }
    assert_eq!(
        prim["extensions"]["KHR_gaussian_splatting"]["kernel"],
        "ellipse"
    );

    // Verify cumulative REPLACE transform matrix chain across every tile level keeps
    // vertices anchored within the true WGS84 scene origin & altitude band (not 6371 km away!).
    let origin_ecef = geodetic_to_ecef(2.3522, 48.8566, 40.0);
    let mut checked_tiles = 0usize;
    let ident = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    fn verify_replace_tree(
        node: &serde_json::Value,
        parent_m: [f64; 16],
        conn: &Connection,
        origin_ecef: [f64; 3],
        checked: &mut usize,
    ) {
        let local_m = node.get("transform").and_then(|v| v.as_array()).map(|arr| {
            let mut m = [0.0_f64; 16];
            for (i, x) in arr.iter().enumerate() {
                m[i] = x.as_f64().unwrap();
            }
            m
        });
        let world_m = local_m.map_or(parent_m, |lm| mat4_mul(parent_m, lm));
        if let Some(uri) = node
            .get("content")
            .and_then(|c| c.get("uri"))
            .and_then(|u| u.as_str())
        {
            let mut parts = uri.trim_end_matches(".glb").split('/');
            let z: u8 = parts.next().unwrap().parse().unwrap();
            let x: u32 = parts.next().unwrap().parse().unwrap();
            let y: u32 = parts.next().unwrap().parse().unwrap();
            let glb_b: Vec<u8> = conn
                .query_row(
                    "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                    rusqlite::params![z, x, y],
                    |r| r.get(0),
                )
                .unwrap();
            let jl = u32::from_le_bytes(glb_b[12..16].try_into().unwrap()) as usize;
            let gj: serde_json::Value = serde_json::from_slice(&glb_b[20..20 + jl]).unwrap();
            let bin_off = 20 + jl + 8;
            let acc = &gj["accessors"][0];
            let cnt = acc["count"].as_u64().unwrap() as usize;
            let bv = &gj["bufferViews"][acc["bufferView"].as_u64().unwrap() as usize];
            let off = bin_off + bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            for i in 0..cnt {
                let b0 = off + i * 12;
                let gx = f32::from_le_bytes(glb_b[b0..b0 + 4].try_into().unwrap()) as f64;
                let gy = f32::from_le_bytes(glb_b[b0 + 4..b0 + 8].try_into().unwrap()) as f64;
                let gz = f32::from_le_bytes(glb_b[b0 + 8..b0 + 12].try_into().unwrap()) as f64;
                let (zx, zy, zz) = (gx, -gz, gy);
                let wx = world_m[0] * zx + world_m[4] * zy + world_m[8] * zz + world_m[12];
                let wy = world_m[1] * zx + world_m[5] * zy + world_m[9] * zz + world_m[13];
                let wz = world_m[2] * zx + world_m[6] * zy + world_m[10] * zz + world_m[14];
                let dist = ((wx - origin_ecef[0]).powi(2)
                    + (wy - origin_ecef[1]).powi(2)
                    + (wz - origin_ecef[2]).powi(2))
                .sqrt();
                assert!(
                    dist < 1500.0,
                    "tile {uri} vertex exploded to {dist:.1}m from origin"
                );
                let (_, _, alt) = ecef_to_geodetic([wx, wy, wz]);
                assert!(
                    (alt - 45.0).abs() < 12.0,
                    "tile {uri} vertex altitude {alt:.2}m outside expected 45m band"
                );
            }
            *checked += 1;
        }
        if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
            for ch in children {
                verify_replace_tree(ch, world_m, conn, origin_ecef, checked);
            }
        }
    }
    verify_replace_tree(&ts["root"], ident, &conn, origin_ecef, &mut checked_tiles);
    assert_eq!(checked_tiles as u64, stats_r.tiles_written);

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

#[test]
fn voxel_cluster_respects_cap() {
    use super::glb::SplatTileRecord;
    use super::lod::voxel_cluster_splats;
    let mut splats = Vec::new();
    for i in 0..1000 {
        splats.push(SplatTileRecord {
            ecef: [i as f64 * 0.1, (i % 10) as f64 * 0.1, (i % 5) as f64 * 0.1],
            alt: 40.0,
            scale: [1.0, 1.0, 1.0],
            rot_ecef: [0.0, 0.0, 0.0, 1.0],
            opacity: 0.5,
            sh_dc: [0.5, 0.5, 0.5],
            sh_rest: Vec::new(),
            importance: (i as f32) * 0.001,
        });
    }
    let cap = 50;
    let clustered = voxel_cluster_splats(splats, cap);
    assert!(
        clustered.len() <= cap,
        "clustered len {} exceeds cap {}",
        clustered.len(),
        cap
    );
    // Top importance should be retained.
    let max_imp = clustered
        .iter()
        .map(|s| s.importance)
        .fold(0.0f32, f32::max);
    assert!(
        max_imp > 0.9,
        "expected high-importance splat retained, got {}",
        max_imp
    );
}

#[test]
fn min_importance_filters_low_importance_splats() {
    let tmp = std::env::temp_dir().join("cesium_splats_minimp_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let ply_path = tmp.join("mini_scene.ply");
    {
        let mut f = std::io::BufWriter::new(File::create(&ply_path).unwrap());
        let n = 200usize;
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
            // Half the splats have tiny scale (low importance), half normal.
            // PLY stores log-scale, so write ln(scale) for the reader to exp() back.
            let scale = if i < n / 2 { 0.001f32 } else { 1.0f32 };
            let log_scale = scale.ln();
            let x = (i % 20) as f32 * 10.0;
            let y = 5.0;
            let z = (i / 20) as f32 * 10.0;
            writeln!(
                f,
                "{x} {y} {z} 0.4 -0.1 -0.3 2.0 {log_scale} {log_scale} {log_scale} 1.0 0.0 0.0 0.0"
            )
            .unwrap();
        }
    }

    // Without pruning: all 200 splats retained.
    let db_all = tmp.join("splats_all.sqlite");
    let stats_all = build_splats_pyramid(&SplatConfig {
        inputs: vec![ply_path.clone()],
        output: db_all.clone(),
        origin: Some([2.3522, 48.8566, 40.0]),
        leaf_zoom: 17,
        lod_levels: 2,
        max_splats_per_tile: 1000,
        sh_degree: 0,
        refine: SplatRefineMode::Replace,
        gzip: false,
        min_importance: 0.0,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(stats_all.splats_total, 200);

    // With pruning: tiny-scale splats (low importance) are dropped.
    let db_pruned = tmp.join("splats_pruned.sqlite");
    let stats_pruned = build_splats_pyramid(&SplatConfig {
        inputs: vec![ply_path],
        output: db_pruned.clone(),
        origin: Some([2.3522, 48.8566, 40.0]),
        leaf_zoom: 17,
        lod_levels: 2,
        max_splats_per_tile: 1000,
        sh_degree: 0,
        refine: SplatRefineMode::Replace,
        gzip: false,
        min_importance: 0.5,
        ..Default::default()
    })
    .unwrap();
    assert!(
        stats_pruned.splats_total < stats_all.splats_total,
        "pruning should drop low-importance splats: {} vs {}",
        stats_pruned.splats_total,
        stats_all.splats_total
    );
    assert!(
        stats_pruned.splats_total >= 90,
        "at least the 100 normal-scale splats should remain"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn spz_only_omits_raw_fallback_and_shrinks_glb() {
    use super::glb::{encode_splats_glb_with_options, SplatTileRecord};

    let center_ecef = geodetic_to_ecef(2.3522, 48.8566, 40.0);
    let splats: Vec<SplatTileRecord> = (0..128)
        .map(|i| SplatTileRecord {
            ecef: [
                center_ecef[0] + (i as f64) * 0.05,
                center_ecef[1] + ((i % 7) as f64) * 0.03,
                center_ecef[2] + ((i % 5) as f64) * 0.02,
            ],
            alt: 40.0,
            scale: [0.1, 0.2, 0.15],
            rot_ecef: [0.0, 0.0, 0.0, 1.0],
            opacity: 0.85,
            sh_dc: [0.2, -0.1, 0.4],
            sh_rest: vec![[0.01, -0.02, 0.03]; 15],
            importance: 0.5,
        })
        .collect();

    let hybrid = encode_splats_glb_with_options(&splats, 2.3522, 48.8566, center_ecef, 3, false)
        .expect("hybrid GLB");
    let spz_only = encode_splats_glb_with_options(&splats, 2.3522, 48.8566, center_ecef, 3, true)
        .expect("spz_only GLB");

    assert!(
        spz_only.len() * 4 < hybrid.len(),
        "spz_only ({} B) should be >4x smaller than hybrid ({} B)",
        spz_only.len(),
        hybrid.len()
    );

    let json_len = u32::from_le_bytes(spz_only[12..16].try_into().unwrap()) as usize;
    let gltf: serde_json::Value = serde_json::from_slice(&spz_only[20..20 + json_len]).unwrap();
    assert_eq!(gltf["bufferViews"].as_array().unwrap().len(), 1);
    assert_eq!(
        gltf["extensionsRequired"],
        serde_json::json!([
            "KHR_gaussian_splatting",
            "KHR_gaussian_splatting_compression_spz_2"
        ])
    );
}

#[test]
fn ngsp_spz_v3_and_v2_gzip_inputs_stream_with_sh_and_rotations() {
    let tmp = std::env::temp_dir().join("cesium_ngsp_spz_input_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Gzip NGSP v3 payload with SH degree 1.
    let sh_rest_in = [[0.25f32, -0.1, 0.05], [0.0, 0.2, -0.15], [-0.2, 0.1, 0.3]];
    let spz_v3_blob = super::spz::encode_spz_v3(
        &[super::spz::SpzSplat {
            position: [1.5, -2.25, 3.0],
            scale_log: [0.1f32.ln(), 0.2f32.ln(), 0.3f32.ln()],
            rotation: [0.0, 0.0, 0.38268343, 0.9238795],
            opacity_logit: 1.5,
            sh_dc: [0.4, -0.2, 0.1],
            sh_rest: &sh_rest_in,
        }],
        1,
    )
    .unwrap();
    let v3_path = tmp.join("scene_v3.spz");
    std::fs::write(&v3_path, &spz_v3_blob).unwrap();

    let mut out_v3 = Vec::new();
    io::stream_splat_file_dispatch(&v3_path, 0, |b| {
        out_v3.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(out_v3.len(), 1);
    assert!((out_v3[0].pos[0] - 1.5).abs() < 1e-3);
    assert!((out_v3[0].pos[1] + 2.25).abs() < 1e-3);
    assert!((out_v3[0].pos[2] - 3.0).abs() < 1e-3);
    assert!((out_v3[0].scale[0] - 0.1).abs() < 0.02);
    assert_eq!(out_v3[0].sh_rest.len(), 3);
    assert!((out_v3[0].rot[3].abs() - 0.9238795).abs() < 0.01);

    // 2. Gzip NGSP v2 payload (3-byte XYZ rotation, sh_degree=0).
    let mut raw_v2 = Vec::with_capacity(16 + 19);
    raw_v2.extend_from_slice(b"NGSP");
    raw_v2.extend_from_slice(&2u32.to_le_bytes());
    raw_v2.extend_from_slice(&1u32.to_le_bytes());
    raw_v2.push(0); // sh_degree
    raw_v2.push(12); // fractional_bits
    raw_v2.push(0);
    raw_v2.push(0);
    let fixed_x = (2.0f32 * 4096.0).round() as i32;
    let fixed_y = (-4096.0f32).round() as i32;
    let fixed_z = (0.5f32 * 4096.0).round() as i32;
    for v in [fixed_x, fixed_y, fixed_z] {
        raw_v2.extend_from_slice(&v.to_le_bytes()[0..3]);
    }
    raw_v2.push(200); // alpha
    raw_v2.extend_from_slice(&[128, 128, 128]); // color
    raw_v2.extend_from_slice(&[160, 160, 160]); // scale
    raw_v2.extend_from_slice(&[128, 128, 128]); // rot xyz ~ (0,0,0) -> w ~ 1

    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&raw_v2).unwrap();
    let v2_blob = gz.finish().unwrap();
    let v2_path = tmp.join("scene_v2.spz");
    std::fs::write(&v2_path, &v2_blob).unwrap();

    let mut out_v2 = Vec::new();
    io::stream_splat_file_dispatch(&v2_path, 0, |b| {
        out_v2.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(out_v2.len(), 1);
    assert!((out_v2[0].pos[0] - 2.0).abs() < 1e-3);
    assert!((out_v2[0].pos[1] + 1.0).abs() < 1e-3);
    assert!((out_v2[0].pos[2] - 0.5).abs() < 1e-3);
    assert!(out_v2[0].rot[3] > 0.99);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn span_guard_raises_leaf_zoom_for_spz_precision() {
    let z = super::resolve_leaf_zoom_with_span_guard(12, Some(250.0), 48.85);
    assert!(
        z >= 16,
        "expected zoom >= 16 for <= 250 m tile span, got {z}"
    );
    let z_keep = super::resolve_leaf_zoom_with_span_guard(18, Some(500.0), 48.85);
    assert_eq!(z_keep, 18);
}
