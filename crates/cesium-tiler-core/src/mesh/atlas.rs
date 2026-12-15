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

/// Result of building a per-tile cropped, optionally downsampled, and packed
/// `RGBA8` texture sub-atlas for a single sub-mesh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmeshAtlas {
    /// Width of the composited sub-atlas in pixels.
    pub width: u32,
    /// Height of the composited sub-atlas in pixels.
    pub height: u32,
    /// Tightly packed row-major `RGBA8` pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// 2x2 box-filter downsample of an `RGBA8` buffer (`w x h` -> `max(1, w/2) x max(1, h/2)`).
fn downsample_rgba_2x(w: u32, h: u32, src: &[u8]) -> (u32, u32, Vec<u8>) {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let mut dst = vec![0u8; (nw * nh * 4) as usize];
    for dy in 0..nh {
        let sy0 = (dy * 2).min(h - 1);
        let sy1 = (sy0 + 1).min(h - 1);
        for dx in 0..nw {
            let sx0 = (dx * 2).min(w - 1);
            let sx1 = (sx0 + 1).min(w - 1);
            let idxs = [
                ((sy0 * w + sx0) * 4) as usize,
                ((sy0 * w + sx1) * 4) as usize,
                ((sy1 * w + sx0) * 4) as usize,
                ((sy1 * w + sx1) * 4) as usize,
            ];
            let out_i = ((dy * nw + dx) * 4) as usize;
            for c in 0..4 {
                let sum = src[idxs[0] + c] as u32
                    + src[idxs[1] + c] as u32
                    + src[idxs[2] + c] as u32
                    + src[idxs[3] + c] as u32;
                dst[out_i + c] = (sum / 4) as u8;
            }
        }
    }
    (nw, nh, dst)
}

struct CropSpec {
    compact_idx: usize,
    u0: f32,
    v0: f32,
    du: f32,
    dv: f32,
    wrap: bool,
}

