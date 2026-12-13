//! Generate a synthetic ASTM E2807 (`.e57`) point cloud spread over Paris
//! (EPSG:4326 lon/lat stored as Cartesian X/Y, altitude as Z) with RGB colour.
//!
//! Usage: `cargo run --example gen_e57_paris -- <output.e57> [n_points]`

use e57::{E57Writer, Record, RecordValue};
use std::env::args;

fn main() {
    let mut it = args().skip(1);
    let out = it.next().expect("output path required");
    let n: usize = it.next().and_then(|s| s.parse().ok()).unwrap_or(200_000);

    let file_guid = "11111111-2222-3333-4444-555555555555".to_string();
    let mut writer = E57Writer::from_file(&out, &file_guid).expect("open e57");

    let pc_guid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
    let prototype = vec![
        Record::CARTESIAN_X_F32,
        Record::CARTESIAN_Y_F32,
        Record::CARTESIAN_Z_F32,
        Record::COLOR_RED_U8,
        Record::COLOR_GREEN_U8,
        Record::COLOR_BLUE_U8,
    ];
    let mut pc = writer.add_pointcloud(&pc_guid, prototype).expect("add pc");

    // Deterministic pseudo-random (simple LCG) so the cloud is reproducible.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = || -> f32 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((state >> 33) as f32) / (u32::MAX as f32)
    };

    for i in 0..n {
        let lon = 2.29 + rnd() as f64 * 0.12; // 2.29 .. 2.41
        let lat = 48.81 + rnd() as f64 * 0.09; // 48.81 .. 48.90
        let alt = 30.0 + rnd() as f64 * 60.0; // 30 .. 90 m
        let r = (rnd() * 255.0) as u8;
        let g = (rnd() * 255.0) as u8;
        let b = (rnd() * 255.0) as u8;
        // Make a few coloured clusters for visual interest.
        let (r, g, b) = if i % 5 == 0 {
            (220, 60, 60)
        } else if i % 7 == 0 {
            (60, 180, 90)
        } else {
            (r, g, b)
        };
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
    println!("Generated {} points -> {}", n, out);
}
