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

#[cfg(test)]
mod tests {
    use super::*;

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
