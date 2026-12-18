//! GeoPackage (`.gpkg`) multi-layer discovery and safe FlatGeoBuf extraction.
//!
//! Role in the pipeline: `cesium-tiler` links `rusqlite` with `bundled` SQLite,
//! whose `sqlite3_*` symbols can collide with system `libspatialite` if GDAL's
//! `GPKG` driver is invoked in-process via `GDALOpenEx`. This module delegates
//! `.gpkg` layer discovery (`ogrinfo`) and optional WGS84 reprojection
//! (`ogr2ogr -f FlatGeoBuf`) to the out-of-process GDAL CLI tools, returning
//! temporary `.fgb` files with an RAII [`TempDirGuard`] so callers (`tiles3d`,
//! `vector_pyramid`) can stream every geometry layer in parallel with full
//! R-tree spatial indexing and `EXT_structural_metadata` attribute retention.

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic sequence counter for unique temporary GPKG extraction directories.
static GPKG_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII guard that removes a temporary directory and all extracted `.fgb` files
/// when dropped.
#[derive(Debug)]
pub struct TempDirGuard(PathBuf);

impl TempDirGuard {
    /// Create a fresh unique temporary directory under `std::env::temp_dir()`.
    pub fn new(prefix: &str) -> Result<Self> {
        let seq = GPKG_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{seq}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create temp directory '{}'", dir.display()))?;
        Ok(Self(dir))
    }

    /// Return the path to the temporary directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Return `true` when `path` has a `.gpkg` extension (case-insensitive).
pub fn is_gpkg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gpkg"))
}

/// Discover all geometry-bearing layer names inside a GeoPackage via `ogrinfo`.
///
/// Non-spatial attribute tables (`(None)`) are excluded.
pub fn list_gpkg_layers(path: &Path) -> Result<Vec<String>> {
    let info = Command::new("ogrinfo")
        .args(["-ro", "-so"])
        .arg(path)
        .output()
        .with_context(|| format!("Failed to invoke ogrinfo on '{}'", path.display()))?;
    if !info.status.success() {
        let stderr = String::from_utf8_lossy(&info.stderr);
        bail!("ogrinfo failed on '{}': {}", path.display(), stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&info.stdout);
    Ok(parse_ogrinfo_layers(&stdout))
}

/// Parse `ogrinfo -ro -so` stdout lines into geometry-bearing layer names.
pub fn parse_ogrinfo_layers(stdout: &str) -> Vec<String> {
    let mut layers = Vec::new();
    for line in stdout.lines() {
        if !line.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some((_, rest)) = line.split_once(": ") else {
            continue;
        };
        let (lname, geom) = match rest.rsplit_once(" (") {
            Some((n, g)) => (n.trim(), g.trim_end_matches(')').trim()),
            None => (rest.trim(), ""),
        };
        if geom.eq_ignore_ascii_case("None") || lname.is_empty() {
            continue;
        }
        layers.push(lname.to_string());
    }
    layers
}

/// Sanitize a layer name into a safe filename stem while preserving layer-kind
/// keywords (e.g. `batiment`, `vegetation`, `pylone`).
fn sanitize_layer_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract selected geometry layers from a `.gpkg` into temporary `.fgb` files.
///
/// When `layer_filter` returns `true` for a layer name, that layer is exported
/// in parallel via `ogr2ogr -f FlatGeoBuf` (optionally reprojected to
/// `EPSG:4326` when `reproject_4326` is `true`). Each output file is named
/// `<layer_name>.fgb` inside the returned [`TempDirGuard`].
pub fn extract_gpkg_layers_to_fgb<F>(
    path: &Path,
    reproject_4326: bool,
    layer_filter: F,
) -> Result<(TempDirGuard, Vec<(String, PathBuf)>)>
where
    F: Fn(&str) -> bool,
{
    let all_layers = list_gpkg_layers(path)?;
    let selected: Vec<String> = all_layers.into_iter().filter(|l| layer_filter(l)).collect();
    let guard = TempDirGuard::new("ct_gpkg")?;
    if selected.is_empty() {
        return Ok((guard, Vec::new()));
    }

    let converted: Vec<Result<(String, PathBuf)>> = selected
        .into_par_iter()
        .enumerate()
        .map(|(idx, lname)| {
            let safe = sanitize_layer_filename(&lname);
            // Keep the layer name as the filename stem so LayerKind::from_path works directly.
            let out_fgb = if idx == 0 {
                guard.path().join(format!("{safe}.fgb"))
            } else {
                guard.path().join(format!("{safe}__{idx}.fgb"))
            };
            let mut cmd = Command::new("ogr2ogr");
            cmd.args(["-f", "FlatGeoBuf"]);
            if reproject_4326 {
                cmd.args(["-t_srs", "EPSG:4326"]);
            }
            cmd.arg(&out_fgb).arg(path).arg(&lname);
            let output = cmd.output().with_context(|| {
                format!(
                    "Failed to invoke ogr2ogr on '{}' (layer '{lname}')",
                    path.display()
                )
            })?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "ogr2ogr failed on '{}' (layer '{lname}'): {}",
                    path.display(),
                    stderr.trim()
                );
            }
            Ok((lname, out_fgb))
        })
        .collect();

    let mut out = Vec::with_capacity(converted.len());
    for item in converted {
        out.push(item?);
    }
    Ok((guard, out))
}

#[cfg(test)]
mod tests {
    use super::parse_ogrinfo_layers;

    #[test]
    fn parses_ogrinfo_geometry_and_skips_none_tables() {
        let sample = "\
INFO: Open of `city.gpkg'\n\
      using driver `GPKG' successful.\n\
1: batiment (3D Multi Polygon)\n\
2: vegetation (Polygon)\n\
3: metadata_extra (None)\n\
4: pylone (Point)\n";
        let layers = parse_ogrinfo_layers(sample);
        assert_eq!(layers, vec!["batiment", "vegetation", "pylone"]);
    }
}
