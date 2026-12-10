//! OGC 3D Tiles 1.1 quadtree node assembly for point-cloud tiles.

use super::math::tile_ecef_translation_transform;
use crate::tiling::TileCoord;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PcTileNode {
    bounding_volume: PcRegion,
    geometric_error: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    refine: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transform: Option<[f64; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<PcContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<PcTileNode>,
}

#[derive(Serialize)]
pub(crate) struct PcRegion {
    region: [f64; 6],
}

#[derive(Serialize)]
pub(crate) struct PcContent {
    uri: String,
}

/// Metadata collected for each encoded point-cloud `.glb` tile prior to quadtree
/// assembly in `tileset.json`.
pub(crate) struct PcTileMeta {
    pub(crate) center: [f64; 3],
    pub(crate) region: [f64; 6],
    pub(crate) rel_uri: String,
}

/// Recursively build an OGC 3D Tiles 1.1 `ADD` quadtree node so container tiles with
/// children never hold a `transform` (which would cascade onto descendant tiles), and
/// every content tile lives in a transform-isolated leaf (`geometricError = 0.0`).
pub(crate) fn build_pc_node(
    coord: TileCoord,
    min_z: u8,
    needed: &BTreeSet<TileCoord>,
    tile_map: &BTreeMap<TileCoord, PcTileMeta>,
) -> PcTileNode {
    let mut children: Vec<PcTileNode> = Vec::new();
    let cz = coord.z + 1;
    let cx = coord.x * 2;
    let cy = coord.y * 2;
    for dy in 0..2 {
        for dx in 0..2 {
            let child_coord = TileCoord::new(cz, cx + dx, cy + dy);
            if needed.contains(&child_coord) {
                children.push(build_pc_node(child_coord, min_z, needed, tile_map));
            }
        }
    }

    let mut reg = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut merge_region = |r: [f64; 6]| {
        reg[0] = reg[0].min(r[0]);
        reg[1] = reg[1].min(r[1]);
        reg[2] = reg[2].max(r[2]);
        reg[3] = reg[3].max(r[3]);
        reg[4] = reg[4].min(r[4]);
        reg[5] = reg[5].max(r[5]);
    };
    if let Some(meta) = tile_map.get(&coord) {
        merge_region(meta.region);
    }
    for cn in &children {
        merge_region(cn.bounding_volume.region);
    }

    if let Some(meta) = tile_map.get(&coord) {
        if children.is_empty() {
            PcTileNode {
                bounding_volume: PcRegion {
                    region: meta.region,
                },
                geometric_error: 0.0,
                refine: Some("ADD"),
                transform: Some(tile_ecef_translation_transform(meta.center)),
                content: Some(PcContent {
                    uri: meta.rel_uri.clone(),
                }),
                children: Vec::new(),
            }
        } else {
            let geom_err = 512.0 / (1u64 << coord.z.saturating_sub(min_z).min(12)) as f64;
            let content_leaf = PcTileNode {
                bounding_volume: PcRegion {
                    region: meta.region,
                },
                geometric_error: 0.0,
                refine: Some("ADD"),
                transform: Some(tile_ecef_translation_transform(meta.center)),
                content: Some(PcContent {
                    uri: meta.rel_uri.clone(),
                }),
                children: Vec::new(),
            };
            children.insert(0, content_leaf);
            PcTileNode {
                bounding_volume: PcRegion { region: reg },
                geometric_error: geom_err,
                refine: Some("ADD"),
                transform: None,
                content: None,
                children,
            }
        }
    } else {
        let geom_err = 512.0 / (1u64 << coord.z.saturating_sub(min_z).min(12)) as f64;
        PcTileNode {
            bounding_volume: PcRegion { region: reg },
            geometric_error: geom_err,
            refine: Some("ADD"),
            transform: None,
            content: None,
            children,
        }
    }
}
