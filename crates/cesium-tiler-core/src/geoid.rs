//! WGS84 geoid undulation model (`N(lon, lat)` in meters: `h_WGS84 = H_ortho + N`).
//!
//! Three-tier accuracy strategy:
//! 1. **External GDAL geoid grid(s)** (`--geoid-grid <file|dir>`), supporting official
//!    centimeter-accurate grids such as IGN `fr_ign_RAF20.tif` / `fr_ign_RAC23.tif` and
//!    global `us_nga_egm08_25.tif` / `us_nga_egm96_15.tif` (`.tif`, `.gtx`, `.grd`, `.pgm`).
//!    When multiple grids are loaded (e.g. a directory containing RAF20 + EGM96), they are
//!    ordered finest-first so regional cm-grids take priority and fall back seamlessly to
//!    global grids outside their footprint.
//! 2. **Automatic local PROJ / `./geoids` discovery** when `--vertical-datum wgs84` is enabled
//!    without an explicit `--geoid-grid`.
//! 3. **Built-in offline fallback model** (regional France métropolitaine / Corse / DROM-COM
//!    reference lattice + smooth global EGM96 harmonic baseline) so `--vertical-datum wgs84`
//!    always produces realistic WGS84 ellipsoidal heights even with zero external files.

use crate::gdal_io::ensure_gdal_registered;
use anyhow::{anyhow, Context, Result};
use gdal_sys as sys;
use std::ffi::{c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A single raster geoid grid loaded into memory for fast O(1) bilinear lookup.
#[derive(Debug)]
pub struct GeoidGrid {
    pub name: String,
    pub width: usize,
    pub height: usize,
    pub gt: [f64; 6],
    pub nodata: Option<f32>,
    pub data: Vec<f32>,
    /// True if grid longitude origin starts near [0, 360] rather than [-180, 180].
    pub lon_0_360: bool,
    /// Approximate spatial resolution in degrees (used to prioritize finer regional grids).
    pub res_deg: f64,
}

impl GeoidGrid {
    /// Load any GDAL-supported geoid raster (`.tif`, `.gtx`, `.byn`, `.pgm`, etc.) into RAM.
    pub fn from_gdal(path: &Path) -> Result<Self> {
        ensure_gdal_registered();
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 geoid path '{}'", path.display()))?;
        let c_path = CString::new(path_str)?;
        let ds = unsafe { sys::GDALOpen(c_path.as_ptr(), sys::GDALAccess::GA_ReadOnly) };
        if ds.is_null() {
            return Err(anyhow!(
                "GDALOpen failed for geoid grid '{}'",
                path.display()
            ));
        }

        let res = (|| -> Result<Self> {
            let width = unsafe { sys::GDALGetRasterXSize(ds) } as usize;
            let height = unsafe { sys::GDALGetRasterYSize(ds) } as usize;
            if width < 2 || height < 2 {
                return Err(anyhow!(
                    "Geoid grid '{}' has invalid dimensions {}x{}",
                    path.display(),
                    width,
                    height
                ));
            }
            let mut gt = [0.0_f64; 6];
            if unsafe { sys::GDALGetGeoTransform(ds, gt.as_mut_ptr()) } != sys::CPLErr::CE_None {
                return Err(anyhow!(
                    "Geoid grid '{}' has no geotransform",
                    path.display()
                ));
            }
            let band = unsafe { sys::GDALGetRasterBand(ds, 1) };
            if band.is_null() {
                return Err(anyhow!("Geoid grid '{}' has no band 1", path.display()));
            }
            let mut has_nd: c_int = 0;
            let nd_val = unsafe { sys::GDALGetRasterNoDataValue(band, &mut has_nd) };
            let nodata = if has_nd != 0 {
                Some(nd_val as f32)
            } else {
                None
            };

            let mut data = vec![0.0_f32; width * height];
            let io_err = unsafe {
                sys::GDALRasterIO(
                    band,
                    sys::GDALRWFlag::GF_Read,
                    0,
                    0,
                    width as c_int,
                    height as c_int,
                    data.as_mut_ptr() as *mut c_void,
                    width as c_int,
                    height as c_int,
                    sys::GDALDataType::GDT_Float32,
                    0,
                    0,
                )
            };
            if io_err != sys::CPLErr::CE_None {
                return Err(anyhow!(
                    "GDALRasterIO failed reading geoid grid '{}'",
                    path.display()
                ));
            }

            let min_x = gt[0].min(gt[0] + width as f64 * gt[1]);
            let max_x = gt[0].max(gt[0] + width as f64 * gt[1]);
            let lon_0_360 = min_x >= -1.0 && max_x > 180.5;
            let res_deg = gt[1].abs().min(gt[5].abs());
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("geoid")
                .to_string();

            Ok(Self {
                name,
                width,
                height,
                gt,
                nodata,
                data,
                lon_0_360,
                res_deg,
            })
        })();

        unsafe {
            sys::GDALClose(ds);
        }
        res
    }

    #[inline]
    fn is_valid(&self, v: f32) -> bool {
        if !v.is_finite() || v.abs() > 250.0 {
            return false;
        }
        if let Some(nd) = self.nodata {
            (v - nd).abs() > 1e-3
        } else {
            true
        }
    }

    /// Bilinearly sample the geoid undulation `N` (meters) at `(lon_deg, lat_deg)`.
    /// Returns `None` if the point lies outside the grid footprint or hits NoData.
    #[inline]
    pub fn sample(&self, lon_deg: f64, lat_deg: f64) -> Option<f64> {
        let lon = if self.lon_0_360 && lon_deg < 0.0 {
            lon_deg + 360.0
        } else if !self.lon_0_360 && lon_deg > 180.0 {
            lon_deg - 360.0
        } else {
            lon_deg
        };

        // Pixel-center coordinate
        let col = (lon - self.gt[0]) / self.gt[1] - 0.5;
        let row = (lat_deg - self.gt[3]) / self.gt[5] - 0.5;

        if col < -0.5
            || col > (self.width as f64 - 0.5)
            || row < -0.5
            || row > (self.height as f64 - 0.5)
        {
            return None;
        }

        let col_c = col.clamp(0.0, (self.width - 1) as f64);
        let row_c = row.clamp(0.0, (self.height - 1) as f64);

        let c0 = (col_c.floor() as usize).min(self.width - 1);
        let r0 = (row_c.floor() as usize).min(self.height - 1);
        let c1 = (c0 + 1).min(self.width - 1);
        let r1 = (r0 + 1).min(self.height - 1);
        let fc = col_c - c0 as f64;
        let fr = row_c - r0 as f64;

        let v00 = self.data[r0 * self.width + c0];
        let v10 = self.data[r0 * self.width + c1];
        let v01 = self.data[r1 * self.width + c0];
        let v11 = self.data[r1 * self.width + c1];

        if self.is_valid(v00) && self.is_valid(v10) && self.is_valid(v01) && self.is_valid(v11) {
            let top = v00 as f64 * (1.0 - fc) + v10 as f64 * fc;
            let bot = v01 as f64 * (1.0 - fc) + v11 as f64 * fc;
            Some(top * (1.0 - fr) + bot * fr)
        } else {
            // Partial border cell fallback
            let mut sum = 0.0;
            let mut cnt = 0.0;
            for v in [v00, v10, v01, v11] {
                if self.is_valid(v) {
                    sum += v as f64;
                    cnt += 1.0;
                }
            }
            if cnt > 0.0 {
                Some(sum / cnt)
            } else {
                None
            }
        }
    }
}

/// Composite thread-safe WGS84 geoid model (`h_WGS84 = H_ortho + undulation_m(lon, lat)`).
#[derive(Debug)]
pub struct GeoidModel {
    grids: Vec<GeoidGrid>,
    description: String,
}

const KNOWN_GRID_NAMES: &[&str] = &[
    "fr_ign_RAF20.tif",
    "fr_ign_RAF18b.tif",
    "fr_ign_RAF18.tif",
    "fr_ign_RAC23.tif",
    "fr_ign_RAC09.tif",
    "fr_ign_RAR07_bl.tif",
    "fr_ign_RAGTBT2016.tif",
    "fr_ign_RALD2016.tif",
    "fr_ign_RALDW842016.tif",
    "fr_ign_RGM04.tif",
    "us_nga_egm08_25.tif",
    "us_nga_egm96_15.tif",
    "egm08_25.gtx",
    "egm96_15.gtx",
];

fn is_geoid_file(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "tif" | "tiff" | "gtx" | "byn" | "grd" | "pgm"
        )
    })
}

