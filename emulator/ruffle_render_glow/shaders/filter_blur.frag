#version 100

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

uniform sampler2D u_texture;
// The box's width along the blurred axis, in texture coordinates.
uniform vec2 u_box;

varying vec2 frag_uv;

void main() {
    // Smooth sampling fills the gaps between the 16 samples.
    vec4 sum = vec4(0.0);
    for (int i = 0; i < 16; i++) {
        sum += texture2D(u_texture, frag_uv + u_box * ((float(i) + 0.5) / 16.0 - 0.5));
    }
    gl_FragColor = sum / 16.0;
}
