//! This file is a Rust port of the C reference implementation of the
//! feTurbulence element in the SVG specification. It's the usual Perlin noise.
//!
//! See: <https://www.w3.org/TR/SVG11/filters.html#feTurbulenceElement>.
//! The `octave_offsets` parameter of `turbulence` was added after porting.

// Copyright © 2015 W3C® (MIT, ERCIM, Keio, Beihang).
// This software or document includes material copied from or derived
// from https://www.w3.org/TR/SVG11/filters.html#feTurbulenceElement.

/* Produces results in the range [1, 2**31 - 2].
Algorithm is: r = (a * r) mod m
where a = 16807 and m = 2**31 - 1 = 2147483647
See [Park & Miller], CACM vol. 31 no. 10 p. 1195, Oct. 1988
To test: the algorithm should produce the result 1043618065
as the 10,000th generated number if the original seed is 1.
*/
const RAND_M: i64 = 2147483647; // 2**31 - 1
const RAND_A: i64 = 16807; // 7**5; primitive root of m
const RAND_Q: i64 = 127773; // m / a
const RAND_R: i64 = 2836; // m % a
fn setup_seed(mut seed: i64) -> i64 {
    if seed <= 0 {
        seed = -(seed % (RAND_M - 1)) + 1
    };
    if seed > RAND_M - 1 {
        seed = RAND_M - 1
    };
    seed
}

fn random(seed: i64) -> i64 {
    let mut result = RAND_A * (seed % RAND_Q) - RAND_R * (seed / RAND_Q);
    if result <= 0 {
        result += RAND_M
    };
    result
}

#[derive(Copy, Clone)]
pub struct StitchInfo {
    /// How much width to subtract to wrap for stitching.
    width: i32,
    /// How much height to subtract to wrap for stitching.
    height: i32,
    /// Minimum value of x to wrap.
    wrap_x: i32,
    /// Minimum value of y to wrap.
    wrap_y: i32,
}

fn s_curve(t: f64) -> f64 {
    t * t * (3. - 2. * t)
}

fn lerp(t: f64, a: f64, b: f64) -> f64 {
    a + t * (b - a)
}

const B_SIZE: usize = 0x100;
const BM: i32 = 0xff;
const PERLIN_N: i32 = 0x1000;
// const NP: i32 = 12; // 2^PerlinN
// const NM: i32 = 0xfff;

pub struct Turbulence {
    lattice_selector: [i32; B_SIZE + B_SIZE + 2],
    gradient: [[[f64; 2]; B_SIZE + B_SIZE + 2]; 4],
}

#[expect(clippy::many_single_char_names, clippy::needless_range_loop)] // for the sake of similarity with the original
impl Turbulence {
    pub fn from_seed(mut seed: i64) -> Self {
        let mut s: f64;
        let mut lattice_selector = [0_i32; B_SIZE + B_SIZE + 2];
        let mut gradient = [[[0.0_f64; 2]; B_SIZE + B_SIZE + 2]; 4];

        seed = setup_seed(seed);
        for k in 0..4 {
            for i in 0..B_SIZE {
                lattice_selector[i] = i as i32;
                for j in 0..2 {
                    seed = random(seed);
                    gradient[k][i][j] =
                        ((seed % (B_SIZE + B_SIZE) as i64) - B_SIZE as i64) as f64 / B_SIZE as f64;
                }
                s = f64::sqrt(
                    gradient[k][i][0] * gradient[k][i][0] + gradient[k][i][1] * gradient[k][i][1],
                );
                gradient[k][i][0] /= s;
                gradient[k][i][1] /= s;
            }
        }
        for i in (1..B_SIZE).rev() {
            let k = lattice_selector[i];
            seed = random(seed);
            let j = (seed % B_SIZE as i64) as usize;
            lattice_selector[i] = lattice_selector[j];
            lattice_selector[j] = k;
        }
        for i in 0..B_SIZE + 2 {
            lattice_selector[B_SIZE + i] = lattice_selector[i];
            for k in 0..4 {
                for j in 0..2 {
                    gradient[k][B_SIZE + i][j] = gradient[k][i][j];
                }
            }
        }

        Turbulence {
            gradient,
            lattice_selector,
        }
    }

