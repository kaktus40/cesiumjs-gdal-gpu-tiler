//! Enrich an existing OGC 3D Tiles 1.1 archive with BD TOPO 2026 building attributes,
//! official RNB identifiers (`identifiants_rnb` / `batiment_rnb_lien_bdtopo.parquet`),
//! and linked postal addresses (`lien_adresse_vers_bdtopo.parquet`).

use anyhow::{anyhow, bail, Context, Result};
use arrow::array::{Array, ArrayRef, Float64Array, StringArray, StructArray};
use arrow::datatypes::DataType;
use clap::Parser;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

type TileKey = (i64, i64, i64);

#[derive(Parser)]
#[command(
    name = "enrich-3dtiles-rnb",
    about = "Enrich 3D Tiles 1.1 buildings with BD TOPO 2026 attributes, RNB IDs, and linked addresses."
)]
struct Args {
    /// Source 3D Tiles .sqlite archive or directory
    #[arg(short, long)]
    input: PathBuf,
    /// Output path (default: <input>_rnb.sqlite or _rnb dir; ignored with --in-place)
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Modify the input archive in-place
    #[arg(long)]
    in_place: bool,
    /// Path to BD TOPO batiment.parquet
    #[arg(long)]
    batiment: PathBuf,
    /// Optional path to batiment_rnb_lien_bdtopo.parquet
    #[arg(long)]
    rnb: Option<PathBuf>,
    /// Optional path to lien_adresse_vers_bdtopo.parquet
    #[arg(long)]
    lien_adresse: Option<PathBuf>,
    /// Optional addresses.sqlite (from build-geocoder) for spatial fallback when a building has no explicit link
    #[arg(long)]
    geocoder: Option<PathBuf>,
    /// Worker threads (default: CPU count)
    #[arg(short = 'j', long)]
    jobs: Option<usize>,
}

fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S"));
}

#[derive(Default, Clone)]
struct BuildingAttrs {
    rnb_id: String,
    address: String,
    usage: String,
    logements: String,
    etages: String,
    mat_murs: String,
    mat_toits: String,
    center_lon_lat: Option<(f64, f64)>,
}

// --------------------------------------------------------------------------- GLB helpers

struct Glb {
    gltf: Value,
    bin: Vec<u8>,
}

fn gunzip_if(data: Vec<u8>) -> Result<(Vec<u8>, bool)> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        GzDecoder::new(&data[..]).read_to_end(&mut out)?;
        Ok((out, true))
    } else {
        Ok((data, false))
    }
}

fn parse_glb(raw: &[u8]) -> Result<Glb> {
    if raw.len() < 12 || &raw[..4] != b"glTF" {
        bail!("Not a valid GLB file");
    }
    let total = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
    let mut off = 12usize;
    let mut gltf: Option<Value> = None;
    let mut bin: Vec<u8> = Vec::new();
    while off + 8 <= total.min(raw.len()) {
        let clen = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
        let ctype = &raw[off + 4..off + 8];
        let body = &raw[off + 8..(off + 8 + clen).min(raw.len())];
        if ctype == b"JSON" {
            gltf = Some(serde_json::from_slice(body)?);
        } else if ctype == b"BIN\0" {
            bin = body.to_vec();
        }
        off += 8 + clen;
    }
    Ok(Glb {
        gltf: gltf.ok_or_else(|| anyhow!("GLB missing JSON chunk"))?,
        bin,
    })
}

fn encode_glb(gltf: &Value, bin: &[u8]) -> Result<Vec<u8>> {
    let mut jb = serde_json::to_vec(gltf)?;
    while !jb.len().is_multiple_of(4) {
        jb.push(0x20);
    }
    let mut bb = bin.to_vec();
    while !bb.len().is_multiple_of(4) {
        bb.push(0x00);
    }
    let total = 12 + 8 + jb.len() + if bb.is_empty() { 0 } else { 8 + bb.len() };
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(jb.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&jb);
    if !bb.is_empty() {
        out.extend_from_slice(&(bb.len() as u32).to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bb);
    }
    Ok(out)
}

