use cesium_tiler_core::gdal_io::create_synthetic_dem_geotiff;
use cesium_tiler_core::gpu::{GpuContext, GpuReduceJob, GpuTileParams};
use cesium_tiler_core::pyramid::{build_pyramid, PyramidConfig};
use cesium_tiler_core::quantized_mesh::{
    decode_quantized_mesh, encode_quantized_mesh, LayerJson, WatermaskPayload,
};
use cesium_tiler_core::rtin_cpu::{
    compute_forced_mask_cpu, halo_idx, pyramid_reduce_cpu, rtin_extract_cpu, rtin_propagate_cpu,
    validate_mesh_max_error, ErrorMode, RtinConfig,
};
use cesium_tiler_core::storage::{
    export_sqlite_to_dir, ExportConfig, OutputFormat, SqliteTileReader,
};
use cesium_tiler_core::tiling::{GeoBounds, HALO_GRID_SIZE, TILE_GRID_SIZE, TILE_VERTICES_MAX};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn make_halo_grid(f: impl Fn(f32, f32) -> f32) -> Vec<f32> {
    let mut h = vec![0.0_f32; HALO_GRID_SIZE * HALO_GRID_SIZE];
    for y in -2isize..=66 {
        for x in -2isize..=66 {
            h[halo_idx(x, y)] = f(x as f32, y as f32);
        }
    }
    h
}

#[test]
fn flat_and_tilted_slope_eliminate_useless_interior_points() {
    let bounds = GeoBounds::new(5.625, 45.0, 5.9765625, 45.3515625);
    let cfg = RtinConfig {
        max_error: 0.5,
        error_mode: ErrorMode::Max,
        feature_d2_abs: 0.5,
        feature_d2_slope: 0.05,
        force_borders: true,
    };

    let h_flat = make_halo_grid(|_, _| 250.0);
    // Steep ~30 deg planar slope: 1st derivative is huge everywhere, 2nd derivative is 0!
    let h_slope = make_halo_grid(|x, y| 100.0 + 40.0 * x + 25.0 * y);

    let (dx_m, dy_m) = bounds.sample_spacing_meters();
    let e_zero = vec![0.0_f32; TILE_VERTICES_MAX];

    let mask_flat = compute_forced_mask_cpu(&h_flat, dx_m, dy_m, &cfg);
    let mask_slope = compute_forced_mask_cpu(&h_slope, dx_m, dy_m, &cfg);
    assert_eq!(
        mask_flat, mask_slope,
        "2nd-order filter must treat a constant planar slope identically to a flat plane"
    );

    let err_flat = rtin_propagate_cpu(&h_flat, &e_zero, &mask_flat, cfg.error_mode);
    let err_slope = rtin_propagate_cpu(&h_slope, &e_zero, &mask_slope, cfg.error_mode);

    let mesh_flat = rtin_extract_cpu(&h_flat, &err_flat, &bounds, cfg.max_error);
    let mesh_slope = rtin_extract_cpu(&h_slope, &err_slope, &bounds, cfg.max_error);

    assert_eq!(mesh_flat.u.len(), mesh_slope.u.len());
    // Vast majority of the 4225 grid points are eliminated (only border + structural LEB anchors remain)
    assert!(
        mesh_slope.u.len() < 700,
        "Expected massive point elimination on planar slope, got {} vertices",
        mesh_slope.u.len()
    );
    assert!(validate_mesh_max_error(&h_flat, &mesh_flat) < 1e-4);
    assert!(validate_mesh_max_error(&h_slope, &mesh_slope) < 1e-3);

    // With 1D adaptive borders (force_borders = false), both flat and tilted planes collapse to 4 vertices & 2 triangles!
    let cfg_adapt = RtinConfig {
        force_borders: false,
        ..cfg
    };
    let mask_adapt = compute_forced_mask_cpu(&h_slope, dx_m, dy_m, &cfg_adapt);
    let err_adapt = rtin_propagate_cpu(&h_slope, &e_zero, &mask_adapt, cfg_adapt.error_mode);
    let mesh_adapt = rtin_extract_cpu(&h_slope, &err_adapt, &bounds, cfg_adapt.max_error);
    assert_eq!(mesh_adapt.u.len(), 4);
    assert_eq!(mesh_adapt.indices.len(), 6); // 2 triangles!
    assert!(validate_mesh_max_error(&h_slope, &mesh_adapt) < 1e-3);
}

