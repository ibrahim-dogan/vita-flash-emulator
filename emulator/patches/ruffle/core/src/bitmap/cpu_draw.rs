//! RuffleVita: draws a scaled or rotated bitmap into another one on the CPU.
//!
//! Games that paint their screen with `copyPixels` and turn some sprites with
//! `draw` had the whole buffer sent to the GPU and read back for each of them.

use ruffle_render::backend::{CpuGradient, CpuTriangle, CpuTriangles};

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
    over_row_ahead::<AHEAD>(dest, source, opaque)
}

/// How far ahead pixels are fetched, in bytes. The Vita's processor doesn't
/// guess that the next ones are needed.
const AHEAD: usize = 192;

/// Asks for the memory `ahead` bytes after `at` (of any address: it's a hint).
#[inline(always)]
fn fetch<T>(at: *const T, ahead: usize) {
    #[cfg(target_arch = "arm")]
    if ahead != 0 {
        // SAFETY: `pld` never faults.
        unsafe {
            std::arch::asm!("pld [{0}]", in(reg) at.cast::<u8>().wrapping_add(ahead), options(nostack, preserves_flags, readonly));
        }
    }
    #[cfg(not(target_arch = "arm"))]
    let _ = (at, ahead);
}

/// Development: how long the ways to go through a screen of pixels take.
pub fn measure() -> String {
    use std::hint::black_box;
    fn time(name: &str, out: &mut String, dest: &mut [u32], source: &[u32], f: impl Fn(&mut [u32], &[u32])) {
        const TIMES: u32 = 10;
        let start = std::time::Instant::now();
        for _ in 0..TIMES {
            for (d, s) in dest.chunks_exact_mut(640).zip(source.chunks_exact(640)) {
                f(black_box(&mut *d), black_box(s));
            }
        }
        out.push_str(&format!("{name}: {:.2} ms\n", start.elapsed().as_secs_f64() * 1000.0 / f64::from(TIMES)));
    }
    const LEN: usize = 640 * 480;
    let mut out = String::new();
    let (clear, solid, soft) = (vec![0u32; LEN], vec![0xff12_3456u32; LEN], vec![0x8012_3456u32; LEN]);
    let mut dest = vec![0xff00_0000u32; LEN];
    for round in 1..=2 {
        out.push_str(&format!("measure, round {round}\n"));
        time("measure copy", &mut out, &mut dest, &solid, |d, s| d.copy_from_slice(s));
        time("measure copy, 24 bytes each", &mut out, &mut dest, &solid, |d, s| {
            for (d, s) in d.chunks_exact_mut(6).zip(s.chunks_exact(6)) {
                d[..black_box(6)].copy_from_slice(&s[..black_box(6)]);
            }
        });
        time("measure clear", &mut out, &mut dest, &clear, |d, _| d.fill(0));
        for (name, source) in [("clear", &clear), ("solid", &solid), ("soft", &soft)] {
            time(&format!("measure over, {name}, 0 ahead"), &mut out, &mut dest, source, |d, s| over_row_ahead::<0>(d, s, true));
            time(&format!("measure over, {name}, 192 ahead"), &mut out, &mut dest, source, |d, s| over_row_ahead::<192>(d, s, true));
        }
    }
    out
}

