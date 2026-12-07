//! Synthetic `.osm.pbf` unit tests covering `DenseNodes`, `Way`, batched streaming, and
//! `Relation` multipolygons with outer + inner rings.

use crate::*;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::fs::File;
use std::io::Write;

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        } else {
            out.push(b | 0x80);
        }
    }
}

fn pb_key(out: &mut Vec<u8>, fld: u32, wt: u8) {
    pb_varint(out, ((fld as u64) << 3) | (wt as u64));
}

fn pb_bytes(out: &mut Vec<u8>, fld: u32, data: &[u8]) {
    pb_key(out, fld, 2);
    pb_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn zig(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[test]
fn reads_synthetic_osm_pbf_nodes_and_ways_with_tag_filtering() {
    // String table: 0="", 1="building", 2="yes", 3="name", 4="Mairie", 5="amenity", 6="townhall"
    let strs = [
        "", "building", "yes", "name", "Mairie", "amenity", "townhall",
    ];
    let mut st_buf = Vec::new();
    for s in strs {
        pb_bytes(&mut st_buf, 1, s.as_bytes());
    }

    // DenseNodes: id 10 (POI), id 11..14 (square building corners)
    let ids = [10i64, 1, 1, 1, 1];
    let lats = [488_500_000i64, 0, 10_000, 0, -10_000];
    let lons = [23_500_000i64, 10_000, 0, -10_000, 0];
    let kvs = [3i32, 4, 5, 6, 0, 0, 0, 0, 0];
    let mut d_ids = Vec::new();
    let mut d_lats = Vec::new();
    let mut d_lons = Vec::new();
    let mut d_kvs = Vec::new();
    for v in ids {
        pb_varint(&mut d_ids, zig(v));
    }
    for v in lats {
        pb_varint(&mut d_lats, zig(v));
    }
    for v in lons {
        pb_varint(&mut d_lons, zig(v));
    }
    for v in kvs {
        pb_varint(&mut d_kvs, v as u64);
    }
    let mut dense_buf = Vec::new();
    pb_bytes(&mut dense_buf, 1, &d_ids);
    pb_bytes(&mut dense_buf, 8, &d_lats);
    pb_bytes(&mut dense_buf, 9, &d_lons);
    pb_bytes(&mut dense_buf, 10, &d_kvs);

    // Way 100: closed building [11, 12, 13, 14, 11]
    let mut w_keys = Vec::new();
    let mut w_vals = Vec::new();
    let mut w_refs = Vec::new();
    pb_varint(&mut w_keys, 1);
    pb_varint(&mut w_vals, 2);
    for d in [11i64, 1, 1, 1, -3] {
        pb_varint(&mut w_refs, zig(d));
    }
    let mut way_buf = Vec::new();
    pb_key(&mut way_buf, 1, 0);
    pb_varint(&mut way_buf, 100);
    pb_bytes(&mut way_buf, 2, &w_keys);
    pb_bytes(&mut way_buf, 3, &w_vals);
    pb_bytes(&mut way_buf, 8, &w_refs);

    let mut grp_buf = Vec::new();
    pb_bytes(&mut grp_buf, 2, &dense_buf);
    pb_bytes(&mut grp_buf, 3, &way_buf);

    let mut prim_buf = Vec::new();
    pb_bytes(&mut prim_buf, 1, &st_buf);
    pb_bytes(&mut prim_buf, 2, &grp_buf);

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&prim_buf).unwrap();
    let z_data = enc.finish().unwrap();

    let mut blob_buf = Vec::new();
    pb_key(&mut blob_buf, 2, 0);
    pb_varint(&mut blob_buf, prim_buf.len() as u64);
    pb_bytes(&mut blob_buf, 3, &z_data);

    let mut hdr_buf = Vec::new();
    pb_bytes(&mut hdr_buf, 1, b"OSMData");
    pb_key(&mut hdr_buf, 3, 0);
    pb_varint(&mut hdr_buf, blob_buf.len() as u64);

    let p = std::env::temp_dir().join(format!("test_osm_{}.osm.pbf", std::process::id()));
    {
        let mut f = File::create(&p).unwrap();
        f.write_all(&(hdr_buf.len() as u32).to_be_bytes()).unwrap();
        f.write_all(&hdr_buf).unwrap();
        f.write_all(&blob_buf).unwrap();
    }

    // 1. Building filter -> only the polygon way
    let bldgs = read_osm_pbf(&p, &OsmTagFilter::buildings_3d(), None).unwrap();
    assert_eq!(bldgs.len(), 1);
    assert!(matches!(bldgs[0].geom, OsmGeom::Polygon(ref ring) if ring.len() == 5));
    assert_eq!(bldgs[0].attrs, vec![("building".into(), "yes".into())]);

    // 2. POI filter -> only the named townhall node
    let pois = read_osm_pbf(&p, &OsmTagFilter::geocoder_poi(), None).unwrap();
    assert_eq!(pois.len(), 1);
    assert!(matches!(pois[0].geom, OsmGeom::Point(_)));
    assert!(pois[0]
        .attrs
        .iter()
        .any(|(k, v)| k == "name" && v == "Mairie"));

    // 3. Batched streaming with batch_size = 1 -> emits each feature in its own batch
    let mut batches = Vec::new();
    read_osm_pbf_batched(&p, &OsmTagFilter::default(), None, 1, |b| {
        batches.push(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(batches.len(), 2);
    assert!(batches.iter().all(|b| b.len() == 1));

    let _ = std::fs::remove_file(&p);
}

#[test]
fn reads_multipolygon_relation_with_outer_and_inner_rings() {
    // StringTable: 0="", 1="type", 2="multipolygon", 3="building", 4="yes", 5="outer", 6="inner"
    let strs = [
        "",
        "type",
        "multipolygon",
        "building",
        "yes",
        "outer",
        "inner",
    ];
    let mut st_buf = Vec::new();
    for s in strs {
        pb_bytes(&mut st_buf, 1, s.as_bytes());
    }

    // DenseNodes:
    // 1..4: outer square (0,0)-(0.01,0.01)
    // 5..8: inner hole (0.002,0.002)-(0.008,0.008)
    let ids = [1i64, 1, 1, 1, 1, 1, 1, 1];
    let lats = [0i64, 0, 100_000, 0, -80_000, 0, 60_000, 0];
    let lons = [0i64, 100_000, 0, -100_000, 20_000, 60_000, 0, -60_000];
    let mut d_ids = Vec::new();
    let mut d_lats = Vec::new();
    let mut d_lons = Vec::new();
    for v in ids {
        pb_varint(&mut d_ids, zig(v));
    }
    for v in lats {
        pb_varint(&mut d_lats, zig(v));
    }
    for v in lons {
        pb_varint(&mut d_lons, zig(v));
    }
    let mut dense_buf = Vec::new();
    pb_bytes(&mut dense_buf, 1, &d_ids);
    pb_bytes(&mut dense_buf, 8, &d_lats);
    pb_bytes(&mut dense_buf, 9, &d_lons);

    let make_way = |id: u64, deltas: [i64; 5]| -> Vec<u8> {
        let mut w_refs = Vec::new();
        for d in deltas {
            pb_varint(&mut w_refs, zig(d));
        }
        let mut w = Vec::new();
        pb_key(&mut w, 1, 0);
        pb_varint(&mut w, id);
        pb_bytes(&mut w, 8, &w_refs);
        w
    };
    let way200 = make_way(200, [1, 1, 1, 1, -3]);
    let way201 = make_way(201, [5, 1, 1, 1, -3]);

    // Relation 300: type=multipolygon, building=yes, members: way 200 (outer), way 201 (inner)
    let mut r_keys = Vec::new();
    let mut r_vals = Vec::new();
    let mut r_roles = Vec::new();
    let mut r_memids = Vec::new();
    let mut r_types = Vec::new();
    for k in [1u64, 3] {
        pb_varint(&mut r_keys, k);
    }
    for v in [2u64, 4] {
        pb_varint(&mut r_vals, v);
    }
    for r in [5u64, 6] {
        pb_varint(&mut r_roles, r);
    }
    for m in [200i64, 1] {
        pb_varint(&mut r_memids, zig(m));
    }
    for t in [1u64, 1] {
        pb_varint(&mut r_types, t);
    }
    let mut rel_buf = Vec::new();
    pb_key(&mut rel_buf, 1, 0);
    pb_varint(&mut rel_buf, 300);
    pb_bytes(&mut rel_buf, 2, &r_keys);
    pb_bytes(&mut rel_buf, 3, &r_vals);
    pb_bytes(&mut rel_buf, 8, &r_roles);
    pb_bytes(&mut rel_buf, 9, &r_memids);
    pb_bytes(&mut rel_buf, 10, &r_types);

    let mut grp_buf = Vec::new();
    pb_bytes(&mut grp_buf, 2, &dense_buf);
    pb_bytes(&mut grp_buf, 3, &way200);
    pb_bytes(&mut grp_buf, 3, &way201);
    pb_bytes(&mut grp_buf, 4, &rel_buf);

    let mut prim_buf = Vec::new();
    pb_bytes(&mut prim_buf, 1, &st_buf);
    pb_bytes(&mut prim_buf, 2, &grp_buf);

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&prim_buf).unwrap();
    let z_data = enc.finish().unwrap();

    let mut blob_buf = Vec::new();
    pb_key(&mut blob_buf, 2, 0);
    pb_varint(&mut blob_buf, prim_buf.len() as u64);
    pb_bytes(&mut blob_buf, 3, &z_data);

    let mut hdr_buf = Vec::new();
    pb_bytes(&mut hdr_buf, 1, b"OSMData");
    pb_key(&mut hdr_buf, 3, 0);
    pb_varint(&mut hdr_buf, blob_buf.len() as u64);

    let p = std::env::temp_dir().join(format!("test_osm_mp_{}.osm.pbf", std::process::id()));
    {
        let mut f = File::create(&p).unwrap();
        f.write_all(&(hdr_buf.len() as u32).to_be_bytes()).unwrap();
        f.write_all(&hdr_buf).unwrap();
        f.write_all(&blob_buf).unwrap();
    }

    let bldgs = read_osm_pbf(&p, &OsmTagFilter::buildings_3d(), None).unwrap();
    assert_eq!(bldgs.len(), 1);
    assert_eq!(bldgs[0].id, 300);
    match &bldgs[0].geom {
        OsmGeom::MultiPolygon(polys) => {
            assert_eq!(polys.len(), 1);
            assert_eq!(polys[0].len(), 2); // 1 outer + 1 inner
        }
        other => panic!("Expected MultiPolygon, got {other:?}"),
    }

    let _ = std::fs::remove_file(&p);
}
