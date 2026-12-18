//! The browser surface: one device, one pipeline, and a [`Renderer`] per
//! canvas.
//!
//! Deliberately low-level. Policy — when to draft, when to settle, how the
//! pointer orbits, what a colourway is — lives in `packages/viewer`'s
//! JavaScript; this module only uploads, poses, traces one pass and puts it
//! on the canvas.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use kosm_render::gpu::{
    depth_for_frame, wgpu, GpuCamera, GpuContext, GpuRenderState, RayTracePipeline, ResidentScene,
    DEFAULT_ENV_INTENSITY, DEFAULT_FIREFLY_CLAMP, DEFAULT_MAX_DEPTH,
};
use wasm_bindgen::prelude::*;

use crate::rig::{Rig, NODES_SLAB, TRIANGLES_SLAB};
use crate::scene::{self, SlabScene};
use crate::studio::{Studio, Theme};

thread_local! {
    /// The tracer, built once: its WGSL is ~3k lines and every canvas on the
    /// page shares the one device.
    static PIPELINE: RefCell<Option<Rc<RayTracePipeline>>> = const { RefCell::new(None) };
    /// Where device loss and validation errors go (`(kind, message)`).
    static ON_ERROR: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
}

fn js_err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

fn report(kind: &str, message: &str) {
    web_sys::console::error_1(&format!("[vcad-viewer] {kind}: {message}").into());
    let handler = ON_ERROR.with(|h| h.borrow().clone());
    if let Some(f) = handler {
        let _ = f.call2(&JsValue::NULL, &kind.into(), &message.into());
    }
}

/// A JS function carried into a wgpu callback. wgpu asks for `Send`; on
/// single-threaded wasm (the only target this module builds for, and
/// kosm-render refuses to build with atomics) nothing ever crosses a thread.
struct Sendable(js_sys::Function);
unsafe impl Send for Sendable {}

/// Bring up the device and compile the tracer. Resolves once both exist;
/// rejects with the reason otherwise (no WebGPU, no adapter, no device, or a
/// shader the driver refused). Safe to call again.
#[wasm_bindgen]
pub async fn init() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    if PIPELINE.with(|p| p.borrow().is_some()) {
        return Ok(());
    }
    let ctx = GpuContext::init().await.map_err(js_err)?;
    // kosm-render routes uncaptured errors to stderr, which a browser does
    // not have: without this a bad bind group is a silent black canvas.
    ctx.device
        .on_uncaptured_error(Arc::new(|e| report("gpu", &e.to_string())));
    ctx.device.set_device_lost_callback(|reason, message| {
        report("lost", &format!("{reason:?}: {message}"))
    });

    let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = RayTracePipeline::new(ctx, &scene::module());
    let refused = scope.pop().await;
    let pipeline = pipeline.map_err(js_err)?;
    if let Some(e) = refused {
        return Err(js_err(format!("the tracer shader was refused: {e}")));
    }
    PIPELINE.with(|p| *p.borrow_mut() = Some(Rc::new(pipeline)));
    Ok(())
}

/// Route device loss (`"lost"`) and GPU validation errors (`"gpu"`) to
/// `handler(kind, message)`. One handler for the page; pass `null` to clear.
#[wasm_bindgen(js_name = setErrorHandler)]
pub fn set_error_handler(handler: Option<js_sys::Function>) {
    ON_ERROR.with(|h| *h.borrow_mut() = handler);
}

/// The settings a pass is traced with, beyond the scene itself.
#[derive(Clone, Copy)]
struct Look {
    theme: u32,
    background: u32,
    ground: u32,
    max_depth: u32,
    env_intensity: f32,
    firefly_clamp: f32,
    env: Option<[[f32; 3]; 3]>,
}

/// kosm's outlier cap for settling passes: a sample brighter than this many
/// times the pixel's running average is scaled down to it. Measured on the
/// Lymb stills at 64 spp: 16 removes 70-90 % of the sparkle and moves the
/// picture by mean dE 0.02-0.08 from the uncapped reference; 8 removes more
/// but starts to dim the highlights.
const OUTLIER_CAP: u32 = 16;

struct Target {
    view: wgpu::TextureView,
    size: (u32, u32),
    /// Two `rgba16float` history frames for motion blending, ping-ponged: a
    /// blend reads the traced frame and `history[k]`, writes `history[1 -
    /// k]`, and the blit shows `history[1 - k]`.
    history: [wgpu::TextureView; 2],
    /// Two `rgba16float` frames the denoise ping-pongs through.
    scratch: [wgpu::TextureView; 2],
}

