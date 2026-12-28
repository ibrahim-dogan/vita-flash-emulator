use crate::context::RenderContext;
use ruffle_render::backend::{RenderBackend, ShapeHandle};
use ruffle_render::bitmap::{BitmapHandle, BitmapInfo, BitmapSize, BitmapSource};
use ruffle_render::commands::CommandHandler;
use ruffle_render::shape_utils::{
    cubic_curve_bounds, quadratic_curve_bounds, DistilledShape, DrawCommand, DrawPath, FillRule,
};
use std::cell::OnceCell;
use swf::{FillStyle, LineStyle, Point, Rectangle, Twips};

#[derive(Clone, Debug)]
pub struct Drawing {
    render_handle: OnceCell<ShapeHandle>,
    shape_bounds: Rectangle<Twips>,
    edge_bounds: Rectangle<Twips>,
    paths: Vec<DrawingPath>,
    bitmaps: Vec<BitmapInfo>,
    current_fill: Option<DrawingFill>,
    current_line: Option<DrawingLine>,
    pending_lines: Vec<DrawingLine>,
    cursor: Point<Twips>,
    fill_start: Point<Twips>,
    default_winding_rule: FillRule,
    /// Cached for fast emptiness check.
    is_empty: bool,
}

impl Default for Drawing {
    fn default() -> Self {
        Self::new()
    }
}

impl Drawing {
    pub fn new() -> Self {
        Self {
            render_handle: OnceCell::new(),
            shape_bounds: Default::default(),
            edge_bounds: Default::default(),
            paths: Vec::new(),
            bitmaps: Vec::new(),
            current_fill: None,
            current_line: None,
            pending_lines: Vec::new(),
            cursor: Point::ZERO,
            fill_start: Point::ZERO,
            default_winding_rule: FillRule::EvenOdd,
            is_empty: true,
        }
    }

    pub fn from_swf_shape(shape: &swf::Shape) -> Self {
        let mut this = Self {
            render_handle: OnceCell::new(),
            shape_bounds: shape.shape_bounds,
            edge_bounds: shape.edge_bounds,
            paths: Vec::new(),
            bitmaps: Vec::new(),
            current_fill: None,
            current_line: None,
            pending_lines: Vec::new(),
            cursor: Point::ZERO,
            fill_start: Point::ZERO,
            default_winding_rule: if shape.flags.contains(swf::ShapeFlag::NON_ZERO_WINDING_RULE) {
                FillRule::NonZero
            } else {
                FillRule::EvenOdd
            },
            is_empty: true,
        };

        let shape: DistilledShape = shape.into();
        for path in shape.paths {
            match path {
                DrawPath::Stroke {
                    style,
                    is_closed: _,
                    commands,
                } => {
                    this.set_line_style(Some(style.clone()));

                    for command in commands {
                        this.draw_command(command);
                    }

                    this.set_line_style(None);
                }
                DrawPath::Fill {
                    style,
                    commands,
                    winding_rule,
                } => {
                    this.new_fill(Some(style.clone()), Some(winding_rule));

                    for command in commands {
                        this.draw_command(command);
                    }

                    this.set_fill_style(None);
                }
                // Only `Graphics.drawTriangles` makes these.
                DrawPath::Triangles { .. } => {}
            }
        }

        this
    }

    fn mark_dirty(&mut self) {
        self.is_empty = false;
        self.render_handle.take();
    }

    /// Set fill style and reset fill rule to default.
    pub fn set_fill_style(&mut self, style: Option<FillStyle>) {
        self.new_fill(style, Some(self.default_winding_rule));
    }

    /// Set fill rule and keep the same fill style.
    pub fn set_fill_rule(&mut self, rule: Option<FillRule>) {
        let style = self.current_fill.as_ref().map(|fill| fill.style.clone());
        self.new_fill(style, rule);
    }

