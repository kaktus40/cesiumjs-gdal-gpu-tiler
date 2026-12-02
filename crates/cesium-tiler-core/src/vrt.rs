//! Automatic systematic VRT preparation via native `libgdal` (`GDALBuildVRT` & `GDALWarp`).
//!
//! Used by both [`crate::pyramid::build_pyramid`] (DEMs) and [`crate::imagery::build_imagery_pyramid`]
//! (orthoimagery via [`prepare_systematic_imagery_vrt`]):
//! 1. Recursively discovers all GDAL rasters (`.tif`, `.tiff`, `.asc`, `.img`, `.hgt`, `.bil`,
//!    `.dem`, `.jp2`) and deduplicates overlapping border filenames.
//! 2. Detects each file's CRS in $O(\text{dirs} \times \text{CRS zones})$ time using explicit
//!    `--source-srs`, embedded SRS, and canonical filename hints (`LA93`, `UTM20/21/22/38S/40S`,
//!    etc.) — safely separating multi-CRS territories even inside a single flat directory!
//! 3. Passes `-allow_projection_difference` + canonical `-a_srs` within each homogeneous CRS group
//!    so legacy rasters missing an embedded SRS merge seamlessly with newer vintages, and adds
//!    `-addalpha` on leaf imagery VRTs so empty gaps (oceans, foreign borders) stay transparent.
//! 4. Builds hierarchical 500-tile chunk VRTs (recording tight per-chunk `EPSG:4326` bounding boxes
//!    to skip empty ocean super-tiles) and emits native-CRS `zone_XX.vrt` files so readers never
//!    hit GDAL `VRTWarpedDataset` proxy-pool evictions.

use crate::gdal_io::{ensure_gdal_registered, DemMetadata};
use crate::tiling::GeoBounds;
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use std::collections::{BTreeMap, HashSet};
use std::ffi::{c_char, c_int, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;

const CHUNK_SIZE_TILES: usize = 500;

/// Supported raster file extensions for recursive directory discovery.
const RASTER_EXTS: &[&str] = &["tif", "tiff", "asc", "img", "hgt", "bil", "dem", "jp2"];

/// Result of systematic VRT preparation.
#[derive(Debug, Clone)]
pub struct PreparedVrt {
    /// Path to the generated (or normalized) unified VRT file.
    pub vrt_path: PathBuf,
    /// Number of raw raster files discovered before deduplication.
    pub discovered_files: usize,
    /// Number of unique raster files included in the VRT.
    pub unique_files: usize,
    /// Distinct CRS identifiers found across the inputs.
    pub srs_groups: Vec<String>,
    /// Geographic bounding boxes (EPSG:4326) of each CRS zone / input extent
    /// used to skip empty oceans between disjoint territories.
    pub active_bounds_4326: Vec<GeoBounds>,
    /// Native-CRS per-zone VRTs `(path, bounds_4326)` ordered coarsest -> finest.
    /// Reading these directly bypasses nested `VRTWarpedDataset` proxy-pool eviction in GDAL!
    pub zone_vrts: Vec<(PathBuf, GeoBounds)>,
    /// Effective SRS override to pass to `DemMetadata::open_with_srs` (always `None` once embedded in VRT).
    pub effective_srs: Option<String>,
}

fn is_raster_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lc = ext.to_ascii_lowercase();
            RASTER_EXTS.contains(&lc.as_str())
        })
        .unwrap_or(false)
}

fn is_vrt_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("vrt"))
        .unwrap_or(false)
}

fn collect_rasters_recursive(
    dir: &Path,
    rasters: &mut Vec<PathBuf>,
    vrts: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("Failed to read directory '{}'", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let p = entry.path();
        if p.is_dir() {
            // Skip hidden/internal working directories
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            collect_rasters_recursive(&p, rasters, vrts)?;
        } else if is_raster_ext(&p) {
            rasters.push(p);
        } else if is_vrt_ext(&p) {
            vrts.push(p);
        }
    }
    Ok(())
}

