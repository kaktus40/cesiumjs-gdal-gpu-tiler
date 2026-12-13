//! Generate a Paris-georeferenced Stanford bunny (`.e57`) point cloud.
//!
//! Reads the canonical `bunnyDouble.e57` sample (cry-inc/e57 testdata) and
//! re-projects it onto Paris (EPSG:4326) with a uniform scale so the bunny is
//! ~80 m tall, coloured by height (blue base -> red top).
//!
//! Usage: `cargo run --example gen_e57_bunny_paris -- <bunny.e57> <output.e57>`

use e57::{E57Reader, E57Writer, Record, RecordValue};
use std::env::args;
use std::path::Path;

fn main() {
    let mut it = args().skip(1);
    let src = it.next().expect("source bunny.e57 path required");
    let out = it.next().expect("output path required");

    let mut reader = E57Reader::from_file(Path::new(&src)).expect("open src");
    let pcs = reader.pointclouds().to_vec();

    // First pass: collect points + bounds.
    let mut pts: Vec<(f64, f64, f64)> = Vec::new();
    for pc in &pcs {
        let simple = reader.pointcloud_simple(pc).expect("simple");
        for p in simple {
            let p = p.expect("point");
            if let e57::CartesianCoordinate::Valid { x, y, z } = p.cartesian {
                pts.push((x, y, z));
            }
        }
    }
    let (mut xmin, mut ymin, mut zmin) = (f64::MAX, f64::MAX, f64::MAX);
    let (mut xmax, mut ymax, mut zmax) = (f64::MIN, f64::MIN, f64::MIN);
    for (x, y, z) in &pts {
        xmin = xmin.min(*x);
        ymin = ymin.min(*y);
        zmin = zmin.min(*z);
        xmax = xmax.max(*x);
        ymax = ymax.max(*y);
        zmax = zmax.max(*z);
    }
    let cx = (xmin + xmax) * 0.5;
    let cy = (ymin + ymax) * 0.5;
    let cz = (zmin + zmax) * 0.5;
    let span = (xmax - xmin).max(ymax - ymin).max(zmax - zmin).max(1e-9);
    // Scale so the bunny is ~80 m tall.
    let scale_m = 200.0 / span;

    let file_guid = "22222222-3333-4444-5555-666666666666".to_string();
    let mut writer = E57Writer::from_file(&out, &file_guid).expect("open dst");
    let pc_guid = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff".to_string();
    let prototype = vec![
        Record::CARTESIAN_X_F32,
        Record::CARTESIAN_Y_F32,
        Record::CARTESIAN_Z_F32,
        Record::COLOR_RED_U8,
        Record::COLOR_GREEN_U8,
        Record::COLOR_BLUE_U8,
    ];
    let mut pc = writer.add_pointcloud(&pc_guid, prototype).expect("add pc");

    // Paris centre.
    let base_lon = 2.35;
    let base_lat = 48.85;
    let base_alt = 50.0;
    let m_per_deg_lat = 111_000.0;
    let m_per_deg_lon = 111_000.0 * 48.85_f64.to_radians().cos();

    for (x, y, z) in &pts {
        // The bunny sample is Y-up: map bunny Y -> altitude (vertical),
        // bunny X -> east, bunny Z -> north so the rabbit stands upright.
        let mx = (x - cx) * scale_m;
        let my = (z - cz) * scale_m;
        let mz = (y - cy) * scale_m;
        let lon = base_lon + mx / m_per_deg_lon;
        let lat = base_lat + my / m_per_deg_lat;
        let alt = base_alt + mz;
        // Colour by height: blue (low) -> red (high).
        let t = ((y - ymin) / (ymax - ymin).max(1e-9)).clamp(0.0, 1.0) as f32;
        let r = (t * 255.0) as u8;
        let g = ((1.0 - (t - 0.5).abs() * 2.0) * 120.0) as u8;
        let b = ((1.0 - t) * 255.0) as u8;
        let point = vec![
            RecordValue::Single(lon as f32),
            RecordValue::Single(lat as f32),
            RecordValue::Single(alt as f32),
            RecordValue::Integer(r as i64),
            RecordValue::Integer(g as i64),
            RecordValue::Integer(b as i64),
        ];
        pc.add_point(point).expect("add point");
    }
    pc.finalize().expect("finalize pc");
    writer.finalize().expect("finalize e57");
    println!("Generated {} points (bunny) -> {}", pts.len(), out);
}
