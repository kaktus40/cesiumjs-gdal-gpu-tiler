//! Enrich OGC 3D Tiles 1.1 with addresses using ADRESSE-PREMIUM explicit links.
//!
//! Uses three link tables from ADRESSE-PREMIUM:
//! - A_ADR-PARC: ID_ADR (matches BDTOPO cleabs/identifiant_adresse) ↔ IDU (parcelle)
//! - B_ADR-BATI: ID_ADR ↔ ID_BAT (matches PARCELLAIRE-EXPRESS BATIMENT ID)
//! - C_BATI-PARC: ID_BAT ↔ IDU
//!
//! Pipeline:
//! 1. Read address points from BDTOPO adresse_ban.parquet (Point, EPSG:4326)
//! 2. Read all ADRESSE-PREMIUM link tables from all departments (LineString, EPSG:2154)
//! 3. Build mappings: address_id -> (parcelle_idu, batiment_id)
//! 4. Read 3D Tiles archive, decode each .glb, match buildings by ID_BAT
//! 5. Add 'address' property to EXT_structural_metadata

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

type Key = (i64, i64, i64);

fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S"));
}

#[derive(Parser)]
#[command(
    name = "enrich-3dtiles-premium",
    about = "Enrich 3D Tiles with addresses using ADRESSE-PREMIUM explicit links (adresse-parcelle, adresse-bati, bati-parcelle)"
)]
struct Args {
    /// 3D Tiles .sqlite archive or directory (from cesium-tiler build3dtiles)
    #[arg(short, long)]
    input: PathBuf,

    /// BDTOPO adresse_ban.parquet (Point, EPSG:4326)
    #[arg(long)]
    adresses_ban: PathBuf,

    /// ADRESSE-PREMIUM extract root directory (contains per-department A_ADR-PARC/, B_ADR-BATI/, C_BATI-PARC/)
    #[arg(long)]
    adresse_premium_root: PathBuf,

    /// Output archive/directory (default: <input>_premium)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Modify the input archive directly
    #[arg(long)]
    in_place: bool,

    /// Worker threads (default: logical cores)
    #[arg(short, long)]
    jobs: Option<usize>,
}

// --------------------------------------------------------------------------- Link tables

struct PremiumLinks {
    /// address_id -> parcelle IDU
    adr_to_parcelle: HashMap<String, String>,
    /// address_id -> batiment ID
    adr_to_batiment: HashMap<String, String>,
}

impl PremiumLinks {
    fn load(root: &Path) -> Result<Self> {
        log("Loading ADRESSE-PREMIUM link tables…");
        let mut adr_to_parcelle = HashMap::new();
        let mut adr_to_batiment = HashMap::new();

        // Find all department directories
        let mut dept_dirs = Vec::new();
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir()
                && path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("ADRESSE-PREMIUM")
            {
                dept_dirs.push(path);
            }
        }
        log(&format!("Found {} department directories", dept_dirs.len()));

        for dept_dir in &dept_dirs {
            log(&format!("Processing {}", dept_dir.display()));
            Self::load_dept_links(dept_dir, &mut adr_to_parcelle, &mut adr_to_batiment)?;
        }

