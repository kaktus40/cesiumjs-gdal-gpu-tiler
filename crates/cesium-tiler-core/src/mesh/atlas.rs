//! # Texture Atlas Packing (MaxRects) and UV Remapping
//!
//! This module implements **Increment 3D** of the photogrammetric mesh pipeline:
//! repacking the (possibly many) per-material textures of a mesh tile into a
//! single square atlas texture, and remapping the mesh UVs so they point into
//! the atlas. Packing many small textures into one atlas avoids redundant GPU
//! texture uploads and sampler switches per tile.
//!
//! ## Beginner's Mental Model
//!
//! A photogrammetric mesh references many material textures (one per material).
//! Rendering a tile with 20 materials means 20 texture binds. By packing all of
//! those textures into one big "atlas" image (like a sprite sheet) and rewriting
//! the UV coordinates to point at the right sub-rectangle, the tile needs only
//! one texture bind.
//!
//! ## Algorithm
//!
//! We use the **MaxRects** bin-packing algorithm (Jukka Jylänki, 2010): each
//! input rectangle is placed into the first free rectangle that fits it, choosing
//! the placement that minimises the shorter leftover side ("Best Short Side
//! Fit"). Free rectangles are split into up to four sub-rectangles and pruned of
//! redundant (fully-contained) entries. Optional 90° rotation is tried when it
//! improves fit.
//!
//! ## Scope
//!
//! This module is **purely algorithmic**: it computes the packing layout and
//! remaps UVs. It does **not** perform image I/O or pixel compositing; the
//! caller is responsible for blitting source textures into the atlas image at the
//! returned rectangles (e.g. via the `image` crate). This keeps the module
//! dependency-free and trivially testable.

use std::collections::HashMap;

use crate::mesh::types::ObjMesh;

/// A packed rectangle inside an atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasRect {
    /// Left edge in atlas pixels.
    pub x: u32,
    /// Top edge in atlas pixels.
    pub y: u32,
    /// Width in atlas pixels (stored orientation).
    pub w: u32,
    /// Height in atlas pixels (stored orientation).
    pub h: u32,
    /// Whether the source texture was rotated 90° clockwise when packed.
    pub rotated: bool,
    /// Index of the material this rectangle corresponds to.
    pub material: usize,
}

/// Result of a packing run: atlas dimensions and packed rectangles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasLayout {
    /// Atlas width in pixels.
    pub width: u32,
    /// Atlas height in pixels.
    pub height: u32,
    /// Packed rectangles, one per input texture.
    pub rects: Vec<AtlasRect>,
}

/// Configuration for atlas packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasConfig {
    /// Maximum atlas side length in pixels (e.g. 2048 or 4096).
    pub max_size: u32,
    /// Whether to try 90° rotation when it improves fit.
    pub allow_rotation: bool,
}

impl Default for AtlasConfig {
    fn default() -> Self {
        Self {
            max_size: 2048,
            allow_rotation: true,
        }
    }
}

/// A placement record: (x, y, w, h, rotated).
type Placement = (u32, u32, u32, u32, bool);

/// Internal free rectangle used by MaxRects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FreeRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

fn intersects(a: &FreeRect, b: &FreeRect) -> bool {
    a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
}

fn contained(a: &FreeRect, b: &FreeRect) -> bool {
    b.x <= a.x && b.y <= a.y && b.x + b.w >= a.x + a.w && b.y + b.h >= a.y + a.h
}

