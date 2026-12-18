//! OGC 3D Tiles 1.1 `implicitTiling` (`.subtree`) binary encoder for
//! `QUADTREE` and `OCTREE` pyramids.
//!
//! Format invariants (OGC 3D Tiles 1.1 §10.6 Subtree File Format):
//! - 24-byte little-endian header: `magic = "subt"`, `version = 1`,
//!   `jsonByteLength` (`u64`), `binaryByteLength` (`u64`).
//! - JSON chunk padded with ASCII spaces (`0x20`) to an 8-byte boundary.
//! - Binary chunk padded with zero bytes (`0x00`) to an 8-byte boundary,
//!   containing LSB-first Morton-ordered availability bitstreams for
//!   `tileAvailability` and `contentAvailability`.

use crate::tiling::{GeoBounds, TileCoord};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;

/// Subdivision scheme for OGC 3D Tiles 1.1 implicit tiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImplicitScheme {
    /// 2D quadtree subdivision (4 children per tile).
    Quadtree,
    /// 3D octree subdivision (8 children per tile).
    Octree,
}

/// Compute the 2D Morton (Z-order) index of `(x, y)`.
#[inline]
pub fn morton2d(x: u32, y: u32) -> usize {
    let mut res = 0usize;
    for bit in 0..16 {
        res |=
            (((x as usize >> bit) & 1) << (2 * bit)) | (((y as usize >> bit) & 1) << (2 * bit + 1));
    }
    res
}

/// Compute the 3D Morton (Z-order) index of `(x, y, z)`.
#[inline]
pub fn morton3d(x: u32, y: u32, z: u32) -> usize {
    let mut res = 0usize;
    for bit in 0..10 {
        res |= (((x as usize >> bit) & 1) << (3 * bit))
            | (((y as usize >> bit) & 1) << (3 * bit + 1))
            | (((z as usize >> bit) & 1) << (3 * bit + 2));
    }
    res
}

/// Total number of nodes in a complete `levels`-deep implicit tree (`levels >= 1`).
#[inline]
pub fn subtree_node_count(scheme: ImplicitScheme, levels: u8) -> usize {
    let base: usize = match scheme {
        ImplicitScheme::Quadtree => 4,
        ImplicitScheme::Octree => 8,
    };
    let mut sum = 0usize;
    let mut pow = 1usize;
    for _ in 0..levels {
        sum += pow;
        pow = pow.saturating_mul(base);
    }
    sum
}

/// Starting bit offset of `level` (`0..levels`) inside a subtree bitstream.
#[inline]
pub fn level_bit_offset(scheme: ImplicitScheme, level: u8) -> usize {
    subtree_node_count(scheme, level)
}

/// Find the deepest common quadtree ancestor `(z_root, x_root, y_root)` covering
/// every coordinate in `coords`.
pub fn common_quadtree_ancestor(coords: &[TileCoord]) -> Option<TileCoord> {
    let first = *coords.first()?;
    let min_z = coords.iter().map(|c| c.z).min()?;
    let mut z = min_z;
    loop {
        let shift0 = first.z - z;
        let rx = first.x >> shift0;
        let ry = first.y >> shift0;
        let all_match = coords.iter().all(|c| {
            let s = c.z - z;
            (c.x >> s) == rx && (c.y >> s) == ry
        });
        if all_match || z == 0 {
            return Some(TileCoord::new(z, rx, ry));
        }
        z -= 1;
    }
}

/// Map a global TMS [`TileCoord`] into `(rel_level, rel_x, rel_y)` relative
/// to `root`.
#[inline]
pub fn relative_quadtree_coord(root: TileCoord, coord: TileCoord) -> (u8, u32, u32) {
    let rel_z = coord.z.saturating_sub(root.z);
    let rx = coord.x.saturating_sub(root.x << rel_z);
    let ry = coord.y.saturating_sub(root.y << rel_z);
    (rel_z, rx, ry)
}