/// Infer a known projected EPSG code from file or parent directory name when an input raster
/// lacks an embedded CRS (fallback before `--source-srs`).
pub fn infer_srs_from_path(path: &Path) -> Option<&'static str> {
    let s = path.to_string_lossy().to_ascii_uppercase();
    if s.contains("LAMB93") || s.contains("LA93") || s.contains("L93") {
        Some("EPSG:2154")
    } else if s.contains("RGFG95") || s.contains("UTM22") || s.contains("U22N") {
        Some("EPSG:2972")
    } else if s.contains("RGM04")
        || s.contains("UTM38S")
        || s.contains("U38S")
        || s.contains("MAYO")
    {
        Some("EPSG:4471")
    } else if s.contains("RGR92")
        || s.contains("UTM40S")
        || s.contains("U40S")
        || s.contains("REUN")
    {
        Some("EPSG:2975")
    } else if s.contains("RGSPM06")
        || s.contains("UTM21")
        || s.contains("U21N")
        || s.contains("STPM")
    {
        Some("EPSG:4467")
    } else if s.contains("RGAF09")
        || s.contains("UTM20")
        || s.contains("U20N")
        || s.contains("GUAD")
        || s.contains("MART")
    {
        Some("EPSG:5490")
    } else if s.contains("RGWF96") || s.contains("UTM01S") || s.contains("U01S") {
        Some("EPSG:32701")
    } else if s.contains("WGS84") || s.contains("EPSG4326") {
        Some("EPSG:4326")
    } else {
        None
    }
}

/// Probe embedded SRS and NoData value of one raster file quickly via GDAL.
fn probe_file_srs_and_nodata(path: &Path) -> Result<(Option<String>, Option<f64>, f64)> {
    ensure_gdal_registered();
    let c_path = CString::new(
        path.to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 path '{}'", path.display()))?,
    )?;
    let ds = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
    if ds.is_null() {
        return Err(anyhow!(
            "GDALOpen failed while probing '{}'",
            path.display()
        ));
    }

    let proj_ptr = unsafe { sys::GDALGetProjectionRef(ds) };
    let embedded = if proj_ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(proj_ptr).to_string_lossy().into_owned() }
    };

    let mut gt = [0.0_f64; 6];
    let px_res = if unsafe { sys::GDALGetGeoTransform(ds, gt.as_mut_ptr()) } == sys::CPLErr::CE_None
    {
        gt[1].abs().min(gt[5].abs())
    } else {
        1.0
    };

    let band = unsafe { sys::GDALGetRasterBand(ds, 1) };
    let nodata = if !band.is_null() {
        let mut has_nd: c_int = 0;
        let v = unsafe { sys::GDALGetRasterNoDataValue(band, &mut has_nd) };
        if has_nd != 0 {
            Some(v)
        } else {
            None
        }
    } else {
        None
    };

    let srs_norm = if !embedded.is_empty() {
        // Normalize to EPSG:XXXX when GDAL recognizes it, else keep WKT
        let h = unsafe { sys::OSRNewSpatialReference(CString::new(embedded.as_str())?.as_ptr()) };
        let res = if !h.is_null() {
            unsafe {
                sys::OSRAutoIdentifyEPSG(h);
                let auth_name = sys::OSRGetAuthorityName(h, ptr::null());
                let auth_code = sys::OSRGetAuthorityCode(h, ptr::null());
                let out = if !auth_name.is_null() && !auth_code.is_null() {
                    format!(
                        "{}:{}",
                        CStr::from_ptr(auth_name).to_string_lossy(),
                        CStr::from_ptr(auth_code).to_string_lossy()
                    )
                } else {
                    embedded.clone()
                };
                sys::OSRDestroySpatialReference(h);
                out
            }
        } else {
            embedded
        };
        Some(res)
    } else {
        None
    };

    unsafe {
        sys::GDALClose(ds);
    }

    Ok((srs_norm, nodata, px_res))
}

