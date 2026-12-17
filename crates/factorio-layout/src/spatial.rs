//! Spatial structures used by the incremental engine: a dense, auto-growing tile
//! grid for occupancy counts and a bucketed spatial hash for rectangle queries.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::geometry::Rect;
use crate::layout::EntityId;

/// Tiny FxHash-style hasher for small integer keys.
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64);
    }
    #[inline]
    fn write_i32(&mut self, n: i32) {
        self.write_u64(n as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type FxBuild = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuild>;

/// Per-tile counts for the two collision layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileCount {
    pub object: u16,
    pub rail: u16,
}

impl TileCount {
    #[inline]
    pub fn occupied(self) -> bool {
        self.object > 0 || self.rail > 0
    }
    /// Two objects, or an object on a rail. Rails may overlap rails.
    #[inline]
    pub fn conflict(self) -> bool {
        self.object >= 2 || (self.object >= 1 && self.rail >= 1)
    }
    #[inline]
    pub fn object_excess(self) -> u32 {
        self.object.saturating_sub(1) as u32
    }
}

/// Dense tile grid that grows (with margin) to cover any rectangle touched.
#[derive(Clone, Debug, Default)]
pub struct TileGrid {
    area: Rect,
    cells: Vec<TileCount>,
}

const GROW_MARGIN: i32 = 32;

impl TileGrid {
    pub fn new(area: Rect) -> Self {
        TileGrid { area, cells: vec![TileCount::default(); area.area().max(0) as usize] }
    }

    fn ensure(&mut self, r: &Rect) {
        if self.area.contains_rect(r) {
            return;
        }
        let want = if self.cells.is_empty() { *r } else { self.area.union(r) };
        let new_area = want.expand(GROW_MARGIN);
        let mut grown = TileGrid::new(new_area);
        for y in self.area.y0..self.area.y1 {
            for x in self.area.x0..self.area.x1 {
                let c = self.cells[self.index(x, y)];
                let i = grown.index(x, y);
                grown.cells[i] = c;
            }
        }
        *self = grown;
    }

    #[inline]
    fn index(&self, x: i32, y: i32) -> usize {
        ((y - self.area.y0) as usize) * (self.area.width() as usize) + (x - self.area.x0) as usize
    }

    pub fn get(&self, x: i32, y: i32) -> TileCount {
        if self.area.contains_tile(x, y) {
            self.cells[self.index(x, y)]
        } else {
            TileCount::default()
        }
    }

    /// Apply `f` to every tile of `r`, growing first. `f` gets the old count and
    /// returns the new one plus lets the caller diff aggregate statistics.
    #[inline]
    pub fn update(&mut self, r: &Rect, mut f: impl FnMut(&mut TileCount)) {
        self.ensure(r);
        let stride = self.area.width() as usize;
        let mut row = self.index(r.x0, r.y0);
        let w = r.width() as usize;
        for _ in r.y0..r.y1 {
            for c in &mut self.cells[row..row + w] {
                f(c);
            }
            row += stride;
        }
    }
}

/// Bucketed spatial hash. Entities are bucketed by the cell of their top-left
/// tile; queries pad by the largest footprint so every intersecting entity is seen.
#[derive(Clone, Debug, Default)]
pub struct SpatialHash {
    buckets: FxHashMap<(i32, i32), Vec<EntityId>>,
    len: usize,
}

pub const CELL_SHIFT: i32 = 3;

impl SpatialHash {
    #[inline]
    fn cell(x: i32, y: i32) -> (i32, i32) {
        (x >> CELL_SHIFT, y >> CELL_SHIFT)
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn insert(&mut self, id: EntityId, x: i32, y: i32) {
        self.buckets.entry(Self::cell(x, y)).or_default().push(id);
        self.len += 1;
    }
    pub fn remove(&mut self, id: EntityId, x: i32, y: i32) {
        let key = Self::cell(x, y);
        let bucket = self.buckets.get_mut(&key).expect("entity missing from spatial hash");
        let i = bucket.iter().position(|&e| e == id).expect("entity missing from bucket");
        bucket.swap_remove(i);
        if bucket.is_empty() {
            self.buckets.remove(&key);
        }
        self.len -= 1;
    }
    /// Visit candidates whose top-left lies in `[r.x0 - pad, r.x1) x [r.y0 - pad, r.y1)`.
    /// Callers must filter by exact rectangle intersection.
    #[inline]
    pub fn candidates(&self, r: &Rect, pad: i32, mut f: impl FnMut(EntityId)) {
        if r.x1 <= r.x0 || r.y1 <= r.y0 {
            return;
        }
        let (cx0, cy0) = Self::cell(r.x0 - pad, r.y0 - pad);
        let (cx1, cy1) = Self::cell(r.x1 - 1, r.y1 - 1);
        let cells = (cx1 - cx0 + 1) as i64 * (cy1 - cy0 + 1) as i64;
        if cells > self.buckets.len() as i64 {
            // Sparse hash relative to the query: scan buckets instead of cells.
            for (&(cx, cy), bucket) in &self.buckets {
                if cx >= cx0 && cx <= cx1 && cy >= cy0 && cy <= cy1 {
                    bucket.iter().for_each(|&e| f(e));
                }
            }
            return;
        }
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                if let Some(bucket) = self.buckets.get(&(cx, cy)) {
                    bucket.iter().for_each(|&e| f(e));
                }
            }
        }
    }
}