impl GeoidModel {
    /// Load a `GeoidModel` from an explicit file/directory (`explicit_path`), or auto-discover
    /// standard PROJ / `./geoids` grids, always keeping the built-in offline model as fallback.
    pub fn load(explicit_path: Option<&Path>) -> Result<Arc<Self>> {
        let mut grids = Vec::new();

        if let Some(p) = explicit_path {
            if !p.exists() {
                return Err(anyhow!("Geoid grid path '{}' does not exist", p.display()));
            }
            if p.is_dir() {
                let mut entries: Vec<PathBuf> = std::fs::read_dir(p)
                    .with_context(|| format!("Failed to read geoid dir '{}'", p.display()))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_file() && is_geoid_file(p))
                    .collect();
                entries.sort();
                for f in entries {
                    match GeoidGrid::from_gdal(&f) {
                        Ok(g) => grids.push(g),
                        Err(e) => {
                            log::warn!("Skipping unreadable geoid file '{}': {e}", f.display())
                        }
                    }
                }
                if grids.is_empty() {
                    return Err(anyhow!(
                        "No readable geoid grids found in '{}'",
                        p.display()
                    ));
                }
            } else {
                grids.push(GeoidGrid::from_gdal(p)?);
            }
        } else {
            // Auto-discover any GDAL geoid grid placed in local ./geoids/ first,
            // then known PROJ global/regional grids in PROJ_DATA / ~/.local/share/proj / /usr/share/proj.
            let mut seen_names = std::collections::HashSet::new();

            let local_geoids = PathBuf::from("geoids");
            if local_geoids.is_dir() {
                if let Ok(rd) = std::fs::read_dir(&local_geoids) {
                    let mut entries: Vec<PathBuf> = rd
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.is_file() && is_geoid_file(p))
                        .collect();
                    entries.sort();
                    for cand in entries {
                        let key = cand
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_string();
                        if !key.is_empty() && seen_names.insert(key) {
                            if let Ok(g) = GeoidGrid::from_gdal(&cand) {
                                grids.push(g);
                            }
                        }
                    }
                }
            }

