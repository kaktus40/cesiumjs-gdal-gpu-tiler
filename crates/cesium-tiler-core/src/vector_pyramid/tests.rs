//! Unit tests for Mapbox filter evaluation and MVT / PNG vector pyramid generation.

use super::*;
use rusqlite::Connection;

#[test]
fn mapbox_filter_evaluates_logical_and_membership_ops() {
    let attrs = vec![
        ("nature".to_string(), "Autoroute".to_string()),
        ("lanes".to_string(), "4".to_string()),
    ];
    let f1 = serde_json::json!([
        "all",
        ["in", "nature", "Autoroute", "Nationale"],
        ["has", "lanes"]
    ]);
    assert!(eval_mapbox_filter(&f1, &attrs));

    let f2 = serde_json::json!(["==", "nature", "Chemin"]);
    assert!(!eval_mapbox_filter(&f2, &attrs));

    let f3 = serde_json::json!(["!", ["==", "nature", "Chemin"]]);
    assert!(eval_mapbox_filter(&f3, &attrs));
}

#[test]
fn builds_styled_mvt_and_png_pyramids_from_geojson_and_mapbox_style() {
    let tmp = std::env::temp_dir().join("tin_vector_pyramid_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let geojson_path = tmp.join("roads.geojson");
    std::fs::write(
        &geojson_path,
        r#"{
              "type": "FeatureCollection",
              "features": [
                {
                  "type": "Feature",
                  "properties": {"nature": "Autoroute", "name": "A1"},
                  "geometry": {"type": "LineString", "coordinates": [[2.30, 48.85], [2.40, 48.88]]}
                },
                {
                  "type": "Feature",
                  "properties": {"nature": "Chemin", "name": "Sentier"},
                  "geometry": {"type": "LineString", "coordinates": [[2.31, 48.86], [2.35, 48.87]]}
                }
              ]
            }"#,
    )
    .unwrap();

    let style_path = tmp.join("style.json");
    std::fs::write(
        &style_path,
        format!(
            r##"{{
                  "version": 8,
                  "name": "Test Roads",
                  "sources": {{ "roads": {{ "type": "vector", "tiles": [{}] }} }},
                  "layers": [
                    {{
                      "id": "major-roads",
                      "type": "line",
                      "source": "roads",
                      "source-layer": "roads",
                      "minzoom": 10,
                      "maxzoom": 12,
                      "filter": ["==", "nature", "Autoroute"],
                      "paint": {{ "line-color": "#ff6600", "line-width": 2.0 }}
                    }}
                  ]
                }}"##,
            serde_json::to_string(&geojson_path.to_string_lossy()).unwrap()
        ),
    )
    .unwrap();

    // 1. MVT MBTiles
    let mvt_out = tmp.join("roads_mvt.mbtiles");
    let mvt_stats = build_vector_pyramid(&VectorPyramidConfig {
        style_path: Some(style_path.clone()),
        output: mvt_out.clone(),
        output_format: OutputFormat::Sqlite,
        tile_format: VectorTileFormat::Mvt,
        min_zoom: 10,
        max_zoom: 12,
        ..Default::default()
    })
    .unwrap();
    assert!(mvt_stats.tiles_written > 0);
    let conn = Connection::open(&mvt_out).unwrap();
    let fmt: String = conn
        .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fmt, "pbf");

    // 2. Styled PNG MBTiles
    let png_out = tmp.join("roads_png.mbtiles");
    let png_stats = build_vector_pyramid(&VectorPyramidConfig {
        style_path: Some(style_path),
        output: png_out.clone(),
        output_format: OutputFormat::Sqlite,
        tile_format: VectorTileFormat::Png,
        min_zoom: 10,
        max_zoom: 12,
        ..Default::default()
    })
    .unwrap();
    assert!(png_stats.tiles_written > 0);
    let conn_png = Connection::open(&png_out).unwrap();
    let fmt_png: String = conn_png
        .query_row("SELECT value FROM metadata WHERE name='format'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fmt_png, "png");
    let blob: Vec<u8> = conn_png
        .query_row("SELECT tile_data FROM tiles LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(&blob[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

    let _ = std::fs::remove_dir_all(&tmp);
}
