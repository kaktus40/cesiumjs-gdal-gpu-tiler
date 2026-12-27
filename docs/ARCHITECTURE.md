# Architecture of `cesiumjs-gdal-gpu-tiler`

This document describes the workspace architecture from three complementary views:
1. **Static view** (class-diagram equivalent: modules, `struct`s, `enum`s, relationships, and cross-crate dependencies).
2. **Dynamic view** (sequence diagrams for multi-pass `.osm.pbf` pipelines and *bottom-up* streaming → export → visualization).
3. **Functional view** (end-to-end processing chain from raw data sources to production serving).

---

## 1. Static View (Class Diagram Equivalent)

In Rust, the architecture separates **data (`struct` / `enum`)**, **behavior (`impl` / `trait`)**, and **modular composition**:

```mermaid
classDiagram
    direction TB

    namespace cesium_osm {
        class OsmTagFilter {
            +Vec~OsmTagRule~ rules
            +buildings_3d() OsmTagFilter
            +geocoder_poi() OsmTagFilter
            +match_tags(geom, tags) Option
        }
        class OsmTagRule {
            +String source_layer
            +OsmGeomFilter geometry
            +Vec required_tags
            +Vec~String~ keep_tags
        }
        class OsmFeature {
            +i64 id
            +String source_layer
            +OsmGeom geom
            +Vec attrs
        }
        class OsmGeom {
            <<enumeration>>
            Point([f64; 2])
            Line(Vec)
            Polygon(Vec)
            MultiPolygon(Vec)
        }
        class PagedBitset {
            -HashMap pages
            +insert(id)
            +contains(id) bool
        }
        class PagedCoords {
            -HashMap pages
            +insert(id, lon_e7, lat_e7)
            +get(id) Option
        }
    }

    namespace cesium_tiler_core {
        class PyramidConfig {
            +PathBuf input
            +PathBuf output
            +u8 min_zoom
            +u8 max_zoom
            +f32 max_error
            +OutputFormat output_format
        }
        class ImageryConfig {
            +PathBuf input
            +PathBuf output
            +ImageryScheme scheme
            +ImageryTileFormat tile_format
            +OutputFormat output_format
        }
        class VectorPyramidConfig {
            +Option~PathBuf~ style_path
            +Vec~PathBuf~ inputs
            +VectorTileFormat tile_format
            +OutputFormat output_format
        }
        class Tiles3dConfig {
            +Vec~PathBuf~ inputs
            +PathBuf output
            +u8 leaf_zoom
            +MeshCompression compression
            +DrapeTextureFormat drape_format
            +Option~usize~ min_root_children
            +VectorFieldMap field_map
        }
        class SplatConfig {
            +Vec~PathBuf~ inputs
            +PathBuf output
            +Option origin
            +UpAxis up_axis
            +u8 sh_degree
            +SplatRefineMode refine
        }
        class MeshCompression {
            <<enumeration>>
            None
            Quantize
            Meshopt
        }
        class OutputFormat {
            <<enumeration>>
            Dir
            Sqlite
        }
        class GeoidModel {
            +undulation(lon, lat) f64
        }
        class GpuContext {
            +rtin_error_batch(...)
        }
    }

    namespace cesium_export {
        class ExportCli {
            +PathBuf input
            +PathBuf output
            +Option~PathBuf~ archive
            +ImageryService service
            +Option~PathBuf~ to_mysql
            +Option~PathBuf~ to_postgis
        }
        class TarWriter {
            -Box~dyn Write~ writer
            +create(path) TarWriter
            +write_file(rel_path, data)
            +finish()
        }
    }

    namespace cesium_viewer {
        class ServeSource {
            <<enumeration>>
            Dir(PathBuf)
            Sqlite(SqlitePool)
        }
        class SqlitePool {
            -PathBuf path
            +get() PooledReader
        }
        class GeocoderPool {
            +u64 count
            +search(q, limit)
            +reverse(lon, lat, radius)
        }
    }

    OsmTagFilter *-- OsmTagRule : rules
    OsmFeature *-- OsmGeom : geom
    VectorPyramidConfig ..> OsmTagFilter : uses
    Tiles3dConfig ..> OsmTagFilter : uses
    PyramidConfig *-- OutputFormat
    ImageryConfig *-- OutputFormat
    VectorPyramidConfig *-- OutputFormat
    PyramidConfig ..> GpuContext : dispatches RTIN
    PyramidConfig ..> GeoidModel : applies WGS84
    Tiles3dConfig ..> GeoidModel : clamps Z
    ExportCli ..> TarWriter : --archive .tar/.tar.gz
    ServeSource *-- SqlitePool : pools connections
```