/// Pack a list of `(width, height)` rectangles (one per material, in material
/// index order) into a square atlas of at most `config.max_size` pixels per side.
///
/// Returns `None` if any rectangle does not fit even alone, or if the set cannot
/// be packed within `max_size`.
pub fn pack_rects(inputs: &[(u32, u32)], config: &AtlasConfig) -> Option<AtlasLayout> {
    if inputs.is_empty() {
        return Some(AtlasLayout {
            width: 0,
            height: 0,
            rects: Vec::new(),
        });
    }
    // Reject oversized inputs up front.
    for &(w, h) in inputs {
        let fits_normal = w <= config.max_size && h <= config.max_size;
        let fits_rotated = config.allow_rotation && h <= config.max_size && w <= config.max_size;
        if !fits_normal && !fits_rotated {
            return None;
        }
    }

    // Sort input indices by height desc, then width desc (stable heuristic).
    let mut order: Vec<usize> = (0..inputs.len()).collect();
    order.sort_by(|&a, &b| {
        inputs[b]
            .1
            .cmp(&inputs[a].1)
            .then(inputs[b].0.cmp(&inputs[a].0))
    });

    let mut free: Vec<FreeRect> = vec![FreeRect {
        x: 0,
        y: 0,
        w: config.max_size,
        h: config.max_size,
    }];
    // placements[idx] = (x, y, w, h, rotated)
    let mut placements: Vec<Option<Placement>> = vec![None; inputs.len()];

    for &idx in &order {
        let (iw, ih) = inputs[idx];
        let mut best_score: u32 = u32::MAX;

        let mut best_rotated = false;
        let mut best_x = 0u32;
        let mut best_y = 0u32;
        let mut best_w = iw;
        let mut best_h = ih;

        for fr in free.iter() {
            // Normal orientation.
            if fr.w >= iw && fr.h >= ih {
                let score = (fr.w - iw).min(fr.h - ih);
                if score < best_score {
                    best_score = score;
                    best_rotated = false;
                    best_x = fr.x;
                    best_y = fr.y;
                    best_w = iw;
                    best_h = ih;
                }
            }
            // Rotated orientation.
            if config.allow_rotation && iw != ih && fr.w >= ih && fr.h >= iw {
                let score = (fr.w - ih).min(fr.h - iw);
                if score < best_score {
                    best_score = score;
                    best_rotated = true;
                    best_x = fr.x;
                    best_y = fr.y;
                    best_w = ih;
                    best_h = iw;
                }
            }
        }

        if best_score == u32::MAX {
            return None;
        }
        let placed_rect = FreeRect {
            x: best_x,
            y: best_y,
            w: best_w,
            h: best_h,
        };

        // Split free rectangles that intersect the placed one.
        let mut new_free: Vec<FreeRect> = Vec::new();
        let mut i = 0;
        while i < free.len() {
            let r = free[i];
            if intersects(&r, &placed_rect) {
                // Left
                if placed_rect.x > r.x {
                    new_free.push(FreeRect {
                        x: r.x,
                        y: r.y,
                        w: placed_rect.x - r.x,
                        h: r.h,
                    });
                }
                // Right
                if placed_rect.x + placed_rect.w < r.x + r.w {
                    new_free.push(FreeRect {
                        x: placed_rect.x + placed_rect.w,
                        y: r.y,
                        w: r.x + r.w - (placed_rect.x + placed_rect.w),
                        h: r.h,
                    });
                }
                // Bottom (below placed)
                if placed_rect.y > r.y {
                    new_free.push(FreeRect {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: placed_rect.y - r.y,
                    });
                }
                // Top (above placed)
                if placed_rect.y + placed_rect.h < r.y + r.h {
                    new_free.push(FreeRect {
                        x: r.x,
                        y: placed_rect.y + placed_rect.h,
                        w: r.w,
                        h: r.y + r.h - (placed_rect.y + placed_rect.h),
                    });
                }
                free.remove(i);
            } else {
                i += 1;
            }
        }
        free.extend(new_free);

        // Prune contained free rects.
        prune_free(&mut free);

        placements[idx] = Some((best_x, best_y, best_w, best_h, best_rotated));
    }

    // Compute tight atlas bounds.
    let mut w_max = 0u32;
    let mut h_max = 0u32;
    for p in placements.iter().flatten() {
        w_max = w_max.max(p.0 + p.2);
        h_max = h_max.max(p.1 + p.3);
    }

    let mut rects = Vec::with_capacity(inputs.len());
    for (idx, p) in placements.iter().enumerate() {
        if let Some((x, y, w, h, rotated)) = p {
            rects.push(AtlasRect {
                x: *x,
                y: *y,
                w: *w,
                h: *h,
                rotated: *rotated,
                material: idx,
            });
        }
    }
    // Sort rects by material index for deterministic output.
    rects.sort_by_key(|r| r.material);

    Some(AtlasLayout {
        width: w_max,
        height: h_max,
        rects,
    })
}

