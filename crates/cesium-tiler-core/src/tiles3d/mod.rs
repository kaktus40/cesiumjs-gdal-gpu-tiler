//! Native OGC 3D Tiles 1.1 (`tileset.json` + binary glTF 2.0 `.glb`) generator
//! for any OGR-readable 3D vector dataset or native `.osm.pbf` extract (`cesium-osm`).
//!
//! Module layout:
//! - `mod`: configuration (`Tiles3dConfig`, `VectorFieldMap`), `LayerKind`, `tileset.json`,
//!   and Morton-ordered macro-cell orchestrator (`build_3dtiles_pyramid`).
//! - `dem`: vector file discovery and DEM elevation sampling (`DemSampler`).
//! - `ingest`: reusable OGR dataset reader (`OpenedBatiFile`).
//! - `mesh`: earcut triangulation with holes, procedural geometry, and `.glb` builder.

pub(crate) mod dem;
pub(crate) mod drape_mesh;
mod ingest;
mod mesh;
mod pmtiles_dem;
#[cfg(test)]
mod tests;

pub(crate) use dem::{
    build_regular_polygon, build_ribbon_polygon, classify_colors, linear_construction_spec,
    point_construction_spec, vegetation_height_m, DemSampler,
};
pub(crate) use mesh::ring_signed_area;
pub use mesh::triangulate_polygon_with_holes;

use crate::ellipsoid::geodetic_to_ecef;
use crate::geoid::GeoidModel;
use crate::gzip_fast::{
    gzip_compress, gzip_compress_if_beneficial, DEFAULT_GZIP_LEVEL, GZIP_MIN_SIZE,
};
use crate::progress::{estimate_eta_secs, format_duration_hms, ProgressReporter};
use crate::pyramid::morton2d;
use crate::storage::OutputFormat;
use crate::tiling::{tiles_for_bounds, GeoBounds, TileCoord};
use anyhow::{anyhow, Context, Result};
use dem::discover_vector_files;
use ingest::OpenedBatiFile;
use mesh::TileMeshBuilder;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[inline]
pub(super) fn geodetic_up(lon_deg: f64, lat_deg: f64) -> [f64; 3] {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();
    [lat.cos() * lon.cos(), lat.cos() * lon.sin(), lat.sin()]
}

/// Ordered attribute-name fallback lists used to read height, elevation, and semantic metadata
/// from any GIS vector schema (OpenStreetMap, Overture Maps, CityGML, national cadastres, etc.).
#[derive(Debug, Clone)]
pub struct VectorFieldMap {
    pub height: Vec<String>,
    pub ground_min: Vec<String>,
    pub ground_max: Vec<String>,
    pub roof_min: Vec<String>,
    pub roof_max: Vec<String>,
    pub usage: Vec<String>,
    pub nature: Vec<String>,
    pub nature_detail: Vec<String>,
    pub name: Vec<String>,
    pub roof_material: Vec<String>,
    pub wall_material: Vec<String>,
    pub floors: Vec<String>,
    pub year: Vec<String>,
}

impl Default for VectorFieldMap {
    fn default() -> Self {
        let s = |list: &[&str]| list.iter().map(|v| (*v).to_string()).collect();
        Self {
            height: s(&["height", "building_height", "rel_height", "hauteur"]),
            ground_min: s(&[
                "ground_elevation",
                "base_elevation",
                "z_min",
                "min_height",
                "elevation",
                "altitude_minimale_sol",
            ]),
            ground_max: s(&["ground_elevation_max", "altitude_maximale_sol"]),
            roof_min: s(&["eaves_height", "roof_min_z", "altitude_minimale_toit"]),
            roof_max: s(&[
                "roof_height",
                "roof_max_z",
                "z_max",
                "altitude_maximale_toit",
            ]),
            usage: s(&[
                "usage", "class", "building", "subtype", "function", "usage_1",
            ]),
            nature: s(&["nature", "type", "category", "tfv", "essence", "lib_fv"]),
            nature_detail: s(&["subcategory", "nature_detaillee"]),
            name: s(&["name", "toponyme", "idu"]),
            roof_material: s(&["roof_material", "roof:material", "materiaux_de_la_toiture"]),
            wall_material: s(&[
                "wall_material",
                "facade_material",
                "building:material",
                "materiaux_des_murs",
            ]),
            floors: s(&[
                "levels",
                "floors",
                "num_floors",
                "building:levels",
                "nombre_d_etages",
            ]),
            year: s(&[
                "year",
                "start_date",
                "construction_year",
                "date_d_apparition",
            ]),
        }
    }
}

/// Configuration for building a 3D Tiles 1.1 pyramid from any OGR vector files/directories.
#[derive(Debug, Clone)]
pub struct Tiles3dConfig {
    /// Input `.gpkg` / `.parquet` / `.fgb` / `.geojson` / `.shp` files or directories.
    pub inputs: Vec<PathBuf>,
    /// Output directory (for `--format dir`) or `.sqlite` path (for `--format sqlite`).
    pub output: PathBuf,
    pub output_format: OutputFormat,
    /// Optional geographic clip box `(west, south, east, north)` in EPSG:4326 degrees.
    pub bbox: Option<GeoBounds>,
    /// Leaf quadtree zoom level (default `14` => ~2.2 km × 1.6 km tiles at mid-latitudes).
    pub leaf_zoom: u8,
    /// Number of LOD levels with `refine: "ADD"` (default `3` => `z-2` landmarks, `z-1` medium, `z` houses).
    pub lod_levels: u8,
    /// Foundation skirt depth (meters below ground elevation) to prevent floating on steep slopes.
    pub skirt_depth_m: f64,
    /// Apply WGS84 geoid undulation (default: true, matching our TIN terrain datum!).
    pub apply_wgs84_geoid: bool,
    /// Optional GDAL geoid grid file or directory (`geoid_grid`).
    pub geoid_grid: Option<PathBuf>,
    /// Optional GDAL DEM raster/VRT used to drape 2D layers (e.g. cadastral parcels, 2D forests).
    pub dem: Option<PathBuf>,
    /// Optional Fibonacci interior point spacing in meters for 2.5D terrain-conforming draping
    /// of sloped surface polygons (`Vegetation`, `SportsField`, `Cadastre`). `None` or `<= 0`
    /// keeps flat centroid extrusion.
    pub drape_step_m: Option<f64>,
    /// Minimum DEM elevation relief (`max_z - min_z`, meters) within a polygon required to trigger
    /// terrain-conforming subdivision when `drape_step_m` is set (default `2.0` m).
    pub drape_max_dz_m: f64,
    /// Second-order curvature threshold (`|d²z|`, meters) below which interior Fibonacci points on
    /// locally planar slopes are pruned (default `0.5` m; `<= 0` keeps all interior points).
    pub drape_curvature_m: f64,
    /// Optional orthoimagery files/directories to bake onto building roofs (`TEXCOORD_0` + JPEG).
    pub drape: Vec<PathBuf>,
    /// Maximum baked roof texture dimension (width/height in pixels) per `.glb` tile (default `1024`).
    pub drape_max_size: usize,
    /// Texture quality `1..=100` for baked roof textures (default `78`).
    pub drape_quality: u8,
    /// Texture format embedded in draped `.glb` roofs (`jpeg`, `webp`, or `ktx2`).
    pub drape_format: crate::imagery::DrapeTextureFormat,
    /// Fine-grained KTX2 encoding options (`Uastc`/`Etc1s`, mipmaps, Zstd level) when `drape_format == Ktx2`.
    pub ktx2: crate::imagery::Ktx2Options,
    pub vertical_shift: f64,
    /// Gzip-compress `.glb` tiles (default: true for SQLite / Apache / Nginx).
    pub gzip: bool,
    /// Geometry compression mode (`none`, `quantize`, or `meshopt`; default: `quantize`).
    pub compression: crate::meshopt_codec::MeshCompression,
    /// Include secondary 3D layers (towers/pylons, bridges/dams, sports pitches) when scanning directories.
    pub include_extra: bool,
    /// Configurable OGR attribute name aliases (defaults to OSM / Overture / generic / European schemas).
    pub field_map: VectorFieldMap,
    /// Optional layer name filter for multi-layer inputs such as GeoPackage (`.gpkg`).
    /// Empty means all geometry layers are ingested.
    pub layers: Vec<String>,
    pub workers: Option<usize>,
    /// Minimum number of root tileset children required for stable orthophoto draping
    /// (recommended: `>= 200`, default: `None`).
    ///
    /// When set, the builder evaluates the input vector extent and **raises `leaf_zoom`**
    /// (never lowers it) until the number of external sub-tilesets at the resolved zoom
    /// reaches this target, capping at [`MAX_LEAF_ZOOM`]. A warning is logged if the
    /// target cannot be met for the given extent.
    pub min_root_children: Option<usize>,
}

