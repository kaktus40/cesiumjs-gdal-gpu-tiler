//! Optional BAN-PLUS `Lien_Adresse-Parcelle` joiner attaching cadastral parcel `wkb`
//! polygons to matching postal addresses (`id_adr` <-> `idu`).

use crate::readers::{ext_of, rglob, to_strings};
use crate::schema::{find_col, log};
use anyhow::{anyhow, bail, Context, Result};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Discover `lien_adresse-parcelle*` link files under `inputs`.
fn discover_ban_plus_links(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for p in inputs {
        if !p.exists() {
            bail!("--ban-plus '{}' does not exist", p.display());
        }
        if p.is_dir() {
            let mut all = Vec::new();
            rglob(p, &mut all)?;
            let mut sel: Vec<_> = all
                .into_iter()
                .filter(|f| {
                    let name = f
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase();
                    name.starts_with("lien_adresse-parcelle")
                        && matches!(
                            ext_of(f).as_str(),
                            "shp" | "parquet" | "csv" | "fgb" | "gpkg"
                        )
                })
                .collect();
            sel.sort();
            files.extend(sel);
        } else {
            files.push(p.clone());
        }
    }
    Ok(files)
}

/// Load `ID_ADR <-> IDU` links from `inputs` into `join_db`, update `main.addresses.wkb`
/// from `join_db.tmp_parcel_wkb`, and clean up `join_tmp`.
///
/// Called by `main()` after all address & parcel files have been ingested.
pub(crate) fn apply_ban_plus(
    con: &mut Connection,
    inputs: &[PathBuf],
    join_tmp: &Path,
    batch_rows: usize,
) -> Result<()> {
    let link_files = discover_ban_plus_links(inputs)?;
    if link_files.is_empty() {
        log("Warning: --ban-plus found no Lien_Adresse-Parcelle files; skipping parcel join.");
        con.execute_batch("DETACH DATABASE join_db;")?;
        let _ = std::fs::remove_file(join_tmp);
        return Ok(());
    }
    log(&format!(
        "Joining BAN-PLUS Adresse<->Parcelle links ({} files)…",
        link_files.len()
    ));
    let prepared: Vec<Result<(PathBuf, PathBuf, bool)>> = link_files
        .par_iter()
        .enumerate()
        .map(|(idx, f)| {
            let ext = ext_of(f);
            if ext == "csv" || ext == "parquet" {
                Ok((f.clone(), f.clone(), false))
            } else {
                let tmp_pq = std::env::temp_dir().join(format!(
                    "ban_plus_link_{}_{idx}.parquet",
                    std::process::id()
                ));
                let status = std::process::Command::new("ogr2ogr")
                    .args(["-f", "Parquet", "-select", "ID_ADR,IDU"])
                    .arg(&tmp_pq)
                    .arg(f)
                    .status()
                    .with_context(|| format!("Failed to invoke ogr2ogr on '{}'", f.display()))?;
                if !status.success() {
                    let _ = std::fs::remove_file(&tmp_pq);
                    bail!("ogr2ogr failed on '{}'", f.display());
                }
                Ok((f.clone(), tmp_pq, true))
            }
        })
        .collect();
    let mut link_count = 0usize;
    for item in prepared {
        let (orig, pq_path, cleanup) = item?;
        let ext = ext_of(&orig);
        let mut insert_pair = |pairs: &[(String, String)]| -> Result<()> {
            let tx = con.transaction()?;
            {
                let mut st =
                    tx.prepare_cached("INSERT INTO join_db.tmp_adr_parcel VALUES (?,?)")?;
                for (id_adr, idu) in pairs {
                    st.execute(params![id_adr, idu])?;
                }
            }
            tx.commit()?;
            link_count += pairs.len();
            Ok(())
        };
        if ext == "csv" {
            let mut rdr = csv::ReaderBuilder::new().flexible(true).from_path(&orig)?;
            let names: Vec<String> = rdr.headers()?.iter().map(|s| s.to_string()).collect();
            let i_adr = find_col(&names, &["id_adr", "cle_interop"])
                .and_then(|c| names.iter().position(|n| n == &c))
                .ok_or_else(|| anyhow!("Missing ID_ADR column in '{}'", orig.display()))?;
            let i_idu = find_col(&names, &["idu", "id_parc"])
                .and_then(|c| names.iter().position(|n| n == &c))
                .ok_or_else(|| anyhow!("Missing IDU column in '{}'", orig.display()))?;
            let mut buf = Vec::with_capacity(batch_rows.min(50_000));
            for rec in rdr.records() {
                let rec = rec?;
                if let (Some(a), Some(u)) = (
                    rec.get(i_adr).filter(|s| !s.is_empty()),
                    rec.get(i_idu).filter(|s| !s.is_empty()),
                ) {
                    buf.push((a.to_string(), u.to_string()));
                    if buf.len() >= 50_000 {
                        insert_pair(&buf)?;
                        buf.clear();
                    }
                }
            }
            if !buf.is_empty() {
                insert_pair(&buf)?;
            }
        } else {
            let b = ParquetRecordBatchReaderBuilder::try_new(File::open(&pq_path)?)?;
            let names: Vec<String> = b
                .schema()
                .fields()
                .iter()
                .map(|fld| fld.name().clone())
                .collect();
            let c_adr = find_col(&names, &["id_adr", "cle_interop"])
                .ok_or_else(|| anyhow!("Missing ID_ADR column in '{}'", orig.display()))?;
            let c_idu = find_col(&names, &["idu", "id_parc"])
                .ok_or_else(|| anyhow!("Missing IDU column in '{}'", orig.display()))?;
            let reader = b.with_batch_size(batch_rows).build()?;
            for rb in reader {
                let rb = rb?;
                let adrs = to_strings(rb.column_by_name(&c_adr).unwrap())?;
                let idus = to_strings(rb.column_by_name(&c_idu).unwrap())?;
                let pairs: Vec<(String, String)> = adrs
                    .into_iter()
                    .zip(idus)
                    .filter_map(|(a, u)| match (a, u) {
                        (Some(a), Some(u)) if !a.is_empty() && !u.is_empty() => Some((a, u)),
                        _ => None,
                    })
                    .collect();
                if !pairs.is_empty() {
                    insert_pair(&pairs)?;
                }
            }
            if cleanup {
                let _ = std::fs::remove_file(&pq_path);
            }
        }
    }
    log(&format!(
        "Loaded {link_count} Adresse<->Parcelle links; attaching polygons…"
    ));
    con.execute_batch(
        "CREATE INDEX join_db.idx_tmp_adr_parcel ON tmp_adr_parcel(id_adr);
         UPDATE main.addresses AS a
         SET wkb = p.wkb
         FROM join_db.tmp_adr_key k
         JOIN join_db.tmp_adr_parcel l ON l.id_adr = k.id_adr
         JOIN join_db.tmp_parcel_wkb p ON p.idu = l.idu
         WHERE a.id = k.id AND a.wkb IS NULL;",
    )?;
    let updated = con.changes();
    con.execute_batch("DETACH DATABASE join_db;")?;
    let _ = std::fs::remove_file(join_tmp);
    log(&format!("Attached parcel polygons to {updated} addresses."));
    Ok(())
}
