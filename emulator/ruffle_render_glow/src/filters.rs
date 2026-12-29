//! RuffleVita: blur, glow, drop shadow, bevel and colour matrix filters.
//!
//! The core draws a filtered object once and keeps the picture until the
//! object changes (`BitmapCache`). Here its drawing goes into the scratch
//! framebuffer, twice as large where that fits (there is no antialiasing off
//! screen), is scaled down into one of three `targets`, filtered from target to
//! target, and copied to the texture the core keeps.

use super::*;
use ruffle_render::filters::{Filter, RampArea, RampFilter};

/// The size of the targets, and so of the largest filtered object.
pub(crate) const FILTER_SIZE: (u32, u32) = (1024, 512);
/// Filtered pictures made in one frame; other objects wait their turn, drawn
/// without the filter.
const PER_FRAME: u32 = 4;
/// Filtered pictures `BitmapData.draw` may make at once, and how many more
/// with each frame. Bloons TD 5 makes 383 for a level; Endless War 5 wants
/// 19200, which would take minutes, and draws the rest without its shadows.
const IN_DRAWS: u32 = 800;
const IN_DRAWS_PER_FRAME: u32 = 4;
/// Memory for the targets.
const TARGET_BYTES: usize = 3 * FILTER_SIZE.0 as usize * FILTER_SIZE.1 as usize * 4;

const VERTEX: &str = include_str!("../shaders/filter.vert");
const UNIFORMS: [&str; 13] = [
    "u_texture", "u_blurred", "u_uv_scale", "u_box", "u_color", "u_params", "u_offset", "u_red",
    "u_green", "u_blue", "u_alpha", "u_add", "u_ramp",
];

struct Program {
    program: glow::Program,
    vao: glow::VertexArray,
    uniforms: [Option<glow::UniformLocation>; UNIFORMS.len()],
}

impl Program {
    fn new(gl: &glow::Context, fragment: &str, quad: glow::Buffer) -> Result<Self, Error> {
        unsafe {
            let vertex = compile_shader(gl, glow::VERTEX_SHADER, VERTEX)?;
            let fragment = compile_shader(gl, glow::FRAGMENT_SHADER, fragment)?;
            let program = gl.create_program().map_err(Error::GlCreate)?;
            gl.attach_shader(program, vertex);
            gl.attach_shader(program, fragment);
            gl.link_program(program);
            gl.delete_shader(vertex);
            gl.delete_shader(fragment);
            if !gl.get_program_link_status(program) {
                return Err(Error::LinkingShaderProgram(gl.get_program_info_log(program)));
            }
            let vao = gl.create_vertex_array().map_err(Error::GlCreate)?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(quad));
            if let Some(position) = gl.get_attrib_location(program, "position") {
                gl.vertex_attrib_pointer_f32(position, 2, glow::FLOAT, false, 8, 0);
                gl.enable_vertex_attrib_array(position);
            }
            gl.bind_vertex_array(None);
            let uniforms = UNIFORMS.map(|name| {
                gl.get_uniform_location(program, name)
            });
            Ok(Self { program, vao, uniforms })
        }
    }

    fn set(&self, gl: &glow::Context, name: &str, value: &[f32]) {
        let location = UNIFORMS
            .iter()
            .position(|n| *n == name)
            .and_then(|i| self.uniforms[i].as_ref());
        unsafe {
            match value.len() {
                2 => gl.uniform_2_f32_slice(location, value),
                _ => gl.uniform_4_f32_slice(location, value),
            }
        }
    }
}

struct Target {
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
}

pub(crate) struct Filters {
    targets: [Target; 3],
    quad: glow::Buffer,
    blur: Program,
    glow: Program,
    matrix: Program,
    ramp: Program,
    ramp_texture: glow::Texture,
}

/// What the core may still filter this frame.
#[derive(Default)]
pub(crate) struct FilterState {
    /// `None` before the first filter, `Some(None)` if filters don't work here.
    filters: Option<Option<Filters>>,
    started: u32,
    /// Pictures made for `BitmapData.draw`, less those allowed since.
    drawn: u32,
}

