//! Tile-space primitives: half-open rectangles and Factorio 2.0 16-way directions.
//!
//! All geometry lives on the integer tile grid. A rectangle `[x0, x1) x [y0, y1)`
//! covers whole tiles; two rectangles "touch" a tile only if they share it, which
//! matches Factorio's slightly shrunken collision boxes (they never overlap across
//! a shared tile edge).

use serde::{Deserialize, Serialize};

/// Factorio 2.0 direction, `0..16`. `0` = north, `4` = east, `8` = south, `12` = west.
pub type Direction = u8;
pub const NORTH: Direction = 0;
pub const EAST: Direction = 4;
pub const SOUTH: Direction = 8;
pub const WEST: Direction = 12;

/// Half-open integer tile rectangle `[x0, x1) x [y0, y1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x0: x, y0: y, x1: x + w, y1: y + h }
    }
    pub const fn width(&self) -> i32 {
        self.x1 - self.x0
    }
    pub const fn height(&self) -> i32 {
        self.y1 - self.y0
    }
    pub const fn area(&self) -> i64 {
        self.width() as i64 * self.height() as i64
    }
    /// True if the rectangles share at least one tile.
    #[inline]
    pub const fn intersects(&self, o: &Rect) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }
    #[inline]
    pub const fn contains_rect(&self, o: &Rect) -> bool {
        o.x0 >= self.x0 && o.x1 <= self.x1 && o.y0 >= self.y0 && o.y1 <= self.y1
    }
    #[inline]
    pub const fn contains_tile(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
    #[inline]
    pub const fn expand(&self, d: i32) -> Rect {
        Rect { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    #[inline]
    pub const fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect { x0: self.x0 + dx, y0: self.y0 + dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }
    pub fn union(&self, o: &Rect) -> Rect {
        Rect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }
    /// True if at least `gap` empty tiles separate the rectangles along some axis.
    /// `gap = 0` means "not overlapping"; corner contact counts as gap 0.
    #[inline]
    pub const fn separated_by(&self, o: &Rect, gap: i32) -> bool {
        self.x1 + gap <= o.x0 || o.x1 + gap <= self.x0 || self.y1 + gap <= o.y0 || o.y1 + gap <= self.y0
    }
    /// Center in doubled coordinates (exact for odd and even sizes).
    pub const fn center2(&self) -> (i32, i32) {
        (self.x0 + self.x1, self.y0 + self.y1)
    }
    pub fn tiles(&self) -> impl Iterator<Item = (i32, i32)> + '_ {
        (self.y0..self.y1).flat_map(move |y| (self.x0..self.x1).map(move |x| (x, y)))
    }
}

pub const fn is_cardinal(dir: Direction) -> bool {
    dir % 4 == 0
}

/// Number of clockwise quarter turns from north (diagonal rail directions round down).
pub const fn quarter_turns(dir: Direction) -> u8 {
    (dir / 4) % 4
}

/// Unit tile step for a cardinal direction (y grows southwards).
pub const fn cardinal_vector(dir: Direction) -> (i32, i32) {
    match quarter_turns(dir) {
        0 => (0, -1),
        1 => (1, 0),
        2 => (0, 1),
        _ => (-1, 0),
    }
}

/// Rotate a vector clockwise by `quarters` quarter turns: north `(0,-1)` -> east `(1,0)`.
pub const fn rotate_cw(v: (i32, i32), quarters: u8) -> (i32, i32) {
    match quarters % 4 {
        0 => v,
        1 => (-v.1, v.0),
        2 => (-v.0, -v.1),
        _ => (v.1, -v.0),
    }
}

pub const fn rotate_dir(dir: Direction, quarters: u8) -> Direction {
    (dir + 4 * (quarters % 4)) % 16
}
