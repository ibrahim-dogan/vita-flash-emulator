use crate::bitmap::BitmapSource;
use crate::shape_utils::{DistilledShape, DrawCommand, DrawPath, GradientType};
use indexmap::IndexSet;
use lyon::path::Path;
use lyon::tessellation::{
    self, FillTessellator, FillVertex, StrokeTessellator, StrokeVertex, StrokeVertexConstructor,
    geometry_builder::{BuffersBuilder, FillVertexConstructor, VertexBuffers},
};
use lyon::tessellation::{FillOptions, StrokeOptions};
use swf::GradientRecord;
use tracing::instrument;

pub struct ShapeTessellator {
    fill_tess: FillTessellator,
    stroke_tess: StrokeTessellator,
    mesh: Vec<Draw>,
    gradients: IndexSet<Gradient>,
    lyon_mesh: VertexBuffers<Vertex, u32>,
    mask_index_count: Option<u32>,
    is_stroke: bool,
}

/// RuffleVita (from FlashNX): the corners of a fill that is a single convex polygon of 3 or 4
/// corners, in order, as `Drawing` records one (a move, then lines, the last
/// one possibly back to the start, which closing the fill adds), with any
/// moves before or after. `None` for anything else: a curve, a second
/// sub-path, a corner repeated, no area, a concave or crossed quadrilateral.
/// Such a polygon covers the same pixels under either winding rule, so its
/// triangles are what Lyon would make of it.
fn convex_polygon_of(commands: &[DrawCommand]) -> Option<([swf::Point<swf::Twips>; 5], usize)> {
    let mut corners = [swf::Point::ZERO; 5];
    let mut n = 0;
    let mut ended = false;
    for command in commands {
        match command {
            DrawCommand::MoveTo(p) if n <= 1 => {
                corners[0] = *p;
                n = 1;
            }
            DrawCommand::MoveTo(_) => ended = true,
            DrawCommand::LineTo(p) if !ended && n >= 1 && n < 5 => {
                corners[n] = *p;
                n += 1;
            }
            _ => return None,
        }
    }
    if n >= 2 && corners[n - 1] == corners[0] {
        n -= 1;
    }
    if n != 3 && n != 4 {
        return None;
    }
    let cross = |o: swf::Point<swf::Twips>, a: swf::Point<swf::Twips>, b: swf::Point<swf::Twips>| {
        let (ax, ay) = (a.x.get() as i64 - o.x.get() as i64, a.y.get() as i64 - o.y.get() as i64);
        let (bx, by) = (b.x.get() as i64 - o.x.get() as i64, b.y.get() as i64 - o.y.get() as i64);
        ax * by - ay * bx
    };
    let mut sign = 0;
    for i in 0..n {
        let turn = cross(corners[i], corners[(i + 1) % n], corners[(i + 2) % n]).signum();
        if turn == 0 || (sign != 0 && turn != sign) {
            return None;
        }
        sign = turn;
    }
    Some((corners, n))
}

/// RuffleVita: the corners of a fill that is one polygon of a few straight lines.
fn small_polygon_of(commands: &[DrawCommand]) -> Option<Vec<swf::Point<swf::Twips>>> {
    const MAX_CORNERS: usize = 64;
    let [DrawCommand::MoveTo(first), lines @ ..] = commands else {
        return None;
    };
    if !(3..=MAX_CORNERS).contains(&lines.len()) {
        return None;
    }
    let mut corners = vec![*first];
    for command in lines {
        let DrawCommand::LineTo(p) = command else {
            return None;
        };
        if corners.last() != Some(p) {
            corners.push(*p);
        }
    }
    if corners.last() == corners.first() {
        corners.pop();
    }
    (corners.len() > 4).then_some(corners)
}

/// Twice the area of a triangle, negative if it turns the other way.
fn turn(a: swf::Point<swf::Twips>, b: swf::Point<swf::Twips>, c: swf::Point<swf::Twips>) -> i64 {
    let d = |a: swf::Twips, b: swf::Twips| i64::from(a.get()) - i64::from(b.get());
    d(b.x, a.x) * d(c.y, a.y) - d(c.x, a.x) * d(b.y, a.y)
}