/// Build a per-tile sub-atlas for `sub` by:
/// 1. Selecting only materials actually referenced by `sub.triangles`.
/// 2. Cropping each material's texture to the UV bounding box used by `sub`
///    (when UVs lie in `[0, 1]`, with a 1 px gutter).
/// 3. Optionally downsampling `downsample_shift` times (e.g. for coarse LODs).
/// 4. Packing the cropped rectangles via MaxRects, remapping `sub.uvs`, and
///    compositing the final `RGBA8` sub-atlas.
pub fn build_submesh_atlas(
    sub: &mut ObjMesh,
    textures: &[Option<(u32, u32, Vec<u8>)>],
    config: &AtlasConfig,
    downsample_shift: u32,
) -> Option<SubmeshAtlas> {
    if sub.triangles.is_empty() || textures.is_empty() {
        return None;
    }

    // Track per-material UV bounds in this sub-mesh.
    let mut uv_bounds: HashMap<usize, (f32, f32, f32, f32, bool)> = HashMap::new();
    for tri in &sub.triangles {
        if tri.material < 0 {
            continue;
        }
        let m = tri.material as usize;
        if !matches!(textures.get(m), Some(Some(_))) {
            continue;
        }
        let entry = uv_bounds.entry(m).or_insert((
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
            true,
        ));
        for &uv_idx in &tri.vt {
            if uv_idx < 0 {
                continue;
            }
            if let Some(uv) = sub.uvs.get(uv_idx as usize) {
                entry.0 = entry.0.min(uv.u);
                entry.1 = entry.1.max(uv.u);
                entry.2 = entry.2.min(uv.v);
                entry.3 = entry.3.max(uv.v);
                if uv.u < -1e-4 || uv.u > 1.0 + 1e-4 || uv.v < -1e-4 || uv.v > 1.0 + 1e-4 {
                    entry.4 = false;
                }
            }
        }
    }

    if uv_bounds.is_empty() {
        return None;
    }

    let mut used_mats: Vec<usize> = uv_bounds.keys().copied().collect();
    used_mats.sort_unstable();

    let mut cropped: Vec<Option<(u32, u32, Vec<u8>)>> = Vec::with_capacity(used_mats.len());
    let mut pack_inputs: Vec<(u32, u32)> = Vec::with_capacity(used_mats.len());
    let mut specs: HashMap<usize, CropSpec> = HashMap::with_capacity(used_mats.len());

    for (compact_idx, &m) in used_mats.iter().enumerate() {
        let (sw, sh, ref src) = textures[m].as_ref()?;
        let (u_min, u_max, v_min, v_max, in_unit) = uv_bounds[&m];

        let (mut cw, mut ch, mut buf, u0, v0, du, dv, wrap) =
            if in_unit && u_min.is_finite() && u_max > u_min && v_max > v_min {
                let u_lo = u_min.clamp(0.0, 1.0);
                let u_hi = u_max.clamp(0.0, 1.0);
                let v_lo = v_min.clamp(0.0, 1.0);
                let v_hi = v_max.clamp(0.0, 1.0);
                let x0 = ((u_lo * *sw as f32).floor() as i32 - 1).clamp(0, *sw as i32 - 1) as u32;
                let x1 =
                    ((u_hi * *sw as f32).ceil() as i32 + 1).clamp(x0 as i32 + 1, *sw as i32) as u32;
                let y0 = ((v_lo * *sh as f32).floor() as i32 - 1).clamp(0, *sh as i32 - 1) as u32;
                let y1 =
                    ((v_hi * *sh as f32).ceil() as i32 + 1).clamp(y0 as i32 + 1, *sh as i32) as u32;
                let cw = x1 - x0;
                let ch = y1 - y0;
                let mut crop = Vec::with_capacity((cw * ch * 4) as usize);
                for row in y0..y1 {
                    let start = ((row * *sw + x0) * 4) as usize;
                    let end = start + (cw * 4) as usize;
                    crop.extend_from_slice(&src[start..end]);
                }
                (
                    cw,
                    ch,
                    crop,
                    x0 as f32 / *sw as f32,
                    y0 as f32 / *sh as f32,
                    cw as f32 / *sw as f32,
                    ch as f32 / *sh as f32,
                    false,
                )
            } else {
                (*sw, *sh, src.clone(), 0.0, 0.0, 1.0, 1.0, true)
            };

        for _ in 0..downsample_shift {
            if cw <= 4 && ch <= 4 {
                break;
            }
            (cw, ch, buf) = downsample_rgba_2x(cw, ch, &buf);
        }
        while (cw > config.max_size || ch > config.max_size) && (cw > 1 || ch > 1) {
            (cw, ch, buf) = downsample_rgba_2x(cw, ch, &buf);
        }

        pack_inputs.push((cw, ch));
        cropped.push(Some((cw, ch, buf)));
        specs.insert(
            m,
            CropSpec {
                compact_idx,
                u0,
                v0,
                du: du.max(1e-6),
                dv: dv.max(1e-6),
                wrap,
            },
        );
    }

    let layout = pack_rects(&pack_inputs, config)?;
    if layout.width == 0 || layout.height == 0 {
        return None;
    }

    let mut rect_by_compact: HashMap<usize, &AtlasRect> = HashMap::new();
    for r in &layout.rects {
        rect_by_compact.insert(r.material, r);
    }

    let aw = layout.width as f32;
    let ah = layout.height as f32;
    let originals: Vec<(f32, f32)> = sub.uvs.iter().map(|u| (u.u, u.v)).collect();
    let mut visited: std::collections::HashSet<usize> = std::collections::HashSet::new();

    for tri in &sub.triangles {
        if tri.material < 0 {
            continue;
        }
        let Some(spec) = specs.get(&(tri.material as usize)) else {
            continue;
        };
        let Some(rect) = rect_by_compact.get(&spec.compact_idx) else {
            continue;
        };
        for &uv_idx in &tri.vt {
            if uv_idx < 0 {
                continue;
            }
            let i = uv_idx as usize;
            if i >= sub.uvs.len() || !visited.insert(i) {
                continue;
            }
            let (ou, ov) = originals[i];
            let (lu, lv) = if spec.wrap {
                (ou, ov)
            } else {
                (
                    ((ou - spec.u0) / spec.du).clamp(0.0, 1.0),
                    ((ov - spec.v0) / spec.dv).clamp(0.0, 1.0),
                )
            };
            if rect.rotated {
                sub.uvs[i].u = (rect.x as f32 + lv * rect.w as f32) / aw;
                sub.uvs[i].v = (rect.y as f32 + (1.0 - lu) * rect.h as f32) / ah;
            } else {
                sub.uvs[i].u = (rect.x as f32 + lu * rect.w as f32) / aw;
                sub.uvs[i].v = (rect.y as f32 + lv * rect.h as f32) / ah;
            }
        }
    }

    let rgba = composite_atlas_rgba(&layout, &cropped)?;
    Some(SubmeshAtlas {
        width: layout.width,
        height: layout.height,
        rgba,
    })
}

