//! Consolidate or filter IGN PARCELLAIRE-EXPRESS departmental shapefiles
//! (`PARCELLE.SHP` / `BATIMENT.SHP`) so they can be fed directly to
//! `cesium-tiler build-cadastre` or converted to a single EPSG:4326 GeoPackage/GeoParquet.

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Copy, Clone, ValueEnum)]
enum Mode {
    /// Create a flat directory of symlinks to each department's shapefile set (0 extra disk)
    Symlinks,
    /// Merge selected departments into a single EPSG:4326 GeoPackage via ogr2ogr
    Gpkg,
    /// Merge selected departments into a single EPSG:4326 GeoParquet via ogr2ogr
    Parquet,
}

#[derive(Parser)]
#[command(
    name = "prep-parcellaire",
    about = "Prepare IGN PARCELLAIRE-EXPRESS departmental shapefiles for cesium-tiler build-cadastre."
)]
struct Args {
    /// Root folder containing extracted PARCELLAIRE-EXPRESS_* directories
    #[arg(short, long)]
    input: PathBuf,
    /// Output directory (for --mode symlinks) or output file (.gpkg / .parquet)
    #[arg(short, long)]
    output: PathBuf,
    /// Optional comma-separated department codes to keep (e.g. 05,73,74 or 005,073)
    #[arg(long)]
    dept: Option<String>,
    /// Layer name inside each shapefile directory (default: PARCELLE)
    #[arg(long, default_value = "PARCELLE")]
    layer: String,
    /// Output mode
    #[arg(long, value_enum, default_value_t = Mode::Symlinks)]
    mode: Mode,
    /// Parallel workers for ogr2ogr conversion
    #[arg(short = 'j', long)]
    jobs: Option<usize>,
}

fn log(msg: &str) {
    println!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S"));
}

fn normalize_dept(raw: &str) -> String {
    let t = raw.trim().to_ascii_uppercase();
    if t.len() == 2 {
        format!("0{t}")
    } else {
        t
    }
}

fn extract_dept_from_path(p: &Path) -> Option<String> {
    for comp in p.components() {
        let s = comp.as_os_str().to_string_lossy().to_ascii_uppercase();
        if let Some((_, rest)) = s.split_once("_D") {
            let code: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if code.len() == 3 {
                return Some(code);
            }
        }
    }
    None
}

fn find_shapefiles(dir: &Path, target_stem: &str, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            find_shapefiles(&p, target_stem, out)?;
        } else if p
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("shp"))
            && p.file_stem()
                .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(target_stem))
        {
            out.push(p);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    if !args.input.is_dir() {
        bail!("Input '{}' is not a directory", args.input.display());
    }
    if let Some(j) = args.jobs {
        rayon::ThreadPoolBuilder::new()
            .num_threads(j.max(1))
            .build_global()?;
    }

    let wanted_depts: Option<HashSet<String>> = args.dept.as_ref().map(|s| {
        s.split(',')
            .filter(|x| !x.trim().is_empty())
            .map(normalize_dept)
            .collect()
    });

    let mut shps = Vec::new();
    find_shapefiles(&args.input, &args.layer, &mut shps)?;
    shps.sort();

    let selected: Vec<(String, PathBuf)> = shps
        .into_iter()
        .filter_map(|p| {
            let dept = extract_dept_from_path(&p).unwrap_or_else(|| "UNK".to_string());
            if let Some(ref set) = wanted_depts {
                if !set.contains(&dept) {
                    return None;
                }
            }
            Some((dept, p))
        })
        .collect();

    if selected.is_empty() {
        bail!(
            "No '{}.SHP' files matched in '{}'",
            args.layer,
            args.input.display()
        );
    }
    log(&format!(
        "Matched {} departmental {}.SHP file(s).",
        selected.len(),
        args.layer
    ));

    match args.mode {
        Mode::Symlinks => {
            std::fs::create_dir_all(&args.output)?;
            let mut linked = 0usize;
            for (idx, (dept, shp)) in selected.iter().enumerate() {
                let stem = shp
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("PARCELLE");
                let parent = shp.parent().unwrap_or_else(|| Path::new("."));
                let out_stem = format!("{stem}_D{dept}_{idx:03}");
                for entry in std::fs::read_dir(parent)? {
                    let src = entry?.path();
                    if src
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case(stem))
                    {
                        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("");
                        let dst = args.output.join(format!("{out_stem}.{ext}"));
                        if dst.exists() || dst.is_symlink() {
                            let _ = std::fs::remove_file(&dst);
                        }
                        let abs_src = std::fs::canonicalize(&src).unwrap_or(src);
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&abs_src, &dst)?;
                        #[cfg(not(unix))]
                        std::fs::copy(&abs_src, &dst)?;
                    }
                }
                linked += 1;
            }
            log(&format!(
                "Created {linked} symlinked shapefile set(s) in '{}'. Run: cesium-tiler build-cadastre -i {} -o output/cadastre.sqlite",
                args.output.display(),
                args.output.display()
            ));
        }
        Mode::Gpkg | Mode::Parquet => {
            let tmp_dir =
                std::env::temp_dir().join(format!("prep_parcellaire_{}", std::process::id()));
            std::fs::create_dir_all(&tmp_dir)?;
            let parts: Vec<PathBuf> = selected
                .par_iter()
                .map(|(dept, shp)| -> Result<PathBuf> {
                    let part = tmp_dir.join(format!("d{dept}.gpkg"));
                    let st = Command::new("ogr2ogr")
                        .args([
                            "-f",
                            "GPKG",
                            "-t_srs",
                            "EPSG:4326",
                            "-nlt",
                            "PROMOTE_TO_MULTI",
                            "-nln",
                            "parcelles",
                        ])
                        .arg(&part)
                        .arg(shp)
                        .status()
                        .context("Failed to execute ogr2ogr")?;
                    if !st.success() {
                        bail!("ogr2ogr failed on {}", shp.display());
                    }
                    Ok(part)
                })
                .collect::<Result<Vec<_>>>()?;

            if let Some(p) = args.output.parent() {
                std::fs::create_dir_all(p)?;
            }
            if args.output.exists() {
                std::fs::remove_file(&args.output)?;
            }

            let merged_gpkg = match args.mode {
                Mode::Gpkg => args.output.clone(),
                Mode::Parquet => tmp_dir.join("merged.gpkg"),
                Mode::Symlinks => unreachable!(),
            };
            for (i, part) in parts.iter().enumerate() {
                let mut cmd = Command::new("ogr2ogr");
                cmd.args(["-f", "GPKG"]);
                if i > 0 {
                    cmd.args(["-update", "-append"]);
                }
                cmd.arg(&merged_gpkg).arg(part);
                let st = cmd.status()?;
                if !st.success() {
                    bail!("ogr2ogr merge failed on {}", part.display());
                }
            }
            if matches!(args.mode, Mode::Parquet) {
                let st = Command::new("ogr2ogr")
                    .args(["-f", "Parquet", "-lco", "COMPRESSION=ZSTD"])
                    .arg(&args.output)
                    .arg(&merged_gpkg)
                    .status()?;
                if !st.success() {
                    bail!("ogr2ogr Parquet conversion failed");
                }
            }
            let _ = std::fs::remove_dir_all(&tmp_dir);
            log(&format!(
                "Merged {} departments -> '{}'",
                parts.len(),
                args.output.display()
            ));
        }
    }
    Ok(())
}
