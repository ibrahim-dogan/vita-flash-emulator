#version 100

// RuffleVita: bitmap fills batched on the CPU. Positions are already in stage
// pixels and UVs already went through the fill's texture matrix; the colour
// transform, shared by the whole batch, is applied by bitmap.frag.
//
// position is (x * w, y * w, w): w is 1 except for `drawTriangles` with a `t`
// in its uvtData, where it makes the GPU interpolate the UVs in perspective.

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

uniform mat4 view_matrix;

attribute vec3 position;
attribute vec2 uv;

varying vec2 frag_uv;

void main() {
    frag_uv = uv;
    gl_Position = view_matrix * vec4(position.xy, 0.0, position.z);
}
