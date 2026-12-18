//! Volumetric 3D Tiles (`3DTILES_content_voxels`) generator from multi-band
//! GeoTIFF / NetCDF / Zarr rasters (via GDAL) into OGC 3D Tiles 1.1 octree
//! `.glb` + `.subtree` pyramids.
//!
//! Role in the pipeline: reads `N` raster bands from a GDAL dataset as `Z`
//! vertical slices (`band 1..=N` -> `z = 0..N-1`), resamples each slice to
//! `(nx, ny)` in WGS84 (`EPSG:4326`), packs the normalized `f32` voxel scalar
//! field into a glTF 2.0 `.glb` (`EXT_structural_metadata` property
//! attribute), and emits `tileset.json` + `subtrees/0.0.0.0.subtree` using
//! `3DTILES_content_voxels` and `OCTREE` `implicitTiling`.

use crate::gdal_io::DemMetadata;
use crate::implicit_tiling::{morton3d, subtree_node_count, ImplicitScheme};
use crate::tiling::GeoBounds;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Configuration for [`build_voxels_tileset`].
#[derive(Debug, Clone)]
pub struct VoxelConfig {
    /// Input multi-band GeoTIFF, NetCDF, or Zarr dataset readable by GDAL.
    pub input: PathBuf,
    /// Output static directory (`tileset.json`, `subtrees/`, `0/0/0/0.glb`).
    pub output: PathBuf,
    /// Base elevation (WGS84 meters) of slice `z = 0` (default: `0.0`).
    pub min_height_m: f64,
    /// Top elevation (WGS84 meters) of slice `z = nz - 1` (default: `500.0`).
    pub max_height_m: f64,
    /// Target X/Y voxel grid resolution per slice (default: `32`, clamped `2..=128`).
    pub grid_xy: usize,
    /// Property name in `EXT_structural_metadata` (default: `"value"`).
    pub property_name: String,
    /// Geometric error (meters) of the root voxel tile (default: `128.0`).
    pub geometric_error: f64,
}

impl Default for VoxelConfig {
    fn default() -> Self {
        Self {
            input: PathBuf::new(),
            output: PathBuf::from("./output/voxels"),
            min_height_m: 0.0,
            max_height_m: 500.0,
            grid_xy: 32,
            property_name: "value".to_string(),
            geometric_error: 128.0,
        }
    }
}

/// Summary metrics returned by [`build_voxels_tileset`].
#[derive(Debug, Clone)]
pub struct VoxelStats {
    /// Grid dimensions `[nx, ny, nz]`.
    pub dimensions: [usize; 3],
    /// Total voxel count (`nx * ny * nz`).
    pub voxel_count: usize,
    /// Minimum scalar value across all voxels.
    pub min_value: f32,
    /// Maximum scalar value across all voxels.
    pub max_value: f32,
    /// Total `.glb` payload size in bytes.
    pub glb_bytes: usize,
}

/// Encode a single `OCTREE` level-1 `.subtree` (`subtrees/0.0.0.0.subtree`)
/// marking the root tile `(0, 0, 0, 0)` available.
pub fn encode_octree_root_subtree() -> Result<Vec<u8>> {
    let total = subtree_node_count(ImplicitScheme::Octree, 1);
    let idx = morton3d(0, 0, 0);
    debug_assert_eq!(total, 1);
    debug_assert_eq!(idx, 0);

    let bin = vec![0x01u8, 0, 0, 0, 0, 0, 0, 0];
    let json_doc = json!({
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": 1 }],
        "tileAvailability": { "constant": 1 },
        "contentAvailability": [{ "bitstream": 0, "availableCount": 1 }],
        "childSubtreeAvailability": { "constant": 0 }
    });
    let mut json_bytes = serde_json::to_vec(&json_doc)?;
    while !json_bytes.len().is_multiple_of(8) {
        json_bytes.push(b' ');
    }

    let mut out = Vec::with_capacity(24 + json_bytes.len() + bin.len());
    out.extend_from_slice(b"subt");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(json_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&(bin.len() as u64).to_le_bytes());
    out.extend_from_slice(&json_bytes);
    out.extend_from_slice(&bin);
    Ok(out)
}

