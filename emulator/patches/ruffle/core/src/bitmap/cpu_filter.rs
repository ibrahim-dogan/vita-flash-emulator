//! RuffleVita: `BitmapData.applyFilter` on the CPU.
//!
//! The renderer only filters display objects. Games filter bitmaps once, to
//! tint or soften a picture, or a little one now and then, and mostly read
//! or change its pixels afterwards.

use ruffle_render::filters::{Filter, RampArea, RampFilter};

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