fn prune_free(free: &mut Vec<FreeRect>) {
    let mut i = 0;
    while i < free.len() {
        let mut removed = false;
        let mut j = 0;
        while j < free.len() {
            if i == j {
                j += 1;
                continue;
            }
            if contained(&free[i], &free[j]) {
                free.remove(i);
                removed = true;
                break;
            }
            j += 1;
        }
        if !removed {
            i += 1;
        }
    }
}

/// Remap the UVs of `mesh` so that each triangle's UVs point into the
/// sub-rectangle of `layout` corresponding to its material.
///
/// Triangles whose material has no packed rectangle (or material == -1) are
/// left untouched. UVs are assumed to be in `[0, 1]` within the source texture.
pub fn remap_mesh_uvs(mesh: &mut ObjMesh, layout: &AtlasLayout) {
    if layout.width == 0 || layout.height == 0 {
        return;
    }
    let mut mat_rect: HashMap<usize, &AtlasRect> = HashMap::new();
    for r in &layout.rects {
        mat_rect.insert(r.material, r);
    }
    let aw = layout.width as f32;
    let ah = layout.height as f32;
    // Snapshot originals so shared UV indices are remapped exactly once.
    let originals: Vec<(f32, f32)> = mesh.uvs.iter().map(|u| (u.u, u.v)).collect();
    let mut visited: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for tri in &mesh.triangles {
        if tri.material < 0 {
            continue;
        }
        let Some(rect) = mat_rect.get(&(tri.material as usize)) else {
            continue;
        };
        for &uv_idx in &tri.vt {
            if uv_idx < 0 {
                continue;
            }
            let i = uv_idx as usize;
            if i >= mesh.uvs.len() {
                continue;
            }
            if !visited.insert(i) {
                continue;
            }
            let (u, v) = originals[i];
            if rect.rotated {
                mesh.uvs[i].u = (rect.x as f32 + v * rect.w as f32) / aw;
                mesh.uvs[i].v = (rect.y as f32 + (1.0 - u) * rect.h as f32) / ah;
            } else {
                mesh.uvs[i].u = (rect.x as f32 + u * rect.w as f32) / aw;
                mesh.uvs[i].v = (rect.y as f32 + v * rect.h as f32) / ah;
            }
        }
    }
}

