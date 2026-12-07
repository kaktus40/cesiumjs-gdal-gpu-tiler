//! Unit tests for bottom-up imagery pyramid generation (WebP MBTiles + geodetic directory).

use super::*;

#[test]
fn imagery_pyramid_builds_valid_webp_mbtiles_and_geodetic_dir() {
    let tmp = std::env::temp_dir().join("cesium_tiler_imagery_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tif = tmp.join("ortho.tif");
    let bounds = GeoBounds::new(5.625, 45.0, 6.328125, 45.703125);
    create_synthetic_rgb_geotiff(&tif, bounds, 256, 256).unwrap();

    // 1. WebMercator WebP MBTiles
    let mb_path = tmp.join("ortho.mbtiles");
    let stats = build_imagery_pyramid(&ImageryConfig {
        inputs: vec![tif.clone()],
        output: mb_path.clone(),
        output_format: OutputFormat::Sqlite,
        tile_format: ImageryTileFormat::Webp,
        quality: 80,
        scheme: ImageryScheme::WebMercator,
        min_zoom: 8,
        max_zoom: Some(10),
        tile_size: 256,
        ..Default::default()
    })
    .unwrap();
    assert!(stats.total_tiles > 0);

    let conn = Connection::open(&mb_path).unwrap();
    let fmt: String = conn
        .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fmt, "webp");
    let blob: Vec<u8> = conn
        .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        &blob[0..4],
        b"RIFF",
        "WebP tile must start with RIFF header"
    );
    assert_eq!(
        &blob[8..12],
        b"WEBP",
        "WebP tile must contain WEBP signature"
    );
    drop(conn);

    // 2. Geodetic PNG static directory + tilemapresource.xml
    let dir_out = tmp.join("tms_png");
    let stats2 = build_imagery_pyramid(&ImageryConfig {
        inputs: vec![tif],
        output: dir_out.clone(),
        output_format: OutputFormat::Dir,
        tile_format: ImageryTileFormat::Png,
        scheme: ImageryScheme::Geodetic,
        min_zoom: 7,
        max_zoom: Some(9),
        tile_size: 256,
        ..Default::default()
    })
    .unwrap();
    assert!(stats2.total_tiles > 0);
    assert!(dir_out.join("tilemapresource.xml").exists());

    // 3. JPEG magic header smoke check
    let mut rgba = vec![255u8; 64 * 64 * 4];
    rgba[0] = 200;
    let jpg = encode_rgba_tile(&rgba, 64, ImageryTileFormat::Jpeg, 85).unwrap();
    assert_eq!(&jpg[0..2], &[0xff, 0xd8]);

    let _ = std::fs::remove_dir_all(&tmp);
}
