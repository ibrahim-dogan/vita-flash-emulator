//! RuffleVita: shapes with many vertices, kept whole in GPU memory.
//!
//! Small shapes are placed on the CPU and drawn together, as a draw call costs
//! more than placing a few hundred vertices. Shapes beyond that are drawn on
//! their own from buffers that never change, whatever number of fills and
//! lines they have, and the CPU no longer touches their vertices.

use super::{
    BATCH_MAX_VERTICES, GradientVertex, Mesh, MeshDraw, SOLID_IN_GRADIENT_BATCH,
    ShaderProgram, Vertex,
};
use glow::HasContext;
use std::cell::{Cell, OnceCell};

/// A shape that would put this many vertices into a batch gets a draw call of
/// its own. On the Vita a vertex takes about 0.4 µs in a batch.
const MIN_VERTICES: usize = 384;
/// A shape that a game draws anew all the time stays on the CPU.
const DRAWS_BEFORE: u8 = 4;

#[derive(Debug, Default)]
pub(super) struct Fixed {
    draws: Cell<u8>,
    buffers: OnceCell<Option<FixedBuffers>>,
}

#[derive(Debug)]
pub(super) struct FixedBuffers {
    pub(super) vao: glow::VertexArray,
    buffers: [glow::Buffer; 2],
    pub(super) indices: i32,
    /// Needs the gradient program and the ramp atlas.
    pub(super) gradients: bool,
}

impl Mesh {
    /// The GPU's copy of this shape, if it should be drawn from there.
    pub(super) fn fixed(
        &self,
        matrix: &super::Matrix,
        color_program: &ShaderProgram,
        gradient_program: &ShaderProgram,
    ) -> Option<&FixedBuffers> {
        let vertices: usize = self
            .draws
            .iter()
            .map(|draw| match draw {
                MeshDraw::Cpu(cpu) => cpu.for_size(matrix).positions.len(),
                MeshDraw::CpuGradient(cpu) => cpu.positions.len(),
                _ => 0,
            })
            .sum();
        if vertices < MIN_VERTICES {
            return None;
        }
        let draws = self.fixed.draws.get();
        if draws < DRAWS_BEFORE {
            self.fixed.draws.set(draws + 1);
            return None;
        }
        self.fixed
            .buffers
            .get_or_init(|| self.upload(color_program, gradient_program))
            .as_ref()
    }

    fn upload(
        &self,
        color_program: &ShaderProgram,
        gradient_program: &ShaderProgram,
    ) -> Option<FixedBuffers> {
        let gradients = self.draws.iter().any(|draw| matches!(draw, MeshDraw::CpuGradient(_)));
        let mut solid: Vec<Vertex> = vec![];
        let mut mixed: Vec<GradientVertex> = vec![];
        let mut indices: Vec<u16> = vec![];
        for draw in &self.draws {
            let base = solid.len() + mixed.len();
            let (count, draw_indices) = match draw {
                MeshDraw::Cpu(cpu) => (cpu.positions.len(), &cpu.indices),
                MeshDraw::CpuGradient(cpu) => (cpu.positions.len(), &cpu.indices),
                _ => return None,
            };
            if base + count > BATCH_MAX_VERTICES {
                return None;
            }
            indices.extend(draw_indices.iter().map(|&i| i + base as u16));
            match draw {
                MeshDraw::Cpu(cpu) if gradients => {
                    mixed.extend(cpu.positions.iter().zip(&cpu.colors).map(|(&position, &color)| {
                        GradientVertex {
                            position,
                            uv: [0.0; 2],
                            params: SOLID_IN_GRADIENT_BATCH,
                            color,
                        }
                    }));
                }
                MeshDraw::Cpu(cpu) => solid.extend(
                    cpu.positions
                        .iter()
                        .zip(&cpu.colors)
                        .map(|(&position, &color)| Vertex { position, color }),
                ),
                MeshDraw::CpuGradient(cpu) => {
                    mixed.extend(cpu.positions.iter().zip(&cpu.uvs).map(|(&position, &uv)| {
                        GradientVertex { position, uv, params: cpu.params, color: 0 }
                    }));
                }
                _ => {}
            }
        }

        let gl = &self.gl;
        let vertices: &[u8] = if gradients {
            bytemuck::cast_slice(&mixed)
        } else {
            bytemuck::cast_slice(&solid)
        };
        // SAFETY: plain GL calls on objects made here.
        unsafe {
            let vao = gl.create_vertex_array().ok()?;
            let buffers = [gl.create_buffer().ok()?, gl.create_buffer().ok()?];
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffers[0]));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vertices, glow::STATIC_DRAW);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(buffers[1]));
            gl.buffer_data_u8_slice(
                glow::ELEMENT_ARRAY_BUFFER,
                bytemuck::cast_slice(&indices),
                glow::STATIC_DRAW,
            );
            if gradients {
                gradient_program.bind_gradient_layout(gl);
            } else {
                color_program.bind_vertex_layout(gl);
            }
            gl.bind_vertex_array(None);
            Some(FixedBuffers { vao, buffers, indices: indices.len() as i32, gradients })
        }
    }
}

impl Drop for Mesh {
    fn drop(&mut self) {
        // SAFETY: nothing else uses these objects.
        unsafe {
            for draw in &self.draws {
                if let MeshDraw::Gpu(draw) = draw {
                    self.gl.delete_vertex_array(draw.vao);
                }
            }
            if let Some(Some(fixed)) = self.fixed.buffers.get() {
                self.gl.delete_vertex_array(fixed.vao);
                for buffer in fixed.buffers {
                    self.gl.delete_buffer(buffer);
                }
            }
        }
    }
}