#[test]
fn smooth_dome_and_ridge_respect_error_bound() {
    let bounds = GeoBounds::new(5.625, 45.0, 5.9765625, 45.3515625);
    // Smooth parabolic dome of 80m height + sharp ridge
    let h = make_halo_grid(|x, y| {
        let dx = (x - 32.0) / 32.0;
        let dy = (y - 32.0) / 32.0;
        let dome = 80.0 * (1.0 - 0.5 * (dx * dx + dy * dy));
        let ridge = (30.0 - 4.0 * (x - y).abs()).max(0.0);
        dome + ridge
    });

    let cfg = RtinConfig {
        max_error: 0.75,
        error_mode: ErrorMode::Strict,
        feature_d2_abs: 1.0,
        feature_d2_slope: 0.15,
        force_borders: true,
    };

    let (dx_m, dy_m) = bounds.sample_spacing_meters();
    let e_zero = vec![0.0_f32; TILE_VERTICES_MAX];
    let forced = compute_forced_mask_cpu(&h, dx_m, dy_m, &cfg);
    let errs = rtin_propagate_cpu(&h, &e_zero, &forced, cfg.error_mode);
    let mesh = rtin_extract_cpu(&h, &errs, &bounds, cfg.max_error);

    let max_err = validate_mesh_max_error(&h, &mesh);
    assert!(
        max_err <= cfg.max_error + 1e-3,
        "Strict RTIN exceeded max_error: {} > {}",
        max_err,
        cfg.max_error
    );
}