/// Motion blending: a running blend of the frames shown while things move.
/// Each pixel's history is fetched from where its surface *was* — the
/// primary hit's world point carried back through its own instance's motion
/// (`prev · cur⁻¹`, from the rig's poses) and projected through the previous
/// camera — then clipped to what its traced 3x3 neighbourhood allows (mean ±
/// gamma·sigma), so a turning arm keeps its shading instead of smearing and
/// the one-sample grain averages out over about `1 / alpha` frames. History
/// that falls off screen restarts from the traced frame. Display space; four
/// storage buffers, inside a browser's binding limits.
/// Edge-aware à-trous over a still frame (settling or refining), before the
/// blit: three iterations of a 5×5 B3-spline kernel at steps 1, 2, 4.
///
/// The tracer's own filter fades out by its 32nd sample, and the viewer
/// shows samples 13 to 256, so without this a still picture keeps its grain.
/// Taps stop at a change of part, floor or backdrop (kosm's primary hit
/// ids, mapped to the part each triangle rides), at a turned normal and at a
/// depth step. Colour is filtered premultiplied, so the shadow catcher's
/// coverage is smoothed with it, and a tap's weight falls off with its
/// difference in display luminance against a tolerance that shrinks as
/// 1/√samples: strong on the first frame shown, a light touch by 256, so
/// the surface grain and the bevel highlights survive. Backdrop pixels pass
/// through untouched, which keeps the page exact. Nothing is written back
/// into the average.
const DENOISE_WGSL: &str = r#"
// composited: the source is the motion blend, already laid over the page, so
// it is averaged as it is rather than premultiplied.
// keep: how much edge pixels keep their own average (see below), 0 to 1:
// none for a frame of a few samples, whose edges are mostly noise, rising
// with the samples so the picture never steps from one to the other.
// flags: 1 this pass only decodes the tracer's picture to linear light
// (see `decode`), 2 it encodes what it writes back (see `encode`), 4 the
// passes run in linear light. A still frame is filtered in linear light: the
// tone curve is concave, so an average taken after it reads darker than the
// light it averages, the more so the fewer samples a pixel holds.
struct D { step: i32, tris: u32, sigma_l: f32, composited: u32, keep: f32, flags: u32, p1: u32, p2: u32 }
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var out: texture_storage_2d<rgba16float, write>;
@group(0) @binding(2) var<uniform> d: D;
@group(0) @binding(3) var<storage, read> hits: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> ids: array<u32>;
@group(0) @binding(5) var<storage, read> tri_instance: array<u32>;
const TRI_BIT: u32 = 0x80000000u;
const MISS: u32 = 0xFFFFFFFFu;
const GROUND: u32 = 0xFFFFFFFEu;
// The surface a pixel's primary ray hit, as a class taps may not cross:
// the backdrop, the floor, or the part a triangle rides.
fn surface_of(i: u32) -> u32 {
    let id = ids[i];
    if id == MISS || id == GROUND { return id; }
    if (id & TRI_BIT) != 0u {
        let t = id & ~TRI_BIT;
        if t < d.tris { return tri_instance[t]; }
    }
    return id;
}
// An edge pixel: on the first iteration, a 3x3 tent across the edge, which
// is the anti-aliasing a pixel straddling it should have anyway and takes
// the grain off it; after that it is left alone. A partly covered pixel of a
// composited (motion) source is averaged as is, a straight one premultiplied.
fn edge(q: vec2<i32>, c: vec4<f32>, size: vec2<u32>) -> vec4<f32> {
    if d.step > 1 { return c; }
    var sum = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var t = 0; t < 9; t++) {
        let o = vec2<i32>(t % 3 - 1, t / 3 - 1);
        let p = clamp(q + o, vec2<i32>(0), vec2<i32>(size) - 1);
        let s = textureLoad(src, p, 0);
        let w = select(0.5, 1.0, o.x == 0) * select(0.5, 1.0, o.y == 0);
        if d.composited != 0u {
            sum += s * w;
        } else {
            sum += vec4<f32>(s.rgb * s.a, s.a) * w;
        }
        wsum += w;
    }
    let m = sum / wsum;
    if d.composited != 0u { return m; }
    return vec4<f32>(select(c.rgb, m.rgb / max(m.a, 1e-6), m.a > 1e-4), m.a);
}
// kosm's AgX, as its tracer writes it (the curve's 2.2 and the encoding's
// 1/2.2 cancel): display = clamp(OUTSET * curve(v)), v the log exposure of
// INSET * light. `decode` inverts it, `encode` applies it.
const AGX_MIN: f32 = -12.47393;
const AGX_MAX: f32 = 4.026069;
fn agx_curve(v: vec3<f32>) -> vec3<f32> {
    let v2 = v * v;
    let v4 = v2 * v2;
    return 15.5 * v4 * v2 - 40.14 * v4 * v + 31.96 * v4 - 6.868 * v2 * v + 0.4298 * v2 + 0.1191 * v - 0.00232;
}
fn agx_inset() -> mat3x3<f32> {
    return mat3x3<f32>(
        vec3<f32>(0.842479062253094, 0.0423282422610123, 0.0423756549057051),
        vec3<f32>(0.0784335999999992, 0.878468636469772, 0.0784336),
        vec3<f32>(0.0792237451477643, 0.0791661274605434, 0.879142973793104),
    );
}
fn agx_outset() -> mat3x3<f32> {
    return mat3x3<f32>(
        vec3<f32>(1.19687900512017, -0.0528968517574562, -0.0529716355144438),
        vec3<f32>(-0.0980208811401368, 1.15190312990417, -0.0980434501171241),
        vec3<f32>(-0.0990297440797205, -0.0989611768448433, 1.15107367264116),
    );
}
fn inverse3(m: mat3x3<f32>) -> mat3x3<f32> {
    let r0 = cross(m[1], m[2]);
    let r1 = cross(m[2], m[0]);
    let r2 = cross(m[0], m[1]);
    return transpose(mat3x3<f32>(r0, r1, r2)) * (1.0 / dot(m[0], r0));
}
fn encode(x: vec3<f32>) -> vec3<f32> {
    var v = agx_inset() * max(x, vec3<f32>(1e-10));
    v = (clamp(log2(v), vec3<f32>(AGX_MIN), vec3<f32>(AGX_MAX)) - AGX_MIN) / (AGX_MAX - AGX_MIN);
    return clamp(agx_outset() * agx_curve(v), vec3<f32>(0.0), vec3<f32>(1.0));
}
fn decode(c: vec3<f32>) -> vec3<f32> {
    let want = inverse3(agx_outset()) * c;
    // The curve rises monotonically over [0, 1]: bisect each channel.
    var lo = vec3<f32>(0.0);
    var hi = vec3<f32>(1.0);
    for (var k = 0; k < 18; k++) {
        let mid = 0.5 * (lo + hi);
        let below = agx_curve(mid) < want;
        lo = select(lo, mid, below);
        hi = select(mid, hi, below);
    }
    let v = 0.5 * (lo + hi);
    return max(inverse3(agx_inset()) * exp2(v * (AGX_MAX - AGX_MIN) + AGX_MIN), vec3<f32>(0.0));
}
fn put(q: vec2<i32>, c: vec4<f32>) {
    var o = c;
    if (d.flags & 2u) != 0u { o = vec4<f32>(encode(c.rgb), c.a); }
    textureStore(out, q, o);
}
// The luminance taps are judged on: display-like in either space.
fn luma(c: vec3<f32>) -> f32 {
    let l = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    if (d.flags & 4u) != 0u { return pow(max(l, 0.0), 1.0 / 2.2); }
    return l;
}
// `a` toward `b` by `w`, premultiplied unless the source is composited.
fn blend(a: vec4<f32>, b: vec4<f32>, w: f32) -> vec4<f32> {
    if d.composited != 0u { return mix(a, b, w); }
    let m = mix(vec4<f32>(a.rgb * a.a, a.a), vec4<f32>(b.rgb * b.a, b.a), w);
    return vec4<f32>(select(a.rgb, m.rgb / max(m.a, 1e-6), m.a > 1e-4), m.a);
}
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let size = textureDimensions(src);
    if gid.x >= size.x || gid.y >= size.y { return; }
    let q = vec2<i32>(gid.xy);
    let i = gid.y * size.x + gid.x;
    let c = textureLoad(src, q, 0);
    if (d.flags & 1u) != 0u {
        textureStore(out, q, vec4<f32>(decode(c.rgb), c.a));
        return;
    }
    let cid = surface_of(i);
    // Step 0: the anti-aliasing pass after a few-sample frame is filtered.
    // A pixel whose 3x3 holds another surface or a turned normal is blended
    // across the edge; the rest pass through.
    if d.step == 0 {
        let cn = hits[i].xyz;
        for (var t = 0; t < 9; t++) {
            let p = clamp(q + vec2<i32>(t % 3 - 1, t / 3 - 1), vec2<i32>(0), vec2<i32>(size) - 1);
            let j = u32(p.y) * size.x + u32(p.x);
            let sj = surface_of(j);
            if sj != cid || (cid != MISS && dot(hits[j].xyz, cn) < 0.9) {
                put(q, blend(edge(q, c, size), c, d.keep));
                return;
            }
        }
        put(q, c);
        return;
    }
    if cid == MISS {
        put(q, c);
        return;
    }
    // A silhouette pixel's class is one jittered ray's: the part's edge is
    // as the average has it. So is a pixel on any other edge (a part over a
    // part, a seam): its average holds the edge's anti-aliasing, which
    // filtering each side on its own would square off. Such a pixel keeps
    // its own value by `keep`, and is filtered within its surface for the
    // rest.
    let ch = hits[i];
    let sil = cid != GROUND && c.a < 0.98;
    var on_edge = sil;
    for (var t = 0; t < 9 && !on_edge; t++) {
        let p = clamp(q + vec2<i32>(t % 3 - 1, t / 3 - 1), vec2<i32>(0), vec2<i32>(size) - 1);
        let j = u32(p.y) * size.x + u32(p.x);
        if surface_of(j) != cid || dot(hits[j].xyz, ch.xyz) < 0.9 { on_edge = true; }
    }
    var kept = c;
    if on_edge && !sil { kept = edge(q, c, size); }
    if on_edge && d.keep >= 0.999 {
        put(q, kept);
        return;
    }
    var k = array<f32, 5>(0.0625, 0.25, 0.375, 0.25, 0.0625);
    // Geometry weights first, and the local mean they give: luminance is
    // judged against that rather than against the centre, so a sparkling
    // centre is outvoted instead of keeping itself.
    var gw: array<f32, 25>;
    var gsum = 0.0;
    var glum = 0.0;
    for (var t = 0; t < 25; t++) {
        let dx = t % 5 - 2;
        let dy = t / 5 - 2;
        gw[t] = 0.0;
        let p = q + vec2<i32>(dx, dy) * d.step;
        if p.x < 0 || p.y < 0 || p.x >= i32(size.x) || p.y >= i32(size.y) { continue; }
        let j = u32(p.y) * size.x + u32(p.x);
        if surface_of(j) != cid { continue; }
        let s = textureLoad(src, p, 0);
        // Edge taps count for as much as edges are not kept.
        let pw = select(1.0, 1.0 - d.keep, cid != GROUND && s.a < 0.98);
        if pw <= 0.0 { continue; }
        let nh = hits[j];
        let wn = pow(max(dot(ch.xyz, nh.xyz), 0.0), 32.0);
        let r = length(vec2<f32>(f32(dx), f32(dy))) * f32(d.step);
        let wz = select(exp(-abs(ch.w - nh.w) / (0.01 * ch.w * r + 1e-4)), 1.0, t == 12);
        gw[t] = k[dx + 2] * k[dy + 2] * wn * wz * pw;
        gsum += gw[t];
        glum += gw[t] * (luma(s.rgb) + s.a);
    }
    let ref_l = glum / max(gsum, 1e-6);
    var sum = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var t = 0; t < 25; t++) {
        if gw[t] <= 0.0 { continue; }
        let p = q + vec2<i32>(t % 5 - 2, t / 5 - 2) * d.step;
        let s = textureLoad(src, p, 0);
        let w = gw[t] * exp(-abs(luma(s.rgb) + s.a - ref_l) / d.sigma_l);
        if d.composited != 0u {
            sum += s * w;
        } else {
            sum += vec4<f32>(s.rgb * s.a, s.a) * w;
        }
        wsum += w;
    }
    var f = c;
    if wsum > 1e-8 {
        let m = sum / wsum;
        f = m;
        if d.composited == 0u {
            f = vec4<f32>(select(c.rgb, m.rgb / max(m.a, 1e-6), m.a > 1e-4), m.a);
        }
    }
    if on_edge { f = blend(f, kept, d.keep); }
    put(q, f);
}
"#;

/// The denoise's luminance tolerance at one sample, in display units; it is
/// divided by √samples. See [`DENOISE_WGSL`].
const DENOISE_SIGMA: f32 = 0.4;

/// Edge pixels keep their own average, which holds their anti-aliasing,
/// more and more from KEEP_EDGES_FROM samples, wholly from KEEP_EDGES_BY;
/// before that they are mostly noise and are filtered within their surface
/// like any other, then anti-aliased. A ramp, not a switch, so a refining
/// picture does not step.
const KEEP_EDGES_FROM: f32 = 6.0;
const KEEP_EDGES_BY: f32 = 18.0;