/// Call native `GDALBuildVRT` with a list of source paths and CLI-style option strings.
fn run_gdal_build_vrt(dest_vrt: &Path, sources: &[PathBuf], options: &[String]) -> Result<()> {
    ensure_gdal_registered();
    if let Some(parent) = dest_vrt.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let c_dest = CString::new(
        dest_vrt
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 dest VRT path"))?,
    )?;

    let c_sources: Vec<CString> = sources
        .iter()
        .map(|p| {
            CString::new(
                p.to_str()
                    .ok_or_else(|| anyhow!("Non-UTF8 source path '{}'", p.display()))?,
            )
            .map_err(Into::into)
        })
        .collect::<Result<Vec<_>>>()?;
    let src_ptrs: Vec<*const c_char> = c_sources.iter().map(|s| s.as_ptr()).collect();

    let c_opts: Vec<CString> = options
        .iter()
        .map(|s| CString::new(s.as_str()).map_err(Into::into))
        .collect::<Result<Vec<_>>>()?;
    let mut opt_ptrs: Vec<*mut c_char> = c_opts.iter().map(|s| s.as_ptr() as *mut c_char).collect();
    opt_ptrs.push(ptr::null_mut());

    let vrt_opts = unsafe { sys::GDALBuildVRTOptionsNew(opt_ptrs.as_mut_ptr(), ptr::null_mut()) };
    if vrt_opts.is_null() {
        return Err(anyhow!("GDALBuildVRTOptionsNew returned null"));
    }

    let mut usage_err: c_int = 0;
    let ds = unsafe {
        sys::GDALBuildVRT(
            c_dest.as_ptr(),
            src_ptrs.len() as c_int,
            ptr::null_mut(),
            src_ptrs.as_ptr(),
            vrt_opts,
            &mut usage_err,
        )
    };
    unsafe {
        sys::GDALBuildVRTOptionsFree(vrt_opts);
    }

    if ds.is_null() || usage_err != 0 {
        return Err(anyhow!(
            "GDALBuildVRT failed for '{}' (usage_err={usage_err})",
            dest_vrt.display()
        ));
    }

    unsafe {
        sys::GDALClose(ds);
    }
    Ok(())
}

