//! RuffleVita: draws a scaled or rotated bitmap into another one on the CPU.
//!
//! Games that paint their screen with `copyPixels` and turn some sprites with
//! `draw` had the whole buffer sent to the GPU and read back for each of them.

/// The affine part of a matrix, in pixels: `x' = a x + c y + tx`.
#[derive(Clone, Copy, Debug)]
pub struct Affine {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub tx: f64,
    pub ty: f64,
}

/// Premultiplied RGBA pixels, one `u32` (little endian) each.
pub struct Source<'a> {
    pub pixels: &'a [u32],
    pub width: usize,
    pub height: usize,
}

/// `source` over `dest`: `s + d * (255 - sa) / 255` for each channel, rounded
/// down, two channels at a time.
#[inline(always)]
pub fn over(dest: u32, source: u32) -> u32 {
    const LANES: u32 = 0x00ff_00ff;
    if source >= 0xff00_0000 {
        return source;
    }
    if source == 0 {
        return dest;
    }
    let keep = 255 - (source >> 24);
    // `x / 255 == (x + 1 + (x >> 8)) >> 8` for any product of two bytes.
    let rb = (dest & LANES) * keep;
    let rb = ((rb + 0x0001_0001 + ((rb >> 8) & LANES)) >> 8) & LANES;
    let ga = ((dest >> 8) & LANES) * keep;
    let ga = ((ga + 0x0001_0001 + ((ga >> 8) & LANES)) >> 8) & LANES;
    let rb = ((source & LANES) + rb) & LANES;
    let ga = (((source >> 8) & LANES) + ga) & LANES;
    rb | (ga << 8)
}

/// `over` for a row of pixels. Pictures are mostly made of runs that are fully
/// transparent or fully opaque, which take a look at four pixels at a time.
/// `opaque` rows keep an alpha of 255.
pub fn over_row(dest: &mut [u32], source: &[u32], opaque: bool) {
    let force = if opaque { 0xff00_0000 } else { 0 };
    let len = dest.len().min(source.len());
    let (dest, dest_rest) = dest[..len].as_chunks_mut::<8>();
    let (source, source_rest) = source[..len].as_chunks::<8>();
    for (d, s) in dest.iter_mut().zip(source) {
        // (Not a loop: moving a vector's lanes to a register takes long.)
        if s[0] | s[1] | s[2] | s[3] | s[4] | s[5] | s[6] | s[7] == 0 {
            continue;
        }
        if s[0] & s[1] & s[2] & s[3] & s[4] & s[5] & s[6] & s[7] >= 0xff00_0000 {
            *d = *s;
            continue;
        }
        over_block(d, s, force);
    }
    for (d, s) in dest_rest.iter_mut().zip(source_rest) {
        *d = over(*d, *s) | force;
    }
}

/// `over` for eight pixels, without branches so that it's vectorized. (With
/// arrays of bytes the compiler moves each byte through a register.)
#[inline(always)]
fn over_block(dest: &mut [u32; 8], source: &[u32; 8], force: u32) {
    const LANES: u32 = 0x00ff_00ff;
    for (d, s) in dest.iter_mut().zip(source) {
        let (dest, source) = (*d, *s);
        let keep = 255 - (source >> 24);
        let rb = (dest & LANES).wrapping_mul(keep);
        let rb = (rb.wrapping_add(0x0001_0001).wrapping_add((rb >> 8) & LANES) >> 8) & LANES;
        let ga = ((dest >> 8) & LANES).wrapping_mul(keep);
        let ga = (ga.wrapping_add(0x0001_0001).wrapping_add((ga >> 8) & LANES) >> 8) & LANES;
        let rb = (source & LANES).wrapping_add(rb) & LANES;
        let ga = ((source >> 8) & LANES).wrapping_add(ga) & LANES;
        *d = rb | (ga << 8) | force;
    }
}