    #[cfg(test)]
    fn noise2(
        &self,
        color_channel: usize,
        vec: (f64, f64),
        stitch_info: Option<StitchInfo>,
    ) -> f64 {
        let t = vec.0 + PERLIN_N as f64;
        let mut bx0 = t as i32;
        let mut bx1 = bx0 + 1;
        let rx0 = t - (t as i32) as f64;
        let rx1 = rx0 - 1.0;

        let t = vec.1 + PERLIN_N as f64;
        let mut by0 = t as i32;
        let mut by1 = by0 + 1;
        let ry0 = t - (t as i32) as f64;
        let ry1 = ry0 - 1.0;

        // If stitching, adjust lattice points accordingly.
        if let Some(stitch_info) = stitch_info {
            if bx0 >= stitch_info.wrap_x {
                bx0 -= stitch_info.width;
            }
            if bx1 >= stitch_info.wrap_x {
                bx1 -= stitch_info.width;
            }
            if by0 >= stitch_info.wrap_y {
                by0 -= stitch_info.height;
            }
            if by1 >= stitch_info.wrap_y {
                by1 -= stitch_info.height;
            }
        }

        bx0 &= BM;
        bx1 &= BM;
        by0 &= BM;
        by1 &= BM;

        let i = self.lattice_selector[bx0 as usize];
        let j = self.lattice_selector[bx1 as usize];
        let b00 = self.lattice_selector[(i + by0) as usize];
        let b10 = self.lattice_selector[(j + by0) as usize];
        let b01 = self.lattice_selector[(i + by1) as usize];
        let b11 = self.lattice_selector[(j + by1) as usize];

        let sx = s_curve(rx0);
        let sy = s_curve(ry0);

        let q = self.gradient[color_channel][b00 as usize];
        let u = rx0 * q[0] + ry0 * q[1];
        let q = self.gradient[color_channel][b10 as usize];
        let v = rx1 * q[0] + ry0 * q[1];
        let a = lerp(sx, u, v);

        let q = self.gradient[color_channel][b01 as usize];
        let u = rx0 * q[0] + ry1 * q[1];
        let q = self.gradient[color_channel][b11 as usize];
        let v = rx1 * q[0] + ry1 * q[1];
        let b = lerp(sx, u, v);

        lerp(sy, a, b)
    }

    /// RuffleVita: the frequencies and stitch values `turbulence` starts
    /// from, which are the same for every pixel of a `perlinNoise` call.
    pub fn stitching(
        mut base_freq: (f64, f64),
        tile_pos: (f64, f64),
        tile_size: (f64, f64),
    ) -> ((f64, f64), Option<StitchInfo>) {
        // When stitching tiled turbulence, the frequencies must be adjusted
        // so that the tile borders will be continuous.
        if base_freq.0 != 0.0 {
            let lo_freq = (tile_size.0 * base_freq.0).floor() / tile_size.0;
            let hi_freq = (tile_size.0 * base_freq.0).ceil() / tile_size.0;
            base_freq.0 = if base_freq.0 / lo_freq < hi_freq / base_freq.0 {
                lo_freq
            } else {
                hi_freq
            };
        }
        if base_freq.1 != 0.0 {
            let lo_freq = (tile_size.1 * base_freq.0).floor() / tile_size.1;
            let hi_freq = (tile_size.1 * base_freq.1).ceil() / tile_size.1;
            base_freq.1 = if base_freq.1 / lo_freq < hi_freq / base_freq.1 {
                lo_freq
            } else {
                hi_freq
            };
        }
        // Set up initial stitch values.
        let w = (tile_size.0 * base_freq.0 + 0.5) as i32;
        let h = (tile_size.1 * base_freq.1 + 0.5) as i32;
        let stitch_info = StitchInfo {
            width: w,
            height: h,
            wrap_x: (tile_pos.0 * base_freq.0) as i32 + PERLIN_N + w,
            wrap_y: (tile_pos.1 * base_freq.1) as i32 + PERLIN_N + h,
        };
        (base_freq, Some(stitch_info))
    }

