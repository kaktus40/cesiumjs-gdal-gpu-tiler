//! # `cesium-tiler-core` — GPGPU-First Terrain, OGC 3D Tiles 1.1 & Orthoimagery Engine
//!
//! Provider-agnostic Rust library for generating all three core CesiumJS pyramid layers:
//! - **Cesium `quantized-mesh-1.0` TIN pyramids** ([`pyramid`]) via WebGPU (`wgpu` / Vulkan / Metal / DX12)
//!   with RTIN/LEB adaptive triangulation, oct-encoded normals (Ext 1), coastal + vector
//!   watermasks (Ext 2), subtree metadata availability (Ext 4), and WGS84 geoid conversion.
//! - **OGC 3D Tiles 1.1 pyramids** ([`tiles3d`]) (`.glb` + `tileset.json` + external sub-tilesets) from any
//!   OGR-readable vector dataset (GeoPackage, GeoParquet, FlatGeobuf, GeoJSON, Shapefile)
//!   with `refine: "ADD"` multi-LOD and `EXT_mesh_features` / `EXT_structural_metadata`.
//! - **Orthoimagery MBTiles 1.3 / TMS pyramids** ([`imagery`]) (`WebP` / `JPEG` / `PNG` in `EPSG:3857`
//!   or `EPSG:4326`) from any GDAL-readable imagery (GeoTIFF, COG, JPEG2000) with `-addalpha`
//!   transparent gap skipping, 32×32 virtual-alpha pre-probing, premultiplied-alpha 2×2 box
//!   downsampling, and constant-memory Morton streaming.
//!
//! ## Beginner's Mental Model (No GIS Background Required)
//!
//! If you are new to 3D mapping, here is what each pipeline turns into what:
//! - **Terrain (`pyramid`)**: Takes a regular grid of terrain elevations (GeoTIFF DEM) and simplifies flat areas into large triangles while keeping cliffs/ridges dense (**RTIN**), then packs them into Cesium's binary `quantized-mesh-1.0` format.
//! - **3D Buildings (`tiles3d`)**: Takes 2D building footprints + heights (from `.osm.pbf`, GeoParquet, etc.), extrudes walls and roofs into binary **glTF 2.0 (`.glb`)** meshes, and groups them into a zoomable quadtree (**OGC 3D Tiles 1.1**).
//! - **Imagery & Vector Overlays (`imagery`, `vector_pyramid`, `mvt`)**: Cuts aerial photos or Mapbox-styled vector maps into 256×256 WebP/PNG/MVT tiles stored in a single **MBTiles / SQLite** file.
//! - **Mobile Offline Maps (`mapsforge`)**: Packs OSM vectors into a compact **MapsForge v3 (`.map`)** file for Android apps such as Locus Map.
//!
//! ## Quick API Organization
//! - [`prelude`] — Most commonly used types and entry points (`build_pyramid`,
//!   `build_3dtiles_pyramid`, `build_imagery_pyramid`, `export_sqlite_to_dir`, `GeoidModel`,
//!   `SqliteTileReader`, ...).
//! - **Terrain pipeline**: [`pyramid`], [`quantized_mesh`], [`rtin_cpu`], [`gpu`], [`watermask_vec`], [`merge`].
//! - **3D Tiles pipeline**: [`tiles3d`].
//! - **Photogrammetric Mesh pipeline**: [`mesh`] (Phase 3 `build-mesh`: OBJ/MTL parsing, octree tiling, QEM LODs).
//! - **Orthoimagery pipeline**: [`imagery`], [`nvjpeg2k`].
//! - **Vector & Mobile Maps**: [`vector_pyramid`], [`mvt`], [`mapsforge`], [`osm_pbf`].
//! - **Geodesy & Tiling**: [`tiling`], [`ellipsoid`], [`geoid`].
//! - **I/O & Storage**: [`vrt`], [`gdal_io`], [`storage`], [`checkpoint`], [`gzip_fast`], [`progress`].