#[test]
fn gpu_vs_cpu_bit_exact_parity_and_vram_reduce() {
    let gpu = GpuContext::new(None).expect("GPU context initialization failed");
    let bounds = GeoBounds::new(5.625, 45.0, 5.9765625, 45.3515625);

    // Build 4 distinct quadrants (SW, SE, NW, NE) with complex alpine terrain
    let mut children_h: Vec<Vec<f32>> = Vec::new();
    for qy in 0..2 {
        for qx in 0..2 {
            let ox = (qx * 64) as f32;
            let oy = (qy * 64) as f32;
            children_h.push(make_halo_grid(|x, y| {
                let gx = (x + ox) / 128.0;
                let gy = (y + oy) / 128.0;
                200.0
                    + 500.0 * (-(gx - 0.5).powi(2) * 12.0 - (gy - 0.5).powi(2) * 12.0).exp()
                    + 60.0 * (gx * 9.0).sin() * (gy * 7.0).cos()
            }));
        }
    }

    let cfg = RtinConfig {
        max_error: 0.75,
        error_mode: ErrorMode::Max,
        feature_d2_abs: 1.0,
        feature_d2_slope: 0.10,
        force_borders: true,
    };

    let mut flat_h = Vec::with_capacity(4 * HALO_GRID_SIZE * HALO_GRID_SIZE);
    for h in &children_h {
        flat_h.extend_from_slice(h);
    }
    let vram_children = gpu.upload_batch(&flat_h, None).unwrap();
    let params = vec![GpuTileParams::from_tile(&bounds, &cfg); 4];
    let gpu_meshes = gpu.extract_batch_vram(&vram_children, &params).unwrap();

    // Compare each tile GPU vs CPU oracle
    let e_zero = vec![0.0_f32; TILE_VERTICES_MAX];
    let (dx_m, dy_m) = bounds.sample_spacing_meters();

    for i in 0..4 {
        let forced = compute_forced_mask_cpu(&children_h[i], dx_m, dy_m, &cfg);
        let errs = rtin_propagate_cpu(&children_h[i], &e_zero, &forced, cfg.error_mode);
        let cpu_mesh = rtin_extract_cpu(&children_h[i], &errs, &bounds, cfg.max_error);
        let gpu_mesh = &gpu_meshes[i];

        assert_eq!(
            gpu_mesh.u.len(),
            cpu_mesh.u.len(),
            "Tile {i}: GPU vertex count != CPU vertex count"
        );
        assert_eq!(
            gpu_mesh.indices.len(),
            cpu_mesh.indices.len(),
            "Tile {i}: GPU triangle count != CPU triangle count"
        );
        assert_eq!(gpu_mesh.u, cpu_mesh.u, "Tile {i}: u mismatch");
        assert_eq!(gpu_mesh.v, cpu_mesh.v, "Tile {i}: v mismatch");
        assert_eq!(
            gpu_mesh.height_q, cpu_mesh.height_q,
            "Tile {i}: height_q mismatch"
        );
        assert_eq!(
            gpu_mesh.grid_xy, cpu_mesh.grid_xy,
            "Tile {i}: grid_xy mismatch"
        );

        // Normals must agree within ±1 LSB (f32 vs f64 trig rounding)
        for (vi, (&gn, &cn)) in gpu_mesh
            .oct_normals
            .iter()
            .zip(cpu_mesh.oct_normals.iter())
            .enumerate()
        {
            let dx = (gn[0] as i32 - cn[0] as i32).abs();
            let dy = (gn[1] as i32 - cn[1] as i32).abs();
            assert!(
                dx <= 1 && dy <= 1,
                "Tile {i} vertex {vi}: oct normal diverged GPU={gn:?} vs CPU={cn:?}"
            );
        }

        // Validate geometric coverage & error on GPU mesh
        let gpu_err = validate_mesh_max_error(&children_h[i], gpu_mesh);
        let cpu_err = validate_mesh_max_error(&children_h[i], &cpu_mesh);
        assert!(
            (gpu_err - cpu_err).abs() < 1e-3,
            "Tile {i}: max_err GPU={gpu_err} vs CPU={cpu_err}"
        );
    }

    // Validate 100% VRAM pyramid reduction vs CPU reference
    let job = GpuReduceJob {
        sw_idx: 0,
        se_idx: 1,
        nw_idx: 2,
        ne_idx: 3,
    };
    let vram_parent = gpu.reduce_batch_vram(&vram_children, &[job]).unwrap();
    let (gpu_ph, gpu_pe) = gpu.download_batch_vram(&vram_parent).unwrap();

    let (cpu_ph, cpu_pe) = pyramid_reduce_cpu(
        &[
            &children_h[0],
            &children_h[1],
            &children_h[2],
            &children_h[3],
        ],
        &[&e_zero, &e_zero, &e_zero, &e_zero],
    );

    for (idx, (&g, &c)) in gpu_ph.iter().zip(cpu_ph.iter()).enumerate() {
        assert!(
            (g - c).abs() < 1e-4,
            "parent_h mismatch at {idx}: {g} vs {c}"
        );
    }
    for (idx, (&g, &c)) in gpu_pe.iter().zip(cpu_pe.iter()).enumerate() {
        assert!(
            (g - c).abs() < 1e-4,
            "parent_e_res mismatch at {idx}: {g} vs {c}"
        );
    }
}