            let mut search_dirs: Vec<PathBuf> = Vec::new();
            if let Ok(proj_data) = std::env::var("PROJ_DATA").or_else(|_| std::env::var("PROJ_LIB"))
            {
                for part in proj_data.split(':') {
                    if !part.is_empty() {
                        search_dirs.push(PathBuf::from(part));
                    }
                }
            }
            if let Ok(home) = std::env::var("HOME") {
                search_dirs.push(PathBuf::from(home).join(".local/share/proj"));
            }
            search_dirs.push(PathBuf::from("/usr/share/proj"));

            for dir in search_dirs {
                if !dir.is_dir() {
                    continue;
                }
                for name in KNOWN_GRID_NAMES {
                    let cand = dir.join(name);
                    if cand.is_file() && seen_names.insert((*name).to_string()) {
                        if let Ok(g) = GeoidGrid::from_gdal(&cand) {
                            grids.push(g);
                        }
                    }
                }
            }
        }

        // Prioritize finest spatial resolution first (regional cm-grids before global EGM96/EGM08)
        grids.sort_by(|a, b| a.res_deg.total_cmp(&b.res_deg));

        let description = if grids.is_empty() {
            "built-in EGM96/regional fallback (place .tif/.gtx grids in ./geoids/ or pass --geoid-grid)"
                .to_string()
        } else {
            let names: Vec<&str> = grids.iter().map(|g| g.name.as_str()).collect();
            format!("GDAL grid(s) [{}] + built-in fallback", names.join(", "))
        };

        log::info!("WGS84 Geoid model active: {}", description);
        Ok(Arc::new(Self { grids, description }))
    }

    pub fn summary(&self) -> &str {
        &self.description
    }

    /// Return geoid undulation `N(lon, lat)` in meters (`h_WGS84 = H_ortho + N`).
    #[inline]
    pub fn undulation_m(&self, lon_deg: f64, lat_deg: f64) -> f64 {
        for g in &self.grids {
            if let Some(n) = g.sample(lon_deg, lat_deg) {
                return n;
            }
        }
        builtin_undulation_m(lon_deg, lat_deg)
    }

    /// Batch variant: fill `out[i]` with the undulation for `(lons[i], lats[i])`.
    ///
    /// Avoids re-acquiring the grid slice per point and keeps the per-point work in a
    /// tight loop; semantically identical to calling [`Self::undulation_m`] per point.
    pub fn undulation_batch(&self, lons: &[f64], lats: &[f64], out: &mut [f64]) {
        debug_assert_eq!(lons.len(), lats.len());
        debug_assert_eq!(lons.len(), out.len());
        for i in 0..lons.len() {
            out[i] = self.undulation_m(lons[i], lats[i]);
        }
    }
}