fn extract_feature_ids(g: &Glb) -> Vec<String> {
    let Some(meta) = g
        .gltf
        .get("extensions")
        .and_then(|e| e.get("EXT_structural_metadata"))
    else {
        return Vec::new();
    };
    let Some(tables) = meta.get("propertyTables").and_then(|t| t.as_array()) else {
        return Vec::new();
    };
    let Some(props) = tables.first().and_then(|t| t.get("properties")) else {
        return Vec::new();
    };
    let id_prop = ["id", "cleabs", "building_id", "ID_BAT"]
        .iter()
        .find_map(|k| props.get(*k));
    let Some(prop) = id_prop else {
        return Vec::new();
    };
    let Some(vals_bv) = prop
        .get("values")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
    else {
        return Vec::new();
    };
    let Some(offs_bv) = prop
        .get("stringOffsets")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
    else {
        return Vec::new();
    };
    let Some(bvs) = g.gltf.get("bufferViews").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let (Some(vv), Some(ov)) = (bvs.get(vals_bv), bvs.get(offs_bv)) else {
        return Vec::new();
    };
    let vs = vv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let vl = vv.get("byteLength").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let os = ov.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let ol = ov.get("byteLength").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    if vs + vl > g.bin.len() || os + ol > g.bin.len() || ol < 8 {
        return Vec::new();
    }
    let vals = &g.bin[vs..vs + vl];
    let offs: Vec<u32> = g.bin[os..os + ol]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    let mut out = Vec::with_capacity(offs.len().saturating_sub(1));
    for w in offs.windows(2) {
        let a = w[0] as usize;
        let b = w[1] as usize;
        if b <= vals.len() && a <= b {
            out.push(String::from_utf8_lossy(&vals[a..b]).into_owned());
        } else {
            out.push(String::new());
        }
    }
    out
}

fn append_string_property(
    gltf: &mut Value,
    bin: &mut Vec<u8>,
    table_idx: usize,
    class_name: &str,
    prop_name: &str,
    values: &[String],
) -> Result<()> {
    let mut raw_bytes = Vec::new();
    let mut offsets: Vec<u32> = Vec::with_capacity(values.len() + 1);
    offsets.push(0);
    for s in values {
        raw_bytes.extend_from_slice(s.as_bytes());
        offsets.push(raw_bytes.len() as u32);
    }

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let vals_off = bin.len();
    bin.extend_from_slice(&raw_bytes);
    let vals_len = raw_bytes.len();

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let offs_off = bin.len();
    for o in &offsets {
        bin.extend_from_slice(&o.to_le_bytes());
    }
    let offs_len = offsets.len() * 4;

    let bvs = gltf["bufferViews"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("GLB missing bufferViews"))?;
    let vals_idx = bvs.len();
    bvs.push(json!({ "buffer": 0, "byteOffset": vals_off, "byteLength": vals_len }));
    let offs_idx = bvs.len();
    bvs.push(json!({ "buffer": 0, "byteOffset": offs_off, "byteLength": offs_len }));

    if let Some(buf0) = gltf["buffers"].as_array_mut().and_then(|a| a.first_mut()) {
        buf0["byteLength"] = json!(bin.len());
    }

    let meta = &mut gltf["extensions"]["EXT_structural_metadata"];
    if let Some(cls_props) = meta["schema"]["classes"][class_name]["properties"].as_object_mut() {
        cls_props.insert(prop_name.to_string(), json!({ "type": "STRING" }));
    }
    if let Some(tbl_props) = meta["propertyTables"][table_idx]["properties"].as_object_mut() {
        tbl_props.insert(
            prop_name.to_string(),
            json!({
                "values": vals_idx,
                "stringOffsets": offs_idx,
                "stringOffsetType": "UINT32"
            }),
        );
    }
    Ok(())
}