    /// Set fill style and rule.
    pub fn new_fill(&mut self, style: Option<FillStyle>, rule: Option<FillRule>) {
        self.close_path();
        if let Some(existing) = self.current_fill.take() {
            self.paths.push(DrawingPath::Fill(existing));
        }
        self.paths
            .extend(self.pending_lines.drain(..).map(DrawingPath::Line));
        if let Some(mut existing) = self.current_line.take() {
            existing.is_closed = self.cursor == self.fill_start;
            let style = existing.style.clone();
            self.paths.push(DrawingPath::Line(existing));
            self.current_line = Some(DrawingLine {
                style,
                commands: vec![DrawCommand::MoveTo(self.cursor)],
                is_closed: false,
            });
        }
        if let Some(style) = style {
            self.current_fill = Some(DrawingFill {
                style,
                rule: rule.unwrap_or(self.default_winding_rule),
                commands: vec![DrawCommand::MoveTo(self.cursor)],
            });
        }
        self.fill_start = self.cursor;
        self.mark_dirty();
    }

    pub fn clear(&mut self) {
        self.current_fill = None;
        self.current_line = None;
        self.pending_lines.clear();
        self.paths.clear();
        self.bitmaps.clear();
        self.edge_bounds = Default::default();
        self.shape_bounds = Default::default();
        self.cursor = Point::ZERO;
        self.fill_start = Point::ZERO;
        self.is_empty = true;

        // An empty drawing doesn't need to hold onto a `ShapeHandle`.
        self.render_handle.take();
    }

    pub fn set_line_style(&mut self, style: Option<LineStyle>) {
        if let Some(mut existing) = self.current_line.take() {
            existing.is_closed = self.cursor == self.fill_start;
            if self.current_fill.is_some() {
                self.pending_lines.push(existing);
            } else {
                self.paths.push(DrawingPath::Line(existing));
            }
        }
        if let Some(style) = style {
            self.current_line = Some(DrawingLine {
                style,
                commands: vec![DrawCommand::MoveTo(self.cursor)],
                is_closed: false,
            });
        }

        self.mark_dirty();
    }

    pub fn set_line_fill_style(&mut self, fill_style: FillStyle) {
        if let Some(style) = self.current_line.as_ref().map(|l| l.style.clone()) {
            self.set_line_style(Some(style.with_fill_style(fill_style)));
        }
    }

    pub fn draw_command(&mut self, command: DrawCommand) {
        let add_to_bounds = if let DrawCommand::MoveTo(move_to) = &command {
            // Close any pending fills before moving.
            self.close_path();
            self.fill_start = *move_to;
            false
        } else {
            true
        };

        // Add command to current fill.
        if let Some(fill) = &mut self.current_fill {
            fill.commands.push(command.clone());
        }
        // Add command to current line.
        let stroke_width = if let Some(line) = &mut self.current_line {
            line.commands.push(command.clone());
            line.style.width()
        } else {
            Twips::ZERO
        };

        // Expand bounds.
        if add_to_bounds {
            if self.fill_start == self.cursor {
                // If this is the initial command after a move, include the starting point.
                let command = DrawCommand::MoveTo(self.cursor);
                self.shape_bounds =
                    stretch_bounds(&self.shape_bounds, &command, stroke_width, self.cursor);
                self.edge_bounds =
                    stretch_bounds(&self.edge_bounds, &command, Twips::ZERO, self.cursor);
            }
            self.shape_bounds =
                stretch_bounds(&self.shape_bounds, &command, stroke_width, self.cursor);
            self.edge_bounds =
                stretch_bounds(&self.edge_bounds, &command, Twips::ZERO, self.cursor);
        }

        self.cursor = command.end_point();
        self.mark_dirty()
    }