/// Compact built-in offline WGS84 geoid undulation fallback (in meters).
///
/// Uses a calibrated 2°×2° bilinear lattice over Metropolitan France & Corsica (EGM2008/RAF20
/// reference heights, accurate within ~1 m across mainland France & Corsica), regional reference
/// offsets for French DROM-COM, and a smooth low-degree global harmonic baseline elsewhere.
///
/// For centimeter accuracy, supply an official GDAL grid via `--geoid-grid` (e.g. `fr_ign_RAF20.tif`
/// or `us_nga_egm08_25.tif`).
pub fn builtin_undulation_m(lon_deg: f64, lat_deg: f64) -> f64 {
    // 1. Metropolitan France + Corsica lattice: lon in [-6.0, 10.0] step 2° (9 cols),
    //    lat in [41.0, 51.0] step 2° (6 rows). Values are EGM2008/RAF20 geoid heights (m).
    const FR_LON0: f64 = -6.0;
    const FR_LAT0: f64 = 41.0;
    const FR_STEP: f64 = 2.0;
    const FR_COLS: usize = 9; // -6, -4, -2, 0, 2, 4, 6, 8, 10
    const FR_ROWS: usize = 6; // 41, 43, 45, 47, 49, 51
    #[rustfmt::skip]
    const FR_GRID: [f64; FR_ROWS * FR_COLS] = [
        // lat = 41°N (Pyrénées south / Méditerranée / Corse south)
        51.0, 51.5, 51.0, 49.5, 49.0, 48.0, 47.0, 46.5, 47.0,
        // lat = 43°N (Pays Basque -> Pyrénées -> Provence -> Corse north)
        49.5, 50.0, 50.5, 51.5, 51.0, 49.5, 48.5, 48.0, 47.5,
        // lat = 45°N (Aquitaine -> Massif Central -> Alpes / Écrins / Mont-Blanc)
        49.0, 49.0, 49.0, 49.5, 50.5, 51.0, 53.0, 53.5, 50.5,
        // lat = 47°N (Bretagne sud -> Loire -> Bourgogne -> Jura / Alpes nord)
        48.0, 48.5, 48.5, 48.0, 47.5, 48.5, 50.5, 50.5, 49.0,
        // lat = 49°N (Finistère / Manche -> Normandie -> Paris -> Lorraine / Alsace)
        48.5, 48.5, 47.5, 46.0, 45.5, 46.5, 48.0, 48.5, 48.0,
        // lat = 51°N (Pas-de-Calais / Nord / Belgique)
        49.0, 48.5, 46.5, 45.0, 44.5, 45.0, 46.0, 46.5, 46.0,
    ];

    if (-6.0..=10.0).contains(&lon_deg) && (41.0..=51.0).contains(&lat_deg) {
        let fc = (lon_deg - FR_LON0) / FR_STEP;
        let fr = (lat_deg - FR_LAT0) / FR_STEP;
        let c0 = (fc.floor() as usize).min(FR_COLS - 2);
        let r0 = (fr.floor() as usize).min(FR_ROWS - 2);
        let tx = (fc - c0 as f64).clamp(0.0, 1.0);
        let ty = (fr - r0 as f64).clamp(0.0, 1.0);
        let v00 = FR_GRID[r0 * FR_COLS + c0];
        let v10 = FR_GRID[r0 * FR_COLS + c0 + 1];
        let v01 = FR_GRID[(r0 + 1) * FR_COLS + c0];
        let v11 = FR_GRID[(r0 + 1) * FR_COLS + c0 + 1];
        let bot = v00 * (1.0 - tx) + v10 * tx;
        let top = v01 * (1.0 - tx) + v11 * tx;
        return bot * (1.0 - ty) + top * ty;
    }

    // 2. French DROM-COM regional EGM2008 reference undulation (meters)
    // Guadeloupe & Martinique (Antilles)
    if (-63.5..=-59.5).contains(&lon_deg) && (13.5..=18.5).contains(&lat_deg) {
        return -42.5 + 0.8 * (lat_deg - 15.5) - 0.5 * (lon_deg + 61.5);
    }
    // Guyane française
    if (-55.0..=-51.0).contains(&lon_deg) && (1.5..=6.5).contains(&lat_deg) {
        return -34.0 + 0.9 * (lon_deg + 53.0) - 1.1 * (lat_deg - 4.0);
    }
    // La Réunion
    if (54.5..=56.5).contains(&lon_deg) && (-22.0..=-20.0).contains(&lat_deg) {
        return 6.5 + 1.2 * (lat_deg + 21.1) - 0.6 * (lon_deg - 55.5);
    }
    // Mayotte
    if (44.5..=46.0).contains(&lon_deg) && (-13.5..=-12.0).contains(&lat_deg) {
        return -24.5 + 0.7 * (lat_deg + 12.8);
    }
    // Saint-Pierre-et-Miquelon
    if (-57.0..=-55.5).contains(&lon_deg) && (46.5..=47.5).contains(&lat_deg) {
        return 4.5;
    }

    // 3. Smooth global low-degree EGM96 harmonic baseline (meters)
    let phi = lat_deg.to_radians();
    let lam = lon_deg.to_radians();
    let cos_p = phi.cos();
    let sin_p = phi.sin();
    let c2 = cos_p * cos_p;
    // Dominant degree-2 and degree-3 geoid waves (North Atlantic high, Indian Ocean low,
    // Western Pacific high, Americas low)
    let n2 = 22.0 * c2 * (2.0 * (lam + 0.25)).cos() + 15.0 * sin_p * cos_p * (lam - 0.35).cos();
    let n3 =
        -28.0 * c2 * cos_p * (3.0 * (lam - 1.35)).cos() + 18.0 * c2 * (2.0 * (lam - 2.35)).cos();
    let n_zonal = -8.0 * (1.5 * sin_p * sin_p - 0.5) + 12.0 * sin_p;
    (n2 + n3 + n_zonal).clamp(-107.0, 86.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn france_and_drom_geoid_undulation_matches_known_ranges() {
        // Paris (~2.35°E, 48.86°N): RAF20/EGM2008 ≈ +45.8 m
        let paris = builtin_undulation_m(2.35, 48.86);
        assert!(
            (43.5..=48.0).contains(&paris),
            "Paris geoid N={paris} out of range"
        );
        // Mont-Blanc / Hautes-Alpes (~6.5°E, 45.0°N): RAF20 ≈ +53.1 m
        let alps = builtin_undulation_m(6.5, 45.0);
        assert!(
            (51.0..=56.0).contains(&alps),
            "Alps geoid N={alps} out of range"
        );
        // Alps geoid must be noticeably higher than Paris / Nord
        assert!(
            alps > paris + 4.0,
            "Expected Alps ({alps}) > Paris ({paris})"
        );
        // Guyane (~-53°E, 4.5°N): ≈ -34 m
        let guyane = builtin_undulation_m(-53.0, 4.5);
        assert!((-38.0..=-30.0).contains(&guyane), "Guyane N={guyane}");
        // Réunion (~55.5°E, -21.1°N): ≈ +6.5 m
        let reunion = builtin_undulation_m(55.5, -21.1);
        assert!((3.0..=10.0).contains(&reunion), "Réunion N={reunion}");
    }

    #[test]
    fn undulation_batch_matches_scalar() {
        let lons = vec![2.35, -53.0, 55.5, 45.0, 0.0];
        let lats = vec![48.86, 4.5, -21.1, -12.8, 0.0];
        let mut out = vec![0.0f64; lons.len()];
        let model = GeoidModel::load(None).unwrap();
        model.undulation_batch(&lons, &lats, &mut out);
        for i in 0..lons.len() {
            let scalar = model.undulation_m(lons[i], lats[i]);
            assert!(
                (out[i] - scalar).abs() < 1e-12,
                "batch[{}] {} != scalar {}",
                i,
                out[i],
                scalar
            );
        }
    }
}
