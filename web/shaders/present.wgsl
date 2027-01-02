struct PresentUniforms_std140_0
{
    @align(16) output_size_0 : vec2<f32>,
    @align(8) aspect_0 : vec2<f32>,
    @align(16) source_size_0 : vec2<f32>,
    @align(8) texture_size_0 : vec2<f32>,
    @align(16) scale_mode_0 : u32,
    @align(4) composite_phase_0 : u32,
    @align(8) padding_0 : vec2<u32>,
    @align(16) luma_weights_0 : array<vec4<f32>, i32(7)>,
    @align(16) chroma_weights_0 : array<vec4<f32>, i32(7)>,
};

@binding(0) @group(0) var<uniform> uniforms_0 : PresentUniforms_std140_0;
@binding(1) @group(0) var native_nearest_texture_0 : texture_2d<f32>;

@binding(2) @group(0) var native_nearest_sampler_0 : sampler;

@binding(3) @group(0) var native_linear_texture_0 : texture_2d<f32>;

@binding(4) @group(0) var native_linear_sampler_0 : sampler;

struct FullscreenVertex_0
{
    @builtin(position) position_0 : vec4<f32>,
    @location(0) uv_0 : vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index_0 : u32) -> FullscreenVertex_0
{
    var _S1 : f32 = f32((((vertex_index_0 << (u32(1)))) & (u32(2))));
    var _S2 : f32 = f32((vertex_index_0 & (u32(2))));
    var _S3 : vec2<f32> = vec2<f32>(_S1, _S2);
    var vertex_0 : FullscreenVertex_0;
    vertex_0.position_0 = vec4<f32>(_S1 * 2.0f - 1.0f, 1.0f - _S2 * 2.0f, 0.0f, 1.0f);
    vertex_0.uv_0 = _S3;
    return vertex_0;
}

fn compute_pixelart_uv_0( uv_1 : vec2<f32>,  texture_size_1 : vec2<f32>,  inverse_texture_size_0 : vec2<f32>) -> vec2<f32>
{
    var _S4 : vec2<f32> = vec2<f32>(1.0f);
    var _S5 : vec2<f32> = clamp((abs(dpdx(uv_1)) + abs(dpdy(uv_1))) * texture_size_1, vec2<f32>(0.00000999999974738f), _S4);
    var _S6 : vec2<f32> = vec2<f32>(0.5f);
    var _S7 : vec2<f32> = uv_1 * texture_size_1 - _S6 * _S5;
    return (floor(_S7) + _S6 + smoothstep(_S4 - _S5, _S4, fract(_S7))) * inverse_texture_size_0;
}

struct pixelOutput_0
{
    @location(0) output_0 : vec4<f32>,
};

struct pixelInput_0
{
    @location(0) uv_2 : vec2<f32>,
};

