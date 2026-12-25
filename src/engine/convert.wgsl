// Кадр декодера (яркость и цветность отдельно) -> RGB для композитора.
struct Push {
    red: vec4<f32>,
    green: vec4<f32>,
    blue: vec4<f32>,
    crop: vec2<u32>,
    size: vec2<u32>,
}
var<immediate> push: Push;
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;
@group(0) @binding(2) var linear: sampler;
@group(0) @binding(3) var output: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= push.size) { return; }
    let at = id.xy + push.crop;
    let y = textureLoad(luma, vec2<i32>(at), 0).r;
    let half_size = vec2<f32>(textureDimensions(chroma));
    let uv = textureSampleLevel(chroma, linear, (vec2<f32>(at) + 0.5) * 0.5 / half_size, 0.0).rg;
    let yuv = vec4<f32>(y, uv, 1.0);
    let rgb = vec3<f32>(dot(push.red, yuv), dot(push.green, yuv), dot(push.blue, yuv));
    textureStore(output, vec2<i32>(id.xy), vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0));
}
