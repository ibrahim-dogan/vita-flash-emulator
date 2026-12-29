//! Cuts shapes that reach far out of the picture.
//!
//! The Vita's GPU puts corners that are several thousand pixels away in the
//! wrong place: the ground of a big level (Fancy Pants Adventures 2 has it in
//! one piece) then covers what it shouldn't.

use super::{BATCH_MAX_VERTICES, BATCHABLE_MAX_VERTICES, CpuBitmapDraw, CpuDraw, CpuGradientDraw, GlowRenderBackend};
use ruffle_render::matrix::Matrix;

/// Shapes that stay within this many pixels around the picture are left alone.
const FAR: f32 = 2048.0;
/// Others are cut this many pixels outside of it.
const MARGIN: f32 = 1024.0;

/// What stays, in stage pixels: x and y from, x and y to.
pub(super) type Window = [f32; 4];

/// How many vertices a draw of a shape with these bounds may have to stay on
/// the CPU, where it can be cut.
pub(super) fn max_batched_vertices(bounds: [f32; 4]) -> usize {
    let size = (bounds[2] - bounds[0]).max(bounds[3] - bounds[1]);
    if size > FAR { BATCH_MAX_VERTICES } else { BATCHABLE_MAX_VERTICES }
}

impl GlowRenderBackend {
    /// Where to cut a shape with these bounds, if it has to be.
    pub(super) fn window(&self, matrix: &Matrix, bounds: [f32; 4]) -> Option<Window> {
        let corners = [(0, 1), (2, 1), (0, 3), (2, 3)].map(|(x, y)| place(matrix, [bounds[x], bounds[y]]));
        let mut window = [0.0; 4];
        let mut far = false;
        for i in 0..2 {
            let (scale, offset) = (self.view_matrix[i][i], self.view_matrix[3][i]);
            let (a, b) = ((-1.0 - offset) / scale, (1.0 - offset) / scale);
            let (from, to) = (a.min(b), a.max(b));
            // (Something without a size has infinite bounds.)
            if !corners.iter().all(|c| c[i].is_finite()) || !(to - from).is_finite() {
                return None;
            }
            far |= corners.iter().any(|c| c[i] < from - FAR || c[i] > to + FAR);
            window[i] = from - MARGIN;
            window[i + 2] = to + MARGIN;
        }
        far.then_some(window)
    }
}

fn place(m: &Matrix, [x, y]: [f32; 2]) -> [f32; 2] {
    [
        m.a * x + m.c * y + m.tx.to_pixels() as f32,
        m.b * x + m.d * y + m.ty.to_pixels() as f32,
    ]
}

/// A corner of a triangle that is left: how much of each corner of the
/// original triangle is in it.
#[derive(Clone, Copy)]
struct Corner {
    of: [u16; 3],
    parts: [f32; 3],
}

impl Corner {
    fn mix(&self, values: &[[f32; 2]]) -> [f32; 2] {
        // (Not `0 * x + 1 * y`, which can be off by a bit.)
        if self.parts[0] == 1.0 {
            return values[usize::from(self.of[0])];
        }
        let [a, b, c] = self.of.map(|i| values[usize::from(i)]);
        let [p, q, r] = self.parts;
        [a[0] * p + b[0] * q + c[0] * r, a[1] * p + b[1] * q + c[1] * r]
    }
}

/// The triangles inside of `window`. `None` if they have too many corners.
fn cut(positions: &[[f32; 2]], indices: &[u16], matrix: &Matrix, window: Window) -> Option<(Vec<Corner>, Vec<u16>)> {
    let placed: Vec<[f32; 2]> = positions.iter().map(|&p| place(matrix, p)).collect();
    let mut kept = vec![u16::MAX; positions.len()];
    let (mut corners, mut out) = (Vec::<Corner>::new(), Vec::<u16>::new());
    let mut polygon: Vec<([f32; 2], [f32; 3])> = vec![];
    let mut rest = vec![];
    for &of in indices.as_chunks::<3>().0 {
        let points = of.map(|i| placed[usize::from(i)]);
        let beyond = |axis: usize| {
            points.iter().all(|p| p[axis] < window[axis]) || points.iter().all(|p| p[axis] > window[axis + 2])
        };
        if beyond(0) || beyond(1) {
            continue;
        }
        let inside = |p: &[f32; 2]| (0..2).all(|i| p[i] >= window[i] && p[i] <= window[i + 2]);
        if points.iter().all(inside) {
            for i in of {
                let new = &mut kept[usize::from(i)];
                if *new == u16::MAX {
                    *new = corners.len() as u16;
                    corners.push(Corner { of: [i; 3], parts: [1.0, 0.0, 0.0] });
                }
                out.push(*new);
            }
        } else {
            polygon.clear();
            polygon.extend([
                (points[0], [1.0, 0.0, 0.0]),
                (points[1], [0.0, 1.0, 0.0]),
                (points[2], [0.0, 0.0, 1.0]),
            ]);
            for (axis, limit, sign) in [(0, window[0], 1.0), (1, window[1], 1.0), (0, window[2], -1.0), (1, window[3], -1.0)] {
                rest.clear();
                for (k, &(p, parts)) in polygon.iter().enumerate() {
                    let (q, other) = polygon[(k + 1) % polygon.len()];
                    let (d, e) = ((p[axis] - limit) * sign, (q[axis] - limit) * sign);
                    if d >= 0.0 {
                        rest.push((p, parts));
                    }
                    if (d >= 0.0) != (e >= 0.0) {
                        let t = d / (d - e);
                        let mut point = [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t];
                        point[axis] = limit;
                        rest.push((point, std::array::from_fn(|i| parts[i] + (other[i] - parts[i]) * t)));
                    }
                }
                std::mem::swap(&mut polygon, &mut rest);
            }
            if polygon.len() >= 3 {
                let first = corners.len() as u16;
                corners.extend(polygon.iter().map(|&(_, parts)| Corner { of, parts }));
                for k in 1..polygon.len() as u16 - 1 {
                    out.extend([first, first + k, first + k + 1]);
                }
            }
        }
        // (A triangle adds seven at most.)
        if corners.len() > BATCH_MAX_VERTICES - 8 {
            return None;
        }
    }
    Some((corners, out))
}