/// The raster tier's bounce, fitted to the traced frame's mean luminance
/// over the product (the Pro, white, dark theme).
const RASTER_BOUNCE: f32 = 0.09;
/// How unlike the sharp raster pixel (premultiplied display RGBA distance) a
/// reduced trace's raster texel may be and still lend it its light.
const TRANSFER_TOLERANCE: f32 = 0.15;

/// The samples a motion-blended frame is treated as holding, for the
/// denoise's tolerance: the blend keeps about 1/0.15 frames.
const MOTION_SAMPLES: f32 = 4.0;

const TAA_WGSL: &str = r#"
struct Cam { pos: vec4<f32>, fwd: vec4<f32>, right: vec4<f32>, up: vec4<f32> }
// fwd.w = tan(fov / 2), right.w = aspect.
struct P {
    alpha: f32, gamma: f32, reset: u32, tris: u32,
    bg: vec4<f32>,
    cur: Cam,
    prev: Cam,
    instances: u32, pad0: u32, pad1: u32, pad2: u32,
}
@group(0) @binding(0) var cur: texture_2d<f32>;
@group(0) @binding(1) var prev: texture_2d<f32>;
@group(0) @binding(2) var out: texture_storage_2d<rgba16float, write>;
@group(0) @binding(3) var<uniform> p: P;
// kosm's primary hits: plane 0 is (normal, t); the hit index per pixel.
@group(0) @binding(4) var<storage, read> hits: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> ids: array<u32>;
// The instance each baked triangle rides, and each instance's prev · cur⁻¹.
@group(0) @binding(6) var<storage, read> tri_instance: array<u32>;
@group(0) @binding(7) var<storage, read> motion: array<vec4<f32>>;
@group(0) @binding(8) var smp: sampler;
const TRI_BIT: u32 = 0x80000000u;
const MISS: u32 = 0xFFFFFFFFu;
const GROUND: u32 = 0xFFFFFFFEu;
// Where pixel `q`'s surface was last frame, in uv; outside 0..1 when it was
// off screen (or behind the camera).
fn history_uv(q: vec2<i32>, size: vec2<u32>) -> vec2<f32> {
    let i = u32(q.y) * size.x + u32(q.x);
    let ndc = vec2<f32>(
        (f32(q.x) + 0.5) / f32(size.x) * 2.0 - 1.0,
        1.0 - (f32(q.y) + 0.5) / f32(size.y) * 2.0,
    );
    let c = p.cur;
    let dir = normalize(c.fwd.xyz + c.right.xyz * ndc.x * c.fwd.w * c.right.w + c.up.xyz * ndc.y * c.fwd.w);
    let id = ids[i];
    let t = hits[i].w;
    var d: vec3<f32>;
    if id == MISS || t >= 1e9 {
        // The backdrop: a direction, which only the camera's turn moves.
        d = dir;
    } else {
        var w = c.pos.xyz + dir * t;
        if id != GROUND && (id & TRI_BIT) != 0u {
            let tri = id & ~TRI_BIT;
            if tri < p.tris {
                let k = tri_instance[tri];
                if k < p.instances {
                    let m0 = motion[3u * k];
                    let m1 = motion[3u * k + 1u];
                    let m2 = motion[3u * k + 2u];
                    let h = vec4<f32>(w, 1.0);
                    w = vec3<f32>(dot(m0, h), dot(m1, h), dot(m2, h));
                }
            }
        }
        d = w - p.prev.pos.xyz;
    }
    let o = p.prev;
    let z = dot(d, o.fwd.xyz);
    if z <= 1e-6 { return vec2<f32>(-1.0); }
    let x = dot(d, o.right.xyz) / (z * o.fwd.w * o.right.w);
    let y = dot(d, o.up.xyz) / (z * o.fwd.w);
    return vec2<f32>(x * 0.5 + 0.5, 0.5 - y * 0.5);
}
// The traced frame as it will be seen: straight colour laid over the page
// when the studio look is on (`bg.w` = 1), as it is otherwise.
fn over(t: vec4<f32>) -> vec3<f32> {
    if p.bg.w > 0.5 { return t.rgb * t.a + p.bg.rgb * (1.0 - t.a); }
    return t.rgb;
}
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(cur);
    if id.x >= size.x || id.y >= size.y { return; }
    let q = vec2<i32>(id.xy);
    let c = over(textureLoad(cur, q, 0));
    // Coverage rides along in .a, for the blit's highlight lift.
    let ca = select(1.0, textureLoad(cur, q, 0).a, p.bg.w > 0.5);
    if p.reset != 0u {
        textureStore(out, q, vec4<f32>(c, ca));
        return;
    }
    var m1 = vec3<f32>(0.0);
    var m2 = vec3<f32>(0.0);
    for (var dy = -1; dy <= 1; dy++) {
        for (var dx = -1; dx <= 1; dx++) {
            let s = clamp(q + vec2<i32>(dx, dy), vec2<i32>(0), vec2<i32>(size) - 1);
            let v = over(textureLoad(cur, s, 0));
            m1 += v;
            m2 += v * v;
        }
    }
    m1 /= 9.0;
    let sigma = sqrt(max(m2 / 9.0 - m1 * m1, vec3<f32>(0.0)));
    let uv = history_uv(q, size);
    if any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0)) {
        textureStore(out, q, vec4<f32>(c, ca));
        return;
    }
    let past = textureSampleLevel(prev, smp, uv, 0.0);
    let h = clamp(past.rgb, m1 - p.gamma * sigma, m1 + p.gamma * sigma);
    textureStore(out, q, vec4<f32>(mix(h, c, p.alpha), mix(past.a, ca, p.alpha)));
}
"#;

/// Size of the blend's uniform: four scalars, the page colour, two cameras,
/// the instance count (see `P` in [`TAA_WGSL`]).
const TAA_PARAM_BYTES: u64 = 176;

/// A camera as the blend reprojects through it: position, forward (`.w` the
/// half-angle tangent), right (`.w` the aspect), up; kosm's derived basis.
/// What a raster frame is drawn from, gathered from the renderer's state.
struct RasterParts {
    rows: Vec<([[f32; 4]; 3], bool, f32)>,
    lights: Vec<kosm_render::gpu::GpuAreaLight>,
    fill: [f32; 3],
    floor: Option<(f32, f32)>,
    focus: Option<([f32; 3], f32)>,
    stage: crate::raster::Stage,
}

impl RasterParts {
    fn of(
        rig: &Rig,
        studio: Option<Studio>,
        eye: [f32; 3],
        scene_lights: &[kosm_render::gpu::GpuAreaLight],
        props: &[([[f32; 4]; 3], bool, f32)],
        stage: crate::raster::Stage,
    ) -> Self {
        let mut rows: Vec<([[f32; 4]; 3], bool, f32)> = rig
            .instance_poses()
            .iter()
            .zip(rig.instance_visibility())
            .zip(rig.instance_opacity())
            .map(|((p, shown), opacity)| {
                let row = |k: usize| {
                    [
                        p.r[k][0] as f32,
                        p.r[k][1] as f32,
                        p.r[k][2] as f32,
                        p.t[k] as f32,
                    ]
                };
                ([row(0), row(1), row(2)], shown, opacity)
            })
            .collect();
        rows.extend(props.iter().copied());
        let (lights, fill, floor, focus) = match studio {
            Some(st) => {
                let az = (eye[1] - st.center[1]).atan2(eye[0] - st.center[0]);
                (
                    st.lights(az),
                    st.theme.fill(),
                    Some(st.shadow_fade()),
                    // The arm reaches past its rest bounds: some room.
                    Some((st.center, 0.75 * st.diagonal)),
                )
            }
            None => (scene_lights.to_vec(), [0.2; 3], None, None),
        };
        RasterParts {
            rows,
            lights,
            fill,
            floor,
            focus,
            stage,
        }
    }

    fn frame(
        &self,
        eye: [f32; 3],
        look_at: [f32; 3],
        fov: f32,
        material_base: u32,
    ) -> crate::raster::Frame<'_> {
        crate::raster::Frame {
            eye,
            look_at,
            fov,
            poses: &self.rows,
            material_base,
            lights: &self.lights,
            fill: self.fill,
            bounce: RASTER_BOUNCE,
            floor: self.floor,
            focus: self.focus,
            stage: self.stage,
        }
    }
}

fn taa_camera(eye: [f32; 3], look_at: [f32; 3], fov: f32, aspect: f32) -> [f32; 16] {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let unit = |a: [f32; 3]| {
        let l = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt().max(1e-12);
        [a[0] / l, a[1] / l, a[2] / l]
    };
    let f = unit(sub(look_at, eye));
    let r = unit(cross(f, [0.0, 0.0, 1.0]));
    let u = cross(r, f);
    [
        eye[0],
        eye[1],
        eye[2],
        1.0,
        f[0],
        f[1],
        f[2],
        (fov * 0.5).tan(),
        r[0],
        r[1],
        r[2],
        aspect,
        u[0],
        u[1],
        u[2],
        0.0,
    ]
}