fn enrich_glb(
    raw: Vec<u8>,
    db: &HashMap<String, BuildingAttrs>,
) -> Result<Option<(Vec<u8>, usize)>> {
    let (data, was_gz) = gunzip_if(raw)?;
    let mut g = parse_glb(&data)?;
    let ids = extract_feature_ids(&g);
    if ids.is_empty() {
        return Ok(None);
    }

    let mut matched = 0usize;
    let mut rnb_vals = Vec::with_capacity(ids.len());
    let mut addr_vals = Vec::with_capacity(ids.len());
    let mut usage_vals = Vec::with_capacity(ids.len());
    let mut logt_vals = Vec::with_capacity(ids.len());
    let mut etag_vals = Vec::with_capacity(ids.len());
    let mut mur_vals = Vec::with_capacity(ids.len());
    let mut toit_vals = Vec::with_capacity(ids.len());

    for id in &ids {
        if let Some(a) = db.get(id) {
            matched += 1;
            rnb_vals.push(a.rnb_id.clone());
            addr_vals.push(a.address.clone());
            usage_vals.push(a.usage.clone());
            logt_vals.push(a.logements.clone());
            etag_vals.push(a.etages.clone());
            mur_vals.push(a.mat_murs.clone());
            toit_vals.push(a.mat_toits.clone());
        } else {
            rnb_vals.push(String::new());
            addr_vals.push(String::new());
            usage_vals.push(String::new());
            logt_vals.push(String::new());
            etag_vals.push(String::new());
            mur_vals.push(String::new());
            toit_vals.push(String::new());
        }
    }
    if matched == 0 {
        return Ok(None);
    }

    let class_name = g.gltf["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["class"]
        .as_str()
        .unwrap_or("building")
        .to_string();

    let existing: HashSet<String> = g.gltf["extensions"]["EXT_structural_metadata"]
        ["propertyTables"][0]["properties"]
        .as_object()
        .map(|m: &Map<String, Value>| m.keys().cloned().collect())
        .unwrap_or_default();

    let props: [(&str, &[String]); 7] = [
        ("rnb_id", &rnb_vals),
        ("address", &addr_vals),
        ("usage", &usage_vals),
        ("logements", &logt_vals),
        ("etages", &etag_vals),
        ("materiaux_murs", &mur_vals),
        ("materiaux_toit", &toit_vals),
    ];

    for (name, vals) in props {
        if !existing.contains(name) && vals.iter().any(|v| !v.is_empty()) {
            append_string_property(&mut g.gltf, &mut g.bin, 0, &class_name, name, vals)?;
        }
    }

    let encoded = encode_glb(&g.gltf, &g.bin)?;
    let final_bytes = if was_gz {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&encoded)?;
        enc.finish()?
    } else {
        encoded
    };
    Ok(Some((final_bytes, matched)))
}

// --------------------------------------------------------------------------- Parquet streaming

fn col_strings(rb: &arrow::record_batch::RecordBatch, name: &str) -> Result<Vec<Option<String>>> {
    let arr: &ArrayRef = rb
        .column_by_name(name)
        .ok_or_else(|| anyhow!("Missing column '{name}'"))?;
    let cast = arrow::compute::cast(arr, &DataType::Utf8)?;
    let sa = cast
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| anyhow!("Failed string cast for '{name}'"))?;
    Ok((0..sa.len())
        .map(|i| {
            if sa.is_null(i) {
                None
            } else {
                Some(sa.value(i).trim().to_string())
            }
        })
        .collect())
}

fn projection(b: &ParquetRecordBatchReaderBuilder<File>, wanted: &[&str]) -> ProjectionMask {
    let sd = b.parquet_schema();
    let set: HashSet<&str> = wanted.iter().copied().collect();
    let roots: Vec<usize> = (0..sd.root_schema().get_fields().len())
        .filter(|&i| set.contains(sd.root_schema().get_fields()[i].name()))
        .collect();
    ProjectionMask::roots(sd, roots)
}