    /// RuffleVita (from FlashNX, after ruffle#24254 and the Flash Player 32
    /// probes of its review): `Graphics.drawTriangles`. `indices` index
    /// `vertices` three by three, culled triangles already left out;
    /// `texture_coords`, parallel to `vertices`, are the uvtData as
    /// `(u * t, v * t, t)`.
    ///
    /// Flash draws every triangle on its own (two that overlap are both
    /// drawn), so they are kept as triangles and go to the GPU as they are,
    /// not through Lyon, which cut hundreds of triangles a frame back into
    /// triangles (Police Car Drift: 10 ms of an 80 ms frame). What Flash does
    /// around them, measured by those probes:
    /// - the bounds take in every vertex, used or not, even with nothing drawn;
    /// - the current line strokes the edges of every triangle drawn, and the
    ///   pen does not move;
    /// - a fill left open is closed and drawn before the triangles;
    /// - uvtData with a solid or gradient fill draws nothing, strokes included;
    ///   with a bitmap fill, it replaces the fill's matrix.
    pub fn draw_triangles(
        &mut self,
        vertices: Vec<Point<Twips>>,
        indices: Vec<u32>,
        texture_coords: Option<Vec<[f32; 3]>>,
    ) {
        if vertices.is_empty() {
            return;
        }
        let stroke_width = self.current_line.as_ref().map_or(Twips::ZERO, |l| l.style.width());
        for &point in &vertices {
            let at = DrawCommand::MoveTo(point);
            self.shape_bounds = stretch_bounds(&self.shape_bounds, &at, stroke_width, point);
            self.edge_bounds = stretch_bounds(&self.edge_bounds, &at, Twips::ZERO, point);
        }
        self.mark_dirty();

        let style = self.current_fill.as_ref().map(|fill| fill.style.clone());
        if texture_coords.is_some()
            && style.as_ref().is_some_and(|s| !matches!(s, FillStyle::Bitmap { .. }))
        {
            return;
        }

        // A fill left open is closed and drawn first; the pen stays, and so
        // does the point a later `endFill` closes to.
        let open_fill = self
            .current_fill
            .as_ref()
            .is_some_and(|fill| fill.commands.iter().any(|c| !matches!(c, DrawCommand::MoveTo(_))));
        if open_fill {
            self.close_path();
            let cursor = self.cursor;
            if let Some(fill) = &mut self.current_fill {
                let commands = std::mem::replace(&mut fill.commands, vec![DrawCommand::MoveTo(cursor)]);
                let closed = DrawingFill {
                    style: fill.style.clone(),
                    rule: fill.rule,
                    commands,
                };
                self.paths.push(DrawingPath::Fill(closed));
            }
            if let Some(line) = &mut self.current_line {
                line.commands.push(DrawCommand::MoveTo(cursor));
            }
        }

        if indices.is_empty() {
            return;
        }
        if let Some(line) = &mut self.current_line {
            for [a, b, c] in indices.as_chunks::<3>().0 {
                let [a, b, c] = [vertices[*a as usize], vertices[*b as usize], vertices[*c as usize]];
                line.commands.extend([
                    DrawCommand::MoveTo(a),
                    DrawCommand::LineTo(b),
                    DrawCommand::LineTo(c),
                    DrawCommand::LineTo(a),
                ]);
            }
            line.commands.push(DrawCommand::MoveTo(self.cursor));
        }
        if let Some(style) = style {
            self.paths.push(DrawingPath::Triangles {
                style,
                vertices,
                indices,
                texture_coords,
            });
        }
    }

    pub fn add_bitmap(&mut self, bitmap: BitmapInfo) -> u16 {
        let id = self.bitmaps.len() as u16;
        self.bitmaps.push(bitmap);
        id
    }

    /// Obtain a `ShapeHandle` that represents this `Drawing`, or `None` if it is empty.
    pub fn register_or_replace(&self, renderer: &mut dyn RenderBackend) -> Option<ShapeHandle> {
        if self.is_empty {
            return None;
        }

        let handle = self.render_handle.get_or_init(|| {
            let mut paths = Vec::with_capacity(self.paths.len());

            for path in &self.paths {
                match path {
                    DrawingPath::Fill(fill) => {
                        paths.push(DrawPath::Fill {
                            style: &fill.style,
                            commands: fill.commands.to_owned(),
                            winding_rule: fill.rule,
                        });
                    }
                    DrawingPath::Line(line) => {
                        paths.push(DrawPath::Stroke {
                            style: &line.style,
                            commands: line.commands.to_owned(),
                            is_closed: line.is_closed,
                        });
                    }
                    DrawingPath::Triangles {
                        style,
                        vertices,
                        indices,
                        texture_coords,
                    } => {
                        paths.push(DrawPath::Triangles {
                            style,
                            vertices,
                            indices,
                            texture_coords: texture_coords.as_deref(),
                        });
                    }
                }
            }

            if let Some(fill) = &self.current_fill {
                paths.push(DrawPath::Fill {
                    style: &fill.style,
                    commands: fill.commands.to_owned(),
                    winding_rule: fill.rule,
                })
            }

            for line in &self.pending_lines {
                let mut commands = line.commands.to_owned();
                let is_closed = if self.current_fill.is_some() {
                    commands.push(DrawCommand::LineTo(self.fill_start));
                    true
                } else {
                    self.cursor == self.fill_start
                };
                paths.push(DrawPath::Stroke {
                    style: &line.style,
                    commands,
                    is_closed,
                })
            }

            if let Some(line) = &self.current_line {
                let mut commands = line.commands.to_owned();
                let is_closed = if self.current_fill.is_some() {
                    commands.push(DrawCommand::LineTo(self.fill_start));
                    true
                } else {
                    self.cursor == self.fill_start
                };
                paths.push(DrawPath::Stroke {
                    style: &line.style,
                    commands,
                    is_closed,
                })
            }

            let shape = DistilledShape {
                paths,
                shape_bounds: self.shape_bounds,
                edge_bounds: self.edge_bounds,
                id: 0,
            };
            renderer.register_shape(shape, self)
        });

        Some(handle.clone())
    }