/// Encode a single OGC 3D Tiles 1.1 `.subtree` binary file for a quadtree of
/// depth `levels` (`1..=12`), where `content_coords` lists `(rel_level, rel_x, rel_y)`
/// of every tile that has `.glb` content.
///
/// Ancestor nodes between level `0` and any content node are automatically
/// marked available in `tileAvailability` so implicit traversal reaches all
/// populated leaves.
pub fn encode_quadtree_subtree(levels: u8, content_coords: &[(u8, u32, u32)]) -> Result<Vec<u8>> {
    if levels == 0 || levels > 12 {
        bail!("Quadtree subtree levels must be in 1..=12, got {levels}");
    }
    let total_nodes = subtree_node_count(ImplicitScheme::Quadtree, levels);
    let byte_len = total_nodes.div_ceil(8);
    let mut tile_bits = vec![0u8; byte_len];
    let mut content_bits = vec![0u8; byte_len];
    let mut tile_avail_count = 0usize;
    let mut content_avail_count = 0usize;

    let set_bit = |buf: &mut [u8], bit_idx: usize, count: &mut usize| {
        let byte_i = bit_idx / 8;
        let mask = 1u8 << (bit_idx % 8);
        if (buf[byte_i] & mask) == 0 {
            buf[byte_i] |= mask;
            *count += 1;
        }
    };

    for &(lvl, x, y) in content_coords {
        if lvl >= levels {
            continue;
        }
        let c_idx = level_bit_offset(ImplicitScheme::Quadtree, lvl) + morton2d(x, y);
        set_bit(&mut content_bits, c_idx, &mut content_avail_count);
        for ancestor_lvl in 0..=lvl {
            let shift = lvl - ancestor_lvl;
            let ax = x >> shift;
            let ay = y >> shift;
            let t_idx = level_bit_offset(ImplicitScheme::Quadtree, ancestor_lvl) + morton2d(ax, ay);
            set_bit(&mut tile_bits, t_idx, &mut tile_avail_count);
        }
    }

    let mut bin = Vec::with_capacity(byte_len * 2 + 16);
    bin.extend_from_slice(&tile_bits);
    while !bin.len().is_multiple_of(8) {
        bin.push(0);
    }
    let content_off = bin.len();
    bin.extend_from_slice(&content_bits);
    while !bin.len().is_multiple_of(8) {
        bin.push(0);
    }

    let json_doc = json!({
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": byte_len },
            { "buffer": 0, "byteOffset": content_off, "byteLength": byte_len }
        ],
        "tileAvailability": { "bitstream": 0, "availableCount": tile_avail_count },
        "contentAvailability": [{ "bitstream": 1, "availableCount": content_avail_count }],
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

/// Build an OGC 3D Tiles 1.1 `tileset.json` using `implicitTiling` (`QUADTREE`).
pub fn build_implicit_quadtree_tileset_json(
    root_bounds: GeoBounds,
    min_h: f64,
    max_h: f64,
    root_geometric_error: f64,
    subtree_levels: u8,
    content_uri_template: &str,
) -> Value {
    json!({
        "asset": {
            "version": "1.1",
            "generator": "cesium-tiler (3D Tiles 1.1 implicitTiling)"
        },
        "geometricError": root_geometric_error,
        "root": {
            "boundingVolume": {
                "region": [
                    root_bounds.west.to_radians(),
                    root_bounds.south.to_radians(),
                    root_bounds.east.to_radians(),
                    root_bounds.north.to_radians(),
                    min_h,
                    max_h
                ]
            },
            "geometricError": root_geometric_error,
            "refine": "REPLACE",
            "content": { "uri": content_uri_template },
            "implicitTiling": {
                "subdivisionScheme": "QUADTREE",
                "subtreeLevels": subtree_levels,
                "availableLevels": subtree_levels,
                "subtrees": { "uri": "subtrees/{level}.{x}.{y}.subtree" }
            }
        }
    })
}

/// Write `subtrees/0.0.0.subtree` and return the `implicitTiling` `tileset.json`
/// for a static directory pyramid whose `.glb` tiles were written at `{z}/{x}/{y}.glb`.
///
/// When the common quadtree ancestor `root.z > 0`, tiles are relocated under
/// `implicit/{rel_level}/{rel_x}/{rel_y}.glb` so relative implicit coordinates
/// start cleanly at level `0` without colliding with TMS zoom directories.
pub fn write_implicit_quadtree_dir(
    output_dir: &Path,
    coords: &[TileCoord],
    min_h: f64,
    max_h: f64,
    root_geometric_error: f64,
) -> Result<Value> {
    let Some(root) = common_quadtree_ancestor(coords) else {
        bail!("Cannot build implicitTiling tileset.json from empty coordinate list");
    };
    let max_z = coords.iter().map(|c| c.z).max().unwrap_or(root.z);
    let levels = max_z.saturating_sub(root.z).saturating_add(1).clamp(1, 12);

    let mut rel_coords = Vec::with_capacity(coords.len());
    let uri_template = if root.z > 0 {
        for &c in coords {
            let (rz, rx, ry) = relative_quadtree_coord(root, c);
            if rz < levels {
                let src = output_dir.join(format!("{}/{}/{}.glb", c.z, c.x, c.y));
                let dst = output_dir.join(format!("implicit/{rz}/{rx}/{ry}.glb"));
                if src.exists() {
                    if let Some(p) = dst.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::rename(&src, &dst)?;
                }
                rel_coords.push((rz, rx, ry));
            }
        }
        "implicit/{level}/{x}/{y}.glb"
    } else {
        for &c in coords {
            if c.z < levels {
                rel_coords.push((c.z, c.x, c.y));
            }
        }
        "{level}/{x}/{y}.glb"
    };

    let subtree_bytes = encode_quadtree_subtree(levels, &rel_coords)?;
    let subtree_path = output_dir.join("subtrees/0.0.0.subtree");
    if let Some(parent) = subtree_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&subtree_path, subtree_bytes)?;

    // Ensure root_geometric_error is large enough relative to the root tile's
    // geographic span so CesiumJS refines past empty ancestor levels at Fit Extent.
    let root_bounds = root.bounds();
    let approx_span_m = ((root_bounds.east - root_bounds.west).abs() * 111_320.0)
        .max((root_bounds.north - root_bounds.south).abs() * 111_320.0);
    let effective_root_ge = root_geometric_error.max(approx_span_m * 0.12);

    Ok(build_implicit_quadtree_tileset_json(
        root_bounds,
        min_h,
        max_h,
        effective_root_ge,
        levels,
        uri_template,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_quadtree_subtree_header_and_bitstreams() {
        let coords = vec![(0, 0, 0), (1, 1, 0), (2, 3, 1)];
        let bytes = encode_quadtree_subtree(3, &coords).unwrap();
        assert_eq!(&bytes[0..4], b"subt");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 1);
        let jlen = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let blen = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        assert_eq!(jlen % 8, 0);
        assert_eq!(blen % 8, 0);
        assert_eq!(bytes.len(), 24 + jlen + blen);
        let doc: Value = serde_json::from_slice(&bytes[24..24 + jlen]).unwrap();
        assert_eq!(doc["contentAvailability"][0]["availableCount"], 3);
        // Ancestor (2,3,1) -> (1,1,0) -> (0,0,0), so 3 distinct tiles are available.
        assert_eq!(doc["tileAvailability"]["availableCount"], 3);
    }

    #[test]
    fn finds_common_quadtree_ancestor() {
        let c1 = TileCoord::new(12, 4120, 1080);
        let c2 = TileCoord::new(12, 4121, 1081);
        let root = common_quadtree_ancestor(&[c1, c2]).unwrap();
        assert_eq!(root, TileCoord::new(11, 2060, 540));
        assert_eq!(relative_quadtree_coord(root, c1), (1, 0, 0));
        assert_eq!(relative_quadtree_coord(root, c2), (1, 1, 1));
    }
}