/// Call native `GDALWarp` to create a lightweight virtual reprojected VRT in `EPSG:4326`.
fn run_gdal_warp_vrt(
    dest_vrt: &Path,
    src_vrt: &Path,
    src_srs: &str,
    nodata: Option<f64>,
) -> Result<()> {
    ensure_gdal_registered();
    let c_src = CString::new(
        src_vrt
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 src VRT path"))?,
    )?;
    let src_ds = unsafe { sys::GDALOpen(c_src.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
    if src_ds.is_null() {
        return Err(anyhow!("GDALOpen failed on '{}'", src_vrt.display()));
    }

    let mut args = vec![
        "-of".to_string(),
        "VRT".to_string(),
        "-s_srs".to_string(),
        src_srs.to_string(),
        "-t_srs".to_string(),
        "EPSG:4326".to_string(),
        "-r".to_string(),
        "bilinear".to_string(),
    ];
    if let Some(nd) = nodata {
        args.push("-srcnodata".to_string());
        args.push(format!("{nd}"));
        args.push("-dstnodata".to_string());
        args.push(format!("{nd}"));
    }

    let c_opts: Vec<CString> = args
        .iter()
        .map(|s| CString::new(s.as_str()).map_err(Into::into))
        .collect::<Result<Vec<_>>>()?;
    let mut opt_ptrs: Vec<*mut c_char> = c_opts.iter().map(|s| s.as_ptr() as *mut c_char).collect();
    opt_ptrs.push(ptr::null_mut());

    let warp_opts = unsafe { sys::GDALWarpAppOptionsNew(opt_ptrs.as_mut_ptr(), ptr::null_mut()) };
    if warp_opts.is_null() {
        unsafe { sys::GDALClose(src_ds) };
        return Err(anyhow!("GDALWarpAppOptionsNew returned null"));
    }

    let c_dest = CString::new(
        dest_vrt
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 dest warped VRT path"))?,
    )?;
    let mut src_arr = [src_ds];
    let mut usage_err: c_int = 0;
    let out_ds = unsafe {
        sys::GDALWarp(
            c_dest.as_ptr(),
            ptr::null_mut(),
            1,
            src_arr.as_mut_ptr(),
            warp_opts,
            &mut usage_err,
        )
    };

    unsafe {
        sys::GDALWarpAppOptionsFree(warp_opts);
        sys::GDALClose(src_ds);
    }

    if out_ds.is_null() || usage_err != 0 {
        return Err(anyhow!(
            "GDALWarp(VRT) failed for '{}' -> '{}' (usage_err={usage_err})",
            src_vrt.display(),
            dest_vrt.display()
        ));
    }

    unsafe {
        sys::GDALClose(out_ds);
    }
    Ok(())
}

/// Systematically prepare a unified GDAL VRT inside `vrt_dir` covering all `inputs`
/// (single file, multiple files, and/or directories scanned recursively).
pub fn prepare_systematic_vrt(
    inputs: &[PathBuf],
    vrt_dir: &Path,
    source_srs_override: Option<&str>,
) -> Result<PreparedVrt> {
    prepare_systematic_vrt_impl(inputs, vrt_dir, source_srs_override, false)
}

/// Systematically prepare a unified RGBA orthoimagery GDAL VRT with `-addalpha` so empty
/// gaps between tiles (oceans, border countries, disjoint departments) remain transparent (`alpha = 0`).
pub fn prepare_systematic_imagery_vrt(
    inputs: &[PathBuf],
    vrt_dir: &Path,
    source_srs_override: Option<&str>,
) -> Result<PreparedVrt> {
    prepare_systematic_vrt_impl(inputs, vrt_dir, source_srs_override, true)
}

/// A CRS-homogeneous group of discovered source rasters ordered coarsest -> finest.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredSrsGroup {
    pub srs: String,
    pub nodata: Option<f64>,
    pub px_res: f64,
    pub files: Vec<(PathBuf, f64)>,
}

/// Recursively discover all GDAL rasters across `inputs`, deduplicate overlapping border filenames,
/// classify them into CRS-homogeneous groups in $O(\text{dirs} \times \text{CRS hints})$ time,
/// and sort both groups and files coarsest -> finest.
pub(crate) fn discover_and_classify_rasters(
    inputs: &[PathBuf],
    source_srs_override: Option<&str>,
) -> Result<(usize, usize, Vec<DiscoveredSrsGroup>)> {
    if inputs.is_empty() {
        return Err(anyhow!("No input paths provided"));
    }

    // 1. Discover all source files (recursively for directories)
    let mut raw_files: Vec<PathBuf> = Vec::new();
    for inp in inputs {
        if !inp.exists() {
            return Err(anyhow!("Input path '{}' does not exist", inp.display()));
        }
        if inp.is_dir() {
            let mut dir_rasters = Vec::new();
            let mut dir_vrts = Vec::new();
            collect_rasters_recursive(inp, &mut dir_rasters, &mut dir_vrts)?;
            if !dir_rasters.is_empty() {
                if !dir_vrts.is_empty() {
                    log::info!(
                        "Directory '{}' contains {} raw rasters and {} existing .vrt file(s); using raw rasters",
                        inp.display(),
                        dir_rasters.len(),
                        dir_vrts.len()
                    );
                }
                raw_files.extend(dir_rasters);
            } else if !dir_vrts.is_empty() {
                raw_files.extend(dir_vrts);
            }
        } else {
            raw_files.push(inp.clone());
        }
    }

    let discovered_files = raw_files.len();
    if discovered_files == 0 {
        return Err(anyhow!(
            "No supported GDAL rasters found in inputs: {:?}",
            inputs
        ));
    }

    // 2. Deduplicate by canonical filename (critical for overlapping department tiles)
    let mut seen_names: HashSet<String> = HashSet::with_capacity(discovered_files);
    let mut unique_paths: Vec<PathBuf> = Vec::with_capacity(discovered_files);
    for p in raw_files {
        let key = p
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| p.to_string_lossy().into_owned());
        if seen_names.insert(key) {
            unique_paths.push(p);
        }
    }
    let unique_files = unique_paths.len();
    if unique_files < discovered_files {
        log::info!(
            "Deduplicated {} overlapping border tiles ({} -> {} unique rasters)",
            discovered_files - unique_files,
            discovered_files,
            unique_files
        );
    }

    // 3. Classify rasters by CRS (probing 1 file per (parent_dir, filename_crs_hint) to stay O(dirs))
    type DirSrsKey = (PathBuf, Option<&'static str>);
    type DirSrsVal = (String, Option<f64>, f64);
    let mut dir_cache: BTreeMap<DirSrsKey, DirSrsVal> = BTreeMap::new();
    let mut groups: BTreeMap<String, DiscoveredSrsGroup> = BTreeMap::new();

    for p in unique_paths {
        let parent = p.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        let path_srs_hint = infer_srs_from_path(&p);
        let cache_key = (parent.clone(), path_srs_hint);
        let (srs, nodata, px_res) = if let Some(cached) = dir_cache.get(&cache_key) {
            cached.clone()
        } else {
            let (embedded, nd, res) = probe_file_srs_and_nodata(&p)?;
            let resolved_srs = if let Some(ov) = source_srs_override {
                ov.to_string()
            } else if let Some(emb) = embedded {
                // Prefer canonical EPSG from filename when embedded WKT lacks an authority code
                if !emb.starts_with("EPSG:") {
                    path_srs_hint.map(str::to_string).unwrap_or(emb)
                } else {
                    emb
                }
            } else if let Some(inferred) = path_srs_hint {
                log::info!(
                    "Inferred CRS '{}' from path for directory '{}'",
                    inferred,
                    parent.display()
                );
                inferred.to_string()
            } else {
                log::warn!(
                    "No CRS found for '{}'; defaulting to EPSG:4326 (pass --source-srs EPSG:XXXX if projected)",
                    p.display()
                );
                "EPSG:4326".to_string()
            };
            let entry = (resolved_srs, nd, res);
            dir_cache.insert(cache_key, entry.clone());
            entry
        };

        let grp = groups
            .entry(srs.clone())
            .or_insert_with(|| DiscoveredSrsGroup {
                srs,
                nodata,
                px_res,
                files: Vec::new(),
            });
        if grp.nodata.is_none() {
            grp.nodata = nodata;
        }
        if px_res < grp.px_res {
            grp.px_res = px_res;
        }
        grp.files.push((p, px_res));
    }

    // Sort groups coarsest -> finest, AND within each CRS group sort files coarsest -> finest
    let mut ordered_groups: Vec<DiscoveredSrsGroup> = groups.into_values().collect();
    for g in &mut ordered_groups {
        g.files
            .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
    ordered_groups.sort_by(|a, b| b.px_res.total_cmp(&a.px_res));

    Ok((discovered_files, unique_files, ordered_groups))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct VrtCacheManifest {
    fingerprint: u64,
    vrt_path: PathBuf,
    discovered_files: usize,
    unique_files: usize,
    srs_groups: Vec<String>,
    active_bounds_4326: Vec<[f64; 4]>,
    zone_vrts: Vec<(PathBuf, [f64; 4])>,
}

fn compute_vrt_fingerprint(
    groups: &[DiscoveredSrsGroup],
    source_srs_override: Option<&str>,
    add_alpha: bool,
) -> u64 {
    use std::time::UNIX_EPOCH;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&mut h, &[u8::from(add_alpha)]);
    if let Some(s) = source_srs_override {
        mix(&mut h, s.as_bytes());
    }
    for g in groups {
        mix(&mut h, g.srs.as_bytes());
        for (p, _) in &g.files {
            mix(&mut h, p.to_string_lossy().as_bytes());
            if let Ok(m) = std::fs::metadata(p) {
                mix(&mut h, &m.len().to_le_bytes());
                let mt = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                mix(&mut h, &mt.to_le_bytes());
            }
        }
    }
    h
}

fn prepare_systematic_vrt_impl(
    inputs: &[PathBuf],
    vrt_dir: &Path,
    source_srs_override: Option<&str>,
    add_alpha: bool,
) -> Result<PreparedVrt> {
    let (discovered_files, unique_files, ordered_groups) =
        discover_and_classify_rasters(inputs, source_srs_override)?;
    std::fs::create_dir_all(vrt_dir)?;

    let fingerprint = compute_vrt_fingerprint(&ordered_groups, source_srs_override, add_alpha);
    let manifest_path = vrt_dir.join(".vrt_cache.json");
    if manifest_path.is_file() {
        if let Ok(raw) = std::fs::read(&manifest_path) {
            if let Ok(m) = serde_json::from_slice::<VrtCacheManifest>(&raw) {
                if m.fingerprint == fingerprint
                    && m.vrt_path.is_file()
                    && m.zone_vrts.iter().all(|(p, _)| p.is_file())
                {
                    log::info!(
                        "Reusing cached VRT '{}' ({} unique rasters, 0 rebuild needed)",
                        m.vrt_path.display(),
                        m.unique_files
                    );
                    return Ok(PreparedVrt {
                        vrt_path: m.vrt_path,
                        discovered_files: m.discovered_files,
                        unique_files: m.unique_files,
                        srs_groups: m.srs_groups,
                        active_bounds_4326: m
                            .active_bounds_4326
                            .into_iter()
                            .map(|b| GeoBounds::new(b[0], b[1], b[2], b[3]))
                            .collect(),
                        zone_vrts: m
                            .zone_vrts
                            .into_iter()
                            .map(|(p, b)| (p, GeoBounds::new(b[0], b[1], b[2], b[3])))
                            .collect(),
                        effective_srs: None,
                    });
                }
            }
        }
    }

    let srs_groups: Vec<String> = ordered_groups.iter().map(|g| g.srs.clone()).collect();
    let multi_srs = ordered_groups.len() > 1;

    // 4. Build per-CRS VRT (separating resolution tiers & chunking by 500 for 1 m scale!)
    let mut zone_vrts_4326: Vec<PathBuf> = Vec::new();
    let mut zone_vrts_native: Vec<(PathBuf, GeoBounds)> = Vec::new();
    let mut active_bounds_4326: Vec<GeoBounds> = Vec::new();
    let mut single_zone_vrt: Option<PathBuf> = None;

    for (gi, grp) in ordered_groups.iter().enumerate() {
        let mut base_opts = vec![
            "-resolution".to_string(),
            "highest".to_string(),
            "-allow_projection_difference".to_string(),
            "-a_srs".to_string(),
            grp.srs.clone(),
        ];
        if let Some(nd) = grp.nodata {
            base_opts.push("-srcnodata".to_string());
            base_opts.push(format!("{nd}"));
            base_opts.push("-vrtnodata".to_string());
            base_opts.push(format!("{nd}"));
        }
        let mut leaf_opts = base_opts.clone();
        if add_alpha {
            leaf_opts.push("-addalpha".to_string());
        }

        let zone_vrt = if !multi_srs {
            vrt_dir.join("source.vrt")
        } else {
            vrt_dir.join(format!("zone_{gi:02}.vrt"))
        };

        // Group files inside this CRS by rounded resolution tier (coarsest -> finest)
        // so 25 m fallback and 1 m tiles sit in clean stacked VRT layers.
        let mut res_tiers: Vec<(f64, Vec<PathBuf>)> = Vec::new();
        for (path, res) in &grp.files {
            if let Some((last_res, paths)) = res_tiers.last_mut() {
                if (*last_res - *res).abs() <= (*last_res * 0.05).max(1e-9) {
                    paths.push(path.clone());
                    continue;
                }
            }
            res_tiers.push((*res, vec![path.clone()]));
        }

        let mut chunk_bounds_4326: Vec<GeoBounds> = Vec::new();

        if res_tiers.len() > 1 {
            let mut tier_vrts = Vec::with_capacity(res_tiers.len());
            for (ti, (tier_res, tier_files)) in res_tiers.iter().enumerate() {
                let tvrt = vrt_dir.join(format!("zone_{gi:02}_tier_{ti:02}.vrt"));
                if tier_files.len() > CHUNK_SIZE_TILES * 2 {
                    let mut chunk_vrts = Vec::new();
                    for (ci, chunk) in tier_files.chunks(CHUNK_SIZE_TILES).enumerate() {
                        let cvrt =
                            vrt_dir.join(format!("zone_{gi:02}_tier_{ti:02}_chunk_{ci:04}.vrt"));
                        run_gdal_build_vrt(&cvrt, chunk, &leaf_opts)?;
                        if let Ok(cm) = DemMetadata::open(&cvrt) {
                            chunk_bounds_4326.push(cm.bounds_4326);
                        }
                        chunk_vrts.push(cvrt);
                    }
                    run_gdal_build_vrt(&tvrt, &chunk_vrts, &base_opts)?;
                } else {
                    run_gdal_build_vrt(&tvrt, tier_files, &leaf_opts)?;
                    if let Ok(tm) = DemMetadata::open(&tvrt) {
                        chunk_bounds_4326.push(tm.bounds_4326);
                    }
                }
                log::info!(
                    "Multi-resolution tier {} for CRS={}: {} files (res≈{:.4})",
                    ti,
                    grp.srs,
                    tier_files.len(),
                    tier_res
                );
                tier_vrts.push(tvrt);
            }
            run_gdal_build_vrt(&zone_vrt, &tier_vrts, &base_opts)?;
            log::info!(
                "Built stacked multi-resolution VRT '{}' ({} tiers, {} total files, CRS={})",
                zone_vrt.display(),
                tier_vrts.len(),
                grp.files.len(),
                grp.srs
            );
        } else {
            let flat_paths: Vec<PathBuf> = grp.files.iter().map(|(p, _)| p.clone()).collect();
            if flat_paths.len() > CHUNK_SIZE_TILES * 2 {
                // Hierarchical VRT: chunk VRTs of 500 tiles -> combined zone VRT.
                // Recording per-chunk EPSG:4326 bounds pre-filters empty ocean/border super-tiles!
                let mut chunk_vrts = Vec::new();
                for (ci, chunk) in flat_paths.chunks(CHUNK_SIZE_TILES).enumerate() {
                    let cvrt = vrt_dir.join(format!("zone_{gi:02}_chunk_{ci:04}.vrt"));
                    run_gdal_build_vrt(&cvrt, chunk, &leaf_opts)?;
                    if let Ok(cm) = DemMetadata::open(&cvrt) {
                        chunk_bounds_4326.push(cm.bounds_4326);
                    }
                    chunk_vrts.push(cvrt);
                }
                run_gdal_build_vrt(&zone_vrt, &chunk_vrts, &base_opts)?;
                log::info!(
                    "Built hierarchical VRT '{}' ({} files in {} chunks, CRS={})",
                    zone_vrt.display(),
                    flat_paths.len(),
                    chunk_vrts.len(),
                    grp.srs
                );
            } else {
                run_gdal_build_vrt(&zone_vrt, &flat_paths, &leaf_opts)?;
                log::info!(
                    "Built VRT '{}' ({} files, CRS={})",
                    zone_vrt.display(),
                    flat_paths.len(),
                    grp.srs
                );
            }
        }

        // Record tight EPSG:4326 extents (per-chunk when chunked, else whole zone) so
        // empty oceans & foreign corners inside a country's bounding box are skipped upfront!
        let zmeta = DemMetadata::open(&zone_vrt)?;
        if chunk_bounds_4326.is_empty() {
            active_bounds_4326.push(zmeta.bounds_4326);
        } else {
            active_bounds_4326.extend(chunk_bounds_4326);
        }
        zone_vrts_native.push((zone_vrt.clone(), zmeta.bounds_4326));

        if multi_srs {
            if grp.srs.eq_ignore_ascii_case("EPSG:4326") {
                zone_vrts_4326.push(zone_vrt);
            } else {
                let warped = vrt_dir.join(format!("zone_{gi:02}_4326.vrt"));
                run_gdal_warp_vrt(&warped, &zone_vrt, &grp.srs, grp.nodata)?;
                zone_vrts_4326.push(warped);
            }
        } else {
            single_zone_vrt = Some(zone_vrt);
        }
    }

    let final_vrt = if let Some(v) = single_zone_vrt {
        v
    } else {
        let master = vrt_dir.join("source.vrt");
        let mut opts = vec![
            "-resolution".to_string(),
            "highest".to_string(),
            "-a_srs".to_string(),
            "EPSG:4326".to_string(),
        ];
        if let Some(nd) = ordered_groups.iter().find_map(|g| g.nodata) {
            opts.push("-vrtnodata".to_string());
            opts.push(format!("{nd}"));
        }
        run_gdal_build_vrt(&master, &zone_vrts_4326, &opts)?;
        log::info!(
            "Built unified multi-CRS EPSG:4326 VRT '{}' covering {} CRS zones",
            master.display(),
            zone_vrts_4326.len()
        );
        master
    };

    let manifest = VrtCacheManifest {
        fingerprint,
        vrt_path: final_vrt.clone(),
        discovered_files,
        unique_files,
        srs_groups: srs_groups.clone(),
        active_bounds_4326: active_bounds_4326
            .iter()
            .map(|b| [b.west, b.south, b.east, b.north])
            .collect(),
        zone_vrts: zone_vrts_native
            .iter()
            .map(|(p, b)| (p.clone(), [b.west, b.south, b.east, b.north]))
            .collect(),
    };
    if let Ok(bytes) = serde_json::to_vec(&manifest) {
        let _ = std::fs::write(&manifest_path, bytes);
    }

    Ok(PreparedVrt {
        vrt_path: final_vrt,
        discovered_files,
        unique_files,
        srs_groups,
        active_bounds_4326,
        zone_vrts: zone_vrts_native,
        effective_srs: None,
    })
}
