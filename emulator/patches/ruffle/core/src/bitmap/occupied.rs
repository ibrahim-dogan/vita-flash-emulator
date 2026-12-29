//! RuffleVita: remembers where a big bitmap has anything at all.
//!
//! Boxhead 2Play lays a 1311x1056 layer over its screen in every frame, of
//! which most is clear. Only finding that out took the Vita longer than drawing
//! all of its sprites, as the pixels come from slow memory.

use ruffle_render::bitmap::PixelRegion;
use std::cell::{Ref, RefCell};

/// Smaller bitmaps are quickly read.
const MIN_PIXELS: usize = 65536;
/// How often a bitmap is laid over another one, unchanged, before it's worth it.
const USES: u8 = 3;
/// Changes only ever add to the map; it's made anew after so many.
const MAX_CHANGES: u8 = 200;

#[derive(Clone, Debug, Default)]
struct State {
    uses: u8,
    changes: u8,
    /// For each row a bit for each block of pixels, unset if all are clear.
    rows: Vec<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct Occupied(RefCell<State>);

/// The blocks of a row are `1 << shift(width)` pixels wide.
fn shift(width: usize) -> u32 {
    (3..).find(|s| (width.max(1) - 1) >> s < 64).unwrap_or(3)
}

/// The bits of the blocks that `from..to` touches (`from < to`).
fn bits(from: usize, to: usize, shift: u32) -> u64 {
    let (first, last) = (from >> shift, (to - 1) >> shift);
    (u64::MAX << first) & (u64::MAX >> (63 - last))
}

/// Which parts of a bitmap's rows have something.
pub struct Map<'a> {
    rows: Ref<'a, [u64]>,
    shift: u32,
}

impl Map<'_> {
    /// Calls `f` for the parts of `from..to` in row `y` that may not be clear.
    pub fn runs(&self, y: usize, from: usize, to: usize, mut f: impl FnMut(usize, usize)) {
        if from >= to {
            return;
        }
        let mut left = self.rows[y] & bits(from, to, self.shift);
        while left != 0 {
            let first = left.trailing_zeros();
            let end = first + (!(left >> first)).trailing_zeros();
            f(from.max((first as usize) << self.shift), to.min((end as usize) << self.shift));
            left = if end >= 64 { 0 } else { left & (u64::MAX << end) };
        }
    }
}

impl Occupied {
    /// The pixels change inside `region`, or will.
    pub fn change(&self, region: PixelRegion, width: usize, height: usize) {
        let mut state = self.0.borrow_mut();
        if state.rows.is_empty() {
            state.uses = 0;
            return;
        }
        state.changes += 1;
        let (w, h) = (region.width() as usize, region.height() as usize);
        if w == 0 || h == 0 {
            return;
        }
        if state.changes >= MAX_CHANGES || w * h > width * height / 4 {
            *state = State::default();
            return;
        }
        let bits = bits(region.x_min as usize, region.x_max as usize, shift(width));
        for row in &mut state.rows[region.y_min as usize..region.y_max as usize] {
            *row |= bits;
        }
    }

    /// All the pixels are replaced.
    pub fn reset(&self) {
        *self.0.borrow_mut() = State::default();
    }

    /// Something reads `pixels`, all of the bitmap's, to lay them over others.
    pub fn read(&self, pixels: &[u32], width: usize) -> Option<Map<'_>> {
        if pixels.len() < MIN_PIXELS || width > 1 << 16 {
            return None;
        }
        let shift = shift(width);
        {
            let mut state = self.0.borrow_mut();
            if state.rows.is_empty() {
                state.uses += 1;
                if state.uses < USES {
                    return None;
                }
                state.changes = 0;
                state.rows = pixels
                    .chunks_exact(width)
                    .map(|row| {
                        let blocks = row.chunks(1 << shift).enumerate();
                        blocks.fold(0, |bits, (i, block)| bits | u64::from(block.iter().fold(0, |a, p| a | p) != 0) << i)
                    })
                    .collect();
            }
        }
        Some(Map { rows: Ref::map(self.0.borrow(), |state| state.rows.as_slice()), shift })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(map: &Map<'_>, y: usize, from: usize, to: usize) -> Vec<(usize, usize)> {
        let mut found = vec![];
        map.runs(y, from, to, |a, b| found.push((a, b)));
        found
    }

    #[test]
    fn finds_what_is_there() {
        let (width, height) = (1311, 100);
        let mut pixels = vec![0u32; width * height];
        pixels[5 * width] = 1;
        pixels[5 * width + 1310] = 1;
        pixels[6 * width + 64] = 1;
        let map = Occupied::default();
        assert!(map.read(&pixels, width).is_none());
        assert!(map.read(&pixels, width).is_none());
        {
            // (Blocks of 32 pixels.)
            let found = map.read(&pixels, width).unwrap();
            assert_eq!(runs(&found, 0, 0, width), []);
            assert_eq!(runs(&found, 5, 0, width), [(0, 32), (1280, 1311)]);
            assert_eq!(runs(&found, 5, 10, 1300), [(10, 32), (1280, 1300)]);
            assert_eq!(runs(&found, 6, 0, width), [(64, 96)]);
            assert_eq!(runs(&found, 6, 96, width), []);
        }
        map.change(PixelRegion::for_region(90, 6, 40, 1), width, height);
        let found = map.read(&pixels, width).unwrap();
        assert_eq!(runs(&found, 6, 0, width), [(64, 160)]);
        assert_eq!(runs(&found, 7, 0, width), []);
        drop(found);
        map.change(PixelRegion::for_whole_size(width as u32, height as u32), width, height);
        assert!(map.read(&pixels, width).is_none());
    }

    #[test]
    fn full_rows() {
        let pixels = vec![1u32; 512 * 200];
        let map = Occupied::default();
        (0..2).for_each(|_| assert!(map.read(&pixels, 512).is_none()));
        assert_eq!(runs(&map.read(&pixels, 512).unwrap(), 9, 3, 512), [(3, 512)]);
    }
}