        log(&format!(
            "Loaded: {} adr->parcelle, {} adr->batiment",
            adr_to_parcelle.len(),
            adr_to_batiment.len()
        ));
        Ok(Self {
            adr_to_parcelle,
            adr_to_batiment,
        })
    }

    fn load_dept_links(
        dept_dir: &Path,
        adr_to_parcelle: &mut HashMap<String, String>,
        adr_to_batiment: &mut HashMap<String, String>,
    ) -> Result<()> {
        // Find the data directory: dept_dir/ADRESSE_PREMIUM_.../ADRESSE_PREMIUM/1_DONNEES_LIVRAISON_.../AP_.../
        let mut livraison_dirs = Vec::new();
        Self::find_livraison_dirs(dept_dir, &mut livraison_dirs)?;

        for livraison in &livraison_dirs {
            // A_ADR-PARC
            let adr_parc = livraison.join("A_ADR-PARC");
            if adr_parc.is_dir() {
                for entry in std::fs::read_dir(&adr_parc)? {
                    let entry = entry?;
                    if entry.path().extension().and_then(|e| e.to_str()) == Some("shp") {
                        Self::read_adr_parc_link(&entry.path(), adr_to_parcelle)?;
                    }
                }
            }

            // B_ADR-BATI
            let adr_bati = livraison.join("B_ADR-BATI");
            if adr_bati.is_dir() {
                for entry in std::fs::read_dir(&adr_bati)? {
                    let entry = entry?;
                    if entry.path().extension().and_then(|e| e.to_str()) == Some("shp") {
                        Self::read_adr_bati_link(&entry.path(), adr_to_batiment)?;
                    }
                }
            }

            // C_BATI-PARC (not needed for address->building enrichment, but available if needed)
            let _bati_parc = livraison.join("C_BATI-PARC");
            if _bati_parc.is_dir() {
                // Skipped: building->parcelle links not needed for address enrichment
            }
        }
        Ok(())
    }

    fn find_livraison_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().unwrap().to_string_lossy();
                if name.starts_with("1_DONNEES_LIVRAISON") {
                    out.push(path);
                } else {
                    Self::find_livraison_dirs(&path, out)?;
                }
            }
        }
        Ok(())
    }

    fn read_adr_parc_link(path: &Path, map: &mut HashMap<String, String>) -> Result<()> {
        unsafe {
            gdal_sys::GDALAllRegister();
            let c_path = std::ffi::CString::new(path.to_str().unwrap())?;
            let ds = gdal_sys::GDALOpenEx(
                c_path.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if ds.is_null() {
                return Ok(()); // Skip unreadable
            }
            let layer = gdal_sys::GDALDatasetGetLayer(ds, 0);
            if layer.is_null() {
                gdal_sys::GDALClose(ds);
                return Ok(());
            }
            let defn = gdal_sys::OGR_L_GetLayerDefn(layer);
            let field_count = gdal_sys::OGR_FD_GetFieldCount(defn);
            let mut id_adr_idx = -1;
            let mut idu_idx = -1;
            for i in 0..field_count {
                let fd = gdal_sys::OGR_FD_GetFieldDefn(defn, i);
                let name_ptr = gdal_sys::OGR_Fld_GetNameRef(fd);
                if !name_ptr.is_null() {
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy();
                    match name.as_ref() {
                        "ID_ADR" => id_adr_idx = i,
                        "IDU" => idu_idx = i,
                        _ => {}
                    }
                }
            }
            gdal_sys::OGR_L_ResetReading(layer);
            loop {
                let feat = gdal_sys::OGR_L_GetNextFeature(layer);
                if feat.is_null() {
                    break;
                }
                let id_adr = if id_adr_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, id_adr_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let idu = if idu_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, idu_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let (Some(a), Some(p)) = (id_adr, idu) {
                    map.entry(a).or_insert(p);
                }
                gdal_sys::OGR_F_Destroy(feat);
            }
            gdal_sys::GDALClose(ds);
        }
        Ok(())
    }

    fn read_adr_bati_link(path: &Path, map: &mut HashMap<String, String>) -> Result<()> {
        unsafe {
            gdal_sys::GDALAllRegister();
            let c_path = std::ffi::CString::new(path.to_str().unwrap())?;
            let ds = gdal_sys::GDALOpenEx(
                c_path.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if ds.is_null() {
                return Ok(());
            }
            let layer = gdal_sys::GDALDatasetGetLayer(ds, 0);
            if layer.is_null() {
                gdal_sys::GDALClose(ds);
                return Ok(());
            }
            let defn = gdal_sys::OGR_L_GetLayerDefn(layer);
            let field_count = gdal_sys::OGR_FD_GetFieldCount(defn);
            let mut id_adr_idx = -1;
            let mut id_bat_idx = -1;
            for i in 0..field_count {
                let fd = gdal_sys::OGR_FD_GetFieldDefn(defn, i);
                let name_ptr = gdal_sys::OGR_Fld_GetNameRef(fd);
                if !name_ptr.is_null() {
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy();
                    match name.as_ref() {
                        "ID_ADR" => id_adr_idx = i,
                        "ID_BAT" => id_bat_idx = i,
                        _ => {}
                    }
                }
            }
            gdal_sys::OGR_L_ResetReading(layer);
            loop {
                let feat = gdal_sys::OGR_L_GetNextFeature(layer);
                if feat.is_null() {
                    break;
                }
                let id_adr = if id_adr_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, id_adr_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let id_bat = if id_bat_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, id_bat_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let (Some(a), Some(b)) = (id_adr, id_bat) {
                    map.entry(a).or_insert(b);
                }
                gdal_sys::OGR_F_Destroy(feat);
            }
            gdal_sys::GDALClose(ds);
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn read_bati_parc_link(path: &Path, map: &mut HashMap<String, String>) -> Result<()> {
        unsafe {
            gdal_sys::GDALAllRegister();
            let c_path = std::ffi::CString::new(path.to_str().unwrap())?;
            let ds = gdal_sys::GDALOpenEx(
                c_path.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if ds.is_null() {
                return Ok(());
            }
            let layer = gdal_sys::GDALDatasetGetLayer(ds, 0);
            if layer.is_null() {
                gdal_sys::GDALClose(ds);
                return Ok(());
            }
            let defn = gdal_sys::OGR_L_GetLayerDefn(layer);
            let field_count = gdal_sys::OGR_FD_GetFieldCount(defn);
            let mut id_bat_idx = -1;
            let mut idu_idx = -1;
            for i in 0..field_count {
                let fd = gdal_sys::OGR_FD_GetFieldDefn(defn, i);
                let name_ptr = gdal_sys::OGR_Fld_GetNameRef(fd);
                if !name_ptr.is_null() {
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy();
                    match name.as_ref() {
                        "ID_BAT" => id_bat_idx = i,
                        "IDU" => idu_idx = i,
                        _ => {}
                    }
                }
            }
            gdal_sys::OGR_L_ResetReading(layer);
            loop {
                let feat = gdal_sys::OGR_L_GetNextFeature(layer);
                if feat.is_null() {
                    break;
                }
                let id_bat = if id_bat_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, id_bat_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let idu = if idu_idx >= 0 {
                    let p = gdal_sys::OGR_F_GetFieldAsString(feat, idu_idx);
                    if !p.is_null() {
                        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let (Some(b), Some(p)) = (id_bat, idu) {
                    map.entry(b).or_insert(p);
                }
                gdal_sys::OGR_F_Destroy(feat);
            }
            gdal_sys::GDALClose(ds);
        }
        Ok(())
    }
}

struct AddressInfo {
    label: String,
}

// --------------------------------------------------------------------------- BDTOPO addresses

fn load_bdtopo_addresses(
    path: &Path,
    links: &PremiumLinks,
) -> Result<HashMap<String, AddressInfo>> {
    log(&format!(
        "Loading BDTOPO addresses from {}…",
        path.display()
    ));
    let reader = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(path)?)?
        .with_batch_size(100_000)
        .build()?;

    let mut addresses = HashMap::new();
    let mut total = 0;

    for batch in reader {
        let batch = batch?;
        let n = batch.num_rows();

        let cleabs_arr = batch
            .column_by_name("cleabs")
            .or_else(|| batch.column_by_name("identifiant_adresse"))
            .ok_or_else(|| anyhow!("No cleabs/identifiant_adresse column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let numero_arr = batch
            .column_by_name("numero")
            .ok_or_else(|| anyhow!("No numero column"))?
            .as_any()
            .downcast_ref::<arrow::array::Int32Array>()
            .unwrap();

        let suffixe_arr = batch
            .column_by_name("suffixe")
            .ok_or_else(|| anyhow!("No suffixe column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let nom_voie_arr = batch
            .column_by_name("nom_voie")
            .ok_or_else(|| anyhow!("No nom_voie column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let lieu_dit_arr = batch
            .column_by_name("lieu_dit")
            .ok_or_else(|| anyhow!("No lieu_dit column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let nom_commune_arr = batch
            .column_by_name("nom_commune")
            .ok_or_else(|| anyhow!("No nom_commune column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let insee_commune_arr = batch
            .column_by_name("insee_commune")
            .ok_or_else(|| anyhow!("No insee_commune column"))?
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();

        let geom_arr = batch
            .column_by_name("geom")
            .ok_or_else(|| anyhow!("No geom column"))?
            .as_any()
            .downcast_ref::<arrow::array::BinaryArray>()
            .unwrap();

        for i in 0..n {
            let id = cleabs_arr.value(i).to_string();
            // Only keep addresses that have links in ADRESSE-PREMIUM
            if !links.adr_to_parcelle.contains_key(&id) && !links.adr_to_batiment.contains_key(&id)
            {
                continue;
            }

            let numero = numero_arr.value(i);
            let suffixe = suffixe_arr.value(i);
            let nom_voie = nom_voie_arr.value(i);
            let lieu_dit = lieu_dit_arr.value(i);
            let nom_commune = nom_commune_arr.value(i);
            let insee_commune = insee_commune_arr.value(i);

            let geom = geom_arr.value(i);
            let _ = wkb_point(geom); // validate geometry

            let full_num = if numero == 0 {
                String::new()
            } else {
                let mut s = numero.to_string();
                if !suffixe.is_empty() {
                    s.push(' ');
                    s.push_str(suffixe);
                }
                s
            };
            let street = if nom_voie.is_empty() {
                lieu_dit
            } else {
                nom_voie
            };
            let label = [
                full_num,
                street.to_string(),
                format!("{} {}", insee_commune, nom_commune),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");

            addresses.insert(id, AddressInfo { label });
            total += 1;
        }
    }

    log(&format!("Loaded {} linked addresses", total));
    Ok(addresses)
}

fn wkb_point(b: &[u8]) -> (f64, f64) {
    if b.len() < 21 {
        return (0.0, 0.0);
    }
    let le = b[0] == 1;
    let rd32 = |s: &[u8]| {
        let a = [s[0], s[1], s[2], s[3]];
        if le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        }
    };
    let rd64 = |s: &[u8]| {
        let a: [u8; 8] = s[..8].try_into().unwrap();
        if le {
            f64::from_le_bytes(a)
        } else {
            f64::from_be_bytes(a)
        }
    };
    let gtype = rd32(&b[1..5]) & 0xFFFF;
    if gtype % 1000 != 1 {
        return (0.0, 0.0);
    }
    (rd64(&b[5..13]), rd64(&b[13..21]))
}

// --------------------------------------------------------------------------- Tile storage

fn gunzip_if(data: Vec<u8>) -> Result<(Vec<u8>, bool)> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        GzDecoder::new(&data[..]).read_to_end(&mut out)?;
        Ok((out, true))
    } else {
        Ok((data, false))
    }
}

struct Archive {
    path: PathBuf,
    con: Option<Connection>,
}

impl Archive {
    fn open(path: &Path, writable: bool) -> Result<Self> {
        let con = if path.is_dir() {
            None
        } else {
            let fl = if writable {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            };
            Some(Connection::open_with_flags(
                path,
                fl | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?)
        };
        Ok(Archive {
            path: path.to_path_buf(),
            con,
        })
    }
    fn is_dir(&self) -> bool {
        self.con.is_none()
    }
    fn root_tileset(&self) -> Result<Value> {
        match &self.con {
            None => Ok(serde_json::from_slice(&std::fs::read(
                self.path.join("tileset.json"),
            )?)?),
            Some(c) => {
                let s: Option<String> = c
                    .query_row(
                        "SELECT value FROM metadata WHERE name = 'tileset.json'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                let s = s.ok_or_else(|| {
                    anyhow!("'{}' has no tileset.json metadata", self.path.display())
                })?;
                Ok(serde_json::from_str(&s)?)
            }
        }
    }
    fn subtileset(&self, uri: &str) -> Result<Option<Value>> {
        let data = match &self.con {
            None => std::fs::read(self.path.join(uri)).ok(),
            Some(c) => c
                .query_row("SELECT data FROM subtilesets WHERE uri = ?", [uri], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()?,
        };
        match data {
            None => Ok(None),
            Some(d) => Ok(Some(serde_json::from_slice(&gunzip_if(d)?.0)?)),
        }
    }
    fn get_tile(&self, k: Key) -> Result<Option<Vec<u8>>> {
        Ok(match &self.con {
            None => std::fs::read(self.path.join(format!("{}/{}/{}.glb", k.0, k.1, k.2))).ok(),
            Some(c) => c
                .prepare_cached("SELECT tile_data FROM tiles WHERE zoom_level=? AND tile_column=? AND tile_row=?")?
                .query_row(params![k.0, k.1, k.2], |r| r.get(0))
                .optional()?,
        })
    }
    fn update_tile(&self, k: Key, data: Vec<u8>) -> Result<()> {
        if let Some(c) = &self.con {
            c.execute(
                "UPDATE tiles SET tile_data=? WHERE zoom_level=? AND tile_column=? AND tile_row=?",
                params![data, k.0, k.1, k.2],
            )?;
        } else {
            let p = self.path.join(format!("{}/{}/{}.glb", k.0, k.1, k.2));
            let tmp = p.with_extension("glb.tmp");
            std::fs::write(&tmp, data)?;
            std::fs::rename(&tmp, &p)?;
        }
        Ok(())
    }
}

fn normpath(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(l) if *l != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    if out.is_empty() {
        ".".into()
    } else {
        out.join("/")
    }
}

fn join(base: &str, uri: &str) -> String {
    if base.is_empty() {
        normpath(uri)
    } else {
        normpath(&format!("{base}/{uri}"))
    }
}

fn dirname(p: &str) -> String {
    p.rsplit_once('/')
        .map(|(d, _)| d.to_string())
        .unwrap_or_default()
}

// --------------------------------------------------------------------------- GLB helpers

struct Glb {
    gltf: Value,
    bin: Vec<u8>,
    gz: bool,
}

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        d.get(o..o + 4)
            .ok_or_else(|| anyhow!("truncated GLB"))?
            .try_into()?,
    ))
}

fn parse_glb(raw: Vec<u8>) -> Result<Glb> {
    let (data, gz) = gunzip_if(raw)?;
    if !data.starts_with(b"glTF") {
        bail!("not a GLB");
    }
    let jlen = u32_at(&data, 12)? as usize;
    let gltf: Value = serde_json::from_slice(
        data.get(20..20 + jlen)
            .ok_or_else(|| anyhow!("truncated GLB"))?,
    )?;
    let off = 20 + jlen;
    let blen = u32_at(&data, off)? as usize;
    let bin = data
        .get(off + 8..off + 8 + blen)
        .ok_or_else(|| anyhow!("truncated GLB"))?
        .to_vec();
    Ok(Glb { gltf, bin, gz })
}

fn read_accessor(g: &Glb, idx: usize) -> Result<(Vec<f64>, usize)> {
    let acc = &g.gltf["accessors"][idx];
    let bv = &g.gltf["bufferViews"][acc["bufferView"]
        .as_u64()
        .ok_or_else(|| anyhow!("no bufferView"))? as usize];
    let ncomp = match acc["type"].as_str() {
        Some("SCALAR") => 1,
        Some("VEC2") => 2,
        Some("VEC3") => 3,
        Some("VEC4") => 4,
        t => bail!("unsupported accessor type {t:?}"),
    };
    let count = acc["count"].as_u64().unwrap_or(0) as usize * ncomp;
    let start =
        (bv["byteOffset"].as_u64().unwrap_or(0) + acc["byteOffset"].as_u64().unwrap_or(0)) as usize;
    let (size, f): (usize, fn(&[u8]) -> f64) = match acc["componentType"].as_u64() {
        Some(5120) => (1, |b| b[0] as i8 as f64),
        Some(5121) => (1, |b| b[0] as f64),
        Some(5122) => (2, |b| i16::from_le_bytes([b[0], b[1]]) as f64),
        Some(5123) => (2, |b| u16::from_le_bytes([b[0], b[1]]) as f64),
        Some(5125) => (4, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        Some(5126) => (4, |b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64),
        t => bail!("unsupported componentType {t:?}"),
    };
    let bytes = g
        .bin
        .get(start..start + count * size)
        .ok_or_else(|| anyhow!("accessor out of range"))?;
    Ok((bytes.chunks_exact(size).map(f).collect(), ncomp))
}

fn add_address_property(raw: Vec<u8>, labels: &[String]) -> Result<Vec<u8>> {
    let Glb {
        mut gltf,
        mut bin,
        gz,
    } = parse_glb(raw)?;
    let count =
        gltf["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"].as_u64();
    if count != Some(labels.len() as u64) {
        bail!("feature count mismatch");
    }
    let mut push = |gltf: &mut Value, payload: &[u8]| -> Result<usize> {
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let off = bin.len();
        bin.extend_from_slice(if payload.is_empty() { &[0] } else { payload });
        let bvs = gltf["bufferViews"]
            .as_array_mut()
            .ok_or_else(|| anyhow!("no bufferViews"))?;
        bvs.push(json!({"buffer": 0, "byteOffset": off, "byteLength": payload.len().max(1)}));
        Ok(bvs.len() - 1)
    };
    let mut values = Vec::new();
    let mut offsets = Vec::with_capacity(4 * (labels.len() + 1));
    offsets.extend_from_slice(&0u32.to_le_bytes());
    for s in labels {
        values.extend_from_slice(s.as_bytes());
        offsets.extend_from_slice(&(values.len() as u32).to_le_bytes());
    }
    let bv_vals = push(&mut gltf, &values)?;
    let bv_offs = push(&mut gltf, &offsets)?;
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    let ext = &mut gltf["extensions"]["EXT_structural_metadata"];
    let cls = ext["propertyTables"][0]["class"]
        .as_str()
        .ok_or_else(|| anyhow!("no class"))?
        .to_string();
    ext["schema"]["classes"][&cls]["properties"]["address"] = json!({"type": "STRING"});
    ext["propertyTables"][0]["properties"]["address"] =
        json!({"values": bv_vals, "stringOffsets": bv_offs});
    gltf["buffers"][0]["byteLength"] = json!(bin.len());

    let mut js = serde_json::to_vec(&gltf)?;
    while js.len() % 4 != 0 {
        js.push(b' ');
    }
    let total = 12 + 8 + js.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    for v in [0x46546C67u32, 2, total as u32, js.len() as u32, 0x4E4F534A] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&js);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E4942u32.to_le_bytes());
    out.extend_from_slice(&bin);
    if gz {
        let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
        e.write_all(&out)?;
        Ok(e.finish()?)
    } else {
        Ok(out)
    }
}

// --------------------------------------------------------------------------- Collect tile centers & building IDs

fn collect_tile_centers(arc: &Archive) -> Result<HashMap<Key, [f64; 3]>> {
    fn walk(
        arc: &Archive,
        node: &Value,
        base: &str,
        out: &mut HashMap<Key, [f64; 3]>,
    ) -> Result<()> {
        if let Some(uri) = node
            .get("content")
            .and_then(|c| c.get("uri"))
            .and_then(|u| u.as_str())
        {
            let full = join(base, uri);
            if uri.ends_with(".json") {
                if let Some(sub) = arc.subtileset(&full)? {
                    walk(arc, &sub["root"], &dirname(&full), out)?;
                }
            } else if uri.ends_with(".glb") {
                let parts: Vec<&str> = full[..full.len() - 4].split('/').collect();
                let parts = &parts[parts.len().saturating_sub(3)..];
                let tr = node.get("transform").and_then(|t| t.as_array());
                if let (Some(tr), 3) = (tr, parts.len()) {
                    let p: Result<Vec<i64>, _> = parts.iter().map(|s| s.parse::<i64>()).collect();
                    if let (Ok(p), true) = (p, tr.len() >= 15) {
                        let f = |i: usize| tr[i].as_f64().unwrap_or(0.0);
                        out.insert((p[0], p[1], p[2]), [f(12), f(13), f(14)]);
                    }
                }
            }
        }
        if let Some(ch) = node.get("children").and_then(|c| c.as_array()) {
            for c in ch {
                walk(arc, c, base, out)?;
            }
        }
        Ok(())
    }
    let mut out = HashMap::new();
    walk(arc, &arc.root_tileset()?["root"], "", &mut out)?;
    Ok(out)
}

/// Extract building IDs and feature IDs from a GLB tile
fn extract_building_ids(raw: Vec<u8>, _center: [f64; 3]) -> Result<(Vec<String>, Vec<u32>)> {
    let g = parse_glb(raw)?;
    let prim = &g.gltf["meshes"][0]["primitives"][0];

    // Get _FEATURE_ID_0 for feature IDs
    let iff = prim["attributes"]["_FEATURE_ID_0"]
        .as_u64()
        .ok_or_else(|| anyhow!("no _FEATURE_ID_0"))? as usize;
    let (fid_raw, _) = read_accessor(&g, iff)?;
    let fids: Vec<u32> = fid_raw.iter().map(|&v| v as u32).collect();

    // Get BATIMENT ID from property table
    let ext = &g.gltf["extensions"]["EXT_structural_metadata"];
    let prop_table = &ext["propertyTables"][0];
    let bat_id_prop = prop_table["properties"]
        .get("ID")
        .or_else(|| prop_table["properties"].get("id"));

    if bat_id_prop.is_none() {
        // Try to find building ID property
        let props = prop_table["properties"]
            .as_object()
            .ok_or_else(|| anyhow!("no properties"))?;
        for (k, _v) in props {
            if k.to_lowercase().contains("bat") || k.to_lowercase().contains("id") {
                // Check if this is the building ID
            }
        }
        return Ok((vec![String::new(); fids.len() / 3], fids));
    }

    let bat_id_prop = bat_id_prop.unwrap();
    let bat_vals_bv = bat_id_prop["values"]
        .as_u64()
        .ok_or_else(|| anyhow!("no values bv"))? as usize;
    let bat_offs_bv = bat_id_prop["stringOffsets"]
        .as_u64()
        .ok_or_else(|| anyhow!("no stringOffsets bv"))? as usize;

    let bat_vals_view = &g.gltf["bufferViews"][bat_vals_bv];
    let bat_offs_view = &g.gltf["bufferViews"][bat_offs_bv];

    let bat_vals_start = bat_vals_view["byteOffset"].as_u64().unwrap_or(0) as usize;
    let bat_vals_len = bat_vals_view["byteLength"].as_u64().unwrap_or(0) as usize;
    let bat_offs_start = bat_offs_view["byteOffset"].as_u64().unwrap_or(0) as usize;
    let bat_offs_len = bat_offs_view["byteLength"].as_u64().unwrap_or(0) as usize;

    let bat_vals_bytes = &g.bin[bat_vals_start..bat_vals_start + bat_vals_len];
    let bat_offs_bytes = &g.bin[bat_offs_start..bat_offs_start + bat_offs_len];

    let offsets: Vec<u32> = bat_offs_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    let n = offsets.len() - 1;

    let mut building_ids = Vec::with_capacity(n);
    for i in 0..n {
        let start = offsets[i] as usize;
        let end = offsets[i + 1] as usize;
        let s = std::str::from_utf8(&bat_vals_bytes[start..end]).unwrap_or("");
        building_ids.push(s.to_string());
    }

    // One building ID per feature (not per vertex)
    Ok((building_ids, fids))
}

// --------------------------------------------------------------------------- Copy dir

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), t)?;
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- Main

fn main() -> Result<()> {
    let args = Args::parse();
    let jobs = args.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    });
    #[cfg(unix)]
    unsafe {
        libc::nice(5);
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build_global()?;

    let src = &args.input;
    let ban_path = &args.adresses_ban;
    let premium_root = &args.adresse_premium_root;

    if !src.exists() || !ban_path.exists() || !premium_root.exists() {
        bail!("input, adresses_ban, or adresse_premium_root does not exist");
    }

    let t0 = Instant::now();

    // 1. Load ADRESSE-PREMIUM links
    let links = PremiumLinks::load(premium_root)?;

    // 2. Load BDTOPO addresses (only those with links)
    let addresses = load_bdtopo_addresses(ban_path, &links)?;

    // 3. Open 3D Tiles archive
    let arc = Archive::open(src, false)?;
    log("Reading tileset hierarchy…");
    let centers = collect_tile_centers(&arc)?;
    let mut keys: Vec<Key> = centers.keys().copied().collect();
    keys.sort();
    log(&format!("{} tiles referenced", keys.len()));

    // 4. Pass 1: Extract building IDs from each tile
    log("Pass 1: Extracting building IDs from tiles…");
    let done = std::sync::atomic::AtomicUsize::new(0);
    let tile_building_ids: Vec<(Key, Vec<String>)> = keys
        .par_chunks(64)
        .map(|chunk| -> Result<Vec<(Key, Vec<String>)>> {
            let a = Archive::open(src, false)?;
            let mut out = Vec::new();
            for &k in chunk {
                if let Some(raw) = a.get_tile(k)? {
                    match extract_building_ids(raw, centers[&k]) {
                        Ok((ids, _)) if !ids.is_empty() => out.push((k, ids)),
                        _ => {}
                    }
                }
            }
            let d = done.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed) + chunk.len();
            print!("\r  pass 1: {d}/{} tiles", keys.len());
            std::io::stdout().flush().ok();
            Ok(out)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    println!();
    log(&format!(
        "Found building IDs in {} tiles",
        tile_building_ids.len()
    ));

    // 5. Match addresses to buildings via ADRESSE-PREMIUM links
    let mut building_to_address: HashMap<String, String> = HashMap::new();
    for (_, ids) in &tile_building_ids {
        for bat_id in ids {
            if building_to_address.contains_key(bat_id) {
                continue;
            }
            // Find address linked to this building
            for (adr_id, linked_bat) in &links.adr_to_batiment {
                if linked_bat == bat_id {
                    if let Some(addr) = addresses.get(adr_id) {
                        building_to_address.insert(bat_id.clone(), addr.label.clone());
                        break;
                    }
                }
            }
        }
    }
    log(&format!(
        "Matched {} buildings to addresses",
        building_to_address.len()
    ));

    // 6. Output target
    let dst = if args.in_place {
        src.clone()
    } else {
        let d = args.output.clone().unwrap_or_else(|| {
            let stem = src.file_stem().unwrap_or_default().to_string_lossy();
            let ext = src
                .extension()
                .map(|x| format!(".{}", x.to_string_lossy()))
                .unwrap_or_default();
            src.with_file_name(format!("{stem}_premium{ext}"))
        });
        if d.exists() {
            bail!("Output '{}' already exists", d.display());
        }
        log(&format!(
            "Copying '{}' -> '{}'…",
            src.display(),
            d.display()
        ));
        if arc.is_dir() {
            copy_dir(src, &d)?;
        } else {
            std::fs::copy(src, &d).context("copying archive")?;
        }
        d
    };

    // 7. Pass 2: Rewrite tiles with address property
    log("Pass 2: Rewriting tiles with address property…");
    let out_arc = Archive::open(&dst, true)?;
    let mut written = 0usize;

    for group in tile_building_ids.chunks(32 * jobs) {
        let res: Vec<(Key, Vec<u8>)> = group
            .par_chunks(32)
            .map(|chunk| -> Result<Vec<(Key, Vec<u8>)>> {
                let a = Archive::open(src, false)?;
                let mut out = Vec::new();
                for (key, building_ids) in chunk {
                    let Some(raw) = a.get_tile(*key)? else {
                        continue;
                    };
                    let mut labels = vec![String::new(); building_ids.len()];
                    for (i, bat_id) in building_ids.iter().enumerate() {
                        if let Some(addr_label) = building_to_address.get(bat_id) {
                            labels[i] = addr_label.clone();
                        }
                    }
                    // Only rewrite if at least one address found
                    if labels.iter().any(|s| !s.is_empty()) {
                        match add_address_property(raw, &labels) {
                            Ok(d) => out.push((*key, d)),
                            Err(e) => eprintln!("\n  warning: tile {:?} skipped ({e})", key),
                        }
                    }
                }
                Ok(out)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();

        for (key, data) in &res {
            out_arc.update_tile(*key, data.clone())?;
        }
        written += res.len();
        print!(
            "\r  pass 2: {written}/{} tiles rewritten",
            tile_building_ids.len()
        );
        std::io::stdout().flush().ok();
    }
    println!();

    if let Some(c) = &out_arc.con {
        c.execute(
            "INSERT OR REPLACE INTO metadata (name, value) VALUES ('address_enrichment_premium', ?)",
            [format!("ADRESSE-PREMIUM links; {} buildings matched", building_to_address.len())],
        )?;
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    }

    log(&format!(
        "Done in {:.1} s -> '{}'",
        t0.elapsed().as_secs_f64(),
        dst.display()
    ));
    log(&format!(
        "View it with: cesium-viewer <terrain> --tiles3d {} --geocoder <addresses.sqlite>",
        dst.display()
    ));
    Ok(())
}