pub mod checkpoint;
pub mod citygml;
pub mod combine;
pub mod convert_tileset;
pub mod draco_codec;
pub mod ellipsoid;
pub mod flatten_poly;
pub mod gdal_io;
pub mod geoid;
pub mod gpkg;
pub mod gpu;
pub mod gzip_fast;
pub mod ifc;
pub mod imagery;
mod imagery_checkpoint;
pub mod implicit_tiling;
pub mod instancing;
pub mod mapsforge;
pub mod merge;
pub mod mesh;
pub mod meshopt_codec;
pub mod mnh;
pub mod mvt;
pub mod nvjpeg2k;
pub use cesium_osm as osm_pbf;
pub mod pointcloud;
pub mod progress;
pub mod pyramid;
pub mod quantized_mesh;
pub mod rtin_cpu;
pub(crate) mod semantic_glb;
pub mod splats;
pub mod storage;
pub mod temporal;
pub mod terrain_glb;
pub mod terrain_rgb;
pub mod tiles3d;
mod tiles3d_fast_io;
pub mod tiling;
pub mod vector_pyramid;
pub mod voxels;
pub mod vrt;
pub mod watermask_vec;

/// Curated top-level imports for library users (`use cesium_tiler_core::prelude::*;`).
pub mod prelude {
    pub use crate::citygml::{
        build_citygml_tileset, CityGmlBuilding, CityGmlConfig, CityGmlStats, SurfaceKind,
    };
    pub use crate::combine::{
        combine_tilesets, parse_combine_spec, ChildPlacement, CombineRefine, CombineStats,
        CombineTilesetInput,
    };
    pub use crate::convert_tileset::{
        convert_implicit_to_explicit, ConvertTilesetConfig, ConvertTilesetStats,
    };
    pub use crate::gdal_io::{
        create_synthetic_dem_geotiff, gdal_version_summary, VerticalDatumMode,
    };
    pub use crate::geoid::GeoidModel;
    pub use crate::gpu::list_adapters;
    pub use crate::ifc::{build_ifc_tileset, IfcConfig, IfcStats};
    pub use crate::imagery::{
        build_imagery_pyramid, create_synthetic_rgb_geotiff, DrapeTextureFormat, ImageryConfig,
        ImageryLevelStats, ImageryScheme, ImageryStats, ImageryTileFormat, Ktx2Mode, Ktx2Options,
    };
    pub use crate::instancing::{
        build_instances_tileset, InstanceConfig, InstanceRecord, InstanceStats, PrototypePreset,
    };
    pub use crate::meshopt_codec::MeshCompression;
    pub use crate::mnh::raster::MnhOverviewMode;
    pub use crate::mnh::{build_mnh_pyramid, MnhConfig, MnhStats};
    pub use crate::pyramid::{build_pyramid, PyramidConfig, PyramidStats};
    pub use crate::quantized_mesh::{
        decode_quantized_mesh, encode_quantized_mesh, encode_quantized_mesh_with_extensions,
        DecodedQuantizedMesh, QuantizedMeshHeader, WatermaskPayload,
    };
    pub use crate::rtin_cpu::ErrorMode;
    pub use crate::splats::{
        build_splats_pyramid, SplatConfig, SplatRefineMode, SplatStats, UpAxis,
    };
    pub use crate::storage::{
        export_sqlite_to_dir, repair_low_zoom_sqlite, DirectorySink, ExportConfig, ExportStats,
        OutputFormat, SqliteSink, SqliteTileReader, TileSink,
    };
    pub use crate::temporal::{build_temporal_tileset, TemporalEpochInput, TemporalStats};
    pub use crate::terrain_glb::TerrainTileFormat;
    pub use crate::tiles3d::{build_3dtiles_pyramid, Tiles3dConfig, Tiles3dStats, VectorFieldMap};
    pub use crate::tiling::{GeoBounds, TileCoord};
    pub use crate::vector_pyramid::{
        build_vector_pyramid, VectorPyramidConfig, VectorPyramidStats, VectorTileFormat,
    };
    pub use crate::voxels::{build_voxels_tileset, VoxelConfig, VoxelStats};
    pub use crate::vrt::{prepare_systematic_imagery_vrt, prepare_systematic_vrt, PreparedVrt};
    pub use crate::watermask_vec::SpatialWaterIndex;
}

pub use crate::prelude::*;