/// Encode a scalar `f32` voxel grid `(nx * ny * nz)` into a `.glb` payload with
/// `EXT_structural_metadata` (`propertyAttributes` + `bufferView` 0).
pub fn encode_voxel_glb(values: &[f32], property_name: &str) -> Result<Vec<u8>> {
    if values.is_empty() {
        bail!("Cannot encode empty voxel grid");
    }
    let mut bin = Vec::with_capacity(values.len() * 4);
    for &v in values {
        let safe = if v.is_finite() { v } else { 0.0 };
        bin.extend_from_slice(&safe.to_le_bytes());
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let gltf = json!({
        "asset": { "version": "2.0", "generator": "cesium-tiler build-voxels" },
        "extensionsUsed": ["EXT_structural_metadata"],
        "extensions": {
            "EXT_structural_metadata": {
                "schema": {
                    "id": "voxel_schema",
                    "classes": {
                        "voxel": {
                            "properties": {
                                property_name: {
                                    "type": "SCALAR",
                                    "componentType": "FLOAT32"
                                }
                            }
                        }
                    }
                },
                "propertyAttributes": [{
                    "class": "voxel",
                    "properties": {
                        property_name: {
                            "attribute": "_VOXEL_VALUE"
                        }
                    }
                }]
            }
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{
            "primitives": [{
                "mode": 0,
                "attributes": {
                    "_VOXEL_VALUE": 0
                }
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [{
            "buffer": 0,
            "byteOffset": 0,
            "byteLength": bin.len()
        }],
        "accessors": [{
            "bufferView": 0,
            "componentType": 5126,
            "count": values.len(),
            "type": "SCALAR"
        }]
    });

    let mut json_bytes = serde_json::to_vec(&gltf)?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(&0x46546C67u32.to_le_bytes());
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);
    Ok(glb)
}

/// Build an OGC 3D Tiles 1.1 `3DTILES_content_voxels` `tileset.json` document.
#[allow(clippy::too_many_arguments)]
pub fn build_voxel_tileset_json(
    bounds: GeoBounds,
    min_h: f64,
    max_h: f64,
    dimensions: [usize; 3],
    property_name: &str,
    min_val: f32,
    max_val: f32,
    geometric_error: f64,
) -> Value {
    json!({
        "asset": {
            "version": "1.1",
            "generator": "cesium-tiler build-voxels"
        },
        "extensionsUsed": ["3DTILES_content_voxels"],
        "extensionsRequired": ["3DTILES_content_voxels"],
        "schema": {
            "id": "voxel_schema",
            "classes": {
                "voxel": {
                    "properties": {
                        property_name: {
                            "type": "SCALAR",
                            "componentType": "FLOAT32",
                            "min": min_val,
                            "max": max_val
                        }
                    }
                }
            }
        },
        "geometricError": geometric_error,
        "root": {
            "boundingVolume": {
                "region": [
                    bounds.west.to_radians(),
                    bounds.south.to_radians(),
                    bounds.east.to_radians(),
                    bounds.north.to_radians(),
                    min_h,
                    max_h
                ]
            },
            "geometricError": geometric_error,
            "refine": "REPLACE",
            "content": {
                "uri": "{level}/{x}/{y}/{z}.glb",
                "extensions": {
                    "3DTILES_content_voxels": {
                        "dimensions": dimensions,
                        "class": "voxel"
                    }
                }
            },
            "implicitTiling": {
                "subdivisionScheme": "OCTREE",
                "subtreeLevels": 1,
                "availableLevels": 1,
                "subtrees": { "uri": "subtrees/{level}.{x}.{y}.{z}.subtree" }
            }
        }
    })
}

/// Read a multi-band GDAL raster and emit a `3DTILES_content_voxels` static
/// directory (`tileset.json`, `subtrees/0.0.0.0.subtree`, `0/0/0/0.glb`).
pub fn build_voxels_tileset(cfg: &VoxelConfig) -> Result<VoxelStats> {
    let nx = cfg.grid_xy.clamp(2, 128);
    let ny = cfg.grid_xy.clamp(2, 128);
    let (bounds, nodata_opt, bands) = DemMetadata::read_multiband_f32(&cfg.input, nx, ny)?;
    let nz = bands.len();
    let nodata = nodata_opt.unwrap_or(f64::NAN);

    let mut values = Vec::with_capacity(nx * ny * nz);
    let mut min_val = f32::INFINITY;
    let mut max_val = f32::NEG_INFINITY;

    for slice in &bands {
        for &v in slice {
            let clean =
                if !v.is_finite() || (nodata.is_finite() && (v as f64 - nodata).abs() < 1e-6) {
                    0.0
                } else {
                    min_val = min_val.min(v);
                    max_val = max_val.max(v);
                    v
                };
            values.push(clean);
        }
    }
    if !min_val.is_finite() {
        min_val = 0.0;
        max_val = 0.0;
    }

    let glb = encode_voxel_glb(&values, &cfg.property_name)?;
    let subtree = encode_octree_root_subtree()?;
    let ts_json = build_voxel_tileset_json(
        bounds,
        cfg.min_height_m,
        cfg.max_height_m,
        [nx, ny, nz],
        &cfg.property_name,
        min_val,
        max_val,
        cfg.geometric_error,
    );

    write_voxel_dir(&cfg.output, &glb, &subtree, &ts_json)?;

    Ok(VoxelStats {
        dimensions: [nx, ny, nz],
        voxel_count: values.len(),
        min_value: min_val,
        max_value: max_val,
        glb_bytes: glb.len(),
    })
}

fn write_voxel_dir(out_dir: &Path, glb: &[u8], subtree: &[u8], ts_json: &Value) -> Result<()> {
    let tile_path = out_dir.join("0/0/0/0.glb");
    let sub_path = out_dir.join("subtrees/0.0.0.0.subtree");
    if let Some(p) = tile_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    if let Some(p) = sub_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&tile_path, glb)?;
    std::fs::write(&sub_path, subtree)?;
    std::fs::write(
        out_dir.join("tileset.json"),
        serde_json::to_string_pretty(ts_json)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_voxel_glb_subtree_and_tileset_json() {
        let vals = vec![1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let glb = encode_voxel_glb(&vals, "temperature").unwrap();
        assert_eq!(&glb[..4], b"glTF");
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let g: Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        assert_eq!(g["extensionsUsed"], json!(["EXT_structural_metadata"]));

        let sub = encode_octree_root_subtree().unwrap();
        assert_eq!(&sub[..4], b"subt");

        let bounds = GeoBounds::new(2.28, 48.85, 2.30, 48.87);
        let ts =
            build_voxel_tileset_json(bounds, 0.0, 200.0, [2, 2, 2], "temperature", 1.0, 8.0, 64.0);
        assert_eq!(
            ts["root"]["content"]["extensions"]["3DTILES_content_voxels"]["dimensions"],
            json!([2, 2, 2])
        );
        assert_eq!(ts["root"]["implicitTiling"]["subdivisionScheme"], "OCTREE");
    }
}
