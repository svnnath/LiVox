//! The GPU compositor: draws the scene's layers, bottom to top, onto the canvas the encoder
//! converts and the preview reads back. One quad per layer through a small HLSL shader (compiled
//! at start with `D3DCompile`, from Windows' own d3dcompiler_47.dll) with straight alpha
//! blending, linear filtering, rounded corners or a circle with an anti-aliased border, mirroring,
//! a chroma key, and a blurred fill behind a picture that does not cover the canvas. A fade
//! between scenes draws a still of the last canvas over the new scene, less and less opaque.
//!
//! A [`Stage`] owns the canvas and the compositor on one graphics device; the capture of the
//! moment hands its pictures to it from its own device ([`Bridge`]), so the capture can change
//! while the encoder, which reads the canvas, goes on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA,
    D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_READ, D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11BlendState,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16_FLOAT, DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Direct3D11::D3D11_MAP_FLAG_DO_NOT_WAIT;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, IDXGIKeyedMutex, IDXGIResource};
use windows::core::{Interface, PCSTR, s};

use crate::camera::CameraFrame;
use crate::scene::{Composition, Content, Crop, DrawLayer, MotionBlur, MotionBlurMode, RectF, motion};

type Result<T> = windows::core::Result<T>;
type Size = (u32, u32);

const SHADER: &str = r#"
cbuffer Params : register(b0) {
    float4 dst;          // left, top, right, bottom in clip space
    float4 uv;           // left, top, right, bottom of the texture
    float4 rect;         // drawn width, height (pixels); blur step in uv (x, y)
    float4 shape;        // corner radius, border (pixels); opacity; blur on (1)
    float4 border_color;
    float4 key;          // key colour, 1 when keying
    float4 key_params;   // similarity, smoothness, spill; 1 when the alpha is ignored
    float4 tint;         // multiplies the colour
    float4 motion;       // motion blur: uv a low-resolution pixel of motion moves, times the strength; taps; 1 when on
    float4 motion_size;  // the picture's width, height (pixels)
    float4 motion_weights[4];
};
Texture2D picture : register(t0);
Texture2D velocity : register(t1);
SamplerState linear_sampler : register(s0);

struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float2 local : TEXCOORD1;
};

Vertex vs_main(uint id : SV_VertexID) {
    float2 corner = float2(id & 1, id >> 1);
    Vertex v;
    v.position = float4(lerp(dst.x, dst.z, corner.x), lerp(dst.y, dst.w, corner.y), 0, 1);
    v.uv = float2(lerp(uv.x, uv.z, corner.x), lerp(uv.y, uv.w, corner.y));
    v.local = corner * rect.xy;
    return v;
}

float2 chroma(float3 rgb) {
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    return float2((rgb.b - y) * 0.5389, (rgb.r - y) * 0.6350);
}

float4 ps_main(Vertex v) : SV_Target {
    float4 c;
    if (shape.w > 0) {
        float2 s = rect.zw;
        c = picture.Sample(linear_sampler, v.uv) * 0.25;
        c += (picture.Sample(linear_sampler, v.uv + float2(s.x, 0)) + picture.Sample(linear_sampler, v.uv - float2(s.x, 0))
            + picture.Sample(linear_sampler, v.uv + float2(0, s.y)) + picture.Sample(linear_sampler, v.uv - float2(0, s.y))) * 0.125;
        c += (picture.Sample(linear_sampler, v.uv + s) + picture.Sample(linear_sampler, v.uv - s)
            + picture.Sample(linear_sampler, v.uv + float2(s.x, -s.y)) + picture.Sample(linear_sampler, v.uv + float2(-s.x, s.y))) * 0.0625;
    } else if (motion.w > 0) {
        // Directional motion blur: smeared along the motion measured here (see the motion shader).
        float2 mv = velocity.SampleLevel(linear_sampler, v.uv, 0).rg * motion.xy;
        float2 pixels = mv * motion_size.xy;
        if (dot(pixels, pixels) < 0.25) {
            c = picture.Sample(linear_sampler, v.uv);
        } else {
            int taps = (int)motion.z;
            c = float4(0, 0, 0, 0);
            [loop] for (int i = 0; i < taps; i++) {
                float t = i / (float)(taps - 1) - 0.5;
                float4 w4 = motion_weights[i / 4];
                int k = i % 4;
                float w = k == 0 ? w4.x : (k == 1 ? w4.y : (k == 2 ? w4.z : w4.w));
                c += picture.SampleLevel(linear_sampler, v.uv + mv * t, 0) * w;
            }
        }
    } else {
        c = picture.Sample(linear_sampler, v.uv);
    }
    if (key_params.w > 0) {
        c.a = 1;
    }
    if (key.w > 0) {
        float distance_to_key = distance(chroma(c.rgb), chroma(key.rgb));
        float base = distance_to_key - key_params.x;
        float mask = pow(saturate(base / max(key_params.y, 0.0001)), 1.5);
        float spill = pow(saturate(base / max(key_params.z, 0.0001)), 1.5);
        float grey = dot(c.rgb, float3(0.2126, 0.7152, 0.0722));
        c.rgb = lerp(float3(grey, grey, grey), c.rgb, spill);
        c.a *= mask;
    }
    float2 half_size = rect.xy * 0.5;
    float radius = min(shape.x, min(half_size.x, half_size.y));
    float2 q = abs(v.local - half_size) - half_size + radius;
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - radius;
    if (shape.y > 0) {
        float b = smoothstep(-shape.y - 0.5, -shape.y + 0.5, d);
        c.rgb = lerp(c.rgb, border_color.rgb, b);
        c.a = lerp(c.a, border_color.a, b);
    }
    c.a *= (1 - smoothstep(-0.5, 0.5, d)) * shape.z;
    c.rgb *= tint.rgb;
    return c;
}
"#;

/// The shader's constants, as `cbuffer Params`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    dst: [f32; 4],
    uv: [f32; 4],
    rect: [f32; 4],
    shape: [f32; 4],
    border_color: [f32; 4],
    key: [f32; 4],
    key_params: [f32; 4],
    tint: [f32; 4],
    motion: [f32; 4],
    motion_size: [f32; 4],
    motion_weights: [[f32; 4]; 4],
}

/// Compiles one entry point of the shader (`vs_4_0` or `ps_4_0`).
pub fn compile(entry: PCSTR, target: PCSTR) -> std::result::Result<Vec<u8>, String> {
    compile_source(SHADER, s!("compositor.hlsl"), entry, target)
}

/// Compiles one entry point of `source`.
fn compile_source(source: &str, name: PCSTR, entry: PCSTR, target: PCSTR) -> std::result::Result<Vec<u8>, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let compiled = unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), name, None, None, entry, target, D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &mut code, Some(&mut errors))
    };
    let bytes = |blob: &ID3DBlob| unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec() };
    match (compiled, code) {
        (Ok(()), Some(code)) => Ok(bytes(&code)),
        (result, _) => {
            let message = errors.as_ref().map(|e| String::from_utf8_lossy(&bytes(e)).into_owned()).unwrap_or_default();
            Err(format!("{} {}", result.err().map(|e| e.to_string()).unwrap_or_default(), message.trim()))
        }
    }
}

/// The motion blur's passes (see `Motion`). Directional: each new picture in luma at a tenth of
/// its size (`ps_luma`, when it comes); then, once a frame is drawn, how far each patch moved
/// since the last picture, found by a diamond search, nothing where nothing changed or no patch
/// matches well (`ps_velocity`); that field smoothed in space and time, short motion dropped
/// and long motion cut short (`ps_smooth`). The capture's layer is then drawn smeared along it,
/// weighted taps either side, in the compositor's own shader (`ps_main`): no extra full-size
/// pass.
const MOTION_SHADER: &str = r#"
cbuffer Motion : register(b0) {
    float4 texel;     // source texel (u, v); low-resolution texel (u, v)
    float4 dims;      // low-resolution width, height; search radius; match threshold
    float4 tune;      // strength; taps; deadzone; longest motion (low-resolution pixels)
    float4 history;   // share of the last motion field kept
    float4 weights[4];
};
Texture2D a : register(t0);
Texture2D b : register(t1);
SamplerState linear_sampler : register(s0);

struct Full {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

Full vs_full(uint id : SV_VertexID) {
    float2 corner = float2(id & 1, id >> 1);
    Full f;
    f.position = float4(corner.x * 2 - 1, 1 - corner.y * 2, 0, 1);
    f.uv = corner;
    return f;
}

float ps_luma(Full f) : SV_Target {
    float2 o = texel.zw * 0.25;
    float3 c = a.Sample(linear_sampler, f.uv + float2(-o.x, -o.y)).rgb + a.Sample(linear_sampler, f.uv + float2(o.x, -o.y)).rgb
        + a.Sample(linear_sampler, f.uv + float2(-o.x, o.y)).rgb + a.Sample(linear_sampler, f.uv + float2(o.x, o.y)).rgb;
    return dot(c * 0.25, float3(0.2126, 0.7152, 0.0722));
}

// The 3 x 3 neighbourhood of `uv` in four bilinear reads (each the mean of 2 x 2 texels).
float4 patch_of(Texture2D t, float2 uv) {
    float2 h = texel.zw * 0.5;
    return float4(t.SampleLevel(linear_sampler, uv + float2(-h.x, -h.y), 0).r, t.SampleLevel(linear_sampler, uv + float2(h.x, -h.y), 0).r,
        t.SampleLevel(linear_sampler, uv + float2(-h.x, h.y), 0).r, t.SampleLevel(linear_sampler, uv + float2(h.x, h.y), 0).r);
}

// Mean difference of the patch now and the last picture's moved back by d (low-resolution pixels).
float patch_cost(float4 now, float2 uv, float2 d) {
    float4 diff = abs(now - patch_of(a, uv - d * texel.zw));
    return (diff.x + diff.y + diff.z + diff.w) * 0.25;
}

static const float2 LARGE_DIAMOND[8] = { float2(2, 0), float2(-2, 0), float2(0, 2), float2(0, -2), float2(1, 1), float2(-1, 1), float2(1, -1), float2(-1, -1) };
static const float2 SMALL_DIAMOND[4] = { float2(1, 0), float2(-1, 0), float2(0, 1), float2(0, -1) };

// How far the patch here moved since the last picture: a diamond search (twice the large
// diamond, then the small one: 21 places at most, reaching the search radius) instead of every
// place within it.
float2 ps_velocity(Full f) : SV_Target {
    float r = dims.z;
    float4 now = patch_of(b, f.uv);
    float still = patch_cost(now, f.uv, float2(0, 0));
    // Nothing changed here (a HUD, a still part of the screen): no motion, nothing more to read.
    if (still < 0.004) {
        return float2(0, 0);
    }
    float best = still;
    float best_ranked = still;
    float2 found = float2(0, 0);
    [unroll] for (int step = 0; step < 3; step++) {
        float2 centre = found;
        int count = step < 2 ? 8 : 4;
        [unroll] for (int i = 0; i < 8; i++) {
            if (i < count) {
                float2 d = clamp(centre + (step < 2 ? LARGE_DIAMOND[i] : SMALL_DIAMOND[i % 4]), -r, r);
                float cost = patch_cost(now, f.uv, d);
                // Shorter moves win ties: flat areas, which match anywhere, stay still.
                float ranked = cost + 0.004 * length(d);
                if (ranked < best_ranked) {
                    best_ranked = ranked;
                    best = cost;
                    found = d;
                }
            }
        }
    }
    // Nothing like it in the last picture (a scene cut, something new), or not clearly better
    // than staying still: no motion.
    if (best > dims.w || still - best < 0.01) {
        return float2(0, 0);
    }
    return found;
}

float2 ps_smooth(Full f) : SV_Target {
    int2 p = int2(f.position.xy);
    int2 last = int2(dims.xy) - 1;
    float2 sum = float2(0, 0);
    float total = 0;
    [unroll] for (int y = -1; y <= 1; y++) {
        [unroll] for (int x = -1; x <= 1; x++) {
            float w = (x == 0 ? 2.0 : 1.0) * (y == 0 ? 2.0 : 1.0);
            sum += a.Load(int3(clamp(p + int2(x, y), int2(0, 0), last), 0)).rg * w;
            total += w;
        }
    }
    float2 v = lerp(sum / total, b.Load(int3(p, 0)).rg, history.x);
    float len = length(v);
    float kept = clamp(len - tune.z, 0, tune.w);
    return len > 1e-6 ? v * (kept / len) : float2(0, 0);
}

"#;

/// The motion shader's entry points, as (entry, target).
const MOTION_ENTRIES: [(PCSTR, PCSTR); 4] =
    [(s!("vs_full"), s!("vs_4_0")), (s!("ps_luma"), s!("ps_4_0")), (s!("ps_velocity"), s!("ps_4_0")), (s!("ps_smooth"), s!("ps_4_0"))];

/// Compiles one entry point of the motion shader.
pub fn compile_motion(entry: PCSTR, target: PCSTR) -> std::result::Result<Vec<u8>, String> {
    compile_source(MOTION_SHADER, s!("motion.hlsl"), entry, target)
}

/// The compiled motion shader, every entry point of `MOTION_ENTRIES` in order. `D3DCompile` of
/// it takes seconds on an older CPU (the unrolled diamond search): done once per process, ahead
/// of time where it can be (`prewarm_motion_shaders`), never while a recording's clock runs.
pub struct MotionBytecode {
    code: [Vec<u8>; MOTION_ENTRIES.len()],
}

static MOTION_BYTECODE: OnceLock<std::result::Result<MotionBytecode, String>> = OnceLock::new();
/// How many times the motion shader was compiled (once, whatever asks for it).
static MOTION_COMPILES: AtomicUsize = AtomicUsize::new(0);
static MOTION_PREWARM: AtomicBool = AtomicBool::new(false);

/// The motion shader's bytecode, compiled now if nothing compiled it yet (another thread
/// compiling it is waited for).
pub fn motion_bytecode() -> &'static std::result::Result<MotionBytecode, String> {
    MOTION_BYTECODE.get_or_init(|| {
        MOTION_COMPILES.fetch_add(1, Ordering::Relaxed);
        let mut code: [Vec<u8>; MOTION_ENTRIES.len()] = Default::default();
        for (slot, &(entry, target)) in code.iter_mut().zip(MOTION_ENTRIES.iter()) {
            *slot = compile_motion(entry, target)?;
        }
        Ok(MotionBytecode { code })
    })
}

