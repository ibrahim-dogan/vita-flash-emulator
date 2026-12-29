//! RuffleVita: `BitmapData.applyFilter` on the CPU.
//!
//! The renderer only filters display objects. Games filter bitmaps once, to
//! tint or soften a picture, or a little one now and then, and mostly read
//! or change its pixels afterwards.

use ruffle_render::filters::{
    DisplacementMapFilter, DisplacementMapFilterMode, Filter, RampArea, RampFilter,
};

/// Premultiplied RGBA pixels, `width` of them in a row.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<[u8; 4]>,
}

/// Whether `apply` does anything for `filter`.
pub fn supports(filter: &Filter) -> bool {
    matches!(
        filter,
        Filter::BlurFilter(_)
            | Filter::GlowFilter(_)
            | Filter::DropShadowFilter(_)
            | Filter::ColorMatrixFilter(_)
            | Filter::BevelFilter(_)
            | Filter::GradientBevelFilter(_)
            | Filter::GradientGlowFilter(_)
    )
}

pub fn apply(picture: &mut Picture, filter: &Filter) {
    match filter {
        Filter::ColorMatrixFilter(f) => color_matrix(&mut picture.pixels, &f.matrix),
        Filter::BlurFilter(f) => {
            for channel in 0..4 {
                blur(picture, channel, (f.blur_x.to_f32(), f.blur_y.to_f32()), f.num_passes());
            }
        }
        Filter::GlowFilter(f) => {
            let blur = (f.blur_x.to_f32(), f.blur_y.to_f32());
            let glow = Glow {
                color: f.color,
                strength: f.strength.to_f32(),
                inner: f.is_inner(),
                knockout: f.is_knockout(),
                keep: f.composite_source(),
                offset: (0, 0),
            };
            glow.apply(picture, blur, f.num_passes());
        }
        Filter::DropShadowFilter(f) => {
            let blur = (f.blur_x.to_f32(), f.blur_y.to_f32());
            let (sin, cos) = f.angle.to_f32().sin_cos();
            let distance = f.distance.to_f32();
            let glow = Glow {
                color: f.color,
                strength: f.strength.to_f32(),
                inner: f.is_inner(),
                knockout: f.is_knockout(),
                keep: !f.hide_object(),
                offset: ((cos * distance).round() as isize, (sin * distance).round() as isize),
            };
            glow.apply(picture, blur, f.num_passes());
        }
        _ => {
            if let Some(filter) = RampFilter::new(filter) {
                ramp(picture, &filter);
            }
        }
    }
}

