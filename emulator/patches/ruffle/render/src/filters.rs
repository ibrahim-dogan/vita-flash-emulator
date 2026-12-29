use crate::bitmap::BitmapHandle;
use crate::pixel_bender::PixelBenderShaderHandle;
use crate::pixel_bender_support::PixelBenderShaderArgument;
use std::{any::Any, fmt::Debug};
use swf::{Color, Rectangle, Twips};

#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    BevelFilter(swf::BevelFilter),
    BlurFilter(swf::BlurFilter),
    ColorMatrixFilter(swf::ColorMatrixFilter),
    ConvolutionFilter(swf::ConvolutionFilter),
    DisplacementMapFilter(DisplacementMapFilter),
    DropShadowFilter(swf::DropShadowFilter),
    GlowFilter(swf::GlowFilter),
    GradientBevelFilter(swf::GradientFilter),
    GradientGlowFilter(swf::GradientFilter),
    ShaderFilter(ShaderFilter<'static>),
}

#[derive(Debug, Clone)]
pub struct ShaderFilter<'a> {
    pub bottom_extension: i32,
    pub left_extension: i32,
    pub right_extension: i32,
    pub top_extension: i32,
    /// The AVM2 `flash.display.Shader` object that we extracted
    /// the `shader` and `shader_args` fields from. This is used when
    /// we reconstruct a `ShaderFilter` object in the AVM2 `DisplayObject.filters`
    /// (Flash re-uses the same object)
    pub shader_object: Box<dyn ShaderObject>,
    pub shader: PixelBenderShaderHandle,
    pub shader_args: Vec<PixelBenderShaderArgument<'a>>,
}

impl PartialEq for ShaderFilter<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.bottom_extension == other.bottom_extension
            && self.left_extension == other.left_extension
            && self.right_extension == other.right_extension
            && self.top_extension == other.top_extension
            && self.shader_object.equals(other.shader_object.as_ref())
            && self.shader == other.shader
            && self.shader_args == other.shader_args
    }
}

pub trait ShaderObject: Any + Debug {
    fn clone_box(&self) -> Box<dyn ShaderObject>;

    fn equals(&self, other: &dyn ShaderObject) -> bool;
}

impl Clone for Box<dyn ShaderObject> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

impl Filter {
    pub fn scale(&mut self, x: f32, y: f32) {
        match self {
            Filter::BevelFilter(filter) => filter.scale(x, y),
            Filter::BlurFilter(filter) => filter.scale(x, y),
            Filter::DropShadowFilter(filter) => filter.scale(x, y),
            Filter::GlowFilter(filter) => filter.scale(x, y),
            Filter::GradientBevelFilter(filter) => filter.scale(x, y),
            Filter::GradientGlowFilter(filter) => filter.scale(x, y),
            Filter::DisplacementMapFilter(filter) => filter.scale(x, y),
            _ => {}
        }
    }

    pub fn calculate_dest_rect(&self, source_rect: Rectangle<Twips>) -> Rectangle<Twips> {
        match self {
            Filter::BlurFilter(filter) => filter.calculate_dest_rect(source_rect),
            Filter::GlowFilter(filter) => filter.calculate_dest_rect(source_rect),
            Filter::DropShadowFilter(filter) => filter.calculate_dest_rect(source_rect),
            Filter::BevelFilter(filter) => filter.calculate_dest_rect(source_rect),
            Filter::DisplacementMapFilter(filter) => filter.calculate_dest_rect(source_rect),
            Filter::GradientBevelFilter(filter) | Filter::GradientGlowFilter(filter) => {
                // RuffleVita: as far as a bevel of the same size goes.
                swf::BevelFilter {
                    shadow_color: Color::BLACK,
                    highlight_color: Color::BLACK,
                    blur_x: filter.blur_x,
                    blur_y: filter.blur_y,
                    angle: filter.angle,
                    distance: filter.distance,
                    strength: filter.strength,
                    flags: swf::BevelFilterFlags::from_passes(filter.num_passes()),
                }
                .calculate_dest_rect(source_rect)
            }
            _ => source_rect,
        }
    }

    /// Checks if this filter is impotent.
    /// Impotent filters will have no effect if applied, and can safely be skipped.
    pub fn impotent(&self) -> bool {
        // TODO: There's more cases here, find them!
        match self {
            Filter::BlurFilter(filter) => filter.impotent(),
            Filter::ColorMatrixFilter(filter) => filter.impotent(),
            _ => false,
        }
    }
}

/// RuffleVita: a bevel, a gradient bevel or a gradient glow. All of them find
/// the colour of a pixel in a ramp.
#[derive(Debug, Clone)]
pub struct RampFilter {
    /// Premultiplied. For a bevel from the brightest highlight over nothing, in
    /// the middle, to the darkest shadow; for a glow from its end inwards.
    pub ramp: Box<[[u8; 4]; 256]>,
    pub is_glow: bool,
    pub blur: (f32, f32),
    pub passes: u8,
    pub strength: f32,
    /// How far the light or the shadow falls.
    pub offset: (f32, f32),
    pub area: RampArea,
    /// Don't show the object itself.
    pub knockout: bool,
}

/// Where a `RampFilter` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RampArea {
    Around,
    Inside,
    Everywhere,
}