/// Compiles the motion shader on a thread of its own, once per process: called as soon as a
/// scene turns motion blur on, so the first picture of a recording has nothing to wait for.
pub fn prewarm_motion_shaders() {
    if MOTION_PREWARM.swap(true, Ordering::AcqRel) || MOTION_BYTECODE.get().is_some() {
        return;
    }
    let spawned = std::thread::Builder::new().name("motion-shaders".into()).spawn(|| {
        let _ = motion_bytecode();
    });
    if spawned.is_err() {
        // No thread: compiled when first drawn, as before.
        MOTION_PREWARM.store(false, Ordering::Release);
    }
}

/// The compositor's own shader compiled: (vertex, pixel).
type MainBytecode = std::result::Result<(Vec<u8>, Vec<u8>), String>;

/// The compositor's own shader, compiled once per process.
fn main_bytecode() -> &'static MainBytecode {
    static MAIN: OnceLock<MainBytecode> = OnceLock::new();
    MAIN.get_or_init(|| Ok((compile(s!("vs_main"), s!("vs_4_0"))?, compile(s!("ps_main"), s!("ps_4_0"))?)))
}

/// The motion shader's constants, as `cbuffer Motion`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MotionParams {
    texel: [f32; 4],
    dims: [f32; 4],
    tune: [f32; 4],
    history: [f32; 4],
    weights: [[f32; 4]; 4],
}

/// The motion shader on the GPU, made as soon as a scene's motion blur is drawn (the composition
/// or an output turning it on), before the capture's first picture where it can be.
struct MotionShaders {
    vs: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    velocity: ID3D11PixelShader,
    smooth: ID3D11PixelShader,
    constants: ID3D11Buffer,
}

impl MotionShaders {
    fn new(device: &ID3D11Device) -> std::result::Result<Self, String> {
        let code = &motion_bytecode().as_ref().map_err(Clone::clone)?.code;
        let make = || -> Result<Self> {
            let mut vs = None;
            let mut ps: [Option<ID3D11PixelShader>; 3] = Default::default();
            let mut constants = None;
            unsafe {
                device.CreateVertexShader(&code[0], None, Some(&mut vs))?;
                for (slot, bytes) in ps.iter_mut().zip(&code[1..]) {
                    device.CreatePixelShader(bytes, None, Some(slot))?;
                }
                let cb = D3D11_BUFFER_DESC { ByteWidth: size_of::<MotionParams>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
                device.CreateBuffer(&cb, None, Some(&mut constants))?;
            }
            let [luma, velocity, smooth] = ps.map(|p| p.expect("pixel shader"));
            Ok(Self { vs: vs.expect("vertex shader"), luma, velocity, smooth, constants: constants.expect("constant buffer") })
        };
        make().map_err(|e| e.to_string())
    }
}

/// What tells one motion blur's textures from another's: the capture's size and format, the
/// mode, and (Frame Blend) the pictures kept.
#[derive(Clone, Copy, PartialEq)]
struct MotionKey {
    size: Size,
    format: DXGI_FORMAT,
    mode: MotionBlurMode,
    frames: u8,
}

enum MotionPasses {
    Directional {
        /// The last two pictures in luma at low resolution, made as they come: `luma[newest]`
        /// is the newest.
        luma: [Target; 2],
        newest: usize,
        /// Pictures in `luma` (0 to 2).
        seen: u8,
        /// A new pair to measure and blur, once a frame is drawn (not for each picture that
        /// comes: one the encoder never takes costs only its luma).
        pending: bool,
        velocity: Target,
        /// The smoothed motion field, this one and the last.
        smooth: [Target; 2],
        smooth_current: usize,
        has_smooth: bool,
    },
    FrameBlend {
        /// The last pictures; `ring[head]` was written last.
        ring: Vec<Target>,
        head: usize,
        filled: usize,
        /// Pictures arrived since the average was made.
        pending: bool,
    },
}

/// The capture's motion blur: its textures (made when first needed, let go when it is off or
/// the capture changes size) and what the layer draws instead of the capture.
struct Motion {
    key: MotionKey,
    passes: MotionPasses,
    /// Frame Blend: the averaged picture, the capture's size (Directional blurs as the layer is
    /// drawn).
    out: Option<Target>,
    /// The blur is ready to draw (`out`, or the motion field).
    ready: bool,
    /// When the last capture picture came.
    last_picture: Instant,
    /// No picture came for a while: the sharp one is shown, so a still screen is not left smeared.
    settled: bool,
}

/// The motion field to draw the capture's layer smeared along, and the layer shader's `motion`,
/// `motion_size` and `motion_weights`.
type DirectionalDraw = (ID3D11ShaderResourceView, [f32; 4], [f32; 4], [[f32; 4]; 4]);

/// Without a new picture for this long, the capture is shown sharp.
const MOTION_SETTLE: Duration = Duration::from_millis(80);

/// The pictures a capture faster than the recording is asked for, at most (Frame Blend).
pub const FRAME_BLEND_MAX_FPS: u32 = 240;

/// A picture on the GPU, ready to be drawn.
struct Layer {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: Size,
}

/// A texture that can be drawn into and drawn from.
struct Target {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    view: ID3D11ShaderResourceView,
    size: Size,
}

fn texture_desc((w, h): Size, format: DXGI_FORMAT, bind: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

fn layer(device: &ID3D11Device, size: Size, format: DXGI_FORMAT, data: Option<(&[u8], u32)>) -> Result<Layer> {
    let desc = texture_desc(size, format, D3D11_BIND_SHADER_RESOURCE.0 as u32);
    let init = data.map(|(bytes, pitch)| D3D11_SUBRESOURCE_DATA { pSysMem: bytes.as_ptr().cast(), SysMemPitch: pitch, SysMemSlicePitch: 0 });
    let mut texture = None;
    let mut view = None;
    unsafe {
        device.CreateTexture2D(&desc, init.as_ref().map(|d| d as *const _), Some(&mut texture))?;
        let texture = texture.as_ref().expect("CreateTexture2D returned no texture");
        device.CreateShaderResourceView(texture, None, Some(&mut view))?;
    }
    Ok(Layer { texture: texture.expect("texture"), view: view.expect("CreateShaderResourceView returned no view"), size })
}

fn target(device: &ID3D11Device, size: Size) -> Result<Target> {
    target_of(device, size, DXGI_FORMAT_B8G8R8A8_UNORM)
}

fn target_of(device: &ID3D11Device, size: Size, format: DXGI_FORMAT) -> Result<Target> {
    let desc = texture_desc(size, format, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32);
    let (mut texture, mut rtv, mut view) = (None, None, None);
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.as_ref().expect("CreateTexture2D returned no texture");
        device.CreateRenderTargetView(texture, None, Some(&mut rtv))?;
        device.CreateShaderResourceView(texture, None, Some(&mut view))?;
    }
    Ok(Target { texture: texture.expect("texture"), rtv: rtv.expect("view"), view: view.expect("view"), size })
}

/// The preview picture made on the GPU: the canvas scaled down (in halves, then to its size) into
/// an RGBA target, copied into one of two staging textures in turn, read back once the copy is
/// done. The CPU only copies its rows.
struct Preview {
    target: Target,
    /// Halves of the canvas between it and the preview, largest first.
    steps: Vec<Target>,
    staging: [ID3D11Texture2D; 2],
    /// The staging texture copied into last and not read yet.
    pending: Option<usize>,
    next: usize,
}

/// A preview picture asked for with `queue_preview`.
pub enum PreviewRead {
    /// RGBA rows, packed, and the size.
    Ready(Vec<u8>, [usize; 2]),
    /// The GPU has not finished it yet.
    Busy,
    /// None was asked for.
    Nothing,
}

/// The preview's size for a canvas drawn `width` pixels wide: at most the canvas, at least 64.
fn preview_size((w, h): Size, width: usize) -> Size {
    let pw = (width as u32).clamp(64.min(w), w.max(1));
    (pw, (h as u64 * pw as u64 / w.max(1) as u64).max(1) as u32)
}

pub struct Compositor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    constants: ID3D11Buffer,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    canvas: Target,
    capture: Option<Layer>,
    camera: Option<Layer>,
    bitmaps: HashMap<u64, Layer>,
    /// The canvas as it was when a fade started.
    previous: Option<Target>,
    /// Small targets for the blurred fill.
    blur: Option<(Target, Target)>,
    fade: Option<(Instant, Duration)>,
    composition: Composition,
    dirty: bool,
    preview: Option<Preview>,
    /// The capture's motion blur, while it is on.
    motion: Option<Motion>,
    motion_shaders: Option<MotionShaders>,
    /// A recording, the replay buffer or a stream draws on this canvas (motion blur set to
    /// "only while recording" shows).
    output_active: bool,
}

