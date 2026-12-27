//! Unit and integration tests for the MNH (Canopy Height Model) pyramid builder.

use super::raster::{
    downsample_256, encode_heightmap_256_tile, encode_uniform_zero_tile, rasterize_polygons_256,
    rasterize_polygons_halo_69, MnhOverviewMode, MnhPolygon, MNH_TILE_PX,
};
use super::{build_mnh_pyramid, MnhConfig};
use crate::imagery::ImageryTileFormat;
use crate::rtin_cpu::halo_idx;
use crate::storage::OutputFormat;
use crate::terrain_glb::TerrainTileFormat;
use crate::terrain_rgb::HeightmapEncoding;
use crate::tiling::{GeoBounds, HALO_GRID_SIZE};
use rusqlite::Connection;
use std::io::Cursor;

#[test]
fn polygon_spill_roundtrip_and_raster_with_hole() {
    let outer = vec![(0.1, 0.1), (0.9, 0.1), (0.9, 0.9), (0.1, 0.9)];
    let hole = vec![(0.35, 0.35), (0.65, 0.35), (0.65, 0.65), (0.35, 0.65)];
    let poly = MnhPolygon::from_rings(vec![outer, hole], 18.0).expect("valid polygon");

    let mut buf = Vec::new();
    poly.write_record(&mut buf, 12, 34).unwrap();
    let mut cur = Cursor::new(buf);
    let (mx, my, decoded) = MnhPolygon::read_record(&mut cur).unwrap().unwrap();
    assert_eq!((mx, my), (12, 34));
    assert_eq!(decoded.height_m, 18.0);
    assert_eq!(decoded.rings.len(), 2);

    let bounds = GeoBounds::new(0.0, 0.0, 1.0, 1.0);
    let halo = rasterize_polygons_halo_69(&[&decoded], &bounds);
    assert_eq!(halo.len(), HALO_GRID_SIZE * HALO_GRID_SIZE);
    assert_eq!(halo[halo_idx(0, 0)], 0.0);
    assert_eq!(halo[halo_idx(12, 12)], 18.0);
    assert_eq!(halo[halo_idx(32, 32)], 0.0);

    let g256 = rasterize_polygons_256(&[&decoded], &bounds);
    assert_eq!(g256.len(), MNH_TILE_PX * MNH_TILE_PX);
    assert_eq!(g256[0], 0.0);
    assert_eq!(g256[50 * MNH_TILE_PX + 50], 18.0);
    assert_eq!(g256[128 * MNH_TILE_PX + 128], 0.0);
}

#[test]
fn downsample_and_png_encoding() {
    let zero_png =
        encode_uniform_zero_tile(HeightmapEncoding::TerrainRgb, ImageryTileFormat::Png).unwrap();
    let zero_grid = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];
    let png = encode_heightmap_256_tile(
        &zero_grid,
        HeightmapEncoding::TerrainRgb,
        ImageryTileFormat::Png,
        &zero_png,
    )
    .unwrap();
    assert_eq!(png, zero_png);

    let zero_webp =
        encode_uniform_zero_tile(HeightmapEncoding::TerrainRgb, ImageryTileFormat::Webp).unwrap();
    assert!(zero_webp.starts_with(b"RIFF") && &zero_webp[8..12] == b"WEBP");
    assert!(zero_webp.windows(4).any(|w| w == b"VP8L"));

    // Bit-exact lossless WebP roundtrip on mixed 0.0 m / 18.0 m TerrainRGB heights
    let mut mixed = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];
    mixed[0] = 18.0;
    mixed[128 * MNH_TILE_PX + 128] = 5.5;
    let webp_tile = encode_heightmap_256_tile(
        &mixed,
        HeightmapEncoding::TerrainRgb,
        ImageryTileFormat::Webp,
        &zero_webp,
    )
    .unwrap();
    let decoded = crate::imagery::decode_rgba_tile(&webp_tile, "webp", MNH_TILE_PX).unwrap();
    assert_eq!(
        crate::terrain_rgb::decode_terrain_rgb([decoded[0], decoded[1], decoded[2]]),
        18.0
    );
    let mid = (128 * MNH_TILE_PX + 128) * 4;
    assert_eq!(
        crate::terrain_rgb::decode_terrain_rgb([decoded[mid], decoded[mid + 1], decoded[mid + 2]]),
        5.5
    );
    assert_eq!(
        crate::terrain_rgb::decode_terrain_rgb([decoded[4], decoded[5], decoded[6]]),
        0.0
    );

    let mut nw = vec![0.0_f32; MNH_TILE_PX * MNH_TILE_PX];
    nw[0] = 20.0;
    let max_out = downsample_256(
        [&zero_grid, &zero_grid, &nw, &zero_grid],
        MnhOverviewMode::Max,
    );
    assert_eq!(max_out[0], 20.0);

    let mean_out = downsample_256(
        [&zero_grid, &zero_grid, &nw, &zero_grid],
        MnhOverviewMode::Mean,
    );
    assert!((mean_out[0] - 5.0).abs() < 1e-5);
}

