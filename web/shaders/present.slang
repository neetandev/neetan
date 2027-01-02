#language slang 2026

// Scales the picture of the machine to the canvas. The command below writes present.wgsl. It runs in this folder.
// slangc -target wgsl -O3 -I ../../crates/sdl3_backend/shaders/modules -o present.wgsl present.slang

import screen_space;
import filter;
import crt;
import composite;

struct PresentUniforms {
    float2 output_size;
    float2 aspect;
    float2 source_size;
    float2 texture_size;
    uint scale_mode;
    uint composite_phase;
    uint2 padding;
    float4 luma_weights[7];
    float4 chroma_weights[7];
}

static const uint SCALE_MODE_NEAREST = 0;
static const uint SCALE_MODE_BILINEAR = 1;
static const uint SCALE_MODE_PIXELART = 2;
static const uint SCALE_MODE_CRT = 3;
static const uint SCALE_MODE_CRT_COMPOSITE = 4;

[[vk::binding(0, 0)]] ConstantBuffer<PresentUniforms> uniforms;
[[vk::binding(1, 0)]] Sampler2D native_nearest;
[[vk::binding(3, 0)]] Sampler2D native_linear;

[[shader("vertex")]]
FullscreenVertex vs_main(uint vertex_index : SV_VertexID) {
    return FullscreenVertex::new(vertex_index);
}

// The canvas view encodes the linear result as sRGB.
[[shader("pixel")]]
float4 fs_main(FullscreenVertex input) : SV_Target {
    let output_size = uniforms.output_size;
    let source_size = uniforms.source_size;
    let texture_size = uniforms.texture_size;

    // The picture fills the output in one direction and is centered in the other.
    let source_aspect = uniforms.aspect.x / uniforms.aspect.y;
    var rect_size: float2;
    if (output_size.x / output_size.y > source_aspect) {
        rect_size = float2(output_size.y * source_aspect, output_size.y);
    } else {
        rect_size = float2(output_size.x, output_size.x / source_aspect);
    }
    let local_pixel = input.uv * output_size - (output_size - rect_size) * 0.5;
    let region_uv = local_pixel / rect_size;
    let texture_uv = region_uv * (source_size / texture_size);

    // WGSL allows derivatives only in uniform control flow, before the return below.
    let pixelart_uv = compute_pixelart_uv(texture_uv, texture_size, 1.0 / texture_size);

    if (any(local_pixel < float2(0.0)) || any(local_pixel >= rect_size)) {
        return float4(0.0, 0.0, 0.0, 1.0);
    }

    var color = float3(0.0);
    switch (uniforms.scale_mode) {
    case SCALE_MODE_NEAREST:
        color = native_nearest.SampleLevel(texture_uv, 0.0).xyz;
        break;
    case SCALE_MODE_BILINEAR:
        color = native_linear.SampleLevel(texture_uv, 0.0).xyz;
        break;
    case SCALE_MODE_PIXELART:
        color = native_linear.SampleLevel(pixelart_uv, 0.0).xyz;
        break;
    case SCALE_MODE_CRT:
        color = sample_crt_pixel(native_linear, region_uv, source_size, rect_size, texture_size);
        break;
    case SCALE_MODE_CRT_COMPOSITE:
        color = sample_composite_pixel(native_linear, region_uv, source_size, rect_size, texture_size, uniforms.composite_phase, uniforms.luma_weights, uniforms.chroma_weights);
        break;
    }
    return float4(color, 1.0);
}