/// The part of `source` that starts at `from` and has the size `size`, with
/// every pixel taken from the place that `map` moves it to.
pub fn displace(
    source: &Picture,
    map: &Picture,
    filter: &DisplacementMapFilter,
    from: (usize, usize),
    size: (usize, usize),
) -> Picture {
    let (width, height) = (source.width as i32, source.height as i32);
    // The way that each value of the map moves a pixel, in 1/256 pixels.
    let moves = |scale: f32| -> [i32; 256] {
        std::array::from_fn(|value| ((value as f32 - 128.0) * scale).round() as i32)
    };
    let (moves_x, moves_y) = (moves(filter.scale_x), moves(filter.scale_y));
    let channel = |component: u8| match component {
        1 => Some(0),
        2 => Some(1),
        4 => Some(2),
        8 => Some(3),
        _ => None,
    };
    let (channel_x, channel_y) = (channel(filter.component_x), channel(filter.component_y));
    let [r, g, b, a] = [filter.color.r, filter.color.g, filter.color.b, filter.color.a].map(u32::from);
    let color = [r * a / 255, g * a / 255, b * a / 255, a].map(|c| c as u8);

    // The neighbour of an edge is the other edge if the picture repeats.
    let wraps = filter.mode == DisplacementMapFilterMode::Wrap;
    let inside = |at: i32, size: i32| {
        if (0..size).contains(&at) {
            at
        } else if wraps {
            at.rem_euclid(size)
        } else {
            at.clamp(0, size - 1)
        }
    };
    let pixel = |x: i32, y: i32| u32::from_le_bytes(source.pixels[(y * width + x) as usize]);

    let mut pixels = Vec::with_capacity(size.0 * size.1);
    for y in from.1 as i32..(from.1 + size.1) as i32 {
        let map_y = y - filter.map_point.1;
        let row = if (0..map.height as i32).contains(&map_y) {
            &map.pixels[map_y as usize * map.width..][..map.width]
        } else {
            &[]
        };
        for x in from.0 as i32..(from.0 + size.0) as i32 {
            let here = source.pixels[(y * width + x) as usize];
            let Some(value) = row.get((x - filter.map_point.0) as usize) else {
                pixels.push(here);
                continue;
            };
            let move_x = channel_x.map_or(0, |c| moves_x[usize::from(value[c])]);
            let move_y = channel_y.map_or(0, |c| moves_y[usize::from(value[c])]);
            let (at_x, at_y) = ((x << 8).saturating_add(move_x), (y << 8).saturating_add(move_y));
            let (left, top) = (at_x >> 8, at_y >> 8);

            // The place counts as outside from the edge of the last pixel on.
            let outside = at_x < -128
                || at_y < -128
                || at_x > (width << 8) - 128
                || at_y > (height << 8) - 128;
            if outside {
                match filter.mode {
                    DisplacementMapFilterMode::Ignore => {
                        pixels.push(here);
                        continue;
                    }
                    DisplacementMapFilterMode::Color => {
                        pixels.push(color);
                        continue;
                    }
                    DisplacementMapFilterMode::Clamp | DisplacementMapFilterMode::Wrap => {}
                }
            }

            let (x0, y0) = (inside(left, width), inside(top, height));
            let (part_x, part_y) = ((at_x & 255) as u32, (at_y & 255) as u32);
            pixels.push(if part_x | part_y == 0 {
                source.pixels[(y0 * width + x0) as usize]
            } else {
                let (x1, y1) = (inside(left + 1, width), inside(top + 1, height));
                let upper = mix(pixel(x0, y0), pixel(x1, y0), part_x);
                let lower = mix(pixel(x0, y1), pixel(x1, y1), part_x);
                mix(upper, lower, part_y).to_le_bytes()
            });
        }
    }
    Picture { width: size.0, height: size.1, pixels }
}

/// `part` / 256 of `b` and the rest of `a`, for four channels at once.
fn mix(a: u32, b: u32, part: u32) -> u32 {
    const EVEN: u32 = 0x00ff_00ff;
    const HALF: u32 = 0x0080_0080;
    let rest = 256 - part;
    let even = ((a & EVEN) * rest + (b & EVEN) * part + HALF) >> 8;
    let odd = ((a >> 8) & EVEN) * rest + ((b >> 8) & EVEN) * part + HALF;
    (even & EVEN) | (odd & !EVEN)
}

/// The opacity of every pixel, blurred.
fn blurred_alpha(picture: &Picture, size: (f32, f32), passes: u8) -> Picture {
    let mut blurred = Picture {
        width: picture.width,
        height: picture.height,
        pixels: picture.pixels.iter().map(|p| [0, 0, 0, p[3]]).collect(),
    };
    blur(&mut blurred, 3, size, passes);
    blurred
}

/// The same as `filter_ramp.frag`.
fn ramp(picture: &mut Picture, filter: &RampFilter) {
    let blurred = blurred_alpha(picture, filter.blur, filter.passes);
    let (width, height) = (picture.width as isize, picture.height as isize);
    let (dx, dy) = (filter.offset.0.round() as isize, filter.offset.1.round() as isize);
    let at = |x: isize, y: isize| {
        if (0..width).contains(&x) && (0..height).contains(&y) {
            f32::from(blurred.pixels[(y * width + x) as usize][3]) / 255.0
        } else {
            0.0
        }
    };
    for y in 0..height {
        for x in 0..width {
            let shadow = at(x - dx, y - dy);
            let place = if filter.is_glow {
                let blur = if filter.area == RampArea::Inside { 1.0 - shadow } else { shadow };
                blur * filter.strength
            } else {
                0.5 - 0.5 * ((at(x + dx, y + dy) - shadow) * filter.strength).clamp(-1.0, 1.0)
            };
            let color = filter.ramp[(place.clamp(0.0, 1.0) * 255.0 + 0.5) as usize].map(f32::from);
            let pixel = &mut picture.pixels[(y * width + x) as usize];
            let source = f32::from(pixel[3]) / 255.0;
            let (here, keep) = match filter.area {
                RampArea::Around => (1.0 - source, 1.0),
                RampArea::Inside => (source, 1.0 - color[3] / 255.0),
                RampArea::Everywhere => (1.0, 1.0 - color[3] / 255.0),
            };
            let keep = if filter.knockout { 0.0 } else { keep };
            for (channel, color) in pixel.iter_mut().zip(color) {
                *channel = (color * here + f32::from(*channel) * keep + 0.5) as u8;
            }
        }
    }
}