@fragment
fn fs_main( _S8 : pixelInput_0, @builtin(position) position_1 : vec4<f32>) -> pixelOutput_0
{
    var _S9 : vec2<f32>;
    var _S10 : vec2<f32>;
    var _S11 : vec2<f32>;
    var _S12 : vec3<f32>;
    var _S13 : vec3<f32>;
    var _S14 : vec3<f32>;
    var _S15 : vec3<f32>;
    var _S16 : vec3<f32>;
    var _S17 : vec3<f32>;
    var _S18 : vec3<f32>;
    var _S19 : vec3<f32>;
    var _S20 : vec3<f32>;
    var _S21 : vec2<f32> = uniforms_0.output_size_0;
    var _S22 : vec2<f32> = uniforms_0.source_size_0;
    var _S23 : vec2<f32> = uniforms_0.texture_size_0;
    var _S24 : f32 = uniforms_0.aspect_0.x / uniforms_0.aspect_0.y;
    var _S25 : f32 = uniforms_0.output_size_0.x;
    var _S26 : f32 = uniforms_0.output_size_0.y;
    var rect_size_0 : vec2<f32>;
    if((_S25 / _S26) > _S24)
    {
        rect_size_0 = vec2<f32>(_S26 * _S24, _S26);
    }
    else
    {
        rect_size_0 = vec2<f32>(_S25, _S25 / _S24);
    }
    var _S27 : vec2<f32> = _S8.uv_2 * _S21 - (_S21 - rect_size_0) * vec2<f32>(0.5f);
    var _S28 : vec2<f32> = _S27 / rect_size_0;
    var _S29 : vec2<f32> = _S28 * (_S22 / _S23);
    var _S30 : vec2<f32> = compute_pixelart_uv_0(_S29, _S23, vec2<f32>(1.0f) / _S23);
    var _S31 : vec2<f32> = vec2<f32>(0.0f);
    var _S32 : bool;
    if((any((_S27 < _S31))))
    {
        _S32 = true;
    }
    else
    {
        _S32 = (any((_S27 >= rect_size_0)));
    }
    if(_S32)
    {
        var _S33 : pixelOutput_0 = pixelOutput_0( vec4<f32>(0.0f, 0.0f, 0.0f, 1.0f) );
        return _S33;
    }
    var _S34 : vec3<f32> = vec3<f32>(0.0f);
    var cosine_0 : f32;
    var sine_0 : f32;
    var sample_x_0 : f32;
    var color_0 : vec3<f32>;
    switch(uniforms_0.scale_mode_0)
    {
    case u32(0):
        {
            color_0 = (textureSampleLevel((native_nearest_texture_0), (native_nearest_sampler_0), (_S29), (0.0f))).xyz;
            break;
        }
    case u32(1):
        {
            color_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), (_S29), (0.0f))).xyz;
            break;
        }
    case u32(2):
        {
            color_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), (_S30), (0.0f))).xyz;
            break;
        }
    case u32(3):
        {
            for(;;)
            {
                for(;;)
                {
                    var wc_0 : vec3<f32>;
                    var wb_0 : vec3<f32>;
                    for(;;)
                    {
                        const _S35 : vec2<f32> = vec2<f32>(-1.0f, -1.0f);
                        for(;;)
                        {
                            var _S36 : vec2<f32> = _S28 * _S22;
                            _S9 = _S36;
                            var _S37 : vec2<f32> = floor(_S36 + _S35);
                            if((any((_S37 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S37 >= _S22)));
                            }
                            if(_S32)
                            {
                                color_0 = _S34;
                                break;
                            }
                            color_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S37 + vec2<f32>(0.5f)) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        const _S38 : vec2<f32> = vec2<f32>(0.0f, -1.0f);
                        for(;;)
                        {
                            var _S39 : vec2<f32> = floor(_S9 + _S38);
                            if((any((_S39 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S39 >= _S22)));
                            }
                            if(_S32)
                            {
                                wb_0 = _S34;
                                break;
                            }
                            wb_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S39 + vec2<f32>(0.5f)) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        const _S40 : vec2<f32> = vec2<f32>(1.0f, -1.0f);
                        for(;;)
                        {
                            var _S41 : vec2<f32> = floor(_S9 + _S40);
                            if((any((_S41 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S41 >= _S22)));
                            }
                            if(_S32)
                            {
                                wc_0 = _S34;
                                break;
                            }
                            wc_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S41 + vec2<f32>(0.5f)) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        var _S42 : vec2<f32> = vec2<f32>(0.5f);
                        _S10 = _S42;
                        var _S43 : vec2<f32> = _S42 - (_S9 - floor(_S9));
                        _S11 = _S43;
                        var _S44 : f32 = _S43.x;
                        var _S45 : f32 = exp2(-3.0f * pow(abs(_S44 - 1.0f), 2.0f));
                        var _S46 : f32 = exp2(-3.0f * pow(abs(_S44), 2.0f));
                        var _S47 : f32 = exp2(-3.0f * pow(abs(_S44 + 1.0f), 2.0f));
                        var _S48 : vec3<f32> = vec3<f32>(_S45);
                        _S12 = _S48;
                        var _S49 : vec3<f32> = color_0 * _S48;
                        var _S50 : vec3<f32> = vec3<f32>(_S46);
                        _S13 = _S50;
                        var _S51 : vec3<f32> = _S49 + wb_0 * _S50;
                        var _S52 : vec3<f32> = vec3<f32>(_S47);
                        _S14 = _S52;
                        var _S53 : vec3<f32> = _S51 + wc_0 * _S52;
                        var _S54 : vec3<f32> = vec3<f32>((_S45 + _S46 + _S47));
                        _S15 = _S54;
                        _S16 = _S53 / _S54;
                        break;
                    }
                    for(;;)
                    {
                        var _S55 : f32 = fract(_S28.x * _S22.x);
                        if(_S55 < 0.5f)
                        {
                            cosine_0 = -1.0f;
                        }
                        else
                        {
                            cosine_0 = 0.0f;
                        }
                        var _S56 : f32 = _S55 - 0.5f - cosine_0;
                        var _S57 : vec2<f32> = vec2<f32>(cosine_0 - 1.0f, 0.0f);
                        for(;;)
                        {
                            var _S58 : vec2<f32> = floor(_S9 + _S57);
                            if((any((_S58 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S58 >= _S22)));
                            }
                            if(_S32)
                            {
                                color_0 = _S34;
                                break;
                            }
                            color_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S58 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        var _S59 : vec2<f32> = vec2<f32>(cosine_0, 0.0f);
                        for(;;)
                        {
                            var _S60 : vec2<f32> = floor(_S9 + _S59);
                            if((any((_S60 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S60 >= _S22)));
                            }
                            if(_S32)
                            {
                                wb_0 = _S34;
                                break;
                            }
                            wb_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S60 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        var _S61 : vec2<f32> = vec2<f32>(cosine_0 + 1.0f, 0.0f);
                        for(;;)
                        {
                            var _S62 : vec2<f32> = floor(_S9 + _S61);
                            if((any((_S62 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S62 >= _S22)));
                            }
                            if(_S32)
                            {
                                wc_0 = _S34;
                                break;
                            }
                            wc_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S62 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        var _S63 : vec3<f32>;
                        var _S64 : vec2<f32> = vec2<f32>(cosine_0 + 2.0f, 0.0f);
                        for(;;)
                        {
                            var _S65 : vec2<f32> = floor(_S9 + _S64);
                            if((any((_S65 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S65 >= _S22)));
                            }
                            if(_S32)
                            {
                                _S63 = _S34;
                                break;
                            }
                            _S63 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S65 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        var _S66 : f32 = _S56 - step(0.5f, _S56);
                        var _S67 : f32 = mix(_S56, 0.5f - sqrt(0.25f - _S66 * _S66) * f32((i32(sign((0.5f - _S56))))), 0.5f);
                        var coeffs_0 : vec4<f32> = max(abs(vec4<f32>(1.0f + _S67, _S67, 1.0f - _S67, 2.0f - _S67) * vec4<f32>(3.14159274101257324f)), vec4<f32>(0.00000999999974738f));
                        var coeffs_1 : vec4<f32> = vec4<f32>(2.0f) * sin(coeffs_0) * sin(coeffs_0 * vec4<f32>(0.5f)) / (coeffs_0 * coeffs_0);
                        var coeffs_2 : vec4<f32> = coeffs_1 / vec4<f32>(dot(coeffs_1, vec4<f32>(1.0f)));
                        _S17 = clamp(color_0 * vec3<f32>(coeffs_2.x) + wb_0 * vec3<f32>(coeffs_2.y) + wc_0 * vec3<f32>(coeffs_2.z) + _S63 * vec3<f32>(coeffs_2.w), min(wb_0, wc_0), max(wb_0, wc_0));
                        break;
                    }
                    for(;;)
                    {
                        const _S68 : vec2<f32> = vec2<f32>(-1.0f, 1.0f);
                        for(;;)
                        {
                            var _S69 : vec2<f32> = floor(_S9 + _S68);
                            if((any((_S69 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S69 >= _S22)));
                            }
                            if(_S32)
                            {
                                color_0 = _S34;
                                break;
                            }
                            color_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S69 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        const _S70 : vec2<f32> = vec2<f32>(0.0f, 1.0f);
                        for(;;)
                        {
                            var _S71 : vec2<f32> = floor(_S9 + _S70);
                            if((any((_S71 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S71 >= _S22)));
                            }
                            if(_S32)
                            {
                                wb_0 = _S34;
                                break;
                            }
                            wb_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S71 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        const _S72 : vec2<f32> = vec2<f32>(1.0f, 1.0f);
                        for(;;)
                        {
                            var _S73 : vec2<f32> = floor(_S9 + _S72);
                            if((any((_S73 < _S31))))
                            {
                                _S32 = true;
                            }
                            else
                            {
                                _S32 = (any((_S73 >= _S22)));
                            }
                            if(_S32)
                            {
                                wc_0 = _S34;
                                break;
                            }
                            wc_0 = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), ((_S73 + _S10) / _S22 * (_S22 / _S23)), (0.0f))).xyz;
                            break;
                        }
                        _S18 = (color_0 * _S12 + wb_0 * _S13 + wc_0 * _S14) / _S15;
                        break;
                    }
                    var _S74 : vec3<f32> = _S16 * vec3<f32>(mix(1.35000002384185791f, 1.10000002384185791f, max(_S16.x, max(_S16.y, _S16.z))));
                    var _S75 : vec3<f32> = _S17 * vec3<f32>(mix(1.35000002384185791f, 1.10000002384185791f, max(_S17.x, max(_S17.y, _S17.z))));
                    var _S76 : vec3<f32> = _S18 * vec3<f32>(mix(1.35000002384185791f, 1.10000002384185791f, max(_S18.x, max(_S18.y, _S18.z))));
                    var _S77 : vec3<f32> = vec3<f32>(0.69999998807907104f);
                    var _S78 : vec3<f32> = vec3<f32>(1.04999995231628418f);
                    var _S79 : vec3<f32> = mix(_S77, _S78, _S74);
                    var _S80 : f32 = _S11.y;
                    var _S81 : vec3<f32> = vec3<f32>((_S80 + -1.0f));
                    var _S82 : vec3<f32> = vec3<f32>(exp2(-4.0f * pow(abs(_S81.x / _S79.x), 2.0f)), exp2(-4.0f * pow(abs(_S81.y / _S79.y), 2.0f)), exp2(-4.0f * pow(abs(_S81.z / _S79.z), 2.0f)));
                    var _S83 : vec3<f32> = mix(_S77, _S78, _S75);
                    var _S84 : vec3<f32> = vec3<f32>(_S80);
                    var _S85 : vec3<f32> = vec3<f32>(exp2(-4.0f * pow(abs(_S84.x / _S83.x), 2.0f)), exp2(-4.0f * pow(abs(_S84.y / _S83.y), 2.0f)), exp2(-4.0f * pow(abs(_S84.z / _S83.z), 2.0f)));
                    var _S86 : vec3<f32> = mix(_S77, _S78, _S76);
                    var _S87 : vec3<f32> = vec3<f32>((_S80 + 1.0f));
                    var _S88 : vec3<f32> = vec3<f32>(exp2(-4.0f * pow(abs(_S87.x / _S86.x), 2.0f)), exp2(-4.0f * pow(abs(_S87.y / _S86.y), 2.0f)), exp2(-4.0f * pow(abs(_S87.z / _S86.z), 2.0f)));
                    var _S89 : vec3<f32> = _S82 + _S85 + _S88;
                    var _S90 : f32 = max(_S89.x, max(_S89.y, _S89.z));
                    if(_S90 > 1.0f)
                    {
                        var _S91 : vec3<f32> = vec3<f32>((1.0f / _S90));
                        var wb_1 : vec3<f32> = _S85 * _S91;
                        var wc_1 : vec3<f32> = _S88 * _S91;
                        color_0 = _S82 * _S91;
                        wb_0 = wb_1;
                        wc_0 = wc_1;
                    }
                    else
                    {
                        color_0 = _S82;
                        wb_0 = _S85;
                        wc_0 = _S88;
                    }
                    _S19 = _S74 * color_0 + _S75 * wb_0 + _S76 * wc_0;
                    break;
                }
                var _S92 : f32 = 1.5f * (rect_size_0.x / 640.0f);
                var _S93 : vec2<f32> = _S28 * rect_size_0 * vec2<f32>(1.00000095367431641f);
                var _S94 : f32 = _S93.x / _S92;
                var _S95 : f32 = _S93.y / _S92;
                if((fract(floor(_S95) * 0.5f)) > 0.25f)
                {
                    cosine_0 = 0.5f;
                }
                else
                {
                    cosine_0 = 0.0f;
                }
                var _S96 : f32 = fract(_S94 + cosine_0) * 3.0f;
                var _S97 : f32 = floor(_S96);
                var _S98 : f32 = 1.0f - smoothstep(0.375f, 0.75f, length(vec2<f32>(fract(_S96) - 0.5f, fract(_S95) - 0.5f)));
                var _S99 : f32 = 0.15000000596046448f * (1.0f - smoothstep(0.30000001192092896f, 1.0f, max(_S19.x, max(_S19.y, _S19.z))));
                var _S100 : f32 = 1.0f + 2.0f * _S99;
                var _S101 : f32 = 1.0f - _S99;
                if(_S97 < 0.5f)
                {
                    cosine_0 = _S100;
                }
                else
                {
                    cosine_0 = _S101;
                }
                if(_S97 > 0.5f)
                {
                    _S32 = _S97 < 1.5f;
                }
                else
                {
                    _S32 = false;
                }
                if(_S32)
                {
                    sine_0 = _S100;
                }
                else
                {
                    sine_0 = _S101;
                }
                if(_S97 > 1.5f)
                {
                    sample_x_0 = _S100;
                }
                else
                {
                    sample_x_0 = _S101;
                }
                var _S102 : vec3<f32> = vec3<f32>(cosine_0, sine_0, sample_x_0) * vec3<f32>(mix(1.0f, _S98, _S99));
                var color_1 : vec3<f32> = _S19 * _S102;
                for(;;)
                {
                    var _S103 : f32 = max(color_1.x, max(color_1.y, color_1.z));
                    var _S104 : bool = _S103 <= 0.89999997615814209f;
                    if(_S104)
                    {
                        color_0 = color_1;
                        break;
                    }
                    for(;;)
                    {
                        if(_S104)
                        {
                            cosine_0 = _S103;
                            break;
                        }
                        cosine_0 = 0.89999997615814209f + 0.10000002384185791f * (1.0f - exp(- (_S103 - 0.89999997615814209f) / 0.10000002384185791f));
                        break;
                    }
                    color_0 = color_1 * vec3<f32>((cosine_0 / _S103));
                    break;
                }
                break;
            }
            break;
        }
    case u32(4):
        {
            var _S105 : u32 = uniforms_0.composite_phase_0;
            for(;;)
            {
                var _S106 : f32 = _S22.x;
                var _S107 : f32 = _S22.y;
                var _S108 : f32 = _S28.y * _S107;
                var _S109 : f32 = cos(1.57079637050628662f);
                var _S110 : f32 = sin(1.57079637050628662f);
                var sample_x_1 : f32 = _S28.x * _S106 - 6.0f;
                var _S111 : f32 = 3.14159274101257324f * sample_x_1;
                var _S112 : f32 = sin(_S111);
                cosine_0 = cos(_S111);
                sine_0 = _S112;
                var tap_0 : i32 = i32(0);
                sample_x_0 = sample_x_1;
                var luma_0 : f32 = 0.0f;
                var chroma_u_0 : f32 = 0.0f;
                var chroma_v_0 : f32 = 0.0f;
                for(;;)
                {
                    if(tap_0 < i32(25))
                    {
                    }
                    else
                    {
                        break;
                    }
                    var _S113 : i32 = i32(floor(sample_x_0));
                    for(;;)
                    {
                        if(_S113 < i32(0))
                        {
                            _S32 = true;
                        }
                        else
                        {
                            _S32 = f32(_S113) >= _S106;
                        }
                        if(_S32)
                        {
                            color_0 = _S34;
                            break;
                        }
                        var _S114 : vec3<f32> = (textureSampleLevel((native_linear_texture_0), (native_linear_sampler_0), (vec2<f32>(f32(_S113) + 0.5f, clamp(_S108, 0.5f, _S107 - 0.5f)) / _S23), (0.0f))).xyz;
                        var _S115 : f32 = _S114.x;
                        var _S116 : f32 = _S115 * 12.92000007629394531f;
                        var _S117 : f32 = 1.0549999475479126f * pow(abs(_S115), 0.4166666567325592f) - 0.05499999970197678f;
                        var _S118 : f32;
                        if(_S115 < 0.00313080009073019f)
                        {
                            _S118 = _S116;
                        }
                        else
                        {
                            _S118 = _S117;
                        }
                        var _S119 : f32 = _S114.y;
                        var _S120 : f32 = _S119 * 12.92000007629394531f;
                        var _S121 : f32 = 1.0549999475479126f * pow(abs(_S119), 0.4166666567325592f) - 0.05499999970197678f;
                        var _S122 : f32;
                        if(_S119 < 0.00313080009073019f)
                        {
                            _S122 = _S120;
                        }
                        else
                        {
                            _S122 = _S121;
                        }
                        var _S123 : f32 = _S114.z;
                        var _S124 : f32 = _S123 * 12.92000007629394531f;
                        var _S125 : f32 = 1.0549999475479126f * pow(abs(_S123), 0.4166666567325592f) - 0.05499999970197678f;
                        var _S126 : f32;
                        if(_S123 < 0.00313080009073019f)
                        {
                            _S126 = _S124;
                        }
                        else
                        {
                            _S126 = _S125;
                        }
                        color_0 = vec3<f32>(_S118, _S122, _S126);
                        break;
                    }
                    var _S127 : f32 = dot(color_0, vec3<f32>(0.29899999499320984f, 0.58700001239776611f, 0.11400000005960464f)) + dot(color_0, vec3<f32>(-0.14712999761104584f, -0.28885999321937561f, 0.43599998950958252f)) * cosine_0 + dot(color_0, vec3<f32>(0.61500000953674316f, -0.51498997211456299f, -0.10001000016927719f)) * sine_0;
                    var _S128 : i32 = (tap_0 >> (u32(2)));
                    var _S129 : i32 = (tap_0 & (i32(3)));
                    var luma_1 : f32 = luma_0 + _S127 * uniforms_0.luma_weights_0[_S128][_S129];
                    var chroma_u_1 : f32 = chroma_u_0 + _S127 * cosine_0 * uniforms_0.chroma_weights_0[_S128][_S129];
                    var chroma_v_1 : f32 = chroma_v_0 + _S127 * sine_0 * uniforms_0.chroma_weights_0[_S128][_S129];
                    var sample_x_2 : f32 = sample_x_0 + 0.5f;
                    var _S130 : f32 = cosine_0 * _S109 - sine_0 * _S110;
                    var _S131 : f32 = sine_0 * _S109 + cosine_0 * _S110;
                    var _S132 : i32 = tap_0 + i32(1);
                    cosine_0 = _S130;
                    sine_0 = _S131;
                    tap_0 = _S132;
                    sample_x_0 = sample_x_2;
                    luma_0 = luma_1;
                    chroma_u_0 = chroma_u_1;
                    chroma_v_0 = chroma_v_1;
                }
                var _S133 : f32 = 1.57079637050628662f * f32(_S105);
                var _S134 : f32 = cos(_S133);
                var _S135 : f32 = sin(_S133);
                var _S136 : f32 = chroma_u_0 * _S134 - chroma_v_0 * _S135;
                var _S137 : f32 = chroma_u_0 * _S135 + chroma_v_0 * _S134;
                var _S138 : f32 = fract(_S108) - 0.5f;
                var _S139 : vec3<f32> = max(vec3<f32>(luma_0 + 1.13982999324798584f * _S137, luma_0 - 0.39465001225471497f * _S136 - 0.58060002326965332f * _S137, luma_0 + 2.03210997581481934f * _S136), _S34) * vec3<f32>(mix(0.55000001192092896f, 1.0f, exp2(-2.5f * (_S138 * _S138) * 4.0f)));
                var _S140 : f32 = _S139.x;
                var _S141 : f32 = _S140 / 12.92000007629394531f;
                var _S142 : f32 = pow(abs(_S140 + 0.05499999970197678f) / 1.0549999475479126f, 2.40000009536743164f);
                if(_S140 < 0.04044999927282333f)
                {
                    cosine_0 = _S141;
                }
                else
                {
                    cosine_0 = _S142;
                }
                var _S143 : f32 = _S139.y;
                var _S144 : f32 = _S143 / 12.92000007629394531f;
                var _S145 : f32 = pow(abs(_S143 + 0.05499999970197678f) / 1.0549999475479126f, 2.40000009536743164f);
                if(_S143 < 0.04044999927282333f)
                {
                    sine_0 = _S144;
                }
                else
                {
                    sine_0 = _S145;
                }
                var _S146 : f32 = _S139.z;
                var _S147 : f32 = _S146 / 12.92000007629394531f;
                var _S148 : f32 = pow(abs(_S146 + 0.05499999970197678f) / 1.0549999475479126f, 2.40000009536743164f);
                if(_S146 < 0.04044999927282333f)
                {
                    sample_x_0 = _S147;
                }
                else
                {
                    sample_x_0 = _S148;
                }
                _S20 = vec3<f32>(cosine_0, sine_0, sample_x_0);
                break;
            }
            color_0 = _S20;
            break;
        }
    default :
        {
            color_0 = _S34;
            break;
        }
    }
    var _S149 : pixelOutput_0 = pixelOutput_0( vec4<f32>(color_0, 1.0f) );
    return _S149;
}