#[inline(always)]
fn mix(a: u32, b: u32, t: u32) -> u32 {
    const LANES: u32 = 0x00ff_00ff;
    let rb = (((a & LANES) * (256 - t) + (b & LANES) * t) >> 8) & LANES;
    let ga = (((a >> 8) & LANES) * (256 - t) + ((b >> 8) & LANES) * t) & !LANES;
    rb | ga
}

/// The whole `x` in `from..to` for which `0 <= start + x * step < limit`.
fn span(from: i64, to: i64, start: f64, step: f64, limit: f64) -> (i64, i64) {
    if step == 0.0 {
        return if (0.0..limit).contains(&start) { (from, to) } else { (from, from) };
    }
    let (at_zero, at_limit) = (-start / step, (limit - start) / step);
    let (first, last) = if step > 0.0 { (at_zero, at_limit) } else { (at_limit, at_zero) };
    // One more at both ends; the caller checks those exactly.
    let first = (first.floor().max(from as f64) as i64).max(from);
    let last = (last.ceil().min(to as f64) as i64 + 1).min(to);
    (first, last.max(first))
}

/// Draws `source`, transformed, over the pixels of `region` (`x0, y0, x1, y1`)
/// of `dest`. Like the GPU, a pixel is drawn if its middle is in the picture.
/// `false`, with nothing done, if the transform can't be reversed.
pub fn draw(
    dest: &mut [u32],
    dest_width: usize,
    region: (usize, usize, usize, usize),
    source: &Source<'_>,
    matrix: Affine,
    smooth: bool,
    opaque: bool,
) -> bool {
    let Affine { a, b, c, d, tx, ty } = matrix;
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() < 1e-9 || source.width > 8191 || source.height > 8191 {
        return false;
    }
    let (ux, uy, vx, vy) = (d / det, -c / det, -b / det, a / det);
    let (width, height) = (source.width as i32, source.height as i32);
    let limits = (width << 16, height << 16);
    let force = if opaque { 0xff00_0000 } else { 0 };
    let (x0, y0, x1, y1) = region;
    let fixed = |v: f64| (v * 65536.0) as i32;
    let (du, dv) = (fixed(ux), fixed(vx));

    for y in y0..y1 {
        let (px, py) = (0.5 - tx, y as f64 + 0.5 - ty);
        let (u0, v0) = (ux * px + uy * py, vx * px + vy * py);
        let (first, last) = span(x0 as i64, x1 as i64, u0, ux, width as f64);
        let (mut first, last) = span(first, last, v0, vx, height as f64);
        // Stepping from the first pixel keeps the rounding errors small.
        let start = |x: i64| (fixed(u0 + ux * x as f64), fixed(v0 + vx * x as f64));
        let inside = |u: i32, v: i32| u >= 0 && u < limits.0 && v >= 0 && v < limits.1;
        while first < last && !{ let (u, v) = start(first); inside(u, v) } {
            first += 1;
        }
        if first >= last {
            continue;
        }
        let (mut u, mut v) = start(first);
        let row = &mut dest[y * dest_width + first as usize..y * dest_width + last as usize];
        for pixel in row {
            if !inside(u, v) {
                break;
            }
            let color = if smooth {
                let (su, sv) = (u - 0x8000, v - 0x8000);
                let (tu, tv) = ((su as u32 >> 8) & 0xff, (sv as u32 >> 8) & 0xff);
                let left = (su >> 16).max(0) as usize;
                let right = ((su >> 16) + 1).min(width - 1) as usize;
                let top = (sv >> 16).max(0) as usize * source.width;
                let bottom = ((sv >> 16) + 1).min(height - 1) as usize * source.width;
                let p = source.pixels;
                let (p00, p10) = (p[top + left], p[top + right]);
                let (p01, p11) = (p[bottom + left], p[bottom + right]);
                if p00 | p10 | p01 | p11 == 0 {
                    0
                } else {
                    mix(mix(p00, p10, tu), mix(p01, p11, tu), tv)
                }
            } else {
                source.pixels[(v >> 16) as usize * source.width + (u >> 16) as usize]
            };
            *pixel = over(*pixel, color) | force;
            u = u.wrapping_add(du);
            v = v.wrapping_add(dv);
        }
    }
    true
}