impl Filters {
    fn new(gl: &glow::Context) -> Result<Self, Error> {
        unsafe {
            let quad = gl.create_buffer().map_err(Error::GlCreate)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(quad));
            let corners: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0];
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytemuck::cast_slice(&corners),
                glow::STATIC_DRAW,
            );
            let target = || -> Result<Target, Error> {
                let texture = gl.create_texture().map_err(Error::GlCreate)?;
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA as i32,
                    FILTER_SIZE.0 as i32,
                    FILTER_SIZE.1 as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                for (param, value) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
                }
                let framebuffer = gl.create_framebuffer().map_err(Error::GlCreate)?;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    return Err(Error::GlCreate(format!("filter framebuffer: {status:#x}")));
                }
                Ok(Target { texture, framebuffer })
            };
            let ramp_texture = gl.create_texture().map_err(Error::GlCreate)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(ramp_texture));
            for (param, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
            }
            Ok(Self {
                targets: [target()?, target()?, target()?],
                quad,
                ramp: Program::new(gl, include_str!("../shaders/filter_ramp.frag"), quad)?,
                ramp_texture,
                blur: Program::new(gl, include_str!("../shaders/filter_blur.frag"), quad)?,
                glow: Program::new(gl, include_str!("../shaders/filter_glow.frag"), quad)?,
                matrix: Program::new(gl, include_str!("../shaders/filter_matrix.frag"), quad)?,
            })
        }
    }

    /// Fills `size` of target `to` by running `program` over `source`, of
    /// which the part `uv_scale` is in use.
    fn run(
        &self,
        gl: &glow::Context,
        program: &Program,
        to: usize,
        size: (u32, u32),
        source: glow::Texture,
        uv_scale: (f32, f32),
    ) {
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.targets[to].framebuffer));
            // Samples just outside the picture must find nothing.
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.viewport(0, 0, size.0 as i32, size.1 as i32);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(source));
            program.set(gl, "u_uv_scale", &[uv_scale.0, uv_scale.1]);
            gl.bind_vertex_array(Some(program.vao));
            DRAW_CALLS.fetch_add(1, Ordering::Relaxed);
            gl.draw_arrays(glow::TRIANGLE_FAN, 0, 4);
            gl.bind_vertex_array(None);
        }
    }

    fn use_program(&self, gl: &glow::Context, program: &Program) {
        unsafe {
            gl.use_program(Some(program.program));
            gl.uniform_1_i32(program.uniforms[0].as_ref(), 0);
            gl.uniform_1_i32(program.uniforms[1].as_ref(), 1);
            gl.uniform_1_i32(program.uniforms[UNIFORMS.len() - 1].as_ref(), 2);
        }
    }

    /// Blurs target `from`, leaving it as it is, and returns where the result is.
    fn blur(
        &self,
        gl: &glow::Context,
        from: usize,
        size: (u32, u32),
        blur: (f32, f32),
        passes: u8,
    ) -> usize {
        self.use_program(gl, &self.blur);
        let (b, c) = ((from + 1) % 3, (from + 2) % 3);
        let mut at = from;
        for _ in 0..passes.min(3) {
            for axis in [[1.0, 0.0], [0.0, 1.0]] {
                let to = if at == b { c } else { b };
                let box_size = [
                    axis[0] * blur.0 / FILTER_SIZE.0 as f32,
                    axis[1] * blur.1 / FILTER_SIZE.1 as f32,
                ];
                self.blur.set(gl, "u_box", &box_size);
                self.run(gl, &self.blur, to, size, self.targets[at].texture, used(size));
                at = to;
            }
        }
        at
    }

    fn color_matrix(
        &self,
        gl: &glow::Context,
        to: usize,
        size: (u32, u32),
        source: glow::Texture,
        uv_scale: (f32, f32),
        m: &[f32; 20],
    ) {
        self.use_program(gl, &self.matrix);
        for (i, name) in ["u_red", "u_green", "u_blue", "u_alpha"].into_iter().enumerate() {
            self.matrix.set(gl, name, &m[i * 5..i * 5 + 4]);
        }
        let add = [m[4] / 255.0, m[9] / 255.0, m[14] / 255.0, m[19] / 255.0];
        self.matrix.set(gl, "u_add", &add);
        self.run(gl, &self.matrix, to, size, source, uv_scale);
    }

    fn ramp(&self, gl: &glow::Context, filter: &RampFilter, at: usize, size: (u32, u32)) -> usize {
        let blurred = self.blur(gl, at, size, filter.blur, filter.passes);
        let to = 3 - at - if blurred == at { (at + 1) % 3 } else { blurred };
        let bind = |unit, texture| unsafe {
            gl.active_texture(unit);
            gl.bind_texture(glow::TEXTURE_2D, texture);
        };
        bind(glow::TEXTURE2, Some(self.ramp_texture));
        unsafe {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA as i32,
                256,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(filter.ramp.as_flattened())),
            );
        }
        self.use_program(gl, &self.ramp);
        let flag = |f: bool| if f { 1.0 } else { 0.0 };
        let (inside, everywhere) = (filter.area == RampArea::Inside, filter.area == RampArea::Everywhere);
        self.ramp.set(gl, "u_params", &[filter.strength, flag(filter.is_glow), flag(inside), flag(everywhere)]);
        self.ramp.set(gl, "u_color", &[flag(!filter.knockout), 0.0, 0.0, 0.0]);
        let offset = [filter.offset.0 / FILTER_SIZE.0 as f32, filter.offset.1 / FILTER_SIZE.1 as f32];
        self.ramp.set(gl, "u_offset", &offset);
        bind(glow::TEXTURE1, Some(self.targets[blurred].texture));
        self.run(gl, &self.ramp, to, size, self.targets[at].texture, used(size));
        bind(glow::TEXTURE2, None);
        bind(glow::TEXTURE1, None);
        unsafe { gl.active_texture(glow::TEXTURE0) };
        to
    }

    /// Applies `filter` to target `at` and returns where the result is.
    fn apply(&self, gl: &glow::Context, filter: &Filter, at: usize, size: (u32, u32)) -> usize {
        let glow = |color: swf::Color, blur, passes, strength: f32, flags: [bool; 3], offset: (f32, f32)| {
            let blurred = self.blur(gl, at, size, blur, passes);
            let to = 3 - at - if blurred == at { (at + 1) % 3 } else { blurred };
            self.use_program(gl, &self.glow);
            let c = |v: u8| f32::from(v) / 255.0;
            self.glow.set(gl, "u_color", &[c(color.r), c(color.g), c(color.b), c(color.a)]);
            let [inner, knockout, keep] = flags.map(|f| if f { 1.0 } else { 0.0 });
            self.glow.set(gl, "u_params", &[strength, inner, knockout, keep]);
            let offset = [offset.0 / FILTER_SIZE.0 as f32, offset.1 / FILTER_SIZE.1 as f32];
            self.glow.set(gl, "u_offset", &offset);
            unsafe {
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.targets[blurred].texture));
            }
            self.run(gl, &self.glow, to, size, self.targets[at].texture, used(size));
            unsafe {
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.active_texture(glow::TEXTURE0);
            }
            to
        };
        match filter {
            Filter::BlurFilter(f) => {
                let blur = (f.blur_x.to_f32(), f.blur_y.to_f32());
                self.blur(gl, at, size, blur, f.num_passes())
            }
            Filter::GlowFilter(f) => glow(
                f.color,
                (f.blur_x.to_f32(), f.blur_y.to_f32()),
                f.num_passes(),
                f.strength.to_f32(),
                [f.is_inner(), f.is_knockout(), f.composite_source()],
                (0.0, 0.0),
            ),
            Filter::DropShadowFilter(f) => {
                let (angle, distance) = (f.angle.to_f32(), f.distance.to_f32());
                glow(
                    f.color,
                    (f.blur_x.to_f32(), f.blur_y.to_f32()),
                    f.num_passes(),
                    f.strength.to_f32(),
                    [f.is_inner(), f.is_knockout(), !f.hide_object()],
                    (angle.cos() * distance, angle.sin() * distance),
                )
            }
            Filter::ColorMatrixFilter(f) => {
                let to = (at + 1) % 3;
                self.color_matrix(gl, to, size, self.targets[at].texture, used(size), &f.matrix);
                to
            }
            _ => RampFilter::new(filter).map_or(at, |f| self.ramp(gl, &f, at, size)),
        }
    }

    pub(crate) fn delete(&self, gl: &glow::Context) {
        unsafe {
            for target in &self.targets {
                gl.delete_framebuffer(target.framebuffer);
                gl.delete_texture(target.texture);
            }
            for program in [&self.blur, &self.glow, &self.matrix, &self.ramp] {
                gl.delete_vertex_array(program.vao);
                gl.delete_program(program.program);
            }
            gl.delete_buffer(self.quad);
            gl.delete_texture(self.ramp_texture);
        }
    }
}

