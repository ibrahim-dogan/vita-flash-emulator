//! Overlay, hard light, invert and darken, which need to know what's behind
//! them.
//!
//! Neither the Vita's GL nor its blending can read that, but with `k = 2s - a`
//! for each premultiplied colour `s` with alpha `a`, two ordinary passes over
//! the backdrop `d` do it:
//!
//! * hard light is `d * (1 - |k|) + max(k, 0)`, exactly;
//! * overlay is `d * (1 + k)` where `s` is light. Where it's dark, it's the
//!   same mirrored: `(d - m / (1 + m)) * (1 + m)` with `m = -k`. That's exact
//!   for a black, grey or white `s` and for a black or white `d`, and at most
//!   0.17 off in between;
//! * darken is the smaller of `d` and `s + 1 - a`: exact where either `s` is
//!   opaque or `d` is white.

use crate::{ShaderProgram, ShaderUniform};
use glow::HasContext;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Light {
    HardLight,
    Overlay,
    Invert,
    Darken,
}

/// One way to draw something: what the fragment shader makes of `k` and `a`
/// (see `light` in `with_light`), and how that's blended.
struct Pass {
    weights: [f32; 4],
    /// Added to all of that.
    offset: f32,
    equation: u32,
    source: u32,
    dest: u32,
    /// The first of two passes leaves the alpha to the second.
    writes_alpha: bool,
}

const fn pass(weights: [f32; 4], equation: u32, source: u32, dest: u32, writes_alpha: bool) -> Pass {
    Pass { weights, offset: 0.0, equation, source, dest, writes_alpha }
}

impl Light {
    fn passes(self) -> &'static [Pass] {
        const HARD_LIGHT: &[Pass] = &[
            pass([1.0, 1.0, 0.0, 0.0], glow::FUNC_ADD, glow::ZERO, glow::ONE_MINUS_SRC_COLOR, false),
            pass([0.0, 1.0, 0.0, 0.0], glow::FUNC_ADD, glow::ONE, glow::ONE, true),
        ];
        const OVERLAY: &[Pass] = &[
            pass([0.0, 0.0, 1.0, 0.0], glow::FUNC_REVERSE_SUBTRACT, glow::ONE, glow::ONE, false),
            pass([1.0, 1.0, 0.0, 0.0], glow::FUNC_ADD, glow::DST_COLOR, glow::ONE, true),
        ];
        const INVERT: &[Pass] = &[pass(
            [0.0, 0.0, 0.0, 1.0],
            glow::FUNC_ADD,
            glow::ONE_MINUS_DST_COLOR,
            glow::ONE_MINUS_SRC_COLOR,
            true,
        )];
        // `(k - a) / 2 + 1` is `s + 1 - a`.
        const DARKEN: &[Pass] = &[Pass {
            offset: 1.0,
            ..pass([-0.5, 0.5, 0.0, -0.5], glow::MIN, glow::ONE, glow::ONE, true)
        }];
        match self {
            Light::Darken => DARKEN,
            Light::HardLight => HARD_LIGHT,
            Light::Overlay => OVERLAY,
            Light::Invert => INVERT,
        }
    }
}