fn load_batiment(
    path: &Path,
    needed: &HashSet<String>,
    db: &mut HashMap<String, BuildingAttrs>,
) -> Result<()> {
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let wanted = [
        "cleabs",
        "usage_1",
        "nombre_de_logements",
        "nombre_d_etages",
        "materiaux_des_murs",
        "materiaux_de_la_toiture",
        "identifiants_rnb",
        "bbox",
    ];
    let avail: HashSet<String> = b
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let active: Vec<&str> = wanted
        .iter()
        .copied()
        .filter(|c| avail.contains(*c))
        .collect();
    let mask = projection(&b, &active);
    let reader = b.with_projection(mask).with_batch_size(200_000).build()?;
    let mut hits = 0usize;
    for rb in reader {
        let rb = rb?;
        let ids = col_strings(&rb, "cleabs")?;
        let usages = if avail.contains("usage_1") {
            Some(col_strings(&rb, "usage_1")?)
        } else {
            None
        };
        let logts = if avail.contains("nombre_de_logements") {
            Some(col_strings(&rb, "nombre_de_logements")?)
        } else {
            None
        };
        let etags = if avail.contains("nombre_d_etages") {
            Some(col_strings(&rb, "nombre_d_etages")?)
        } else {
            None
        };
        let murs = if avail.contains("materiaux_des_murs") {
            Some(col_strings(&rb, "materiaux_des_murs")?)
        } else {
            None
        };
        let toits = if avail.contains("materiaux_de_la_toiture") {
            Some(col_strings(&rb, "materiaux_de_la_toiture")?)
        } else {
            None
        };
        let rnbs = if avail.contains("identifiants_rnb") {
            Some(col_strings(&rb, "identifiants_rnb")?)
        } else {
            None
        };
        let bbox_col = rb
            .column_by_name("bbox")
            .and_then(|c| c.as_any().downcast_ref::<StructArray>());
        let bbox_f = |name: &str| -> Option<&Float64Array> {
            bbox_col?
                .column_by_name(name)?
                .as_any()
                .downcast_ref::<Float64Array>()
        };
        let (xmin, ymin, xmax, ymax) = (
            bbox_f("xmin"),
            bbox_f("ymin"),
            bbox_f("xmax"),
            bbox_f("ymax"),
        );

        for (i, id_opt) in ids.iter().enumerate() {
            let Some(id) = id_opt else { continue };
            if !needed.contains(id) {
                continue;
            }
            hits += 1;
            let entry = db.entry(id.clone()).or_default();
            if let Some(v) = usages.as_ref().and_then(|c| c[i].as_ref()) {
                entry.usage = v.clone();
            }
            if let Some(v) = logts.as_ref().and_then(|c| c[i].as_ref()) {
                entry.logements = v.clone();
            }
            if let Some(v) = etags.as_ref().and_then(|c| c[i].as_ref()) {
                entry.etages = v.clone();
            }
            if let Some(v) = murs.as_ref().and_then(|c| c[i].as_ref()) {
                entry.mat_murs = v.clone();
            }
            if let Some(v) = toits.as_ref().and_then(|c| c[i].as_ref()) {
                entry.mat_toits = v.clone();
            }
            if let Some(v) = rnbs.as_ref().and_then(|c| c[i].as_ref()) {
                entry.rnb_id = v.clone();
            }
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (xmin, ymin, xmax, ymax) {
                if !x0.is_null(i) && !y0.is_null(i) && !x1.is_null(i) && !y1.is_null(i) {
                    entry.center_lon_lat = Some((
                        (x0.value(i) + x1.value(i)) * 0.5,
                        (y0.value(i) + y1.value(i)) * 0.5,
                    ));
                }
            }
        }
    }
    log(&format!("  batiment.parquet: matched {hits} buildings"));
    Ok(())
}

fn load_rnb_links(
    path: &Path,
    needed: &HashSet<String>,
    db: &mut HashMap<String, BuildingAttrs>,
) -> Result<()> {
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let mask = projection(&b, &["identifiant_rnb", "liens_vers_batiment"]);
    let reader = b.with_projection(mask).with_batch_size(200_000).build()?;
    let mut hits = 0usize;
    for rb in reader {
        let rb = rb?;
        let rnbs = col_strings(&rb, "identifiant_rnb")?;
        let bats = col_strings(&rb, "liens_vers_batiment")?;
        for (r_opt, b_opt) in rnbs.iter().zip(bats.iter()) {
            let (Some(rnb), Some(bat)) = (r_opt, b_opt) else {
                continue;
            };
            if !needed.contains(bat) {
                continue;
            }
            let entry = db.entry(bat.clone()).or_default();
            if entry.rnb_id.is_empty() {
                entry.rnb_id = rnb.clone();
                hits += 1;
            }
        }
    }
    log(&format!(
        "  batiment_rnb_lien_bdtopo.parquet: added {hits} RNB links"
    ));
    Ok(())
}

