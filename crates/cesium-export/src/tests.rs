//! Unit tests for `cesium-export` covering Terrain, Imagery, and Geocoder (PostGIS +
//! MySQL/MariaDB) static exports.

use crate::*;
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::{params, Connection};
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[test]
fn standalone_export_unpacks_terrain_sqlite_and_web_configs() {
    let tmp = std::env::temp_dir().join("tin_export_standalone_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("sample.sqlite");
    let out_dir = tmp.join("www");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata VALUES ('layer.json', '{\"format\":\"quantized-mesh-1.0\"}')",
        [],
    )
    .unwrap();

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(b"synthetic-terrain-payload").unwrap();
    let gz = enc.finish().unwrap();
    conn.execute(
        "INSERT INTO tiles VALUES (10, 512, 384, ?1)",
        params![gz.as_slice()],
    )
    .unwrap();
    drop(conn);

    let cli = Cli {
        input: db_path,
        output: out_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: true,
        web_config: true,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: false,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);
    assert!(out_dir.join("layer.json").exists());
    assert!(out_dir.join(".htaccess").exists());
    assert!(out_dir.join("nginx_terrain.conf").exists());
    assert!(out_dir.join("Caddyfile").exists());
    assert_eq!(
        std::fs::read(out_dir.join("10/512/384.terrain")).unwrap(),
        b"synthetic-terrain-payload"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_export_unpacks_imagery_mbtiles_and_web_configs() {
    let tmp = std::env::temp_dir().join("tin_export_imagery_standalone_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("ortho.mbtiles");
    let out_dir = tmp.join("www_imagery");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
    )
    .unwrap();
    conn.execute("INSERT INTO metadata VALUES ('format', 'webp')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO metadata VALUES ('projection', 'EPSG:3857')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata VALUES ('bounds', '2.0,48.5,2.6,49.0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tiles VALUES (12, 2075, 2689, ?1)",
        params![b"RIFF\x00\x00\x00\x00WEBP".as_slice()],
    )
    .unwrap();
    drop(conn);

    let cli = Cli {
        input: db_path,
        output: out_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: true,
        web_config: true,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: false,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);
    assert!(out_dir.join("tilemapresource.xml").exists());
    assert!(out_dir.join(".htaccess").exists());
    assert!(out_dir.join("nginx_imagery.conf").exists());
    assert_eq!(
        std::fs::read(out_dir.join("12/2075/2689.webp")).unwrap(),
        b"RIFF\x00\x00\x00\x00WEBP"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_export_geocoder_keeps_sqlite_and_writes_postgis_sql() {
    let tmp = std::env::temp_dir().join("tin_export_geocoder_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("addresses.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE addresses (
             id INTEGER PRIMARY KEY, label TEXT NOT NULL, housenumber TEXT NOT NULL,
             street TEXT NOT NULL, postcode TEXT NOT NULL, city TEXT NOT NULL,
             lon REAL NOT NULL, lat REAL NOT NULL
         );",
    )
    .unwrap();
    for (k, v) in [
        ("format", "cesium-geocoder"),
        ("version", "1"),
        ("count", "2"),
        ("bounds", "2.0,48.5,2.6,49.0"),
        ("sources", "test-source"),
        ("created", "2026-01-01"),
    ] {
        conn.execute("INSERT INTO metadata VALUES (?1, ?2)", params![k, v])
            .unwrap();
    }
    conn.execute(
        "INSERT INTO addresses VALUES (1, ?1, '12', 'Rue A', '75001', 'Paris', 2.2, 48.6)",
        params!["Rue \\ Test"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO addresses VALUES (2, 'Avenue B', '', 'Avenue B', '69001', 'Lyon', 3.0, 45.7)",
        [],
    )
    .unwrap();
    drop(conn);

    let out_dir = tmp.join("www_geocoder");
    let sql_path = tmp.join("addresses_postgis.sql");
    let mysql_path = tmp.join("addresses_mysql.sql");
    let source_db = db_path.clone();
    let cli = Cli {
        input: db_path,
        output: out_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: true,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: Some(sql_path.clone()),
        to_mysql: Some(mysql_path.clone()),
        no_db_copy: false,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 0);
    assert!(stats.geocoder_db);
    assert!(stats.postgis_sql);
    assert!(stats.mysql_sql);

    let manifest = std::fs::read_to_string(out_dir.join("geocoder.json")).unwrap();
    assert!(manifest.contains("\"type\":\"geocoder\""));
    assert!(manifest.contains("\"count\":2"));
    assert!(manifest.contains("\"sources\":\"test-source\""));
    assert_eq!(
        std::fs::read(out_dir.join("addresses.sqlite")).unwrap(),
        std::fs::read(&source_db).unwrap()
    );
    assert!(out_dir.join(".htaccess").exists());
    assert!(out_dir.join("nginx_geocoder.conf").exists());

    let sql = std::fs::read_to_string(&sql_path).unwrap();
    assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS postgis"));
    assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS pg_trgm"));
    assert!(sql.contains("geometry(Point, 4326)"));
    assert!(sql.contains("USING gist (geom)"));
    assert!(sql.contains("to_tsvector('french'::regconfig"));
    assert!(sql.contains("USING gin (label gin_trgm_ops)"));

    let mysql = std::fs::read_to_string(&mysql_path).unwrap();
    assert!(mysql.contains("CREATE TABLE IF NOT EXISTS addresses"));
    assert!(mysql.contains("SPATIAL INDEX addresses_geom_spx"));
    assert!(mysql.contains("FULLTEXT INDEX addresses_label_ftx"));
    assert!(mysql.contains("ST_GeomFromText('POINT("));
    assert!(sql.contains("SRID=4326;POINT(2.2 48.6)"));
    assert!(sql.contains("Rue \\\\ Test"));
    assert!(sql.contains("\\.\n"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_export_writes_tar_archive() {
    let tmp = std::env::temp_dir().join("tin_export_tar_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("sample.sqlite");
    let tar_path = tmp.join("sample_terrain.tar");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata VALUES ('layer.json', '{\"format\":\"quantized-mesh-1.0\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tiles VALUES (10, 512, 384, ?1)",
        params![b"raw-terrain-bytes".as_slice()],
    )
    .unwrap();
    drop(conn);

    let cli = Cli {
        input: db_path,
        output: tar_path.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: true,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: false,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);
    let bytes = std::fs::read(&tar_path).unwrap();
    assert!(bytes.len() >= 2048);
    assert_eq!(&bytes[0..10], b"layer.json");
    assert_eq!(&bytes[257..262], b"ustar");
    assert!(bytes
        .windows(b"10/512/384.terrain".len())
        .any(|w| w == b"10/512/384.terrain"));
    assert!(bytes
        .windows(b"raw-terrain-bytes".len())
        .any(|w| w == b"raw-terrain-bytes"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_export_writes_pyramid_mysql_sql_dump() {
    let tmp = std::env::temp_dir().join("tin_export_pyramid_mysql_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("ortho.mbtiles");
    let sql_path = tmp.join("ortho_mariadb.sql");
    let out_dir = tmp.join("unused_out");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE tiles (zoom_level INT, tile_column INT, tile_row INT, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row)) WITHOUT ROWID;",
    )
    .unwrap();
    conn.execute("INSERT INTO metadata VALUES ('format', 'webp')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO tiles VALUES (12, 2075, 2689, ?1)",
        params![b"RIFF\x00\x00\x00\x00WEBP".as_slice()],
    )
    .unwrap();
    drop(conn);

    let cli = Cli {
        input: db_path,
        output: out_dir,
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: Some(sql_path.clone()),
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);
    assert!(stats.mysql_sql);
    let sql = std::fs::read_to_string(&sql_path).unwrap();
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS metadata"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS tiles"));
    assert!(sql.contains("tilemapresource.xml"));
    assert!(sql.contains("(12,2075,2689,X'524946460000000057454250')"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_tar_export_writes_pyramid_mysql_sql_dump() {
    let tmp = std::env::temp_dir().join("tin_export_tar_mysql_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tar_path = tmp.join("sample_3dtiles.tar");
    let sql_path = tmp.join("sample_3dtiles.sql");
    {
        let mut tw = crate::archive::TarWriter::create(&tar_path).unwrap();
        tw.write_file("tileset.json", br#"{"asset":{"version":"1.1"}}"#)
            .unwrap();
        tw.write_file("sub/10_0_0.json", br#"{"root":{}}"#).unwrap();
        tw.write_file("10/512/384.glb", b"glTF-payload").unwrap();
        tw.finish().unwrap();
    }

    let cli = Cli {
        input: tar_path,
        output: tmp.join("unused_out"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: Some(sql_path.clone()),
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);
    assert!(stats.mysql_sql);
    let sql = std::fs::read_to_string(&sql_path).unwrap();
    assert!(sql.contains("REPLACE INTO metadata (name, value) VALUES ('tileset.json'"));
    assert!(sql.contains("REPLACE INTO subtilesets (uri, data) VALUES ('sub/10_0_0.json'"));
    assert!(sql.contains("(10,512,384,X'676c54462d7061796c6f6164')"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pmtiles_hilbert_z2_bijection() {
    let mut ids = Vec::new();
    for x in 0..4 {
        for y in 0..4 {
            ids.push(crate::pmtiles::zxy_to_tile_id(2, x, y));
        }
    }
    ids.sort_unstable();
    let expected: Vec<u64> = (5..=20).collect();
    assert_eq!(ids, expected);
}

/// Regression (2026-12-11, `c8cdfdb`): `saturating_sub` in the Hilbert flip collapsed
/// every geodetic tile with `x >= 2^z` onto a constant decoded `x` (1023 at z16,
/// 2047 at z17, 4095 at z18). The expected ids below are the masked-convention values
/// (`x & (2^z - 1)`) verified against the official `pmtiles` CLI: a tile stored at
/// masked `16/854/50556` is retrieved by the official reader at the announced
/// geodetic coordinate `16/66390/50556`.
#[test]
fn pmtiles_hilbert_geodetic_overrange_vectors() {
    // (z, x, y, expected tile_id) — Paris D075 coordinates, x >= 2^z.
    let cases: &[(u8, u32, u32, u64)] = &[
        (16, 66390, 50556, 2_777_277_473),
        (16, 66321, 50524, 2_777_280_078),
        (16, 66460, 50589, 2_777_251_166),
        (17, 132642, 101049, 11_109_120_316),
        (18, 265284, 202099, 44_436_481_268),
        (18, 265839, 202356, 44_436_019_386),
    ];
    for &(z, x, y, expected) in cases {
        assert_eq!(
            crate::pmtiles::zxy_to_tile_id(z, x, y),
            expected,
            "geodetic vector z{z} x{x} y{y}"
        );
        // Announced geodetic coordinate and masked counterpart share the official id.
        let n = 1u32 << z;
        assert_eq!(
            crate::pmtiles::zxy_to_tile_id(z, x & (n - 1), y & (n - 1)),
            expected,
            "masked counterpart z{z} x{x} y{y}"
        );
    }
}

/// No-collapse regression: neighbouring geodetic tiles around Paris must yield
/// distinct ids (the 11/12 bug mapped all of them onto a single id per zoom).
#[test]
fn pmtiles_hilbert_geodetic_patch_no_collapse() {
    for &(z, x0, y) in &[
        (16u8, 65536u32, 50556u32),
        (17, 131072, 101049),
        (18, 262144, 202099),
    ] {
        let ids: Vec<u64> = (0..8)
            .map(|i| crate::pmtiles::zxy_to_tile_id(z, x0 + i, y))
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 8, "z{z} patch collapsed: {ids:?}");
    }
    // In-range behaviour unchanged.
    assert_eq!(crate::pmtiles::zxy_to_tile_id(0, 0, 0), 0);
    assert_eq!(crate::pmtiles::zxy_to_tile_id(2, 3, 3), 15);
    assert_eq!(
        crate::pmtiles::zxy_to_tile_id(16, 1023, 50556),
        2_777_300_996
    );
}

#[test]
fn standalone_tar_export_sharded_mysql_and_shards_json() {
    let tmp = std::env::temp_dir().join("tin_export_sharded_mysql_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tar_path = tmp.join("terrain.tar");
    let sql_base = tmp.join("cesium_terrain_rgealti.sql");
    {
        let mut tw = crate::archive::TarWriter::create(&tar_path).unwrap();
        tw.write_file("layer.json", br#"{"format":"quantized-mesh-1.0"}"#)
            .unwrap();
        tw.write_file("10/512/384.terrain", b"even-x").unwrap();
        tw.write_file("10/513/384.terrain", b"odd-x").unwrap();
        tw.finish().unwrap();
    }

    let cli = Cli {
        input: tar_path,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: Some(sql_base),
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: Some(2),
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 2);

    let p0 = std::fs::read_to_string(tmp.join("cesium_terrain_rgealti_p0.sql")).unwrap();
    let p1 = std::fs::read_to_string(tmp.join("cesium_terrain_rgealti_p1.sql")).unwrap();
    assert!(p0.contains("layer.json"));
    assert!(p0.contains("(10,512,384,"));
    assert!(!p0.contains("(10,513,384,"));
    assert!(p1.contains("(10,513,384,"));
    assert!(!p1.contains("(10,512,384,"));

    let manifest = std::fs::read_to_string(tmp.join("cesium_terrain_rgealti.shards.json")).unwrap();
    assert!(manifest.contains("\"strategy\": \"tile_column_modulo\""));
    assert!(manifest.contains("\"shard_count\": 2"));
    assert!(manifest.contains("\"database\": \"cesium_terrain_rgealti_p0\""));
    assert!(manifest.contains("\"database\": \"cesium_terrain_rgealti_p1\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_tar_export_sharded_pmtiles_v3() {
    let tmp = std::env::temp_dir().join("tin_export_sharded_pmtiles_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tar_path = tmp.join("terrain.tar");
    let pm_base = tmp.join("rgealti.pmtiles");
    {
        let mut tw = crate::archive::TarWriter::create(&tar_path).unwrap();
        tw.write_file("layer.json", br#"{"format":"quantized-mesh-1.0"}"#)
            .unwrap();
        tw.write_file("10/512/384.terrain", b"even-x-mesh").unwrap();
        tw.write_file("10/513/384.terrain", b"odd-x-mesh").unwrap();
        tw.finish().unwrap();
    }

    let cli = Cli {
        input: tar_path,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_base),
        shards: Some(2),
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 2);

    let p0 = std::fs::read(tmp.join("rgealti_p0.pmtiles")).unwrap();
    let p1 = std::fs::read(tmp.join("rgealti_p1.pmtiles")).unwrap();
    assert_eq!(&p0[0..8], b"PMTiles\x03");
    assert_eq!(&p1[0..8], b"PMTiles\x03");
    assert!(p0
        .windows(b"even-x-mesh".len())
        .any(|w| w == b"even-x-mesh"));
    assert!(p1.windows(b"odd-x-mesh".len()).any(|w| w == b"odd-x-mesh"));

    let manifest = std::fs::read_to_string(tmp.join("rgealti.shards.json")).unwrap();
    assert!(manifest.contains("\"format\": \"pmtiles_v3\""));
    assert!(manifest.contains("\"file\": \"rgealti_p0.pmtiles\""));
    assert!(manifest.contains("\"file\": \"rgealti_p1.pmtiles\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_sql_gz_export_sharded_pmtiles_v3() {
    let tmp = std::env::temp_dir().join("tin_export_sql_gz_pmtiles_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let sql_gz = tmp.join("cesium_terrain_rgealti.sql.gz");
    {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let f = std::fs::File::create(&sql_gz).unwrap();
        let mut gz = GzEncoder::new(f, Compression::fast());
        writeln!(
            gz,
            "REPLACE INTO metadata (name, value) VALUES ('layer.json','{{\"format\":\"quantized-mesh-1.0\"}}');"
        )
        .unwrap();
        writeln!(
            gz,
            "INSERT INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES"
        )
        .unwrap();
        writeln!(gz, "(10,512,384,X'6576656e2d7465727261696e'),").unwrap();
        writeln!(gz, "(10,513,384,X'6f64642d7465727261696e');").unwrap();
        gz.finish().unwrap();
    }

    let pm_base = tmp.join("rgealti.pmtiles");
    let cli = Cli {
        input: sql_gz,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_base),
        shards: Some(2),
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 2);

    let p0 = std::fs::read(tmp.join("rgealti_p0.pmtiles")).unwrap();
    let p1 = std::fs::read(tmp.join("rgealti_p1.pmtiles")).unwrap();
    assert_eq!(&p0[0..8], b"PMTiles\x03");
    assert_eq!(&p1[0..8], b"PMTiles\x03");
    assert!(p0
        .windows(b"even-terrain".len())
        .any(|w| w == b"even-terrain"));
    assert!(p1
        .windows(b"odd-terrain".len())
        .any(|w| w == b"odd-terrain"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_tar_export_3dtiles_pmtiles_writes_meta_sqlite() {
    let tmp = std::env::temp_dir().join("tin_export_3dtiles_meta_sqlite_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tar_path = tmp.join("batiments.tar");
    let pm_path = tmp.join("batiments.pmtiles");
    let big_sub = format!("{{\"root\":{{\"pad\":\"{}\"}}}}", "a".repeat(300_000));
    {
        let mut tw = crate::archive::TarWriter::create(&tar_path).unwrap();
        tw.write_file("tileset.json", br#"{"asset":{"version":"1.1"}}"#)
            .unwrap();
        tw.write_file("sub/10_0_0.json", big_sub.as_bytes())
            .unwrap();
        tw.write_file("10/512/384.glb", b"glTF-bin").unwrap();
        tw.finish().unwrap();
    }

    let cli = Cli {
        input: tar_path,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_path.clone()),
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);

    let meta_db = tmp.join("batiments_meta.sqlite");
    assert!(meta_db.exists());
    let conn = Connection::open(&meta_db).unwrap();
    let ts: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name='tileset.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ts.contains("1.1"));
    let sub_blob: Vec<u8> = conn
        .query_row(
            "SELECT data FROM subtilesets WHERE uri='sub/10_0_0.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(&sub_blob[0..2], &[0x1f, 0x8b]);

    let pm_bytes = std::fs::read(&pm_path).unwrap();
    let meta_len = u64::from_le_bytes(pm_bytes[32..40].try_into().unwrap());
    assert!(
        meta_len < 1024,
        "PMTiles metadata should stay tiny: {meta_len}"
    );

    let manifest = std::fs::read_to_string(tmp.join("batiments.shards.json")).unwrap();
    assert!(manifest.contains("\"meta_sqlite\": \"batiments_meta.sqlite\""));
    assert!(manifest.contains("\"file\": \"batiments.pmtiles\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_tar_export_max_shard_size_auto_splits() {
    let tmp = std::env::temp_dir().join("tin_export_max_shard_size_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tar_path = tmp.join("terrain.tar");
    let pm_base = tmp.join("rgealti.pmtiles");
    {
        let mut tw = crate::archive::TarWriter::create(&tar_path).unwrap();
        tw.write_file("layer.json", br#"{"format":"quantized-mesh-1.0"}"#)
            .unwrap();
        tw.write_file("10/512/384.terrain", b"even-x").unwrap();
        tw.write_file("10/513/384.terrain", b"odd-x").unwrap();
        tw.finish().unwrap();
    }
    // Tar file is >= 3072 bytes; setting max_shard_size=2K guarantees >= 2 shards.
    let cli = Cli {
        input: tar_path,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(2),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        no_db_copy: true,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_base),
        shards: None,
        max_shard_size: Some("2K".to_string()),
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 2);

    let manifest = std::fs::read_to_string(tmp.join("rgealti.shards.json")).unwrap();
    assert!(manifest.contains("\"shard_count\": 2"));
    assert!(tmp.join("rgealti_p0.pmtiles").exists());
    assert!(tmp.join("rgealti_p1.pmtiles").exists());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn export_3dtiles_pmtiles_unpack_meta_json_writes_plain_files_and_manifest_keys() {
    let tmp = std::env::temp_dir().join("cesium_export_unpack_meta_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("bati.sqlite");
    let pm_base = tmp.join("buildings_3dtiles.pmtiles");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE subtilesets (uri TEXT PRIMARY KEY, data BLOB NOT NULL);
         CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        rusqlite::params![
            "tileset.json",
            r#"{"asset":{"version":"1.1"},"root":{"content":{"uri":"sub/0.json"}}}"#
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES (?1, ?2)",
        rusqlite::params!["format", "glb"],
    )
    .unwrap();
    let gz_sub = {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(br#"{"asset":{"version":"1.1"},"root":{"geometricError":0}}"#)
            .unwrap();
        enc.finish().unwrap()
    };
    conn.execute(
        "INSERT INTO subtilesets (uri, data) VALUES (?1, ?2)",
        rusqlite::params!["sub/0.json", gz_sub],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (14, 8300, 5600, ?1)",
        rusqlite::params![b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00"],
    )
    .unwrap();
    drop(conn);

    let cli = Cli {
        input: db_path,
        output: tmp.join("unused"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(1),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        unpack_meta_json: true,
        keep_implicit: false,
        unpack_meta_only: false,
        no_db_copy: true,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_base),
        shards: Some(2),
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 1);

    let root_ts = std::fs::read(tmp.join("buildings_3dtiles_meta/tileset.json")).unwrap();
    assert!(root_ts.starts_with(b"{"));
    let sub_ts = std::fs::read(tmp.join("buildings_3dtiles_meta/sub/0.json")).unwrap();
    assert!(sub_ts.starts_with(b"{"));
    assert!(tmp.join("buildings_3dtiles_meta.sqlite").exists());

    let manifest = std::fs::read_to_string(tmp.join("buildings_3dtiles.shards.json")).unwrap();
    assert!(manifest.contains("\"meta_sqlite\": \"buildings_3dtiles_meta.sqlite\""));
    assert!(manifest.contains("\"meta_dir\": \"buildings_3dtiles_meta\""));
    assert!(manifest.contains("\"tileset_json\": \"buildings_3dtiles_meta/tileset.json\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn standalone_export_unpacks_build_mesh_octree_sqlite() {
    let tmp = std::env::temp_dir().join(format!("ce_mesh_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let db_path = tmp.join("mesh.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE mesh_tiles (key TEXT PRIMARY KEY, data BLOB NOT NULL);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata (name, value) VALUES ('tileset.json', ?1)",
        rusqlite::params![r#"{"asset":{"version":"1.1"},"root":{"geometricError":1.0,"content":{"uri":"root.glb"}}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO mesh_tiles (key, data) VALUES (?1, ?2)",
        rusqlite::params!["root.glb", b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO mesh_tiles (key, data) VALUES (?1, ?2)",
        rusqlite::params!["root/0.glb", b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00"],
    )
    .unwrap();
    drop(conn);

    let out_dir = tmp.join("out");
    let cli = Cli {
        input: db_path,
        output: out_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(1),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        no_db_copy: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 2);
    assert!(out_dir.join("tileset.json").exists());
    assert!(out_dir.join("root.glb").exists());
    assert!(out_dir.join("root/0.glb").exists());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn static_http_response_sets_terrain_mime_gzip_and_cors() {
    let tmp = std::env::temp_dir().join("cesium_export_http_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("0.terrain"), [0x1f, 0x8b, 0x08, 0x00, 0x01]).unwrap();
    let resp = String::from_utf8_lossy(&crate::build_static_http_response(&tmp, "/0.terrain"))
        .into_owned();
    assert!(resp.contains("HTTP/1.1 200 OK"));
    assert!(resp.contains("Content-Type: application/vnd.quantized-mesh"));
    assert!(resp.contains("Content-Encoding: gzip"));
    assert!(resp.contains("Access-Control-Allow-Origin: *"));
    assert!(resp.contains("Authorization"));

    std::fs::write(tmp.join("0.subtree"), b"subt\x01\x00\x00\x00").unwrap();
    let sub_resp = String::from_utf8_lossy(&crate::build_static_http_response(&tmp, "/0.subtree"))
        .into_owned();
    assert!(sub_resp.contains("Content-Type: application/octet-stream"));
    assert!(sub_resp.contains("Authorization"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn export_3dtiles_pmtiles_packages_binary_subtree_and_normalizes_terrain_layer_json() {
    let tmp = std::env::temp_dir().join("cesium_export_lot2_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Implicit 3D Tiles 1.1 SQLite with binary .subtree
    let db_3d = tmp.join("implicit.sqlite");
    let conn = Connection::open(&db_3d).unwrap();
    conn.execute_batch(
        "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE subtilesets (uri TEXT PRIMARY KEY, data BLOB);
         CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
         INSERT INTO metadata VALUES ('tileset.json', '{\"asset\":{\"version\":\"1.1\"},\"root\":{\"implicitTiling\":{\"subdivisionScheme\":\"QUADTREE\",\"subtreeLevels\":2,\"availableLevels\":2,\"subtrees\":{\"uri\":\"subtrees/{level}/{x}/{y}.subtree\"}}}}');",
    )
    .unwrap();
    let subtree_bytes = b"subt\x01\x00\x00\x00\x00\x00\x00\x00";
    conn.execute(
        "INSERT INTO subtilesets VALUES (?1, ?2)",
        rusqlite::params!["subtrees/0/0/0.subtree", subtree_bytes.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO subtilesets VALUES (?1, ?2)",
        rusqlite::params![
            "sub/12_0_0.json",
            b"{\"root\":{\"boundingVolume\":{\"region\":[0.0399,0.8527,0.0400,0.8528,30.0,80.0]},\"content\":{\"uri\":\"14/0/0.glb\"}}}".as_slice()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tiles VALUES (0, 0, 0, ?1)",
        rusqlite::params![b"glTF\x02\x00\x00\x00".as_slice()],
    )
    .unwrap();
    drop(conn);

    let pm_3d = tmp.join("implicit.pmtiles");
    let cli_3d = Cli {
        input: db_3d,
        output: tmp.join("out_3d"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(1),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        unpack_meta_json: true,
        keep_implicit: true,
        unpack_meta_only: false,
        no_db_copy: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_3d.clone()),
        shards: None,
        max_shard_size: None,
    };
    export_archive(&cli_3d, &Arc::new(AtomicBool::new(false))).unwrap();
    assert!(pm_3d.exists());
    assert!(tmp.join("implicit_meta.sqlite").exists());
    assert_eq!(
        std::fs::read(tmp.join("implicit_meta/subtrees/0/0/0.subtree")).unwrap(),
        subtree_bytes
    );
    // Verify Lot 7 tile_bounds spatial index in _meta.sqlite
    let meta_conn = Connection::open(tmp.join("implicit_meta.sqlite")).unwrap();
    let (uri, min_h, max_h, kind): (String, f64, f64, String) = meta_conn
        .query_row(
            "SELECT uri, min_h, max_h, volume_kind FROM tile_bounds WHERE uri = '14/0/0.glb'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(uri, "14/0/0.glb");
    assert!((min_h - 30.0).abs() < 1e-6);
    assert!((max_h - 80.0).abs() < 1e-6);
    assert_eq!(kind, "region");
    drop(meta_conn);

    // 3. --unpack-meta-only extracts <stem>_meta.sqlite directly and updates <stem>.shards.json
    let meta_only_dir = tmp.join("batiments_meta_only");
    let shards_path = tmp.join("implicit.shards.json");
    std::fs::write(
        &shards_path,
        r#"{"version":1,"dataset":"implicit","shards":[{"index":0,"id":"implicit","file":"implicit.pmtiles","tiles":1}]}"#,
    )
    .unwrap();
    let cli_meta_only = Cli {
        input: tmp.join("implicit_meta.sqlite"),
        output: meta_only_dir.clone(),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(1),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        unpack_meta_json: false,
        unpack_meta_only: true,
        keep_implicit: false,
        no_db_copy: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: None,
        shards: None,
        max_shard_size: None,
    };
    let stats = export_archive(&cli_meta_only, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(stats.tiles_exported, 3);
    assert!(meta_only_dir.join("tileset.json").exists());
    assert!(meta_only_dir.join("sub/12_0_0.json").exists());
    assert_eq!(
        std::fs::read(meta_only_dir.join("subtrees/0/0/0.subtree")).unwrap(),
        subtree_bytes
    );
    let updated_shards = std::fs::read_to_string(&shards_path).unwrap();
    assert!(updated_shards.contains("\"meta_dir\":\"batiments_meta_only\""));
    assert!(updated_shards.contains("\"tileset_json\":\"batiments_meta_only/tileset.json\""));

    // 2. Terrain SQLite -> PMTiles normalizes layer.json
    let db_ter = tmp.join("terrain.sqlite");
    let tconn = Connection::open(&db_ter).unwrap();
    tconn
        .execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata VALUES ('layer.json', '{\"format\":\"quantized-mesh-1.0\"}');
             INSERT INTO tiles VALUES (0, 0, 0, X'01020304');
             INSERT INTO tiles VALUES (1, 2, 1, X'05060708');",
        )
        .unwrap();
    drop(tconn);

    let pm_ter = tmp.join("terrain.pmtiles");
    let cli_ter = Cli {
        input: db_ter,
        output: tmp.join("out_ter"),
        min_zoom: None,
        max_zoom: None,
        gunzip: false,
        web_config: false,
        workers: Some(1),
        resume: false,
        service: ImageryService::Tms,
        wmts_base_url: None,
        to_postgis: None,
        to_mysql: None,
        unpack_meta_json: false,
        keep_implicit: false,
        unpack_meta_only: false,
        no_db_copy: false,
        archive: None,
        serve: false,
        port: 8085,
        to_pmtiles: Some(pm_ter.clone()),
        shards: None,
        max_shard_size: None,
    };
    export_archive(&cli_ter, &Arc::new(AtomicBool::new(false))).unwrap();
    let pm_bytes = std::fs::read(&pm_ter).unwrap();
    let meta_off = u64::from_le_bytes(pm_bytes[24..32].try_into().unwrap()) as usize;
    let meta_len = u64::from_le_bytes(pm_bytes[32..40].try_into().unwrap()) as usize;
    let mut dec = flate2::read::GzDecoder::new(&pm_bytes[meta_off..meta_off + meta_len]);
    let mut pm_text = String::new();
    std::io::Read::read_to_string(&mut dec, &mut pm_text).unwrap();
    assert!(pm_text.contains("\\\"scheme\\\":\\\"tms\\\""));
    assert!(pm_text.contains("\\\"projection\\\":\\\"EPSG:4326\\\""));
    assert!(pm_text.contains("\\\"minzoom\\\":0"));
    assert!(pm_text.contains("\\\"maxzoom\\\":1"));
    assert!(pm_text.contains("\\\"bounds\\\":"));
    assert!(pm_text.contains("\\\"available\\\":"));

    let _ = std::fs::remove_dir_all(&tmp);
}