    pub fn render(&self, context: &mut RenderContext) {
        if let Some(handle) = self.register_or_replace(context.renderer) {
            context
                .commands
                .render_shape(handle, context.transform_stack.transform());
        }
    }

    pub fn self_bounds(&self) -> Rectangle<Twips> {
        self.shape_bounds
    }

    pub fn hit_test(
        &self,
        point: Point<Twips>,
        local_matrix: &ruffle_render::matrix::Matrix,
    ) -> bool {
        use ruffle_render::shape_utils;
        for path in &self.paths {
            match path {
                DrawingPath::Fill(fill) => {
                    if shape_utils::draw_command_fill_hit_test(&fill.commands, fill.rule, point) {
                        return true;
                    }
                }
                DrawingPath::Line(line) => {
                    if shape_utils::draw_command_stroke_hit_test(
                        &line.commands,
                        line.style.width(),
                        point,
                        local_matrix,
                    ) {
                        return true;
                    }
                }
                DrawingPath::Triangles {
                    vertices, indices, ..
                } => {
                    let hit = indices.as_chunks::<3>().0.iter().any(|[a, b, c]| {
                        point_in_triangle(
                            point,
                            vertices[*a as usize],
                            vertices[*b as usize],
                            vertices[*c as usize],
                        )
                    });
                    if hit {
                        return true;
                    }
                }
            }
        }

        // The pending fill will auto-close.
        if let Some(fill) = &self.current_fill {
            if shape_utils::draw_command_fill_hit_test(&fill.commands, fill.rule, point) {
                return true;
            }
        }

        for line in &self.pending_lines {
            if shape_utils::draw_command_stroke_hit_test(
                &line.commands,
                line.style.width(),
                point,
                local_matrix,
            ) {
                return true;
            }
        }

        if let Some(line) = &self.current_line {
            if shape_utils::draw_command_stroke_hit_test(
                &line.commands,
                line.style.width(),
                point,
                local_matrix,
            ) {
                return true;
            }

            // Stroke auto-closes if part of a fill; also check the closing line segment.
            if self.current_fill.is_some()
                && self.cursor != self.fill_start
                && shape_utils::draw_command_stroke_hit_test(
                    &[
                        DrawCommand::MoveTo(self.cursor),
                        DrawCommand::LineTo(self.fill_start),
                    ],
                    line.style.width(),
                    point,
                    local_matrix,
                )
            {
                return true;
            }
        }

        false
    }

    // Ensures that the path is closed for a pending fill.
    pub fn close_path(&mut self) {
        if let Some(fill) = &mut self.current_fill {
            if self.cursor != self.fill_start {
                fill.commands.push(DrawCommand::LineTo(self.fill_start));
                if let Some(line) = &mut self.current_line {
                    line.commands.push(DrawCommand::LineTo(self.fill_start));
                }
                self.mark_dirty();
            }
        }
    }
}

impl BitmapSource for Drawing {
    fn bitmap_size(&self, id: u16) -> Option<BitmapSize> {
        self.bitmaps.get(id as usize).map(|bm| BitmapSize {
            width: bm.width,
            height: bm.height,
        })
    }
    fn bitmap_handle(&self, id: u16, _backend: &mut dyn RenderBackend) -> Option<BitmapHandle> {
        self.bitmaps.get(id as usize).map(|bm| bm.handle.clone())
    }
}