fn color_matrix(pixels: &mut [[u8; 4]], m: &[f32; 20]) {
    // Pictures have runs of one colour.
    let mut last = ([0; 4], matrix_pixel([0; 4], m));
    for pixel in pixels {
        if *pixel != last.0 {
            last = (*pixel, matrix_pixel(*pixel, m));
        }
        *pixel = last.1;
    }
}

fn matrix_pixel(pixel: [u8; 4], m: &[f32; 20]) -> [u8; 4] {
    let alpha = f32::from(pixel[3]);
    let scale = if pixel[3] == 0 { 0.0 } else { 255.0 / alpha };
    let color = [
        f32::from(pixel[0]) * scale,
        f32::from(pixel[1]) * scale,
        f32::from(pixel[2]) * scale,
        alpha,
    ];
    let row = |i: usize| {
        let m = &m[i * 5..i * 5 + 5];
        (m[0] * color[0] + m[1] * color[1] + m[2] * color[2] + m[3] * color[3] + m[4]).clamp(0.0, 255.0)
    };
    let alpha = row(3);
    let channel = |i: usize| (row(i) * (alpha / 255.0) + 0.5) as u8;
    [channel(0), channel(1), channel(2), (alpha + 0.5) as u8]
}

struct Glow {
    color: swf::Color,
    strength: f32,
    inner: bool,
    knockout: bool,
    /// Show the object as well.
    keep: bool,
    /// How far a shadow falls.
    offset: (isize, isize),
}

impl Glow {
    fn apply(&self, picture: &mut Picture, size: (f32, f32), passes: u8) {
        let blurred = blurred_alpha(picture, size, passes);
        let (width, height) = (picture.width as isize, picture.height as isize);
        let color = [self.color.r, self.color.g, self.color.b, 255].map(f32::from);
        let opacity = f32::from(self.color.a) / 255.0;
        for y in 0..height {
            for x in 0..width {
                let (from_x, from_y) = (x - self.offset.0, y - self.offset.1);
                let blur = if (0..width).contains(&from_x) && (0..height).contains(&from_y) {
                    f32::from(blurred.pixels[(from_y * width + from_x) as usize][3]) / 255.0
                } else {
                    0.0
                };
                let pixel = &mut picture.pixels[(y * width + x) as usize];
                let source = f32::from(pixel[3]) / 255.0;
                let blur = if self.inner { 1.0 - blur } else { blur };
                let alpha = opacity * (blur * self.strength).clamp(0.0, 1.0);
                // Where it shows: on the object (inner) or around it.
                let glow = if self.inner {
                    alpha * source
                } else if self.knockout || self.keep {
                    alpha * (1.0 - source)
                } else {
                    alpha
                };
                let keep = match self.keep && !self.knockout {
                    true if self.inner => 1.0 - alpha,
                    true => 1.0,
                    false => 0.0,
                };
                for (channel, color) in pixel.iter_mut().zip(color) {
                    *channel = (color * glow + f32::from(*channel) * keep + 0.5) as u8;
                }
            }
        }
    }
}

/// A box blur of one channel, `passes` times. As in Flash, the outermost pixels
/// go on outside the picture.
fn blur(picture: &mut Picture, channel: usize, size: (f32, f32), passes: u8) {
    let (width, height) = (picture.width, picture.height);
    let mut line = Vec::new();
    for _ in 0..passes.min(15) {
        if let Some(weights) = Weights::new(size.0) {
            for y in 0..height {
                weights.blur_line(&mut picture.pixels, channel, y * width, 1, width, &mut line);
            }
        }
        if let Some(weights) = Weights::new(size.1) {
            for x in 0..width {
                weights.blur_line(&mut picture.pixels, channel, x, width, height, &mut line);
            }
        }
    }
}

/// A box as wide as the blur, whose outermost pixels may count for less.
struct Weights {
    /// Pixels to each side that count fully.
    full: usize,
    /// How much the next ones count, of 256.
    edge: u32,
    /// 2^24 divided by the sum of all weights.
    scale: u32,
}