/// `over` with one colour for a row of pixels.
fn fill_row(dest: &mut [u32], color: u32, opaque: bool) {
    let force = if opaque { 0xff00_0000 } else { 0 };
    if color >= 0xff00_0000 {
        dest.fill(color);
        return;
    }
    let source = [color; 8];
    let (blocks, rest) = dest.as_chunks_mut::<8>();
    for block in blocks {
        over_block(block, &source, force);
    }
    for pixel in rest {
        *pixel = over(*pixel, color) | force;
    }
}

/// Fills triangles, each with its (premultiplied) colour, inside `region` of
/// `dest`. Like the GPU, a pixel is drawn if its middle is in the triangle, and
/// one on the edge between two triangles only once.
pub fn fill_triangles(
    dest: &mut [u32],
    dest_width: usize,
    region: (usize, usize, usize, usize),
    triangles: &[([[f32; 2]; 3], u32)],
    opaque: bool,
) {
    let (x0, y0, x1, y1) = region;
    // The first pixel whose middle isn't before `v`.
    let first = |v: f64, from: usize, to: usize| (v - 0.5).ceil().clamp(from as f64, to as f64) as usize;
    for (corners, color) in triangles {
        if *color == 0 || corners.iter().flatten().any(|v| !v.is_finite()) {
            continue;
        }
        // From top to bottom, so that both triangles at an edge get the same
        // numbers for it.
        let mut p = corners.map(|[x, y]| [f64::from(x), f64::from(y)]);
        p.sort_by(|a, b| a[1].total_cmp(&b[1]).then(a[0].total_cmp(&b[0])));
        let [top, middle, bottom] = p;
        let at = |a: [f64; 2], b: [f64; 2], y: f64| a[0] + (b[0] - a[0]) * ((y - a[1]) / (b[1] - a[1]));
        let (start, turn, end) = (first(top[1], y0, y1), first(middle[1], y0, y1), first(bottom[1], y0, y1));
        for row in start..end {
            let y = row as f64 + 0.5;
            let long = first(at(top, bottom, y), x0, x1);
            let short = if row < turn { at(top, middle, y) } else { at(middle, bottom, y) };
            let short = first(short, x0, x1);
            let (from, to) = (long.min(short), long.max(short));
            fill_row(&mut dest[row * dest_width + from..row * dest_width + to], *color, opaque);
        }
    }
}