/// `instance` of every 64-byte triangle in `bytes` (its 14th word).
fn triangle_instances(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes
        .as_chunks::<{ crate::rig::TRIANGLE_BYTES }>()
        .0
        .iter()
        .map(|t| u32::from_le_bytes([t[52], t[53], t[54], t[55]]))
}

/// A baked scene traced into one canvas.
#[wasm_bindgen]
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    format: wgpu::TextureFormat,
    blit: wgpu::RenderPipeline,
    blit_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target: Option<Target>,
    scene: Option<ResidentScene>,
    rig: Rig,
    pose_dirty: bool,
    eye: [f32; 3],
    look_at: [f32; 3],
    fov: f32,
    look: Look,
    taa: wgpu::ComputePipeline,
    /// See [`DENOISE_WGSL`]; one uniform per iteration.
    denoise: wgpu::ComputePipeline,
    denoise_layout: wgpu::BindGroupLayout,
    denoise_params: [wgpu::Buffer; 5],
    /// Whether still frames are denoised (`setDenoise`).
    denoise_on: bool,
    /// The raster tier (see [`crate::raster`]); taken out while it draws.
    raster: Option<crate::raster::Raster>,
    /// The scene's own lights, for the raster tier outside the studio.
    raster_lights: Vec<kosm_render::gpu::GpuAreaLight>,
    /// The rectangle passes trace (`setTile`), or the whole frame.
    tile: Option<[u32; 4]>,
    /// How much of a shown trace covers the last raster frame (`setTraceMix`).
    trace_mix: f32,
    /// Lays a reduced-size trace's light onto the sharp raster frame.
    transfer: crate::raster::Transfer,
    /// Whether shown traces go through `transfer` (`setLightTransfer`).
    light_transfer: bool,
    /// Whether `transfer`'s picture, not the raster frame, is what a young
    /// trace is laid over: the light came first, the full trace refines it.
    under_lit: bool,
    taa_layout: wgpu::BindGroupLayout,
    taa_params: wgpu::Buffer,
    /// Which history frame holds the latest blend; `None` when there is no
    /// valid history (motion blending off, or just resized).
    taa_latest: Option<usize>,
    /// Blend the frames shown (see [`TAA_WGSL`]) rather than showing each
    /// pass as it is.
    motion: bool,
    /// Passes traced in motion mode: each gets its own RNG seed.
    motion_passes: u32,
    /// The instance each baked triangle rides (word 13 of its 64 bytes), on
    /// the host and on the device, for the blend's reprojection.
    tri_instance: Vec<u32>,
    tri_instance_buf: Option<wgpu::Buffer>,
    /// Each instance's `prev · cur⁻¹`, three rows a piece.
    motion_buf: Option<wgpu::Buffer>,
    /// The instance poses and camera the last blended pass was traced with.
    prev_poses: Vec<crate::rig::Rigid>,
    prev_camera: Option<([f32; 3], [f32; 3], f32)>,
    /// The blit's uniform: the page colour it lays the frame over (`.w` 1 =
    /// studio look on), then the HDR word (see `B` in `BLIT_WGSL`).
    blit_bg: wgpu::Buffer,
    /// The page colour, as last written.
    page: [f32; 4],
    /// The display's headroom over SDR white, for an HDR canvas.
    headroom: f32,
    /// The studio look, when it is on (see [`crate::studio`]).
    studio: Option<Studio>,
    /// The camera azimuth the rig was last placed for.
    studio_azimuth: f32,
    /// Props drawn by the raster tier after the scene (the scale
    /// reference): each one's local -> world rows and whether it is shown.
    props: Vec<([[f32; 4]; 3], bool, f32)>,
    /// The bench and the reach shell (raster tier).
    stage: crate::raster::Stage,
}

const BLIT_WGSL: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
// `bg`: the page colour in .rgb; .w = 1 lays the frame's straight colour
// over it by its coverage (the studio look), 0 shows the frame as it is.
// `hdr`: .x the display's headroom over SDR white (1 = an SDR canvas), .y 1
// for an extended-range (rgba16float) canvas, .z 1 when the
// source is the motion blend, already laid over the page.
// `under`: .x how much of the traced frame to show over the raster frame
// in `under` (1: the traced frame alone), as samples land after a change.
struct B { bg: vec4<f32>, hdr: vec4<f32>, under: vec4<f32> }
@group(0) @binding(2) var<uniform> b: B;
// The last raster frame (premultiplied), what a young trace is laid over.
@group(0) @binding(3) var raster: texture_2d<f32>;
fn decode(c: vec3<f32>) -> vec3<f32> {
    return select(pow((c + 0.055) / 1.055, vec3<f32>(2.4)), c / 12.92, c <= vec3<f32>(0.04045));
}
// sRGB's curve carried past 1, which is how a browser reads an extended canvas.
fn encode(l: vec3<f32>) -> vec3<f32> {
    return select(1.055 * pow(l, vec3<f32>(1.0 / 2.4)) - 0.055, l * 12.92, l <= vec3<f32>(0.0031308));
}
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: V;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    var t = textureSampleLevel(src, smp, v.uv, 0.0);
    // hdr.z 2: a premultiplied source (the raster tier's resolve).
    if b.hdr.z > 1.5 {
        t = vec4<f32>(select(vec3<f32>(0.0), t.rgb / max(t.a, 1e-4), t.a > 1e-4), t.a);
    }
    // A young trace over the raster frame it replaces, mixed premultiplied.
    if b.under.x < 0.999 {
        let r = textureSampleLevel(raster, smp, v.uv, 0.0);
        let m = mix(r, vec4<f32>(t.rgb * t.a, t.a), b.under.x);
        t = vec4<f32>(select(vec3<f32>(0.0), m.rgb / max(m.a, 1e-4), m.a > 1e-4), m.a);
    }
    return vec4<f32>(resolve(t, b.hdr.z > 0.5 && b.hdr.z < 1.5), 1.0);
}
// One source texel to what the canvas shows. `composited`: it is already
// over the page (the motion blend), with coverage in .a.
fn resolve(t: vec4<f32>, composited: bool) -> vec3<f32> {
    let hdr = b.hdr.y > 0.5;
    if b.bg.w < 0.5 {
        if hdr { return encode(lift(decode(t.rgb))); }
        return t.rgb;
    }
    let a = t.a;
    let page = b.bg.rgb * (1.0 - a);
    if !hdr {
        if composited { return t.rgb; }
        return t.rgb * a + page;
    }
    // An HDR canvas lifts only the product's own colour, then lays it over
    // the page as before, so neither the page nor an edge blended with it
    // (bright on the light theme) is pushed past white. The motion blend
    // stores colour already over the page: take the page back out.
    var p = t.rgb;
    if composited { p = (t.rgb - page) / max(a, 1e-3); }
    p = clamp(p, vec3<f32>(0.0), vec3<f32>(1.0));
    let lifted = encode(lift(decode(p)));
    // Thin coverage makes the recovered colour noisy: lift it only where the
    // product mostly covers the pixel.
    let q = mix(p, lifted, smoothstep(0.5, 1.0, a));
    return q * a + page;
}
// What the tone curve pressed against white (the speculars), lifted into
// the display's headroom, in linear light.
fn lift(l: vec3<f32>) -> vec3<f32> {
    let k = smoothstep(0.6, 1.0, max(l.r, max(l.g, l.b)));
    return l * (1.0 + (b.hdr.x - 1.0) * k * k);
}
"#;

#[wasm_bindgen]
impl Renderer {
    /// Attach to `canvas`. `format` is `navigator.gpu.getPreferredCanvasFormat()`.
    /// [`init`] must have resolved first.
    #[wasm_bindgen(constructor)]
    pub fn new(canvas: web_sys::HtmlCanvasElement, format: &str) -> Result<Renderer, JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        // The tracer writes display-encoded bytes, so neither 8-bit format is
        // sRGB. `rgba16float` asks for an HDR canvas (see `set_hdr`).
        let format = match format {
            "rgba8unorm" => wgpu::TextureFormat::Rgba8Unorm,
            "rgba16float" => wgpu::TextureFormat::Rgba16Float,
            _ => wgpu::TextureFormat::Bgra8Unorm,
        };
        // kosm-render keeps its `Instance` to itself. On the WebGPU backend
        // an instance is only a handle to `navigator.gpu`, and a canvas
        // context configures against any device, so a second one is fine.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::BROWSER_WEBGPU,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas))
            .map_err(js_err)?;

