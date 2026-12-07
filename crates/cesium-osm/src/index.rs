//! Sparse `O(1)` paged lookup structures for 64-bit OSM element IDs and coordinates.
//!
//! Instead of loading all planet nodes into a `HashMap`, `cesium-osm` uses:
//! - [`PagedBitset`]: 4096-bit pages (512 bytes each) marking only node/way IDs referenced by
//!   matching ways or multipolygon relations.
//! - [`PagedCoords`]: 256-entry pages (2 KiB each) storing compact `(lon_e7, lat_e7)`
//!   fixed-point coordinates for `O(1)` resolution in Pass 3 without global sorting.

use std::collections::HashMap;

/// Sparse 4096-bit-per-page bitset for 64-bit OSM node and way IDs.
#[derive(Default)]
pub(crate) struct PagedBitset {
    pages: HashMap<u64, Box<[u64; 64]>>,
}

impl PagedBitset {
    /// Record an OSM element ID `id` in its 4096-bit page (allocating the page lazily).
    ///
    /// Called after Pass 1 (`needed_nodes`) and before Pass 1b (`needed_rel_ways`).
    #[inline]
    pub(crate) fn insert(&mut self, id: u64) {
        let page_idx = id >> 12;
        let bit_in_page = (id & 0xFFF) as usize;
        let page = self
            .pages
            .entry(page_idx)
            .or_insert_with(|| Box::new([0u64; 64]));
        page[bit_in_page >> 6] |= 1u64 << (bit_in_page & 63);
    }

    /// Return `true` if no IDs have been inserted (allows skipping Pass 2 when no point rules
    /// are active).
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Test in `O(1)` whether `id` was marked in this bitset.
    ///
    /// Called for every node in Pass 2 and every way in Pass 1b.
    #[inline]
    pub(crate) fn contains(&self, id: u64) -> bool {
        let page_idx = id >> 12;
        let Some(page) = self.pages.get(&page_idx) else {
            return false;
        };
        let bit_in_page = (id & 0xFFF) as usize;
        (page[bit_in_page >> 6] & (1u64 << (bit_in_page & 63))) != 0
    }
}

/// Sparse `O(1)` coordinate table (256 nodes per 2 KiB page) keyed by 64-bit OSM node ID.
#[derive(Default)]
pub(crate) struct PagedCoords {
    pages: HashMap<u64, Box<[(i32, i32); 256]>>,
}

impl PagedCoords {
    /// Sentinel outside valid `1e-7` degree bounds (`[-1.8e9, +1.8e9]`).
    const EMPTY: (i32, i32) = (i32::MIN, i32::MIN);

    /// Store `(lon_e7, lat_e7)` for node `id` (Pass 2 merge on the coordinator thread).
    #[inline]
    pub(crate) fn insert(&mut self, id: i64, lon_e7: i32, lat_e7: i32) {
        if id < 0 {
            return;
        }
        let uid = id as u64;
        let page = self
            .pages
            .entry(uid >> 8)
            .or_insert_with(|| Box::new([Self::EMPTY; 256]));
        page[(uid & 0xFF) as usize] = (lon_e7, lat_e7);
    }

    /// Look up `(lon_e7, lat_e7)` in `O(1)` for node `id` during Pass 3 way/relation resolution.
    #[inline]
    pub(crate) fn get(&self, id: i64) -> Option<(i32, i32)> {
        if id < 0 {
            return None;
        }
        let uid = id as u64;
        let page = self.pages.get(&(uid >> 8))?;
        let val = page[(uid & 0xFF) as usize];
        if val == Self::EMPTY {
            None
        } else {
            Some(val)
        }
    }
}