/// `fill_triangles` with soft edges: at twice the size, then four pixels to one.
pub fn fill_triangles_smooth(
    dest: &mut [u32],
    dest_width: usize,
    region: (usize, usize, usize, usize),
    triangles: &mut [([[f32; 2]; 3], u32)],
    opaque: bool,
) {
    let (x0, y0, x1, y1) = region;
    let (width, height) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    if width == 0 || height == 0 {
        return;
    }
    for [x, y] in triangles.iter_mut().flat_map(|(corners, _)| corners) {
        *x = (*x - x0 as f32) * 2.0;
        *y = (*y - y0 as f32) * 2.0;
    }
    let wide = width * 2;
    let mut large = vec![0u32; wide * height * 2];
    fill_triangles(&mut large, wide, (0, 0, wide, height * 2), triangles, false);
    let mut row = vec![0u32; width];
    for (y, rows) in large.chunks_exact(wide * 2).enumerate() {
        let (upper, lower) = rows.split_at(wide);
        for ((out, a), b) in row.iter_mut().zip(upper.as_chunks::<2>().0).zip(lower.as_chunks::<2>().0) {
            const LANES: u32 = 0x00ff_00ff;
            let sum = |shift: u32| [a[0], a[1], b[0], b[1]].iter().map(|p| (p >> shift) & LANES).sum::<u32>();
            let (rb, ga) = (sum(0) + 0x0002_0002, sum(8) + 0x0002_0002);
            *out = ((rb >> 2) & LANES) | (((ga >> 2) & LANES) << 8);
        }
        over_row(&mut dest[(y0 + y) * dest_width + x0..][..width], &row, opaque);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triangles_share_edges() {
        // A fan and a grid of triangles, half transparent: a gap or a pixel
        // that's drawn twice would have another colour.
        let color = 0x8000_4020;
        let circle = |i: usize| {
            let t = i as f32 / 50.0 * std::f32::consts::TAU;
            [40.3 + 30.7 * t.cos(), 41.1 + 30.7 * t.sin()]
        };
        let fan: Vec<_> = (0..50).map(|i| ([[40.0, 40.0], circle(i), circle((i + 1) % 50)], color)).collect();
        let mut dest = vec![0u32; 80 * 80];
        fill_triangles(&mut dest, 80, (0, 0, 80, 80), &fan, false);
        assert!(dest.iter().all(|&p| p == 0 || p == color));
        let drawn = dest.iter().filter(|&&p| p != 0).count() as f32;
        assert!((drawn - 30.7 * 30.7 * std::f32::consts::PI).abs() < 40.0, "{drawn}");
        for y in 0..80 {
            let row = &dest[y * 80..][..80];
            let runs = row.windows(2).filter(|w| w[0] != w[1]).count();
            assert!(runs == 0 || runs == 2, "a gap in row {y}");
        }

        let point = |x: usize, y: usize| [x as f32 * 7.3 + ((x * 31 + y * 17) % 5) as f32 * 0.7, y as f32 * 6.1 + ((x * 13 + y * 29) % 7) as f32 * 0.4];
        let mut grid = vec![];
        for y in 0..10 {
            for x in 0..10 {
                grid.push(([point(x, y), point(x + 1, y), point(x, y + 1)], color));
                grid.push(([point(x + 1, y + 1), point(x + 1, y), point(x, y + 1)], color));
            }
        }
        let mut dest = vec![0u32; 80 * 80];
        fill_triangles(&mut dest, 80, (5, 5, 60, 50), &grid, false);
        for y in 0..80 {
            for x in 0..80 {
                let inside = (5..60).contains(&x) && (5..50).contains(&y);
                assert_eq!(dest[y * 80 + x], if inside { color } else { 0 }, "{x} {y}");
            }
        }
    }

    #[test]
    fn smooth_edges() {
        // A square with its right edge in the middle of a pixel.
        let color = 0xff10_20f0;
        let square = [([[3.0, 2.0], [7.5, 2.0], [3.0, 6.0]], color), ([[7.5, 2.0], [7.5, 6.0], [3.0, 6.0]], color)];
        let mut dest = vec![0u32; 100];
        fill_triangles_smooth(&mut dest, 10, (1, 1, 9, 9), &mut square.clone(), false);
        for y in 0..10 {
            for x in 0..10 {
                let want = match (x, y) {
                    (3..7, 2..6) => color,
                    (7, 2..6) => 0x8008_1078,
                    _ => 0,
                };
                assert_eq!(dest[y * 10 + x], want, "{x} {y}");
            }
        }
    }

    #[test]
    fn odd_triangles_stay_in_bounds() {
        let odd = [f32::NAN, f32::INFINITY, -1e30, 1e30, -3.0, 0.0, 4.5, 9.0, 20.0];
        for i in 0..odd.len().pow(3) {
            let v = |n: usize| odd[(i * 7 + n * 5 + i / 9 * n) % odd.len()];
            let mut dest = vec![0u32; 100];
            fill_triangles(&mut dest, 10, (1, 2, 9, 8), &[([[v(0), v(1)], [v(2), v(3)], [v(4), v(5)]], !0)], true);
        }
    }

    #[test]
    fn over_is_the_formula() {
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(12345);
            seed ^ (seed >> 15)
        };
        for i in 0..2_000_000u32 {
            let (d, s) = (next(), if i % 4 == 0 { next() | 0xff00_0000 } else { next() });
            let sa = s >> 24;
            let mut want = 0;
            for shift in [0, 8, 16, 24] {
                let (dc, sc) = ((d >> shift) & 255, (s >> shift) & 255);
                want |= ((sc + dc * (255 - sa) / 255) & 255) << shift;
            }
            assert_eq!(over(d, s), want, "{d:x} {s:x}");
        }
    }

    #[test]
    fn rows_are_the_same() {
        let mut seed = 7u32;
        let mut next = || {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(12345);
            seed ^ (seed >> 15)
        };
        for len in 0..200usize {
            let source: Vec<u32> = (0..len)
                .map(|i| match (i / 5 + len) % 3 {
                    0 => 0,
                    1 => next() | 0xff00_0000,
                    _ => next(),
                })
                .collect();
            for opaque in [false, true] {
                let force = if opaque { 0xff00_0000 } else { 0 };
                let dest: Vec<u32> = (0..len).map(|_| next() | force).collect();
                let want: Vec<u32> = dest.iter().zip(&source).map(|(&d, &s)| over(d, s) | force).collect();
                let mut row = dest;
                over_row(&mut row, &source, opaque);
                assert_eq!(row, want);
            }
        }
    }

    fn picture(w: usize, h: usize) -> Vec<u32> {
        (0..w * h).map(|i| 0xff00_0000 | (i as u32 * 7919 & 0xff_ffff)).collect()
    }

    #[test]
    fn unchanged_when_only_moved() {
        let p = picture(5, 4);
        for smooth in [false, true] {
            let mut dest = vec![0; 100];
            let m = Affine { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: 3.0, ty: 2.0 };
            assert!(draw(&mut dest, 10, (0, 0, 10, 10), &Source { pixels: &p, width: 5, height: 4 }, m, smooth, false));
            for y in 0..10 {
                for x in 0..10 {
                    let inside = (3..8).contains(&x) && (2..6).contains(&y);
                    assert_eq!(dest[y * 10 + x], if inside { p[(y - 2) * 5 + x - 3] } else { 0 });
                }
            }
        }
    }

    #[test]
    fn quarter_turn() {
        let p = picture(3, 2);
        let mut dest = vec![0; 36];
        // (x, y) -> (-y, x), moved to x 1..3, y 1..4
        let m = Affine { a: 0.0, b: 1.0, c: -1.0, d: 0.0, tx: 3.0, ty: 1.0 };
        assert!(draw(&mut dest, 6, (0, 0, 6, 6), &Source { pixels: &p, width: 3, height: 2 }, m, true, false));
        for y in 0..2 {
            for x in 0..3 {
                assert_eq!(dest[(1 + x) * 6 + 2 - y], p[y * 3 + x]);
            }
        }
        assert_eq!(dest.iter().filter(|&&c| c != 0).count(), 6);
    }

    #[test]
    fn any_transform_stays_in_bounds() {
        let p = picture(7, 9);
        for i in 0..400 {
            let t = i as f64 * 0.37;
            let s = 0.05 + (i % 23) as f64 * 0.3;
            let m = Affine { a: t.cos() * s, b: t.sin() * s, c: -t.sin() * s, d: t.cos() * s, tx: (i % 40) as f64 - 5.3, ty: (i % 31) as f64 - 4.9 };
            let mut dest = vec![0; 32 * 24];
            draw(&mut dest, 32, (2, 1, 30, 23), &Source { pixels: &p, width: 7, height: 9 }, m, i % 2 == 0, true);
        }
    }
}