/// Convenience: pack textures for an [`ObjMesh`] given per-material texture
/// dimensions. `texture_dims[material_index] = Some((width, height))`.
pub fn pack_for_mesh(
    mesh: &ObjMesh,
    texture_dims: &[Option<(u32, u32)>],
    config: &AtlasConfig,
) -> Option<AtlasLayout> {
    let n = mesh.materials.len().max(texture_dims.len());
    let mut inputs: Vec<(u32, u32)> = vec![(0, 0); n];
    let mut has_any = false;
    for (i, dims) in texture_dims.iter().enumerate() {
        if i >= n {
            break;
        }
        if let Some((w, h)) = dims {
            inputs[i] = (*w, *h);
            has_any = true;
        } else {
            inputs[i] = (0, 0);
        }
    }
    // Drop zero-size entries? Keep them but they occupy no space; better to
    // only pack materials that actually have textures.
    let mut filtered: Vec<(usize, (u32, u32))> = Vec::new();
    for (i, d) in inputs.iter().enumerate() {
        if d.0 > 0 && d.1 > 0 {
            filtered.push((i, *d));
        }
    }
    if !has_any || filtered.is_empty() {
        return Some(AtlasLayout {
            width: 0,
            height: 0,
            rects: Vec::new(),
        });
    }
    // Build a compact input list and remember material mapping.
    let compact_inputs: Vec<(u32, u32)> = filtered.iter().map(|(_, d)| *d).collect();
    let mat_map: Vec<usize> = filtered.iter().map(|(m, _)| *m).collect();
    let layout = pack_rects(&compact_inputs, config)?;
    // Remap material indices in rects.
    let mut rects = layout.rects;
    for r in &mut rects {
        r.material = mat_map[r.material];
    }
    Some(AtlasLayout {
        width: layout.width,
        height: layout.height,
        rects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_rect_packs_at_origin() {
        let r = pack_rects(&[(32, 32)], &AtlasConfig::default()).unwrap();
        assert_eq!(r.width, 32);
        assert_eq!(r.height, 32);
        assert_eq!(r.rects.len(), 1);
        assert_eq!((r.rects[0].x, r.rects[0].y), (0, 0));
    }

    #[test]
    fn two_rects_no_overlap() {
        let r = pack_rects(&[(32, 32), (32, 32)], &AtlasConfig::default()).unwrap();
        assert!(r.width <= 64 && r.height <= 64);
        let a = &r.rects[0];
        let b = &r.rects[1];
        // no overlap
        let overlap = a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y;
        assert!(!overlap);
    }

    #[test]
    fn oversized_returns_none() {
        let cfg = AtlasConfig {
            max_size: 16,
            allow_rotation: false,
        };
        assert!(pack_rects(&[(32, 32)], &cfg).is_none());
    }

    #[test]
    fn empty_input() {
        let r = pack_rects(&[], &AtlasConfig::default()).unwrap();
        assert_eq!(r.rects.len(), 0);
    }

    #[test]
    fn rotation_helps_fit() {
        // A 3x5 and 5x3 should pack into 5x5 (or 6x5) with rotation.
        let cfg = AtlasConfig {
            max_size: 8,
            allow_rotation: true,
        };
        let r = pack_rects(&[(3, 5), (5, 3)], &cfg);
        assert!(r.is_some());
    }

    #[test]
    fn rotation_disabled_may_fail() {
        let cfg = AtlasConfig {
            max_size: 5,
            allow_rotation: false,
        };
        // 3x5 + 5x3 cannot both fit in 5x5 without rotation? 3x5 takes full height; 5x3 needs width 5 height 3 -> fits in remaining 2x5? no (width 2<5). So None.
        let r = pack_rects(&[(3, 5), (5, 3)], &cfg);
        // With no rotation, second rect (5x3) needs 5 wide, only 2 wide free -> None.
        assert!(r.is_none());
    }

    #[test]
    fn remap_uvs_basic() {
        use crate::mesh::types::{ObjMesh, ObjTriangle, ObjUv, ObjVertex};
        let mut mesh = ObjMesh::default();
        mesh.vertices.push(ObjVertex {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        });
        mesh.uvs.push(ObjUv { u: 0.0, v: 0.0 });
        mesh.uvs.push(ObjUv { u: 1.0, v: 1.0 });
        mesh.triangles.push(ObjTriangle {
            v: [0, 0, 0],
            vt: [0, 1, 0],
            vn: [-1, -1, -1],
            material: 0,
        });
        let layout = AtlasLayout {
            width: 64,
            height: 64,
            rects: vec![AtlasRect {
                x: 10,
                y: 20,
                w: 32,
                h: 16,
                rotated: false,
                material: 0,
            }],
        };
        remap_mesh_uvs(&mut mesh, &layout);
        // uv0: (0,0) -> (10/64, 20/64)
        assert!((mesh.uvs[0].u - 10.0 / 64.0).abs() < 1e-5);
        assert!((mesh.uvs[0].v - 20.0 / 64.0).abs() < 1e-5);
        // uv1: (1,1) -> ((10+32)/64, (20+16)/64)
        assert!((mesh.uvs[1].u - 42.0 / 64.0).abs() < 1e-5);
        assert!((mesh.uvs[1].v - 36.0 / 64.0).abs() < 1e-5);
    }

    #[test]
    fn pack_for_mesh_filters_zero() {
        use crate::mesh::types::ObjMesh;
        let mesh = ObjMesh::default();
        let dims = vec![None, Some((16, 16))];
        let layout = pack_for_mesh(&mesh, &dims, &AtlasConfig::default()).unwrap();
        assert_eq!(layout.rects.len(), 1);
        assert_eq!(layout.rects[0].material, 1);
    }
}