---

## 2. Dynamic View (Sequence Diagrams)

### 2.1 Multi-Pass `.osm.pbf` Reader (`cesium-osm`)

```mermaid
sequenceDiagram
    autonumber
    participant Caller as Caller (build-vector / build3dtiles / build-geocoder)
    participant Orch as cesium_osm::read_osm_pbf_batched
    participant PBF as pbf (PbfFile + BlobScratch / libdeflate)
    participant Dec as decode (Rayon workers)
    participant Idx as index (PagedBitset / PagedCoords)

    Caller->>Orch: path, OsmTagFilter, bbox, batch_size, on_batch
    Orch->>PBF: scan_osm_data_blobs(&file)
    PBF-->>Orch: Vec<BlobIndex> (offsets)

    Note over Orch,Dec: Pass 1 (parallel): Ways & Relations + BlobKinds bitmask
    Orch->>Dec: blobs.par_iter() + map_init(BlobScratch)
    Dec->>PBF: read_decompress_blob_into (pread + libdeflate/flate2)
    Dec->>Dec: parse_ways_and_rels_in_block (lazy StringTable)
    Dec-->>Orch: BlobKinds, PendingWay[], PendingRelation[]

    opt If PendingRelation is non-empty (Pass 1b)
        Orch->>Idx: needed_rel_ways.insert(way_id)
        Orch->>Dec: blobs(has_ways).par_iter() -> parse_rel_way_refs_in_block
        Dec-->>Orch: rel_way_refs (HashMap)
    end

    Orch->>Idx: needed_nodes.insert(node_id)

    Note over Orch,Idx: Pass 2 (parallel, has_nodes blobs only)
    loop in chunks of 256 blobs
        Orch->>Dec: parse_nodes_in_block (skip tags if !has_point_rules)
        Dec-->>Orch: coords (id, lon_e7, lat_e7) + POI Points
        Orch->>Idx: PagedCoords::insert (O(1))
        Orch->>Caller: on_batch(POI batch)
    end

    Note over Orch,Caller: Pass 3 (parallel, O(1) batched resolution)
    loop chunks of batch_size
        Orch->>Dec: resolve_way_batch / resolve_relation_batch (stitch_rings)
        Dec->>Idx: PagedCoords::get(node_id)
        Dec-->>Orch: Vec<OsmFeature> (Polygon / MultiPolygon / Line)
        Orch->>Caller: on_batch(features)
    end
```

### 2.2 *Bottom-up* Generation, Production Export & Visualization

```mermaid
sequenceDiagram
    autonumber
    participant GDAL as GDAL / OGR / OSM PBF
    participant Core as cesium-tiler-core (GPU/CPU + Sink)
    participant DB as SQLite / MBTiles Archive
    participant Exp as cesium-export
    participant Prod as Prod Server (Apache/Nginx + MariaDB)
    participant View as cesium-viewer (HTTP Keep-Alive)

    GDAL->>Core: Super-tile reads (Morton order)
    Core->>Core: Resampling / GPU RTIN / Earcut / Rasterization
    Core->>Core: Bottom-up 2x2 FIFO propagation (z_max -> z=0)
    Core->>DB: Batched transactional writes (PRAGMA page_size=4096)

    alt Static directory export (cesium-export --output dir)
        DB->>Exp: Sequential read (PRAGMA mmap_size=0)
        Exp->>Prod: {z}/{x}/{y}.{terrain|glb|webp} + manifest + .htaccess/nginx.conf
    else Single-archive export (cesium-export --archive out.tar[.gz])
        DB->>Exp: Sequential read in 2048-tile batches
        Exp->>Prod: POSIX USTAR stream (.tar / .tar.gz) with zero intermediate inodes
    else Sharded PMTiles v3 export (cesium-export --to-pmtiles --shards N / --max-shard-size)
        DB->>Exp: Streaming + Hilbert curve + x % N sharding
        Exp->>Prod: *.pmtiles + *_meta.sqlite + *_meta/ (--unpack-meta-json) + *.shards.json
    else MariaDB / PostGIS SQL export (cesium-export --to-mysql / --to-postgis)
        DB->>Exp: Streaming pyramids or addresses table
        Exp->>Prod: SQL dump (.sql.gz) -> MariaDB / PostGIS import
    end

    Prod-->>View: Direct SQLite/MBTiles or directory open
    View-->>Prod: HTTP/1.1 Keep-Alive (CesiumJS + /api/geocode + /api/reverse)
```