#[test]
fn build_mnh_sqlite_quantized_mesh_and_terrain_rgb() {
    let tmp = std::env::temp_dir().join(format!("cesium_mnh_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let geojson_path = tmp.join("veg.geojson");
    let geojson = r#"{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "nature": "Forêt de conifères" },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[[2.30, 48.85], [2.32, 48.85], [2.32, 48.87], [2.30, 48.87], [2.30, 48.85]]]
      }
    }
  ]
}"#;
    std::fs::write(&geojson_path, geojson).unwrap();

    let qm_out = tmp.join("mnh_qm.sqlite");
    let qm_stats = build_mnh_pyramid(&MnhConfig {
        inputs: vec![geojson_path.clone()],
        output: qm_out.clone(),
        output_format: OutputFormat::Sqlite,
        terrain_format: TerrainTileFormat::QuantizedMesh,
        min_zoom: 10,
        max_zoom: 12,
        ..Default::default()
    })
    .unwrap();
    assert!(qm_stats.total_polygons >= 1);
    assert!(qm_stats.total_tiles >= 3);

    let conn = Connection::open(&qm_out).unwrap();
    let layer_json: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'layer.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(layer_json.contains("quantized-mesh-1.0"));
    assert!(layer_json.contains("MNH"));

    let rgb_out = tmp.join("mnh_rgb.sqlite");
    let rgb_stats = build_mnh_pyramid(&MnhConfig {
        inputs: vec![geojson_path],
        output: rgb_out.clone(),
        output_format: OutputFormat::Sqlite,
        terrain_format: TerrainTileFormat::TerrainRgb,
        min_zoom: 10,
        max_zoom: 12,
        ..Default::default()
    })
    .unwrap();
    assert!(rgb_stats.total_tiles >= 3);

    let rgb_conn = Connection::open(&rgb_out).unwrap();
    let enc: String = rgb_conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'encoding'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(enc, "terrain-rgb");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn build_mnh_terrarium_dir_with_custom_height_attr_and_bounds_clip() {
    let tmp = std::env::temp_dir().join(format!("cesium_mnh_dir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let geojson_path = tmp.join("veg_custom.geojson");
    let geojson = r#"{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "properties": { "canopy_h": 22.5 },
      "geometry": {
        "type": "MultiPolygon",
        "coordinates": [
          [[[2.30, 48.85], [2.32, 48.85], [2.32, 48.87], [2.30, 48.87], [2.30, 48.85]]],
          [[[5.00, 45.00], [5.02, 45.00], [5.02, 45.02], [5.00, 45.02], [5.00, 45.00]]]
        ]
      }
    }
  ]
}"#;
    std::fs::write(&geojson_path, geojson).unwrap();

    let dir_out = tmp.join("terrarium_dir");
    let stats = build_mnh_pyramid(&MnhConfig {
        inputs: vec![geojson_path],
        output: dir_out.clone(),
        output_format: OutputFormat::Dir,
        terrain_format: TerrainTileFormat::Terrarium,
        min_zoom: 10,
        max_zoom: 12,
        height_attr: Some("canopy_h".to_string()),
        overview_mode: MnhOverviewMode::Mean,
        bounds_override: Some(GeoBounds::new(2.25, 48.80, 2.35, 48.90)),
        ..Default::default()
    })
    .unwrap();
    // Only the Paris polygon is inside bounds_override; Lyon polygon is clipped out
    assert_eq!(stats.total_polygons, 1);
    assert!(dir_out.join("10").exists());
    assert!(dir_out.join("12").exists());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn build_mnh_reprojects_epsg2154_and_supports_base_dem_mns() {
    let tmp = std::env::temp_dir().join(format!("cesium_mnh_2154_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Lambert-93 (EPSG:2154) polygon around Paris (~652000, 6862000) -> ~2.345 E, 48.856 N
    let geojson_path = tmp.join("veg_2154.geojson");
    let geojson = r#"{
  "type": "FeatureCollection",
  "crs": { "type": "name", "properties": { "name": "urn:ogc:def:crs:EPSG::2154" } },
  "features": [
    {
      "type": "Feature",
      "properties": { "nature": "Taillis" },
      "geometry": {
        "type": "Polygon",
        "coordinates": [[[651500.0, 6861500.0], [652500.0, 6861500.0], [652500.0, 6862500.0], [651500.0, 6862500.0], [651500.0, 6861500.0]]]
      }
    }
  ]
}"#;
    std::fs::write(&geojson_path, geojson).unwrap();

    let dem_tif = tmp.join("base_dem.tif");
    crate::gdal_io::create_synthetic_dem_geotiff(
        &dem_tif,
        GeoBounds::new(2.20, 48.75, 2.50, 48.95),
        64,
        64,
    )
    .unwrap();

    let out_sqlite = tmp.join("mns_qm.sqlite");
    let stats = build_mnh_pyramid(&MnhConfig {
        inputs: vec![geojson_path],
        output: out_sqlite.clone(),
        output_format: OutputFormat::Sqlite,
        terrain_format: TerrainTileFormat::QuantizedMesh,
        min_zoom: 12,
        max_zoom: 13,
        base_dem: Some(dem_tif),
        ..Default::default()
    })
    .unwrap();

    assert_eq!(stats.total_polygons, 1);
    assert!(
        stats.bounds_4326.west > 2.0 && stats.bounds_4326.east < 3.0,
        "expected reprojected WGS84 lon in [2..3], got {:?}",
        stats.bounds_4326
    );
    assert!(
        stats.bounds_4326.south > 48.0 && stats.bounds_4326.north < 49.5,
        "expected reprojected WGS84 lat in [48..49.5], got {:?}",
        stats.bounds_4326
    );

    let conn = Connection::open(&out_sqlite).unwrap();
    let layer_json: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'layer.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(layer_json.contains("MNS"));

    let _ = std::fs::remove_dir_all(&tmp);
}