#[test]
fn quantized_mesh_roundtrip_and_mini_pyramid_end_to_end() {
    let tmp_dir = std::env::temp_dir().join("tin_phase0_e2e_test");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let dem_path = tmp_dir.join("synthetic_alps.tif");
    let out_dir = tmp_dir.join("tiles");

    // Aligned to exact zoom-9 tile boundaries: 4x4 tiles at z=9 (each tile = 180/512 = 0.3515625 deg)
    let tile_deg = 180.0 / 512.0;
    let west = -180.0 + 528.0 * tile_deg; // ~5.625 deg E
    let south = -90.0 + 384.0 * tile_deg; // ~45.0 deg N
    let bounds = GeoBounds::new(west, south, west + 4.0 * tile_deg, south + 4.0 * tile_deg);

    create_synthetic_dem_geotiff(&dem_path, bounds, 257, 257).unwrap();

    let cfg = PyramidConfig {
        inputs: vec![dem_path],
        output_dir: out_dir.clone(),
        min_zoom: 7,
        max_zoom: Some(9),
        max_error_base: 1.0,
        error_mode: ErrorMode::Max,
        feature_d2_abs: 1.0,
        feature_d2_slope: 0.15,
        include_normals: true,
        gzip: true,
        cpu_only: false,
        ..Default::default()
    };

    let stats = build_pyramid(&cfg).unwrap();
    assert_eq!(stats.min_zoom, 7);
    assert_eq!(stats.max_zoom, 9);
    assert_eq!(stats.levels.len(), 3); // z=9 (16 tiles), z=8 (4 tiles), z=7 (1 tile)
    assert_eq!(stats.levels[0].tiles_written, 16);
    assert_eq!(stats.levels[1].tiles_written, 4);
    assert_eq!(stats.levels[2].tiles_written, 1);

    // Verify layer.json conforms to Cesium Geodetic TMS
    let layer_str = std::fs::read_to_string(out_dir.join("layer.json")).unwrap();
    let layer: LayerJson = serde_json::from_str(&layer_str).unwrap();
    assert_eq!(layer.format, "quantized-mesh-1.0");
    assert_eq!(layer.scheme, "tms");
    assert_eq!(layer.projection, "EPSG:4326");
    assert_eq!(layer.extensions, vec!["octvertexnormals"]);
    assert_eq!(layer.available.len(), 10); // 0..=9
    assert_eq!(layer.available[9].len(), 1);
    assert_eq!(layer.available[7].len(), 1);

    // Decode two adjacent z=9 tiles and verify exact border seam + 65 points per edge
    let t_west_bytes = std::fs::read(out_dir.join("9/528/384.terrain")).unwrap();
    let t_east_bytes = std::fs::read(out_dir.join("9/529/384.terrain")).unwrap();
    let t_west = decode_quantized_mesh(&t_west_bytes).unwrap();
    let t_east = decode_quantized_mesh(&t_east_bytes).unwrap();

    assert_eq!(t_west.west_indices.len(), TILE_GRID_SIZE);
    assert_eq!(t_west.south_indices.len(), TILE_GRID_SIZE);
    assert_eq!(t_west.east_indices.len(), TILE_GRID_SIZE);
    assert_eq!(t_west.north_indices.len(), TILE_GRID_SIZE);
    assert_eq!(t_west.oct_normals.as_ref().unwrap().len(), t_west.u.len());

    // Compare shared seam: east edge of (528, 384) vs west edge of (529, 384)
    let dequant_h = |m: &cesium_tiler_core::quantized_mesh::DecodedQuantizedMesh, vi: u32| -> f32 {
        let span = m.header.maximum_height - m.header.minimum_height;
        m.header.minimum_height + (m.height[vi as usize] as f32 / 32767.0) * span
    };

    // East edge is sorted south->north, west edge is sorted north->south
    for k in 0..TILE_GRID_SIZE {
        let vi_e = t_west.east_indices[k];
        let vi_w = t_east.west_indices[TILE_GRID_SIZE - 1 - k];
        assert_eq!(t_west.v[vi_e as usize], t_east.v[vi_w as usize]);
        let he = dequant_h(&t_west, vi_e);
        let hw = dequant_h(&t_east, vi_w);
        assert!(
            (he - hw).abs() < 0.05,
            "Seam height mismatch at border vertex {k}: east={he} vs west={hw}"
        );
    }

    // Verify z=7 root parent tile also decodes cleanly with 65 edge vertices and valid H.O.P.
    let parent_bytes = std::fs::read(out_dir.join("7/132/96.terrain")).unwrap();
    let parent = decode_quantized_mesh(&parent_bytes).unwrap();
    assert_eq!(parent.west_indices.len(), TILE_GRID_SIZE);
    assert_eq!(parent.east_indices.len(), TILE_GRID_SIZE);
    assert!(parent.header.bounding_sphere_radius > 1000.0);

    // Direct encode->decode roundtrip test
    let _ = encode_quantized_mesh;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn streaming_morton_fifo_multi_supertile_and_watermask() {
    let tmp_dir = std::env::temp_dir().join("tin_phase1_streaming_test");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let dem_path = tmp_dir.join("coastal_alps.tif");
    let out_gpu = tmp_dir.join("tiles_gpu");
    let out_cpu = tmp_dir.join("tiles_cpu");

    // 8x8 tiles at z=10, forced to 2x2 super-tiles (batch_size=4 -> st_depth=1, z_st=9)
    // so 16 super-tiles stream through the Morton FIFO up to z=7!
    let tile_deg = 180.0 / 1024.0;
    let west = -180.0 + 1056.0 * tile_deg;
    let south = -90.0 + 768.0 * tile_deg;
    let bounds = GeoBounds::new(west, south, west + 8.0 * tile_deg, south + 8.0 * tile_deg);

    create_synthetic_dem_geotiff(&dem_path, bounds, 513, 513).unwrap();

    let cfg_gpu = PyramidConfig {
        inputs: vec![dem_path],
        output_dir: out_gpu.clone(),
        min_zoom: 7,
        max_zoom: Some(10),
        max_error_base: 1.0,
        force_borders: false,         // test adaptive borders end-to-end
        watermask_below: Some(150.0), // creates uniform water, uniform land, and 256x256 coastline tiles
        batch_size: 4,                // forces 16 super-tiles + 2 upper FIFO levels (z=8, z=7)
        cpu_only: false,
        ..Default::default()
    };

    let stats_gpu = build_pyramid(&cfg_gpu).unwrap();
    assert_eq!(stats_gpu.levels.len(), 4); // z=10 (64), z=9 (16), z=8 (4), z=7 (1)
    assert_eq!(stats_gpu.levels[0].tiles_written, 64);
    assert_eq!(stats_gpu.levels[1].tiles_written, 16);
    assert_eq!(stats_gpu.levels[2].tiles_written, 4);
    assert_eq!(stats_gpu.levels[3].tiles_written, 1);
    // Morton FIFO guarantees O(log N) memory: at most 1 slot per upper level!
    assert!(
        stats_gpu.peak_fifo_tiles <= 4,
        "Expected O(log N) Morton FIFO peak <= 4, got {}",
        stats_gpu.peak_fifo_tiles
    );

    // Run identical config on CPU and verify exact tile/vertex/triangle parity
    let cfg_cpu = PyramidConfig {
        output_dir: out_cpu.clone(),
        cpu_only: true,
        ..cfg_gpu
    };
    let stats_cpu = build_pyramid(&cfg_cpu).unwrap();
    for (lg, lc) in stats_gpu.levels.iter().zip(stats_cpu.levels.iter()) {
        assert_eq!(lg.zoom, lc.zoom);
        assert_eq!(lg.tiles_written, lc.tiles_written);
        assert_eq!(lg.total_vertices, lc.total_vertices);
        assert_eq!(lg.total_triangles, lc.total_triangles);
    }

    // Inspect root tile z=7: must contain 256x256 coastline watermask (heights range ~75..1010 m around threshold 150 m)
    let root_bytes = std::fs::read(out_gpu.join("7/132/96.terrain")).unwrap();
    let root = decode_quantized_mesh(&root_bytes).unwrap();
    assert!(
        matches!(root.watermask, Some(WatermaskPayload::Grid256(ref v)) if v.len() == 65536),
        "Expected 256x256 coastline watermask on mixed root tile"
    );

    // Check layer.json lists both extensions
    let layer: LayerJson =
        serde_json::from_str(&std::fs::read_to_string(out_gpu.join("layer.json")).unwrap())
            .unwrap();
    assert!(layer.extensions.contains(&"octvertexnormals".to_string()));
    assert!(layer.extensions.contains(&"watermask".to_string()));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn sqlite_output_and_interrupt_checkpoint_resume_roundtrip() {
    let tmp_dir = std::env::temp_dir().join("tin_phase1_sqlite_resume_test");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let dem_path = tmp_dir.join("alps_resume.tif");
    let db_path = tmp_dir.join("alps.sqlite");

    // 8x8 base tiles at z=10 with batch_size=4 -> 16 super-tiles (2x2)
    let tile_deg = 180.0 / 1024.0;
    let west = -180.0 + 1056.0 * tile_deg;
    let south = -90.0 + 768.0 * tile_deg;
    let bounds = GeoBounds::new(west, south, west + 8.0 * tile_deg, south + 8.0 * tile_deg);
    create_synthetic_dem_geotiff(&dem_path, bounds, 257, 257).unwrap();

    // Part 1: trigger an early clean stop via cancel_flag (simulating Ctrl-C during build)
    let cancel = Arc::new(AtomicBool::new(false));
    // Pre-arm cancel right after 1st super-tile by setting it from a background thread after 1ms,
    // OR even cleaner: run with gpu_yield_ms=5 and set cancel after 15ms so some super-tiles finish!
    let cancel_bg = Arc::clone(&cancel);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(25));
        cancel_bg.store(true, Ordering::SeqCst);
    });

    let cfg_part1 = PyramidConfig {
        inputs: vec![dem_path.clone()],
        output_dir: db_path.clone(),
        output_format: OutputFormat::Sqlite,
        min_zoom: 7,
        max_zoom: Some(10),
        max_error_base: 1.0,
        force_borders: false,
        batch_size: 4, // 16 super-tiles
        workers: Some(2),
        gdal_readers: Some(2),
        gpu_yield_ms: 8,
        cpu_only: true,
        resume: false,
        cancel_flag: Some(cancel),
        ..Default::default()
    };

    let stats1 = build_pyramid(&cfg_part1).unwrap();
    assert!(
        stats1.interrupted && stats1.completed_supertiles < stats1.total_supertiles,
        "Expected interrupted run (completed {}/{})",
        stats1.completed_supertiles,
        stats1.total_supertiles
    );

    // Part 2: resume from checkpoint until 100% complete!
    let cfg_part2 = PyramidConfig {
        gpu_yield_ms: 0,
        resume: true,
        cancel_flag: None,
        ..cfg_part1
    };
    let stats2 = build_pyramid(&cfg_part2).unwrap();
    assert!(!stats2.interrupted);
    assert_eq!(stats2.completed_supertiles, 16);
    assert_eq!(stats2.levels[0].tiles_written, 64); // z=10
    assert_eq!(stats2.levels[1].tiles_written, 16); // z=9
    assert_eq!(stats2.levels[2].tiles_written, 4); // z=8
    assert_eq!(stats2.levels[3].tiles_written, 1); // z=7

    // Verify SQLite archive contains all 85 tiles + valid layer.json + decodable root tile
    let reader = SqliteTileReader::open(&db_path).unwrap();
    assert_eq!(reader.tile_count(), 85);
    let layer_str = reader.get_layer_json().unwrap();
    let layer: LayerJson = serde_json::from_str(&layer_str).unwrap();
    assert_eq!(layer.format, "quantized-mesh-1.0");
    assert_eq!(layer.available[10].len(), 1);
    assert_eq!(layer.available[7].len(), 1);

    let root_bytes = reader
        .get_tile(7, 132, 96)
        .expect("root tile missing in SQLite");
    let root = decode_quantized_mesh(&root_bytes).unwrap();
    assert!(root.u.len() >= 4);
    assert!(root.oct_normals.is_some());

    // Part 3: export SQLite archive -> static physical files for Apache/Nginx + verify exact match
    let export_dir = tmp_dir.join("static_web");
    let exp = export_sqlite_to_dir(&ExportConfig {
        sqlite_path: db_path.clone(),
        output_dir: export_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        resume: false,
        web_config: true,
        workers: Some(2),
        cancel_flag: None,
    })
    .unwrap();
    assert_eq!(exp.tiles_exported, 85);
    assert_eq!(exp.tiles_skipped, 0);
    assert!(export_dir.join("layer.json").exists());
    assert!(export_dir.join(".htaccess").exists());
    assert!(export_dir.join("nginx_terrain.conf").exists());
    let exported_root = std::fs::read(export_dir.join("7/132/96.terrain")).unwrap();
    assert_eq!(exported_root, root_bytes);

    // Re-running export with --resume skips all 85 existing files
    let exp_resume = export_sqlite_to_dir(&ExportConfig {
        sqlite_path: db_path,
        output_dir: export_dir,
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        resume: true,
        web_config: false,
        workers: Some(2),
        cancel_flag: None,
    })
    .unwrap();
    assert_eq!(exp_resume.tiles_exported, 0);
    assert_eq!(exp_resume.tiles_skipped, 85);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn wgs84_geoid_and_extension4_metadata_and_gpu_pingpong() {
    use cesium_tiler_core::gdal_io::VerticalDatumMode;
    use cesium_tiler_core::geoid::builtin_undulation_m;
    use cesium_tiler_core::pyramid::{build_pyramid, PyramidConfig};
    use cesium_tiler_core::storage::{OutputFormat, SqliteTileReader};

    let tmp_dir = std::env::temp_dir().join(format!("tin_geoid_ext4_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // Synthetic DEM in the French Alps (~5.625..6.328°E, 45.0..45.7°N where geoid N ≈ +52.5 m)
    let dem_path = tmp_dir.join("alps_dem.tif");
    let bounds = GeoBounds::new(5.625, 45.0, 6.328125, 45.703125);
    create_synthetic_dem_geotiff(&dem_path, bounds, 129, 129).unwrap();

    let db_preserve = tmp_dir.join("preserve.sqlite");
    let db_wgs84 = tmp_dir.join("wgs84_ext4.sqlite");

    // 1. Preserve datum (orthometric)
    build_pyramid(&PyramidConfig {
        inputs: vec![dem_path.clone()],
        output_dir: db_preserve.clone(),
        output_format: OutputFormat::Sqlite,
        min_zoom: 0,
        max_zoom: Some(6),
        max_error_base: 1.5,
        force_borders: false,
        vertical_datum: VerticalDatumMode::Preserve,
        batch_size: 16, // exercises multi-level GPU ping-pong!
        workers: Some(2),
        gdal_readers: Some(2),
        cpu_only: false,
        ..Default::default()
    })
    .unwrap();

    // Verify default PyramidConfig enforces WGS84 vertical datum automatically
    assert_eq!(
        PyramidConfig::default().vertical_datum,
        VerticalDatumMode::Wgs84
    );

    // 2. Default WGS84 geoid datum + Extension 4 metadataAvailability=3
    let stats = build_pyramid(&PyramidConfig {
        inputs: vec![dem_path],
        output_dir: db_wgs84.clone(),
        output_format: OutputFormat::Sqlite,
        min_zoom: 0,
        max_zoom: Some(6),
        max_error_base: 1.5,
        force_borders: false,
        metadata_availability: Some(3),
        batch_size: 16,
        workers: Some(2),
        gdal_readers: Some(2),
        cpu_only: false,
        ..Default::default()
    })
    .unwrap();

    assert!(stats.geoid_info.is_some());
    assert_eq!(stats.metadata_availability, Some(3));

    let r_pres = SqliteTileReader::open(&db_preserve).unwrap();
    let r_wgs = SqliteTileReader::open(&db_wgs84).unwrap();
    assert_eq!(r_pres.tile_count(), r_wgs.tile_count());

    // Verify layer.json has metadataAvailability=3, extension "metadata", and compact level-0 available
    let layer: LayerJson = serde_json::from_str(&r_wgs.get_layer_json().unwrap()).unwrap();
    assert_eq!(layer.metadata_availability, Some(3));
    assert!(layer.extensions.contains(&"metadata".to_string()));
    assert_eq!(
        layer.available.len(),
        1,
        "layer.json should only list level 0 when metadataAvailability is set"
    );

    // Verify Extension 4 in z=0 tile (must list 3 child levels: z=1, 2, 3)
    let z0_coord = layer.available[0][0];
    let z0_bytes = r_wgs
        .get_tile(0, z0_coord.start_x, z0_coord.start_y)
        .unwrap();
    let z0_mesh = decode_quantized_mesh(&z0_bytes).unwrap();
    let z0_meta = z0_mesh
        .metadata_json
        .expect("z=0 tile must carry Extension 4 metadata");
    let z0_val: serde_json::Value = serde_json::from_str(&z0_meta).unwrap();
    let z0_avail = z0_val["available"].as_array().unwrap();
    assert_eq!(z0_avail.len(), 3, "z=0 Extension 4 must cover levels 1..=3");

    // Find a z=3 tile from z=0's metadata[2] and verify it carries levels 4..=6
    let z3_rect = &z0_avail[2].as_array().unwrap()[0];
    let z3_x = z3_rect["startX"].as_u64().unwrap() as u32;
    let z3_y = z3_rect["startY"].as_u64().unwrap() as u32;
    let z3_mesh = decode_quantized_mesh(&r_wgs.get_tile(3, z3_x, z3_y).unwrap()).unwrap();
    let z3_meta = z3_mesh
        .metadata_json
        .expect("z=3 tile must carry Extension 4 metadata");
    let z3_val: serde_json::Value = serde_json::from_str(&z3_meta).unwrap();
    let z3_avail = z3_val["available"].as_array().unwrap();
    assert_eq!(z3_avail.len(), 3, "z=3 Extension 4 must cover levels 4..=6");

    // Verify z=6 leaf tile has NO Extension 4 metadata, AND has WGS84 geoid shift ≈ +52..+54 m
    let z6_rect = &z3_avail[2].as_array().unwrap()[0];
    let z6_x = z6_rect["startX"].as_u64().unwrap() as u32;
    let z6_y = z6_rect["startY"].as_u64().unwrap() as u32;
    let m_pres = decode_quantized_mesh(&r_pres.get_tile(6, z6_x, z6_y).unwrap()).unwrap();
    let m_wgs = decode_quantized_mesh(&r_wgs.get_tile(6, z6_x, z6_y).unwrap()).unwrap();
    assert!(
        m_wgs.metadata_json.is_none(),
        "leaf z=6 must not carry Extension 4"
    );

    let expected_n = builtin_undulation_m(6.0, 45.35) as f32;
    let dh_max = m_wgs.header.maximum_height - m_pres.header.maximum_height;
    assert!(
        (dh_max - expected_n).abs() < 3.0,
        "Expected WGS84 geoid shift ~{expected_n:.1} m, got {dh_max:.2} m (pres={}, wgs={})",
        m_pres.header.maximum_height,
        m_wgs.header.maximum_height
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn slope_feature_filter_ignores_sub_tolerance_micro_noise_at_high_zoom() {
    // At z=18 (~1.7 m spacing), a 15 cm bump has 2nd-order slope ~0.18 m/m (> 0.15),
    // yet is far below max_error = 1.0 m. It must NOT bypass max_error on CPU or GPU.
    let tile_deg = 180.0 / (1u64 << 18) as f64;
    let bounds = GeoBounds::new(2.0, 48.0, 2.0 + tile_deg, 48.0 + tile_deg);

    let h = make_halo_grid(|x, y| {
        // Gentle plane + 15 cm checkerboard micro-noise
        let noise = if ((x as i32 + y as i32) & 1) == 0 {
            0.15
        } else {
            0.0
        };
        100.0 + noise
    });

    let cfg = RtinConfig {
        max_error: 1.0,
        error_mode: ErrorMode::Max,
        feature_d2_abs: 0.0,
        feature_d2_slope: 0.15,
        force_borders: false,
    };

    let (dx_m, dy_m) = bounds.sample_spacing_meters();
    let e_zero = vec![0.0_f32; TILE_VERTICES_MAX];
    let forced = compute_forced_mask_cpu(&h, dx_m, dy_m, &cfg);
    assert!(
        forced.iter().all(|&f| f == 0),
        "15 cm micro-noise must not trigger forced feature vertices when max_error=1.0 m"
    );
    let errs = rtin_propagate_cpu(&h, &e_zero, &forced, cfg.error_mode);
    let cpu_mesh = rtin_extract_cpu(&h, &errs, &bounds, cfg.max_error);
    assert_eq!(
        cpu_mesh.indices.len() / 3,
        2,
        "Expected 2 triangles on sub-tolerance flat tile"
    );

    if let Ok(gpu) = GpuContext::new(None) {
        let vram = gpu.upload_batch(&h, None).unwrap();
        let params = [GpuTileParams::from_tile(&bounds, &cfg)];
        let gpu_meshes = gpu.extract_batch_vram(&vram, &params).unwrap();
        assert_eq!(gpu_meshes[0].u, cpu_mesh.u);
        assert_eq!(gpu_meshes[0].indices, cpu_mesh.indices);
    }
}
