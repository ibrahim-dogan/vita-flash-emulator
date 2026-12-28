#version 100

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

// The part of the source textures that is in use.
uniform vec2 u_uv_scale;

attribute vec2 position;

varying vec2 frag_uv;

void main() {
    frag_uv = position * u_uv_scale;
    gl_Position = vec4(position * 2.0 - 1.0, 0.0, 1.0);
}
