//! RuffleVita: simpler versions of solid-colour draws for when they're small
//! on the screen.
//!
//! Vector art is tessellated once, at its own size. Games made for bigger
//! screens show much of it far smaller: in the menu of Bloons TD 5, half of
//! the 160000 vertices of a frame are in things of less than 40 pixels. All of
//! them are placed on the CPU, which is most of the time such a frame takes.

use super::{CpuDraw, Matrix};
use std::cell::{Cell, OnceCell};
use std::collections::HashMap;

/// Draws with fewer vertices aren't worth it.
const MIN_VERTICES: usize = 48;
/// Vertices closer together than this many screen pixels may become one. The
/// cells are powers of two, so in practice it's between half of this and this.
const CELL_PIXELS: f32 = 0.5;
/// Cells of 2^-3 to 2^6 shape pixels.
const LEVELS: usize = 10;
const FIRST_LEVEL: i32 = -3;
/// A shape that a game draws anew all the time isn't simplified.
const DRAWS_BEFORE: u8 = 4;

#[derive(Debug, Default)]
pub(super) struct Lods {
    draws: Cell<u8>,
    levels: OnceCell<Box<[OnceCell<Option<Box<CpuDraw>>>; LEVELS]>>,
}

impl CpuDraw {
    /// This draw, or a simpler one that looks the same under `matrix`.
    pub(super) fn for_size(&self, matrix: &Matrix) -> &CpuDraw {
        if self.positions.len() < MIN_VERTICES {
            return self;
        }
        let draws = self.lods.draws.get();
        if draws < DRAWS_BEFORE {
            self.lods.draws.set(draws + 1);
            return self;
        }
        let scale = (matrix.a.powi(2) + matrix.b.powi(2))
            .max(matrix.c.powi(2) + matrix.d.powi(2))
            .sqrt();
        if !(scale > 0.0) {
            return self;
        }
        let level = (CELL_PIXELS / scale).log2().floor() as i32 - FIRST_LEVEL;
        if level < 0 {
            return self;
        }
        let level = level.min(LEVELS as i32 - 1);
        let levels = self.lods.levels.get_or_init(Default::default);
        levels[level as usize]
            .get_or_init(|| self.simplified(2f32.powi(level + FIRST_LEVEL)).map(Box::new))
            .as_deref()
            .unwrap_or(self)
    }

    fn simplified(&self, cell: f32) -> Option<CpuDraw> {
        let (fills, strokes) = self.indices.split_at(self.num_mask_indices);
        let mut triangles = self.merged(fills, cell);
        let num_mask_indices = triangles.len();
        triangles.extend(self.merged(strokes, cell));

        let mut new_index = vec![u16::MAX; self.positions.len()];
        let mut kept = Vec::new();
        for index in &mut triangles {
            let new = &mut new_index[usize::from(*index)];
            if *new == u16::MAX {
                *new = kept.len() as u16;
                kept.push(usize::from(*index));
            }
            *index = *new;
        }
        if kept.len() * 4 > self.positions.len() * 3 {
            return None;
        }
        Some(CpuDraw {
            positions: kept.iter().map(|&i| self.positions[i]).collect(),
            colors: kept.iter().map(|&i| self.colors[i]).collect(),
            premultiplied: kept.iter().map(|&i| self.premultiplied[i]).collect(),
            indices: triangles.into(),
            num_mask_indices,
            lods: Lods::default(),
        })
    }

    /// `triangles` with the vertices of each cell made one. Lines thinner than
    /// a cell would come out broken, which shows in the area: those get smaller
    /// cells, or stay as they are.
    fn merged(&self, triangles: &[u16], cell: f32) -> Vec<u16> {
        let area = self.area(triangles);
        for cell in [cell, cell / 2.0] {
            let mut first = HashMap::new();
            let mut vertex = |i: u16| {
                let [x, y] = self.positions[usize::from(i)];
                let place = ((x / cell).round() as i32, (y / cell).round() as i32);
                *first.entry((place, self.colors[usize::from(i)])).or_insert(i)
            };
            let mut merged = Vec::with_capacity(triangles.len());
            for corners in triangles.chunks_exact(3) {
                let [a, b, c] = [vertex(corners[0]), vertex(corners[1]), vertex(corners[2])];
                if a != b && b != c && c != a {
                    merged.extend([a, b, c]);
                }
            }
            if (self.area(&merged) - area).abs() <= area * 0.1 {
                return merged;
            }
        }
        triangles.to_vec()
    }

    fn area(&self, triangles: &[u16]) -> f32 {
        let place = |i: u16| self.positions[usize::from(i)];
        triangles
            .chunks_exact(3)
            .map(|t| {
                let (a, b, c) = (place(t[0]), place(t[1]), place(t[2]));
                ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() / 2.0
            })
            .sum()
    }
}