fn used(size: (u32, u32)) -> (f32, f32) {
    (size.0 as f32 / FILTER_SIZE.0 as f32, size.1 as f32 / FILTER_SIZE.1 as f32)
}

const IDENTITY: [f32; 20] = [
    1.0, 0.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 0.0, 1.0, 0.0,
];

impl GlowRenderBackend {
    /// Whether the core may have one more object filtered this frame.
    /// Those for `BitmapData.draw` count separately.
    pub(crate) fn take_filter_turn(&mut self, in_draw: bool) -> bool {
        if in_draw {
            if self.filter_state.drawn >= IN_DRAWS || !self.prepare_filters() {
                return false;
            }
            self.filter_state.drawn += 1;
            return true;
        }
        if self.filter_state.started >= PER_FRAME || !self.prepare_filters() {
            return false;
        }
        self.filter_state.started += 1;
        true
    }

    /// Whether there are targets and programs to filter with.
    fn prepare_filters(&mut self) -> bool {
        let gl = self.gl.clone();
        let filters = self.filter_state.filters.get_or_insert_with(|| {
            if gpu_free().is_some_and(|free| free < TARGET_BYTES + 2 * KEEP_FREE) {
                log::warn!(target: "rufflevita", "No GPU memory for filters");
                return None;
            }
            Filters::new(&gl)
                .inspect_err(|e| log::error!(target: "rufflevita", "No filters: {e}"))
                .ok()
        });
        filters.is_some()
    }