impl RampFilter {
    pub fn new(filter: &Filter) -> Option<Self> {
        let premultiply = |c: [f32; 4]| {
            let a = c[3] / 255.0;
            [c[0] * a, c[1] * a, c[2] * a, c[3]].map(|v| (v + 0.5) as u8)
        };
        let area = |inner, on_top| match (inner, on_top) {
            (_, true) => RampArea::Everywhere,
            (true, _) => RampArea::Inside,
            _ => RampArea::Around,
        };
        let towards = |angle: swf::Fixed16, distance: swf::Fixed16| {
            let (sin, cos) = angle.to_f32().sin_cos();
            (cos * distance.to_f32(), sin * distance.to_f32())
        };
        match filter {
            Filter::BevelFilter(f) => {
                let ramp = std::array::from_fn(|i| {
                    let side = 1.0 - i as f32 / 127.5;
                    let c = if side > 0.0 { f.highlight_color } else { f.shadow_color };
                    premultiply([c.r.into(), c.g.into(), c.b.into(), f32::from(c.a) * side.abs()])
                });
                Some(Self {
                    ramp: Box::new(ramp),
                    is_glow: false,
                    blur: (f.blur_x.to_f32(), f.blur_y.to_f32()),
                    passes: f.num_passes(),
                    strength: f.strength.to_f32(),
                    offset: towards(f.angle, f.distance),
                    area: area(f.is_inner(), f.is_on_top()),
                    knockout: f.is_knockout(),
                })
            }
            Filter::GradientBevelFilter(f) | Filter::GradientGlowFilter(f) => {
                let color = |c: Color| [c.r, c.g, c.b, c.a].map(f32::from);
                let ramp = std::array::from_fn(|i| {
                    let after = f.colors.iter().position(|r| usize::from(r.ratio) >= i);
                    premultiply(match after {
                        None => f.colors.last().map_or([0.0; 4], |r| color(r.color)),
                        Some(0) => color(f.colors[0].color),
                        Some(n) => {
                            let (a, b) = (&f.colors[n - 1], &f.colors[n]);
                            let from = f32::from(a.ratio);
                            let t = (i as f32 - from) / (f32::from(b.ratio) - from).max(1.0);
                            let (a, b) = (color(a.color), color(b.color));
                            std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t.clamp(0.0, 1.0))
                        }
                    })
                });
                Some(Self {
                    ramp: Box::new(ramp),
                    is_glow: matches!(filter, Filter::GradientGlowFilter(_)),
                    blur: (f.blur_x.to_f32(), f.blur_y.to_f32()),
                    passes: f.num_passes(),
                    strength: f.strength.to_f32(),
                    offset: towards(f.angle, f.distance),
                    area: area(f.is_inner(), f.is_on_top()),
                    knockout: f.is_knockout(),
                })
            }
            _ => None,
        }
    }
}

impl From<&swf::Filter> for Filter {
    fn from(value: &swf::Filter) -> Self {
        match value {
            swf::Filter::DropShadowFilter(filter) => {
                Filter::DropShadowFilter(filter.as_ref().to_owned())
            }
            swf::Filter::BlurFilter(filter) => Filter::BlurFilter(filter.as_ref().to_owned()),
            swf::Filter::GlowFilter(filter) => Filter::GlowFilter(filter.as_ref().to_owned()),
            swf::Filter::BevelFilter(filter) => Filter::BevelFilter(filter.as_ref().to_owned()),
            swf::Filter::GradientGlowFilter(filter) => {
                Filter::GradientGlowFilter(filter.as_ref().to_owned())
            }
            swf::Filter::ConvolutionFilter(filter) => {
                Filter::ConvolutionFilter(filter.as_ref().to_owned())
            }
            swf::Filter::ColorMatrixFilter(filter) => {
                Filter::ColorMatrixFilter(filter.as_ref().to_owned())
            }
            swf::Filter::GradientBevelFilter(filter) => {
                Filter::GradientBevelFilter(filter.as_ref().to_owned())
            }
        }
    }
}

impl Default for Filter {
    fn default() -> Self {
        // A default colormatrix is a filter that essentially does nothing,
        // making it a useful default in situations that we need a dummy filter
        Filter::ColorMatrixFilter(swf::ColorMatrixFilter::default())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DisplacementMapFilterComponent {
    Alpha,
    Blue,
    Green,
    Red,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum DisplacementMapFilterMode {
    Clamp,
    Color,
    Ignore,
    #[default]
    Wrap,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplacementMapFilter {
    pub color: Color,
    pub component_x: u8,
    pub component_y: u8,
    pub map_bitmap: Option<BitmapHandle>,
    pub map_point: (i32, i32),
    pub mode: DisplacementMapFilterMode,
    pub scale_x: f32,
    pub scale_y: f32,
    pub viewscale_x: f32,
    pub viewscale_y: f32,
}

impl DisplacementMapFilter {
    pub fn scale(&mut self, x: f32, y: f32) {
        self.viewscale_x *= x;
        self.viewscale_y *= y;
    }

    pub fn calculate_dest_rect(&self, source_rect: Rectangle<Twips>) -> Rectangle<Twips> {
        source_rect
        // [NA] TODO: This *appears* to be correct, but I'm not entirely sure why Flash does this.
        // This is commented out for now because Flash actually might need us to resize the texture *after* we make it,
        // which is unsupported in our current architecture as of time of writing.

        // if filter.mode == DisplacementMapFilterMode::Color {
        //     Rectangle {
        //         x_min: source_rect.x_min - ((filter.scale_x / 2.0).floor() as i32),
        //         x_max: source_rect.x_max + (filter.scale_x.floor() as i32),
        //         y_min: source_rect.y_min - ((filter.scale_y / 2.0).floor() as i32),
        //         y_max: source_rect.y_max + (filter.scale_y.floor() as i32),
        //     }
        // } else {
        //     source_rect
        // }
    }
}