impl Default for Tiles3dConfig {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output: PathBuf::from("./tiles3d"),
            output_format: OutputFormat::Dir,
            bbox: None,
            leaf_zoom: 14,
            lod_levels: 3,
            skirt_depth_m: 2.5,
            apply_wgs84_geoid: true,
            geoid_grid: None,
            dem: None,
            drape_step_m: None,
            drape_max_dz_m: 2.0,
            drape_curvature_m: 0.5,
            drape: Vec::new(),
            drape_max_size: 1024,
            drape_quality: 78,
            drape_format: crate::imagery::DrapeTextureFormat::Jpeg,
            ktx2: crate::imagery::Ktx2Options::default(),
            vertical_shift: 0.0,
            gzip: true,
            compression: crate::meshopt_codec::MeshCompression::Quantize,
            include_extra: true,
            field_map: VectorFieldMap::default(),
            layers: Vec::new(),
            workers: None,
            min_root_children: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Tiles3dStats {
    pub files_read: usize,
    pub buildings_processed: u64,
    pub tiles_written: u64,
    pub total_triangles: u64,
    pub total_bytes: u64,
    pub bounds: GeoBounds,
    pub elapsed_secs: f64,
    pub geoid_info: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayerKind {
    Building,
    Tank,
    Structure,
    Tower,
    SportsField,
    PointConstruction,
    LinearConstruction,
    PowerLine,
    Vegetation,
    Cadastre,
}

impl LayerKind {
    pub(crate) fn from_path(path: &Path) -> Self {
        let lc = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if lc.contains("tank") || lc.contains("silo") || lc.contains("reservoir") {
            LayerKind::Tank
        } else if lc.contains("bridge")
            || lc.contains("dam")
            || lc.contains("structure")
            || lc.contains("construction_surfacique")
        {
            LayerKind::Structure
        } else if lc.contains("ponctuelle") {
            LayerKind::PointConstruction
        } else if lc.contains("lineaire") {
            LayerKind::LinearConstruction
        } else if lc.contains("ligne_electrique")
            || lc.contains("power_line")
            || lc.contains("powerline")
        {
            LayerKind::PowerLine
        } else if lc.contains("bdforet")
            || lc.contains("foret")
            || lc.contains("forest")
            || lc.contains("haie")
            || lc.contains("hedge")
            || lc.contains("vegetation")
            || lc.contains("boisement")
        {
            LayerKind::Vegetation
        } else if lc.contains("parcelle") || lc.contains("cadastre") {
            LayerKind::Cadastre
        } else if lc.contains("tower") || lc.contains("pylon") || lc.contains("mast") {
            LayerKind::Tower
        } else if lc.contains("sport") || lc.contains("pitch") || lc.contains("stadium") {
            LayerKind::SportsField
        } else {
            LayerKind::Building
        }
    }

    fn label(self) -> &'static str {
        match self {
            LayerKind::Building => "Building",
            LayerKind::Tank => "Tank",
            LayerKind::Structure => "Structure",
            LayerKind::Tower => "Tower",
            LayerKind::SportsField => "SportsField",
            LayerKind::PointConstruction => "PointConstruction",
            LayerKind::LinearConstruction => "LinearConstruction",
            LayerKind::PowerLine => "PowerLine",
            LayerKind::Vegetation => "Vegetation",
            LayerKind::Cadastre => "Cadastre",
        }
    }
}

/// Extracted 3D footprint + semantic metadata ready for triangulation & glTF encoding.
#[derive(Debug, Clone)]
pub(crate) struct BuildingFeature {
    /// Rings in `(lon_deg, lat_deg)`: `[0]` = exterior, `[1..]` = holes.
    pub(crate) rings: Vec<Vec<(f64, f64)>>,
    pub(crate) lon_c: f64,
    pub(crate) lat_c: f64,
    pub(crate) z_bot: f64,
    /// Eaves elevation (for pitched roofs on convex 4-vertex houses); equals `z_top` for flat roofs.
    pub(crate) z_eaves: f64,
    pub(crate) z_top: f64,
    pub(crate) approx_area_m2: f64,
    pub(crate) roof_rgba: [u8; 4],
    pub(crate) wall_rgba: [u8; 4],
    pub(crate) layer_kind: LayerKind,
    pub(crate) usage: String,
    pub(crate) nature: String,
    pub(crate) height_m: f32,
    pub(crate) floors: u16,
    pub(crate) wall_mat: String,
    pub(crate) roof_mat: String,
    pub(crate) year: String,
    pub(crate) draped_surface: Option<drape_mesh::DrapedSurface>,
}

// --- 3D Tiles 1.1 tileset.json structures ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TilesetJson {
    asset: TilesetAsset,
    geometric_error: f64,
    root: TileNodeJson,
}