fn load_address_links(
    path: &Path,
    needed: &HashSet<String>,
    db: &mut HashMap<String, BuildingAttrs>,
) -> Result<()> {
    let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let mask = projection(
        &b,
        &[
            "lien_vers_objet_support",
            "numero",
            "suffixe",
            "nom_voie",
            "nom_commune",
        ],
    );
    let reader = b.with_projection(mask).with_batch_size(200_000).build()?;
    let mut hits = 0usize;
    for rb in reader {
        let rb = rb?;
        let bats = col_strings(&rb, "lien_vers_objet_support")?;
        let nums = col_strings(&rb, "numero")?;
        let sufs = col_strings(&rb, "suffixe")?;
        let voies = col_strings(&rb, "nom_voie")?;
        let comms = col_strings(&rb, "nom_commune")?;
        for i in 0..bats.len() {
            let Some(bat) = bats[i].as_ref() else {
                continue;
            };
            if !needed.contains(bat) {
                continue;
            }
            let num = nums[i].as_deref().unwrap_or("");
            let suf = sufs[i].as_deref().unwrap_or("");
            let voie = voies[i].as_deref().unwrap_or("");
            let comm = comms[i].as_deref().unwrap_or("");
            let left = format!("{num} {suf} {voie}")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let label = if comm.is_empty() {
                left
            } else if left.is_empty() {
                comm.to_string()
            } else {
                format!("{left}, {comm}")
            };
            if label.is_empty() {
                continue;
            }
            let entry = db.entry(bat.clone()).or_default();
            if entry.address.is_empty() {
                entry.address = label;
                hits += 1;
            }
        }
    }
    log(&format!(
        "  lien_adresse_vers_bdtopo.parquet: linked {hits} addresses"
    ));
    Ok(())
}

fn fill_addresses_from_geocoder(
    geo_path: &Path,
    db: &mut HashMap<String, BuildingAttrs>,
) -> Result<()> {
    let gcon = Connection::open_with_flags(
        geo_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut stmt = gcon.prepare(
        "SELECT a.label, a.lon, a.lat
         FROM addresses_rtree r
         JOIN addresses a ON a.id = r.id
         WHERE r.min_lon <= ?1 AND r.max_lon >= ?2 AND r.min_lat <= ?3 AND r.max_lat >= ?4
         LIMIT 16",
    )?;
    let d_deg = 0.00025_f64;
    let mut filled = 0usize;
    for attr in db.values_mut() {
        if !attr.address.is_empty() {
            continue;
        }
        let Some((lon, lat)) = attr.center_lon_lat else {
            continue;
        };
        let cos_lat = lat.to_radians().cos().max(0.1);
        let mut best: Option<(f64, String)> = None;
        let rows = stmt.query_map(
            params![lon + d_deg, lon - d_deg, lat + d_deg, lat - d_deg],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            },
        )?;
        for row in rows {
            let (lbl, alon, alat) = row?;
            let d2 = ((alon - lon) * cos_lat).powi(2) + (alat - lat).powi(2);
            if best.as_ref().is_none_or(|(b, _)| d2 < *b) {
                best = Some((d2, lbl));
            }
        }
        if let Some((_, lbl)) = best {
            attr.address = lbl;
            filled += 1;
        }
    }
    log(&format!(
        "  geocoder fallback: filled {filled} missing addresses"
    ));
    Ok(())
}

// --------------------------------------------------------------------------- Archive & main

