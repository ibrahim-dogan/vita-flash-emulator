#version 100

// RuffleVita: a whole shape kept in GPU memory, solid colours and gradients
// alike (see fixed.rs). Like batch_gradient.vert, but positions are in shape
// space and the colours aren't transformed yet.

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

uniform mat4 view_matrix;
uniform mat4 world_matrix;
uniform vec4 mult_color;
uniform vec4 add_color;

attribute vec2 position;
attribute vec2 uv;
attribute vec4 params;
attribute vec4 color;

varying vec2 frag_uv;
varying vec4 frag_params;
varying vec4 frag_color;

void main() {
    frag_uv = uv;
    frag_params = params;
    vec4 solid = clamp(color * mult_color + add_color, 0.0, 1.0);
    frag_color = vec4(solid.rgb * solid.a, solid.a);
    gl_Position = view_matrix * (world_matrix * vec4(position, 0.0, 1.0));
}