/// RuffleVita: cuts a polygon into triangles, corner by corner. `None` if its
/// lines cross or touch.
fn cut_polygon(corners: &[swf::Point<swf::Twips>]) -> Option<Vec<[u32; 3]>> {
    let n = corners.len();
    let at = |i: usize| corners[i % n];
    for i in 0..n {
        for j in i + 2..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let (a, b, c, d) = (at(i), at(i + 1), at(j), at(j + 1));
            if turn(a, b, c).signum() * turn(a, b, d).signum() <= 0
                && turn(c, d, a).signum() * turn(c, d, b).signum() <= 0
            {
                return None;
            }
        }
    }
    let area: i64 = (1..n - 1).map(|i| turn(at(0), at(i), at(i + 1))).sum();
    let side = area.signum();
    let mut left: Vec<usize> = (0..n).collect();
    let mut triangles = vec![];
    while left.len() > 2 {
        let m = left.len();
        let ear = (0..m).find(|&i| {
            let [a, b, c] = [left[(i + m - 1) % m], left[i], left[(i + 1) % m]];
            let (pa, pb, pc) = (corners[a], corners[b], corners[c]);
            let size = turn(pa, pb, pc) * side;
            size == 0
                || (size > 0
                    && left.iter().filter(|&&p| p != a && p != b && p != c).all(|&p| {
                        let p = corners[p];
                        turn(pa, pb, p) * side < 0 || turn(pb, pc, p) * side < 0 || turn(pc, pa, p) * side < 0
                    }))
        })?;
        let [a, b, c] = [left[(ear + m - 1) % m], left[ear], left[(ear + 1) % m]];
        if turn(corners[a], corners[b], corners[c]) != 0 {
            triangles.push([a as u32, b as u32, c as u32]);
        }
        left.remove(ear);
    }
    Some(triangles)
}