impl Weights {
    fn new(size: f32) -> Option<Self> {
        let size = size.min(255.0);
        if size <= 1.0 {
            return None;
        }
        let radius = (size - 1.0) / 2.0;
        let full = radius.ceil() - 1.0;
        let edge = ((radius - full) * 256.0) as u32;
        let full = full as usize;
        Some(Self { full, edge, scale: (1 << 24) / ((2 * full as u32 + 1) * 256 + 2 * edge) })
    }

    fn blur_line(
        &self,
        pixels: &mut [[u8; 4]],
        channel: usize,
        start: usize,
        step: usize,
        len: usize,
        line: &mut Vec<u8>,
    ) {
        // With room on both sides, there are no ends to look out for.
        let margin = self.full + 1;
        let (first, last) = (pixels[start][channel], pixels[start + (len - 1) * step][channel]);
        line.clear();
        line.resize(margin, first);
        line.extend((0..len).map(|i| pixels[start + i * step][channel]));
        line.resize(len + 2 * margin, last);
        if line.iter().all(|&v| v == first) {
            return;
        }
        let mut sum: u32 = line[1..2 * margin].iter().map(|&v| u32::from(v)).sum();
        for i in 0..len {
            let (before, after) = (u32::from(line[i]), u32::from(line[i + 2 * margin]));
            let total = sum * 256 + (before + after) * self.edge;
            pixels[start + i * step][channel] = ((total * self.scale + (1 << 23)) >> 24) as u8;
            sum = sum + after - u32::from(line[i + 1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_dot() -> Picture {
        let mut pixels = vec![[0; 4]; 81];
        pixels[40] = [255; 4];
        Picture { width: 9, height: 9, pixels }
    }

    #[test]
    fn displacement_edges() {
        let line = |values: &[u8]| Picture {
            width: values.len(),
            height: 1,
            pixels: values.iter().map(|v| [*v, 0, 0, 255]).collect(),
        };
        let reds = |mode, map: &[u8]| {
            let filter = DisplacementMapFilter {
                component_x: 1,
                scale_x: 256.0,
                color: swf::Color::from_rgba(0xff63_0000),
                mode,
                ..Default::default()
            };
            let moved = displace(&line(&[10, 20, 30]), &line(map), &filter, (0, 0), (3, 1));
            moved.pixels.iter().map(|p| p[0]).collect::<Vec<_>>()
        };
        use DisplacementMapFilterMode::*;
        // 128 stays, 129 is taken from the next pixel, 126 from two before.
        assert_eq!(reds(Wrap, &[128, 128, 128]), [10, 20, 30]);
        assert_eq!(reds(Wrap, &[129, 129, 129]), [20, 30, 10]);
        assert_eq!(reds(Clamp, &[126, 126, 129]), [10, 10, 30]);
        assert_eq!(reds(Ignore, &[126, 126, 126]), [10, 20, 10]);
        assert_eq!(reds(Color, &[126, 129, 129]), [99, 30, 99]);
        // Nothing moves where the map doesn't reach.
        assert_eq!(reds(Wrap, &[129]), [20, 20, 30]);
    }

    #[test]
    fn blur_spreads_evenly() {
        let mut picture = one_dot();
        blur(&mut picture, 3, (3.0, 3.0), 1);
        for y in 0..9 {
            for x in 0..9 {
                let inside = (3..6).contains(&x) && (3..6).contains(&y);
                assert_eq!(picture.pixels[y * 9 + x][3], if inside { 28 } else { 0 });
            }
        }
    }

    #[test]
    fn blur_never_overflows() {
        for size in 2..=255 {
            let mut picture = Picture { width: 300, height: 1, pixels: vec![[255; 4]; 300] };
            blur(&mut picture, 0, (size as f32 + 0.3, 0.0), 1);
            assert!(picture.pixels.iter().all(|p| p[0] == 255), "{size}");
            picture.pixels[0][0] = 0;
            blur(&mut picture, 0, (size as f32 + 0.3, 0.0), 1);
            assert!(picture.pixels[299][0] >= 254, "{size}: {}", picture.pixels[299][0]);
        }
    }

    #[test]
    fn identity_matrix_changes_nothing() {
        let mut m = [0.0; 20];
        for i in 0..4 {
            m[i * 6] = 1.0;
        }
        for alpha in 0..=255u8 {
            for value in 0..=alpha {
                assert_eq!(matrix_pixel([value, 0, alpha, alpha], &m), [value, 0, alpha, alpha]);
            }
        }
    }
}