    /// One value of what `Noise` works out for whole rows.
    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub fn turbulence_with(
        &self,
        color_channel: usize,
        point: (f64, f64),
        base_freq: (f64, f64),
        mut stitch_info: Option<StitchInfo>,
        num_octaves: usize,
        fractal_sum: bool,
        octave_offsets: &[(f64, f64)],
    ) -> f64 {
        let mut sum = 0.0;
        let mut ratio = 1.0;
        for octave in 0..num_octaves {
            let offset = octave_offsets.get(octave).unwrap();
            let vec = (
                (point.0 + offset.0) * base_freq.0 * ratio,
                (point.1 + offset.1) * base_freq.1 * ratio,
            );
            let noise = self.noise2(color_channel, vec, stitch_info);
            sum += if fractal_sum { noise } else { noise.abs() } / ratio;
            ratio *= 2.0;
            if let Some(ref mut stitch_info) = stitch_info {
                // Update stitch values. Subtracting PerlinN before the multiplication and
                // adding it afterward simplifies to subtracting it once.
                stitch_info.width *= 2;
                stitch_info.wrap_x = 2 * stitch_info.wrap_x - PERLIN_N;
                stitch_info.height *= 2;
                stitch_info.wrap_y = 2 * stitch_info.wrap_y - PERLIN_N;
            }
        }
        sum
    }
}

/// RuffleVita: what one `perlinNoise` call works out, a row at a time. The
/// reference implementation starts from scratch for every pixel, channel and
/// octave, which froze Happy Wheels for ten seconds on the Vita. Here, what
/// depends on only x or y is worked out once, by the very same operations.
pub struct Noise<'a> {
    turbulence: &'a Turbulence,
    base_freq: (f64, f64),
    fractal_sum: bool,
    octaves: Vec<Octave>,
}

struct Octave {
    offset: f64,
    ratio: f64,
    stitch_info: Option<StitchInfo>,
    columns: Vec<Column>,
}

#[derive(Copy, Clone)]
struct Column {
    /// The lattice values left and right of it.
    selectors: (i32, i32),
    rx0: f64,
    rx1: f64,
    sx: f64,
}

/// The lattice points around `t`, not wrapped yet, and how far it is from them.
fn lattice(t: f64) -> (i32, i32, f64, f64) {
    let t = t + PERLIN_N as f64;
    let b0 = t as i32;
    let r0 = t - b0 as f64;
    (b0, b0.wrapping_add(1), r0, r0 - 1.0)
}

impl<'a> Noise<'a> {
    /// `base_freq` and `stitch_info` are from `Turbulence::stitching`, or as
    /// given and `None` when not stitching.
    pub fn new(
        turbulence: &'a Turbulence,
        width: u32,
        base_freq: (f64, f64),
        mut stitch_info: Option<StitchInfo>,
        fractal_sum: bool,
        octave_offsets: &[(f64, f64)],
    ) -> Self {
        let mut ratio = 1.0;
        let octaves = octave_offsets
            .iter()
            .map(|offset| {
                let columns = (0..width)
                    .map(|x| {
                        let (mut bx0, mut bx1, rx0, rx1) =
                            lattice((f64::from(x) + offset.0) * base_freq.0 * ratio);
                        if let Some(stitch_info) = stitch_info {
                            if bx0 >= stitch_info.wrap_x {
                                bx0 = bx0.wrapping_sub(stitch_info.width);
                            }
                            if bx1 >= stitch_info.wrap_x {
                                bx1 = bx1.wrapping_sub(stitch_info.width);
                            }
                        }
                        let selector = |b: i32| turbulence.lattice_selector[(b & BM) as usize];
                        Column { selectors: (selector(bx0), selector(bx1)), rx0, rx1, sx: s_curve(rx0) }
                    })
                    .collect();
                let octave = Octave { offset: offset.1, ratio, stitch_info, columns };
                ratio *= 2.0;
                if let Some(ref mut stitch_info) = stitch_info {
                    // Subtracting PerlinN before the multiplication and adding
                    // it afterward simplifies to subtracting it once.
                    let wrap = |n: i32| n.wrapping_mul(2).wrapping_sub(PERLIN_N);
                    stitch_info.width = stitch_info.width.wrapping_mul(2);
                    stitch_info.wrap_x = wrap(stitch_info.wrap_x);
                    stitch_info.height = stitch_info.height.wrapping_mul(2);
                    stitch_info.wrap_y = wrap(stitch_info.wrap_y);
                }
                octave
            })
            .collect();
        Self { turbulence, base_freq, fractal_sum, octaves }
    }

