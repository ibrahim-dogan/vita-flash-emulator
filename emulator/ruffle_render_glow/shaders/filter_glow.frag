#version 100

#ifdef GL_FRAGMENT_PRECISION_HIGH
    precision highp float;
#else
    precision mediump float;
#endif

uniform sampler2D u_texture;
uniform sampler2D u_blurred;
uniform vec4 u_color;
// Strength, then 1.0 for inner, knockout and "keep the object".
uniform vec4 u_params;
// How far a shadow falls, in texture coordinates.
uniform vec2 u_offset;

varying vec2 frag_uv;

void main() {
    vec4 source = texture2D(u_texture, frag_uv);
    float blur = texture2D(u_blurred, frag_uv - u_offset).a;
    float inner = u_params.y;
    float alpha = u_color.a * clamp(mix(blur, 1.0 - blur, inner) * u_params.x, 0.0, 1.0);
    // Where the glow shows: on the object (inner) or around it.
    float around = mix(1.0, 1.0 - source.a, max(u_params.z, u_params.w));
    float glow = alpha * mix(around, source.a, inner);
    float keep = u_params.w * (1.0 - u_params.z) * (1.0 - alpha * inner);
    gl_FragColor = vec4(u_color.rgb, 1.0) * glow + source * keep;
}