impl ShapeTessellator {
    pub fn new() -> Self {
        Self {
            fill_tess: FillTessellator::new(),
            stroke_tess: StrokeTessellator::new(),
            mesh: Vec::new(),
            gradients: IndexSet::new(),
            lyon_mesh: VertexBuffers::new(),
            mask_index_count: None,
            is_stroke: false,
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn tessellate_shape(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
    ) -> Mesh {
        self.mesh = Vec::new();
        self.gradients = IndexSet::new();
        self.lyon_mesh = VertexBuffers::new();

        let mut translucent: Option<(&swf::LineStyle, (usize, usize), swf::Color)> = None;
        for path in shape.paths {
            // RuffleVita: the end of a run of strokes in one translucent style?
            if let Some((style, first, color)) = translucent
                && !matches!(&path, DrawPath::Stroke { style: s, .. } if *s == style)
            {
                self.unite_triangles(first, color);
                translucent = None;
            }
            // RuffleVita (from FlashNX): the triangles of `drawTriangles` go to
            // the GPU as they are, not through Lyon.
            if let DrawPath::Triangles {
                style,
                vertices,
                indices,
                texture_coords,
            } = path
            {
                self.push_triangles(style, vertices, indices, texture_coords, bitmap_source);
                continue;
            }
            // RuffleVita (from FlashNX): a fill that is one convex polygon of 3
            // or 4 corners (rectangles, a 3D engine's `lineTo` triangles) is
            // cut into triangles here, not by Lyon.
            if let DrawPath::Fill { style, commands, .. } = &path
                && let Some((corners, n)) = convex_polygon_of(commands)
            {
                let Some((draw, color, needs_flush)) =
                    self.draw_type_for_style(style, bitmap_source, false)
                else {
                    continue;
                };
                if needs_flush || self.is_stroke {
                    self.flush_draw(DrawType::Color);
                }
                self.is_stroke = false;
                let base = self.lyon_mesh.vertices.len() as u32;
                self.lyon_mesh
                    .vertices
                    .extend(corners[..n].iter().map(|p| Vertex {
                        x: p.x.to_pixels() as f32,
                        y: p.y.to_pixels() as f32,
                        color,
                    }));
                self.lyon_mesh.indices.extend([base, base + 1, base + 2]);
                if n == 4 {
                    self.lyon_mesh.indices.extend([base, base + 2, base + 3]);
                }
                if needs_flush {
                    self.flush_draw(draw);
                }
                continue;
            }
            let (fill_style, lyon_path, next_is_stroke) = match &path {
                DrawPath::Fill {
                    style,
                    commands,
                    winding_rule: _,
                } => (*style, ruffle_path_to_lyon_path(commands, true), false),
                DrawPath::Stroke {
                    style,
                    commands,
                    is_closed,
                } => (
                    style.fill_style(),
                    ruffle_path_to_lyon_path(commands, *is_closed),
                    true,
                ),
                DrawPath::Triangles { .. } => unreachable!(),
            };

            let Some((draw, color, needs_flush)) =
                self.draw_type_for_style(fill_style, bitmap_source, false)
            else {
                // Missing bitmap -- incorrect character ID in SWF?
                continue;
            };

            if needs_flush || (self.is_stroke && !next_is_stroke) {
                // We flush separate draw calls in these cases:
                // * Non-solid color fills which require their own shader.
                // * Strokes followed by fills, because strokes need to be omitted
                //   when using this shape as a mask.
                self.flush_draw(DrawType::Color);
            } else if !self.is_stroke && next_is_stroke {
                // Bake solid color fills followed by strokes into a single draw call, and adjust
                // the index count to omit the strokes when rendering this shape as a mask.
                assert!(self.mask_index_count.is_none());
                self.mask_index_count = Some(self.lyon_mesh.indices.len() as u32);
            }
            self.is_stroke = next_is_stroke;
            if let DrawPath::Stroke { style, .. } = &path
                && translucent.is_none()
                && !needs_flush
                && (1..255).contains(&color.a)
            {
                let first = (self.lyon_mesh.vertices.len(), self.lyon_mesh.indices.len());
                translucent = Some((*style, first, color));
            }

            let first = (self.lyon_mesh.vertices.len(), self.lyon_mesh.indices.len());
            let polygon = match &path {
                DrawPath::Fill { commands, .. } => small_polygon_of(commands),
                _ => None,
            };
            let mut buffers_builder =
                BuffersBuilder::new(&mut self.lyon_mesh, RuffleVertexCtor { color });
            let result = match path {
                DrawPath::Fill { winding_rule, .. } => self.fill_tess.tessellate_path(
                    &lyon_path,
                    &FillOptions::default().with_fill_rule(winding_rule.into()),
                    &mut buffers_builder,
                ),
                DrawPath::Stroke { style, .. } => {
                    // TODO(Herschel): 0 width indicates "hairline".
                    let width = (style.width().to_pixels() as f32).max(1.0);
                    let mut stroke_options = StrokeOptions::default()
                        .with_line_width(width)
                        .with_start_cap(match style.start_cap() {
                            swf::LineCapStyle::None => tessellation::LineCap::Butt,
                            swf::LineCapStyle::Round => tessellation::LineCap::Round,
                            swf::LineCapStyle::Square => tessellation::LineCap::Square,
                        })
                        .with_end_cap(match style.end_cap() {
                            swf::LineCapStyle::None => tessellation::LineCap::Butt,
                            swf::LineCapStyle::Round => tessellation::LineCap::Round,
                            swf::LineCapStyle::Square => tessellation::LineCap::Square,
                        });

                    let line_join = match style.join_style() {
                        swf::LineJoinStyle::Round => tessellation::LineJoin::Round,
                        swf::LineJoinStyle::Bevel => tessellation::LineJoin::Bevel,
                        swf::LineJoinStyle::Miter(limit) => {
                            // Avoid lyon assert with small miter limits.
                            let limit = limit.to_f32();
                            if limit >= StrokeOptions::MINIMUM_MITER_LIMIT {
                                stroke_options = stroke_options.with_miter_limit(limit);
                                tessellation::LineJoin::MiterClip
                            } else {
                                tessellation::LineJoin::Bevel
                            }
                        }
                    };
                    stroke_options = stroke_options.with_line_join(line_join);
                    self.stroke_tess.tessellate_path(
                        &lyon_path,
                        &stroke_options,
                        &mut buffers_builder,
                    )
                }
                DrawPath::Triangles { .. } => unreachable!(),
            };
            match result {
                Ok(_) => {
                    if let Some(corners) = polygon {
                        self.correct_polygon(first, &corners, color);
                    }
                    if needs_flush {
                        // Non-solid color fills are isolated draw calls; flush immediately.
                        self.flush_draw(draw);
                    }
                }
                Err(e) => {
                    // This may simply be a degenerate path.
                    tracing::error!("Tessellation failure: {:?}", e);
                }
            }
        }

        if let Some((_, first, color)) = translucent {
            self.unite_triangles(first, color);
        }

        // Flush the final pending draw.
        self.flush_draw(DrawType::Color);

        self.lyon_mesh = VertexBuffers::new();
        Mesh {
            draws: std::mem::take(&mut self.mesh),
            gradients: std::mem::take(&mut self.gradients).into_iter().collect(),
        }
    }

    /// RuffleVita: Lyon cuts a few simple polygons into triangles that overlap
    /// and reach outside (some in Super Smash Flash 2 and Samurai Jack). They
    /// have another area than the polygon then.
    fn correct_polygon(&mut self, first: (usize, usize), corners: &[swf::Point<swf::Twips>], color: swf::Color) {
        let twice: i64 = (1..corners.len() - 1).map(|i| turn(corners[0], corners[i], corners[i + 1])).sum();
        let want = twice.abs() as f32 / 800.0;
        let mut covered = 0.0;
        for t in self.lyon_mesh.indices[first.1..].chunks_exact(3) {
            let [a, b, c] = [t[0], t[1], t[2]].map(|i| &self.lyon_mesh.vertices[i as usize]);
            covered += ((b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y)).abs() / 2.0;
        }
        if (covered - want).abs() <= want * 0.01 + 0.5 {
            return;
        }
        // (If its lines cross, it's right that the area differs.)
        let Some(triangles) = cut_polygon(corners) else {
            return;
        };
        self.lyon_mesh.vertices.truncate(first.0);
        self.lyon_mesh.indices.truncate(first.1);
        self.lyon_mesh.vertices.extend(corners.iter().map(|p| Vertex {
            x: p.x.to_pixels() as f32,
            y: p.y.to_pixels() as f32,
            color,
        }));
        self.lyon_mesh
            .indices
            .extend(triangles.iter().flatten().map(|i| i + first.0 as u32));
    }

    /// RuffleVita: replaces the triangles from `first` on by ones that cover the
    /// same area once. Those of a stroke overlap where it turns or crosses
    /// itself, which shows if it is translucent, and Flash paints it once.
    fn unite_triangles(&mut self, first: (usize, usize), color: swf::Color) {
        /// Larger strokes stay as they are, as this takes time.
        const MAX_TRIANGLES: usize = 3000;
        let (first_vertex, first_index) = first;
        let count = (self.lyon_mesh.indices.len() - first_index) / 3;
        if !(3..=MAX_TRIANGLES).contains(&count) {
            return;
        }
        let corner = |i: u32| {
            let v = &self.lyon_mesh.vertices[i as usize];
            lyon::math::point(v.x, v.y)
        };
        let mut path = Path::builder();
        for t in self.lyon_mesh.indices[first_index..].chunks_exact(3) {
            let (a, mut b, mut c) = (corner(t[0]), corner(t[1]), corner(t[2]));
            let area = (b - a).cross(c - a);
            if area == 0.0 {
                continue;
            }
            if area < 0.0 {
                std::mem::swap(&mut b, &mut c);
            }
            path.begin(a);
            path.line_to(b);
            path.line_to(c);
            path.end(true);
        }
        let mut united: VertexBuffers<Vertex, u32> = VertexBuffers::new();
        let result = self.fill_tess.tessellate_path(
            &path.build(),
            &FillOptions::non_zero(),
            &mut BuffersBuilder::new(&mut united, RuffleVertexCtor { color }),
        );
        if result.is_err() || united.indices.is_empty() {
            return;
        }
        self.lyon_mesh.vertices.truncate(first_vertex);
        self.lyon_mesh.indices.truncate(first_index);
        self.lyon_mesh.vertices.extend(united.vertices);
        self.lyon_mesh
            .indices
            .extend(united.indices.iter().map(|i| i + first_vertex as u32));
    }

    fn flush_draw(&mut self, draw: DrawType) {
        self.flush_draw_with(draw, None);
    }

    fn flush_draw_with(&mut self, draw: DrawType, texture_coords: Option<Vec<[f32; 3]>>) {
        if self.lyon_mesh.vertices.is_empty() || self.lyon_mesh.indices.len() < 3 {
            // Ignore degenerate fills
            self.lyon_mesh = VertexBuffers::new();
            self.mask_index_count = None;
            return;
        }
        let draw_mesh = std::mem::replace(&mut self.lyon_mesh, VertexBuffers::new());
        self.mesh.push(Draw {
            draw_type: draw,
            mask_index_count: self
                .mask_index_count
                .unwrap_or(draw_mesh.indices.len() as u32),
            vertices: draw_mesh.vertices,
            indices: draw_mesh.indices,
            texture_coords,
        });
        self.mask_index_count = None;
    }

    /// RuffleVita (after ruffle#24254, via FlashNX): the triangles of `drawTriangles`,
    /// a fill like any other but handed over as they are. Solid ones join the
    /// pending solid draw; a bitmap fill with uvtData becomes a draw of its
    /// own carrying those coordinates (`Draw::texture_coords`), its matrix
    /// unused. uvtData with any other fill never gets here (`Drawing` draws
    /// nothing then, as Flash does).
    fn push_triangles(
        &mut self,
        style: &swf::FillStyle,
        vertices: &[swf::Point<swf::Twips>],
        indices: &[u32],
        texture_coords: Option<&[[f32; 3]]>,
        bitmap_source: &dyn BitmapSource,
    ) {
        let texture_coords = texture_coords.filter(|coords| {
            matches!(style, swf::FillStyle::Bitmap { .. }) && coords.len() == vertices.len()
        });
        let Some((draw, color, needs_flush)) =
            self.draw_type_for_style(style, bitmap_source, texture_coords.is_some())
        else {
            return;
        };
        if needs_flush || self.is_stroke {
            self.flush_draw(DrawType::Color);
        }
        self.is_stroke = false;

        let base = self.lyon_mesh.vertices.len() as u32;
        self.lyon_mesh
            .vertices
            .extend(vertices.iter().map(|p| Vertex {
                x: p.x.to_pixels() as f32,
                y: p.y.to_pixels() as f32,
                color,
            }));
        self.lyon_mesh
            .indices
            .extend(indices.iter().map(|i| base + i));
        if needs_flush {
            self.flush_draw_with(draw, texture_coords.map(<[_]>::to_vec));
        }
    }

    /// What a fill of `fill_style` draws with: the draw type, the vertex
    /// colour, and whether it needs a draw of its own. `None` for a bitmap
    /// that is missing. `use_texture_coords`: a bitmap mapped by uvtData, its
    /// matrix the identity (ruffle#24254).
    fn draw_type_for_style(
        &mut self,
        fill_style: &swf::FillStyle,
        bitmap_source: &dyn BitmapSource,
        use_texture_coords: bool,
    ) -> Option<(DrawType, swf::Color, bool)> {
        Some(match fill_style {
            swf::FillStyle::Color(color) => (DrawType::Color, *color, false),
            swf::FillStyle::LinearGradient(gradient) => {
                let uniform =
                    swf_gradient_to_uniforms(GradientType::Linear, gradient, swf::Fixed8::ZERO);
                let (gradient_index, _) = self.gradients.insert_full(uniform);

                (
                    DrawType::Gradient {
                        matrix: swf_to_gl_matrix(gradient.matrix.into()),
                        gradient: gradient_index,
                    },
                    swf::Color::WHITE,
                    true,
                )
            }
            swf::FillStyle::RadialGradient(gradient) => {
                let uniform =
                    swf_gradient_to_uniforms(GradientType::Radial, gradient, swf::Fixed8::ZERO);
                let (gradient_index, _) = self.gradients.insert_full(uniform);
                (
                    DrawType::Gradient {
                        matrix: swf_to_gl_matrix(gradient.matrix.into()),
                        gradient: gradient_index,
                    },
                    swf::Color::WHITE,
                    true,
                )
            }
            swf::FillStyle::FocalGradient {
                gradient,
                focal_point,
            } => {
                let uniform = swf_gradient_to_uniforms(GradientType::Focal, gradient, *focal_point);
                let (gradient_index, _) = self.gradients.insert_full(uniform);
                (
                    DrawType::Gradient {
                        matrix: swf_to_gl_matrix(gradient.matrix.into()),
                        gradient: gradient_index,
                    },
                    swf::Color::WHITE,
                    true,
                )
            }
            swf::FillStyle::Bitmap {
                id,
                matrix,
                is_smoothed,
                is_repeating,
            } => {
                let bitmap = bitmap_source.bitmap_size(*id)?;
                let matrix = if use_texture_coords {
                    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
                } else {
                    swf_bitmap_to_gl_matrix((*matrix).into(), bitmap.width.into(), bitmap.height.into())
                };
                (
                    DrawType::Bitmap(Bitmap {
                        matrix,
                        bitmap_id: *id,
                        is_smoothed: *is_smoothed,
                        is_repeating: *is_repeating,
                    }),
                    swf::Color::WHITE,
                    true,
                )
            }
        })
    }
}

impl Default for ShapeTessellator {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Mesh {
    pub draws: Vec<Draw>,
    pub gradients: Vec<Gradient>,
}

pub struct Draw {
    pub draw_type: DrawType,
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub mask_index_count: u32,
    /// RuffleVita (after ruffle#24254, via FlashNX): for a bitmap fill mapped by the
    /// uvtData of `drawTriangles`, the texture coordinates of each vertex as
    /// `(u * t, v * t, t)`; the backend divides by t per pixel (perspective).
    /// `None`: the bitmap's matrix maps it, as always.
    pub texture_coords: Option<Vec<[f32; 3]>>,
}

pub enum DrawType {
    Color,
    Gradient {
        matrix: [[f32; 3]; 3],
        gradient: usize,
    },
    Bitmap(Bitmap),
}

impl DrawType {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Color => "Color",
            Self::Gradient { .. } => "Gradient",
            Self::Bitmap { .. } => "Bitmap",
        }
    }
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct Gradient {
    pub gradient_type: GradientType,
    pub repeat_mode: swf::GradientSpread,
    pub focal_point: swf::Fixed8,
    pub interpolation: swf::GradientInterpolation,
    pub records: Vec<GradientRecord>,
}

#[derive(Clone, Debug)]
pub struct Vertex {
    pub x: f32,
    pub y: f32,
    pub color: swf::Color,
}

#[derive(Clone, Debug)]
pub struct Bitmap {
    pub matrix: [[f32; 3]; 3],
    pub bitmap_id: u16,
    pub is_smoothed: bool,
    pub is_repeating: bool,
}

#[expect(clippy::many_single_char_names)]
fn swf_to_gl_matrix(m: crate::matrix::Matrix) -> [[f32; 3]; 3] {
    let tx = m.tx.get() as f32;
    let ty = m.ty.get() as f32;
    let det = m.a * m.d - m.c * m.b;
    let mut a = m.d / det;
    let mut b = -m.c / det;
    let mut c = -(tx * m.d - m.c * ty) / det;
    let mut d = -m.b / det;
    let mut e = m.a / det;
    let mut f = (tx * m.b - m.a * ty) / det;

    a *= 20.0 / 32768.0;
    b *= 20.0 / 32768.0;
    d *= 20.0 / 32768.0;
    e *= 20.0 / 32768.0;

    c /= 32768.0;
    f /= 32768.0;
    c += 0.5;
    f += 0.5;
    [[a, d, 0.0], [b, e, 0.0], [c, f, 1.0]]
}

#[expect(clippy::many_single_char_names)]
fn swf_bitmap_to_gl_matrix(
    m: crate::matrix::Matrix,
    bitmap_width: u32,
    bitmap_height: u32,
) -> [[f32; 3]; 3] {
    let bitmap_width = bitmap_width as f32;
    let bitmap_height = bitmap_height as f32;

    let tx = m.tx.get() as f32;
    let ty = m.ty.get() as f32;
    let det = m.a * m.d - m.c * m.b;
    let mut a = m.d / det;
    let mut b = -m.c / det;
    let mut c = -(tx * m.d - m.c * ty) / det;
    let mut d = -m.b / det;
    let mut e = m.a / det;
    let mut f = (tx * m.b - m.a * ty) / det;

    a *= 20.0 / bitmap_width;
    b *= 20.0 / bitmap_width;
    d *= 20.0 / bitmap_height;
    e *= 20.0 / bitmap_height;

    c /= bitmap_width;
    f /= bitmap_height;

    [[a, d, 0.0], [b, e, 0.0], [c, f, 1.0]]
}

fn ruffle_path_to_lyon_path(commands: &[DrawCommand], is_closed: bool) -> Path {
    fn point(point: swf::Point<swf::Twips>) -> lyon::math::Point {
        lyon::math::Point::new(point.x.to_pixels() as f32, point.y.to_pixels() as f32)
    }

    let mut builder = Path::builder();
    let mut cursor = Some(swf::Point::ZERO);
    for command in commands {
        match command {
            DrawCommand::MoveTo(move_to) => {
                if cursor.is_none() {
                    builder.end(false);
                }
                cursor = Some(*move_to);
            }
            DrawCommand::LineTo(line_to) => {
                if let Some(cursor) = cursor.take() {
                    builder.begin(point(cursor));
                }
                builder.line_to(point(*line_to));
            }
            DrawCommand::QuadraticCurveTo { control, anchor } => {
                if let Some(cursor) = cursor.take() {
                    builder.begin(point(cursor));
                }
                builder.quadratic_bezier_to(point(*control), point(*anchor));
            }
            DrawCommand::CubicCurveTo {
                control_a,
                control_b,
                anchor,
            } => {
                if let Some(cursor) = cursor.take() {
                    builder.begin(point(cursor));
                }
                builder.cubic_bezier_to(point(*control_a), point(*control_b), point(*anchor));
            }
        }
    }

    if cursor.is_none() {
        if is_closed {
            builder.close();
        } else {
            builder.end(false);
        }
    }

    builder.build()
}

/// Converts a gradient to the uniforms used by the shader.
fn swf_gradient_to_uniforms(
    gradient_type: GradientType,
    gradient: &swf::Gradient,
    focal_point: swf::Fixed8,
) -> Gradient {
    Gradient {
        records: gradient.records.clone(),
        gradient_type,
        repeat_mode: gradient.spread,
        focal_point,
        interpolation: gradient.interpolation,
    }
}

struct RuffleVertexCtor {
    color: swf::Color,
}

impl FillVertexConstructor<Vertex> for RuffleVertexCtor {
    fn new_vertex(&mut self, vertex: FillVertex) -> Vertex {
        Vertex {
            x: vertex.position().x,
            y: vertex.position().y,
            color: self.color,
        }
    }
}

impl StrokeVertexConstructor<Vertex> for RuffleVertexCtor {
    fn new_vertex(&mut self, vertex: StrokeVertex) -> Vertex {
        Vertex {
            x: vertex.position().x,
            y: vertex.position().y,
            color: self.color,
        }
    }
}

/// RuffleVita (from FlashNX): the triangles of `drawTriangles` and the fills of one convex
/// polygon, handed over without Lyon.
#[cfg(test)]
mod triangle_tests {
    use super::{Bitmap, DrawType, ShapeTessellator, convex_polygon_of};
    use crate::backend::RenderBackend;
    use crate::bitmap::{BitmapHandle, BitmapSize, BitmapSource};
    use crate::shape_utils::{DistilledShape, DrawCommand, DrawPath, FillRule};
    use swf::{Color, FillStyle, Matrix, Point, Rectangle, Twips};

    struct OneBitmap;

    impl BitmapSource for OneBitmap {
        fn bitmap_size(&self, id: u16) -> Option<BitmapSize> {
            (id == 7).then_some(BitmapSize {
                width: 64,
                height: 32,
            })
        }

        fn bitmap_handle(&self, _id: u16, _renderer: &mut dyn RenderBackend) -> Option<BitmapHandle> {
            None
        }
    }

    fn px(x: f64, y: f64) -> Point<Twips> {
        Point::from_pixels(x, y)
    }

    fn path(points: &[(f64, f64)]) -> Vec<DrawCommand> {
        let mut out = vec![DrawCommand::MoveTo(px(points[0].0, points[0].1))];
        out.extend(points[1..].iter().map(|&(x, y)| DrawCommand::LineTo(px(x, y))));
        out
    }

    fn shape<'a>(paths: Vec<DrawPath<'a>>) -> DistilledShape<'a> {
        DistilledShape {
            paths,
            shape_bounds: Rectangle::<Twips>::default(),
            edge_bounds: Rectangle::<Twips>::default(),
            id: 0,
        }
    }

