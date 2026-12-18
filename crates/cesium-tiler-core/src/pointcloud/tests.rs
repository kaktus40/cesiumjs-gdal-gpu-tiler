//! Tests for the point-cloud pipeline.

use super::*;

#[test]
fn builds_pointcloud_3dtiles_from_synthetic_las() {
    let tmp = std::env::temp_dir().join("cesium_pc_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let las_path = tmp.join("sample.las");
    let out_db = tmp.join("pc.sqlite");

    // Write minimal valid LAS 1.2 (Point Format 2 with RGB)
    let mut las = vec![0u8; 227];
    las[0..4].copy_from_slice(b"LASF");
    las[24] = 1;
    las[25] = 2;
    las[94..96].copy_from_slice(&227u16.to_le_bytes());
    las[96..100].copy_from_slice(&227u32.to_le_bytes());
    las[104] = 2;
    las[105..107].copy_from_slice(&26u16.to_le_bytes());
    las[107..111].copy_from_slice(&10u32.to_le_bytes());
    las[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
    las[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
    las[147..155].copy_from_slice(&0.01f64.to_le_bytes());
    for i in 0..10i32 {
        let mut pt = [0u8; 26];
        pt[0..4].copy_from_slice(&(23_000_000 + i * 100).to_le_bytes()); // 2.3 deg lon
        pt[4..8].copy_from_slice(&(488_500_000 + i * 100).to_le_bytes()); // 48.85 deg lat
        pt[8..12].copy_from_slice(&(5000 + i * 100).to_le_bytes()); // 50m..59m
        pt[12..14].copy_from_slice(&1200u16.to_le_bytes());
        pt[15] = 6; // Building
        pt[20..22].copy_from_slice(&50000u16.to_le_bytes());
        pt[22..24].copy_from_slice(&30000u16.to_le_bytes());
        pt[24..26].copy_from_slice(&20000u16.to_le_bytes());
        las.extend_from_slice(&pt);
    }
    std::fs::write(&las_path, las).unwrap();

    let stats = build_pointcloud_pyramid(&PointCloudConfig {
        inputs: vec![las_path],
        output: out_db.clone(),
        output_format: OutputFormat::Sqlite,
        vertical_datum: VerticalDatumMode::Preserve,
        gzip: false,
        ..Default::default()
    })
    .unwrap();

    assert_eq!(stats.points_total, 10);
    assert!(stats.tiles_written >= 1);
    assert!(out_db.exists());
    let conn = Connection::open(&out_db).unwrap();
    let glb: Vec<u8> = conn
        .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&glb[20..20 + json_len]).unwrap();
    let used = json["extensionsUsed"].as_array().unwrap();
    assert!(used.iter().any(|v| v == "KHR_mesh_quantization"));
    assert!(used.iter().any(|v| v == "KHR_materials_unlit"));
    assert_eq!(json["meshes"][0]["primitives"][0]["material"], 0);
    assert!(json["materials"][0]["extensions"]["KHR_materials_unlit"].is_object());
    assert_eq!(json["bufferViews"][0]["byteStride"], 8);
    assert!(json["nodes"][0]["scale"].is_array());
    drop(conn);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn builds_pointcloud_3dtiles_from_synthetic_laz() {
    use std::io::Cursor;

    let tmp = std::env::temp_dir().join("cesium_pc_laz_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let laz_path = tmp.join("sample.laz");
    let out_db = tmp.join("pc_laz.sqlite");

    // Build LASzip VLR for Point Format 2 (Point10 + Rgb12)
    let items = laz::LazItemRecordBuilder::new()
        .add_item(laz::LazItemType::Point10)
        .add_item(laz::LazItemType::RGB12)
        .build();
    let laz_vlr = laz::LazVlr::from_laz_items(items);
    let mut vlr_bytes = Vec::new();
    laz_vlr.write_to(&mut vlr_bytes).unwrap();

    let point_offset = 227 + 54 + vlr_bytes.len();
    let mut hdr = vec![0u8; 227];
    hdr[0..4].copy_from_slice(b"LASF");
    hdr[24] = 1;
    hdr[25] = 2;
    hdr[94..96].copy_from_slice(&227u16.to_le_bytes());
    hdr[96..100].copy_from_slice(&(point_offset as u32).to_le_bytes());
    hdr[100..104].copy_from_slice(&1u32.to_le_bytes());
    hdr[104] = 2 | 0x80; // Point format 2 + LASzip bit
    hdr[105..107].copy_from_slice(&26u16.to_le_bytes());
    hdr[107..111].copy_from_slice(&12u32.to_le_bytes());
    hdr[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
    hdr[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
    hdr[147..155].copy_from_slice(&0.01f64.to_le_bytes());

    // 54-byte VLR header
    let mut vlr_hdr = [0u8; 54];
    vlr_hdr[2..16].copy_from_slice(b"laszip encoded");
    vlr_hdr[18..20].copy_from_slice(&22204u16.to_le_bytes());
    vlr_hdr[20..22].copy_from_slice(&(vlr_bytes.len() as u16).to_le_bytes());

    let mut full = Vec::new();
    full.extend_from_slice(&hdr);
    full.extend_from_slice(&vlr_hdr);
    full.extend_from_slice(&vlr_bytes);
    let mut cursor = Cursor::new(full);
    cursor.set_position(point_offset as u64);
    {
        let mut comp = laz::LasZipCompressor::new(&mut cursor, laz_vlr).unwrap();
        for i in 0..12i32 {
            let mut pt = [0u8; 26];
            pt[0..4].copy_from_slice(&(23_000_000 + i * 100).to_le_bytes());
            pt[4..8].copy_from_slice(&(488_500_000 + i * 100).to_le_bytes());
            pt[8..12].copy_from_slice(&(5000 + i * 100).to_le_bytes());
            pt[12..14].copy_from_slice(&1500u16.to_le_bytes());
            pt[15] = 2; // Ground
            pt[20..22].copy_from_slice(&40000u16.to_le_bytes());
            pt[22..24].copy_from_slice(&30000u16.to_le_bytes());
            pt[24..26].copy_from_slice(&20000u16.to_le_bytes());
            comp.compress_one(&pt).unwrap();
        }
        comp.done().unwrap();
    }
    std::fs::write(&laz_path, cursor.into_inner()).unwrap();

    let stats = build_pointcloud_pyramid(&PointCloudConfig {
        inputs: vec![laz_path],
        output: out_db.clone(),
        output_format: OutputFormat::Sqlite,
        vertical_datum: VerticalDatumMode::Preserve,
        gzip: false,
        ..Default::default()
    })
    .unwrap();

    assert_eq!(stats.points_total, 12);
    assert!(stats.tiles_written >= 1);
    assert!(out_db.exists());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pointcloud_glb_supports_meshopt_compression() {
    let pts: Vec<LasPoint> = (0..120)
        .map(|i| LasPoint {
            lon: 2.35 + (i as f64) * 1e-5,
            lat: 48.85 + ((i % 10) as f64) * 1e-5,
            z_m: 45.0 + (i as f64) * 0.1,
            rgb: [120, 140, (i % 255) as u8],
            classification: 6,
            intensity: 1000,
            ..Default::default()
        })
        .collect();
    let center = geodetic_to_ecef(2.3506, 48.85005, 50.0);
    let q_glb = encode_pointcloud_glb(
        &pts,
        center,
        crate::meshopt_codec::MeshCompression::Quantize,
    )
    .unwrap();
    let m_glb = encode_pointcloud_glb(&pts, center, crate::meshopt_codec::MeshCompression::Meshopt)
        .unwrap();
    assert!(
        m_glb.len() < q_glb.len(),
        "meshopt pointcloud GLB ({}) must be smaller than quantized ({})",
        m_glb.len(),
        q_glb.len()
    );
    let json_len = u32::from_le_bytes(m_glb[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&m_glb[20..20 + json_len]).unwrap();
    let req = json["extensionsRequired"].as_array().unwrap();
    assert!(req.iter().any(|v| v == "EXT_meshopt_compression"));
    assert_eq!(
        json["buffers"][1]["extensions"]["EXT_meshopt_compression"]["fallback"],
        true
    );
    assert_eq!(
        json["bufferViews"][0]["extensions"]["EXT_meshopt_compression"]["mode"],
        "ATTRIBUTES"
    );
}

#[test]
fn pointcloud_tileset_matrix_chain_matches_true_ecef() {
    let tmp = std::env::temp_dir().join("cesium_pc_matrix_chain_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let las_path = tmp.join("paris_grid.las");
    let mut las = vec![0u8; 227];
    las[0..4].copy_from_slice(b"LASF");
    las[24] = 1;
    las[25] = 2;
    las[94..96].copy_from_slice(&227u16.to_le_bytes());
    las[96..100].copy_from_slice(&227u32.to_le_bytes());
    las[104] = 2;
    las[105..107].copy_from_slice(&26u16.to_le_bytes());
    let mut expected_ecef = Vec::new();
    let n = 64usize;
    las[107..111].copy_from_slice(&(n as u32).to_le_bytes());
    las[131..139].copy_from_slice(&1e-7f64.to_le_bytes());
    las[139..147].copy_from_slice(&1e-7f64.to_le_bytes());
    las[147..155].copy_from_slice(&0.01f64.to_le_bytes());

    for i in 0..n {
        let lon = 2.28 + (i % 8) as f64 * 0.002;
        let lat = 48.85 + (i / 8) as f64 * 0.002;
        let alt = 80.0 + (i % 5) as f64 * 7.5;
        expected_ecef.push(geodetic_to_ecef(lon, lat, alt));
        let mut pt = [0u8; 26];
        pt[0..4].copy_from_slice(&((lon * 1e7).round() as i32).to_le_bytes());
        pt[4..8].copy_from_slice(&((lat * 1e7).round() as i32).to_le_bytes());
        pt[8..12].copy_from_slice(&((alt * 100.0).round() as i32).to_le_bytes());
        pt[15] = 6;
        las.extend_from_slice(&pt);
    }
    std::fs::write(&las_path, las).unwrap();

    let out_db = tmp.join("pc_none.sqlite");
    build_pointcloud_pyramid(&PointCloudConfig {
        inputs: vec![las_path],
        output: out_db.clone(),
        output_format: OutputFormat::Sqlite,
        vertical_datum: VerticalDatumMode::Preserve,
        leaf_zoom: 16,
        lod_levels: 3,
        max_points_per_tile: 8,
        compression: crate::meshopt_codec::MeshCompression::None,
        gzip: false,
        ..Default::default()
    })
    .unwrap();

    let conn = Connection::open(&out_db).unwrap();
    let ts_str: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'tileset.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let ts: serde_json::Value = serde_json::from_str(&ts_str).unwrap();

    fn ident() -> [f64; 16] {
        [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]
    }
    fn mul(a: [f64; 16], b: [f64; 16]) -> [f64; 16] {
        let mut out = [0.0; 16];
        for col in 0..4 {
            for row in 0..4 {
                out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
            }
        }
        out
    }
    fn walk_check(
        node: &serde_json::Value,
        parent_m: [f64; 16],
        conn: &Connection,
        expected: &[[f64; 3]],
        seen: &mut usize,
    ) {
        let local_m = node.get("transform").and_then(|v| v.as_array()).map(|arr| {
            let mut m = [0.0; 16];
            for (i, x) in arr.iter().enumerate() {
                m[i] = x.as_f64().unwrap();
            }
            m
        });
        let children = node.get("children").and_then(|v| v.as_array());
        if local_m.is_some() {
            assert!(
                children.is_none_or(|c| c.is_empty()),
                "nodes with non-empty children must not carry tile.transform"
            );
        }
        let world_m = local_m.map_or(parent_m, |lm| mul(parent_m, lm));
        if let Some(uri) = node
            .get("content")
            .and_then(|c| c.get("uri"))
            .and_then(|u| u.as_str())
        {
            let mut parts = uri.trim_end_matches(".glb").split('/');
            let z: u8 = parts.next().unwrap().parse().unwrap();
            let x: u32 = parts.next().unwrap().parse().unwrap();
            let y: u32 = parts.next().unwrap().parse().unwrap();
            let glb: Vec<u8> = conn
                .query_row(
                    "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
                    rusqlite::params![z, x, y],
                    |r| r.get(0),
                )
                .unwrap();
            let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
            let g: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
            let bin_off = 20 + jlen + 8;
            let acc = &g["accessors"][0];
            let cnt = acc["count"].as_u64().unwrap() as usize;
            let bv = &g["bufferViews"][acc["bufferView"].as_u64().unwrap() as usize];
            let off = bin_off + bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let t = g["nodes"][0]["translation"]
                .as_array()
                .map(|a| {
                    [
                        a[0].as_f64().unwrap(),
                        a[1].as_f64().unwrap(),
                        a[2].as_f64().unwrap(),
                    ]
                })
                .unwrap_or([0.0, 0.0, 0.0]);
            for i in 0..cnt {
                let b0 = off + i * 12;
                let gx = f32::from_le_bytes(glb[b0..b0 + 4].try_into().unwrap()) as f64 + t[0];
                let gy = f32::from_le_bytes(glb[b0 + 4..b0 + 8].try_into().unwrap()) as f64 + t[1];
                let gz = f32::from_le_bytes(glb[b0 + 8..b0 + 12].try_into().unwrap()) as f64 + t[2];
                // CesiumJS automatic glTF Y_UP_TO_Z_UP before multiplying by world_m:
                let (zx, zy, zz) = (gx, -gz, gy);
                let wx = world_m[0] * zx + world_m[4] * zy + world_m[8] * zz + world_m[12];
                let wy = world_m[1] * zx + world_m[5] * zy + world_m[9] * zz + world_m[13];
                let wz = world_m[2] * zx + world_m[6] * zy + world_m[10] * zz + world_m[14];
                let min_err = expected
                    .iter()
                    .map(|e| {
                        ((wx - e[0]).powi(2) + (wy - e[1]).powi(2) + (wz - e[2]).powi(2)).sqrt()
                    })
                    .fold(f64::INFINITY, f64::min);
                assert!(
                    min_err < 0.05,
                    "tile {uri} point {i} ECEF error {min_err:.3}m exceeds 5cm"
                );
                *seen += 1;
            }
        }
        if let Some(ch) = children {
            for child in ch {
                walk_check(child, world_m, conn, expected, seen);
            }
        }
    }

    let mut seen = 0usize;
    walk_check(&ts["root"], ident(), &conn, &expected_ecef, &mut seen);
    assert_eq!(seen, n);

    drop(conn);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pointcloud_glb_supports_attribute_pruning() {
    let pts = vec![
        LasPoint {
            lon: 2.2945,
            lat: 48.8584,
            z_m: 35.0,
            rgb: [255, 0, 0],
            classification: 2,
            intensity: 100,
            ..Default::default()
        },
        LasPoint {
            lon: 2.2946,
            lat: 48.8585,
            z_m: 40.0,
            rgb: [0, 255, 0],
            classification: 6,
            intensity: 200,
            ..Default::default()
        },
    ];
    let center = crate::ellipsoid::geodetic_to_ecef(2.29455, 48.85845, 37.5);
    let glb = super::glb::encode_pointcloud_glb_with_options(
        &pts,
        center,
        &super::glb::PointCloudGlbOptions {
            compression: crate::meshopt_codec::MeshCompression::Quantize,
            draco_precision_meters: 0.005,
            attributes: super::PointCloudAttributes {
                classification: false,
                intensity: false,
                ..Default::default()
            },
            discard_rgb: true,
        },
    )
    .unwrap();
    let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
    let attrs = doc["meshes"][0]["primitives"][0]["attributes"]
        .as_object()
        .unwrap();
    assert!(attrs.contains_key("POSITION"));
    assert!(!attrs.contains_key("COLOR_0"));
    assert!(!attrs.contains_key("_FEATURE_ID_0"));
    assert!(doc.get("extensions").is_none());
}

#[test]
fn pointcloud_glb_retains_extended_las_attributes_with_wildcard() {
    let attrs_all = super::PointCloudAttributes::from_spec("*");
    assert!(attrs_all.return_number && attrs_all.gps_time && attrs_all.point_source_id);
    let attrs_glob = super::PointCloudAttributes::from_spec("return_*,point_source_id");
    assert!(attrs_glob.return_number && attrs_glob.point_source_id && !attrs_glob.gps_time);

    let pts = vec![LasPoint {
        lon: 2.2945,
        lat: 48.8584,
        z_m: 35.0,
        rgb: [255, 0, 0],
        classification: 2,
        intensity: 100,
        return_number: 1,
        number_of_returns: 2,
        user_data: 42,
        point_source_id: 7,
        gps_time: 123456.75,
    }];
    let center = crate::ellipsoid::geodetic_to_ecef(2.2945, 48.8584, 35.0);
    let glb = super::glb::encode_pointcloud_glb_with_options(
        &pts,
        center,
        &super::glb::PointCloudGlbOptions {
            compression: crate::meshopt_codec::MeshCompression::Quantize,
            draco_precision_meters: 0.005,
            attributes: attrs_all,
            discard_rgb: false,
        },
    )
    .unwrap();
    let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
    let props = doc["extensions"]["EXT_structural_metadata"]["schema"]["classes"]["point"]
        ["properties"]
        .as_object()
        .unwrap();
    for key in [
        "classification",
        "intensity",
        "return_number",
        "number_of_returns",
        "point_source_id",
        "user_data",
        "gps_time",
    ] {
        assert!(props.contains_key(key), "missing property {key}");
    }
}

#[cfg(feature = "draco")]
#[test]
fn pointcloud_glb_supports_draco_compression() {
    let pts = vec![
        LasPoint {
            lon: 2.2945,
            lat: 48.8584,
            z_m: 35.0,
            rgb: [255, 128, 0],
            classification: 2,
            intensity: 100,
            ..Default::default()
        },
        LasPoint {
            lon: 2.2946,
            lat: 48.8585,
            z_m: 40.0,
            rgb: [0, 255, 128],
            classification: 6,
            intensity: 200,
            ..Default::default()
        },
        LasPoint {
            lon: 2.2947,
            lat: 48.8586,
            z_m: 45.0,
            rgb: [64, 64, 255],
            classification: 5,
            intensity: 300,
            ..Default::default()
        },
    ];
    let center = crate::ellipsoid::geodetic_to_ecef(2.2946, 48.8585, 40.0);
    let glb = super::glb::encode_pointcloud_glb_with_options(
        &pts,
        center,
        &super::glb::PointCloudGlbOptions {
            compression: crate::meshopt_codec::MeshCompression::Draco,
            draco_precision_meters: 0.005,
            attributes: super::PointCloudAttributes::default(),
            discard_rgb: false,
        },
    )
    .unwrap();
    let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
    let req = doc["extensionsRequired"].as_array().unwrap();
    assert!(req.iter().any(|v| v == "KHR_draco_mesh_compression"));
    let prim = &doc["meshes"][0]["primitives"][0];
    assert!(prim["extensions"]["KHR_draco_mesh_compression"]["attributes"]["POSITION"].is_number());
    assert!(doc["accessors"][0].get("bufferView").is_none());
    let bin_off = 20 + jlen + 8;
    assert_eq!(&glb[bin_off..bin_off + 5], b"DRACO");
}