#[derive(Serialize)]
struct TilesetAsset {
    version: String,
    #[serde(rename = "tilesetVersion")]
    tileset_version: String,
}

#[derive(Serialize)]
struct BoundingVolumeRegion {
    region: [f64; 6],
}

#[derive(Serialize)]
struct TileContentJson {
    uri: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TileNodeJson {
    bounding_volume: BoundingVolumeRegion,
    geometric_error: f64,
    refine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    transform: Option<[f64; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<TileContentJson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<TileNodeJson>,
}

/// Assign a feature to its LOD zoom level (`refine: "ADD"` -> each object appears ONCE!).
fn assign_building_zoom(b: &BuildingFeature, leaf_zoom: u8, min_lod_zoom: u8) -> u8 {
    let h = b.height_m as f64;
    if leaf_zoom >= min_lod_zoom + 2
        && b.layer_kind != LayerKind::Tower
        && (b.approx_area_m2 >= 1200.0 || h >= 22.0)
    {
        leaf_zoom - 2 // Landmarks / towers / industrial complexes / cathedrals (visible far away!)
    } else if leaf_zoom > min_lod_zoom
        && (b.approx_area_m2 >= 280.0 || h >= 12.0 || b.layer_kind == LayerKind::Tower)
    {
        leaf_zoom - 1 // Medium apartment blocks / public buildings / utility towers
    } else {
        leaf_zoom // Individual houses, sheds & sports fields
    }
}

pub(crate) fn coord_for_lonlat(z: u8, lon: f64, lat: f64) -> TileCoord {
    let deg = TileCoord::tile_deg(z);
    let nx = TileCoord::nx(z);
    let ny = TileCoord::ny(z);
    let x = (((lon + 180.0) / deg).floor().max(0.0) as u32).min(nx - 1);
    let y = (((lat + 90.0) / deg).floor().max(0.0) as u32).min(ny - 1);
    TileCoord::new(z, x, y)
}

struct EncodedTileInfo {
    coord: TileCoord,
    region: [f64; 6],
    center_ecef: [f64; 3],
    triangles: u64,
    payload: Vec<u8>,
}

/// Highest leaf zoom the 3D Tiles builder accepts (`cfg.leaf_zoom` is clamped to `6..=18`).
pub const MAX_LEAF_ZOOM: u8 = 18;

/// Zoom of the external sub-tilesets that become the root tileset children.
///
/// The LOD pyramid starts at `min_lod_zoom = leaf_zoom - (lod_levels - 1)` and the
/// external sub-tilesets are two levels coarser: `z_sub = max(min_lod_zoom - 2, 8)`.
/// Each sub-tileset covering data becomes exactly one child of the root node.
pub fn subtileset_zoom(leaf_zoom: u8, lod_levels: u8) -> u8 {
    let min_lod_zoom = leaf_zoom.saturating_sub(lod_levels.saturating_sub(1));
    min_lod_zoom.saturating_sub(2).max(8)
}

/// Estimated number of root children (external sub-tilesets) for a dataset covering `bounds`.
/// Counts the Cesium Geodetic TMS `z_sub` tiles intersecting `bounds`; each one that
/// receives geometry becomes one root tileset child.
pub fn estimate_root_children_count(cfg: &Tiles3dConfig, leaf_zoom: u8, bounds: &GeoBounds) -> u64 {
    tiles_for_bounds(subtileset_zoom(leaf_zoom, cfg.lod_levels), bounds).count()
}

/// Resolve the leaf zoom required by the `min_root_children` constraint.
///
/// The constraint **drives the zoom level**: starting from `cfg.leaf_zoom`, the leaf
/// zoom is raised (never lowered) until the estimated number of root children for the
/// input extent reaches `cfg.min_root_children`. If the target cannot be reached even
/// at [`MAX_LEAF_ZOOM`], the maximum zoom is used and a warning is logged.
///
/// Returns `(leaf_zoom, estimated_root_children)`.
pub fn resolve_leaf_zoom(cfg: &Tiles3dConfig, bounds: &GeoBounds) -> (u8, u64) {
    let start = cfg.leaf_zoom.clamp(6, MAX_LEAF_ZOOM);
    let Some(minimum) = cfg.min_root_children else {
        return (start, estimate_root_children_count(cfg, start, bounds));
    };
    for leaf_zoom in start..=MAX_LEAF_ZOOM {
        let count = estimate_root_children_count(cfg, leaf_zoom, bounds);
        if count >= minimum as u64 {
            return (leaf_zoom, count);
        }
    }
    let count = estimate_root_children_count(cfg, MAX_LEAF_ZOOM, bounds);
    log::warn!(
        "--min-root-children {} cannot be met for this extent even at leaf_zoom {} (estimated {} root children); using maximum zoom for best draping stability",
        minimum,
        MAX_LEAF_ZOOM,
        count
    );
    (MAX_LEAF_ZOOM, count)
}

/// Intersect dataset bounds with the optional `--bbox` clip box.
/// Returns `None` when the intersection is empty.
fn clipped_bounds(bounds: GeoBounds, clip: Option<GeoBounds>) -> Option<GeoBounds> {
    let Some(b) = clip else {
        return Some(bounds);
    };
    let west = bounds.west.max(b.west);
    let south = bounds.south.max(b.south);
    let east = bounds.east.min(b.east);
    let north = bounds.north.min(b.north);
    if west >= east || south >= north {
        None
    } else {
        Some(GeoBounds::new(west, south, east, north))
    }
}

pub fn build_3dtiles_pyramid(cfg: &Tiles3dConfig) -> Result<Tiles3dStats> {
    let t0 = Instant::now();
    let files = discover_vector_files(&cfg.inputs, cfg.include_extra)?;
    let geoid_model: Option<Arc<GeoidModel>> = if cfg.apply_wgs84_geoid || cfg.geoid_grid.is_some()
    {
        Some(GeoidModel::load(cfg.geoid_grid.as_deref())?)
    } else {
        None
    };
    let geoid_info = geoid_model.as_ref().map(|g| g.summary().to_string());

    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let workers = cfg
        .workers
        .unwrap_or_else(|| avail_cpus.saturating_sub(2).max(1))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;

    struct OsmBuildingRec {
        ring: Vec<(f64, f64)>,
        lon_c: f64,
        lat_c: f64,
        approx_area_m2: f64,
        height_m: f32,
        floors: u16,
        usage: String,
        nature: String,
        wall_mat: String,
        roof_mat: String,
        roof_rgba: [u8; 4],
        wall_rgba: [u8; 4],
    }

    struct OsmPbfSource {
        path: PathBuf,
        bounds_4326: GeoBounds,
        buildings: Vec<OsmBuildingRec>,
    }

    impl OsmPbfSource {
        fn open(path: &Path) -> Result<Option<Self>> {
            let feats =
                cesium_osm::read_osm_pbf(path, &cesium_osm::OsmTagFilter::buildings_3d(), None)?;
            let mut bounds = GeoBounds::new(
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            );
            let mut buildings = Vec::new();
            for f in feats {
                let outer_rings: Vec<Vec<[f64; 2]>> = match &f.geom {
                    cesium_osm::OsmGeom::Polygon(pts) => vec![pts.clone()],
                    cesium_osm::OsmGeom::MultiPolygon(polys) => {
                        polys.iter().filter_map(|p| p.first().cloned()).collect()
                    }
                    _ => continue,
                };
                for pts in outer_rings {
                    if pts.len() < 4 {
                        continue;
                    }
                    let ring: Vec<(f64, f64)> = pts.into_iter().map(|[x, y]| (x, y)).collect();
                    let n = ring.len() - 1;
                    let (mut sx, mut sy) = (0.0, 0.0);
                    for &(x, y) in &ring[..n] {
                        sx += x;
                        sy += y;
                        bounds.west = bounds.west.min(x);
                        bounds.east = bounds.east.max(x);
                        bounds.south = bounds.south.min(y);
                        bounds.north = bounds.north.max(y);
                    }
                    let (lon_c, lat_c) = (sx / n as f64, sy / n as f64);
                    let area_deg2 = ring_signed_area(&ring).abs();
                    let m_per_deg_lat = 111_320.0;
                    let m_per_deg_lon = 111_320.0 * lat_c.to_radians().cos().abs().max(0.1);
                    let approx_area_m2 = area_deg2 * m_per_deg_lat * m_per_deg_lon;
                    if approx_area_m2 < 4.0 {
                        continue;
                    }
                    let attr = |k: &str| {
                        f.attrs
                            .iter()
                            .find(|(ak, _)| ak == k)
                            .map(|(_, v)| v.as_str())
                    };
                    let floors = attr("building:levels")
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .map(|v| v.round().clamp(0.0, u16::MAX as f64) as u16)
                        .unwrap_or(0);
                    let height_m = attr("height")
                        .and_then(|s| s.trim().trim_end_matches('m').trim().parse::<f64>().ok())
                        .filter(|h| h.is_finite() && *h > 0.3)
                        .map(|h| h as f32)
                        .unwrap_or_else(|| if floors > 0 { floors as f32 * 3.0 } else { 7.5 });
                    let usage = attr("building").unwrap_or("yes").to_string();
                    let nature = attr("name").unwrap_or("").to_string();
                    let wall_mat = attr("building:colour").unwrap_or("").to_string();
                    let roof_mat = attr("roof:colour")
                        .or_else(|| attr("roof:shape"))
                        .unwrap_or("")
                        .to_string();
                    let (roof_rgba, wall_rgba) =
                        classify_colors(LayerKind::Building, &usage, &nature, &roof_mat, &wall_mat);
                    buildings.push(OsmBuildingRec {
                        ring,
                        lon_c,
                        lat_c,
                        approx_area_m2,
                        height_m,
                        floors,
                        usage,
                        nature,
                        wall_mat,
                        roof_mat,
                        roof_rgba,
                        wall_rgba,
                    });
                }
            }
            if buildings.is_empty() {
                return Ok(None);
            }
            Ok(Some(Self {
                path: path.to_path_buf(),
                bounds_4326: bounds,
                buildings,
            }))
        }

        #[allow(clippy::too_many_arguments)]
        fn read_macro_cell(
            &self,
            mc: TileCoord,
            clip_bbox: Option<GeoBounds>,
            geoid: Option<&GeoidModel>,
            vertical_shift: f64,
            skirt_depth_m: f64,
            dem: Option<&DemSampler>,
            out: &mut Vec<BuildingFeature>,
        ) {
            let mc_b = mc.bounds();
            for b in &self.buildings {
                if b.lon_c < mc_b.west
                    || b.lon_c > mc_b.east
                    || b.lat_c < mc_b.south
                    || b.lat_c > mc_b.north
                {
                    continue;
                }
                if let Some(cb) = clip_bbox {
                    if b.lon_c < cb.west
                        || b.lon_c > cb.east
                        || b.lat_c < cb.south
                        || b.lat_c > cb.north
                    {
                        continue;
                    }
                }
                let z_base_o = dem
                    .and_then(|d| d.sample_lonlat(b.lon_c, b.lat_c))
                    .unwrap_or(0.0);
                let geoid_n = if dem.is_some_and(|d| d.is_wgs84_ellipsoidal()) {
                    0.0
                } else {
                    geoid.map_or(0.0, |g| g.undulation_m(b.lon_c, b.lat_c))
                };
                let z_bot = z_base_o + geoid_n + vertical_shift - skirt_depth_m;
                let z_top = z_base_o + b.height_m as f64 + geoid_n + vertical_shift;
                out.push(BuildingFeature {
                    rings: vec![b.ring.clone()],
                    lon_c: b.lon_c,
                    lat_c: b.lat_c,
                    z_bot,
                    z_eaves: z_top,
                    z_top,
                    approx_area_m2: b.approx_area_m2,
                    roof_rgba: b.roof_rgba,
                    wall_rgba: b.wall_rgba,
                    layer_kind: LayerKind::Building,
                    usage: b.usage.clone(),
                    nature: b.nature.clone(),
                    height_m: b.height_m,
                    floors: b.floors,
                    wall_mat: b.wall_mat.clone(),
                    roof_mat: b.roof_mat.clone(),
                    year: String::new(),
                    draped_surface: None,
                });
            }
        }
    }

    enum VectorSource {
        Parquet(crate::tiles3d_fast_io::NativeParquetSource),
        FlatGeobuf(crate::tiles3d_fast_io::NativeFgbSource),
        OsmPbf(OsmPbfSource),
        Ogr(OpenedBatiFile),
    }

    impl VectorSource {
        fn open(path: &Path) -> Result<Option<Self>> {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            match ext.as_deref() {
                Some("pbf") => return Ok(OsmPbfSource::open(path)?.map(Self::OsmPbf)),
                Some("parquet") => match crate::tiles3d_fast_io::NativeParquetSource::open(path) {
                    Ok(Some(p)) => return Ok(Some(Self::Parquet(p))),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!(
                            "Native GeoParquet reader failed on '{}': {e:#}; falling back to OGR",
                            path.display()
                        );
                    }
                },
                Some("fgb") => match crate::tiles3d_fast_io::NativeFgbSource::open(path) {
                    Ok(Some(f)) => return Ok(Some(Self::FlatGeobuf(f))),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!(
                            "Native FlatGeobuf reader failed on '{}': {e:#}; falling back to OGR",
                            path.display()
                        );
                    }
                },
                _ => {}
            }
            Ok(OpenedBatiFile::open(path)?.map(Self::Ogr))
        }

        fn path(&self) -> &Path {
            match self {
                Self::Parquet(p) => &p.path,
                Self::FlatGeobuf(f) => &f.path,
                Self::OsmPbf(o) => &o.path,
                Self::Ogr(o) => &o.path,
            }
        }

        fn bounds_4326(&self) -> GeoBounds {
            match self {
                Self::Parquet(p) => p.bounds_4326,
                Self::FlatGeobuf(f) => f.bounds_4326,
                Self::OsmPbf(o) => o.bounds_4326,
                Self::Ogr(o) => o.bounds_4326,
            }
        }

        fn backend_name(&self) -> &'static str {
            match self {
                Self::Parquet(_) => "native-parquet",
                Self::FlatGeobuf(_) => "native-flatgeobuf",
                Self::OsmPbf(_) => "native-osm-pbf",
                Self::Ogr(_) => "ogr",
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn read_macro_cell(
            &self,
            mc: TileCoord,
            clip_bbox: Option<GeoBounds>,
            geoid: Option<&GeoidModel>,
            vertical_shift: f64,
            skirt_depth_m: f64,
            field_map: &VectorFieldMap,
            dem: Option<&DemSampler>,
            drape_opts: drape_mesh::DrapeSurfaceOptions,
            out: &mut Vec<BuildingFeature>,
        ) -> Result<()> {
            match self {
                Self::Parquet(p) => p.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    drape_opts,
                    out,
                ),
                Self::FlatGeobuf(f) => f.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    drape_opts,
                    out,
                ),
                Self::OsmPbf(o) => {
                    o.read_macro_cell(
                        mc,
                        clip_bbox,
                        geoid,
                        vertical_shift,
                        skirt_depth_m,
                        dem,
                        out,
                    );
                    Ok(())
                }
                Self::Ogr(o) => o.read_macro_cell(
                    mc,
                    clip_bbox,
                    geoid,
                    vertical_shift,
                    skirt_depth_m,
                    field_map,
                    dem,
                    drape_opts,
                    out,
                ),
            }
        }
    }

    let mut gpkg_guards: Vec<crate::gpkg::TempDirGuard> = Vec::new();
    let mut opened_files: Vec<VectorSource> = Vec::with_capacity(files.len());
    for f in &files {
        if crate::gpkg::is_gpkg(f) {
            let (guard, extracted) = crate::gpkg::extract_gpkg_layers_to_fgb(f, true, |lname| {
                cfg.layers.is_empty() || cfg.layers.iter().any(|w| w.eq_ignore_ascii_case(lname))
            })?;
            for (lname, tmp_fgb) in extracted {
                if let Some(of) = VectorSource::open(&tmp_fgb)? {
                    log::info!(
                        "Opened GPKG '{}' layer '{}' [{}] (extent=[{:.3}, {:.3}, {:.3}, {:.3}])",
                        f.display(),
                        lname,
                        of.backend_name(),
                        of.bounds_4326().west,
                        of.bounds_4326().south,
                        of.bounds_4326().east,
                        of.bounds_4326().north
                    );
                    opened_files.push(of);
                }
            }
            gpkg_guards.push(guard);
            continue;
        }
        if let Some(of) = VectorSource::open(f)? {
            log::info!(
                "Opened '{}' [{}] (extent=[{:.3}, {:.3}, {:.3}, {:.3}])",
                of.path().display(),
                of.backend_name(),
                of.bounds_4326().west,
                of.bounds_4326().south,
                of.bounds_4326().east,
                of.bounds_4326().north
            );
            opened_files.push(of);
        }
    }
    if opened_files.is_empty() {
        return Err(anyhow!("No readable OGR layers found in {:?}", cfg.inputs));
    }

    // Union of all opened file extents (clipped to the optional --bbox): this is the area
    // the root-children constraint applies to.
    let mut data_bounds: Option<GeoBounds> = None;
    for of in &opened_files {
        if let Some(eff) = clipped_bounds(of.bounds_4326(), cfg.bbox) {
            data_bounds = Some(match data_bounds {
                Some(b) => GeoBounds::new(
                    b.west.min(eff.west),
                    b.south.min(eff.south),
                    b.east.max(eff.east),
                    b.north.max(eff.north),
                ),
                None => eff,
            });
        }
    }
    let data_bounds =
        data_bounds.ok_or_else(|| anyhow!("No macro-cells intersect the requested --bbox"))?;

    // `--min-root-children` DRIVES the LOD depth: leaf_zoom is raised (never lowered)
    // until the input extent produces enough external sub-tilesets (root children).
    let (leaf_zoom, estimated_root_children) = resolve_leaf_zoom(cfg, &data_bounds);

    let min_lod_zoom = leaf_zoom.saturating_sub(cfg.lod_levels.saturating_sub(1));
    // Query GPKG R-tree in larger z=8 macro-cells (~75 km x 55 km -> 16x fewer SQLite R-tree queries!)
    // while still emitting compact z=10 external sub-tilesets for fast CesiumJS streaming.
    let z_sub = min_lod_zoom.saturating_sub(2).max(8);
    let z_macro = z_sub.saturating_sub(2).max(7);

    // Collect Morton-ordered macro-cells intersecting active file extents (clipped to optional --bbox)
    let mut mc_set: std::collections::HashSet<TileCoord> = std::collections::HashSet::new();
    for of in &opened_files {
        let Some(eff) = clipped_bounds(of.bounds_4326(), cfg.bbox) else {
            continue;
        };
        for c in tiles_for_bounds(z_macro, &eff).iter(z_macro) {
            mc_set.insert(c);
        }
    }
    let mut macro_cells: Vec<TileCoord> = mc_set.into_iter().collect();
    macro_cells.sort_unstable_by_key(|c| morton2d(c.x, c.y));
    if macro_cells.is_empty() {
        return Err(anyhow!("No macro-cells intersect the requested --bbox"));
    }

    // Open output sink up front for constant-RAM streaming
    let mut sqlite_conn = match cfg.output_format {
        OutputFormat::Dir => {
            std::fs::create_dir_all(&cfg.output)?;
            std::fs::create_dir_all(cfg.output.join("sub"))?;
            None
        }
        OutputFormat::Sqlite => {
            if let Some(parent) = cfg.output.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            let conn = Connection::open(&cfg.output).with_context(|| {
                format!("Failed to open 3D Tiles SQLite '{}'", cfg.output.display())
            })?;
            conn.execute_batch(
                "
                PRAGMA page_size = 16384;
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -65536;
                CREATE TABLE IF NOT EXISTS metadata (
                    name TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS tiles (
                    zoom_level INTEGER NOT NULL,
                    tile_column INTEGER NOT NULL,
                    tile_row INTEGER NOT NULL,
                    tile_data BLOB NOT NULL,
                    PRIMARY KEY (zoom_level, tile_column, tile_row)
                ) WITHOUT ROWID;
                CREATE TABLE IF NOT EXISTS subtilesets (
                    uri TEXT PRIMARY KEY,
                    data BLOB NOT NULL
                ) WITHOUT ROWID;
                ",
            )?;
            Some(conn)
        }
    };

    fn build_node(
        coord: TileCoord,
        leaf_zoom: u8,
        uri_prefix: &str,
        tile_map: &HashMap<TileCoord, &EncodedTileInfo>,
        children_map: &HashMap<TileCoord, Vec<TileCoord>>,
    ) -> TileNodeJson {
        let mut child_nodes = Vec::new();
        if let Some(chs) = children_map.get(&coord) {
            for &ch in chs {
                child_nodes.push(build_node(
                    ch,
                    leaf_zoom,
                    uri_prefix,
                    tile_map,
                    children_map,
                ));
            }
        }

        let mut region = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut merge_reg = |r: [f64; 6]| {
            region[0] = region[0].min(r[0]);
            region[1] = region[1].min(r[1]);
            region[2] = region[2].max(r[2]);
            region[3] = region[3].max(r[3]);
            region[4] = region[4].min(r[4]);
            region[5] = region[5].max(r[5]);
        };

        let mut content = None;
        let mut transform = None;
        if let Some(info) = tile_map.get(&coord) {
            merge_reg(info.region);
            content = Some(TileContentJson {
                uri: format!("{uri_prefix}{}/{}/{}.glb", coord.z, coord.x, coord.y),
            });
            let [cx, cy, cz] = info.center_ecef;
            transform = Some([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, cx, cy, cz, 1.0,
            ]);
        }
        for cn in &child_nodes {
            merge_reg(cn.bounding_volume.region);
        }

        let geometric_error = if child_nodes.is_empty() {
            0.0
        } else {
            let depth = (leaf_zoom - coord.z) as u32;
            55.0 * (1u64 << depth) as f64
        };

        if transform.is_some() && !child_nodes.is_empty() {
            let content_leaf = TileNodeJson {
                bounding_volume: BoundingVolumeRegion {
                    region: tile_map[&coord].region,
                },
                geometric_error: 0.0,
                refine: "ADD".to_string(),
                transform,
                content,
                children: Vec::new(),
            };
            child_nodes.insert(0, content_leaf);
            TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region },
                geometric_error,
                refine: "ADD".to_string(),
                transform: None,
                content: None,
                children: child_nodes,
            }
        } else {
            TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region },
                geometric_error,
                refine: "ADD".to_string(),
                transform,
                content,
                children: child_nodes,
            }
        }
    }

    // Root-children constraint summary: the leaf zoom was already raised above to meet it.
    let total_mcs = macro_cells.len();
    log::info!(
        "Streaming 3D Tiles 1.1 across {} macro-cells (z_macro={}, tiles z={}..={}, {} workers), estimated root children: {} (min_root_children={:?})",
        total_mcs,
        z_macro,
        min_lod_zoom,
        leaf_zoom,
        workers,
        estimated_root_children,
        cfg.min_root_children
    );

    let mut buildings_processed: u64 = 0;
    let mut tiles_written: u64 = 0;
    let mut total_triangles: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut root_children: Vec<TileNodeJson> = Vec::new();
    let mut mc_buildings: Vec<BuildingFeature> = Vec::new();

    let dem_sampler = cfg.dem.as_deref().map(DemSampler::open).transpose()?;

    let drape_mosaic = if !cfg.drape.is_empty() {
        if cfg.drape_format == crate::imagery::DrapeTextureFormat::Ktx2
            && !crate::imagery::is_ktx2_encoder_available()
        {
            return Err(anyhow!(
                "KTX2 draping requested (--drape-format ktx2) but neither 'toktx' nor 'basisu' was found on PATH"
            ));
        }
        let (zones, res_m) = crate::imagery::open_drape_mosaic(&cfg.drape, &pool)?;
        log::info!(
            "3D Tiles roof draping enabled: {} imagery zone(s), ~{:.2} m/px native, format={:?}, max_size={} px, q={}",
            zones.len(),
            res_m,
            cfg.drape_format,
            cfg.drape_max_size,
            cfg.drape_quality
        );
        Some((zones, res_m))
    } else {
        None
    };
    let drape_enabled = drape_mosaic.is_some();
    let drape_max_size = cfg.drape_max_size.max(64);
    let drape_quality = cfg.drape_quality.clamp(1, 100);

    let drape_opts = drape_mesh::DrapeSurfaceOptions {
        step_m: cfg.drape_step_m,
        max_dz_m: cfg.drape_max_dz_m,
        curvature_m: cfg.drape_curvature_m,
    };
    let mut progress = ProgressReporter::new(t0);
    for (mi, &mc) in macro_cells.iter().enumerate() {
        mc_buildings.clear();
        for of in &opened_files {
            of.read_macro_cell(
                mc,
                cfg.bbox,
                geoid_model.as_deref(),
                cfg.vertical_shift,
                cfg.skirt_depth_m,
                &cfg.field_map,
                dem_sampler.as_ref(),
                drape_opts,
                &mut mc_buildings,
            )?;
        }
        if mc_buildings.is_empty() {
            continue;
        }
        buildings_processed += mc_buildings.len() as u64;

        let mut tile_buckets: BTreeMap<TileCoord, Vec<usize>> = BTreeMap::new();
        for (idx, b) in mc_buildings.iter().enumerate() {
            let z = assign_building_zoom(b, leaf_zoom, min_lod_zoom);
            let coord = coord_for_lonlat(z, b.lon_c, b.lat_c);
            tile_buckets.entry(coord).or_default().push(idx);
        }
        let bucket_vec: Vec<(TileCoord, Vec<usize>)> = tile_buckets.into_iter().collect();

        let encoded_tiles: Vec<EncodedTileInfo> = pool.install(|| {
            bucket_vec
                .into_par_iter()
                .map_init(
                    || {
                        drape_mosaic.as_ref().map(|(zones, _)| {
                            crate::imagery::MultiZoneDirectReader::new(
                                zones,
                                crate::imagery::ImageryScheme::Geodetic,
                                None,
                            )
                        })
                    },
                    |drape_rdr, (coord, idxs)| -> Option<EncodedTileInfo> {
                        let mut w = f64::INFINITY;
                        let mut s = f64::INFINITY;
                        let mut e = f64::NEG_INFINITY;
                        let mut n = f64::NEG_INFINITY;
                        let mut h_min = f64::INFINITY;
                        let mut h_max = f64::NEG_INFINITY;
                        for &i in &idxs {
                            let b = &mc_buildings[i];
                            if b.z_bot < h_min {
                                h_min = b.z_bot;
                            }
                            if b.z_top > h_max {
                                h_max = b.z_top;
                            }
                            for &(lon, lat) in &b.rings[0] {
                                if lon < w {
                                    w = lon;
                                }
                                if lon > e {
                                    e = lon;
                                }
                                if lat < s {
                                    s = lat;
                                }
                                if lat > n {
                                    n = lat;
                                }
                            }
                        }
                        let center_ecef =
                            geodetic_to_ecef(0.5 * (w + e), 0.5 * (s + n), 0.5 * (h_min + h_max));
                        let mut builder = TileMeshBuilder::new(center_ecef, drape_enabled);
                        for &i in &idxs {
                            builder.add_building(&mc_buildings[i]);
                        }
                        let tri_count = builder.tri_count();
                        if tri_count == 0 {
                            return None;
                        }

                        let drape_tex = if let (Some(rdr), Some((_, res_m))) =
                            (drape_rdr.as_mut(), drape_mosaic.as_ref())
                        {
                            if !builder.roof_indices.is_empty() && e > w && n > s {
                                let lat_mid = 0.5 * (s + n);
                                let span_x_m =
                                    (e - w) * 111_320.0 * lat_mid.to_radians().cos().abs().max(0.1);
                                let span_y_m = (n - s) * 111_320.0;
                                let raw_w = (span_x_m / res_m).ceil().max(16.0);
                                let raw_h = (span_y_m / res_m).ceil().max(16.0);
                                let max_dim = raw_w.max(raw_h);
                                let scale = if max_dim > drape_max_size as f64 {
                                    drape_max_size as f64 / max_dim
                                } else {
                                    1.0
                                };
                                let mut tex_w =
                                    (raw_w * scale).round().clamp(16.0, drape_max_size as f64)
                                        as usize;
                                let mut tex_h =
                                    (raw_h * scale).round().clamp(16.0, drape_max_size as f64)
                                        as usize;
                                if cfg.drape_format == crate::imagery::DrapeTextureFormat::Ktx2 {
                                    tex_w = ((tex_w + 3) & !3).min(drape_max_size.max(4) & !3);
                                    tex_h = ((tex_h + 3) & !3).min(drape_max_size.max(4) & !3);
                                }
                                rdr.read_geodetic_bbox_rgba(w, s, e, n, tex_w, tex_h)
                                    .ok()
                                    .flatten()
                                    .and_then(|rgba| {
                                        crate::imagery::encode_drape_texture_with_options(
                                            &rgba,
                                            tex_w,
                                            tex_h,
                                            cfg.drape_format,
                                            drape_quality,
                                            cfg.ktx2,
                                        )
                                        .ok()
                                    })
                                    .map(|image_bytes| mesh::DrapeTexture {
                                        west: w,
                                        south: s,
                                        east: e,
                                        north: n,
                                        image_bytes,
                                        format: cfg.drape_format,
                                    })
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        let raw_glb = builder
                            .encode_glb_with_drape(drape_tex.as_ref(), cfg.compression)
                            .ok()?;
                        let payload = if cfg.gzip {
                            gzip_compress_if_beneficial(&raw_glb, DEFAULT_GZIP_LEVEL, GZIP_MIN_SIZE)
                                .ok()?
                        } else {
                            raw_glb
                        };
                        Some(EncodedTileInfo {
                            coord,
                            region: [
                                w.to_radians(),
                                s.to_radians(),
                                e.to_radians(),
                                n.to_radians(),
                                h_min,
                                h_max,
                            ],
                            center_ecef,
                            triangles: tri_count,
                            payload,
                        })
                    },
                )
                .flatten()
                .collect()
        });

        if encoded_tiles.is_empty() {
            continue;
        }

        // Group encoded tiles by z_sub external sub-tileset so root tileset.json stays tiny (~150 KiB for all France!)
        let mut by_sub: BTreeMap<TileCoord, Vec<&EncodedTileInfo>> = BTreeMap::new();
        for t in &encoded_tiles {
            let shift = t.coord.z.saturating_sub(z_sub) as u32;
            let sub_coord = TileCoord::new(z_sub, t.coord.x >> shift, t.coord.y >> shift);
            by_sub.entry(sub_coord).or_default().push(t);
        }

        let mut sub_blobs: Vec<(String, Vec<u8>, [f64; 6], f64)> = Vec::with_capacity(by_sub.len());
        let sub_ge = 55.0 * (1u64 << (leaf_zoom - z_sub) as u32) as f64;
        for (sc, sub_tiles) in by_sub {
            let mut tile_map: HashMap<TileCoord, &EncodedTileInfo> =
                HashMap::with_capacity(sub_tiles.len());
            let mut children_map: HashMap<TileCoord, Vec<TileCoord>> = HashMap::new();
            let mut sub_roots: Vec<TileCoord> = Vec::new();
            let mut visited: std::collections::HashSet<TileCoord> =
                std::collections::HashSet::new();

            for &t in &sub_tiles {
                tile_map.insert(t.coord, t);
                let mut c = t.coord;
                while visited.insert(c) {
                    if c.z > min_lod_zoom {
                        let p = c.parent().unwrap();
                        children_map.entry(p).or_default().push(c);
                        c = p;
                    } else {
                        sub_roots.push(c);
                        break;
                    }
                }
            }
            sub_roots.sort();
            for ch in children_map.values_mut() {
                ch.sort();
            }

            let sub_nodes: Vec<TileNodeJson> = sub_roots
                .iter()
                .map(|&r| build_node(r, leaf_zoom, "../", &tile_map, &children_map))
                .collect();

            let mut sc_region = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ];
            for sn in &sub_nodes {
                let r = sn.bounding_volume.region;
                sc_region[0] = sc_region[0].min(r[0]);
                sc_region[1] = sc_region[1].min(r[1]);
                sc_region[2] = sc_region[2].max(r[2]);
                sc_region[3] = sc_region[3].max(r[3]);
                sc_region[4] = sc_region[4].min(r[4]);
                sc_region[5] = sc_region[5].max(r[5]);
            }

            let sub_uri = format!("sub/{}_{}_{}.json", sc.z, sc.x, sc.y);
            let sub_tileset = TilesetJson {
                asset: TilesetAsset {
                    version: "1.1".to_string(),
                    tileset_version: "1.0.0".to_string(),
                },
                geometric_error: sub_ge,
                root: TileNodeJson {
                    bounding_volume: BoundingVolumeRegion { region: sc_region },
                    geometric_error: sub_ge * 0.5,
                    refine: "ADD".to_string(),
                    transform: None,
                    content: None,
                    children: sub_nodes,
                },
            };
            let sub_json = serde_json::to_vec(&sub_tileset)?;
            let sub_blob = if cfg.gzip && matches!(cfg.output_format, OutputFormat::Sqlite) {
                gzip_compress(&sub_json, DEFAULT_GZIP_LEVEL)?
            } else {
                sub_json
            };
            sub_blobs.push((sub_uri, sub_blob, sc_region, sub_ge));
        }

        // Write encoded .glb batch + external sub-tilesets immediately (constant RAM!)
        for t in &encoded_tiles {
            tiles_written += 1;
            total_triangles += t.triangles;
            total_bytes += t.payload.len() as u64;
        }
        match cfg.output_format {
            OutputFormat::Dir => {
                pool.install(|| {
                    encoded_tiles.par_iter().try_for_each(|t| -> Result<()> {
                        let dest = cfg
                            .output
                            .join(format!("{}/{}/{}.glb", t.coord.z, t.coord.x, t.coord.y));
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        let tmp = dest.with_extension("glb.tmp");
                        std::fs::write(&tmp, &t.payload)?;
                        std::fs::rename(&tmp, &dest)?;
                        Ok(())
                    })
                })?;
                for (sub_uri, sub_blob, _, _) in &sub_blobs {
                    std::fs::write(cfg.output.join(sub_uri), sub_blob)?;
                }
            }
            OutputFormat::Sqlite => {
                let conn = sqlite_conn.as_mut().unwrap();
                let tx = conn.transaction()?;
                {
                    let mut stmt = tx.prepare_cached(
                        "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?;
                    for t in &encoded_tiles {
                        stmt.execute(params![
                            t.coord.z as i64,
                            t.coord.x as i64,
                            t.coord.y as i64,
                            t.payload.as_slice()
                        ])?;
                    }
                    let mut sstmt = tx.prepare_cached(
                        "INSERT OR REPLACE INTO subtilesets (uri, data) VALUES (?1, ?2)",
                    )?;
                    for (sub_uri, sub_blob, _, _) in &sub_blobs {
                        sstmt.execute(params![sub_uri.as_str(), sub_blob.as_slice()])?;
                    }
                }
                tx.commit()?;
            }
        }

        // Root tileset only holds 1 lightweight pointer node per z_sub sub-tileset!
        for (sub_uri, _, sc_region, ge) in sub_blobs {
            root_children.push(TileNodeJson {
                bounding_volume: BoundingVolumeRegion { region: sc_region },
                geometric_error: ge,
                refine: "ADD".to_string(),
                transform: None,
                content: Some(TileContentJson { uri: sub_uri }),
                children: Vec::new(),
            });
        }

        if total_mcs >= 4 && ((mi + 1) % 5 == 0 || mi + 1 == total_mcs) {
            let done = (mi + 1) as u64;
            let total = total_mcs as u64;
            let dt = progress.elapsed_secs();
            let eta_str = estimate_eta_secs(done, total, 0, dt)
                .map(format_duration_hms)
                .unwrap_or_else(|| "--".to_string());
            let line = format!(
                "3D Tiles: {}/{} cells ({:.1}%) | {} features | {} tiles ({:.0} feat/s) | {:.1} MiB | elapsed {} | ETA {}",
                done,
                total,
                100.0 * done as f64 / total.max(1) as f64,
                buildings_processed,
                tiles_written,
                buildings_processed as f64 / dt,
                total_bytes as f64 / (1024.0 * 1024.0),
                format_duration_hms(dt),
                eta_str
            );
            progress.update(&line, mi + 1 == total_mcs);
        }
    }
    progress.finish();

    let actual_root_children = root_children.len();
    if let Some(minimum) = cfg.min_root_children {
        if actual_root_children < minimum {
            log::warn!(
                "Generated {} root children, below --min-root-children {} (sparse extent at leaf_zoom {}); orthophoto draping may be unstable",
                actual_root_children,
                minimum,
                leaf_zoom
            );
        }
    }
    if root_children.is_empty() {
        return Err(anyhow!(
            "No valid 3D buildings found in inputs (check --bbox if specified)"
        ));
    }

    let mut global_region = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for rc in &root_children {
        let r = rc.bounding_volume.region;
        global_region[0] = global_region[0].min(r[0]);
        global_region[1] = global_region[1].min(r[1]);
        global_region[2] = global_region[2].max(r[2]);
        global_region[3] = global_region[3].max(r[3]);
        global_region[4] = global_region[4].min(r[4]);
        global_region[5] = global_region[5].max(r[5]);
    }

    let bounds = GeoBounds::new(
        global_region[0].to_degrees(),
        global_region[1].to_degrees(),
        global_region[2].to_degrees(),
        global_region[3].to_degrees(),
    );

    let root_ge = (bounds.width_deg().max(bounds.height_deg()) * 111_320.0 * 0.25).max(1500.0);
    let tileset = TilesetJson {
        asset: TilesetAsset {
            version: "1.1".to_string(),
            tileset_version: "1.0.0".to_string(),
        },
        geometric_error: root_ge,
        root: TileNodeJson {
            bounding_volume: BoundingVolumeRegion {
                region: global_region,
            },
            geometric_error: root_ge * 0.5,
            refine: "ADD".to_string(),
            transform: None,
            content: None,
            children: root_children,
        },
    };
    let tileset_str = serde_json::to_string(&tileset)?;

    match cfg.output_format {
        OutputFormat::Dir => {
            let ts_tmp = cfg.output.join("tileset.json.tmp");
            std::fs::write(&ts_tmp, &tileset_str)?;
            std::fs::rename(&ts_tmp, cfg.output.join("tileset.json"))?;
        }
        OutputFormat::Sqlite => {
            let conn = sqlite_conn.as_mut().unwrap();
            let tx = conn.transaction()?;
            {
                let mut mstmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
                )?;
                let bounds_csv = format!(
                    "{},{},{},{}",
                    bounds.west, bounds.south, bounds.east, bounds.north
                );
                for (k, v) in [
                    ("name", "tin-3dtiles-buildings"),
                    ("format", "3dtiles-1.1-glb"),
                    ("bounds", bounds_csv.as_str()),
                    ("minzoom", &min_lod_zoom.to_string()),
                    ("maxzoom", &leaf_zoom.to_string()),
                    ("tileset.json", tileset_str.as_str()),
                ] {
                    mstmt.execute(params![k, v])?;
                }
            }
            tx.commit()?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    Ok(Tiles3dStats {
        files_read: opened_files.len(),
        buildings_processed,
        tiles_written,
        total_triangles,
        total_bytes,
        bounds,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        geoid_info,
    })
}