/// `fragment`, one of our shaders, with its colour changed for a `Pass`.
pub(crate) fn with_light(fragment: &str) -> String {
    let function = "
uniform vec4 u_light;
uniform float u_light_offset;

vec4 light(vec4 color) {
    vec3 k = color.rgb * 2.0 - color.a;
    vec3 dark = max(-k, 0.0);
    vec3 rgb = dark * u_light.x + max(k, 0.0) * u_light.y + dark / (dark + 1.0) * u_light.z + color.a * u_light.w;
    return vec4(rgb + u_light_offset, color.a);
}

void main() {";
    let mut out = String::new();
    for line in fragment.replacen("\nvoid main() {", function, 1).lines() {
        match line.split_once("gl_FragColor = ") {
            Some((indent, value)) => {
                let value = value.trim_end().trim_end_matches(';');
                out.push_str(&format!("{indent}gl_FragColor = light({value});\n"));
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// `glDrawElements` with the current program, once for each pass of `light`.
///
/// # Safety
/// Like `draw_elements`; `program` is the one in use.
pub(crate) unsafe fn draw(
    gl: &glow::Context,
    light: Option<Light>,
    program: *const ShaderProgram,
    mode: u32,
    count: i32,
    index_type: u32,
) {
    let Some(light) = light else {
        unsafe { gl.draw_elements(mode, count, index_type, 0) };
        return;
    };
    for pass in light.passes() {
        unsafe {
            (*program).uniform4fv(gl, ShaderUniform::Light, &pass.weights);
            (*program).uniform1f(gl, ShaderUniform::LightOffset, pass.offset);
            let (alpha_source, alpha_dest) =
                if pass.writes_alpha { (glow::ONE, glow::ONE_MINUS_SRC_ALPHA) } else { (glow::ZERO, glow::ONE) };
            gl.blend_equation_separate(pass.equation, glow::FUNC_ADD);
            gl.blend_func_separate(pass.source, pass.dest, alpha_source, alpha_dest);
            gl.draw_elements(mode, count, index_type, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the GPU does with `Light`, for one channel.
    fn blend(light: Light, s: f32, a: f32, mut d: f32) -> f32 {
        let k = s * a * 2.0 - a;
        let dark = (-k).max(0.0);
        for pass in light.passes() {
            let [x, y, z, w] = pass.weights;
            let src = dark * x + k.max(0.0) * y + dark / (dark + 1.0) * z + a * w + pass.offset;
            if pass.equation == glow::MIN {
                d = d.min(src);
                continue;
            }
            let factor = |f| match f {
                glow::ZERO => 0.0,
                glow::ONE => 1.0,
                glow::DST_COLOR => d,
                glow::ONE_MINUS_DST_COLOR => 1.0 - d,
                glow::ONE_MINUS_SRC_COLOR => 1.0 - src,
                _ => unreachable!(),
            };
            let (from, to) = (src * factor(pass.source), d * factor(pass.dest));
            d = if pass.equation == glow::FUNC_ADD { to + from } else { to - from }.clamp(0.0, 1.0);
        }
        d
    }

    fn hard_light(s: f32, d: f32) -> f32 {
        if s <= 0.5 { 2.0 * s * d } else { 1.0 - 2.0 * (1.0 - s) * (1.0 - d) }
    }

    fn worst(light: Light, a: f32, want: impl Fn(f32, f32) -> f32) -> f32 {
        let steps = || (0..=40).map(|i| i as f32 / 40.0);
        steps()
            .flat_map(|s| steps().map(move |d| (s, d)))
            .map(|(s, d)| (blend(light, s, a, d) - (d * (1.0 - a) + want(s, d) * a)).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn formulas() {
        for a in [0.0, 0.3, 0.5, 1.0] {
            assert!(worst(Light::HardLight, a, hard_light) < 1e-5);
            assert!(worst(Light::Invert, a, |_, d| 1.0 - d) < 1e-5);
            assert!(worst(Light::Overlay, a, |s, d| hard_light(d, s)) < 0.18);
        }
        assert!(worst(Light::Darken, 1.0, f32::min) < 1e-5);
        assert!(worst(Light::Darken, 0.5, f32::min) < 0.26);
        for d in [0.0, 0.2, 0.5, 0.9, 1.0] {
            for s in [0.0, 0.5, 1.0] {
                assert!((blend(Light::Overlay, s, 1.0, d) - hard_light(d, s)).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn every_shader_gets_it() {
        for shader in [
            include_str!("../shaders/color.frag"),
            include_str!("../shaders/bitmap.frag"),
            include_str!("../shaders/gradient.frag"),
            include_str!("../shaders/batch_gradient.frag"),
        ] {
            let lit = with_light(shader);
            assert_eq!(lit.matches("uniform vec4 u_light").count(), 1);
            assert_eq!(lit.matches("gl_FragColor = light(").count(), shader.matches("gl_FragColor").count());
        }
    }
}