    #[test]
    fn convex_polygons_are_found() {
        // A triangle closed back to its start, with the fill's own first move.
        let mut triangle = vec![DrawCommand::MoveTo(px(5.0, 5.0))];
        triangle.extend(path(&[(0.0, 0.0), (10.0, 0.0), (0.0, 10.0), (0.0, 0.0)]));
        assert_eq!(convex_polygon_of(&triangle).map(|(_, n)| n), Some(3));
        // Not closed: the fill closes it.
        assert_eq!(
            convex_polygon_of(&path(&[(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)])).map(|(_, n)| n),
            Some(3)
        );
        // Either way round.
        assert_eq!(
            convex_polygon_of(&path(&[(0.0, 0.0), (0.0, 10.0), (10.0, 0.0)])).map(|(_, n)| n),
            Some(3)
        );
        // A convex quadrilateral, then a move left at the end.
        let mut quad = path(&[(0.0, 0.0), (10.0, 0.0), (12.0, 10.0), (0.0, 8.0), (0.0, 0.0)]);
        quad.push(DrawCommand::MoveTo(px(40.0, 40.0)));
        assert_eq!(convex_polygon_of(&quad).map(|(_, n)| n), Some(4));
    }

    #[test]
    fn other_fills_are_left_to_lyon() {
        // Concave.
        assert!(convex_polygon_of(&path(&[(0.0, 0.0), (10.0, 0.0), (2.0, 2.0), (0.0, 10.0)])).is_none());
        // Crossed (a bow tie).
        assert!(convex_polygon_of(&path(&[(0.0, 0.0), (10.0, 10.0), (10.0, 0.0), (0.0, 10.0)])).is_none());
        // No area.
        assert!(convex_polygon_of(&path(&[(0.0, 0.0), (5.0, 5.0), (10.0, 10.0)])).is_none());
        // A corner repeated.
        assert!(convex_polygon_of(&path(&[(0.0, 0.0), (10.0, 0.0), (10.0, 0.0), (0.0, 10.0)])).is_none());
        // Five corners.
        assert!(
            convex_polygon_of(&path(&[(0.0, 0.0), (10.0, 0.0), (12.0, 5.0), (10.0, 10.0), (0.0, 10.0)]))
                .is_none()
        );
        // Two sub-paths.
        let mut two = path(&[(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)]);
        two.extend(path(&[(20.0, 0.0), (30.0, 0.0), (20.0, 10.0)]));
        assert!(convex_polygon_of(&two).is_none());
        // A curve.
        let curve = vec![
            DrawCommand::MoveTo(px(0.0, 0.0)),
            DrawCommand::LineTo(px(10.0, 0.0)),
            DrawCommand::QuadraticCurveTo {
                control: px(10.0, 10.0),
                anchor: px(0.0, 10.0),
            },
        ];
        assert!(convex_polygon_of(&curve).is_none());
        // Only a move.
        assert!(convex_polygon_of(&[DrawCommand::MoveTo(px(1.0, 1.0))]).is_none());
    }

