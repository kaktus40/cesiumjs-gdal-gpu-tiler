//! Unit tests for 3D Tiles ear-clipping triangulation, glTF `.glb` generation, and
//! procedural layer classification.

use super::*;
use crate::ellipsoid::geodetic_to_ecef;

#[test]
fn earcut_triangulates_courtyard_building_and_builds_valid_glb() {
    // Square building with central courtyard hole
    let outer = vec![
        (6.0, 44.5),
        (6.0005, 44.5),
        (6.0005, 44.5004),
        (6.0, 44.5004),
    ];
    let hole = vec![
        (6.00015, 44.5001),
        (6.00015, 44.5003),
        (6.00035, 44.5003),
        (6.00035, 44.5001),
    ];
    let (verts, tris) = triangulate_polygon_with_holes(&[outer.clone(), hole.clone()]);
    assert_eq!(
        tris.len(),
        8,
        "Hollow square must yield 8 roof triangles, got {}",
        tris.len()
    );
    assert!(verts.len() >= 8);

    let b = BuildingFeature {
        rings: vec![outer, hole],
        lon_c: 6.00025,
        lat_c: 44.5002,
        z_bot: 1000.0,
        z_eaves: 1015.0,
        z_top: 1015.0,
        approx_area_m2: 1200.0,
        roof_rgba: [176, 92, 68, 255],
        wall_rgba: [232, 226, 214, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "Apartment".to_string(),
        height_m: 12.5,
        floors: 4,
        wall_mat: "Stone".to_string(),
        roof_mat: "Tile".to_string(),
        year: "1985".to_string(),
        draped_surface: None,
    };
    let house = BuildingFeature {
        rings: vec![vec![
            (6.001, 44.5),
            (6.0012, 44.5),
            (6.0012, 44.50012),
            (6.001, 44.50012),
        ]],
        lon_c: 6.0011,
        lat_c: 44.50006,
        z_bot: 1000.0,
        z_eaves: 1007.0,
        z_top: 1010.5,
        approx_area_m2: 180.0,
        roof_rgba: [176, 92, 68, 255],
        wall_rgba: [232, 226, 214, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "House".to_string(),
        height_m: 8.0,
        floors: 2,
        wall_mat: "Plaster".to_string(),
        roof_mat: "Tile".to_string(),
        year: "2012".to_string(),
        draped_surface: None,
    };
    let pylon = BuildingFeature {
        rings: vec![vec![
            (6.002, 44.5),
            (6.00205, 44.5),
            (6.00205, 44.50005),
            (6.002, 44.50005),
        ]],
        lon_c: 6.002025,
        lat_c: 44.500025,
        z_bot: 1000.0,
        z_eaves: 1028.0,
        z_top: 1028.0,
        approx_area_m2: 36.0,
        roof_rgba: [148, 158, 170, 255],
        wall_rgba: [134, 144, 156, 255],
        layer_kind: LayerKind::Tower,
        usage: "Utility".to_string(),
        nature: "Tower".to_string(),
        height_m: 25.5,
        floors: 0,
        wall_mat: "Steel".to_string(),
        roof_mat: String::new(),
        year: String::new(),
        draped_surface: None,
    };
    let c = geodetic_to_ecef(b.lon_c, b.lat_c, 1007.5);
    let mut mb = TileMeshBuilder::new(c, false);
    mb.add_building(&b);
    mb.add_building(&house);
    mb.add_building(&pylon);
    let glb = mb.encode_glb().unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    assert_eq!(u32::from_le_bytes(glb[4..8].try_into().unwrap()), 2);
    assert_eq!(
        u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize,
        glb.len()
    );
    // Verify EXT_mesh_features + EXT_structural_metadata JSON chunk
    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let json_str = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
    assert!(json_str.contains("EXT_mesh_features"));
    assert!(json_str.contains("EXT_structural_metadata"));
    assert!(json_str.contains("\"featureCount\":3"));
}

#[test]
fn layer_kind_and_procedural_specs_cover_all_bdtopo_layers() {
    assert_eq!(
        LayerKind::from_path(Path::new("construction_ponctuelle.parquet")),
        LayerKind::PointConstruction
    );
    assert_eq!(
        LayerKind::from_path(Path::new("construction_lineaire.parquet")),
        LayerKind::LinearConstruction
    );
    assert_eq!(
        LayerKind::from_path(Path::new("BDFORET_2-0_GPKG.gpkg")),
        LayerKind::Vegetation
    );
    assert_eq!(
        LayerKind::from_path(Path::new("BD-HAIE_haie.gpkg")),
        LayerKind::Vegetation
    );
    assert_eq!(
        LayerKind::from_path(Path::new("ligne_electrique.gpkg")),
        LayerKind::PowerLine
    );

    let (r, sides, h, eaves, rotor) = point_construction_spec("Eolienne", None);
    assert!(r > 1.0 && sides == 8 && h >= 80.0 && (eaves - 1.0).abs() < 1e-6 && rotor);

    let (_, _, h_clocher, eaves_clocher, rotor_clocher) =
        point_construction_spec("Clocher", Some(32.0));
    assert!((h_clocher - 32.0).abs() < 1e-6 && eaves_clocher < 1.0 && !rotor_clocher);

    assert!(linear_construction_spec(LayerKind::LinearConstruction, "Tunnel").is_none());
    assert_eq!(
        linear_construction_spec(LayerKind::LinearConstruction, "Pont"),
        Some((3.0, 1.8))
    );
    assert_eq!(
        linear_construction_spec(LayerKind::Vegetation, "Haie"),
        Some((1.2, 3.0))
    );

    let poly = build_regular_polygon(2.35, 48.85, 2.5, 8);
    assert_eq!(poly.len(), 8);
    let ribbon = build_ribbon_polygon(&[(2.35, 48.85), (2.351, 48.85)], 1.5).unwrap();
    assert_eq!(ribbon.len(), 4);
    assert!(vegetation_height_m("Forêt de conifères", None) > vegetation_height_m("Taillis", None));
}

#[test]
fn draped_roof_glb_embeds_texcoord0_and_jpeg_texture() {
    let b = BuildingFeature {
        rings: vec![vec![
            (2.35, 48.85),
            (2.3503, 48.85),
            (2.3503, 48.8502),
            (2.35, 48.8502),
        ]],
        lon_c: 2.35015,
        lat_c: 48.8501,
        z_bot: 35.0,
        z_eaves: 50.0,
        z_top: 53.0,
        approx_area_m2: 400.0,
        roof_rgba: [176, 92, 68, 255],
        wall_rgba: [232, 226, 214, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "Building".to_string(),
        height_m: 18.0,
        floors: 5,
        wall_mat: "Stone".to_string(),
        roof_mat: "Zinc".to_string(),
        year: "1900".to_string(),
        draped_surface: None,
    };
    let c = geodetic_to_ecef(b.lon_c, b.lat_c, 44.0);
    let mut mb = TileMeshBuilder::new(c, true);
    mb.add_building(&b);

    let rgba = vec![200u8; 16 * 16 * 4];
    let jpg = crate::imagery::encode_rgba_rect(
        &rgba,
        16,
        16,
        crate::imagery::ImageryTileFormat::Jpeg,
        78,
    )
    .unwrap();
    let tex = mesh::DrapeTexture {
        west: 2.35,
        south: 48.85,
        east: 2.3503,
        north: 48.8502,
        image_bytes: jpg,
        format: crate::imagery::DrapeTextureFormat::Jpeg,
    };
    let glb = mb
        .encode_glb_with_drape(Some(&tex), crate::meshopt_codec::MeshCompression::None)
        .unwrap();
    assert_eq!(&glb[0..4], b"glTF");
    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&glb[20..20 + json_len]).unwrap();
    let prims = json["meshes"][0]["primitives"].as_array().unwrap();
    assert_eq!(prims.len(), 2, "expected walls + draped roof primitives");
    assert!(prims[0]["attributes"]["COLOR_0"].is_number());
    assert!(prims[1]["attributes"]["TEXCOORD_0"].is_number());
    assert_eq!(json["images"][0]["mimeType"], "image/jpeg");
    assert_eq!(json["textures"][0]["source"], 0);
}

#[test]
fn quantized_glb_uses_khr_mesh_quantization_u16_indices_and_uniform_scale() {
    let b = BuildingFeature {
        rings: vec![vec![
            (2.35, 48.85),
            (2.3504, 48.85),
            (2.3504, 48.8503),
            (2.35, 48.8503),
        ]],
        lon_c: 2.3502,
        lat_c: 48.85015,
        z_bot: 35.0,
        z_eaves: 50.0,
        z_top: 54.0,
        approx_area_m2: 600.0,
        roof_rgba: [176, 92, 68, 255],
        wall_rgba: [232, 226, 214, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "Building".to_string(),
        height_m: 19.0,
        floors: 5,
        wall_mat: "Stone".to_string(),
        roof_mat: "Zinc".to_string(),
        year: "1900".to_string(),
        draped_surface: None,
    };
    let c = geodetic_to_ecef(b.lon_c, b.lat_c, 44.5);
    let mut mb = TileMeshBuilder::new(c, true);
    mb.add_building(&b);

    let rgba = vec![180u8; 16 * 16 * 4];
    let jpg = crate::imagery::encode_rgba_rect(
        &rgba,
        16,
        16,
        crate::imagery::ImageryTileFormat::Jpeg,
        78,
    )
    .unwrap();
    let tex = mesh::DrapeTexture {
        west: 2.35,
        south: 48.85,
        east: 2.3504,
        north: 48.8503,
        image_bytes: jpg,
        format: crate::imagery::DrapeTextureFormat::Jpeg,
    };

    let raw_glb = mb
        .encode_glb_with_drape(Some(&tex), crate::meshopt_codec::MeshCompression::None)
        .unwrap();
    let q_glb = mb
        .encode_glb_with_drape(Some(&tex), crate::meshopt_codec::MeshCompression::Quantize)
        .unwrap();
    assert!(
        q_glb.len() < raw_glb.len(),
        "quantized GLB ({}) must be smaller than raw f32 GLB ({})",
        q_glb.len(),
        raw_glb.len()
    );

    let json_len = u32::from_le_bytes(q_glb[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&q_glb[20..20 + json_len]).unwrap();

    let used = json["extensionsUsed"].as_array().unwrap();
    assert!(used.iter().any(|v| v == "KHR_mesh_quantization"));
    let req = json["extensionsRequired"].as_array().unwrap();
    assert!(req.iter().any(|v| v == "KHR_mesh_quantization"));

    let node = &json["nodes"][0];
    assert!(node["translation"].is_array());
    let scale = node["scale"].as_array().unwrap();
    let sx = scale[0].as_f64().unwrap();
    let sy = scale[1].as_f64().unwrap();
    let sz = scale[2].as_f64().unwrap();
    assert!(sx > 0.0 && (sx - sy).abs() < 1e-6 && (sx - sz).abs() < 1e-6);

    let accessors = json["accessors"].as_array().unwrap();
    let bvs = json["bufferViews"].as_array().unwrap();
    let prims = json["meshes"][0]["primitives"].as_array().unwrap();
    assert_eq!(prims.len(), 2);

    let pos_acc_idx = prims[0]["attributes"]["POSITION"].as_u64().unwrap() as usize;
    let pos_acc = &accessors[pos_acc_idx];
    assert_eq!(pos_acc["componentType"], 5123);
    assert_eq!(pos_acc["normalized"], true);
    assert_eq!(
        bvs[pos_acc["bufferView"].as_u64().unwrap() as usize]["byteStride"],
        8
    );

    let nrm_acc_idx = prims[0]["attributes"]["NORMAL"].as_u64().unwrap() as usize;
    let nrm_acc = &accessors[nrm_acc_idx];
    assert_eq!(nrm_acc["componentType"], 5120);
    assert_eq!(nrm_acc["normalized"], true);
    assert_eq!(
        bvs[nrm_acc["bufferView"].as_u64().unwrap() as usize]["byteStride"],
        4
    );

    let wall_idx_acc = &accessors[prims[0]["indices"].as_u64().unwrap() as usize];
    assert_eq!(wall_idx_acc["componentType"], 5123);

    let uv_acc = &accessors[prims[1]["attributes"]["TEXCOORD_0"].as_u64().unwrap() as usize];
    assert_eq!(uv_acc["componentType"], 5123);
    assert_eq!(uv_acc["normalized"], true);
}

#[test]
fn meshopt_glb_uses_ext_meshopt_compression_and_shrinks_payload() {
    let c = geodetic_to_ecef(2.351, 48.851, 45.0);
    let mut mb = TileMeshBuilder::new(c, true);
    for i in 0..8 {
        let dx = (i as f64) * 0.00025;
        let b = BuildingFeature {
            rings: vec![vec![
                (2.35 + dx, 48.85),
                (2.3502 + dx, 48.85),
                (2.3502 + dx, 48.8502),
                (2.35 + dx, 48.8502),
            ]],
            lon_c: 2.3501 + dx,
            lat_c: 48.8501,
            z_bot: 35.0,
            z_eaves: 50.0,
            z_top: 54.0,
            approx_area_m2: 400.0,
            roof_rgba: [176, 92, 68, 255],
            wall_rgba: [232, 226, 214, 255],
            layer_kind: LayerKind::Building,
            usage: "Residential".to_string(),
            nature: "Building".to_string(),
            height_m: 19.0,
            floors: 5,
            wall_mat: "Stone".to_string(),
            roof_mat: "Zinc".to_string(),
            year: "1900".to_string(),
            draped_surface: None,
        };
        mb.add_building(&b);
    }

    let q_glb = mb
        .encode_glb_with_drape(None, crate::meshopt_codec::MeshCompression::Quantize)
        .unwrap();
    let m_glb = mb
        .encode_glb_with_drape(None, crate::meshopt_codec::MeshCompression::Meshopt)
        .unwrap();
    assert!(
        m_glb.len() < q_glb.len(),
        "meshopt GLB ({}) should be smaller than quantized-only GLB ({})",
        m_glb.len(),
        q_glb.len()
    );

    let json_len = u32::from_le_bytes(m_glb[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&m_glb[20..20 + json_len]).unwrap();

    let used = json["extensionsUsed"].as_array().unwrap();
    assert!(used.iter().any(|v| v == "KHR_mesh_quantization"));
    assert!(used.iter().any(|v| v == "EXT_meshopt_compression"));
    let req = json["extensionsRequired"].as_array().unwrap();
    assert!(req.iter().any(|v| v == "KHR_mesh_quantization"));
    assert!(req.iter().any(|v| v == "EXT_meshopt_compression"));

    let buffers = json["buffers"].as_array().unwrap();
    assert_eq!(buffers.len(), 2);
    assert_eq!(
        buffers[1]["extensions"]["EXT_meshopt_compression"]["fallback"],
        true
    );

    let bvs = json["bufferViews"].as_array().unwrap();
    assert_eq!(
        bvs[0]["extensions"]["EXT_meshopt_compression"]["mode"],
        "ATTRIBUTES"
    );
    assert_eq!(bvs[0]["byteStride"], 8);
    assert!(bvs
        .iter()
        .any(
            |bv| bv["extensions"]["EXT_meshopt_compression"]["mode"] == "TRIANGLES"
                && bv.get("byteStride").is_none()
        ));
}

#[test]
fn draped_glb_supports_webp_and_ktx2_texture_extensions() {
    let b = BuildingFeature {
        rings: vec![vec![
            (2.35, 48.85),
            (2.3503, 48.85),
            (2.3503, 48.8502),
            (2.35, 48.8502),
        ]],
        lon_c: 2.35015,
        lat_c: 48.8501,
        z_bot: 35.0,
        z_eaves: 50.0,
        z_top: 53.0,
        approx_area_m2: 400.0,
        roof_rgba: [176, 92, 68, 255],
        wall_rgba: [232, 226, 214, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "Building".to_string(),
        height_m: 18.0,
        floors: 5,
        wall_mat: "Stone".to_string(),
        roof_mat: "Zinc".to_string(),
        year: "1900".to_string(),
        draped_surface: None,
    };
    let c = geodetic_to_ecef(b.lon_c, b.lat_c, 44.0);
    let mut mb = TileMeshBuilder::new(c, true);
    mb.add_building(&b);

    let rgba = vec![160u8; 16 * 16 * 4];
    let webp_bytes = crate::imagery::encode_drape_texture(
        &rgba,
        16,
        16,
        crate::imagery::DrapeTextureFormat::Webp,
        80,
    )
    .unwrap();
    let webp_tex = mesh::DrapeTexture {
        west: 2.35,
        south: 48.85,
        east: 2.3503,
        north: 48.8502,
        image_bytes: webp_bytes,
        format: crate::imagery::DrapeTextureFormat::Webp,
    };
    let webp_glb = mb
        .encode_glb_with_drape(
            Some(&webp_tex),
            crate::meshopt_codec::MeshCompression::Quantize,
        )
        .unwrap();
    let w_len = u32::from_le_bytes(webp_glb[12..16].try_into().unwrap()) as usize;
    let w_json: serde_json::Value = serde_json::from_slice(&webp_glb[20..20 + w_len]).unwrap();
    assert_eq!(w_json["images"][0]["mimeType"], "image/webp");
    assert_eq!(
        w_json["textures"][0]["extensions"]["EXT_texture_webp"]["source"],
        0
    );
    assert!(w_json["textures"][0].get("source").is_none());
    assert!(w_json["extensionsRequired"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "EXT_texture_webp"));

    // Synthetic KTX2 payload verifies KHR_texture_basisu wiring even when toktx/basisu is absent.
    let ktx2_tex = mesh::DrapeTexture {
        west: 2.35,
        south: 48.85,
        east: 2.3503,
        north: 48.8502,
        image_bytes: b"\xABKTX 20\xBB\r\n\x1A\n".to_vec(),
        format: crate::imagery::DrapeTextureFormat::Ktx2,
    };
    let ktx2_glb = mb
        .encode_glb_with_drape(
            Some(&ktx2_tex),
            crate::meshopt_codec::MeshCompression::Quantize,
        )
        .unwrap();
    let k_len = u32::from_le_bytes(ktx2_glb[12..16].try_into().unwrap()) as usize;
    let k_json: serde_json::Value = serde_json::from_slice(&ktx2_glb[20..20 + k_len]).unwrap();
    assert_eq!(k_json["images"][0]["mimeType"], "image/ktx2");
    assert_eq!(
        k_json["textures"][0]["extensions"]["KHR_texture_basisu"]["source"],
        0
    );
    assert!(k_json["extensionsRequired"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "KHR_texture_basisu"));
}

#[test]
fn min_root_children_constraint_raises_leaf_zoom() {
    // ~22 km x 28 km extent around Paris: too small to yield 200 root children at z=14.
    let bounds = GeoBounds::new(2.2, 48.75, 2.5, 49.0);
    let mut cfg = Tiles3dConfig::default();
    let base_zoom = cfg.leaf_zoom;

    // Without the constraint, the configured zoom is preserved.
    let (zoom, count) = resolve_leaf_zoom(&cfg, &bounds);
    assert_eq!(zoom, base_zoom);
    assert_eq!(
        count,
        estimate_root_children_count(&cfg, base_zoom, &bounds)
    );

    // With the constraint, the zoom is raised until the target is met.
    cfg.min_root_children = Some(200);
    let (raised_zoom, raised_count) = resolve_leaf_zoom(&cfg, &bounds);
    assert!(raised_zoom > base_zoom);
    assert!(raised_count >= 200);
    // Minimality: one zoom level below the resolved zoom must miss the target.
    assert!(estimate_root_children_count(&cfg, raised_zoom - 1, &bounds) < 200);
}

#[test]
fn min_root_children_never_lowers_leaf_zoom() {
    // France-sized extent already yields far more than 1 root child at any zoom.
    let bounds = GeoBounds::new(-5.0, 41.0, 10.0, 51.0);
    let cfg = Tiles3dConfig {
        leaf_zoom: 12,
        min_root_children: Some(1),
        ..Tiles3dConfig::default()
    };
    let (zoom, _) = resolve_leaf_zoom(&cfg, &bounds);
    assert_eq!(zoom, 12);
}

#[test]
fn draped_and_fine_primitives_preserve_feature_id_0_and_structural_metadata() {
    let b1 = BuildingFeature {
        rings: vec![vec![
            (2.2900, 48.8580),
            (2.2902, 48.8580),
            (2.2902, 48.8582),
            (2.2900, 48.8582),
        ]],
        lon_c: 2.2901,
        lat_c: 48.8581,
        z_bot: 35.0,
        z_eaves: 47.0,
        z_top: 50.0,
        approx_area_m2: 220.0,
        roof_rgba: [180, 90, 70, 255],
        wall_rgba: [220, 215, 205, 255],
        layer_kind: LayerKind::Building,
        usage: "Residential".to_string(),
        nature: "Building".to_string(),
        height_m: 12.0,
        floors: 4,
        wall_mat: "Stone".to_string(),
        roof_mat: "Slate".to_string(),
        year: "1920".to_string(),
        draped_surface: None,
    };
    let b2 = BuildingFeature {
        rings: vec![vec![
            (2.2904, 48.8580),
            (2.2906, 48.8580),
            (2.2906, 48.8582),
            (2.2904, 48.8582),
        ]],
        lon_c: 2.2905,
        lat_c: 48.8581,
        z_bot: 35.0,
        z_eaves: 60.0,
        z_top: 60.0,
        approx_area_m2: 250.0,
        roof_rgba: [130, 140, 150, 255],
        wall_rgba: [160, 165, 170, 255],
        layer_kind: LayerKind::Building,
        usage: "Industrial".to_string(),
        nature: "Warehouse".to_string(),
        height_m: 25.0,
        floors: 2,
        wall_mat: "Concrete".to_string(),
        roof_mat: "Metal".to_string(),
        year: "2005".to_string(),
        draped_surface: None,
    };
    let center = geodetic_to_ecef(2.2903, 48.8581, 45.0);
    // Test fine=true with roof draping and both None / Quantize compression
    let mut mb = TileMeshBuilder::new(center, true);
    mb.add_building(&b1);
    mb.add_building(&b2);

    let drape_tex = mesh::DrapeTexture {
        west: 2.2899,
        south: 48.8579,
        east: 2.2907,
        north: 48.8583,
        image_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
        format: crate::imagery::DrapeTextureFormat::Jpeg,
    };

    for comp in [
        crate::meshopt_codec::MeshCompression::None,
        crate::meshopt_codec::MeshCompression::Quantize,
    ] {
        let glb = mb.encode_glb_with_drape(Some(&drape_tex), comp).unwrap();
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json: serde_json::Value = serde_json::from_slice(&glb[20..20 + json_len]).unwrap();
        let bin_start = 20 + json_len + 8;
        let bin = &glb[bin_start..];

        // EXT_structural_metadata property table must expose height, usage, nature
        let schema_props = &json["extensions"]["EXT_structural_metadata"]["schema"]["classes"]
            ["feature"]["properties"];
        assert!(schema_props.get("height").is_some());
        assert!(schema_props.get("usage").is_some());
        assert!(schema_props.get("nature").is_some());
        assert_eq!(
            json["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"],
            2
        );

        let primitives = json["meshes"][0]["primitives"].as_array().unwrap();
        assert!(
            primitives.len() >= 2,
            "expected untextured walls/fine + draped roof primitives"
        );
        let mut seen_ids = std::collections::BTreeSet::new();
        for prim in primitives {
            let acc_idx = prim["attributes"]["_FEATURE_ID_0"]
                .as_u64()
                .expect("every primitive must have _FEATURE_ID_0")
                as usize;
            let fids = &prim["extensions"]["EXT_mesh_features"]["featureIds"][0];
            assert_eq!(fids["featureCount"], 2);
            assert_eq!(fids["attribute"], 0);
            assert_eq!(fids["propertyTable"], 0);

            let acc = &json["accessors"][acc_idx];
            let bv = &json["bufferViews"][acc["bufferView"].as_u64().unwrap() as usize];
            let offset = bv["byteOffset"].as_u64().unwrap_or(0) as usize
                + acc["byteOffset"].as_u64().unwrap_or(0) as usize;
            let count = acc["count"].as_u64().unwrap() as usize;
            let ctype = acc["componentType"].as_u64().unwrap();
            for i in 0..count {
                let fid = if ctype == 5123 {
                    u16::from_le_bytes(bin[offset + i * 2..offset + i * 2 + 2].try_into().unwrap())
                        as u32
                } else {
                    f32::from_le_bytes(bin[offset + i * 4..offset + i * 4 + 4].try_into().unwrap())
                        as u32
                };
                assert!(fid < 2, "invalid _FEATURE_ID_0 {fid} >= 2");
                seen_ids.insert(fid);
            }
        }
        assert_eq!(
            seen_ids.len(),
            2,
            "both buildings must appear in _FEATURE_ID_0"
        );
    }
}

#[test]
fn draped_surface_fibonacci_cdt_curvature_pruning_and_steep_valley_glb() {
    use crate::meshopt_codec::MeshCompression;
    use crate::tiles3d::drape_mesh::build_draped_surface;
    use crate::tiles3d::mesh::TileMeshBuilder;

    // ~400m x 400m forest polygon around Berlou (2.952, 43.497) with a clearing hole
    let cx = 2.952_f64;
    let cy = 43.497_f64;
    let dx = 0.0025_f64; // ~200m half-width
    let dy = 0.0018_f64; // ~200m half-height
    let outer = vec![
        (cx - dx, cy - dy),
        (cx + dx, cy - dy),
        (cx + dx, cy + dy),
        (cx - dx, cy + dy),
    ];
    let hole = vec![
        (cx - dx * 0.25, cy - dy * 0.25),
        (cx - dx * 0.25, cy + dy * 0.25),
        (cx + dx * 0.25, cy + dy * 0.25),
        (cx + dx * 0.25, cy - dy * 0.25),
    ];
    let rings = vec![outer, hole];

    // 1. Flat plain (dz <= 2.0 m): must skip CDT completely
    let flat = build_draped_surface(&rings, cy, 40.0, 2.0, 0.5, 18.0, 2.5, 0.0, |_, _| {
        Some(132.0)
    });
    assert!(flat.is_none(), "flat polygon should skip CDT");

    // 2. V-shaped steep valley (140 m at center -> 440 m on ridges): strong curvature at center
    let valley_dem = |lon: f64, _lat: f64| -> Option<f64> {
        let t = ((lon - cx) / dx).abs();
        Some(140.0 + 300.0 * t)
    };
    let ds_valley = build_draped_surface(&rings, cy, 40.0, 2.0, 0.5, 18.0, 2.5, 0.0, valley_dem)
        .expect("steep valley must generate DrapedSurface");
    assert!(!ds_valley.triangles.is_empty());
    assert_eq!(ds_valley.contour_rings.len(), 2);

    // Every vertex must sit flush on the DEM (no floating centroid plane!)
    for &(lon, lat, zb, zt) in &ds_valley.vertices {
        let z_dem = valley_dem(lon, lat).unwrap();
        assert!((zb - (z_dem - 2.5)).abs() < 1e-6);
        assert!((zt - (z_dem + 18.0)).abs() < 1e-6);
    }

    // 3. Planar ramp (d2z == 0): curvature pruning must keep fewer interior vertices
    let ramp_dem = |lon: f64, _lat: f64| -> Option<f64> {
        let t = (lon - (cx - dx)) / (2.0 * dx);
        Some(100.0 + 300.0 * t)
    };
    let ds_unpruned =
        build_draped_surface(&rings, cy, 40.0, 2.0, 0.0, 18.0, 2.5, 0.0, ramp_dem).unwrap();
    let ds_pruned =
        build_draped_surface(&rings, cy, 40.0, 2.0, 0.5, 18.0, 2.5, 0.0, ramp_dem).unwrap();
    assert!(
        ds_pruned.vertices.len() < ds_unpruned.vertices.len(),
        "curvature pruning should drop planar interior points ({} vs {})",
        ds_pruned.vertices.len(),
        ds_unpruned.vertices.len()
    );

    // 4. End-to-end GLB encoding with DrapedSurface + meshopt
    let z_bot = ds_valley
        .vertices
        .iter()
        .map(|v| v.2)
        .fold(f64::INFINITY, f64::min);
    let z_top = ds_valley
        .vertices
        .iter()
        .map(|v| v.3)
        .fold(f64::NEG_INFINITY, f64::max);
    let b = BuildingFeature {
        rings,
        lon_c: cx,
        lat_c: cy,
        z_bot,
        z_eaves: z_top,
        z_top,
        approx_area_m2: 160_000.0,
        roof_rgba: [46, 112, 46, 255],
        wall_rgba: [35, 85, 35, 255],
        layer_kind: LayerKind::Vegetation,
        usage: String::new(),
        nature: "Forêt de feuillus".to_string(),
        height_m: 18.0,
        floors: 0,
        wall_mat: String::new(),
        roof_mat: String::new(),
        year: String::new(),
        draped_surface: Some(ds_valley),
    };
    let center_ecef = geodetic_to_ecef(cx, cy, 0.5 * (z_bot + z_top));
    let mut mb = TileMeshBuilder::new(center_ecef, false);
    mb.add_building(&b);
    let glb = mb
        .encode_glb_with_drape(None, MeshCompression::Meshopt)
        .unwrap();
    assert_eq!(&glb[0..4], b"glTF");

    // 5. Self-intersecting bowtie contour must fall back gracefully (None) without panicking
    let bowtie = vec![vec![
        (cx - dx, cy - dy),
        (cx + dx, cy + dy),
        (cx + dx, cy - dy),
        (cx - dx, cy + dy),
    ]];
    let fallback = build_draped_surface(&bowtie, cy, 40.0, 2.0, 0.5, 18.0, 2.5, 0.0, valley_dem);
    assert!(
        fallback.is_none(),
        "self-intersecting contour should fall back to None"
    );
}
