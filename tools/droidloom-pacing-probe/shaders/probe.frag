#version 450
// A white bar moves one step per frame, so a repeated frame shows as a
// stutter. `iters` dependent sin/cos steps per pixel are the GPU load.
layout(push_constant) uniform P {
    uint frame;
    uint iters;
    vec2 size;
} p;
layout(location = 0) out vec4 color;

void main() {
    vec2 uv = gl_FragCoord.xy / p.size;
    float x = float(p.frame % 120u) / 120.0;
    float bar = step(abs(uv.x - x), 0.008);
    float a = uv.x * 3.1 + uv.y * 1.7 + float(p.frame) * 0.01;
    for (uint i = 0u; i < p.iters; i++) {
        a = sin(a) * 1.0001 + cos(a * 1.3);
    }
    vec3 c = vec3(uv * 0.6, 0.35) + vec3(a * 1e-4);
    color = vec4(mix(c, vec3(1.0), bar), 1.0);
}