impl Compositor {
    pub fn new(device: &ID3D11Device, canvas: Size) -> std::result::Result<Self, String> {
        let (vs_code, ps_code) = main_bytecode().as_ref().map_err(Clone::clone)?;
        let make = || -> Result<Self> {
            let (mut vs, mut ps, mut constants, mut blend, mut sampler, mut raster) = (None, None, None, None, None, None);
            unsafe {
                device.CreateVertexShader(vs_code, None, Some(&mut vs))?;
                device.CreatePixelShader(ps_code, None, Some(&mut ps))?;
                let cb = D3D11_BUFFER_DESC { ByteWidth: size_of::<Params>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
                device.CreateBuffer(&cb, None, Some(&mut constants))?;
                // Straight alpha: the colour by its alpha over what is there.
                let mut blend_desc = D3D11_BLEND_DESC::default();
                blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: true.into(),
                    SrcBlend: D3D11_BLEND_SRC_ALPHA,
                    DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ONE,
                    DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
                device.CreateBlendState(&blend_desc, Some(&mut blend))?;
                let sampler_desc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;
                let raster_desc = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
                device.CreateRasterizerState(&raster_desc, Some(&mut raster))?;
                // Several threads draw on this device (capture, camera, encoder, preview).
                let _ = device.GetImmediateContext()?.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            }
            Ok(Self {
                device: device.clone(),
                context: unsafe { device.GetImmediateContext()? },
                vs: vs.expect("vertex shader"),
                ps: ps.expect("pixel shader"),
                constants: constants.expect("constant buffer"),
                blend: blend.expect("blend state"),
                sampler: sampler.expect("sampler"),
                raster: raster.expect("rasterizer"),
                canvas: target(device, canvas)?,
                capture: None,
                camera: None,
                bitmaps: HashMap::new(),
                previous: None,
                blur: None,
                fade: None,
                composition: Composition { canvas, layers: Vec::new() },
                dirty: true,
                preview: None,
                motion: None,
                motion_shaders: None,
                output_active: false,
            })
        };
        make().map_err(|e| e.to_string())
    }

    pub fn canvas(&self) -> &ID3D11Texture2D {
        &self.canvas.texture
    }

    #[cfg(test)]
    pub fn capture_size(&self) -> Option<Size> {
        self.capture.as_ref().map(|c| c.size)
    }

    /// The texture a `size` capture picture of `format` is copied into, made again when either
    /// changes.
    fn capture_texture(&mut self, size: Size, format: DXGI_FORMAT) -> Result<&ID3D11Texture2D> {
        let same = self.capture.as_ref().is_some_and(|c| {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { c.texture.GetDesc(&mut desc) };
            c.size == size && desc.Format == format
        });
        if !same {
            self.capture = Some(layer(&self.device, size, format, None)?);
        }
        self.dirty = true;
        Ok(&self.capture.as_ref().expect("set above").texture)
    }

    /// A capture picture on this compositor's device.
    pub fn set_capture(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        let texture = self.capture_texture((desc.Width, desc.Height), desc.Format)?.clone();
        unsafe { self.context.CopyResource(&texture, source) };
        self.capture_arrived();
        Ok(())
    }

    /// A capture picture read back from another graphics card: BGRA rows `pitch` bytes apart.
    pub fn upload_capture(&mut self, size: Size, bgra: &[u8], pitch: u32) -> Result<()> {
        let texture = self.capture_texture(size, DXGI_FORMAT_B8G8R8A8_UNORM)?.clone();
        unsafe { self.context.UpdateSubresource(&texture, 0, None, bgra.as_ptr().cast(), pitch, 0) };
        self.capture_arrived();
        Ok(())
    }

    pub fn clear_capture(&mut self) {
        self.capture = None;
        self.motion = None;
        self.dirty = true;
    }

    /// The newest webcam picture (top-down BGRA).
    pub fn set_camera(&mut self, frame: &CameraFrame) -> Result<()> {
        let size = (frame.width, frame.height);
        if frame.width == 0 || frame.height == 0 || frame.bgra.len() < (frame.width * frame.height * 4) as usize {
            return Ok(());
        }
        match &self.camera {
            Some(c) if c.size == size => unsafe { self.context.UpdateSubresource(&c.texture, 0, None, frame.bgra.as_ptr().cast(), frame.width * 4, 0) },
            _ => self.camera = Some(layer(&self.device, size, DXGI_FORMAT_B8G8R8A8_UNORM, Some((&frame.bgra, frame.width * 4)))?),
        }
        self.dirty = true;
        Ok(())
    }

    pub fn clear_camera(&mut self) {
        self.camera = None;
        self.dirty = true;
    }

    /// The textures of the capture and webcam pictures shown now, to show on another canvas.
    pub fn pictures(&self) -> (Option<ID3D11Texture2D>, Option<ID3D11Texture2D>) {
        (self.capture.as_ref().map(|c| c.texture.clone()), self.camera.as_ref().map(|c| c.texture.clone()))
    }

    /// A webcam picture already on this compositor's device (another canvas's).
    fn set_camera_texture(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        if self.camera.as_ref().is_none_or(|c| c.size != size) {
            self.camera = Some(layer(&self.device, size, desc.Format, None)?);
        }
        let texture = &self.camera.as_ref().expect("set above").texture;
        unsafe { self.context.CopyResource(texture, source) };
        self.dirty = true;
        Ok(())
    }

    /// What to draw from now on. The pictures of images and texts new to it go to the GPU now;
    /// those no longer drawn are let go.
    pub fn set_composition(&mut self, composition: Composition) -> Result<()> {
        for l in &composition.layers {
            if let Content::Bitmap(b) = &l.content
                && !self.bitmaps.contains_key(&b.id)
            {
                self.bitmaps.insert(b.id, layer(&self.device, (b.width, b.height), DXGI_FORMAT_R8G8B8A8_UNORM, Some((&b.rgba, b.width * 4)))?);
            }
        }
        let used: Vec<u64> = composition.layers.iter().filter_map(|l| if let Content::Bitmap(b) = &l.content { Some(b.id) } else { None }).collect();
        self.bitmaps.retain(|id, _| used.contains(id));
        self.composition = composition;
        self.dirty = true;
        if self.composition.motion_blur().is_some() {
            // On, if maybe only while recording: compiled now, in the background.
            prewarm_motion_shaders();
        }
        if self.motion_wanted().is_none() {
            self.motion = None;
        } else {
            self.warm_motion();
        }
        Ok(())
    }

    /// Moves the webcam (dragged on the preview), before the next composition says so.
    pub fn set_webcam_place(&mut self, place: crate::camera::Place) {
        for l in &mut self.composition.layers {
            if l.content == Content::Camera && matches!(l.frame, crate::scene::Frame::Webcam(_)) {
                l.frame = crate::scene::Frame::Webcam(place);
                self.dirty = true;
            }
        }
    }

    /// Keeps the canvas as it is now, to fade from it to what is drawn next over `duration`.
    pub fn start_fade(&mut self, duration: Duration) -> Result<()> {
        if self.previous.as_ref().is_none_or(|p| p.size != self.canvas.size) {
            self.previous = Some(target(&self.device, self.canvas.size)?);
        }
        let previous = self.previous.as_ref().expect("set above");
        unsafe { self.context.CopyResource(&previous.texture, &self.canvas.texture) };
        // Another scene: the last pictures are not motion.
        self.reset_motion_history();
        self.fade = Some((Instant::now(), duration));
        self.dirty = true;
        Ok(())
    }

    /// Whether a fade is going on.
    pub fn fading(&self) -> bool {
        self.fade.is_some()
    }

    /// Draws the canvas again if anything changed since (or a fade goes on); whether it did.
    pub fn compose(&mut self) -> Result<bool> {
        self.compose_at(Instant::now())
    }

    fn compose_at(&mut self, now: Instant) -> Result<bool> {
        if self.settle_motion(now) {
            self.dirty = true;
        }
        if !self.dirty && self.fade.is_none() {
            return Ok(false);
        }
        // The motion blur of the newest picture, made once for all that came since: the
        // Directional passes, or the average of the last pictures (Frame Blend).
        if let Err(e) = self.directional_blur().and_then(|_| self.blend_frames()) {
            self.motion = None;
            return Err(e);
        }
        let ctx = self.context.clone();
        let canvas = self.canvas.size;
        unsafe {
            self.bind_pipeline();
            self.bind_target(&self.canvas.rtv.clone(), canvas);
            ctx.ClearRenderTargetView(&self.canvas.rtv, &[0.0, 0.0, 0.0, 1.0]);
        }
        let layers = self.composition.layers.clone();
        for l in &layers {
            let Some((view, size)) = self.view_of(&l.content) else { continue };
            let crop = l.effective_crop(size);
            let placed = l.placed(canvas, size, crop);
            if l.blur_fill {
                self.draw_blurred_fill(&view, size, crop)?;
            }
            let chroma = l.chroma.map(|k| ([k.color[0] as f32 / 255.0, k.color[1] as f32 / 255.0, k.color[2] as f32 / 255.0, 1.0], [k.similarity.clamp(0.0, 1.0), k.smoothness.clamp(0.0, 1.0), k.spill.clamp(0.0, 1.0)]));
            let directional = if l.content == Content::Capture { self.directional_draw() } else { None };
            let (motion, motion_size, motion_weights) = directional.as_ref().map_or(([0.0; 4], [0.0; 4], [[0.0; 4]; 4]), |d| (d.1, d.2, d.3));
            if let Some((field, ..)) = &directional {
                unsafe { self.context.PSSetShaderResources(1, Some(&[Some(field.clone())])) };
            }
            let params = Params {
                motion,
                motion_size,
                motion_weights,
                shape: [l.radius_px(placed.dst), l.border.max(0.0), l.opacity.clamp(0.0, 1.0), 0.0],
                border_color: [l.border_color[0] as f32 / 255.0, l.border_color[1] as f32 / 255.0, l.border_color[2] as f32 / 255.0, 1.0],
                key: chroma.map_or([0.0; 4], |c| c.0),
                key_params: { let p = chroma.map_or([0.0; 3], |c| c.1); [p[0], p[1], p[2], if l.opaque { 1.0 } else { 0.0 }] },
                tint: [1.0; 4],
                ..Params::default()
            };
            self.draw(&view, canvas, placed.dst, placed.uv, params);
            if directional.is_some() {
                unsafe { self.context.PSSetShaderResources(1, Some(&[None])) };
            }
        }
        if let Some((start, duration)) = self.fade {
            let t = now.duration_since(start).as_secs_f32() / duration.as_secs_f32().max(1e-3);
            match &self.previous {
                Some(previous) if t < 1.0 => {
                    let view = previous.view.clone();
                    let full = RectF { x: 0.0, y: 0.0, w: canvas.0 as f32, h: canvas.1 as f32 };
                    let params = Params { shape: [0.0, 0.0, 1.0 - t, 0.0], key_params: [0.0, 0.0, 0.0, 1.0], tint: [1.0; 4], ..Params::default() };
                    self.draw(&view, canvas, full, [0.0, 0.0, 1.0, 1.0], params);
                }
                _ => self.fade = None,
            }
        }
        unsafe {
            // Nothing stays bound that the encoder or the next capture copy writes to.
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetRenderTargets(None, None);
        }
        self.dirty = false;
        Ok(true)
    }

    /// The shader, its constants, sampler, blending and rasterizer, for drawing quads.
    unsafe fn bind_pipeline(&self) {
        let ctx = &self.context;
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.OMSetBlendState(&self.blend, None, u32::MAX);
            ctx.RSSetState(&self.raster);
        }
    }

    fn view_of(&self, content: &Content) -> Option<(ID3D11ShaderResourceView, Size)> {
        let l = match content {
            Content::Capture => {
                let capture = self.capture.as_ref()?;
                if let Some(out) = self.motion.as_ref().filter(|m| m.ready && !m.settled).and_then(|m| m.out.as_ref()) {
                    return Some((out.view.clone(), capture.size));
                }
                capture
            }
            Content::Camera => self.camera.as_ref()?,
            Content::Bitmap(b) => self.bitmaps.get(&b.id)?,
        };
        Some((l.view.clone(), l.size))
    }

    unsafe fn bind_target(&self, rtv: &ID3D11RenderTargetView, (w, h): Size) {
        let viewport = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
        unsafe {
            self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.RSSetViewports(Some(&[viewport]));
        }
    }