#[inline(always)]
fn over_row_ahead<const AHEAD: usize>(dest: &mut [u32], source: &[u32], opaque: bool) {
    let force = if opaque { 0xff00_0000 } else { 0 };
    let len = dest.len().min(source.len());
    let (dest, dest_rest) = dest[..len].as_chunks_mut::<8>();
    let (source, source_rest) = source[..len].as_chunks::<8>();
    for (d, s) in dest.iter_mut().zip(source) {
        fetch(s, AHEAD);
        // (Not a loop: moving a vector's lanes to a register takes long.)
        if s[0] | s[1] | s[2] | s[3] | s[4] | s[5] | s[6] | s[7] == 0 {
            continue;
        }
        fetch(d, AHEAD);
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

/// `over` for eight pixels.
#[cfg(all(target_arch = "arm", target_feature = "neon"))]
#[inline(always)]
fn over_block(dest: &mut [u32; 8], source: &[u32; 8], force: u32) {
    // SAFETY: reads and writes the eight pixels.
    unsafe {
        std::arch::asm!(
            "vld4.8 {{d0, d1, d2, d3}}, [{s}]",
            "vld4.8 {{d4, d5, d6, d7}}, [{d}]",
            "vmvn d30, d3",
            "vmov.i16 q14, #1",
            "vdup.32 d31, {force}",
            "vmull.u8 q8, d4, d30",
            "vmull.u8 q9, d5, d30",
            "vmull.u8 q10, d6, d30",
            "vmull.u8 q11, d7, d30",
            "vsra.u16 q8, q8, #8",
            "vsra.u16 q9, q9, #8",
            "vsra.u16 q10, q10, #8",
            "vsra.u16 q11, q11, #8",
            "vaddhn.i16 d4, q8, q14",
            "vaddhn.i16 d5, q9, q14",
            "vaddhn.i16 d6, q10, q14",
            "vaddhn.i16 d7, q11, q14",
            "vadd.i8 q2, q2, q0",
            "vadd.i8 q3, q3, q1",
            "vorr d7, d7, d31",
            "vst4.8 {{d4, d5, d6, d7}}, [{d}]",
            s = in(reg) source.as_ptr(),
            d = in(reg) dest.as_mut_ptr(),
            force = in(reg) if force != 0 { u32::MAX } else { 0 },
            out("q0") _, out("q1") _, out("q2") _, out("q3") _,
            out("q8") _, out("q9") _, out("q10") _, out("q11") _,
            out("q14") _, out("q15") _,
            options(nostack, preserves_flags)
        );
    }
}

/// `over` for eight pixels, without branches so that it's vectorized. (With
/// arrays of bytes the compiler moves each byte through a register.)
#[cfg(not(all(target_arch = "arm", target_feature = "neon")))]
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

/// The mean of the four pixels around `u, v` (16.16), which are half a pixel
/// up and left of where it's asked for.
#[inline(always)]
fn between(source: &Source<'_>, u: i32, v: i32) -> u32 {
    let (tu, tv) = ((u as u32 >> 8) & 0xff, (v as u32 >> 8) & 0xff);
    let left = (u >> 16).max(0) as usize;
    let right = ((u >> 16) + 1).min(source.width as i32 - 1) as usize;
    let top = (v >> 16).max(0) as usize * source.width;
    let bottom = ((v >> 16) + 1).min(source.height as i32 - 1) as usize * source.width;
    let p = source.pixels;
    let (p00, p10) = (p[top + left], p[top + right]);
    let (p01, p11) = (p[bottom + left], p[bottom + right]);
    if p00 | p10 | p01 | p11 == 0 {
        return 0;
    }
    mix(mix(p00, p10, tu), mix(p01, p11, tu), tv)
}

/// `over(dest, between(source, u, v)) | force` for two pixels: a third of the
/// instructions.
///
/// # Safety
/// `corners` point to the upper left ones of the four pixels, in rows of
/// `stride` bytes.
#[cfg(all(target_arch = "arm", target_feature = "neon"))]
#[inline(always)]
unsafe fn over_between(dest: &mut [u32; 2], corners: [*const u32; 2], stride: usize, u: [i32; 2], v: [i32; 2], force: u32) {
    unsafe {
        std::arch::asm!(
            // The left ones in q0, the right ones in q1: up a, down a, up b, down b.
            "vld1.32 {{d0}}, [{a}], {stride}",
            "vld1.32 {{d2}}, [{b}], {stride}",
            "vdup.8 d4, {ua}",
            "vld1.32 {{d1}}, [{a}]",
            "vld1.32 {{d3}}, [{b}]",
            "vdup.8 d5, {ub}",
            "vuzp.32 q0, q1",
            "vdup.8 d6, {va}",
            "vdup.8 d7, {vb}",
            "vshll.i8 q8, d0, #8",
            "vshll.i8 q9, d1, #8",
            "vtrn.32 d6, d7",
            "vmlsl.u8 q8, d0, d4",
            "vmlsl.u8 q9, d1, d5",
            "vld1.32 {{d20}}, [{d}]",
            "vmlal.u8 q8, d2, d4",
            "vmlal.u8 q9, d3, d5",
            "vdup.32 d21, {force}",
            "vshrn.i16 d0, q8, #8",
            "vshrn.i16 d1, q9, #8",
            // Up a, up b; down a, down b.
            "vtrn.32 d0, d1",
            "vshll.i8 q8, d0, #8",
            "vmlsl.u8 q8, d0, d6",
            "vmlal.u8 q8, d1, d6",
            "vshrn.i16 d0, q8, #8",
            // 255 - alpha, for each channel.
            "vmvn d2, d0",
            "vshr.u32 d2, d2, #24",
            "vsli.32 d2, d2, #8",
            "vsli.32 d2, d2, #16",
            "vmull.u8 q9, d20, d2",
            "vmov.i16 q8, #1",
            "vsra.u16 q9, q9, #8",
            "vaddhn.i16 d1, q9, q8",
            "vadd.i8 d1, d1, d0",
            "vorr d1, d1, d21",
            "vst1.32 {{d1}}, [{d}]",
            a = inout(reg) corners[0] => _,
            b = inout(reg) corners[1] => _,
            stride = in(reg) stride,
            ua = in(reg) u[0] >> 8,
            ub = in(reg) u[1] >> 8,
            va = in(reg) v[0] >> 8,
            vb = in(reg) v[1] >> 8,
            d = in(reg) dest.as_mut_ptr(),
            force = in(reg) force,
            out("q0") _, out("q1") _, out("q2") _, out("q3") _,
            out("q8") _, out("q9") _, out("q10") _,
            options(nostack, preserves_flags)
        );
    }
}

/// Draws a row of `between`s over `dest`, two at a time, as far as all of
/// their pixels are in the picture. Returns how many it drew.
#[cfg(all(target_arch = "arm", target_feature = "neon"))]
fn over_smooth_row(dest: &mut [u32], source: &Source<'_>, mut u: i32, mut v: i32, du: i32, dv: i32, force: u32) -> usize {
    let (width, height) = (source.width, source.height);
    assert!(source.pixels.len() >= width * height);
    if width < 2 || height < 2 {
        return 0;
    }
    let limits = ((width as u32 - 1) << 16, (height as u32 - 1) << 16);
    let inside = |u: i32, v: i32| (u as u32) < limits.0 && (v as u32) < limits.1;
    let mut drawn = 0;
    for pair in dest.as_chunks_mut::<2>().0 {
        let (u1, v1) = (u.wrapping_add(du), v.wrapping_add(dv));
        if !inside(u, v) || !inside(u1, v1) {
            break;
        }
        #[cfg(debug_assertions)]
        let expected = [over(pair[0], between(source, u, v)) | force, over(pair[1], between(source, u1, v1)) | force];
        let corner = |u: i32, v: i32| unsafe { source.pixels.as_ptr().add((v >> 16) as usize * width + (u >> 16) as usize) };
        // SAFETY: `inside` left a column and a row after both corners.
        unsafe { over_between(pair, [corner(u, v), corner(u1, v1)], width * 4, [u, u1], [v, v1], force) };
        #[cfg(debug_assertions)]
        assert_eq!(*pair, expected);
        (u, v) = (u1.wrapping_add(du), v1.wrapping_add(dv));
        drawn += 2;
    }
    drawn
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
        let mut x = 0;
        while x < row.len() {
            #[cfg(all(target_arch = "arm", target_feature = "neon"))]
            if smooth {
                let drawn = over_smooth_row(&mut row[x..], source, u - 0x8000, v - 0x8000, du, dv, force);
                if drawn != 0 {
                    x += drawn;
                    u = u.wrapping_add(du.wrapping_mul(drawn as i32));
                    v = v.wrapping_add(dv.wrapping_mul(drawn as i32));
                    continue;
                }
            }
            if !inside(u, v) {
                break;
            }
            let color = if smooth {
                between(source, u - 0x8000, v - 0x8000)
            } else {
                source.pixels[(v >> 16) as usize * source.width + (u >> 16) as usize]
            };
            row[x] = over(row[x], color) | force;
            x += 1;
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

/// The colour of the ramp at `u`, `v`, as in `gradient.frag`.
#[inline(always)]
fn gradient_color(gradient: &CpuGradient, u: f32, v: f32) -> u32 {
    let t = match gradient.kind {
        0 => u,
        1 => {
            let (x, y) = (u * 2.0 - 1.0, v * 2.0 - 1.0);
            (x * x + y * y).sqrt()
        }
        _ => {
            let focal = gradient.focal_point;
            let (x, y) = (focal - (u * 2.0 - 1.0), -(v * 2.0 - 1.0));
            let l = (x * x + y * y).sqrt().max(0.00001);
            let (x, y) = (x / l, y / l);
            l / ((1.0 - focal * focal * y * y).max(0.0).sqrt() + focal * x)
        }
    };
    let t = match gradient.repeat {
        0 => t.clamp(0.0, 1.0),
        1 => t - t.floor(),
        _ => 1.0 - ((t - (t * 0.5).floor() * 2.0) - 1.0).abs(),
    };
    // (NaN becomes 0.)
    gradient.ramp[((t * 255.0 + 0.5) as usize).min(255)]
}

fn gradient_row(dest: &mut [u32], x: usize, y: usize, gradient: &CpuGradient, buffer: &mut Vec<u32>, opaque: bool) {
    let m = &gradient.matrix;
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let (u, v) = (m[0] * px + m[1] * py + m[2], m[3] * px + m[4] * py + m[5]);
    if gradient.kind == 0 && (m[0] * dest.len() as f32).abs() < 1.0 / 1024.0 {
        fill_row(dest, gradient_color(gradient, u, v), opaque);
        return;
    }
    buffer.clear();
    buffer.extend((0..dest.len()).map(|i| gradient_color(gradient, u + m[0] * i as f32, v + m[3] * i as f32)));
    over_row(dest, buffer, opaque);
}

/// Fills triangles inside `region` of `dest`. Like the GPU, a pixel is drawn if
/// its middle is in the triangle, and one on the edge between two triangles
/// only once.
pub fn fill_triangles(
    dest: &mut [u32],
    dest_width: usize,
    region: (usize, usize, usize, usize),
    shape: &CpuTriangles,
    opaque: bool,
) {
    let (x0, y0, x1, y1) = region;
    let mut buffer = vec![];
    // The first row whose middle isn't before `v`.
    // (Without `ceil`, which is a call on the Vita.)
    let first = |v: f32| {
        let v = (v.clamp(-32000.0, 32000.0) * 65536.0) as i32;
        ((v + 0x7fff) >> 16).clamp(y0 as i32, y1 as i32) as usize
    };
    for CpuTriangle { corners, color, gradient } in &shape.triangles {
        let gradient = gradient.map(|i| &shape.gradients[usize::from(i)]);
        // Neither infinite nor absurdly far away. As integers, because the
        // Vita waits long for the outcome of comparing floats.
        let far = corners.iter().flatten().any(|v| v.to_bits() & 0x7fff_ffff > 1e9f32.to_bits());
        if (*color == 0 && gradient.is_none()) || far {
            continue;
        }
        // From top to bottom, so that both triangles at an edge get the same
        // numbers for it.
        let [mut top, mut middle, mut bottom] = *corners;
        let sort = |a: &mut [f32; 2], b: &mut [f32; 2]| {
            if a[1].total_cmp(&b[1]).then(a[0].total_cmp(&b[0])).is_gt() {
                std::mem::swap(a, b);
            }
        };
        sort(&mut top, &mut middle);
        sort(&mut middle, &mut bottom);
        sort(&mut top, &mut middle);

        let (start, end) = (first(top[1]), first(bottom[1]));
        if start == end {
            continue;
        }
        let turn = first(middle[1]);
        let mut long = Edge::new(top, bottom, start);
        for (rows, a, b) in [(start..turn, top, middle), (turn..end, middle, bottom)] {
            if rows.is_empty() {
                continue;
            }
            let mut short = Edge::new(a, b, rows.start);
            for row in rows {
                let (one, other) = (long.next(x0, x1), short.next(x0, x1));
                let (from, to) = (one.min(other), one.max(other));
                if from == to {
                    continue;
                }
                let dest = &mut dest[row * dest_width + from..row * dest_width + to];
                match gradient {
                    Some(gradient) => gradient_row(dest, from, row, gradient, &mut buffer, opaque),
                    None => fill_row(dest, *color, opaque),
                }
            }
        }
    }
}

/// An edge of a triangle, followed from row to row.
struct Edge {
    /// Where it crosses the middle of the row, in 1/2^32 pixels, moved so that
    /// the whole part is the first pixel whose middle isn't before that.
    x: i64,
    step: i64,
}

impl Edge {
    /// From `a` down to `b`, which have the middle of `row` between them.
    #[inline(always)]
    fn new(a: [f32; 2], b: [f32; 2], row: usize) -> Self {
        let [ax, ay, bx, by] = [a[0], a[1], b[0], b[1]].map(f64::from);
        let step = (bx - ax) / (by - ay);
        let x = ax + step * (row as f64 + 0.5 - ay);
        // (A step that is too big for this has no next row.)
        Self { x: fixed(x - 0.5) + 0xffff_ffff, step: fixed(step) }
    }

    /// The first pixel in this row, from `x0` to `x1`. Goes to the next row.
    #[inline(always)]
    fn next(&mut self, x0: usize, x1: usize) -> usize {
        let x = (self.x >> 32) as i32;
        self.x = self.x.wrapping_add(self.step);
        x.clamp(x0 as i32, x1 as i32) as usize
    }
}

/// `v` in 1/2^32, rounded to 1/2^20. Converting to `i64` is a call on the Vita;
/// adding this number leaves the result in the low bits instead.
#[inline(always)]
fn fixed(v: f64) -> i64 {
    const MAGIC: f64 = (3u64 << 31) as f64;
    ((v + MAGIC).to_bits() as i64).wrapping_sub(MAGIC.to_bits() as i64) << 12
}

/// `fill_triangles` with soft edges: at twice the size, then four pixels to one.
pub fn fill_triangles_smooth(
    dest: &mut [u32],
    dest_width: usize,
    region: (usize, usize, usize, usize),
    shape: &mut CpuTriangles,
    opaque: bool,
) {
    let (x0, y0, x1, y1) = region;
    let (width, height) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    if width == 0 || height == 0 {
        return;
    }
    for [x, y] in shape.triangles.iter_mut().flat_map(|t| &mut t.corners) {
        *x = (*x - x0 as f32) * 2.0;
        *y = (*y - y0 as f32) * 2.0;
    }
    for CpuGradient { matrix: m, .. } in &mut shape.gradients {
        for m in m.as_chunks_mut::<3>().0 {
            *m = [m[0] * 0.5, m[1] * 0.5, m[2] + m[0] * x0 as f32 + m[1] * y0 as f32];
        }
    }
    let wide = width * 2;
    let mut large = vec![0u32; wide * height * 2];
    fill_triangles(&mut large, wide, (0, 0, wide, height * 2), shape, false);
    let mut row = vec![0u32; width];
    for (y, rows) in large.chunks_exact(wide * 2).enumerate() {
        let (upper, lower) = rows.split_at(wide);
        for ((out, a), b) in row.iter_mut().zip(upper.as_chunks::<2>().0).zip(lower.as_chunks::<2>().0) {
            const LANES: u32 = 0x00ff_00ff;
            if a[0] | a[1] | b[0] | b[1] == 0 {
                *out = 0;
                continue;
            }
            let sum = |shift: u32| [a[0], a[1], b[0], b[1]].iter().map(|p| (p >> shift) & LANES).sum::<u32>();
            let (rb, ga) = (sum(0) + 0x0002_0002, sum(8) + 0x0002_0002);
            *out = ((rb >> 2) & LANES) | (((ga >> 2) & LANES) << 8);
        }
        over_row(&mut dest[(y0 + y) * dest_width + x0..][..width], &row, opaque);
    }
}

/// `x * y / 255`, rounded, for bytes.
#[inline(always)]
fn mul(x: u32, y: u32) -> u32 {
    by_255(x * y)
}

fn by_255(x: u32) -> u32 {
    (x + 128) * 257 >> 16
}

/// The blend modes that `blend_row` has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowBlend {
    /// `s * d + d * (1 - sa)`, as the GPU does it.
    Multiply,
    /// `s + d * (1 - s)`
    Screen,
    /// `s + d - 2 * min(s * da, d * sa)`. Games find where two pictures overlap with it.
    Difference,
    /// `s + d`
    Add,
    /// `d - s`
    Subtract,
    /// The smaller one, where both are.
    Darken,
    /// The bigger one.
    Lighten,
    /// Multiply or screen, by which half `s` is in.
    HardLight,
    /// Multiply or screen, by which half `d` is in.
    Overlay,
    /// The colours of `d` turned around where `s` is.
    Invert,
    /// Only what `s` covers stays.
    Alpha,
    /// Only what `s` doesn't cover stays.
    Erase,
}

impl RowBlend {
    pub fn new(mode: swf::BlendMode) -> Option<Self> {
        match mode {
            swf::BlendMode::Multiply => Some(Self::Multiply),
            swf::BlendMode::Screen => Some(Self::Screen),
            swf::BlendMode::Difference => Some(Self::Difference),
            swf::BlendMode::Add => Some(Self::Add),
            swf::BlendMode::Subtract => Some(Self::Subtract),
            swf::BlendMode::Darken => Some(Self::Darken),
            swf::BlendMode::Lighten => Some(Self::Lighten),
            swf::BlendMode::HardLight => Some(Self::HardLight),
            swf::BlendMode::Overlay => Some(Self::Overlay),
            swf::BlendMode::Invert => Some(Self::Invert),
            swf::BlendMode::Alpha => Some(Self::Alpha),
            swf::BlendMode::Erase => Some(Self::Erase),
            swf::BlendMode::Normal | swf::BlendMode::Layer => None,
        }
    }
}

/// Blends a row of premultiplied pixels.
pub fn blend_row(dest: &mut [u32], source: &[u32], blend: RowBlend, opaque: bool) {
    let force = if opaque { 0xff00_0000 } else { 0 };
    macro_rules! row {
        ($channel:expr, $alpha:expr) => {
            for (d, s) in dest.iter_mut().zip(source) {
                let (old, new) = (*d, *s);
                let (da, sa) = (old >> 24, new >> 24);
                let channel = |shift: u32| $channel((new >> shift) & 255, (old >> shift) & 255, sa, da) << shift;
                *d = channel(0) | channel(8) | channel(16) | $alpha(sa, da) << 24 | force;
            }
        };
    }
    let cover = |sa: u32, da: u32| sa + mul(da, 255 - sa);
    // `both` where both are, and else the one that is.
    let mix = |s: u32, d: u32, sa: u32, da: u32, both: u32| by_255(s * (255 - da) + d * (255 - sa) + both).min(255);
    let light = |s: u32, d: u32, sa: u32, da: u32, dark: bool| {
        if dark { 2 * s * d } else { sa * da - 2 * da.saturating_sub(d) * sa.saturating_sub(s) }
    };
    match blend {
        RowBlend::Screen => row!(|s: u32, d: u32, _, _| s + mul(d, 255 - s), cover),
        // (Never more than 255 for premultiplied colours.)
        RowBlend::Multiply => row!(|s: u32, d: u32, sa: u32, _| mul(d, (s + 255 - sa).min(255)), cover),
        RowBlend::Difference => row!(
            |s: u32, d: u32, sa: u32, da: u32| (s + d).saturating_sub(2 * mul(s, da).min(mul(d, sa))).min(255),
            cover
        ),
        RowBlend::Add => row!(|s: u32, d: u32, _, _| (s + d).min(255), |sa: u32, da: u32| (sa + da).min(255)),
        RowBlend::Subtract => row!(|s: u32, d: u32, _, _| d.saturating_sub(s), cover),
        RowBlend::Darken => row!(|s: u32, d: u32, sa: u32, da: u32| mix(s, d, sa, da, (s * da).min(d * sa)), cover),
        RowBlend::Lighten => row!(|s: u32, d: u32, sa: u32, da: u32| mix(s, d, sa, da, (s * da).max(d * sa)), cover),
        RowBlend::HardLight => {
            row!(|s: u32, d: u32, sa: u32, da: u32| mix(s, d, sa, da, light(s, d, sa, da, 2 * s <= sa)), cover)
        }
        RowBlend::Overlay => {
            row!(|s: u32, d: u32, sa: u32, da: u32| mix(s, d, sa, da, light(s, d, sa, da, 2 * d <= da)), cover)
        }
        RowBlend::Invert => {
            row!(|_, d: u32, sa: u32, da: u32| by_255(d * (255 - sa) + da.saturating_sub(d) * sa), |_, da: u32| da)
        }
        RowBlend::Alpha => row!(|_, d: u32, sa: u32, _| mul(d, sa), |sa: u32, da: u32| mul(da, sa)),
        RowBlend::Erase => row!(|_, d: u32, sa: u32, _| mul(d, 255 - sa), |sa: u32, da: u32| mul(da, 255 - sa)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(triangles: &[([[f32; 2]; 3], u32)]) -> CpuTriangles {
        let triangles = triangles.iter().map(|&(corners, color)| CpuTriangle { corners, color, gradient: None }).collect();
        CpuTriangles { triangles, gradients: vec![] }
    }

    #[test]
    fn blends_like_the_formula() {
        let mut seed = 3u32;
        let mut next = || {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(12345);
            seed ^ (seed >> 15)
        };
        for i in 0..300_000 {
            let (d, a) = (next(), next() >> 24);
            let s = [0, 8, 16].iter().fold(a << 24, |s, shift| s | (next() >> 24).min(a) << shift);
            for blend in [
                RowBlend::Multiply,
                RowBlend::Screen,
                RowBlend::Difference,
                RowBlend::Add,
                RowBlend::Subtract,
                RowBlend::Darken,
                RowBlend::Lighten,
                RowBlend::HardLight,
                RowBlend::Overlay,
                RowBlend::Invert,
                RowBlend::Alpha,
                RowBlend::Erase,
            ] {
                // Premultiplied, as all pixels are.
                let da = d >> 24;
                let d = [0, 8, 16].iter().fold(da << 24, |v, shift| v | ((d >> shift) & 255).min(da) << shift);
                let mut row = [d];
                blend_row(&mut row, &[s], blend, i % 2 == 0);
                for shift in [0, 8, 16, 24] {
                    let of = |v: u32| f64::from((v >> shift) & 255) / 255.0;
                    let (sc, dc, sa, da) = (of(s), of(d), f64::from(a) / 255.0, f64::from(da) / 255.0);
                    let want = match (shift, blend) {
                        (24, _) if i % 2 == 0 => 1.0,
                        (_, RowBlend::Add) => (sc + dc).min(1.0),
                        (_, RowBlend::Alpha) => dc * sa,
                        (_, RowBlend::Erase) => dc * (1.0 - sa),
                        (24, RowBlend::Invert) => da,
                        (24, _) => sc + dc * (1.0 - sa),
                        (_, RowBlend::Subtract) => (dc - sc).max(0.0),
                        (_, RowBlend::Invert) => dc * (1.0 - sa) + (da - dc) * sa,
                        (_, RowBlend::Darken) => sc * (1.0 - da) + dc * (1.0 - sa) + (sc * da).min(dc * sa),
                        (_, RowBlend::Lighten) => sc * (1.0 - da) + dc * (1.0 - sa) + (sc * da).max(dc * sa),
                        (_, RowBlend::HardLight | RowBlend::Overlay) => {
                            let dark = if blend == RowBlend::Overlay { 2.0 * dc <= da } else { 2.0 * sc <= sa };
                            let both = if dark { 2.0 * sc * dc } else { sa * da - 2.0 * (da - dc) * (sa - sc) };
                            sc * (1.0 - da) + dc * (1.0 - sa) + both
                        }
                        (_, RowBlend::Screen) => sc + dc * (1.0 - sc),
                        (_, RowBlend::Multiply) => sc * dc + dc * (1.0 - sa),
                        (_, RowBlend::Difference) => sc + dc - 2.0 * (sc * da).min(dc * sa),
                    };
                    let slack = if blend == RowBlend::Difference { 1.01 } else { 0.51 };
                    assert!((of(row[0]) - want).abs() * 255.0 < slack, "{d:x} {s:x} {blend:?}");
                }
            }
        }
    }

    #[test]
    fn gradients() {
        let ramp: Box<[u32; 256]> = Box::new(std::array::from_fn(|i| 0xff00_0000 | i as u32));
        let square = |gradient: CpuGradient| CpuTriangles {
            triangles: [[[0.0, 0.0], [64.0, 0.0], [0.0, 64.0]], [[64.0, 64.0], [64.0, 0.0], [0.0, 64.0]]]
                .map(|corners| CpuTriangle { corners, color: 0, gradient: Some(0) })
                .to_vec(),
            gradients: vec![gradient],
        };
        let scale = 1.0 / 64.0;
        let linear = CpuGradient { ramp, matrix: [scale, 0.0, 0.0, 0.0, scale, 0.0], kind: 0, repeat: 0, focal_point: 0.0 };
        for (kind, repeat, turned) in [(0, 0, false), (0, 0, true), (0, 1, false), (0, 2, false), (1, 0, false), (2, 0, false)] {
            let mut gradient = CpuGradient { kind, repeat, ..linear.clone() };
            if turned {
                gradient.matrix = [0.0, scale, 0.0, scale, 0.0, 0.0];
            }
            if repeat != 0 {
                gradient.matrix[0] *= 3.0;
            }
            let mut dest = vec![0u32; 64 * 64];
            fill_triangles(&mut dest, 64, (0, 0, 64, 64), &square(gradient.clone()), false);
            let mut soft = vec![0u32; 64 * 64];
            fill_triangles_smooth(&mut soft, 64, (0, 0, 64, 64), &mut square(gradient), false);
            for y in 0..64 {
                for x in 0..64 {
                    let (u, v) = ((x as f32 + 0.5) / 64.0, (y as f32 + 0.5) / 64.0);
                    let r = ((u * 2.0 - 1.0).powi(2) + (v * 2.0 - 1.0).powi(2)).sqrt().min(1.0);
                    let want = match (kind, repeat) {
                        (0, 0) if turned => v,
                        (0, 0) => u,
                        (0, 1) => (u * 3.0).fract(),
                        (0, _) => 1.0 - ((u * 3.0) % 2.0 - 1.0).abs(),
                        _ => r,
                    } * 255.0;
                    let got = dest[y * 64 + x];
                    assert!(got >= 0xff00_0000 && ((got & 255) as f32 - want).abs() < 1.1, "{kind} {repeat} {x} {y} {got:x} {want}");
                    let jump = repeat == 1 && !(8.0..247.0).contains(&want);
                    let got = soft[y * 64 + x];
                    assert!(jump || ((got & 255) as f32 - want).abs() < 7.0, "soft {kind} {repeat} {x} {y} {got:x} {want}");
                }
            }
        }
    }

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
        fill_triangles(&mut dest, 80, (0, 0, 80, 80), &solid(&fan), false);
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
        fill_triangles(&mut dest, 80, (5, 5, 60, 50), &solid(&grid), false);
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
        fill_triangles_smooth(&mut dest, 10, (1, 1, 9, 9), &mut solid(&square), false);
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
            fill_triangles(&mut dest, 10, (1, 2, 9, 8), &solid(&[([[v(0), v(1)], [v(2), v(3)], [v(4), v(5)]], !0)]), true);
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