fn default_out_path(input: &Path) -> PathBuf {
    if input.is_dir() {
        PathBuf::from(format!("{}_rnb", input.display()))
    } else {
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("tiles3d");
        let ext = input
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("sqlite");
        input.with_file_name(format!("{stem}_rnb.{ext}"))
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn collect_dir_glbs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            collect_dir_glbs(&p, out)?;
        } else if p.extension().is_some_and(|e| e == "glb") {
            out.push(p);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(j) = args.jobs {
        rayon::ThreadPoolBuilder::new()
            .num_threads(j.max(1))
            .build_global()?;
    }
    let started = Instant::now();

    let target = if args.in_place {
        args.input.clone()
    } else {
        let out = args
            .output
            .clone()
            .unwrap_or_else(|| default_out_path(&args.input));
        if args.input.is_dir() {
            log(&format!(
                "Copying directory '{}' -> '{}'...",
                args.input.display(),
                out.display()
            ));
            if out.exists() {
                std::fs::remove_dir_all(&out)?;
            }
            copy_dir_all(&args.input, &out)?;
        } else {
            log(&format!(
                "Copying archive '{}' -> '{}'...",
                args.input.display(),
                out.display()
            ));
            if let Some(p) = out.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::copy(&args.input, &out)?;
        }
        out
    };

    if target.is_dir() {
        let mut glbs = Vec::new();
        collect_dir_glbs(&target, &mut glbs)?;
        log(&format!(
            "Pass 1: scanning {} GLB files for building IDs...",
            glbs.len()
        ));
        let ids: HashSet<String> = glbs
            .par_iter()
            .flat_map(|p| {
                std::fs::read(p)
                    .ok()
                    .and_then(|d| gunzip_if(d).ok())
                    .and_then(|(d, _)| parse_glb(&d).ok())
                    .map(|g| extract_feature_ids(&g))
                    .unwrap_or_default()
            })
            .collect();
        log(&format!("Found {} distinct building IDs", ids.len()));

        let mut db = HashMap::with_capacity(ids.len());
        load_batiment(&args.batiment, &ids, &mut db)?;
        if let Some(ref p) = args.rnb {
            load_rnb_links(p, &ids, &mut db)?;
        }
        if let Some(ref p) = args.lien_adresse {
            load_address_links(p, &ids, &mut db)?;
        }
        if let Some(ref p) = args.geocoder {
            fill_addresses_from_geocoder(p, &mut db)?;
        }
        if let Some(ref p) = args.geocoder {
            fill_addresses_from_geocoder(p, &mut db)?;
        }

        log("Pass 3: rewriting GLB tiles in parallel...");
        let total_matched: usize = glbs
            .par_iter()
            .filter_map(|p| {
                let raw = std::fs::read(p).ok()?;
                let (updated, n) = enrich_glb(raw, &db).ok()??;
                std::fs::write(p, updated).ok()?;
                Some(n)
            })
            .sum();
        log(&format!(
            "Done in {:.1}s: enriched {total_matched} features in '{}'",
            started.elapsed().as_secs_f64(),
            target.display()
        ));
        return Ok(());
    }

    let con = Connection::open_with_flags(
        &target,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Cannot open '{}'", target.display()))?;
    let keys: Vec<TileKey> = {
        let mut stmt = con.prepare("SELECT zoom_level, tile_column, tile_row FROM tiles")?;
        let res = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        res
    };

    log(&format!(
        "Pass 1: scanning {} SQLite GLB tiles for building IDs...",
        keys.len()
    ));
    let mut tiles_data: Vec<(TileKey, Vec<u8>)> = Vec::with_capacity(keys.len());
    {
        let mut stmt = con.prepare(
            "SELECT tile_data FROM tiles WHERE zoom_level=? AND tile_column=? AND tile_row=?",
        )?;
        for k in keys {
            let blob: Vec<u8> = stmt.query_row(params![k.0, k.1, k.2], |r| r.get(0))?;
            tiles_data.push((k, blob));
        }
    }
    let ids: HashSet<String> = tiles_data
        .par_iter()
        .flat_map(|(_, raw)| {
            gunzip_if(raw.clone())
                .ok()
                .and_then(|(d, _)| parse_glb(&d).ok())
                .map(|g| extract_feature_ids(&g))
                .unwrap_or_default()
        })
        .collect();
    log(&format!("Found {} distinct building IDs", ids.len()));

    let mut db = HashMap::with_capacity(ids.len());
    load_batiment(&args.batiment, &ids, &mut db)?;
    if let Some(ref p) = args.rnb {
        load_rnb_links(p, &ids, &mut db)?;
    }
    if let Some(ref p) = args.lien_adresse {
        load_address_links(p, &ids, &mut db)?;
    }
    if let Some(ref p) = args.geocoder {
        fill_addresses_from_geocoder(p, &mut db)?;
    }

    log("Pass 3: rewriting GLB tiles in parallel...");
    let updates: Vec<(TileKey, Vec<u8>, usize)> = tiles_data
        .into_par_iter()
        .filter_map(|(k, raw)| {
            let (updated, n) = enrich_glb(raw, &db).ok()??;
            Some((k, updated, n))
        })
        .collect();

    con.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    let tx = con.unchecked_transaction()?;
    let mut total_matched = 0usize;
    {
        let mut upd = tx.prepare(
            "UPDATE tiles SET tile_data=? WHERE zoom_level=? AND tile_column=? AND tile_row=?",
        )?;
        for (k, bytes, n) in &updates {
            upd.execute(params![bytes, k.0, k.1, k.2])?;
            total_matched += *n;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO metadata(name, value) VALUES('rnb_enrichment', ?)",
        [
            json!({ "enriched_features": total_matched, "tiles_updated": updates.len() })
                .to_string(),
        ],
    )?;
    tx.commit()?;
    log(&format!(
        "Done in {:.1}s: enriched {total_matched} features across {} tiles in '{}'",
        started.elapsed().as_secs_f64(),
        updates.len(),
        target.display()
    ));
    Ok(())
}