    /// One quad of `view` at `dst` (pixels of a `target`-sized target), `uv` of it.
    fn draw(&self, view: &ID3D11ShaderResourceView, target: Size, dst: RectF, uv: [f32; 4], mut params: Params) {
        let (tw, th) = (target.0 as f32, target.1 as f32);
        params.dst = [dst.x / tw * 2.0 - 1.0, 1.0 - dst.y / th * 2.0, (dst.x + dst.w) / tw * 2.0 - 1.0, 1.0 - (dst.y + dst.h) / th * 2.0];
        params.uv = uv;
        params.rect[0] = dst.w;
        params.rect[1] = dst.h;
        unsafe {
            self.context.UpdateSubresource(&self.constants, 0, None, (&raw const params).cast(), 0, 0);
            self.context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            self.context.Draw(4, 0);
        }
    }

    /// A blurred copy of the picture filling the whole canvas (Fit + Blur on a vertical canvas):
    /// drawn small, blurred twice, and stretched back over the canvas a little darker.
    fn draw_blurred_fill(&mut self, view: &ID3D11ShaderResourceView, size: Size, crop: Crop) -> Result<()> {
        let canvas = self.canvas.size;
        let small = ((canvas.0 / 10).max(2), (canvas.1 / 10).max(2));
        if self.blur.as_ref().is_none_or(|(a, _)| a.size != small) {
            self.blur = Some((target(&self.device, small)?, target(&self.device, small)?));
        }
        let (a, b) = self.blur.as_ref().map(|(a, b)| ((a.rtv.clone(), a.view.clone()), (b.rtv.clone(), b.view.clone()))).expect("set above");
        let all = |s: Size| RectF { x: 0.0, y: 0.0, w: s.0 as f32, h: s.1 as f32 };
        let fill = DrawLayer {
            frame: crate::scene::Frame::Box { rect: crate::scene::Transform::default(), fit: crate::scene::Fit::Fill, upscale: true },
            ..crate::scene::Composition::capture_only((1, 1), None, false, None).layers[0].clone()
        };
        let placed = fill.placed(small, size, crop);
        let blur = |step: [f32; 2], tint: f32| Params { rect: [0.0, 0.0, step[0], step[1]], shape: [0.0, 0.0, 1.0, 1.0], key_params: [0.0, 0.0, 0.0, 1.0], tint: [tint, tint, tint, 1.0], ..Params::default() };
        let uv_per_pixel = [(placed.uv[2] - placed.uv[0]).abs() / small.0 as f32, (placed.uv[3] - placed.uv[1]).abs() / small.1 as f32];
        let texel = [1.5 / small.0 as f32, 1.5 / small.1 as f32];
        unsafe {
            self.bind_target(&a.0, small);
            self.draw(view, small, all(small), placed.uv, blur(uv_per_pixel, 1.0));
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.bind_target(&b.0, small);
            self.draw(&a.1, small, all(small), [0.0, 0.0, 1.0, 1.0], blur(texel, 1.0));
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.bind_target(&self.canvas.rtv.clone(), canvas);
            self.draw(&b.1, canvas, all(canvas), [0.0, 0.0, 1.0, 1.0], blur(texel, 0.7));
        }
        Ok(())
    }

    /// Whether an output (recording, replay buffer, stream) draws on this canvas.
    pub fn set_output_active(&mut self, active: bool) {
        if self.output_active != active {
            self.output_active = active;
            if self.motion_wanted().is_none() {
                self.motion = None;
            } else {
                self.warm_motion();
            }
            self.dirty = true;
        }
    }

    /// The capture's motion blur, if it is drawn now.
    fn motion_wanted(&self) -> Option<MotionBlur> {
        self.composition.motion_blur().filter(|m| m.active(self.output_active))
    }

    #[cfg(test)]
    fn motion_allocated(&self) -> bool {
        self.motion.is_some()
    }

    /// Forgets the last pictures (a scene cut): the next one starts again without blur.
    fn reset_motion_history(&mut self) {
        if let Some(m) = &mut self.motion {
            m.ready = false;
            match &mut m.passes {
                MotionPasses::Directional { seen, pending, has_smooth, .. } => (*seen, *pending, *has_smooth) = (0, false, false),
                MotionPasses::FrameBlend { filled, pending, .. } => (*filled, *pending) = (0, false),
            }
        }
    }

    /// No picture came for a while: the sharp one is shown from now on (true: draw again).
    fn settle_motion(&mut self, now: Instant) -> bool {
        match &mut self.motion {
            Some(m) if m.ready && !m.settled && now.duration_since(m.last_picture) >= MOTION_SETTLE => {
                m.settled = true;
                true
            }
            _ => false,
        }
    }

    /// Whether the canvas should be drawn again for a still capture to show sharp.
    pub fn motion_settle_due(&self) -> bool {
        self.motion.as_ref().is_some_and(|m| m.ready && !m.settled && m.last_picture.elapsed() >= MOTION_SETTLE)
    }

    /// A new capture picture was copied into `capture`: the motion blur's passes for it. A
    /// failure turns the effect off for this picture (it is drawn sharp).
    fn capture_arrived(&mut self) {
        if self.prepare_motion().is_err() {
            self.motion = None;
        }
    }

    /// What the motion blur's textures for the capture of now would be, if it is drawn.
    fn motion_key(&self, settings: &MotionBlur) -> Option<MotionKey> {
        let capture = self.capture.as_ref()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { capture.texture.GetDesc(&mut desc) };
        Some(MotionKey {
            size: capture.size,
            format: desc.Format,
            mode: settings.mode,
            frames: if settings.mode == MotionBlurMode::FrameBlend { settings.samples } else { 0 },
        })
    }

    /// The motion shader on this device, made now if it is not yet, and drawn once.
    fn ensure_motion_shaders(&mut self) -> Result<()> {
        if self.motion_shaders.is_none() {
            self.motion_shaders = Some(MotionShaders::new(&self.device).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?);
            // Not needed to draw: a failure here shows when it is drawn for real.
            let _ = self.warm_motion_gpu();
        }
        Ok(())
    }

