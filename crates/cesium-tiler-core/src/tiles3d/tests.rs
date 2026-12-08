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
        mime_type: "image/jpeg",
    };
    let glb = mb.encode_glb_with_drape(Some(&tex)).unwrap();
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
