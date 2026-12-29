#version 100

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

// Bevel, gradient bevel and gradient glow (see `RampFilter`).
uniform sampler2D u_texture;
uniform sampler2D u_blurred;
uniform sampler2D u_ramp;
// Strength, then 1.0 for glow, inside and everywhere.
uniform vec4 u_params;
// How far the light or the shadow falls, in texture coordinates.
uniform vec2 u_offset;
// 1.0 to show the object, too.
uniform vec4 u_color;

varying vec2 frag_uv;

void main() {
    vec4 source = texture2D(u_texture, frag_uv);
    float shadow = texture2D(u_blurred, frag_uv - u_offset).a;
    float light = texture2D(u_blurred, frag_uv + u_offset).a;
    float bevel = 0.5 - 0.5 * clamp((light - shadow) * u_params.x, -1.0, 1.0);
    float glow = clamp(mix(shadow, 1.0 - shadow, u_params.z) * u_params.x, 0.0, 1.0);
    float place = mix(bevel, glow, u_params.y);
    vec4 color = texture2D(u_ramp, vec2(place * (255.0 / 256.0) + 0.5 / 256.0, 0.5));
    // Where it shows: around the object, on it, or both.
    float around = 1.0 - max(u_params.z, u_params.w);
    float here = max(mix(1.0 - source.a, source.a, u_params.z), u_params.w);
    float keep = u_color.x * (1.0 - color.a * (1.0 - around));
    gl_FragColor = color * here + source * keep;
}
