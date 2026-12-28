#version 100

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

uniform sampler2D u_texture;
uniform vec4 u_red;
uniform vec4 u_green;
uniform vec4 u_blue;
uniform vec4 u_alpha;
uniform vec4 u_add;

varying vec2 frag_uv;

void main() {
    vec4 color = texture2D(u_texture, frag_uv);
    if (color.a > 0.0) {
        color.rgb /= color.a;
    }
    vec4 result = vec4(
        dot(color, u_red),
        dot(color, u_green),
        dot(color, u_blue),
        dot(color, u_alpha)
    );
    result = clamp(result + u_add, 0.0, 1.0);
    gl_FragColor = vec4(result.rgb * result.a, result.a);
}