    /// The noise of row `y`, as long as the width.
    pub fn row(&self, color_channel: usize, y: u32, sums: &mut [f64]) {
        sums.fill(0.0);
        let gradient = &self.turbulence.gradient[color_channel];
        for octave in &self.octaves {
            let (mut by0, mut by1, ry0, ry1) =
                lattice((f64::from(y) + octave.offset) * self.base_freq.1 * octave.ratio);
            if let Some(stitch_info) = octave.stitch_info {
                if by0 >= stitch_info.wrap_y {
                    by0 = by0.wrapping_sub(stitch_info.height);
                }
                if by1 >= stitch_info.wrap_y {
                    by1 = by1.wrapping_sub(stitch_info.height);
                }
            }
            by0 &= BM;
            by1 &= BM;
            let sy = s_curve(ry0);
            // (A power of two: the same as dividing.)
            let scale = 1.0 / octave.ratio;

            // The gradients at a point of the lattice: the x part, and the y
            // part already multiplied, as it's the same along the row.
            let corner = |selector: i32, by: i32, ry: f64| {
                let b = self.turbulence.lattice_selector[(selector + by) as usize];
                let q = gradient[b as usize];
                (q[0], ry * q[1])
            };
            let mut selectors = (-1, -1);
            let mut corners = [(0.0, 0.0); 4];
            for (sum, column) in sums.iter_mut().zip(&octave.columns) {
                if column.selectors != selectors {
                    selectors = column.selectors;
                    corners = [
                        corner(selectors.0, by0, ry0),
                        corner(selectors.1, by0, ry0),
                        corner(selectors.0, by1, ry1),
                        corner(selectors.1, by1, ry1),
                    ];
                }
                let [q00, q10, q01, q11] = corners;
                let &Column { rx0, rx1, sx, .. } = column;
                let a = lerp(sx, rx0 * q00.0 + q00.1, rx1 * q10.0 + q10.1);
                let b = lerp(sx, rx0 * q01.0 + q01.1, rx1 * q11.0 + q11.1);
                let noise = lerp(sy, a, b);
                *sum += if self.fractal_sum { noise } else { noise.abs() } * scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_match_the_reference() {
        let turbulence = Turbulence::from_seed(1234);
        let (width, height) = (97_u32, 41_u32);
        let offsets = [(0.0, 0.0), (13.5, -200.25), (-7000.0, 3.0), (0.3, 1e6)];
        for freq in [(0.01, 0.02), (0.37, 0.11), (0.0, 0.05), (3.0, 1.5)] {
            for stitch in [false, true] {
                for fractal_sum in [false, true] {
                    let (freq, stitch_info) = if stitch {
                        Turbulence::stitching(freq, (0.0, 0.0), (width.into(), height.into()))
                    } else {
                        (freq, None)
                    };
                    let noise =
                        Noise::new(&turbulence, width, freq, stitch_info, fractal_sum, &offsets);
                    let mut row = vec![0.0; width as usize];
                    for channel in 0..4 {
                        for y in 0..height {
                            noise.row(channel, y, &mut row);
                            for x in 0..width {
                                let expected = turbulence.turbulence_with(
                                    channel,
                                    (x.into(), y.into()),
                                    freq,
                                    stitch_info,
                                    offsets.len(),
                                    fractal_sum,
                                    &offsets,
                                );
                                assert_eq!(row[x as usize].to_bits(), expected.to_bits());
                            }
                        }
                    }
                }
            }
        }
    }
}