    /// Draws and filters what the core wants to keep.
    pub(crate) fn render_cache_entries(&mut self, entries: Vec<BitmapCacheEntry>) {
        self.filter_state.started = 0;
        self.filter_state.drawn = self.filter_state.drawn.saturating_sub(IN_DRAWS_PER_FRAME);
        if !entries.is_empty() {
            self.filter_entries(entries);
        }
    }

    /// Same, but in the middle of a frame.
    pub(crate) fn render_now(&mut self, entries: Vec<BitmapCacheEntry>) {
        self.filter_entries(entries);
    }

    fn filter_entries(&mut self, entries: Vec<BitmapCacheEntry>) {
        let Some(Some(filters)) = self.filter_state.filters.take() else {
            return;
        };
        let saved_view = self.view_matrix;
        for entry in entries {
            self.render_cache_entry(&filters, entry);
        }
        self.filter_state.filters = Some(Some(filters));
        self.view_matrix = saved_view;
        self.active_program = std::ptr::null();
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, self.renderbuffer_width, self.renderbuffer_height);
        }
    }

    fn render_cache_entry(&mut self, filters: &Filters, entry: BitmapCacheEntry) {
        let data = as_registry_data(&entry.handle);
        let (width, height) = data.tex_size;
        self.reset_gl_state();
        if width > FILTER_SIZE.0 || height > FILTER_SIZE.1 || !self.bind_scratch_framebuffer() {
            return;
        }
        let fits = width * 2 <= SCRATCH_SIZE && height * 2 <= SCRATCH_SIZE;
        let zoom = if fits { 2 } else { 1 };
        let (w, h) = (width * zoom, height * zoom);
        self.set_stencil_state();
        let clear = entry.clear;
        let alpha = f32::from(clear.a) / 255.0;
        let c = |v: u8| f32::from(v) / 255.0 * alpha;
        unsafe {
            self.gl.clear_color(c(clear.r), c(clear.g), c(clear.b), alpha);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
        let (sx, sy) = data.scale();
        let zoom = zoom as f32;
        self.render_tile(entry.commands, 0, 0, w, h, (sx * zoom, sy * zoom));
        self.reset_gl_state();
        self.set_stencil_state();
        let gl = self.gl.clone();
        let Some(scratch) = self.scratch_texture else { return };
        unsafe {
            gl.blend_func(glow::ONE, glow::ZERO);
            gl.bind_texture(glow::TEXTURE_2D, Some(scratch));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
            }
        }
        let size = (width, height);
        let part = (w as f32 / SCRATCH_SIZE as f32, h as f32 / SCRATCH_SIZE as f32);
        filters.color_matrix(&gl, 0, size, scratch, part, &IDENTITY);
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(scratch));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::NEAREST as i32);
            }
        }
        let mut at = 0;
        for filter in &entry.filters {
            at = filters.apply(&gl, filter, at, size);
        }
        let target = &filters.targets[at];
        unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer)) };
        self.copy_to_texture(target.texture, FILTER_SIZE, data, 0, 0, width, height);
        self.active_program = std::ptr::null();
        self.apply_blend_mode(&self.current_blend_mode());
    }

    pub(crate) fn delete_filters(&mut self) {
        if let Some(Some(filters)) = self.filter_state.filters.take() {
            filters.delete(&self.gl);
        }
    }
}