    /// Each motion pass drawn once into tiny targets of its real formats: graphics drivers turn
    /// a shader into the card's own code when it is first drawn, which for the unrolled search
    /// can take a while, and would otherwise happen on a recording's first frame.
    fn warm_motion_gpu(&self) -> Result<()> {
        let Some(shaders) = self.motion_shaders.as_ref() else { return Ok(()) };
        let (luma_ps, velocity_ps, smooth_ps) = (shaders.luma.clone(), shaders.velocity.clone(), shaders.smooth.clone());
        let tiny = (4, 4);
        let luma = target_of(&self.device, tiny, DXGI_FORMAT_R16_FLOAT)?;
        let field = target_of(&self.device, tiny, DXGI_FORMAT_R16G16_FLOAT)?;
        let smooth = target_of(&self.device, tiny, DXGI_FORMAT_R16G16_FLOAT)?;
        let params = Self::directional_params(tiny, tiny, MotionBlur { enabled: true, ..MotionBlur::default() }, false);
        self.bind_motion_pipeline();
        self.motion_pass(&luma_ps, [Some(self.canvas.view.clone()), None], &luma, &params);
        self.motion_pass(&velocity_ps, [Some(luma.view.clone()), Some(luma.view.clone())], &field, &params);
        self.motion_pass(&smooth_ps, [Some(field.view.clone()), Some(field.view.clone())], &smooth, &params);
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.context.Flush();
        }
        Ok(())
    }

    /// The motion blur's textures for `key`, made (again) if they are not those.
    fn ensure_motion(&mut self, key: MotionKey) -> Result<()> {
        if self.motion.as_ref().is_none_or(|m| m.key != key) {
            // Made again (or first): the textures of another size, mode or length go.
            self.motion = None;
            self.motion = Some(self.new_motion(key)?);
        }
        Ok(())
    }

    /// Motion blur was just turned on (by the composition, or an output starting): its shader,
    /// and its textures if a capture is there, are made now, not when the next picture comes,
    /// which may be a recording's first. Failing leaves it to `prepare_motion` (drawn sharp).
    fn warm_motion(&mut self) {
        prewarm_motion_shaders();
        let Some(settings) = self.motion_wanted() else { return };
        if self.ensure_motion_shaders().is_err() {
            return;
        }
        if let Some(key) = self.motion_key(&settings)
            && self.ensure_motion(key).is_err()
        {
            self.motion = None;
        }
    }

    fn prepare_motion(&mut self) -> Result<()> {
        let Some(settings) = self.motion_wanted() else {
            self.motion = None;
            return Ok(());
        };
        let Some(key) = self.motion_key(&settings) else { return Ok(()) };
        self.ensure_motion_shaders()?;
        self.ensure_motion(key)?;
        let Some(capture) = self.capture.as_ref() else { return Ok(()) };
        let now = Instant::now();
        let capture_view = capture.view.clone();
        let m = self.motion.as_mut().expect("set above");
        (m.last_picture, m.settled) = (now, false);
        match &mut m.passes {
            MotionPasses::FrameBlend { ring, head, filled, pending } => {
                *head = (*head + 1) % ring.len();
                *filled = (*filled + 1).min(ring.len());
                *pending = true;
                unsafe { self.context.CopyResource(&ring[*head].texture, &capture.texture) };
            }
            MotionPasses::Directional { .. } => self.directional_luma(&capture_view),
        }
        Ok(())
    }

    fn new_motion(&self, key: MotionKey) -> Result<Motion> {
        let passes = match key.mode {
            MotionBlurMode::Directional => {
                let low = motion::low_size(key.size);
                MotionPasses::Directional {
                    luma: [target_of(&self.device, low, DXGI_FORMAT_R16_FLOAT)?, target_of(&self.device, low, DXGI_FORMAT_R16_FLOAT)?],
                    newest: 0,
                    seen: 0,
                    pending: false,
                    velocity: target_of(&self.device, low, DXGI_FORMAT_R16G16_FLOAT)?,
                    smooth: [target_of(&self.device, low, DXGI_FORMAT_R16G16_FLOAT)?, target_of(&self.device, low, DXGI_FORMAT_R16G16_FLOAT)?],
                    smooth_current: 0,
                    has_smooth: false,
                }
            }
            MotionBlurMode::FrameBlend => MotionPasses::FrameBlend {
                ring: (0..key.frames.max(1)).map(|_| target_of(&self.device, key.size, key.format)).collect::<Result<_>>()?,
                head: 0,
                filled: 0,
                pending: false,
            },
        };
        // The average is kept in half floats: eight 8-bit pictures added up would band.
        let out_format = if key.mode == MotionBlurMode::FrameBlend { DXGI_FORMAT_R16G16B16A16_FLOAT } else { key.format };
        let out = if key.mode == MotionBlurMode::FrameBlend { Some(target_of(&self.device, key.size, out_format)?) } else { None };
        Ok(Motion { key, passes, out, ready: false, last_picture: Instant::now(), settled: false })
    }

    /// One full-target pass of the motion shader: `ps` reading `inputs`, into `into`.
    fn motion_pass(&self, ps: &ID3D11PixelShader, inputs: [Option<ID3D11ShaderResourceView>; 2], into: &Target, params: &MotionParams) {
        let shaders = self.motion_shaders.as_ref().expect("made before the passes");
        unsafe {
            self.context.UpdateSubresource(&shaders.constants, 0, None, (&raw const *params).cast(), 0, 0);
            self.bind_target(&into.rtv, into.size);
            self.context.PSSetShader(ps, None);
            self.context.PSSetShaderResources(0, Some(&inputs));
            self.context.Draw(4, 0);
            self.context.PSSetShaderResources(0, Some(&[None, None]));
        }
    }

    /// The motion shader's pipeline: no blending, full-target quads.
    fn bind_motion_pipeline(&self) {
        let shaders = self.motion_shaders.as_ref().expect("made before the passes");
        unsafe {
            let ctx = &self.context;
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&shaders.vs, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(shaders.constants.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.RSSetState(&self.raster);
        }
    }

    /// The constants of the Directional passes for a `size` capture measured at `low`.
    fn directional_params(size: Size, low: Size, settings: MotionBlur, history: bool) -> MotionParams {
        let mut weights = [[0.0f32; 4]; 4];
        for (i, w) in motion::tap_weights(settings.samples as usize).into_iter().enumerate().take(16) {
            weights[i / 4][i % 4] = w;
        }
        MotionParams {
            texel: [1.0 / size.0 as f32, 1.0 / size.1 as f32, 1.0 / low.0 as f32, 1.0 / low.1 as f32],
            dims: [low.0 as f32, low.1 as f32, motion::SEARCH as f32, motion::MATCH_THRESHOLD],
            tune: [settings.strength, settings.samples as f32, motion::DEADZONE, motion::MAX_LENGTH],
            history: [if history { motion::TEMPORAL } else { 0.0 }, 0.0, 0.0, 0.0],
            weights,
        }
    }

    /// Directional, ready to draw: the smoothed motion field and the layer shader's constants for
    /// it (`motion`, `motion_size`, `motion_weights`).
    fn directional_draw(&self) -> Option<DirectionalDraw> {
        let m = self.motion.as_ref().filter(|m| m.ready && !m.settled)?;
        let MotionPasses::Directional { smooth, smooth_current, luma, .. } = &m.passes else { return None };
        let settings = self.motion_wanted()?;
        // The field just made is the one before the current index (it was flipped after).
        let field = &smooth[*smooth_current ^ 1];
        let low = luma[0].size;
        let params = Self::directional_params(m.key.size, low, settings, false);
        let motion = [settings.strength / low.0 as f32, settings.strength / low.1 as f32, settings.samples as f32, 1.0];
        Some((field.view.clone(), motion, [m.key.size.0 as f32, m.key.size.1 as f32, 0.0, 0.0], params.weights))
    }

    /// Directional, as a picture comes: only its luma at low resolution, kept with the last one's.
    fn directional_luma(&mut self, capture: &ID3D11ShaderResourceView) {
        let m = self.motion.as_ref().expect("made before the passes");
        let MotionPasses::Directional { luma, newest, .. } = &m.passes else { return };
        let into = *newest ^ 1;
        let params = Self::directional_params(m.key.size, luma[0].size, MotionBlur::default(), false);
        self.bind_motion_pipeline();
        let shaders = self.motion_shaders.as_ref().expect("made before the passes");
        self.motion_pass(&shaders.luma, [Some(capture.clone()), None], &luma[into], &params);
        unsafe { self.context.OMSetRenderTargets(None, None) };
        let m = self.motion.as_mut().expect("made before the passes");
        if let MotionPasses::Directional { newest, seen, pending, .. } = &mut m.passes {
            *newest = into;
            *seen = (*seen + 1).min(2);
            *pending = *seen == 2;
        }
        self.dirty = true;
    }

    /// Directional, once a frame is drawn after a new picture: the motion since the last one,
    /// smoothed (the layer is smeared along it as it is drawn).
    fn directional_blur(&mut self) -> Result<()> {
        let Some(m) = self.motion.as_ref() else { return Ok(()) };
        let MotionPasses::Directional { luma, newest, pending: true, velocity, smooth, smooth_current, has_smooth, .. } = &m.passes else { return Ok(()) };
        let Some(settings) = self.motion_wanted().filter(|_| self.capture.is_some()) else { return Ok(()) };
        let params = Self::directional_params(m.key.size, luma[0].size, settings, *has_smooth);
        let (now_smooth, last_smooth) = (*smooth_current, *smooth_current ^ 1);
        let (now_luma, last_luma) = (*newest, *newest ^ 1);
        self.bind_motion_pipeline();
        let shaders = self.motion_shaders.as_ref().expect("made before the passes");
        self.motion_pass(&shaders.velocity, [Some(luma[last_luma].view.clone()), Some(luma[now_luma].view.clone())], velocity, &params);
        self.motion_pass(&shaders.smooth, [Some(velocity.view.clone()), Some(smooth[last_smooth].view.clone())], &smooth[now_smooth], &params);
        unsafe { self.context.OMSetRenderTargets(None, None) };
        let m = self.motion.as_mut().expect("checked above");
        m.ready = true;
        if let MotionPasses::Directional { pending, smooth_current, has_smooth, .. } = &mut m.passes {
            (*pending, *has_smooth) = (false, true);
            *smooth_current ^= 1;
        }
        Ok(())
    }

    /// Frame Blend: the weighted average of the last pictures into `out`, oldest first, each over
    /// those before it with the opacity that makes the average.
    fn blend_frames(&mut self) -> Result<()> {
        let Some(m) = self.motion.as_ref() else { return Ok(()) };
        let MotionPasses::FrameBlend { ring, head, filled, pending: true } = &m.passes else { return Ok(()) };
        let Some(settings) = self.motion_wanted() else { return Ok(()) };
        let (head, filled) = (*head, *filled);
        let weights = motion::frame_weights(filled, settings.strength);
        let opacities = motion::blend_opacities(&weights);
        let Some(out) = m.out.as_ref() else { return Ok(()) };
        let full = RectF { x: 0.0, y: 0.0, w: out.size.0 as f32, h: out.size.1 as f32 };
        let views: Vec<ID3D11ShaderResourceView> = (0..filled).rev().map(|age| ring[(head + ring.len() - age) % ring.len()].view.clone()).collect();
        let (rtv, size) = (out.rtv.clone(), out.size);
        unsafe {
            self.bind_pipeline();
            self.bind_target(&rtv, size);
            self.context.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
        }
        for (view, opacity) in views.iter().zip(opacities) {
            let params = Params { shape: [0.0, 0.0, opacity, 0.0], key_params: [0.0, 0.0, 0.0, 1.0], tint: [1.0; 4], ..Params::default() };
            self.draw(view, size, full, [0.0, 0.0, 1.0, 1.0], params);
        }
        unsafe {
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetRenderTargets(None, None);
        }
        let m = self.motion.as_mut().expect("checked above");
        m.ready = filled >= 2;
        if let MotionPasses::FrameBlend { pending, .. } = &mut m.passes {
            *pending = false;
        }
        Ok(())
    }

    /// The canvas as RGBA pixels (opaque).
    pub fn read_canvas(&self) -> Result<(u32, u32, Vec<u8>)> {
        let (w, h) = self.canvas.size;
        let mut staging_desc = texture_desc((w, h), DXGI_FORMAT_B8G8R8A8_UNORM, 0);
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe {
            self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            let staging = staging.expect("CreateTexture2D returned no texture");
            self.context.CopyResource(&staging, &self.canvas.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let bgra = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize);
            let rgba = crate::capture::bgra_to_rgba(bgra, w as usize, h as usize, pitch);
            self.context.Unmap(&staging, 0);
            Ok((w, h, rgba))
        }
    }

    /// Scales the canvas down on the GPU to `width` pixels wide (at most its own), as RGBA, and
    /// starts copying it back: `take_preview` reads it once the GPU is done, without the CPU
    /// waiting on the whole pipeline or touching more than the preview's own pixels.
    pub fn queue_preview(&mut self, width: usize) -> Result<()> {
        let size = preview_size(self.canvas.size, width);
        // Halves first, so each step reads at most four texels a pixel: sharp, without aliasing.
        let mut steps = Vec::new();
        let mut step = self.canvas.size;
        while step.0 > size.0 * 2 {
            step = ((step.0 / 2).max(size.0), (step.1 / 2).max(size.1));
            steps.push(step);
        }
        let current = self.preview.as_ref().map(|p| (p.target.size, p.steps.iter().map(|t| t.size).collect::<Vec<_>>()));
        if current.as_ref() != Some(&(size, steps.clone())) {
            let staging = || -> Result<ID3D11Texture2D> {
                let mut desc = texture_desc(size, DXGI_FORMAT_R8G8B8A8_UNORM, 0);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut made = None;
                unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut made))? };
                Ok(made.expect("CreateTexture2D returned no texture"))
            };
            self.preview = Some(Preview {
                target: target_of(&self.device, size, DXGI_FORMAT_R8G8B8A8_UNORM)?,
                steps: steps.iter().map(|&s| target(&self.device, s)).collect::<Result<_>>()?,
                staging: [staging()?, staging()?],
                pending: None,
                next: 0,
            });
        }
        let preview = self.preview.as_ref().expect("set above");
        let copy = Params { shape: [0.0, 0.0, 1.0, 0.0], key_params: [0.0, 0.0, 0.0, 1.0], tint: [1.0; 4], ..Params::default() };
        let full = |s: Size| RectF { x: 0.0, y: 0.0, w: s.0 as f32, h: s.1 as f32 };
        let mut source = self.canvas.view.clone();
        unsafe {
            self.bind_pipeline();
            for t in preview.steps.iter().chain([&preview.target]) {
                self.bind_target(&t.rtv, t.size);
                self.draw(&source, t.size, full(t.size), [0.0, 0.0, 1.0, 1.0], copy);
                self.context.PSSetShaderResources(0, Some(&[None]));
                source = t.view.clone();
            }
            self.context.OMSetRenderTargets(None, None);
            let slot = preview.next;
            self.context.CopyResource(&preview.staging[slot], &preview.target.texture);
            self.context.Flush();
            let preview = self.preview.as_mut().expect("set above");
            (preview.pending, preview.next) = (Some(slot), slot ^ 1);
        }
        Ok(())
    }

    /// The preview picture `queue_preview` started, if the GPU has made it (`wait`: waiting for it).
    pub fn take_preview(&mut self, wait: bool) -> Result<PreviewRead> {
        let Some(preview) = self.preview.as_mut() else { return Ok(PreviewRead::Nothing) };
        let Some(slot) = preview.pending else { return Ok(PreviewRead::Nothing) };
        let (w, h) = (preview.target.size.0 as usize, preview.target.size.1 as usize);
        let staging = &preview.staging[slot];
        let flags = if wait { 0 } else { D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            match self.context.Map(staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)) {
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(PreviewRead::Busy),
                result => result?,
            }
            let pitch = mapped.RowPitch as usize;
            let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h);
            let mut rgba = Vec::with_capacity(w * h * 4);
            for row in bytes.chunks(pitch).take(h) {
                rgba.extend_from_slice(&row[..w * 4]);
            }
            self.context.Unmap(staging, 0);
            preview.pending = None;
            Ok(PreviewRead::Ready(rgba, [w, h]))
        }
    }

    /// The canvas scaled down to `width` pixels wide (at most its own), as RGBA, waiting for it.
    #[cfg(test)]
    pub fn read_preview(&mut self, width: usize) -> Result<(Vec<u8>, [usize; 2])> {
        self.queue_preview(width)?;
        match self.take_preview(true)? {
            PreviewRead::Ready(rgba, size) => Ok((rgba, size)),
            _ => Err(windows::core::Error::from(DXGI_ERROR_WAS_STILL_DRAWING)),
        }
    }
}

/// Carries capture pictures from the capture's graphics device to the stage's: through a texture
/// both share, guarded by its keyed mutex, on the same graphics card; read back to memory and
/// uploaded again from another card (a laptop's screen on one GPU, LiVox's on the other).
pub struct Bridge {
    /// The capture device it serves (its pointer, to notice another one).
    from: usize,
    shared: Option<SharedTexture>,
    /// Sharing failed: another graphics card.
    across_cards: bool,
    staging: Option<ID3D11Texture2D>,
}

struct SharedTexture {
    size: Size,
    format: DXGI_FORMAT,
    near: ID3D11Texture2D,
    near_lock: IDXGIKeyedMutex,
    far: ID3D11Texture2D,
    far_lock: IDXGIKeyedMutex,
}

/// How long either side waits for the other's copy.
const SYNC_WAIT_MS: u32 = 100;

impl Bridge {
    fn new(from: &ID3D11Device) -> Self {
        Self { from: from.as_raw() as usize, shared: None, across_cards: false, staging: None }
    }