impl CpuDraw {
    /// The first `count` indices without what is outside of `window`.
    pub(super) fn cut(&self, count: usize, matrix: &Matrix, window: Window) -> Option<Self> {
        let (corners, indices) = cut(&self.positions, &self.indices[..count], matrix, window)?;
        // A triangle has one colour.
        let color = |of: &[u32]| corners.iter().map(|c| of[usize::from(c.of[0])]).collect();
        Some(Self {
            positions: corners.iter().map(|c| c.mix(&self.positions)).collect(),
            colors: color(&self.colors),
            premultiplied: color(&self.premultiplied),
            num_mask_indices: indices.len(),
            indices: indices.into(),
            lods: Default::default(),
        })
    }
}

impl CpuGradientDraw {
    pub(super) fn cut(&self, count: usize, matrix: &Matrix, window: Window) -> Option<Self> {
        let (corners, indices) = cut(&self.positions, &self.indices[..count], matrix, window)?;
        Some(Self {
            positions: corners.iter().map(|c| c.mix(&self.positions)).collect(),
            uvs: corners.iter().map(|c| c.mix(&self.uvs)).collect(),
            num_mask_indices: indices.len(),
            indices: indices.into(),
            params: self.params,
            _row: self._row.share(),
        })
    }
}

impl CpuBitmapDraw {
    pub(super) fn cut(&self, count: usize, matrix: &Matrix, window: Window) -> Option<Self> {
        // With perspective, the values between corners aren't that simple.
        if self.ws.is_some() {
            return None;
        }
        let (corners, indices) = cut(&self.positions, &self.indices[..count], matrix, window)?;
        Some(Self {
            positions: corners.iter().map(|c| c.mix(&self.positions)).collect(),
            uvs: corners.iter().map(|c| c.mix(&self.uvs)).collect(),
            ws: None,
            num_mask_indices: indices.len(),
            indices: indices.into(),
            handle: self.handle.clone(),
            is_smoothed: self.is_smoothed,
            is_repeating: self.is_repeating,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Window = [-10.0, -10.0, 110.0, 60.0];

    fn area(positions: &[[f32; 2]], indices: &[u16]) -> f32 {
        let twice = |[a, b, c]: [[f32; 2]; 3]| {
            ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs()
        };
        let corners = |t: &[u16; 3]| t.map(|i| positions[usize::from(i)]);
        indices.as_chunks::<3>().0.iter().map(|t| twice(corners(t)) / 2.0).sum()
    }

    #[test]
    fn a_big_square_fills_the_window() {
        let square = [[-9000.0, -9000.0], [9000.0, -9000.0], [9000.0, 9000.0], [-9000.0, 9000.0]];
        let (corners, indices) = cut(&square, &[0, 1, 2, 0, 2, 3], &Matrix::IDENTITY, WINDOW).unwrap();
        let positions: Vec<_> = corners.iter().map(|c| c.mix(&square)).collect();
        assert!((area(&positions, &indices) - 120.0 * 70.0).abs() < 1.0);
        for [x, y] in positions {
            assert!((-10.01..110.01).contains(&x) && (-10.01..60.01).contains(&y));
        }
    }

    #[test]
    fn near_ones_stay_and_unseen_ones_go() {
        let points = [[0.0, 0.0], [50.0, 0.0], [0.0, 50.0], [5000.0, 0.0], [5001.0, 0.0], [5000.0, 9.0]];
        let (corners, indices) = cut(&points, &[3, 4, 5, 0, 1, 2], &Matrix::IDENTITY, WINDOW).unwrap();
        assert_eq!(indices, [0, 1, 2]);
        assert_eq!(corners.iter().map(|c| c.mix(&points)).collect::<Vec<_>>(), points[..3]);
    }
}