/// Blit decoded per-material `RGBA8` textures into a single packed atlas image
/// matching `layout` and the UV mapping produced by [`remap_mesh_uvs`].
///
/// `textures[material_index]` holds `Some((width, height, rgba_bytes))`.
/// Handles both unrotated placements and 90° rotated placements (`rect.rotated == true`,
/// mapping destination `(dx, dy)` from source `(sw - 1 - dy, dx)` to match `remap_mesh_uvs`).
/// Returns `None` when `layout` is empty (`width == 0`, `height == 0`, or no packed rects).
pub fn composite_atlas_rgba(
    layout: &AtlasLayout,
    textures: &[Option<(u32, u32, Vec<u8>)>],
) -> Option<Vec<u8>> {
    if layout.width == 0 || layout.height == 0 || layout.rects.is_empty() {
        return None;
    }
    let aw = layout.width as usize;
    let ah = layout.height as usize;
    let mut canvas = vec![0u8; aw * ah * 4];

    for r in &layout.rects {
        let Some(Some((sw, sh, src))) = textures.get(r.material) else {
            continue;
        };
        let sw = *sw as usize;
        let sh = *sh as usize;
        if sw == 0 || sh == 0 || src.len() < sw * sh * 4 {
            continue;
        }
        for dy in 0..(r.h as usize) {
            let ay = r.y as usize + dy;
            if ay >= ah {
                continue;
            }
            for dx in 0..(r.w as usize) {
                let ax = r.x as usize + dx;
                if ax >= aw {
                    continue;
                }
                let (sx, sy) = if r.rotated {
                    (sw.saturating_sub(1).saturating_sub(dy), dx)
                } else {
                    (dx, dy)
                };
                if sx >= sw || sy >= sh {
                    continue;
                }
                let si = (sy * sw + sx) * 4;
                let di = (ay * aw + ax) * 4;
                canvas[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }

    Some(canvas)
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

    #[test]
    fn composite_atlas_blits_unrotated_and_rotated() {
        // 2x1 texture: left pixel red, right pixel blue
        let tex0 = (2u32, 1u32, vec![255, 0, 0, 255, 0, 0, 255, 255]);
        let layout = AtlasLayout {
            width: 4,
            height: 4,
            rects: vec![AtlasRect {
                x: 1,
                y: 1,
                w: 1,
                h: 2,
                rotated: true,
                material: 0,
            }],
        };
        let canvas = composite_atlas_rgba(&layout, &[Some(tex0)]).unwrap();
        // (dx=0, dy=0) -> src_x = 2 - 1 - 0 = 1 (blue) at atlas (1, 1)
        let p_top = (4 + 1) * 4;
        assert_eq!(&canvas[p_top..p_top + 4], &[0, 0, 255, 255]);
        // (dx=0, dy=1) -> src_x = 2 - 1 - 1 = 0 (red) at atlas (1, 2)
        let p_bot = (2 * 4 + 1) * 4;
        assert_eq!(&canvas[p_bot..p_bot + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn submesh_atlas_crops_uv_region_and_filters_unused_materials() {
        use crate::mesh::types::{MtlMaterial, ObjMesh, ObjTriangle, ObjUv, ObjVertex};

        // Material 0: unused 64x64 red texture; Material 1: 64x64 blue/green texture
        let tex0 = (64u32, 64u32, [255, 0, 0, 255].repeat(64 * 64));
        let tex1 = (64u32, 64u32, [0, 255, 0, 255].repeat(64 * 64));
        let mut sub = ObjMesh {
            vertices: vec![
                ObjVertex {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                },
                ObjVertex {
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                },
                ObjVertex {
                    x: 0.0,
                    y: 1.0,
                    z: 0.0,
                },
            ],
            uvs: vec![
                ObjUv { u: 0.25, v: 0.25 },
                ObjUv { u: 0.50, v: 0.25 },
                ObjUv { u: 0.25, v: 0.50 },
            ],
            triangles: vec![ObjTriangle {
                v: [0, 1, 2],
                vt: [0, 1, 2],
                vn: [-1, -1, -1],
                material: 1,
            }],
            materials: vec![MtlMaterial::default(), MtlMaterial::default()],
            ..Default::default()
        };

        let out = build_submesh_atlas(
            &mut sub,
            &[Some(tex0), Some(tex1)],
            &AtlasConfig::default(),
            0,
        )
        .unwrap();

        // Only the [0.25, 0.50] x [0.25, 0.50] crop (+1px gutter -> 18x18) of material 1 is packed!
        assert_eq!(out.width, 18);
        assert_eq!(out.height, 18);
        assert_eq!(&out.rgba[0..4], &[0, 255, 0, 255]);
        assert!(sub
            .uvs
            .iter()
            .all(|u| u.u >= 0.0 && u.u <= 1.0 && u.v >= 0.0 && u.v <= 1.0));
    }
}