    fn shared_texture(&mut self, from: &ID3D11Device, to: &ID3D11Device, size: Size, format: DXGI_FORMAT) -> Result<&SharedTexture> {
        if self.shared.as_ref().is_none_or(|s| s.size != size || s.format != format) {
            self.shared = None;
            let mut desc = texture_desc(size, format, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32);
            desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;
            let mut near = None;
            unsafe { from.CreateTexture2D(&desc, None, Some(&mut near))? };
            let near = near.expect("CreateTexture2D returned no texture");
            let handle = unsafe { near.cast::<IDXGIResource>()?.GetSharedHandle()? };
            let mut far: Option<ID3D11Texture2D> = None;
            unsafe { to.OpenSharedResource(handle, &mut far)? };
            let far = far.expect("OpenSharedResource returned no texture");
            self.shared = Some(SharedTexture { size, format, near_lock: near.cast()?, near, far_lock: far.cast()?, far });
        }
        Ok(self.shared.as_ref().expect("set above"))
    }

    /// Hands `texture` (on `device`) over to the compositor (on another device).
    fn send(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, texture: &ID3D11Texture2D, comp: &Mutex<Compositor>) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        if !self.across_cards {
            let to = comp.lock().unwrap().device.clone();
            match self.shared_texture(device, &to, size, desc.Format) {
                Ok(shared) => unsafe {
                    shared.near_lock.AcquireSync(0, SYNC_WAIT_MS)?;
                    context.CopyResource(&shared.near, texture);
                    shared.near_lock.ReleaseSync(0)?;
                    let mut comp = comp.lock().unwrap();
                    shared.far_lock.AcquireSync(0, SYNC_WAIT_MS)?;
                    let copied = comp.capture_texture(size, desc.Format).cloned().map(|t| comp.context.CopyResource(&t, &shared.far));
                    shared.far_lock.ReleaseSync(0)?;
                    if copied.is_ok() {
                        comp.capture_arrived();
                    }
                    return copied;
                },
                Err(_) => self.across_cards = true,
            }
        }
        // Another graphics card: through memory.
        let same = self.staging.as_ref().is_some_and(|s| {
            let mut have = D3D11_TEXTURE2D_DESC::default();
            unsafe { s.GetDesc(&mut have) };
            (have.Width, have.Height) == size
        });
        if !same {
            let mut sd = texture_desc(size, DXGI_FORMAT_B8G8R8A8_UNORM, 0);
            sd.Usage = D3D11_USAGE_STAGING;
            sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut made = None;
            unsafe { device.CreateTexture2D(&sd, None, Some(&mut made))? };
            self.staging = made;
        }
        let staging = self.staging.as_ref().expect("set above");
        unsafe {
            context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, mapped.RowPitch as usize * size.1 as usize);
            let uploaded = comp.lock().unwrap().upload_capture(size, bytes, mapped.RowPitch);
            context.Unmap(staging, 0);
            uploaded
        }
    }
}

/// The canvas of a session, its compositor and the graphics device they are on. The capture,
/// the camera, the encoder and the preview all reach it from their own threads; the compositor's
/// lock keeps each one's GPU commands together.
pub struct Stage {
    pub device: ID3D11Device,
    pub size: Size,
    comp: Mutex<Compositor>,
    bridge: Mutex<Option<Bridge>>,
    /// Counts the canvases drawn.
    drawn: AtomicU64,
    /// Counts the changes to what is drawn (a capture or camera picture, the layers, a fade):
    /// the preview waits on `changed` for the next one instead of polling.
    version: Mutex<u64>,
    changed: Condvar,
}

// D3D11 devices are free-threaded, and the immediate context is multithread-protected and only
// used with the compositor's lock held.
unsafe impl Send for Stage {}
unsafe impl Sync for Stage {}

impl Stage {
    pub fn new(device: &ID3D11Device, size: Size) -> std::result::Result<Self, String> {
        Ok(Self {
            device: device.clone(),
            size,
            comp: Mutex::new(Compositor::new(device, size)?),
            bridge: Mutex::new(None),
            drawn: AtomicU64::new(0),
            version: Mutex::new(0),
            changed: Condvar::new(),
        })
    }

    /// Something drawn changed: wakes the preview.
    fn changed(&self) {
        *self.version.lock().unwrap() += 1;
        self.changed.notify_all();
    }

    /// The number of changes so far.
    pub fn version(&self) -> u64 {
        *self.version.lock().unwrap()
    }

    /// Waits up to `timeout` for a change after `seen`; the version then.
    pub fn wait_change(&self, seen: u64, timeout: Duration) -> u64 {
        let version = self.version.lock().unwrap();
        let (version, _) = self.changed.wait_timeout_while(version, timeout, |v| *v == seen).unwrap();
        *version
    }

    /// Whether a fade between scenes is going on (the canvas changes every frame).
    pub fn fading(&self) -> bool {
        self.lock().fading()
    }