#[derive(Debug, Clone)]
struct DrawingFill {
    style: FillStyle,
    rule: FillRule,
    commands: Vec<DrawCommand>,
}

#[derive(Debug, Clone)]
struct DrawingLine {
    style: LineStyle,
    commands: Vec<DrawCommand>,
    is_closed: bool,
}

#[derive(Debug, Clone)]
enum DrawingPath {
    Fill(DrawingFill),
    Line(DrawingLine),
    /// RuffleVita: `Graphics.drawTriangles` (see `Drawing::draw_triangles`).
    Triangles {
        style: FillStyle,
        vertices: Vec<Point<Twips>>,
        indices: Vec<u32>,
        texture_coords: Option<Vec<[f32; 3]>>,
    },
}

/// Whether `point` is in the triangle `a b c`, edges included, whichever way
/// it winds (ruffle#24254). A triangle with no area holds no point.
fn point_in_triangle(point: Point<Twips>, a: Point<Twips>, b: Point<Twips>, c: Point<Twips>) -> bool {
    fn cross(a: Point<Twips>, b: Point<Twips>, p: Point<Twips>) -> i128 {
        let ab_x = i128::from(b.x.get()) - i128::from(a.x.get());
        let ab_y = i128::from(b.y.get()) - i128::from(a.y.get());
        let ap_x = i128::from(p.x.get()) - i128::from(a.x.get());
        let ap_y = i128::from(p.y.get()) - i128::from(a.y.get());
        ab_x * ap_y - ab_y * ap_x
    }
    if cross(a, b, c) == 0 {
        return false;
    }
    let (ab, bc, ca) = (cross(a, b, point), cross(b, c, point), cross(c, a, point));
    let has_negative = ab < 0 || bc < 0 || ca < 0;
    let has_positive = ab > 0 || bc > 0 || ca > 0;
    !(has_negative && has_positive)
}

fn stretch_bounds(
    bounds: &Rectangle<Twips>,
    command: &DrawCommand,
    stroke_width: Twips,
    from: Point<Twips>,
) -> Rectangle<Twips> {
    match *command {
        DrawCommand::MoveTo(point) | DrawCommand::LineTo(point) => {
            let radius = stroke_width / 2;
            bounds
                .encompass(Point::new(point.x - radius, point.y - radius))
                .encompass(Point::new(point.x + radius, point.y + radius))
        }
        DrawCommand::QuadraticCurveTo { control, anchor } => {
            bounds.union(&quadratic_curve_bounds(from, stroke_width, control, anchor))
        }
        DrawCommand::CubicCurveTo {
            control_a,
            control_b,
            anchor,
        } => bounds.union(&cubic_curve_bounds(
            from,
            stroke_width,
            control_a,
            control_b,
            anchor,
        )),
    }
}

/// RuffleVita (from FlashNX): `Drawing::draw_triangles` against what Flash Player 32 does
/// (the probes of ruffle#24254's review).
#[cfg(test)]
mod triangle_tests {
    use super::{DrawCommand, Drawing, DrawingPath, point_in_triangle};
    use swf::{Color, FillStyle, LineStyle, Matrix, Point, Twips};

    fn px(x: f64, y: f64) -> Point<Twips> {
        Point::from_pixels(x, y)
    }

    fn quad() -> Vec<Point<Twips>> {
        vec![px(0.0, 0.0), px(10.0, 0.0), px(0.0, 10.0), px(100.0, 100.0)]
    }

    fn triangles(drawing: &Drawing) -> usize {
        drawing
            .paths
            .iter()
            .filter(|p| matches!(p, DrawingPath::Triangles { .. }))
            .count()
    }

    #[test]
    fn point_in_triangle_either_way_round() {
        let (a, b, c) = (px(0.0, 0.0), px(10.0, 0.0), px(0.0, 10.0));
        assert!(point_in_triangle(px(2.0, 2.0), a, b, c));
        assert!(point_in_triangle(px(2.0, 2.0), c, b, a));
        assert!(point_in_triangle(px(5.0, 0.0), a, b, c));
        assert!(!point_in_triangle(px(8.0, 8.0), a, b, c));
        // No area, no point.
        assert!(!point_in_triangle(px(1.0, 1.0), a, a, a));
    }