    #[test]
    fn a_convex_fill_becomes_a_fan_of_its_corners() {
        let red = FillStyle::Color(Color::RED);
        let commands = path(&[(0.0, 0.0), (10.0, 0.0), (12.0, 10.0), (0.0, 8.0), (0.0, 0.0)]);
        let mesh = ShapeTessellator::new().tessellate_shape(
            shape(vec![DrawPath::Fill {
                style: &red,
                commands,
                winding_rule: FillRule::EvenOdd,
            }]),
            &OneBitmap,
        );
        let [draw] = mesh.draws.as_slice() else {
            panic!("one draw expected");
        };
        assert!(matches!(draw.draw_type, DrawType::Color));
        assert_eq!(draw.vertices.len(), 4);
        assert_eq!(draw.indices, [0, 1, 2, 0, 2, 3]);
        assert!(draw.texture_coords.is_none());
    }

    #[test]
    fn bitmap_triangles_keep_their_texture_coordinates() {
        let style = FillStyle::Bitmap {
            id: 7,
            matrix: Matrix::IDENTITY,
            is_smoothed: true,
            is_repeating: false,
        };
        let coords = vec![[0.0, 0.0, 1.0], [0.5, 0.0, 0.5], [0.0, 0.25, 0.25]];
        let mesh = ShapeTessellator::new().tessellate_shape(
            shape(vec![DrawPath::Triangles {
                style: &style,
                vertices: &[px(0.0, 0.0), px(20.0, 0.0), px(0.0, 20.0)],
                indices: &[0, 1, 2],
                texture_coords: Some(&coords),
            }]),
            &OneBitmap,
        );
        let [draw] = mesh.draws.as_slice() else {
            panic!("one draw expected");
        };
        assert_eq!(draw.indices, [0, 1, 2]);
        assert_eq!(draw.mask_index_count, 3);
        assert_eq!(draw.texture_coords.as_deref(), Some(coords.as_slice()));
        match &draw.draw_type {
            DrawType::Bitmap(Bitmap { matrix, bitmap_id, .. }) => {
                assert_eq!(*matrix, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
                assert_eq!(*bitmap_id, 7);
            }
            _ => panic!("a bitmap draw expected"),
        }
    }

    #[test]
    fn solid_triangles_join_the_solid_fills_around_them() {
        let red = FillStyle::Color(Color::RED);
        let mesh = ShapeTessellator::new().tessellate_shape(
            shape(vec![
                DrawPath::Fill {
                    style: &red,
                    commands: path(&[(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)]),
                    winding_rule: FillRule::NonZero,
                },
                DrawPath::Triangles {
                    style: &red,
                    vertices: &[px(0.0, 0.0), px(10.0, 0.0), px(0.0, 10.0), px(10.0, 10.0)],
                    indices: &[0, 1, 2, 1, 3, 2],
                    texture_coords: None,
                },
            ]),
            &OneBitmap,
        );
        let [draw] = mesh.draws.as_slice() else {
            panic!("one draw expected");
        };
        assert_eq!(draw.vertices.len(), 3 + 4);
        assert_eq!(draw.indices, [0, 1, 2, 3, 4, 5, 4, 6, 5]);
        assert!(draw.vertices.iter().all(|v| v.color == Color::RED));
    }
}