        let device = &ctx.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let blit_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer blit"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("viewer blit"),
            bind_group_layouts: &[Some(&blit_layout)],
            ..Default::default()
        });
        let blit = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer blit"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("viewer blit"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let tex = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let storage = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let taa_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer taa"),
            entries: &[
                tex(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                storage(4),
                storage(5),
                storage(6),
                storage(7),
                wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba16Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let taa_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer taa"),
            source: wgpu::ShaderSource::Wgsl(TAA_WGSL.into()),
        });
        let taa = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("viewer taa"),
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("viewer taa"),
                    bind_group_layouts: &[Some(&taa_layout)],
                    ..Default::default()
                }),
            ),
            module: &taa_module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let denoise_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer denoise"),
            entries: &[
                tex(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba16Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                storage(3),
                storage(4),
                storage(5),
            ],
        });
        let denoise_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer denoise"),
            source: wgpu::ShaderSource::Wgsl(DENOISE_WGSL.into()),
        });
        let denoise = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("viewer denoise"),
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("viewer denoise"),
                    bind_group_layouts: &[Some(&denoise_layout)],
                    ..Default::default()
                }),
            ),
            module: &denoise_module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let denoise_params = [0, 1, 2, 3, 4].map(|_| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("viewer denoise"),
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let blit_bg = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer blit bg"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let taa_params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer taa"),
            size: TAA_PARAM_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Renderer {
            taa,
            denoise,
            denoise_layout,
            denoise_params,
            denoise_on: true,
            raster: Some(crate::raster::Raster::new(device)),
            raster_lights: Vec::new(),
            tile: None,
            trace_mix: 1.0,
            transfer: crate::raster::Transfer::new(device),
            light_transfer: false,
            under_lit: false,
            taa_layout,
            taa_params,
            blit_bg,
            page: [0.0; 4],
            headroom: 1.0,
            studio: None,
            studio_azimuth: f32::NAN,
            props: Vec::new(),
            stage: Default::default(),
            taa_latest: None,
            motion: false,
            motion_passes: 0,
            tri_instance: Vec::new(),
            tri_instance_buf: None,
            motion_buf: None,
            prev_poses: Vec::new(),
            prev_camera: None,
            surface,
            format,
            blit,
            blit_layout,
            sampler,
            target: None,
            scene: None,
            rig: Rig::default(),
            pose_dirty: false,
            eye: [1000.0, -1000.0, 600.0],
            look_at: [0.0; 3],
            fov: 0.6,
            look: Look {
                theme: 1,
                background: 0,
                ground: 0,
                max_depth: DEFAULT_MAX_DEPTH,
                env_intensity: DEFAULT_ENV_INTENSITY,
                firefly_clamp: DEFAULT_FIREFLY_CLAMP,
                env: None,
            },
        })
    }

    /// Turn the still-frame denoise (see [`DENOISE_WGSL`]) on or off.
    #[wasm_bindgen(js_name = setDenoise)]
    pub fn set_denoise(&mut self, on: bool) {
        self.denoise_on = on;
    }

    /// Blend the frames shown while things move (see [`TAA_WGSL`]). Turning it
    /// off drops the history; the next frame shown is the traced one again.
    #[wasm_bindgen(js_name = setMotion)]
    pub fn set_motion(&mut self, on: bool) {
        self.motion = on;
        if !on {
            self.taa_latest = None;
            self.prev_poses.clear();
            self.prev_camera = None;
        }
    }

    /// Size the canvas's backing store, in device pixels. The traced image is
    /// stretched to it, whatever [`Renderer::set_render_size`] says.
    #[wasm_bindgen(js_name = setCanvasSize)]
    pub fn set_canvas_size(&mut self, width: u32, height: u32) -> Result<(), JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        self.surface.configure(
            &ctx.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: self.format,
                width: width.max(1),
                height: height.max(1),
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: vec![],
                // Extended range: values past 1 reach the display's headroom.
                color_space: if self.format == wgpu::TextureFormat::Rgba16Float {
                    wgpu::SurfaceColorSpace::ExtendedSrgb
                } else {
                    wgpu::SurfaceColorSpace::Auto
                },
            },
        );
        Ok(())
    }

    /// Replace the scene. `nodes` and `triangles` are the two slabs at their
    /// full allocated size (baked bytes first, then zeroed room for tools);
    /// the flat tables are documented on [`Rig::from_flat`],
    /// [`scene::materials_from_flat`] and [`scene::lights_from_flat`].
    #[wasm_bindgen(js_name = loadScene)]
    #[allow(clippy::too_many_arguments)]
    pub fn load_scene(
        &mut self,
        nodes: Vec<u8>,
        triangles: Vec<u8>,
        links: &[f32],
        instances: &[f32],
        materials: &[f32],
        lights: &[f32],
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        let pipeline = pipeline()?;
        let rig = Rig::from_flat(links, instances)?;
        let packed = SlabScene {
            nodes,
            triangles,
            materials: scene::materials_from_flat(materials)?,
            lights: scene::lights_from_flat(lights)?,
        };
        packed.validate()?;
        if let Some(r) = self.raster.as_mut() {
            r.set_scene(
                &ctx.device,
                &ctx.queue,
                &packed.triangles,
                &packed.materials,
                &scene::grain_from_flat(materials),
                &scene::axes_from_links(links),
            );
        }
        self.raster_lights = packed.lights.clone();
        let (width, height) = (width.max(1), height.max(1));
        match &mut self.scene {
            Some(res) => {
                res.update_scene(ctx, &packed);
                if res.size() != (width, height) {
                    res.resize(ctx, width, height);
                }
            }
            None => self.scene = Some(pipeline.resident_scene(ctx, &packed, width, height)),
        }
        self.rig = rig;
        self.pose_dirty = true;
        self.tri_instance = triangle_instances(&packed.triangles).collect();
        self.upload_tri_instance(ctx, 0, self.tri_instance.len());
        self.prev_poses.clear();
        self.prev_camera = None;
        self.taa_latest = None;
        self.make_target(ctx, width, height);
        Ok(())
    }

    /// Put `tri_instance[from..to]` on the device, (re)allocating the buffer
    /// when the table outgrew it.
    fn upload_tri_instance(&mut self, ctx: &GpuContext, from: usize, to: usize) {
        let bytes = (self.tri_instance.len().max(1) * 4) as u64;
        if self
            .tri_instance_buf
            .as_ref()
            .is_none_or(|b| b.size() < bytes)
        {
            self.tri_instance_buf = Some(ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("viewer triangle instances"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            return self.upload_tri_instance_range(ctx, 0, self.tri_instance.len());
        }
        self.upload_tri_instance_range(ctx, from, to);
    }

    fn upload_tri_instance_range(&self, ctx: &GpuContext, from: usize, to: usize) {
        if let (Some(buf), true) = (&self.tri_instance_buf, from < to) {
            ctx.queue.write_buffer(
                buf,
                (from * 4) as u64,
                bytemuck::cast_slice(&self.tri_instance[from..to]),
            );
        }
    }

    /// Overwrite part of the node slab (`triangles == false`) or the
    /// triangle slab in place: how a tool chunk lands in the room the scene
    /// was allocated with. Never grows a slab.
    #[wasm_bindgen(js_name = writeChunk)]
    pub fn write_chunk(
        &mut self,
        triangles: bool,
        offset: u32,
        bytes: &[u8],
    ) -> Result<(), JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        let res = self.scene.as_mut().ok_or_else(|| js_err("no scene"))?;
        let slab = if triangles {
            TRIANGLES_SLAB
        } else {
            NODES_SLAB
        };
        res.write_geometry(ctx, slab, offset as u64, bytes)
            .map_err(js_err)?;
        if triangles {
            if let Some(r) = &self.raster {
                r.write_triangles(&ctx.queue, offset as u64, bytes);
            }
            let from = offset as usize / crate::rig::TRIANGLE_BYTES;
            let ids: Vec<u32> = triangle_instances(bytes).collect();
            let to = from + ids.len();
            if self.tri_instance.len() < to {
                self.tri_instance.resize(to, u32::MAX);
            }
            self.tri_instance[from..to].copy_from_slice(&ids);
            self.upload_tri_instance(ctx, from, to);
        }
        Ok(())
    }

    /// The resolution passes are traced at. Reallocates the frame targets.
    #[wasm_bindgen(js_name = setRenderSize)]
    pub fn set_render_size(&mut self, width: u32, height: u32) -> Result<(), JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        let (width, height) = (width.max(1), height.max(1));
        let res = self.scene.as_mut().ok_or_else(|| js_err("no scene"))?;
        if res.size() != (width, height) {
            res.resize(ctx, width, height);
            self.make_target(ctx, width, height);
        }
        Ok(())
    }

    /// Set link `link`'s joint angle in radians, clamped to its range.
    /// Returns the angle set (NaN for a link that does not exist).
    #[wasm_bindgen(js_name = setAngle)]
    pub fn set_angle(&mut self, link: u32, radians: f64) -> f64 {
        self.pose_dirty = true;
        self.rig
            .set_angle(link as usize, radians)
            .unwrap_or(f64::NAN)
    }

    /// Show or hide an instance.
    #[wasm_bindgen(js_name = setVisible)]
    pub fn set_visible(&mut self, instance: u32, visible: bool) {
        self.pose_dirty = true;
        self.rig.set_visible(instance as usize, visible);
    }

    /// Slide link `link` (and everything riding on it) by `(x, y, z)` mm in
    /// the world: the exploded view. Zero puts it back.
    #[wasm_bindgen(js_name = setLinkSlide)]
    pub fn set_link_slide(&mut self, link: u32, x: f64, y: f64, z: f64) {
        self.pose_dirty = true;
        self.rig.set_slide(link as usize, [x, y, z]);
    }

    /// Move instance `instance` in its own (rest) frame before its link's
    /// pose: `rows` is a 3x4, row-major (rotation then translation per row).
    /// Anything but 12 finite floats puts it back to the identity.
    #[wasm_bindgen(js_name = setInstanceOffset)]
    pub fn set_instance_offset(&mut self, instance: u32, rows: &[f64]) {
        self.pose_dirty = true;
        let mut m = crate::rig::Rigid::IDENTITY;
        if rows.len() == 12 && rows.iter().all(|v| v.is_finite()) {
            for k in 0..3 {
                m.r[k] = [rows[4 * k], rows[4 * k + 1], rows[4 * k + 2]];
                m.t[k] = rows[4 * k + 3];
            }
        }
        self.rig.set_offset(instance as usize, m);
    }

    /// How much of instance `instance` is drawn, 0..1: the raster tier
    /// dithers it, the tracer shows it from 0.5.
    #[wasm_bindgen(js_name = setInstanceOpacity)]
    pub fn set_instance_opacity(&mut self, instance: u32, opacity: f32) {
        self.pose_dirty = true;
        self.rig.set_opacity(instance as usize, opacity);
    }

    /// Props for the raster tier, drawn after the scene (see
    /// [`crate::raster::Raster::set_props`]). Their poses start hidden.
    /// Returns false if they did not fit.
    #[wasm_bindgen(js_name = setProps)]
    pub fn set_props(&mut self, triangles: &[u8], materials: &[f32], count: u32) -> bool {
        let Ok(ctx) = GpuContext::require() else {
            return false;
        };
        let ok = self
            .raster
            .as_mut()
            .is_some_and(|r| r.set_props(&ctx.queue, triangles, materials));
        let hidden = (
            [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            false,
            1.0,
        );
        self.props = vec![hidden; if ok { count as usize } else { 0 }];
        self.pose_dirty = true;
        ok
    }

    /// Place prop `k` (3x4 rows, row-major) and show or hide it.
    #[wasm_bindgen(js_name = setPropPose)]
    pub fn set_prop_pose(&mut self, k: u32, rows: &[f32], shown: bool) {
        let Some(p) = self.props.get_mut(k as usize) else {
            return;
        };
        if rows.len() == 12 {
            p.0 = [
                [rows[0], rows[1], rows[2], rows[3]],
                [rows[4], rows[5], rows[6], rows[7]],
                [rows[8], rows[9], rows[10], rows[11]],
            ];
        }
        p.1 = shown;
        self.pose_dirty = true;
    }

    /// Prop `k`'s opacity, 0..1: below 1 it dithers out in the raster tier, as a fading instance does.
    #[wasm_bindgen(js_name = setPropOpacity)]
    pub fn set_prop_opacity(&mut self, k: u32, opacity: f32) {
        if let Some(p) = self.props.get_mut(k as usize) {
            p.2 = opacity.clamp(0.0, 1.0);
            self.pose_dirty = true;
        }
    }

    /// The bench under the product (raster tier, studio look): a rounded
    /// rectangle `(cx, cy) ± (hx, hy)` mm with corner radius `corner`,
    /// fading in over `feather` mm from its edge, in display-encoded `rgb`
    /// at `strength`. `strength` 0 turns it off.
    #[wasm_bindgen(js_name = setBench)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_bench(
        &mut self,
        cx: f32,
        cy: f32,
        hx: f32,
        hy: f32,
        corner: f32,
        feather: f32,
        r: f32,
        g: f32,
        b: f32,
        strength: f32,
    ) {
        self.stage.bench = (strength > 0.0).then_some(crate::raster::Bench {
            center: [cx, cy],
            half: [hx, hy],
            corner,
            feather,
            color: [r, g, b],
            strength,
        });
    }

    /// The reach shell (raster tier): a sphere of `radius` mm about `(cx,
    /// cy, cz)`, cut at the floor and fading in over `soft` mm above it, in
    /// display-encoded `rgb`, `opacity` at its rim. `opacity` 0 turns it off.
    #[wasm_bindgen(js_name = setReach)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_reach(
        &mut self,
        cx: f32,
        cy: f32,
        cz: f32,
        radius: f32,
        r: f32,
        g: f32,
        b: f32,
        opacity: f32,
        soft: f32,
    ) {
        self.stage.reach = (opacity > 0.0 && radius > 0.0).then_some(crate::raster::Reach {
            center: [cx, cy, cz],
            radius,
            color: [r, g, b],
            opacity,
            soft,
        });
    }

    /// Pick the live material table: the offset of a colourway's first
    /// material in the table [`Renderer::load_scene`] was given.
    #[wasm_bindgen(js_name = setMaterialBase)]
    pub fn set_material_base(&mut self, base: u32) {
        self.pose_dirty = true;
        self.rig.set_material_base(base);
    }

    /// Set one material's finish in the raster tier, by its index in the
    /// table [`Renderer::load_scene`] was given (colourways included):
    /// positive a moulded grain (1 full), negative turned (-1 full), 0
    /// smooth. The tracer ignores it.
    #[wasm_bindgen(js_name = setFinish)]
    pub fn set_finish(&mut self, material: u32, finish: f32) {
        let Ok(ctx) = GpuContext::require() else {
            return;
        };
        if let Some(r) = self.raster.as_ref() {
            r.set_finish(&ctx.queue, material, finish);
            self.pose_dirty = true;
        }
    }

    /// Place the camera: eye, target, vertical field of view in radians. Z is up.
    #[wasm_bindgen(js_name = setCamera)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_camera(&mut self, ex: f32, ey: f32, ez: f32, tx: f32, ty: f32, tz: f32, fov: f32) {
        self.eye = [ex, ey, ez];
        self.look_at = [tx, ty, tz];
        self.fov = fov;
    }

    /// Renderer settings: backdrop theme (0 dark, 1 light), background mode
    /// (0 backdrop, 1 lighting environment, 2 black), the implicit ground
    /// plane at z = 0, the bounce ceiling, and the firefly clamp.
    #[wasm_bindgen(js_name = setLook)]
    pub fn set_look(
        &mut self,
        theme: u32,
        background: u32,
        ground: bool,
        max_depth: u32,
        firefly_clamp: f32,
    ) {
        self.look.theme = theme;
        self.look.background = background;
        self.look.ground = ground as u32;
        self.look.max_depth = max_depth.max(1);
        self.look.firefly_clamp = firefly_clamp;
    }

    /// The analytic gradient the scene is lit by: nine floats (zenith,
    /// horizon and ground radiance, linear RGB) and an overall intensity.
    #[wasm_bindgen(js_name = setEnvironment)]
    pub fn set_environment(&mut self, gradient: &[f32], intensity: f32) {
        if gradient.len() == 9 {
            self.look.env = Some([
                [gradient[0], gradient[1], gradient[2]],
                [gradient[3], gradient[4], gradient[5]],
                [gradient[6], gradient[7], gradient[8]],
            ]);
        }
        self.look.env_intensity = intensity;
    }

    /// The studio look (see [`crate::studio`]): `theme` 1 dark, 2 light, 0
    /// off. The rig is aimed at `(cx, cy, cz)` and sized by `diagonal`, the
    /// product's bounding-box diagonal in scene units (`units_per_metre` of
    /// them to a metre); `exposure` scales every panel. Off goes back to the
    /// scene's own look ([`Renderer::set_look`]) and lights on the next
    /// [`Renderer::load_scene`].
    #[wasm_bindgen(js_name = setStudio)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_studio(
        &mut self,
        theme: u32,
        cx: f32,
        cy: f32,
        cz: f32,
        diagonal: f32,
        units_per_metre: f32,
        exposure: f32,
    ) {
        self.studio = Theme::from_index(theme).map(|theme| Studio {
            theme,
            center: [cx, cy, cz],
            diagonal,
            units_per_metre,
            exposure,
        });
        self.studio_azimuth = f32::NAN;
        let bg = match self.studio {
            Some(st) => {
                let c = st.theme.page();
                [c[0], c[1], c[2], 1.0]
            }
            None => [0.0; 4],
        };
        self.page = bg;
    }

    /// How far past SDR white an HDR canvas may go (the display's headroom,
    /// e.g. 2 to 4 on an XDR panel); 1 keeps highlights at white. Only an
    /// `rgba16float` canvas uses it.
    #[wasm_bindgen(js_name = setHdr)]
    pub fn set_hdr(&mut self, headroom: f32) {
        self.headroom = if headroom.is_finite() {
            headroom.clamp(1.0, 16.0)
        } else {
            1.0
        };
    }

    fn write_blit_uniform(&self, ctx: &GpuContext, composited: bool) {
        self.write_blit_mode(ctx, composited as u32 as f32, self.trace_mix);
    }

    /// `mode`: 0 straight, 1 composited over the page, 2 premultiplied.
    /// What a young trace is laid over: the lit raster frame once there is
    /// one for this view, else the raster frame.
    fn under_view(&self) -> Option<&wgpu::TextureView> {
        if self.under_lit {
            return self.transfer.last();
        }
        self.raster
            .as_ref()
            .and_then(|r| r.last(crate::raster::MOTION))
    }

    /// `under`: how much of the source to show over the last raster frame.
    fn write_blit_mode(&self, ctx: &GpuContext, mode: f32, under: f32) {
        let extended = self.format == wgpu::TextureFormat::Rgba16Float;
        let under = if self.under_view().is_some() {
            under
        } else {
            1.0
        };
        let u: [f32; 12] = [
            self.page[0],
            self.page[1],
            self.page[2],
            self.page[3],
            self.headroom,
            extended as u32 as f32,
            mode,
            0.0,
            under,
            0.0,
            0.0,
            0.0,
        ];
        ctx.queue
            .write_buffer(&self.blit_bg, 0, bytemuck::cast_slice(&u));
    }

    /// Trace one pass and put the running average on the canvas.
    ///
    /// `frame` is 1-based: 1 starts a fresh average (call it after anything
    /// changed), each later frame adds one sample per pixel. A pending pose,
    /// visibility or colourway change is uploaded first — the instance
    /// records only. Returns a promise that resolves when the GPU has
    /// finished the pass, which is the caller's back-pressure and its clock.
    ///
    /// With `present` false the pass is traced and accumulated but the canvas
    /// keeps what it shows: the first passes of a fresh average are noisier
    /// than the draft they would replace.
    pub fn render(&mut self, frame: u32, present: bool) -> Result<js_sys::Promise, JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        let pipeline = pipeline()?;
        let res = self.scene.as_mut().ok_or_else(|| js_err("no scene"))?;
        let target = self.target.as_ref().ok_or_else(|| js_err("no target"))?;
        let frame = frame.max(1);

        if self.pose_dirty {
            res.write_geometry(ctx, NODES_SLAB, 0, &self.rig.records())
                .map_err(js_err)?;
            self.pose_dirty = false;
        }
        // In motion every pass is traced as a second frame: an even blend with
        // the last pass plus the tracer's own edge-aware filter, with a fresh
        // seed and jitter (frame 1 every pass would repeat one pattern), and
        // its primary hits written for the blend's reprojection.
        // Until the blend has a history (the start of a motion, or after a
        // resize) passes accumulate as usual from the caller's frame 1; after
        // that each pass is a second frame, blended once with the last.
        let blending = self.motion && self.taa_latest.is_some();
        let frame = if blending { 2 } else { frame };
        // A tiled sweep starts over once, at its first tile.
        let first_tile = self.tile.is_none_or(|t| t[0] == 0 && t[1] == 0);
        if frame == 1 && first_tile {
            res.reset_accumulation(ctx);
        }

        let mut state = GpuRenderState::new(frame);
        if let Some(t) = self.tile {
            state.set_scissor(t);
            // The denoiser reads the whole frame's hits: each tile writes its own.
            state.set_write_hits(true);
        }
        if self.motion {
            self.motion_passes = self.motion_passes.wrapping_add(1);
            state.seed = self.motion_passes;
        }
        if blending {
            let halton = |mut i: u32, b: u32| {
                let (mut f, mut r) = (1.0f32, 0.0f32);
                while i > 0 {
                    f /= b as f32;
                    r += f * (i % b) as f32;
                    i /= b;
                }
                r - 0.5
            };
            let i = self.motion_passes % 16 + 1;
            state.jitter_x = halton(i, 2);
            state.jitter_y = halton(i, 3);
            state.set_write_hits(true);
        }
        // A still frame that is shown is denoised, guided by its primary hits.
        let denoising = present && self.denoise_on && self.tri_instance_buf.is_some();
        if denoising {
            state.set_write_hits(true);
        }
        state.enable_edges = 0;
        // Still frames draw white noise. kosm's blue-noise pattern scrambles
        // its Sobol points the same way for every pixel and shifts them per
        // pixel by a two-channel mask, so at a few samples neighbouring
        // pixels share their error and it does not average out: measured on
        // the Pro, an area read about 10 % dark until some ten samples in,
        // against three with white noise. The motion blend keeps it, for its
        // even one-sample grain.
        if !self.motion {
            state.set_sample_pattern(kosm_render::sampler::SamplePattern::White);
        }
        state.stylize = 0;
        state.theme = self.look.theme;
        state.background_mode = self.look.background;
        state.ground_enabled = self.look.ground;
        state.max_depth = depth_for_frame(frame, self.look.max_depth);
        state.firefly_clamp = self.look.firefly_clamp;
        // A settling average drops sparkle as it lands (kosm's outlier cap).
        if !blending {
            state.set_outlier_cap(OUTLIER_CAP);
        }
        state.env_intensity = self.look.env_intensity;
        if let Some([zenith, horizon, ground]) = self.look.env {
            state.env_zenith = [zenith[0], zenith[1], zenith[2], 0.0];
            state.env_horizon = [horizon[0], horizon[1], horizon[2], 0.0];
            state.env_ground = [ground[0], ground[1], ground[2], 0.0];
        }
        if let Some(st) = self.studio {
            // The rig turns with the camera: re-place it when the camera has.
            let az = (self.eye[1] - st.center[1]).atan2(self.eye[0] - st.center[0]);
            if (az - self.studio_azimuth).abs() > 1e-5 || self.studio_azimuth.is_nan() {
                res.set_lights(ctx, &st.lights(az));
                self.studio_azimuth = az;
            }
            st.apply(&mut state);
        }
        let (w, h) = target.size;
        let camera = GpuCamera::new(self.eye, self.look_at, [0.0, 0.0, 1.0], self.fov, w, h);
        pipeline.render_resident_into(ctx, res, &camera, state, &target.view);

        // Stretch it onto the canvas. A surface that is not ready (hidden
        // tab, mid-resize) skips the blit; the pass still accumulated.
        // Motion blending folds this pass into the history and shows that.
        let mut shown = &target.view;
        if present && self.motion {
            let k = self.taa_latest.unwrap_or(0);
            let bg = match self.studio {
                Some(st) => {
                    let c = st.theme.page();
                    [c[0], c[1], c[2], 1.0]
                }
                None => [0.0; 4],
            };
            // Each instance's motion since the last blended pass, and the
            // camera it was seen from; identity and this camera when there
            // is no last pass (the blend resets then anyway).
            let poses = self.rig.instance_poses();
            let rows: Vec<[f32; 4]> = poses
                .iter()
                .enumerate()
                .flat_map(|(i, cur)| {
                    let m = match self.prev_poses.get(i) {
                        Some(prev) => prev.after(&cur.inverse()),
                        None => crate::rig::Rigid::IDENTITY,
                    };
                    (0..3).map(move |r| {
                        [
                            m.r[r][0] as f32,
                            m.r[r][1] as f32,
                            m.r[r][2] as f32,
                            m.t[r] as f32,
                        ]
                    })
                })
                .collect();
            let motion_bytes = (rows.len().max(1) * 16) as u64;
            if self
                .motion_buf
                .as_ref()
                .is_none_or(|b| b.size() < motion_bytes)
            {
                self.motion_buf = Some(ctx.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("viewer instance motion"),
                    size: motion_bytes.next_power_of_two(),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            let motion_buf = self.motion_buf.as_ref().expect("just made");
            if !rows.is_empty() {
                ctx.queue
                    .write_buffer(motion_buf, 0, bytemuck::cast_slice(&rows));
            }
            let aspect = w as f32 / h as f32;
            let cur_cam = taa_camera(self.eye, self.look_at, self.fov, aspect);
            let prev_cam = match self.prev_camera {
                Some((e, l, f)) => taa_camera(e, l, f, aspect),
                None => cur_cam,
            };
            let mut params = [0u32; (TAA_PARAM_BYTES / 4) as usize];
            params[0] = 0.15f32.to_bits();
            params[1] = 1.0f32.to_bits();
            params[2] = self.taa_latest.is_none() as u32;
            params[3] = self.tri_instance.len() as u32;
            for (i, v) in bg.iter().chain(&cur_cam).chain(&prev_cam).enumerate() {
                params[4 + i] = v.to_bits();
            }
            params[40] = poses.len() as u32;
            ctx.queue
                .write_buffer(&self.taa_params, 0, bytemuck::cast_slice(&params));

            let (hits, ids) = res.primary_hit_buffers();
            let tri_buf = self
                .tri_instance_buf
                .as_ref()
                .ok_or_else(|| js_err("no triangle table"))?;
            let group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("viewer taa"),
                layout: &self.taa_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&target.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&target.history[k]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&target.history[1 - k]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.taa_params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: hits.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: ids.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: tri_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: motion_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            let mut encoder = ctx.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.taa);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
            }
            ctx.queue.submit(Some(encoder.finish()));
            self.prev_poses = poses;
            self.prev_camera = Some((self.eye, self.look_at, self.fov));
            self.taa_latest = Some(1 - k);
            shown = &target.history[1 - k];
        }
        if denoising {
            let (hits, ids) = res.primary_hit_buffers();
            let tri_buf = self
                .tri_instance_buf
                .as_ref()
                .ok_or_else(|| js_err("no triangle table"))?;
            // The motion blend holds about MOTION_SAMPLES samples' worth.
            let samples = if self.motion {
                MOTION_SAMPLES
            } else {
                frame as f32
            };
            let sigma = DENOISE_SIGMA / samples.sqrt();
            let tris = self.tri_instance.len() as u32;
            let composited = self.motion as u32;
            // What would be shown -> scratch[0] -> scratch[1] -> scratch[0];
            // the motion history itself is left as it was.
            // A few-sample frame, whose edges were filtered within their
            // surfaces, then gets an anti-aliasing pass -> scratch[1].
            let keep =
                ((samples - KEEP_EDGES_FROM) / (KEEP_EDGES_BY - KEEP_EDGES_FROM)).clamp(0.0, 1.0);
            // A still frame is first decoded to linear light, filtered there
            // and encoded again by the last pass; the motion blend, already
            // laid over the page, is filtered as it is.
            let linear = composited == 0;
            let mut io: Vec<(&wgpu::TextureView, &wgpu::TextureView, i32, u32)> = Vec::new();
            let mut from = shown;
            let mut k = 0;
            if linear {
                io.push((from, &target.scratch[0], 1, 1));
                from = &target.scratch[0];
                k = 1;
            }
            let mut steps = vec![1, 2, 4];
            if keep < 1.0 {
                steps.push(0);
            }
            for step in steps {
                let to = &target.scratch[k];
                io.push((from, to, step, if linear { 4 } else { 0 }));
                from = to;
                k = 1 - k;
            }
            let last = io.len() - 1;
            if linear {
                io[last].3 |= 2;
            }
            let mut encoder = ctx.device.create_command_encoder(&Default::default());
            for (it, &(src, dst, step, flags)) in io.iter().enumerate() {
                let u: [u32; 8] = [
                    step as u32,
                    tris,
                    sigma.to_bits(),
                    composited,
                    keep.to_bits(),
                    flags,
                    0,
                    0,
                ];
                ctx.queue
                    .write_buffer(&self.denoise_params[it], 0, bytemuck::cast_slice(&u));
                let group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("viewer denoise"),
                    layout: &self.denoise_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(src),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(dst),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: self.denoise_params[it].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: hits.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: ids.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: tri_buf.as_entire_binding(),
                        },
                    ],
                });
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.denoise);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
            }
            ctx.queue.submit(Some(encoder.finish()));
            shown = io[last].1;
        }
        // A reduced-size trace is shown as light on the sharp raster frame.
        let mut lit = false;
        if present && self.light_transfer {
            if let Some(r) = self.raster.as_mut() {
                if let Some(full_size) = r.size(crate::raster::MOTION) {
                    let parts = RasterParts::of(
                        &self.rig,
                        self.studio,
                        self.eye,
                        &self.raster_lights,
                        &self.props,
                        self.stage,
                    );
                    let frame =
                        parts.frame(self.eye, self.look_at, self.fov, self.rig.material_base());
                    r.draw(
                        &ctx.device,
                        &ctx.queue,
                        crate::raster::LIGHT,
                        target.size,
                        &frame,
                    );
                    if let (Some(low), Some(full)) =
                        (r.last(crate::raster::LIGHT), r.last(crate::raster::MOTION))
                    {
                        self.transfer.run(
                            &ctx.device,
                            &ctx.queue,
                            shown,
                            low,
                            full,
                            full_size,
                            self.trace_mix,
                            TRANSFER_TOLERANCE,
                        );
                        self.under_lit = true;
                        lit = true;
                    }
                }
            }
        }
        if lit {
            self.write_blit_mode(ctx, 2.0, 1.0);
            if let Some(view) = self.transfer.last() {
                self.blit_to_canvas(ctx, view);
            }
        } else if present {
            self.write_blit_uniform(ctx, self.motion && self.taa_latest.is_some());
        }
        if present && !lit {
            self.blit_to_canvas(ctx, shown);
        }
        let queue = ctx.queue.clone();
        Ok(js_sys::Promise::new(&mut |resolve, _reject| {
            let resolve = Sendable(resolve);
            queue.on_submitted_work_done(move || {
                let resolve = resolve;
                let _ = resolve.0.call0(&JsValue::NULL);
            });
        }))
    }

    /// Put `shown` on the canvas through the blit (whose uniform the caller
    /// has written). A surface that is not ready (hidden tab, mid-resize) is
    /// skipped.
    fn blit_to_canvas(&self, ctx: &GpuContext, shown: &wgpu::TextureView) {
        let frame_tex = match Some(self.surface.get_current_texture()) {
            Some(
                wgpu::CurrentSurfaceTexture::Success(t)
                | wgpu::CurrentSurfaceTexture::Suboptimal(t),
            ) => Some(t),
            _ => None,
        };
        if let Some(frame_tex) = frame_tex {
            let view = frame_tex.texture.create_view(&Default::default());
            let mut encoder = ctx.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("viewer blit"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                let group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("viewer blit"),
                    layout: &self.blit_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(shown),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: self.blit_bg.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::TextureView(
                                self.under_view().unwrap_or(shown),
                            ),
                        },
                    ],
                });
                pass.set_pipeline(&self.blit);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            ctx.queue.submit(Some(encoder.finish()));
            ctx.queue.present(frame_tex);
        }
    }

    /// Trace only `[x, y, w, h]` of the frame from now on (a zero size: all
    /// of it). A frame traced in tiles is several passes at one frame
    /// number, each short enough not to hold up the next raster frame; the
    /// first, at the origin, starts the average over on frame 1.
    #[wasm_bindgen(js_name = setTile)]
    pub fn set_tile(&mut self, x: u32, y: u32, w: u32, h: u32) {
        self.tile = (w > 0 && h > 0).then_some([x, y, w, h]);
    }

    /// Show each trace from now on as light laid onto the last raster frame
    /// (see [`crate::raster::TRANSFER_WGSL`]) rather than as itself: for a
    /// trace at a fraction of the canvas's size, which converges sooner.
    /// `setTraceMix` is then how much of its light is added.
    #[wasm_bindgen(js_name = setLightTransfer)]
    pub fn set_light_transfer(&mut self, on: bool) {
        self.light_transfer = on;
    }

    /// How much of each traced frame shown from now on covers the last
    /// raster frame, 0 to 1 (1, the default: the trace alone). A young
    /// trace is laid over the raster frame it replaces, and takes over as
    /// its samples land.
    #[wasm_bindgen(js_name = setTraceMix)]
    pub fn set_trace_mix(&mut self, w: f32) {
        self.trace_mix = w.clamp(0.0, 1.0);
    }

    /// Draw the scene with the raster tier at `width` × `height` (the
    /// canvas's size) and show it: what a moving frame is. Resolves when the
    /// GPU is done.
    #[wasm_bindgen(js_name = renderRaster)]
    pub fn render_raster(&mut self, width: u32, height: u32) -> Result<js_sys::Promise, JsValue> {
        let ctx = GpuContext::require().map_err(js_err)?;
        let parts = RasterParts::of(
            &self.rig,
            self.studio,
            self.eye,
            &self.raster_lights,
            &self.props,
            self.stage,
        );
        let frame = parts.frame(self.eye, self.look_at, self.fov, self.rig.material_base());
        self.under_lit = false;
        let size = (width.max(1), height.max(1));
        let mut raster = self.raster.take();
        if let Some(r) = raster.as_mut() {
            if let Some(view) = r.draw(&ctx.device, &ctx.queue, crate::raster::MOTION, size, &frame)
            {
                self.write_blit_mode(ctx, 2.0, 1.0);
                self.blit_to_canvas(ctx, view);
            }
        }
        self.raster = raster;
        let queue = ctx.queue.clone();
        Ok(js_sys::Promise::new(&mut |resolve, _reject| {
            let resolve = Sendable(resolve);
            queue.on_submitted_work_done(move || {
                let resolve = resolve;
                let _ = resolve.0.call0(&JsValue::NULL);
            });
        }))
    }

    fn make_target(&mut self, ctx: &GpuContext, width: u32, height: u32) {
        if self
            .target
            .as_ref()
            .is_some_and(|t| t.size == (width, height))
        {
            return;
        }
        let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("viewer target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let history_tex: Vec<wgpu::Texture> = (0..4)
            .map(|_| {
                ctx.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("viewer taa history"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba16Float,
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
            })
            .collect();
        let history: Vec<wgpu::TextureView> = history_tex
            .iter()
            .map(|t| t.create_view(&Default::default()))
            .collect();
        let [h0, h1, s0, s1]: [wgpu::TextureView; 4] = history.try_into().expect("four");
        self.taa_latest = None;
        self.target = Some(Target {
            view,
            size: (width, height),
            history: [h0, h1],
            scratch: [s0, s1],
        });
    }
}

fn pipeline() -> Result<Rc<RayTracePipeline>, JsValue> {
    PIPELINE
        .with(|p| p.borrow().clone())
        .ok_or_else(|| js_err("init() has not resolved"))
}