    /// The compositor, locked: GPU work on the canvas happens with it held.
    pub fn lock(&self) -> MutexGuard<'_, Compositor> {
        self.comp.lock().unwrap()
    }

    /// A capture picture, from whichever device the capture runs on.
    pub fn push_capture(&self, device: &ID3D11Device, context: &ID3D11DeviceContext, texture: &ID3D11Texture2D) -> Result<()> {
        let sent = if device.as_raw() == self.device.as_raw() {
            self.lock().set_capture(texture)
        } else {
            let mut bridge = self.bridge.lock().unwrap();
            if bridge.as_ref().is_none_or(|b| b.from != device.as_raw() as usize) {
                *bridge = Some(Bridge::new(device));
            }
            bridge.as_mut().expect("set above").send(device, context, texture, &self.comp)
        };
        if sent.is_ok() {
            self.changed();
        }
        sent
    }

    /// The capture stopped (another scene, or it changed): its last picture goes.
    pub fn clear_capture(&self) {
        self.lock().clear_capture();
        *self.bridge.lock().unwrap() = None;
        self.changed();
    }

    pub fn push_camera(&self, frame: &CameraFrame) {
        let _ = self.lock().set_camera(frame);
        self.changed();
    }

    pub fn clear_camera(&self) {
        self.lock().clear_camera();
        self.changed();
    }

    /// Shows the capture and webcam pictures `from` shows now: a canvas made beside it, which
    /// would otherwise wait for the next pictures (none come while the screen is still). Only
    /// between canvases on one device.
    pub fn copy_pictures(&self, from: &Stage) {
        if from.device.as_raw() != self.device.as_raw() {
            return;
        }
        // One compositor locked at a time.
        let (capture, camera) = from.lock().pictures();
        {
            let mut comp = self.lock();
            if let Some(capture) = capture {
                let _ = comp.set_capture(&capture);
            }
            if let Some(camera) = camera {
                let _ = comp.set_camera_texture(&camera);
            }
        }
        self.changed();
    }

    pub fn set_composition(&self, composition: Composition) {
        let _ = self.lock().set_composition(composition);
        self.changed();
    }

    pub fn set_webcam_place(&self, place: crate::camera::Place) {
        self.lock().set_webcam_place(place);
        self.changed();
    }

    /// Whether a recording, the replay buffer or a stream draws on this canvas.
    pub fn set_output_active(&self, active: bool) {
        self.lock().set_output_active(active);
        self.changed();
    }

    /// The capture stopped moving a moment ago: drawn again, sharp (the preview asks).
    pub fn motion_settle_due(&self) -> bool {
        self.lock().motion_settle_due()
    }

    pub fn start_fade(&self, duration: Duration) {
        let _ = self.lock().start_fade(duration);
        self.changed();
    }

    /// Composes the canvas if anything changed, then runs `then` with the compositor still
    /// locked (the encoder converts the canvas so, with nothing drawn in between).
    pub fn compose_then<R>(&self, then: impl FnOnce() -> R) -> Result<R> {
        let mut comp = self.lock();
        if comp.compose()? {
            self.drawn.fetch_add(1, Ordering::Release);
        }
        let result = then();
        drop(comp);
        Ok(result)
    }

    /// The canvas as it is, drawn first if needed: what a screenshot saves.
    pub fn snapshot(&self) -> Result<(u32, u32, Vec<u8>)> {
        let mut comp = self.lock();
        comp.compose()?;
        comp.read_canvas()
    }

    #[cfg(test)]
    pub fn capture_size(&self) -> Option<Size> {
        self.lock().capture_size()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::camera::Place;
    use crate::overlay::Bitmap;
    use crate::scene::{CaptureItem, ChromaKey, Fit, Frame, IdSource, ImageItem, LayerKind, MotionBlur, MotionBlurMode, Scene, Transform, WebcamItem, WebcamStyle};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice};

    fn gpu() -> Option<ID3D11Device> {
        let mut device = None;
        let made = unsafe { D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None) };
        made.ok().and(device)
    }

    /// A `size` BGRA texture on `device`, one colour all over (given as RGBA).
    fn solid(device: &ID3D11Device, size: Size, [r, g, b, a]: [u8; 4]) -> ID3D11Texture2D {
        let pixels = [b, g, r, a].repeat((size.0 * size.1) as usize);
        layer(device, size, DXGI_FORMAT_B8G8R8A8_UNORM, Some((&pixels, size.0 * 4))).unwrap().texture
    }

    fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * width + x) * 4) as usize;
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    }

    fn near(a: [u8; 4], b: [u8; 4], tolerance: u8) -> bool {
        a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tolerance)
    }

    #[test]
    fn the_shader_compiles_for_shader_model_4() {
        for (entry, target) in [(s!("vs_main"), s!("vs_4_0")), (s!("ps_main"), s!("ps_4_0"))] {
            let code = compile(entry, target).unwrap();
            assert!(code.len() > 100, "{} bytes", code.len());
        }
        let e = compile(s!("no_such_entry"), s!("ps_4_0")).unwrap_err();
        assert!(!e.is_empty());
    }

    #[test]
    fn layers_are_blended_bottom_to_top_with_their_alpha_and_opacity() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (64, 64);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        // A red screen, a half-transparent blue picture over its left half, a green one at half
        // opacity over the bottom right quarter.
        comp.set_capture(&solid(&device, (32, 32), [255, 0, 0, 0])).unwrap();
        let mut ids = IdSource::after(&[]);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem::default()), Transform::default());
        let blue = scene.add(&mut ids, LayerKind::Image(ImageItem::default()), Transform::at(0.0, 0.0, 0.5, 1.0));
        let green = scene.add(&mut ids, LayerKind::Image(ImageItem::default()), Transform { opacity: 0.5, ..Transform::at(0.5, 0.5, 0.5, 0.5) });
        let pictures = [(blue, Arc::new(Bitmap::solid(8, 16, [0, 0, 255, 128]))), (green, Arc::new(Bitmap::solid(8, 8, [0, 255, 0, 255])))];
        let composition = scene.composition(canvas, |item| pictures.iter().find(|(id, _)| *id == item.id).map(|(_, b)| b.clone()));
        assert_eq!(composition.layers.len(), 3);
        comp.set_composition(composition).unwrap();
        assert!(comp.compose().unwrap());
        assert!(!comp.compose().unwrap(), "nothing changed: not drawn again");
        let (w, _, rgba) = comp.read_canvas().unwrap();
        assert!(near(pixel(&rgba, w, 48, 8), [255, 0, 0, 255], 1), "the screen, its alpha ignored: {:?}", pixel(&rgba, w, 48, 8));
        assert!(near(pixel(&rgba, w, 8, 8), [127, 0, 128, 255], 2), "blue at half alpha over red: {:?}", pixel(&rgba, w, 8, 8));
        assert!(near(pixel(&rgba, w, 56, 56), [127, 128, 0, 255], 2), "green at half opacity: {:?}", pixel(&rgba, w, 56, 56));
    }

    #[test]
    fn the_webcam_is_mirrored_rounded_bordered_and_keyed() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (100, 100);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        comp.set_capture(&solid(&device, (100, 100), [0, 0, 0, 255])).unwrap();
        // A camera picture: green screen on the left, a red person on the right.
        let (cw, ch) = (40u32, 40u32);
        let bgra: Vec<u8> = (0..cw * ch).flat_map(|i| if i % cw < cw / 2 { [0x40, 0xB1, 0x00, 0] } else { [0, 0, 255, 0] }).collect();
        comp.set_camera(&CameraFrame { width: cw, height: ch, bgra }).unwrap();
        let style = WebcamStyle { flip_h: true, circle: true, border: 0.0, chroma: ChromaKey { enabled: true, ..ChromaKey::default() }, ..WebcamStyle::default() };
        let mut ids = IdSource::after(&[]);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem::default()), Transform::default());
        let webcam = WebcamItem { place: Place { x: 0.5, y: 0.5, width: 0.8 }, style, ..WebcamItem::default() };
        scene.add(&mut ids, LayerKind::Webcam(webcam), Transform::default());
        let composition = scene.composition(canvas, |_| None);
        let placed = composition.layers[1].placed(canvas, (cw, ch), composition.layers[1].effective_crop((cw, ch)));
        comp.set_composition(composition).unwrap();
        comp.compose().unwrap();
        let (w, _, rgba) = comp.read_canvas().unwrap();
        let (cx, cy) = ((placed.dst.x + placed.dst.w / 2.0) as u32, (placed.dst.y + placed.dst.h / 2.0) as u32);
        let quarter = (placed.dst.w / 4.0) as u32;
        // Mirrored: the person shows on the left; the green screen, on the right, is keyed out.
        assert!(near(pixel(&rgba, w, cx - quarter, cy), [255, 0, 0, 255], 8), "{:?}", pixel(&rgba, w, cx - quarter, cy));
        assert!(near(pixel(&rgba, w, cx + quarter, cy), [0, 0, 0, 255], 8), "keyed out: {:?}", pixel(&rgba, w, cx + quarter, cy));
        // A circle: its box's corner shows what is under it.
        let corner = (placed.dst.x as u32 + 1, placed.dst.y as u32 + 1);
        assert!(near(pixel(&rgba, w, corner.0, corner.1), [0, 0, 0, 255], 8), "outside the circle: {:?}", pixel(&rgba, w, corner.0, corner.1));
        // With a white border, its edge is white.
        let mut bordered = scene.clone();
        if let Some(LayerKind::Webcam(item)) = bordered.webcam_item_mut().map(|i| &mut i.kind) {
            (item.style.chroma.enabled, item.style.border) = (false, 6.0 * 1080.0 / 100.0);
        }
        comp.set_composition(bordered.composition(canvas, |_| None)).unwrap();
        comp.compose().unwrap();
        let (_, _, rgba) = comp.read_canvas().unwrap();
        let top_edge = (cx, placed.dst.y as u32 + 2);
        assert!(near(pixel(&rgba, w, top_edge.0, top_edge.1), [255, 255, 255, 255], 12), "border: {:?}", pixel(&rgba, w, top_edge.0, top_edge.1));
    }

    #[test]
    fn a_fade_goes_from_the_last_scene_to_the_next() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (32, 32);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        let only_capture = Composition::capture_only(canvas, None, false, None);
        comp.set_composition(only_capture.clone()).unwrap();
        comp.set_capture(&solid(&device, canvas, [255, 255, 255, 255])).unwrap();
        comp.compose().unwrap();
        comp.start_fade(Duration::from_secs(1)).unwrap();
        // The next scene is black (its capture is gone).
        comp.clear_capture();
        let start = comp.fade.unwrap().0;
        let at = |comp: &mut Compositor, ms: u64| {
            comp.compose_at(start + Duration::from_millis(ms)).unwrap();
            pixel(&comp.read_canvas().unwrap().2, canvas.0, 16, 16)
        };
        let early = at(&mut comp, 100);
        let half = at(&mut comp, 500);
        let late = at(&mut comp, 900);
        assert!(early[0] > half[0] && half[0] > late[0], "{early:?} {half:?} {late:?}");
        assert!(near(half, [128, 128, 128, 255], 8), "{half:?}");
        assert!(comp.fading());
        assert_eq!(at(&mut comp, 1100), [0, 0, 0, 255]);
        assert!(!comp.fading());
    }

    #[test]
    fn a_blurred_copy_fills_the_room_around_a_fitted_screen() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (90, 160);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        comp.set_capture(&solid(&device, (160, 90), [200, 100, 50, 255])).unwrap();
        let mut ids = IdSource::after(&[]);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem { fit: Fit::Contain, blur_fill: true, ..CaptureItem::default() }), Transform::default());
        let composition = scene.composition(canvas, |_| None);
        assert!(matches!(composition.layers[0].frame, Frame::Box { fit: Fit::Contain, .. }));
        comp.set_composition(composition).unwrap();
        comp.compose().unwrap();
        let (w, _, rgba) = comp.read_canvas().unwrap();
        let above = pixel(&rgba, w, 45, 10);
        assert!(above[0] > 100 && above[0] < 200 && above[1] > 40, "a darker copy above: {above:?}");
        assert!(near(pixel(&rgba, w, 45, 80), [200, 100, 50, 255], 2), "the screen itself in the middle");
    }

    #[test]
    fn the_preview_is_scaled_down_on_the_gpu_as_rgba() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (1920, 1080);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        // Left half red, right half blue (BGRA).
        let bgra: Vec<u8> = (0..1920 * 1080).flat_map(|i| if i % 1920 < 960 { [0, 0, 255, 255] } else { [255, 0, 0, 255] }).collect();
        let source = layer(&device, canvas, DXGI_FORMAT_B8G8R8A8_UNORM, Some((&bgra, 1920 * 4))).unwrap().texture;
        comp.set_capture(&source).unwrap();
        comp.set_composition(Composition::capture_only(canvas, None, false, None)).unwrap();
        comp.compose().unwrap();
        // 1920 → 240: three halvings then the last step.
        let (rgba, size) = comp.read_preview(240).unwrap();
        assert_eq!(size, [240, 135]);
        assert_eq!(rgba.len(), 240 * 135 * 4, "packed rows");
        assert!(near(pixel(&rgba, 240, 20, 60), [255, 0, 0, 255], 2), "RGBA, not BGRA: {:?}", pixel(&rgba, 240, 20, 60));
        assert!(near(pixel(&rgba, 240, 220, 60), [0, 0, 255, 255], 2), "{:?}", pixel(&rgba, 240, 220, 60));
        // Another width: made again at that size; the two staging textures take turns.
        comp.queue_preview(500).unwrap();
        let read = loop {
            match comp.take_preview(false).unwrap() {
                PreviewRead::Busy => std::thread::sleep(Duration::from_millis(1)),
                other => break other,
            }
        };
        assert!(matches!(read, PreviewRead::Ready(_, [500, 281])));
        assert!(matches!(comp.take_preview(false).unwrap(), PreviewRead::Nothing), "read once");
        // Never wider than the canvas.
        assert_eq!(comp.read_preview(5000).unwrap().1, [1920, 1080]);
    }

    #[test]
    fn a_layer_hanging_off_the_canvas_is_clipped_not_squashed() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (100, 100);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        // Top half white, bottom half black, the screen moved half off the left edge, zoomed 2×.
        let bgra: Vec<u8> = (0..100 * 100).flat_map(|i| if i / 100 < 50 { [255u8; 4] } else { [0, 0, 0, 255] }).collect();
        comp.set_capture(&layer(&device, canvas, DXGI_FORMAT_B8G8R8A8_UNORM, Some((&bgra, 400))).unwrap().texture).unwrap();
        let mut ids = IdSource::after(&[]);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem::default()), Transform { x: -0.5, y: -0.5, w: 2.0, h: 2.0, ..Transform::default() });
        comp.set_composition(scene.composition(canvas, |_| None)).unwrap();
        comp.compose().unwrap();
        let (w, _, rgba) = comp.read_canvas().unwrap();
        // The middle of the picture is the middle of the canvas: white above 50, black below.
        assert!(near(pixel(&rgba, w, 50, 40), [255, 255, 255, 255], 2), "{:?}", pixel(&rgba, w, 50, 40));
        assert!(near(pixel(&rgba, w, 50, 60), [0, 0, 0, 255], 2), "{:?}", pixel(&rgba, w, 50, 60));
        assert!(near(pixel(&rgba, w, 0, 0), [255, 255, 255, 255], 2), "the canvas' corner is still the picture");
    }

    #[test]
    fn a_change_wakes_whoever_waits_for_one() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let stage = std::sync::Arc::new(Stage::new(&device, (16, 16)).unwrap());
        let seen = stage.version();
        let start = Instant::now();
        assert_eq!(stage.wait_change(seen, Duration::from_millis(30)), seen, "nothing changed: back after the timeout");
        assert!(start.elapsed() >= Duration::from_millis(25));
        let waiter = std::thread::spawn({
            let stage = stage.clone();
            move || {
                let start = Instant::now();
                (stage.wait_change(seen, Duration::from_secs(5)), start.elapsed())
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        stage.set_composition(Composition::capture_only((16, 16), None, false, None));
        let (version, waited) = waiter.join().unwrap();
        assert!(version > seen && waited < Duration::from_secs(1), "{version} {waited:?}");
    }

    #[test]
    fn a_capture_from_another_device_reaches_the_canvas() {
        let (Some(capture_device), Some(stage_device)) = (gpu(), gpu()) else { return eprintln!("skipped, no GPU") };
        let canvas = (16, 16);
        let stage = Stage::new(&stage_device, canvas).unwrap();
        stage.set_composition(Composition::capture_only(canvas, None, false, None));
        let context = unsafe { capture_device.GetImmediateContext() }.unwrap();
        stage.push_capture(&capture_device, &context, &solid(&capture_device, canvas, [10, 200, 30, 255])).unwrap();
        let (w, _, rgba) = stage.snapshot().unwrap();
        assert!(near(pixel(&rgba, w, 8, 8), [10, 200, 30, 255], 1), "{:?}", pixel(&rgba, w, 8, 8));
        assert_eq!(stage.capture_size(), Some(canvas));
        // Then a picture of another size, again from that device.
        stage.push_capture(&capture_device, &context, &solid(&capture_device, (32, 32), [250, 0, 0, 255])).unwrap();
        let (_, _, rgba) = stage.snapshot().unwrap();
        assert!(near(pixel(&rgba, w, 8, 8), [250, 0, 0, 255], 1));
    }

    #[test]
    fn every_motion_shader_entry_compiles_for_shader_model_4() {
        for (entry, target) in MOTION_ENTRIES {
            let code = compile_motion(entry, target).unwrap_or_else(|e| panic!("{e}"));
            assert!(code.len() > 100, "{} bytes", code.len());
        }
        assert!(compile_motion(s!("no_such_entry"), s!("ps_4_0")).is_err());
    }

    /// A scene of only the screen, with `blur`.
    fn blurred(canvas: Size, blur: MotionBlur) -> Composition {
        let mut ids = IdSource::after(&[]);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem { motion_blur: blur, ..CaptureItem::default() }), Transform::default());
        scene.composition(canvas, |_| None)
    }

    /// A black `size` picture with white boxes (x0, x1, y0, y1).
    fn boxes(device: &ID3D11Device, size: Size, white: &[(u32, u32, u32, u32)]) -> ID3D11Texture2D {
        let bgra: Vec<u8> = (0..size.0 * size.1)
            .flat_map(|i| {
                let (x, y) = (i % size.0, i / size.0);
                if white.iter().any(|&(x0, x1, y0, y1)| (x0..x1).contains(&x) && (y0..y1).contains(&y)) { [255u8; 4] } else { [0, 0, 0, 255] }
            })
            .collect();
        layer(device, size, DXGI_FORMAT_B8G8R8A8_UNORM, Some((&bgra, size.0 * 4))).unwrap().texture
    }

    #[test]
    fn directional_motion_blur_smears_what_moves_and_keeps_still_parts_sharp() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (256, 128);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        let blur = MotionBlur { enabled: true, strength: 1.0, samples: 12, ..MotionBlur::default() };
        comp.set_composition(blurred(canvas, blur)).unwrap();
        // A bar moving 24 pixels right in the top half; one standing still (a HUD) below.
        let still = (60, 76, 72, 120);
        comp.set_capture(&boxes(&device, canvas, &[(100, 116, 8, 56), still])).unwrap();
        comp.compose().unwrap();
        let (w, _, first) = comp.read_canvas().unwrap();
        assert_eq!(pixel(&first, w, 120, 32), [0, 0, 0, 255], "the first picture has nothing to compare with: sharp");
        comp.set_capture(&boxes(&device, canvas, &[(124, 140, 8, 56), still])).unwrap();
        assert!(matches!(comp.motion.as_ref().map(|m| &m.passes), Some(MotionPasses::Directional { pending: true, .. })), "measured once a frame is drawn");
        comp.compose().unwrap();
        assert!(comp.motion.as_ref().is_some_and(|m| m.ready));
        assert!(matches!(comp.motion.as_ref().map(|m| &m.passes), Some(MotionPasses::Directional { pending: false, .. })));
        let (_, _, rgba) = comp.read_canvas().unwrap();
        let behind = pixel(&rgba, w, 119, 32);
        assert!(behind[0] >= 20, "smeared behind the moving bar: {behind:?}");
        assert!(pixel(&rgba, w, 132, 32)[0] < 255, "the bar itself is smeared too: {:?}", pixel(&rgba, w, 132, 32));
        assert!(pixel(&rgba, w, 220, 32)[0] < 4, "far from it, still black");
        // The still bar: sharp edges.
        assert!(pixel(&rgba, w, 56, 96)[0] < 6, "beside the still bar: {:?}", pixel(&rgba, w, 56, 96));
        assert!(pixel(&rgba, w, 68, 96)[0] > 248, "the still bar: {:?}", pixel(&rgba, w, 68, 96));
        // No new picture for a while (the screen stopped): drawn sharp again.
        let last = comp.motion.as_ref().unwrap().last_picture;
        comp.compose_at(last + MOTION_SETTLE + Duration::from_millis(5)).unwrap();
        let (_, _, settled) = comp.read_canvas().unwrap();
        assert_eq!(pixel(&settled, w, 119, 32), [0, 0, 0, 255], "settled: sharp");
        // A scene cut forgets the last picture.
        comp.start_fade(Duration::from_millis(1)).unwrap();
        assert!(comp.motion.as_ref().is_some_and(|m| !m.ready));
    }

    #[test]
    fn frame_blend_averages_the_last_pictures_newest_strongest() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (32, 32);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        let blur = MotionBlur { enabled: true, mode: MotionBlurMode::FrameBlend, strength: 1.0, samples: 2, ..MotionBlur::default() };
        comp.set_composition(blurred(canvas, blur)).unwrap();
        comp.set_capture(&solid(&device, canvas, [0, 0, 0, 255])).unwrap();
        comp.compose().unwrap();
        assert_eq!(pixel(&comp.read_canvas().unwrap().2, 32, 16, 16), [0, 0, 0, 255], "one picture: as it is");
        comp.set_capture(&solid(&device, canvas, [255, 255, 255, 255])).unwrap();
        comp.compose().unwrap();
        let weights = motion::frame_weights(2, 1.0);
        let expected = (255.0 * weights[0]).round() as u8;
        let got = pixel(&comp.read_canvas().unwrap().2, 32, 16, 16);
        assert!(near(got, [expected, expected, expected, 255], 3), "{got:?}, expected {expected}");
        // Two whites: white (the black is out of the ring).
        comp.set_capture(&solid(&device, canvas, [255, 255, 255, 255])).unwrap();
        comp.compose().unwrap();
        assert!(near(pixel(&comp.read_canvas().unwrap().2, 32, 16, 16), [255, 255, 255, 255], 2));
    }

    #[test]
    fn motion_blur_textures_are_made_only_while_it_shows() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (64, 64);
        let mut comp = Compositor::new(&device, canvas).unwrap();
        let picture = solid(&device, canvas, [40, 80, 120, 255]);
        comp.set_composition(blurred(canvas, MotionBlur::default())).unwrap();
        comp.set_capture(&picture).unwrap();
        assert!(!comp.motion_allocated(), "off: nothing made");
        let on = MotionBlur { enabled: true, ..MotionBlur::default() };
        comp.set_composition(blurred(canvas, on)).unwrap();
        comp.set_capture(&picture).unwrap();
        assert!(comp.motion_allocated());
        comp.set_composition(blurred(canvas, MotionBlur::default())).unwrap();
        assert!(!comp.motion_allocated(), "turned off: let go");
        // Only while recording: nothing in the preview, made once an output runs.
        let recording_only = MotionBlur { enabled: true, recording_only: true, ..MotionBlur::default() };
        comp.set_composition(blurred(canvas, recording_only)).unwrap();
        comp.set_capture(&picture).unwrap();
        assert!(!comp.motion_allocated());
        comp.set_output_active(true);
        assert!(comp.motion_allocated(), "made as the output starts, not with its first picture");
        comp.set_capture(&picture).unwrap();
        assert!(comp.motion_allocated());
        // Another size or mode: made again for it; the capture gone: let go.
        comp.set_capture(&solid(&device, (32, 32), [0, 0, 0, 255])).unwrap();
        assert_eq!(comp.motion.as_ref().map(|m| m.key.size), Some((32, 32)));
        comp.set_composition(blurred(canvas, MotionBlur { mode: MotionBlurMode::FrameBlend, samples: 3, ..recording_only })).unwrap();
        comp.set_capture(&picture).unwrap();
        assert!(matches!(&comp.motion.as_ref().unwrap().passes, MotionPasses::FrameBlend { ring, .. } if ring.len() == 3));
        comp.clear_capture();
        assert!(!comp.motion_allocated());
        comp.set_output_active(false);
    }

    #[test]
    fn the_motion_shader_is_compiled_once_per_process() {
        // Asked for from several threads at once, and warmed twice: one compile, one bytecode.
        prewarm_motion_shaders();
        prewarm_motion_shaders();
        let firsts: Vec<usize> = (0..4)
            .map(|_| std::thread::spawn(|| motion_bytecode().as_ref().map(|b| b as *const MotionBytecode as usize).expect("compiles")))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(firsts.windows(2).all(|w| w[0] == w[1]), "the same bytecode for everyone");
        let code = &motion_bytecode().as_ref().unwrap().code;
        assert_eq!(code.len(), MOTION_ENTRIES.len());
        assert!(code.iter().all(|c| !c.is_empty()), "every entry point compiled");
        // Stages made again (another canvas, the next recording) use it as it is.
        if let Some(device) = gpu() {
            for _ in 0..3 {
                let mut comp = Compositor::new(&device, (64, 64)).unwrap();
                comp.set_composition(blurred((64, 64), MotionBlur { enabled: true, ..MotionBlur::default() })).unwrap();
                assert!(comp.motion_shaders.is_some(), "made on the GPU as the composition turns it on");
            }
        }
        assert_eq!(MOTION_COMPILES.load(Ordering::Relaxed), 1, "D3DCompile ran once");
        assert!(main_bytecode().is_ok());
    }

    /// How long `D3DCompile` of the motion shader takes on this CPU: what a recording's first
    /// frame used to wait for (run by hand: `cargo test --release motion_shader_compile_time --
    /// --ignored --nocapture`).
    #[test]
    #[ignore]
    fn motion_shader_compile_time() {
        let start = Instant::now();
        motion_bytecode().as_ref().unwrap();
        let compile = start.elapsed();
        let start = Instant::now();
        motion_bytecode().as_ref().unwrap();
        let cached = start.elapsed();
        let mut on_gpu = Duration::ZERO;
        if let Some(device) = gpu() {
            let start = Instant::now();
            MotionShaders::new(&device).unwrap();
            on_gpu = start.elapsed();
        }
        let mut first_frame = Duration::ZERO;
        if let Some(device) = gpu() {
            let canvas = (1920, 1080);
            let mut comp = Compositor::new(&device, canvas).unwrap();
            comp.set_output_active(true);
            comp.set_composition(blurred(canvas, MotionBlur { enabled: true, recording_only: true, ..MotionBlur::default() })).unwrap();
            let a = boxes(&device, canvas, &[(200, 400, 100, 900)]);
            let b = boxes(&device, canvas, &[(240, 440, 100, 900)]);
            comp.set_capture(&a).unwrap();
            comp.compose().unwrap();
            let start = Instant::now();
            comp.set_capture(&b).unwrap();
            comp.compose().unwrap();
            let _ = comp.read_canvas().unwrap();
            first_frame = start.elapsed();
        }
        eprintln!("first blurred 1080p frame of a new stage (read back): {:.1} ms", first_frame.as_secs_f64() * 1e3);
        eprintln!(
            "motion shader: D3DCompile {:.0} ms once; cached bytecode {:.4} ms; shaders made on the GPU from it {:.2} ms",
            compile.as_secs_f64() * 1e3,
            cached.as_secs_f64() * 1e3,
            on_gpu.as_secs_f64() * 1e3
        );
    }

    #[test]
    fn a_recording_only_motion_blur_is_ready_before_the_recordings_first_picture() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (64, 64);
        // As a recording's stage is made: the output on, then the scene, then the first picture.
        let mut comp = Compositor::new(&device, canvas).unwrap();
        comp.set_output_active(true);
        let blur = MotionBlur { enabled: true, recording_only: true, ..MotionBlur::default() };
        comp.set_composition(blurred(canvas, blur)).unwrap();
        assert!(comp.motion_shaders.is_some(), "the shader is there before any picture");
        let started = Instant::now();
        comp.set_capture(&solid(&device, canvas, [10, 20, 30, 255])).unwrap();
        assert!(comp.motion_allocated());
        comp.compose().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "the first picture waits for no compile: {:?}", started.elapsed());
        // The preview's stage, then the recording turned on: made right then.
        let mut preview = Compositor::new(&device, canvas).unwrap();
        preview.set_composition(blurred(canvas, blur)).unwrap();
        preview.set_capture(&solid(&device, canvas, [10, 20, 30, 255])).unwrap();
        assert!(!preview.motion_allocated(), "the preview stays sharp");
        preview.set_output_active(true);
        assert!(preview.motion_shaders.is_some() && preview.motion_allocated());
        // Warming up never fails loudly, whatever it is asked.
        prewarm_motion_shaders();
        preview.warm_motion();
        preview.set_output_active(false);
        preview.warm_motion();
        assert!(!preview.motion_allocated());
    }

    /// How long the motion blur takes a 1920 × 1080 picture on this GPU (run by hand:
    /// `cargo test --release motion_blur_cost -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn motion_blur_cost_at_1080p() {
        let Some(device) = gpu() else { return eprintln!("skipped, no GPU") };
        let canvas = (1920, 1080);
        let frames: Vec<ID3D11Texture2D> = (0..8).map(|i| boxes(&device, canvas, &[(200 + i * 40, 400 + i * 40, 100, 900)])).collect();
        for (mode, samples) in [(None, 0), (Some(MotionBlurMode::Directional), 6), (Some(MotionBlurMode::Directional), 8), (Some(MotionBlurMode::Directional), 12), (Some(MotionBlurMode::FrameBlend), 8)] {
            let mut comp = Compositor::new(&device, canvas).unwrap();
            let blur = mode.map_or(MotionBlur::default(), |mode| MotionBlur { enabled: true, mode, samples, strength: 0.6, ..MotionBlur::default() });
            comp.set_composition(blurred(canvas, blur)).unwrap();
            let run = |comp: &mut Compositor, n: usize| {
                for i in 0..n {
                    comp.set_capture(&frames[i % frames.len()]).unwrap();
                    comp.compose().unwrap();
                }
                comp.read_canvas().unwrap();
            };
            run(&mut comp, 20);
            let start = Instant::now();
            run(&mut comp, 120);
            eprintln!("{mode:?} {samples}: {:.2} ms a frame", start.elapsed().as_secs_f64() * 1000.0 / 120.0);
        }
    }
}
