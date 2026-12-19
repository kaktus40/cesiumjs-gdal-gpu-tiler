//! Unit tests for `cesium-tiler` configuration rendering and TOML round-tripping.

use crate::config::{HardwareProfile, ResourceProfile, TinConfig};
use cesium_tiler_core::gpu::AdapterSummary;
use std::path::PathBuf;

#[test]
fn didactic_toml_roundtrip_preserves_all_settings() {
    let hw = HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_model: "Test CPU 16-Core".to_string(),
        logical_cores: 16,
        total_ram_gib: Some(32.0),
        available_ram_gib: Some(24.5),
        adapters: vec![AdapterSummary {
            name: "NVIDIA GeForce RTX 5060".to_string(),
            backend: "Vulkan".to_string(),
            device_type: "DiscreteGpu".to_string(),
        }],
        gdal_version: "GDAL 3.13".to_string(),
        disk_path: PathBuf::from("./output"),
        disk_free_gib: Some(396.0),
        disk_total_gib: Some(3600.0),
        detected_geoids: vec!["fr_ign_RAF20.tif".to_string()],
    };

    let mut cfg = TinConfig::recommended_for_host(&hw, ResourceProfile::Workstation);
    cfg.max_zoom = Some(17);
    cfg.watermask_below = Some(0.5);
    cfg.watermask_vector = Some("hydro/water.parquet".to_string());
    cfg.flatten_polygon = Some("pads.geojson".to_string());
    cfg.flatten_zone = Some("2.29,48.85,2.30,48.86,42.5".to_string());
    cfg.flatten_blend = 25.0;
    cfg.flatten_datum = "ortho".to_string();
    cfg.imagery_tile_format = "jpeg".to_string();
    cfg.imagery_quality = 88;
    cfg.imagery_scheme = "geodetic".to_string();
    cfg.imagery_max_zoom = Some(18);
    cfg.imagery_nodata_black = true;
    cfg.imagery = Some("output/ortho.mbtiles".to_string());
    cfg.wms_url = Some("https://example.com/wms".to_string());
    cfg.wms_layer = Some("ortho".to_string());

    let rendered = cfg.render_didactic_toml(&hw);
    assert!(rendered.contains("NVIDIA GeForce RTX 5060"));
    assert!(rendered.contains("CLI override: --workers"));
    assert!(rendered.contains("CLI override: --max-error"));
    assert!(rendered.contains("CLI override: --tile-format"));
    assert!(rendered.contains("fr_ign_RAF20.tif"));

    let parsed =
        TinConfig::parse_toml(&rendered).expect("generated cesium-tiler.toml must parse cleanly");
    assert_eq!(parsed.profile, ResourceProfile::Workstation);
    assert_eq!(
        parsed.gpu_adapter.as_deref(),
        Some("NVIDIA GeForce RTX 5060")
    );
    assert_eq!(parsed.workers, Some(14));
    assert_eq!(parsed.gdal_readers, Some(4));
    assert!(parsed.low_priority);
    assert_eq!(parsed.gpu_yield_ms, 2);
    assert_eq!(parsed.max_zoom, Some(17));
    assert_eq!(parsed.watermask_below, Some(0.5));
    assert_eq!(
        parsed.watermask_vector.as_deref(),
        Some("hydro/water.parquet")
    );
    assert_eq!(parsed.flatten_polygon.as_deref(), Some("pads.geojson"));
    assert_eq!(
        parsed.flatten_zone.as_deref(),
        Some("2.29,48.85,2.30,48.86,42.5")
    );
    assert!((parsed.flatten_blend - 25.0).abs() < 1e-6);
    assert_eq!(parsed.flatten_datum, "ortho");
    assert_eq!(parsed.imagery_tile_format, "jpeg");
    assert_eq!(parsed.imagery_quality, 88);
    assert_eq!(parsed.imagery_scheme, "geodetic");
    assert_eq!(parsed.imagery_max_zoom, Some(18));
    assert!(parsed.imagery_nodata_black);
    assert_eq!(parsed.imagery.as_deref(), Some("output/ortho.mbtiles"));
    assert_eq!(parsed.wms_url.as_deref(), Some("https://example.com/wms"));
    assert_eq!(parsed.wms_layer.as_deref(), Some("ortho"));
    assert_eq!(parsed.feature_d2_abs, 0.0);
    assert_eq!(parsed.feature_d2_slope, 0.0);
}