    #[test]
    fn bounds_take_every_vertex_and_the_pen_stays() {
        let mut drawing = Drawing::new();
        drawing.set_fill_style(Some(FillStyle::Color(Color::RED)));
        drawing.draw_command(DrawCommand::MoveTo(px(5.0, 5.0)));
        drawing.draw_triangles(quad(), vec![0, 1, 2], None);
        assert_eq!(drawing.cursor, px(5.0, 5.0));
        assert_eq!(drawing.self_bounds().x_max, Twips::from_pixels(100.0));
        assert_eq!(triangles(&drawing), 1);
        let identity = ruffle_render::matrix::Matrix::default();
        assert!(drawing.hit_test(px(2.0, 2.0), &identity));
        assert!(!drawing.hit_test(px(50.0, 50.0), &identity));
    }

    #[test]
    fn nothing_drawn_still_has_bounds() {
        let mut drawing = Drawing::new();
        drawing.draw_triangles(quad(), vec![0, 1, 2], None);
        assert_eq!(triangles(&drawing), 0);
        assert_eq!(drawing.self_bounds().y_max, Twips::from_pixels(100.0));
    }

    #[test]
    fn uvt_with_a_solid_fill_draws_nothing_not_even_strokes() {
        let mut drawing = Drawing::new();
        drawing.set_line_style(Some(LineStyle::new().with_width(Twips::from_pixels(4.0))));
        drawing.set_fill_style(Some(FillStyle::Color(Color::RED)));
        let line_before = drawing.current_line.as_ref().unwrap().commands.len();
        drawing.draw_triangles(quad(), vec![0, 1, 2], Some(vec![[0.0, 0.0, 1.0]; 4]));
        assert_eq!(triangles(&drawing), 0);
        assert_eq!(drawing.current_line.as_ref().unwrap().commands.len(), line_before);
    }

    #[test]
    fn uvt_with_a_bitmap_fill_is_kept_and_strokes_follow_the_edges() {
        let mut drawing = Drawing::new();
        drawing.set_line_style(Some(LineStyle::new().with_width(Twips::from_pixels(4.0))));
        drawing.set_fill_style(Some(FillStyle::Bitmap {
            id: 0,
            matrix: Matrix::IDENTITY,
            is_smoothed: false,
            is_repeating: false,
        }));
        drawing.draw_triangles(quad(), vec![0, 1, 2], Some(vec![[0.0, 0.0, 1.0]; 4]));
        assert!(matches!(
            drawing.paths.last(),
            Some(DrawingPath::Triangles { texture_coords: Some(_), .. })
        ));
        let line = &drawing.current_line.as_ref().unwrap().commands;
        // The three edges, then back to the pen.
        assert!(matches!(line[line.len() - 5], DrawCommand::MoveTo(p) if p == px(0.0, 0.0)));
        assert!(matches!(line[line.len() - 2], DrawCommand::LineTo(p) if p == px(0.0, 0.0)));
        assert!(matches!(line[line.len() - 1], DrawCommand::MoveTo(p) if p == Point::ZERO));
    }

    #[test]
    fn an_open_fill_is_closed_and_drawn_first() {
        let mut drawing = Drawing::new();
        drawing.set_fill_style(Some(FillStyle::Color(Color::RED)));
        drawing.draw_command(DrawCommand::MoveTo(px(0.0, 0.0)));
        drawing.draw_command(DrawCommand::LineTo(px(80.0, 0.0)));
        drawing.draw_command(DrawCommand::LineTo(px(80.0, 80.0)));
        drawing.draw_triangles(quad(), vec![0, 1, 2], None);
        let n = drawing.paths.len();
        assert!(matches!(&drawing.paths[n - 2], DrawingPath::Fill(fill)
            if matches!(fill.commands.last(), Some(DrawCommand::LineTo(p)) if *p == px(0.0, 0.0))));
        assert!(matches!(&drawing.paths[n - 1], DrawingPath::Triangles { .. }));
        // The pen and the point a later endFill closes to are kept.
        assert_eq!(drawing.cursor, px(80.0, 80.0));
        assert_eq!(drawing.fill_start, px(0.0, 0.0));
        let fill = &drawing.current_fill.as_ref().unwrap().commands;
        assert_eq!(fill.len(), 1);
        assert!(matches!(fill[0], DrawCommand::MoveTo(p) if p == px(80.0, 80.0)));
    }
}