---

## 3. Functional View

```mermaid
flowchart LR
    subgraph Sources["Data Sources"]
        S_DEM["DEM / DTM<br/>GeoTIFF, COG, ASC, VRT"]
        S_IMG["Orthoimagery<br/>JP2, GeoTIFF, COG"]
        S_VEC["GIS Vector<br/>GeoParquet, GPKG, SHP, GeoJSON"]
        S_OSM["OpenStreetMap<br/>.osm.pbf (native cesium-osm)"]
        S_3DGS["3D Gaussian Splats<br/>.ply / .splat / .spz"]
        S_PC["Point Clouds<br/>.las / .laz / .copc.laz / .e57"]
        S_MESH["Photogrammetric Mesh<br/>.obj + .mtl / .glb / .gltf"]
        S_IGN["IGN Geoplateforme<br/>cesium-ign-downloader"]
    end

    S_IGN --> S_DEM
    S_IGN --> S_IMG
    S_IGN --> S_VEC

    subgraph Engines["Generation Pipelines"]
        P_TER["cesium-tiler build<br/>quantized-mesh-1.0 Terrain"]
        P_MNH["cesium-tiler build-mnh<br/>MNH Canopy Height (QM / TerrainRGB)"]
        P_IMG["cesium-tiler build-imagery<br/>WebP / JPEG / PNG Pyramid"]
        P_VEC["cesium-tiler build-vector<br/>Mapbox Style -> WebP / PNG / MVT"]
        P_3D["cesium-tiler build3dtiles<br/>OGC 3D Tiles 1.1 (Quantize/Meshopt + WebP/KTX2)"]
        P_PC["cesium-tiler build-pointcloud<br/>OGC 3D Tiles 1.1 POINTS"]
        P_MESH["cesium-tiler build-mesh<br/>Octree + QEM + Sub-Atlas + Draco"]
        P_3DGS["cesium-tiler build-splats<br/>KHR_gaussian_splatting + SPZ2 (.ply/.splat/.spz)"]
        P_BIM["cesium-tiler build-instances / build-citygml / build-ifc / combine-tilesets / convert-tileset<br/>GPU Instancing, CityGML, STEP BIM, Composition &amp; Implicit-to-Explicit"]
        P_GEO["build-geocoder<br/>FTS5 + Trigram + R*Tree Index"]
    end

    S_DEM --> P_TER
    S_DEM --> P_3D
    S_IMG --> P_IMG
    S_VEC --> P_VEC
    S_VEC --> P_MNH
    S_VEC --> P_3D
    S_VEC --> P_GEO
    S_OSM --> P_VEC
    S_OSM --> P_3D
    S_OSM --> P_GEO
    S_3DGS --> P_3DGS
    S_PC --> P_PC
    S_MESH --> P_MESH

    subgraph Containers["Self-Contained Archives (output/)"]
        A_TER["terrain.sqlite"]
        A_IMG["imagery.mbtiles"]
        A_VEC["vector_raster.mbtiles"]
        A_3D["tiles3d.sqlite"]
        A_GEO["addresses.sqlite"]
    end

    P_TER --> A_TER
    P_IMG --> A_IMG
    P_VEC --> A_VEC
    P_3D --> A_3D
    P_GEO --> A_GEO

    subgraph Serving["Preview & Production"]
        VIEW["cesium-viewer<br/>HTTP/1.1 Server (CesiumJS / Unity / Unreal)"]
        EXP_PMT["cesium-export --to-pmtiles<br/>Sharded PMTiles v3 (Zero-Backend)"]
        EXP_DIR["cesium-export (directory)<br/>TMS / Terrain / 3D Tiles + web-config"]
        EXP_TAR["cesium-export --archive<br/>.tar / .tar.gz Archive"]
        EXP_SQL["cesium-export --to-mysql / --to-postgis<br/>MariaDB & PostGIS SQL Dumps"]
    end

    A_TER --> VIEW
    A_IMG --> VIEW
    A_VEC --> VIEW
    A_3D --> VIEW
    A_GEO --> VIEW

    A_TER --> EXP_DIR
    A_IMG --> EXP_DIR
    A_VEC --> EXP_DIR
    A_3D --> EXP_DIR

    A_TER --> EXP_TAR
    A_IMG --> EXP_TAR
    A_VEC --> EXP_TAR
    A_3D --> EXP_TAR

    A_GEO --> EXP_SQL
```
