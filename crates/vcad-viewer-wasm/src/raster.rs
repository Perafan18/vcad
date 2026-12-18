//! The raster tier: the baked triangles drawn at the canvas's own
//! resolution. It is the picture by default, moving and at rest; the path
//! tracer takes over at rest only when the page asks for `trace`.
//!
//! It reads nothing the tracer owns. It keeps its own copy of the triangle
//! slab (the same 64-byte records, so a tool chunk is one more write) and of
//! the material table, takes each instance's pose from the rig every frame,
//! and is lit by the studio's own area lights and room fill. Shadows:
//! - floor: the product flattened from each panel into a coverage map and a
//!   blocker-height map, blurred into a pyramid; each floor pixel reads the
//!   level its panel's penumbra width calls for there;
//! - product: half-size SSAO plus PCSS shadow maps from the key and
//!   overhead panels, evaluated in the same half-size pass and blurred and
//!   upsampled with it.
//!
//! What it leaves out: inter-reflection (a fitted bounce term stands in),
//! the bevel and grain finish.
//!
//! Output is the tracer's: straight-alpha colour, AgX, display-encoded by
//! `pow(1/2.2)`, so the viewer's blit lays it over the page as it does a
//! traced frame. The 4x multisample resolve is premultiplied; the blit is
//! told so and divides it back out.

use kosm_render::gpu::{wgpu, GpuAreaLight, GpuMaterial};

/// The slot motion frames are drawn into, at the canvas's size.
pub const MOTION: usize = 0;
/// The slot drawn at the trace's size, for [`TRANSFER_WGSL`].
pub const LIGHT: usize = 1;

/// The most studio lights drawn.
pub const MAX_LIGHTS: usize = 4;
const SAMPLES: u32 = 4;
const COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const UNIFORM_BYTES: u64 = 4
    * (8 * 4
        + 4 * 4 * MAX_LIGHTS as u64
        + 4 * 4 * CASTERS as u64
        + 4 * 2 * MAX_AXES as u64
        + 4 * STAGE_VECS as u64);
/// The stage's vec4s at the end of the uniform (`stage` in the shader).
const STAGE_VECS: usize = 6;
/// Room for props (the scale reference) after the scene's triangles.
pub const PROP_TRIANGLES: usize = 8192;
/// Room for props' materials after the scene's table.
pub const PROP_MATERIALS: usize = 8;
/// Reach shell tessellation: rings pole to pole, and segments round.
const DOME_RINGS: u32 = 48;
const DOME_SEGMENTS: u32 = 96;
/// The most joint axes a turned surface is matched against.
pub const MAX_AXES: usize = 8;
/// The lights that cast shadows onto the product itself: the key and the
/// overhead panel (the two rims are thin strips low down, their shadows
/// slight).
const CASTERS: usize = 2;
/// The casters' depth maps, texels a side.
const CASTER_SIZE: u32 = 1024;

const WGSL: &str = r#"
struct Light { center: vec4<f32>, u: vec4<f32>, v: vec4<f32>, emission: vec4<f32> }
struct U {
    // xyz eye; w tan(fov/2).
    eye: vec4<f32>,
    // Camera basis; forward.w aspect, right.w near, up.w far.
    fwd: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    // rgb the room fill's radiance; w the light count.
    fill: vec4<f32>,
    // x the material base, y the instance count, z 1 when there is a
    // floor, w the bounce.
    misc: vec4<f32>,
    // x, y the radii the floor's shadow fades out between; z the half-width
    // of the square the shadow map covers; w the room fill's irradiance on
    // the floor (luminance).
    floor: vec4<f32>,
    pad: vec4<f32>,
    lights: array<Light, 4>,
    // Each caster's view of the product: eye (w near), right and up scaled
    // to uv per unit at unit depth (w far, and the light's half-size),
    // forward (w 1 when it casts).
    views: array<View, 2>,
    // The joint axes in the rest frame (the parts' own): origin (w 1 when
    // the slot is used) then unit direction, for turned surfaces' grooves.
    axes: array<vec4<f32>, 16>,
    // The stage. 0: the bench's rectangle on the floor (centre xy, half
    // extents zw; z 0 = no bench). 1: its colour (display-encoded) and
    // strength. 2: x its feather, y the floor quad's half-extent, z the
    // props' first material, w the bench's corner radius. 3: the reach
    // shell's centre and radius. 4: its colour and opacity (0 = off).
    // 5: x the shell's soft edge at the floor (mm).
    stage: array<vec4<f32>, 6>,
}
struct View { eye: vec4<f32>, right: vec4<f32>, up: vec4<f32>, fwd: vec4<f32> }
struct Tri {
    v0: vec3<f32>, n0: u32,
    v1: vec3<f32>, n1: u32,
    v2: vec3<f32>, n2: u32,
    material: u32, instance: u32, flags: u32, pad: u32,
}
// Per instance: three rows of local -> world, then (visible, opacity, 0, 0).
struct Pose { r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, flags: vec4<f32> }
struct Mat { color: vec4<f32>, params: vec4<f32> }

@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var<storage, read> tris: array<Tri>;
@group(0) @binding(2) var<storage, read> poses: array<Pose>;
@group(0) @binding(3) var<storage, read> mats: array<Mat>;

struct V {
    @builtin(position) pos: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) @interpolate(flat) material: u32,
    // The point in its part's own frame (mm), for surface grain that stays on the part as it moves.
    @location(3) local: vec3<f32>,
    // A turned surface's groove direction (world), round the joint axis it
    // was turned about; zero where there is none.
    @location(4) groove: vec3<f32>,
    // The instance's opacity (a tool fading out of its mount).
    @location(5) @interpolate(flat) fade: f32,
}

fn oct(bits: u32) -> vec3<f32> {
    let e = unpack2x16snorm(bits);
    var v = vec3<f32>(e, 1.0 - abs(e.x) - abs(e.y));
    let t = max(-v.z, 0.0);
    v.x += select(t, -t, v.x >= 0.0);
    v.y += select(t, -t, v.y >= 0.0);
    return normalize(v);
}

fn clip_of(w: vec3<f32>) -> vec4<f32> {
    let p = w - u.eye.xyz;
    let z = dot(p, u.fwd.xyz);
    let near = u.right.w;
    let far = u.up.w;
    return vec4<f32>(
        dot(p, u.right.xyz) / (u.eye.w * u.fwd.w),
        dot(p, u.up.xyz) / u.eye.w,
        far * (z - near) / (far - near),
        z,
    );
}

struct Corner { ok: bool, world: vec3<f32>, normal: vec3<f32>, material: u32, local: vec3<f32>, groove: vec3<f32>, fade: f32 }

// Triangle corner `vi` in the world, or not ok for a hidden instance or an
// unused slot of the slab's spare room (two corners equal).
fn corner(vi: u32) -> Corner {
    var c: Corner;
    c.ok = false;
    let t = tris[vi / 3u];
    let k = vi % 3u;
    if t.instance >= u32(u.misc.y) || all(t.v0 == t.v1) { return c; }
    let pose = poses[t.instance];
    if pose.flags.x < 0.5 { return c; }
    var lp = t.v0;
    var nb = t.n0;
    if k == 1u { lp = t.v1; nb = t.n1; }
    if k == 2u { lp = t.v2; nb = t.n2; }
    var n = normalize(cross(t.v1 - t.v0, t.v2 - t.v0));
    if (t.flags & 1u) != 0u { n = oct(nb); }
    let h = vec4<f32>(lp, 1.0);
    c.world = vec3<f32>(dot(pose.r0, h), dot(pose.r1, h), dot(pose.r2, h));
    c.normal = vec3<f32>(dot(pose.r0.xyz, n), dot(pose.r1.xyz, n), dot(pose.r2.xyz, n));
    c.material = u32(u.misc.x) + t.material;
    // A prop's material is its own, after the scene's tables.
    if (t.flags & 2u) != 0u { c.material = u32(u.stage[2].z) + t.material; }
    c.fade = pose.flags.y;
    c.local = lp;
    // Turned about the joint axis whose barrel or face this is: a barrel's
    // normal points away from its axis, a faced end's lies along it; nearer
    // axes win a tie. The grooves run round that axis either way.
    var best = 1e9;
    var g = vec3<f32>(0.0);
    for (var a = 0u; a < 8u; a++) {
        let o = u.axes[2u * a];
        if o.w < 0.5 { continue; }
        let ax = u.axes[2u * a + 1u].xyz;
        let d = lp - o.xyz;
        let radial = d - ax * dot(d, ax);
        let rl = length(radial);
        if rl < 1e-3 { continue; }
        let barrel = 1.0 - abs(dot(n, radial / rl));
        let face = 1.0 - abs(dot(n, ax));
        let score = min(barrel, face) + rl / 400.0;
        if score < best {
            best = score;
            g = cross(ax, radial / rl);
        }
    }
    if best > 0.35 { g = vec3<f32>(0.0); }
    c.groove = vec3<f32>(dot(pose.r0.xyz, g), dot(pose.r1.xyz, g), dot(pose.r2.xyz, g));
    c.ok = true;
    return c;
}

@vertex fn vs(@builtin(vertex_index) vi: u32) -> V {
    return vertex(vi);
}

fn vertex(vi: u32) -> V {
    var o: V;
    o.pos = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    let c = corner(vi);
    if !c.ok { return o; }
    o.pos = clip_of(c.world);
    o.world = c.world;
    o.normal = c.normal;
    o.material = c.material;
    o.local = c.local;
    o.groove = c.groove;
    o.fade = c.fade;
    return o;
}

// As `vs`, with anything more than half faded left out: the occlusion's
// view, which has no coverage to dither.
@vertex fn vs_solid(@builtin(vertex_index) vi: u32) -> V {
    var o = vertex(vi);
    if o.fade < 0.5 { o.pos = vec4<f32>(0.0, 0.0, 0.0, 1.0); }
    return o;
}

// The shadow map: the product flattened onto the floor (z = 0) from each
// light's centre, light k into channel k, over the square of half-width
// floor.z. One target takes the coverage, the other the blocker's height
// as a share of the light's, both kept at their largest: the highest
// blocker over a texel wins, since its edge is the one that throws the
// penumbra out across the floor (a wall's top, not its foot). Blurred
// afterwards into a pyramid of widths the floor reads its penumbra from.
struct S {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) k: u32,
    @location(1) f: f32,
    @location(2) @interpolate(flat) fade: f32,
}
struct SO { @location(0) cover: vec4<f32>, @location(1) low: vec4<f32> }

@vertex fn vs_shadow(@builtin(vertex_index) vi: u32, @builtin(instance_index) k: u32) -> S {
    var o: S;
    o.k = k;
    o.pos = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    let c = corner(vi);
    if !c.ok { return o; }
    let lc = u.lights[k].center.xyz;
    let w = vec3<f32>(c.world.xy, max(c.world.z, 0.0));
    let h = lc.z - w.z;
    if h <= 1e-4 { return o; }
    let p = lc + (w - lc) * (lc.z / h);
    o.pos = vec4<f32>(p.xy / u.floor.z, 0.5, 1.0);
    o.f = clamp(w.z / lc.z, 0.0, 0.98);
    o.fade = c.fade;
    return o;
}

@fragment fn fs_shadow(s: S) -> SO {
    var o: SO;
    o.cover = vec4<f32>(0.0);
    o.low = vec4<f32>(0.0);
    o.cover[s.k] = s.fade;
    o.low[s.k] = s.f * s.fade;
    return o;
}

// A caster's depth map: the product seen from the light's centre, the
// distance along its view stored linearly (as a share of near..far).
struct LD { @builtin(position) pos: vec4<f32>, @location(0) d: f32 }
@vertex fn vs_light(@builtin(vertex_index) vi: u32, @builtin(instance_index) k: u32) -> LD {
    var o: LD;
    o.pos = vec4<f32>(0.0, 0.0, 2.0, 1.0);
    let c = corner(vi);
    if !c.ok || c.fade < 0.5 { return o; }
    let view = u.views[k];
    let e = c.world - view.eye.xyz;
    let z = max(dot(e, view.fwd.xyz), 1e-4);
    o.d = clamp((z - view.eye.w) / (view.right.w - view.eye.w), 0.0, 1.0);
    o.pos = vec4<f32>(2.0 * dot(e, view.right.xyz), 2.0 * dot(e, view.up.xyz), o.d * z, z);
    return o;
}
@fragment fn fs_light(i: LD) -> @builtin(frag_depth) f32 {
    return i.d;
}

@group(1) @binding(0) var occ: texture_2d_array<f32>;
@group(1) @binding(1) var occ_smp: sampler;
@group(1) @binding(2) var lows: texture_2d_array<f32>;

// The blur pyramid's widths, σ in texels: layer 0 the bare silhouette.
const LEVELS: i32 = 6;
const SIGMAS = array<f32, 6>(0.0, 2.0, 6.0, 18.0, 54.0, 160.0);

// The (fractional) layer of the pyramid blurred by `sigma` texels.
fn level_of(sigma: f32) -> f32 {
    if sigma <= 2.0 { return max(sigma, 0.0) / 2.0; }
    return min(1.0 + log(sigma / 2.0) / log(3.0), f32(LEVELS - 1));
}

fn layer(uv: vec2<f32>, l: i32) -> vec4<f32> {
    return textureSampleLevel(occ, occ_smp, uv, l, 0.0);
}

struct F { @builtin(position) pos: vec4<f32>, @location(0) world: vec3<f32> }

@vertex fn vs_floor(@builtin(vertex_index) vi: u32) -> F {
    var q = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
    );
    var o: F;
    o.world = vec3<f32>(q[vi] * max(u.floor.z, u.stage[2].y), 0.0);
    o.pos = clip_of(o.world);
    return o;
}

// The catcher floor, as the tracer's: black, covered by the share of the
// light reaching it that the product blocks.
@fragment fn fs_floor(f: F) -> @location(0) vec4<f32> {
    // The bench: a rounded rectangle of desk top, faded out over its
    // feather so no edge shows, shadows lying on it as on the page.
    var bench = 0.0;
    if u.stage[0].z > 0.0 {
        let r = u.stage[2].w;
        let q = abs(f.world.xy - u.stage[0].xy) - (u.stage[0].zw - vec2<f32>(r));
        let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
        let t = clamp(-d / max(u.stage[2].x, 1.0), 0.0, 1.0);
        bench = u.stage[1].w * t * t * (3.0 - 2.0 * t);
    }
    let shadow = floor_shadow(f);
    // Premultiplied, as the resolve is read: the bench's colour under the
    // shadow's darkening, over whatever the page is.
    let a = 1.0 - (1.0 - bench) * (1.0 - shadow);
    if a <= 0.0 { discard; }
    return vec4<f32>(u.stage[1].rgb * bench * (1.0 - shadow), a);
}

// The share of the page the product's shadow darkens at this floor point.
fn floor_shadow(f: F) -> f32 {
    let fade = 1.0 - smoothstep(u.floor.x, u.floor.y, length(f.world.xy));
    if fade <= 0.0 || any(abs(f.world.xy) >= vec2<f32>(u.floor.z)) { return 0.0; }
    let uv = vec2<f32>(0.5 + 0.5 * f.world.x / u.floor.z, 0.5 - 0.5 * f.world.y / u.floor.z);
    // The blockers' height near here: read where there is enough of them,
    // a wider average where there is not.
    let c3 = layer(uv, 3);
    let c5 = layer(uv, 5);
    let g3 = textureSampleLevel(lows, occ_smp, uv, 3, 0.0);
    let g5 = textureSampleLevel(lows, occ_smp, uv, 5, 0.0);
    let near = g3 / max(c3, vec4<f32>(1e-4));
    let far = g5 / max(c5, vec4<f32>(1e-4));
    let g = clamp(mix(far, near, clamp(c3 * 4.0, vec4<f32>(0.0), vec4<f32>(1.0))), vec4<f32>(0.0), vec4<f32>(0.98));
    // Each light's penumbra: its half-size times h / (light height - h),
    // a disc of that radius blurring as σ = radius / 2.
    let per_texel = f32(textureDimensions(occ).x) / (2.0 * u.floor.z);
    var o = vec4<f32>(0.0);
    for (var k = 0; k < 4; k++) {
        let L = u.lights[k];
        let half = 0.5 * (length(L.u.xyz) + length(L.v.xyz));
        let frac = g[k];
        let sigma = 0.5 * half * frac / (1.0 - frac) * per_texel;
        let l = level_of(sigma);
        let l0 = i32(floor(l));
        let l1 = min(l0 + 1, LEVELS - 1);
        o[k] = mix(layer(uv, l0)[k], layer(uv, l1)[k], l - f32(l0));
    }
    let lum = vec3<f32>(0.2126, 0.7152, 0.0722);
    var open = u.floor.w;
    // The sky is shut out about as much as the lights are, on average,
    // and near the product by how much of the floor around is under it,
    // seen from overhead (light 1): the room fill's contact shadow.
    let around = 0.5 * (c3.y + layer(uv, 4).y);
    var lit = u.floor.w * (1.0 - max(0.25 * (o.x + o.y + o.z + o.w), around));
    let count = u32(u.fill.w);
    for (var k = 0u; k < count; k++) {
        let L = u.lights[k];
        let d = L.center.xyz - f.world;
        let dist2 = max(dot(d, d), 1e-6);
        let wi = d / sqrt(dist2);
        let ln = normalize(cross(L.u.xyz, L.v.xyz));
        let area = 4.0 * length(cross(L.u.xyz, L.v.xyz));
        if wi.z <= 0.0 { continue; }
        let e = dot(L.emission.rgb, lum) * wi.z * abs(dot(wi, ln)) * area / dist2;
        open += e;
        lit += e * (1.0 - o[k]);
    }
    if open <= 0.0 { return 0.0; }
    return clamp(1.0 - lit / open, 0.0, 1.0) * fade;
}

// The reach shell: a sphere about the shoulder, cut at the floor, drawn
// see-through over the frame (premultiplied), brighter toward its rim
// and fading out where it meets the floor. Back half then front half.
struct D { @builtin(position) pos: vec4<f32>, @location(0) world: vec3<f32> }
@vertex fn vs_dome(@builtin(vertex_index) vi: u32) -> D {
    let quad = vi / 6u;
    let k = vi % 6u;
    let ring = quad / SEGMENTS;
    let seg = quad % SEGMENTS;
    var di = array<u32, 6>(0u, 1u, 0u, 0u, 1u, 1u);
    var dj = array<u32, 6>(0u, 0u, 1u, 1u, 0u, 1u);
    let i = ring + di[k];
    let j = seg + dj[k];
    let th = 3.14159265 * f32(i) / f32(RINGS);
    let ph = 6.2831853 * f32(j) / f32(SEGMENTS);
    let n = vec3<f32>(sin(th) * cos(ph), sin(th) * sin(ph), cos(th));
    var o: D;
    o.world = u.stage[3].xyz + n * u.stage[3].w;
    o.pos = clip_of(o.world);
    return o;
}
@fragment fn fs_dome(d: D) -> @location(0) vec4<f32> {
    let soft = max(u.stage[5].x, 1.0);
    let ground = smoothstep(0.0, soft, d.world.z);
    if ground <= 0.0 { discard; }
    let n = normalize(d.world - u.stage[3].xyz);
    let v = normalize(u.eye.xyz - d.world);
    let rim = pow(1.0 - abs(dot(n, v)), 2.0);
    let a = clamp(u.stage[4].w * (0.3 + 0.7 * rim) * ground, 0.0, 1.0);
    return vec4<f32>(u.stage[4].rgb * a, a);
}

const PI: f32 = 3.14159265;

// Ambient occlusion, screen-space, at half the frame's size: a pass that
// records each pixel's normal and distance along the view, one that counts
// how much of a hemisphere of nearby points is behind the surfaces drawn,
// and a blur that keeps to its own surface. u.pad: x the sampling radius
// (world units), y and z one frame pixel in uv.
@fragment fn fs_gbuf(i: V) -> @location(0) vec4<f32> {
    var n = normalize(i.normal);
    if dot(n, u.eye.xyz - i.world) < 0.0 { n = -n; }
    return vec4<f32>(n, dot(i.world - u.eye.xyz, u.fwd.xyz));
}

struct Q { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs_full(@builtin(vertex_index) i: u32) -> Q {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Q;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

@group(1) @binding(3) var ta: texture_2d<f32>;
@group(1) @binding(4) var tb: texture_2d<f32>;
@group(1) @binding(5) var ts: sampler;
@group(1) @binding(6) var casters: texture_depth_2d_array;
@group(1) @binding(7) var cmp: sampler_comparison;

// How much of caster k's panel a point sees, PCSS style: the blockers
// between it and the panel found in the depth map, their mean distance
// giving the penumbra's width (the panel's half-size times 1/blocker -
// 1/point, in the map's uv), then that much of the map compared.
fn visibility(k: i32, p: vec3<f32>, n: vec3<f32>, spin: f32) -> f32 {
    let view = u.views[k];
    if view.fwd.w < 0.5 { return 1.0; }
    let near = view.eye.w;
    let far = view.right.w;
    let half = view.up.w;
    let q = p + n * (0.004 * (far - near));
    let e = q - view.eye.xyz;
    let z = dot(e, view.fwd.xyz);
    if z <= near { return 1.0; }
    let uv = vec2<f32>(0.5 + dot(e, view.right.xyz) / z, 0.5 - dot(e, view.up.xyz) / z);
    let zr = (z - near) / (far - near);
    let scale = length(view.right.xyz);
    let size = f32(textureDimensions(casters).x);
    let search = scale * half * (1.0 / near - 1.0 / z);
    var sum = 0.0;
    var found = 0.0;
    let taps = 12;
    for (var i = 0; i < taps; i++) {
        let r = sqrt((f32(i) + 0.5) / f32(taps));
        let a = f32(i) * 2.3999632 + spin;
        let at = uv + search * r * vec2<f32>(cos(a), sin(a));
        let texel = clamp(vec2<i32>(at * size), vec2<i32>(0), vec2<i32>(i32(size) - 1));
        let d = textureLoad(casters, texel, k, 0);
        if d < zr - 0.002 {
            sum += d;
            found += 1.0;
        }
    }
    if found < 0.5 { return 1.0; }
    let zb = near + (sum / found) * (far - near);
    let pen = max(scale * half * (1.0 / zb - 1.0 / z), 1.5 / size);
    var lit = 0.0;
    let pcf = 16;
    for (var i = 0; i < pcf; i++) {
        let r = sqrt((f32(i) + 0.5) / f32(pcf));
        let a = f32(i) * 2.3999632 + spin;
        let at = uv + pen * r * vec2<f32>(cos(a), sin(a));
        lit += textureSampleCompareLevel(casters, cmp, at, k, zr - 0.002);
    }
    return lit / f32(pcf);
}

fn world_at(uv: vec2<f32>, z: f32) -> vec3<f32> {
    let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    return u.eye.xyz + z * (u.fwd.xyz + ndc.x * u.eye.w * u.fwd.w * u.right.xyz + ndc.y * u.eye.w * u.up.xyz);
}

@fragment fn fs_ao(q: Q) -> @location(0) vec4<f32> {
    let dims = vec2<f32>(textureDimensions(ta));
    let g = textureLoad(ta, vec2<i32>(q.pos.xy), 0);
    if g.w <= 0.0 { return vec4<f32>(1.0); }
    let p = world_at(q.uv, g.w);
    let n = g.xyz;
    let r = u.pad.x;
    // A frame about the normal, turned per pixel through all sixteen turns
    // of a 4x4 tile, which the blur's 4x4 window then averages back out.
    let t0 = normalize(select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(n.x) > 0.7) - n * select(n.x, n.y, abs(n.x) > 0.7));
    let b0 = cross(n, t0);
    let bayer = array<f32, 16>(0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0);
    let cell = vec2<u32>(q.pos.xy) % vec2<u32>(4u);
    let spin = 6.2831853 * (bayer[cell.y * 4u + cell.x] + 0.5) / 16.0;
    let t = cos(spin) * t0 + sin(spin) * b0;
    let b = cross(n, t);
    var occ = 0.0;
    let taps = 16;
    for (var i = 0; i < taps; i++) {
        let fi = (f32(i) + 0.5) / f32(taps);
        // Cosine-weighted directions on a golden-angle spiral, reaching
        // further out the further along.
        let a = f32(i) * 2.3999632;
        let s = sqrt(fi);
        let d = s * cos(a) * t + s * sin(a) * b + sqrt(1.0 - fi) * n;
        let reach = r * mix(0.15, 1.0, fi * fi);
        let w = p + n * (0.02 * r) + d * reach;
        let e = w - u.eye.xyz;
        let z = dot(e, u.fwd.xyz);
        if z <= 0.0 { continue; }
        let sx = dot(e, u.right.xyz) / (z * u.eye.w * u.fwd.w);
        let sy = dot(e, u.up.xyz) / (z * u.eye.w);
        let suv = vec2<f32>(0.5 + 0.5 * sx, 0.5 - 0.5 * sy);
        if any(suv < vec2<f32>(0.0)) || any(suv > vec2<f32>(1.0)) { continue; }
        let sz = textureLoad(ta, vec2<i32>(suv * dims), 0).w;
        if sz <= 0.0 || sz >= z - 0.01 * r { continue; }
        // Only what is near counts: a surface far in front shuts out none.
        occ += clamp(1.0 - (z - sz - r) / r, 0.0, 1.0);
    }
    let ao = clamp(1.0 - AO_STRENGTH * occ / f32(taps), 0.0, 1.0);
    return vec4<f32>(ao, visibility(0, p, n, spin), visibility(1, p, n, spin), 1.0);
}

@fragment fn fs_ao_blur(q: Q) -> @location(0) vec4<f32> {
    let c = vec2<i32>(q.pos.xy);
    let dims = vec2<i32>(textureDimensions(ta));
    let g = textureLoad(tb, c, 0);
    if g.w <= 0.0 { return vec4<f32>(1.0); }
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var y = -2; y <= 1; y++) {
        for (var x = -2; x <= 1; x++) {
            let at = clamp(c + vec2<i32>(x, y), vec2<i32>(0), dims - 1);
            let h = textureLoad(tb, at, 0);
            if h.w <= 0.0 { continue; }
            let w = exp(-abs(h.w - g.w) / (0.02 * g.w)) * max(dot(h.xyz, g.xyz), 0.0);
            acc += w * textureLoad(ta, at, 0);
            wsum += w;
        }
    }
    return acc / max(wsum, 1e-4);
}

fn agx(x: vec3<f32>) -> vec3<f32> {
    let inset = mat3x3<f32>(
        vec3<f32>(0.842479062253094, 0.0423282422610123, 0.0423756549057051),
        vec3<f32>(0.0784335999999992, 0.878468636469772, 0.0784336),
        vec3<f32>(0.0792237451477643, 0.0791661274605434, 0.879142973793104),
    );
    let outset = mat3x3<f32>(
        vec3<f32>(1.19687900512017, -0.0528968517574562, -0.0529716355144438),
        vec3<f32>(-0.0980208811401368, 1.15190312990417, -0.0980434501171241),
        vec3<f32>(-0.0990297440797205, -0.0989611768448433, 1.15107367264116),
    );
    let min_ev = -12.47393;
    let max_ev = 4.026069;
    var v = inset * max(x, vec3<f32>(1e-10));
    v = clamp(log2(v), vec3<f32>(min_ev), vec3<f32>(max_ev));
    v = (v - min_ev) / (max_ev - min_ev);
    let v2 = v * v;
    let v4 = v2 * v2;
    v = 15.5 * v4 * v2 - 40.14 * v4 * v + 31.96 * v4 - 6.868 * v2 * v + 0.4298 * v2 + 0.1191 * v - 0.00232;
    // The look (Blender's, in the same place): a power for contrast, so a
    // dark colourway reads dark rather than AgX's lifted grey, and a
    // saturation to give back what the power takes.
    v = pow(max(v, vec3<f32>(0.0)), vec3<f32>(LOOK_POWER));
    let luma = dot(v, vec3<f32>(0.2126, 0.7152, 0.0722));
    v = luma + LOOK_SATURATION * (v - luma);
    v = outset * v;
    return clamp(pow(max(v, vec3<f32>(0.0)), vec3<f32>(2.2)), vec3<f32>(0.0), vec3<f32>(1.0));
}

const WRAP: f32 = 0.5;
// Moulded grain (materials whose grain > 0): cell size and depth in mm, and
// how far the height swings the roughness (a share of it, either way).
const GRAIN_CELL: f32 = 0.9;
const GRAIN_DEPTH: f32 = 0.08;
const GRAIN_ROUGH: f32 = 0.25;
// Turned finish (materials whose finish < 0): how far a strength of 1 draws
// the lobe out across the grooves and in along them (alpha x / and / this).
const TURN_SPREAD: f32 = 3.0;
const SCATTER_TINT: vec3<f32> = vec3<f32>(1.0, 0.93, 0.85);
const LOOK_POWER: f32 = 1.35;
const LOOK_SATURATION: f32 = 1.1;
const AO_DIRECT: f32 = 0.6;
const DIRECT_GAIN: f32 = 1.0;
const AO_STRENGTH: f32 = 1.6;

// Value noise in [0, 1], smooth, from a cheap hash of the lattice.
fn hash3(p: vec3<f32>) -> f32 {
    var q = fract(p * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}
fn vnoise(p: vec3<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let w = f * f * (3.0 - 2.0 * f);
    let x00 = mix(hash3(i), hash3(i + vec3<f32>(1.0, 0.0, 0.0)), w.x);
    let x10 = mix(hash3(i + vec3<f32>(0.0, 1.0, 0.0)), hash3(i + vec3<f32>(1.0, 1.0, 0.0)), w.x);
    let x01 = mix(hash3(i + vec3<f32>(0.0, 0.0, 1.0)), hash3(i + vec3<f32>(1.0, 0.0, 1.0)), w.x);
    let x11 = mix(hash3(i + vec3<f32>(0.0, 1.0, 1.0)), hash3(i + vec3<f32>(1.0, 1.0, 1.0)), w.x);
    return mix(mix(x00, x10, w.y), mix(x01, x11, w.y), w.z);
}

// A moulded-in grain (a fine spark-eroded texture): a height field over the
// part's own frame, two octaves, each faded out as its cells shrink toward a
// pixel so it never shimmers, and turned into a normal by the screen-space
// derivatives (Mikkelsen's bump mapping without a parameterisation). `amount`
// is the material's grain, 0 for none. Returns the bent normal and the
// height's (-1..1) share of the roughness to add.
fn grain_normal(n: vec3<f32>, world: vec3<f32>, local: vec3<f32>, amount: f32) -> vec4<f32> {
    let fp = length(fwidth(local));
    let fine = (vnoise(local / GRAIN_CELL) - 0.5) * (1.0 - smoothstep(0.35 * GRAIN_CELL, GRAIN_CELL, fp));
    let coarse = (vnoise(local / (2.7 * GRAIN_CELL) + 17.0) - 0.5)
        * (1.0 - smoothstep(0.35 * 2.7 * GRAIN_CELL, 2.7 * GRAIN_CELL, fp));
    let h = amount * GRAIN_DEPTH * (fine + 0.6 * coarse);
    let dx = dpdx(world);
    let dy = dpdy(world);
    let r1 = cross(dy, n);
    let r2 = cross(n, dx);
    let det = dot(dx, r1);
    let g = sign(det) * (dpdx(h) * r1 + dpdy(h) * r2);
    let bent = normalize(abs(det) * n - g);
    let ok = abs(det) > 1e-12 && amount > 0.0;
    return vec4<f32>(select(n, bent, ok), select(0.0, 2.0 * (fine + 0.6 * coarse), ok));
}

fn ggx_d(nh: f32, a: f32) -> f32 {
    let a2 = a * a;
    let d = nh * nh * (a2 - 1.0) + 1.0;
    return a2 / (PI * d * d);
}

fn smith(nv: f32, nl: f32, a: f32) -> f32 {
    let k = a * 0.5;
    return (nv / (nv * (1.0 - k) + k)) * (nl / (nl * (1.0 - k) + k));
}

// The half-size occlusion at this pixel: its four nearest texels, each
// as far as it lies on this surface (by distance along the view).
fn ao_at(pos: vec2<f32>, world: vec3<f32>) -> vec4<f32> {
    let z = dot(world - u.eye.xyz, u.fwd.xyz);
    let dims = vec2<i32>(textureDimensions(ta));
    let x = pos * u.pad.yz * vec2<f32>(dims) - 0.5;
    let i0 = vec2<i32>(floor(x));
    let f = fract(x);
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var j = 0; j < 4; j++) {
        let o = vec2<i32>(j % 2, j / 2);
        let q = clamp(i0 + o, vec2<i32>(0), dims - 1);
        let gz = textureLoad(tb, q, 0).w;
        let bw = select(1.0 - f.x, f.x, o.x == 1) * select(1.0 - f.y, f.y, o.y == 1);
        let w = (bw + 1e-3) * select(exp(-abs(gz - z) / (0.01 * z)), 0.0, gz <= 0.0);
        acc += w * textureLoad(ta, q, 0);
        wsum += w;
    }
    return select(vec4<f32>(1.0), acc / wsum, wsum > 1e-6);
}

struct FO { @location(0) color: vec4<f32>, @builtin(sample_mask) mask: u32 }

@fragment fn fs(i: V) -> FO {
    var out: FO;
    // A fading instance covers that share of the pixel's four samples,
    // dithered over a 4x4 tile so the steps between them blend away.
    out.mask = 0xFu;
    if i.fade < 0.999 {
        let bayer = array<f32, 16>(0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0);
        let cell = vec2<u32>(i.pos.xy) % vec2<u32>(4u);
        let n = u32(clamp(floor(i.fade * 4.0 + (bayer[cell.y * 4u + cell.x] + 0.5) / 16.0), 0.0, 4.0));
        if n == 0u { discard; }
        out.mask = (0xFu >> (4u - n)) << (cell.x % (5u - n));
    }
    let shade = ao_at(i.pos.xy, i.world);
    let ao = shade.x;
    let m = mats[i.material];
    let albedo = m.color.rgb;
    let metallic = m.params.x;
    let v = normalize(u.eye.xyz - i.world);
    var n0 = normalize(i.normal);
    if dot(n0, v) < 0.0 { n0 = -n0; }
    // The material's finish: grain when positive, turned (anisotropic) when
    // negative, its size the strength.
    let grain = max(m.color.w, 0.0);
    let gr = grain_normal(n0, i.world, i.local, grain);
    var n = gr.xyz;
    if dot(n, v) < 0.0 { n = n0; }
    let rough = clamp(m.params.y * (1.0 + GRAIN_ROUGH * grain * gr.w), 0.04, 1.0);
    // Turned: the highlight drawn out across the grooves, tight along them.
    var tg = i.groove - n * dot(i.groove, n);
    let turned = select(0.0, -m.color.w, m.color.w < 0.0 && dot(tg, tg) > 1e-6);
    tg = select(vec3<f32>(1.0, 0.0, 0.0), normalize(tg), dot(tg, tg) > 1e-6);
    let bg = cross(n, tg);
    let nv = max(dot(n, v), 1e-3);
    let f0 = mix(vec3<f32>(0.04), albedo, metallic);
    let diffuse = albedo * (1.0 - metallic);
    var c = vec3<f32>(0.0);
    var surround = vec3<f32>(0.0);
    let count = u32(u.fill.w);
    for (var k = 0u; k < count; k++) {
        let L = u.lights[k];
        let d = L.center.xyz - i.world;
        let dist2 = max(dot(d, d), 1e-6);
        let dist = sqrt(dist2);
        let l = d / dist;
        let nl = dot(n, l);
        let ln = normalize(cross(L.u.xyz, L.v.xyz));
        let area = 4.0 * length(cross(L.u.xyz, L.v.xyz));
        let cos_l = abs(dot(ln, l));
        surround += L.emission.rgb * area * cos_l / dist2;
        var seen = 1.0;
        if k == 0u { seen = shade.y; }
        if k == 1u { seen = shade.z; }
        // Light that enters a pale plastic scatters and comes out a little
        // past where the surface turns away: wrapped diffuse, as much as the
        // material is pale (a black one swallows it), the energy kept.
        let wrap = WRAP * dot(diffuse, vec3<f32>(0.2126, 0.7152, 0.0722));
        let nd = max(nl + wrap, 0.0) / ((1.0 + wrap) * (1.0 + wrap));
        if nd <= 0.0 { continue; }
        // Irradiance from the panel, as a point at its centre, as much of
        // it as is not shut out.
        let e = L.emission.rgb * area * cos_l / dist2 * seen;
        // The scattered light comes back warmed a touch by the depth it
        // travelled, most where it wrapped round.
        let warm = mix(vec3<f32>(1.0), SCATTER_TINT, clamp(wrap - nl, 0.0, 1.0));
        c += e * nd * diffuse / PI * warm * (1.0 - f0);
        // Specular from the point of the panel nearest the reflected ray
        // (Karis' representative point), so a satin surface shows the
        // softbox's shape — a band down a cylinder — not a vague glow; the
        // lobe widened by the panel's short side to keep its energy.
        let rr = reflect(-v, n);
        let hu = length(L.u.xyz);
        let hv = length(L.v.xyz);
        let du = L.u.xyz / hu;
        let dv = L.v.xyz / hv;
        let denom = dot(rr, ln);
        var t = dot(rr, d);
        if abs(denom) > 1e-4 { t = dot(d, ln) / denom; }
        let hit = i.world + rr * max(t, 0.0) - L.center.xyz;
        let rep = L.center.xyz + du * clamp(dot(hit, du), -hu, hu) + dv * clamp(dot(hit, dv), -hv, hv);
        // A rough surface's lobe is already wider than the panel: the
        // nearest point over-counts there, so go back to the centre.
        let ds = mix(rep, L.center.xyz, smoothstep(0.05, 0.3, rough * rough)) - i.world;
        let dist_s = sqrt(max(dot(ds, ds), 1e-6));
        let ls = ds / dist_s;
        let nls = dot(n, ls);
        if nls <= 0.0 { continue; }
        let a0 = rough * rough;
        let widen = min(hu, hv) / (2.0 * dist_s);
        let a = clamp(a0 + widen, 0.0, 1.0);
        let norm = (a0 / a) * (a0 / a);
        let h = normalize(ls + v);
        let fh = f0 + (1.0 - f0) * pow(1.0 - max(dot(h, v), 0.0), 5.0);
        var spec = ggx_d(max(dot(n, h), 0.0), a) * smith(nv, nls, a) / (4.0 * nv * nls) * norm;
        if turned > 0.0 {
            // Anisotropic GGX: alpha along the grooves (t) and across them (b).
            let k = 1.0 + TURN_SPREAD * turned;
            let at0 = max(a0 / k, 0.002);
            let ab0 = min(a0 * k, 1.0);
            let at = clamp(at0 + widen, 0.0, 1.0);
            let ab = clamp(ab0 + widen, 0.0, 1.0);
            let x = dot(h, tg) / at;
            let y = dot(h, bg) / ab;
            let z = dot(n, h);
            let q = x * x + y * y + z * z;
            let dd = 1.0 / (PI * at * ab * q * q);
            spec = dd * smith(nv, nls, sqrt(at * ab)) / (4.0 * nv * nls) * (at0 * ab0) / (at * ab);
        }
        c += e * nls * fh * spec;
    }
    // What the tracer gets from bounces: the light the panels put on the
    // scene, returned from all around, plus the room fill.
    // The panels are as big as the product, so what shuts out the room
    // shuts out much of them too.
    c *= mix(1.0, ao, AO_DIRECT) * DIRECT_GAIN;
    // The room fill comes from above the floor only (the catcher is
    // black), so a face sees as much of it as it sees of the upper sky.
    let around = u.fill.rgb * (0.5 + 0.5 * n.z) + u.misc.w * surround / PI;
    let fe = f0 + (1.0 - f0) * pow(1.0 - nv, 5.0) * (1.0 - rough);
    c += ao * around * (diffuse * (1.0 - fe) + fe);
    out.color = vec4<f32>(pow(agx(c), vec3<f32>(1.0 / 2.2)), 1.0);
    return out;
}
"#;

const BLUR_WGSL: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
// xy one tap's step in uv.
@group(0) @binding(2) var<uniform> step: vec4<f32>;
@group(0) @binding(3) var src2: texture_2d<f32>;
struct O { @location(0) a: vec4<f32>, @location(1) b: vec4<f32> }
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: V;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}
@fragment fn fs(v: V) -> O {
    var a = vec4<f32>(0.0);
    var b = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var i = -6; i <= 6; i++) {
        let x = f32(i) / 3.0;
        let w = exp(-0.5 * x * x);
        let at = v.uv + step.xy * f32(i);
        a += w * textureSampleLevel(src, smp, at, 0.0);
        b += w * textureSampleLevel(src2, smp, at, 0.0);
        wsum += w;
    }
    var o: O;
    o.a = a / wsum;
    o.b = b / wsum;
    return o;
}
"#;

/// The shadow map's size, texels a side.
const SHADOW_SIZE: u32 = 512;
/// The blur pyramid's widths, σ in texels (as `SIGMAS` in the shader):
/// each layer the last blurred further, by taps no further apart than the
/// blur already there, so they never draw ghost copies.
const SIGMAS: [f32; 6] = [0.0, 2.0, 6.0, 18.0, 54.0, 160.0];
const SHADOW: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// One frame's worth of what the raster pass draws from.
pub struct Frame<'a> {
    /// Camera position, look-at point and vertical field of view (radians).
    pub eye: [f32; 3],
    /// See `eye`.
    pub look_at: [f32; 3],
    /// See `eye`.
    pub fov: f32,
    /// Each instance's local -> world rows, whether it is shown, and its
    /// opacity; the scene's instances, then the props'.
    pub poses: &'a [([[f32; 4]; 3], bool, f32)],
    /// Added to every triangle's material index (the colourway).
    pub material_base: u32,
    /// The studio's area lights.
    pub lights: &'a [GpuAreaLight],
    /// The room fill's radiance.
    pub fill: [f32; 3],
    /// How much of the panels' light comes back as bounce.
    pub bounce: f32,
    /// The catcher floor's shadow fade radii, if there is a floor.
    pub floor: Option<(f32, f32)>,
    /// A sphere (centre, radius) the product stays inside, which the
    /// casters' depth maps are fitted to; without one nothing casts onto
    /// the product.
    pub focus: Option<([f32; 3], f32)>,
    /// The stage's extras (bench, reach shell); drawn with the floor only.
    pub stage: Stage,
}

/// What the page adds to the studio floor: a bench under the product and a
/// see-through shell showing its reach. Raster tier only.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stage {
    /// The bench: centre xy, half extents, corner radius, feather (mm), its
    /// colour (display-encoded) and strength (0..1); `None` for none.
    pub bench: Option<Bench>,
    /// The reach shell: centre, radius (mm), colour, opacity, soft edge at
    /// the floor (mm); `None` (or opacity 0) for none.
    pub reach: Option<Reach>,
}

/// See [`Stage::bench`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bench {
    /// Centre on the floor.
    pub center: [f32; 2],
    /// Half extents.
    pub half: [f32; 2],
    /// Corner radius.
    pub corner: f32,
    /// How far in from the edge it fades up to full strength.
    pub feather: f32,
    /// Display-encoded colour.
    pub color: [f32; 3],
    /// Its opacity at full strength.
    pub strength: f32,
}

/// See [`Stage::reach`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reach {
    /// Centre (the shoulder).
    pub center: [f32; 3],
    /// Radius.
    pub radius: f32,
    /// Display-encoded colour.
    pub color: [f32; 3],
    /// Opacity at the rim.
    pub opacity: f32,
    /// Fade-in height above the floor.
    pub soft: f32,
}

struct Targets {
    size: (u32, u32),
    msaa: wgpu::TextureView,
    depth: wgpu::TextureView,
    resolve: wgpu::TextureView,
    /// Half size: normal and view distance, its depth, the occlusion and
    /// the occlusion blurred.
    gbuf: wgpu::TextureView,
    gdepth: wgpu::TextureView,
    ao: wgpu::TextureView,
    ao_blur: wgpu::TextureView,
}

const GBUF: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const AO: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// The occlusion's reach, a share of the focus sphere's radius (0.75 of
/// the product's diagonal in the studio).
const AO_RADIUS: f32 = 0.16;

struct ShadowMap {
    layers: Vec<wgpu::TextureView>,
    scratch: wgpu::TextureView,
    all: wgpu::TextureView,
}

/// The raster pass; see the module docs.
pub struct Raster {
    pipeline: wgpu::RenderPipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    floor_pipeline: wgpu::RenderPipeline,
    blur_pipeline: wgpu::RenderPipeline,
    gbuf_pipeline: wgpu::RenderPipeline,
    ao_pipeline: wgpu::RenderPipeline,
    ao_blur_pipeline: wgpu::RenderPipeline,
    pair_layout: wgpu::BindGroupLayout,
    blur_layout: wgpu::BindGroupLayout,
    light_pipeline: wgpu::RenderPipeline,
    /// The reach shell, back faces then front faces.
    dome_pipelines: [wgpu::RenderPipeline; 2],
    /// The scene's triangle bytes and material count: props go after them.
    scene_bytes: u64,
    scene_materials: u32,
    /// The casters' depth maps: one view per layer to draw into, all of
    /// them to read from, and the comparing sampler.
    caster_layers: Vec<wgpu::TextureView>,
    casters: wgpu::TextureView,
    compare: wgpu::Sampler,
    floor_layout: wgpu::BindGroupLayout,
    blur_steps: Vec<[wgpu::Buffer; 2]>,
    /// Per map (coverage, lowness): each pyramid layer, the scratch layer
    /// a pass blurs across into, and all layers as one array.
    maps: [ShadowMap; 2],
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    tris: Option<wgpu::Buffer>,
    tri_count: u32,
    /// The joint axes (origin, unit direction) turned surfaces are matched against.
    axes: Vec<[f32; 6]>,
    mats: Option<wgpu::Buffer>,
    poses: Option<wgpu::Buffer>,
    /// Per slot: [`MOTION`] at the canvas's size, [`LIGHT`] at the trace's.
    targets: [Option<Targets>; 2],
}

impl Raster {
    /// Build the pipeline.
    pub fn new(device: &wgpu::Device) -> Self {
        let entry = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let ro = wgpu::BufferBindingType::Storage { read_only: true };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer raster"),
            entries: &[
                entry(0, wgpu::BufferBindingType::Uniform),
                entry(1, ro),
                entry(2, ro),
                entry(3, ro),
            ],
        });
        let source = format!(
            "const RINGS: u32 = {DOME_RINGS}u;\nconst SEGMENTS: u32 = {DOME_SEGMENTS}u;\n{WGSL}"
        );
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer raster"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let floor_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer raster floor"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let blur_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer raster blur"),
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
        let blur_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer raster blur"),
            source: wgpu::ShaderSource::Wgsl(BLUR_WGSL.into()),
        });
        let pipeline_layout = |groups: &[&wgpu::BindGroupLayout]| {
            let groups: Vec<Option<&wgpu::BindGroupLayout>> =
                groups.iter().map(|g| Some(*g)).collect();
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("viewer raster"),
                bind_group_layouts: &groups,
                ..Default::default()
            })
        };
        let depth = |write: bool| wgpu::DepthStencilState {
            format: DEPTH,
            depth_write_enabled: Some(write),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: Default::default(),
            bias: Default::default(),
        };
        let msaa = wgpu::MultisampleState {
            count: SAMPLES,
            ..Default::default()
        };
        let pipe = |module: &wgpu::ShaderModule,
                    layout: &wgpu::PipelineLayout,
                    vs: &str,
                    fs: &str,
                    targets: &[Option<wgpu::ColorTargetState>],
                    depth: Option<wgpu::DepthStencilState>,
                    multisample: wgpu::MultisampleState| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("viewer raster"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(vs),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs),
                    targets,
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: depth,
                multisample,
                multiview_mask: None,
                cache: None,
            })
        };
        let pair_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let pair_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer raster ao"),
            entries: &[
                pair_entry(3),
                pair_entry(4),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        });
        let light_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer raster caster"),
            layout: Some(&pipeline_layout(&[&layout])),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_light"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_light"),
                targets: &[],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(depth(true)),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let caster_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("viewer raster casters"),
            size: wgpu::Extent3d {
                width: CASTER_SIZE,
                height: CASTER_SIZE,
                depth_or_array_layers: CASTERS as u32,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let caster_layers = (0..CASTERS as u32)
            .map(|l| {
                caster_tex.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: l,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        let casters = caster_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let compare = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("viewer raster casters"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });
        let gbuf_pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout]),
            "vs_solid",
            "fs_gbuf",
            &[Some(GBUF.into())],
            Some(depth(true)),
            Default::default(),
        );
        let ao_pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout, &pair_layout]),
            "vs_full",
            "fs_ao",
            &[Some(AO.into())],
            None,
            Default::default(),
        );
        let ao_blur_pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout, &pair_layout]),
            "vs_full",
            "fs_ao_blur",
            &[Some(AO.into())],
            None,
            Default::default(),
        );
        let pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout, &pair_layout]),
            "vs",
            "fs",
            &[Some(COLOR.into())],
            Some(depth(true)),
            msaa,
        );
        let floor_pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout, &floor_layout]),
            "vs_floor",
            "fs_floor",
            &[Some(COLOR.into())],
            Some(depth(false)),
            msaa,
        );
        let over = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let dome = |cull| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("viewer raster reach"),
                layout: Some(&pipeline_layout(&[&layout])),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_dome"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_dome"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: COLOR,
                        blend: Some(wgpu::BlendState {
                            color: over,
                            alpha: over,
                        }),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    cull_mode: Some(cull),
                    ..Default::default()
                },
                depth_stencil: Some(depth(false)),
                multisample: msaa,
                multiview_mask: None,
                cache: None,
            })
        };
        // Back faces (culling the front) first, then the front over them.
        let dome_pipelines = [dome(wgpu::Face::Front), dome(wgpu::Face::Back)];
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        let maxed = wgpu::ColorTargetState {
            format: SHADOW,
            blend: Some(wgpu::BlendState {
                color: max,
                alpha: max,
            }),
            write_mask: wgpu::ColorWrites::ALL,
        };
        let shadow_pipeline = pipe(
            &module,
            &pipeline_layout(&[&layout]),
            "vs_shadow",
            "fs_shadow",
            &[Some(maxed.clone()), Some(maxed)],
            None,
            Default::default(),
        );
        let blur_pipeline = pipe(
            &blur_module,
            &pipeline_layout(&[&blur_layout]),
            "vs",
            "fs",
            &[Some(SHADOW.into()), Some(SHADOW.into())],
            None,
            Default::default(),
        );
        let shadow_map = || {
            let tex = |layers: u32| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("viewer raster shadow"),
                    size: wgpu::Extent3d {
                        width: SHADOW_SIZE,
                        height: SHADOW_SIZE,
                        depth_or_array_layers: layers,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: SHADOW,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
            };
            let pyramid = tex(SIGMAS.len() as u32);
            let layers = (0..SIGMAS.len() as u32)
                .map(|l| {
                    pyramid.create_view(&wgpu::TextureViewDescriptor {
                        dimension: Some(wgpu::TextureViewDimension::D2),
                        base_array_layer: l,
                        array_layer_count: Some(1),
                        ..Default::default()
                    })
                })
                .collect();
            let all = pyramid.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });
            ShadowMap {
                layers,
                scratch: tex(1).create_view(&Default::default()),
                all,
            }
        };
        let step = || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("viewer raster blur"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("viewer raster shadow"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer raster"),
            size: UNIFORM_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Raster {
            pipeline,
            shadow_pipeline,
            floor_pipeline,
            blur_pipeline,
            gbuf_pipeline,
            ao_pipeline,
            ao_blur_pipeline,
            pair_layout,
            blur_layout,
            light_pipeline,
            dome_pipelines,
            scene_bytes: 0,
            scene_materials: 0,
            caster_layers,
            casters,
            compare,
            floor_layout,
            blur_steps: (1..SIGMAS.len()).map(|_| [step(), step()]).collect(),
            maps: [shadow_map(), shadow_map()],
            sampler,
            layout,
            uniform,
            tris: None,
            tri_count: 0,
            axes: Vec::new(),
            mats: None,
            poses: None,
            targets: [None, None],
        }
    }

    /// Take a scene's triangle slab (at its full allocated size) and
    /// material table, with each material's moulded grain (0 for none).
    pub fn set_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        triangles: &[u8],
        materials: &[GpuMaterial],
        grain: &[f32],
        axes: &[[f32; 6]],
    ) {
        self.axes = axes.iter().take(MAX_AXES).copied().collect();
        // The scene's slab, then room for props (zeroed: an empty slot has
        // two equal corners and is skipped).
        let room = PROP_TRIANGLES * crate::rig::TRIANGLE_BYTES;
        let tris = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer raster triangles"),
            size: (triangles.len() + room).max(64) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&tris, 0, triangles);
        self.scene_bytes = triangles.len() as u64;
        // Only the scene's triangles are drawn until props are set.
        self.tri_count = (triangles.len() / crate::rig::TRIANGLE_BYTES) as u32;
        self.tris = Some(tris);
        let flat: Vec<[f32; 8]> = materials
            .iter()
            .enumerate()
            .map(|(i, m)| {
                [
                    m.color[0],
                    m.color[1],
                    m.color[2],
                    grain.get(i).copied().unwrap_or(0.0),
                    m.metallic,
                    m.roughness,
                    m.clearcoat,
                    m.clearcoat_roughness,
                ]
            })
            .collect();
        self.scene_materials = flat.len() as u32;
        let mats = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer raster materials"),
            size: ((flat.len() + PROP_MATERIALS).max(1) * 32) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&mats, 0, bytemuck::cast_slice(&flat));
        self.mats = Some(mats);
    }

    /// Change one material's finish (its index in the table [`Self::set_scene`]
    /// was given): positive a moulded grain, negative turned, 0 smooth.
    pub fn set_finish(&self, queue: &wgpu::Queue, material: u32, finish: f32) {
        let Some(mats) = self.mats.as_ref() else {
            return;
        };
        let at = material as u64 * 32 + 12;
        if at + 4 > mats.size() {
            return;
        }
        queue.write_buffer(mats, at, bytemuck::bytes_of(&finish.clamp(-2.0, 2.0)));
    }

    /// Set the props drawn after the scene: 64-byte triangle records (flag
    /// 2 set, material indexes into `materials`, instance indexes past the
    /// scene's) and their materials, 8 floats each (as a colourway row).
    /// Returns false when they do not fit the room kept for them.
    pub fn set_props(&mut self, queue: &wgpu::Queue, triangles: &[u8], materials: &[f32]) -> bool {
        let (Some(tris), Some(mats)) = (&self.tris, &self.mats) else {
            return false;
        };
        let tb = crate::rig::TRIANGLE_BYTES;
        if triangles.len() > PROP_TRIANGLES * tb
            || !triangles.len().is_multiple_of(tb)
            || materials.len() > PROP_MATERIALS * 8
        {
            return false;
        }
        // Clear the old props' room, then write the new.
        let room = vec![0u8; PROP_TRIANGLES * tb];
        queue.write_buffer(tris, self.scene_bytes, &room);
        queue.write_buffer(tris, self.scene_bytes, triangles);
        if !materials.is_empty() {
            // Rows as the shader reads them: colour + finish, then metallic, roughness, clearcoat.
            let rows: Vec<[f32; 8]> = materials
                .as_chunks::<8>()
                .0
                .iter()
                .map(|m| [m[0], m[1], m[2], m[7], m[3], m[4], m[5], m[6]])
                .collect();
            queue.write_buffer(
                mats,
                self.scene_materials as u64 * 32,
                bytemuck::cast_slice(&rows),
            );
        }
        self.tri_count = ((self.scene_bytes as usize + triangles.len()) / tb) as u32;
        true
    }

    /// The size of the last frame drawn into `slot`, if any.
    pub fn size(&self, slot: usize) -> Option<(u32, u32)> {
        self.targets[slot].as_ref().map(|t| t.size)
    }

    /// The last frame drawn into `slot` (premultiplied), if any.
    pub fn last(&self, slot: usize) -> Option<&wgpu::TextureView> {
        self.targets[slot].as_ref().map(|t| &t.resolve)
    }

    /// Overwrite part of the triangle slab: a tool chunk landing.
    pub fn write_triangles(&self, queue: &wgpu::Queue, offset: u64, bytes: &[u8]) {
        if let Some(t) = &self.tris {
            queue.write_buffer(t, offset, bytes);
        }
    }

    fn ensure_targets(&mut self, device: &wgpu::Device, slot: usize, size: (u32, u32)) {
        if self.targets[slot].as_ref().is_none_or(|t| t.size != size) {
            let half = (size.0.div_ceil(2), size.1.div_ceil(2));
            let tex = |label, format, samples, usage, size: (u32, u32)| {
                device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some(label),
                        size: wgpu::Extent3d {
                            width: size.0,
                            height: size.1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: samples,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            };
            let attach = wgpu::TextureUsages::RENDER_ATTACHMENT;
            let both = attach | wgpu::TextureUsages::TEXTURE_BINDING;
            self.targets[slot] = Some(Targets {
                size,
                msaa: tex("viewer raster msaa", COLOR, SAMPLES, attach, size),
                depth: tex("viewer raster depth", DEPTH, SAMPLES, attach, size),
                resolve: tex("viewer raster resolve", COLOR, 1, both, size),
                gbuf: tex("viewer raster gbuf", GBUF, 1, both, half),
                gdepth: tex("viewer raster gdepth", DEPTH, 1, attach, half),
                ao: tex("viewer raster ao", AO, 1, both, half),
                ao_blur: tex("viewer raster ao blur", AO, 1, both, half),
            });
        }
    }

    /// Draw a frame at `size` into `slot` and return the resolved picture
    /// (premultiplied), or `None` before a scene is set.
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: usize,
        size: (u32, u32),
        frame: &Frame,
    ) -> Option<&wgpu::TextureView> {
        if self.tris.is_none() || self.mats.is_none() {
            return None;
        }
        self.ensure_targets(device, slot, size);
        let (tris, mats) = (self.tris.as_ref()?, self.mats.as_ref()?);
        // Poses.
        let rows: Vec<[f32; 4]> = frame
            .poses
            .iter()
            .flat_map(|(r, shown, a)| [r[0], r[1], r[2], [*shown as u32 as f32, *a, 0.0, 0.0]])
            .collect();
        let bytes = (rows.len().max(1) * 16) as u64;
        if self.poses.as_ref().is_none_or(|b| b.size() < bytes) {
            self.poses = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("viewer raster poses"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let poses = self.poses.as_ref().expect("just made");
        queue.write_buffer(poses, 0, bytemuck::cast_slice(&rows));

        // Camera, as the tracer derives it.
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
        let d = sub(frame.look_at, frame.eye);
        let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
        let f = unit(d);
        let r = unit(cross(f, [0.0, 0.0, 1.0]));
        let up = cross(r, f);
        let aspect = size.0 as f32 / size.1.max(1) as f32;
        let (near, far) = (dist * 0.01, dist * 100.0);
        let mut u = vec![0f32; (UNIFORM_BYTES / 4) as usize];
        let e = frame.eye;
        u[..16].copy_from_slice(&[
            e[0],
            e[1],
            e[2],
            (frame.fov * 0.5).tan(),
            f[0],
            f[1],
            f[2],
            aspect,
            r[0],
            r[1],
            r[2],
            near,
            up[0],
            up[1],
            up[2],
            far,
        ]);
        let n = frame.lights.len().min(MAX_LIGHTS);
        u[16..20].copy_from_slice(&[frame.fill[0], frame.fill[1], frame.fill[2], n as f32]);
        u[20..24].copy_from_slice(&[
            frame.material_base as f32,
            frame.poses.len() as f32,
            frame.floor.is_some() as u32 as f32,
            frame.bounce,
        ]);
        let (r0, r1) = frame.floor.unwrap_or((0.0, 1.0));
        let fill_lum = 0.2126 * frame.fill[0] + 0.7152 * frame.fill[1] + 0.0722 * frame.fill[2];
        u[24..28].copy_from_slice(&[r0, r1, r1, std::f32::consts::PI * fill_lum]);
        // The occlusion's reach, from the size of the product.
        let reach = frame.focus.map_or(0.0, |(_, r)| r);
        u[28..32].copy_from_slice(&[
            AO_RADIUS * reach,
            1.0 / size.0.max(1) as f32,
            1.0 / size.1.max(1) as f32,
            0.0,
        ]);
        for (k, l) in frame.lights.iter().take(n).enumerate() {
            let at = 32 + 16 * k;
            u[at..at + 4].copy_from_slice(&l.center);
            u[at + 4..at + 8].copy_from_slice(&l.u);
            u[at + 8..at + 12].copy_from_slice(&l.v);
            u[at + 12..at + 16].copy_from_slice(&l.emission);
        }
        // The casters' views: from each light's centre toward the focus,
        // just wide enough to take it in.
        let base = 32 + 16 * MAX_LIGHTS;
        let at_axes = base + 16 * CASTERS;
        for (k, a) in self.axes.iter().enumerate() {
            let at = at_axes + 8 * k;
            u[at..at + 8].copy_from_slice(&[a[0], a[1], a[2], 1.0, a[3], a[4], a[5], 0.0]);
        }
        if let Some((focus, radius)) = frame.focus {
            for (k, l) in frame.lights.iter().take(CASTERS).enumerate() {
                let eye = [l.center[0], l.center[1], l.center[2]];
                let to = sub(focus, eye);
                let dist = (to[0] * to[0] + to[1] * to[1] + to[2] * to[2]).sqrt();
                if dist <= radius * 1.05 {
                    continue;
                }
                let f = unit(to);
                let hint = if f[2].abs() > 0.9 {
                    [1.0, 0.0, 0.0]
                } else {
                    [0.0, 0.0, 1.0]
                };
                let r = unit(cross(f, hint));
                let up = cross(r, f);
                let tan = radius / (dist * dist - radius * radius).sqrt();
                let k_uv = 0.5 / tan;
                let half = 0.5
                    * ((l.u[0] * l.u[0] + l.u[1] * l.u[1] + l.u[2] * l.u[2]).sqrt()
                        + (l.v[0] * l.v[0] + l.v[1] * l.v[1] + l.v[2] * l.v[2]).sqrt());
                let at = base + 16 * k;
                u[at..at + 16].copy_from_slice(&[
                    eye[0],
                    eye[1],
                    eye[2],
                    dist - radius,
                    r[0] * k_uv,
                    r[1] * k_uv,
                    r[2] * k_uv,
                    dist + radius,
                    up[0] * k_uv,
                    up[1] * k_uv,
                    up[2] * k_uv,
                    half,
                    f[0],
                    f[1],
                    f[2],
                    1.0,
                ]);
            }
        }
        let at = at_axes + 8 * MAX_AXES;
        let floor_half = frame.floor.map_or(0.0, |(_, r1)| r1);
        let mut quad = floor_half;
        if let Some(b) = frame.stage.bench {
            u[at..at + 8].copy_from_slice(&[
                b.center[0],
                b.center[1],
                b.half[0].max(1.0),
                b.half[1].max(1.0),
                b.color[0],
                b.color[1],
                b.color[2],
                b.strength.clamp(0.0, 1.0),
            ]);
            quad = quad
                .max(b.center[0].abs() + b.half[0])
                .max(b.center[1].abs() + b.half[1]);
            u[at + 8] = b.feather;
            u[at + 11] = b.corner.min(b.half[0]).min(b.half[1]).max(0.0);
        }
        u[at + 9] = quad;
        u[at + 10] = self.scene_materials as f32;
        let reach = frame
            .stage
            .reach
            .filter(|r| r.opacity > 0.0 && r.radius > 0.0);
        if let Some(r) = reach {
            u[at + 12..at + 24].copy_from_slice(&[
                r.center[0],
                r.center[1],
                r.center[2],
                r.radius,
                r.color[0],
                r.color[1],
                r.color[2],
                r.opacity.min(1.0),
                r.soft,
                0.0,
                0.0,
                0.0,
            ]);
        }
        queue.write_buffer(&self.uniform, 0, bytemuck::cast_slice(&u));

        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("viewer raster"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: tris.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: poses.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: mats.as_entire_binding(),
                },
            ],
        });
        let count = self.tri_count;
        let t = self.targets[slot].as_ref()?;
        let mut encoder = device.create_command_encoder(&Default::default());
        let floor_group = if frame.floor.is_some() {
            // The product flattened onto the floor from each light...
            {
                let target = |view| {
                    Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })
                };
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("viewer raster shadow"),
                    color_attachments: &[
                        target(&self.maps[0].layers[0]),
                        target(&self.maps[1].layers[0]),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.shadow_pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..count * 3, 0..n as u32);
            }
            // ...then blurred, wider layer by wider layer, into the pyramid.
            let texel = 1.0 / SHADOW_SIZE as f32;
            for level in 1..SIGMAS.len() {
                let add = (SIGMAS[level].powi(2) - SIGMAS[level - 1].powi(2)).sqrt();
                let step = add / 3.0 * texel;
                let [across, down] = &self.blur_steps[level - 1];
                queue.write_buffer(across, 0, bytemuck::cast_slice(&[step, 0.0, 0.0, 0.0]));
                queue.write_buffer(down, 0, bytemuck::cast_slice(&[0.0, step, 0.0, 0.0]));
                let [cover, low] = &self.maps;
                let passes = [
                    (
                        across,
                        [&cover.layers[level - 1], &low.layers[level - 1]],
                        [&cover.scratch, &low.scratch],
                    ),
                    (
                        down,
                        [&cover.scratch, &low.scratch],
                        [&cover.layers[level], &low.layers[level]],
                    ),
                ];
                for (buf, from, to) in passes {
                    let view = |binding, v| wgpu::BindGroupEntry {
                        binding,
                        resource: wgpu::BindingResource::TextureView(v),
                    };
                    let g = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("viewer raster blur"),
                        layout: &self.blur_layout,
                        entries: &[
                            view(0, from[0]),
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&self.sampler),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: buf.as_entire_binding(),
                            },
                            view(3, from[1]),
                        ],
                    });
                    let target = |view| {
                        Some(wgpu::RenderPassColorAttachment {
                            view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        })
                    };
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("viewer raster blur"),
                        color_attachments: &[target(to[0]), target(to[1])],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(&self.blur_pipeline);
                    pass.set_bind_group(0, &g, &[]);
                    pass.draw(0..3, 0..1);
                }
            }
            Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("viewer raster floor"),
                layout: &self.floor_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&self.maps[0].all),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&self.maps[1].all),
                    },
                ],
            }))
        } else {
            None
        };
        // Ambient occlusion at half size: normals and distances...
        let pair = |a: &wgpu::TextureView, b: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("viewer raster ao"),
                layout: &self.pair_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(a),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(b),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(&self.casters),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: wgpu::BindingResource::Sampler(&self.compare),
                    },
                ],
            })
        };
        // The casters' depth maps.
        for (k, layer) in self.caster_layers.iter().enumerate() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer raster caster"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: layer,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if frame.focus.is_some() {
                pass.set_pipeline(&self.light_pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..count * 3, k as u32..k as u32 + 1);
            }
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer raster gbuf"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.gbuf,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &t.gdepth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.gbuf_pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..count * 3, 0..1);
        }
        // ...the occlusion, then blurred within each surface.
        for (pipeline, inputs, out) in [
            (&self.ao_pipeline, pair(&t.gbuf, &t.gbuf), &t.ao),
            (&self.ao_blur_pipeline, pair(&t.ao, &t.gbuf), &t.ao_blur),
        ] {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer raster ao"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: out,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.set_bind_group(1, &inputs, &[]);
            pass.draw(0..3, 0..1);
        }
        let ao_group = pair(&t.ao_blur, &t.gbuf);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer raster"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.msaa,
                    depth_slice: None,
                    resolve_target: Some(&t.resolve),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Discard,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &t.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &group, &[]);
            if let Some(fg) = &floor_group {
                pass.set_pipeline(&self.floor_pipeline);
                pass.set_bind_group(1, fg, &[]);
                pass.draw(0..6, 0..1);
            }
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(1, &ao_group, &[]);
            pass.draw(0..count * 3, 0..1);
            if reach.is_some() {
                for p in &self.dome_pipelines {
                    pass.set_pipeline(p);
                    pass.draw(0..DOME_RINGS * DOME_SEGMENTS * 6, 0..1);
                }
            }
        }
        queue.submit(Some(encoder.finish()));
        Some(&t.resolve)
    }
}

/// The traced light laid onto a sharp raster frame: a trace at a fraction
/// of the canvas's size converges several times sooner than one at full
/// size, and what it adds to the raster frame (shadows, bounce, the bevel's
/// sheen) is mostly smooth. So the difference between the trace and a
/// raster frame drawn at the trace's own size is upsampled onto the raster
/// frame at the canvas's size, each of the four nearest trace texels
/// weighted by how much its raster texel looks like the sharp raster pixel,
/// which keeps one part's light off its neighbour across an edge.
pub const TRANSFER_WGSL: &str = r#"
@group(0) @binding(0) var traced: texture_2d<f32>;
@group(0) @binding(1) var low: texture_2d<f32>;
@group(0) @binding(2) var full: texture_2d<f32>;
// x how much of the difference to add (the trace's share), y the guide's
// tolerance.
@group(0) @binding(3) var<uniform> t: vec4<f32>;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<i32>(pos.xy);
    let r = textureLoad(full, p, 0);
    let fsz = vec2<f32>(textureDimensions(full));
    let lsz = vec2<i32>(textureDimensions(low));
    let x = pos.xy * vec2<f32>(lsz) / fsz - 0.5;
    let i0 = vec2<i32>(floor(x));
    let f = fract(x);
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var j = 0; j < 4; j++) {
        let o = vec2<i32>(j % 2, j / 2);
        let q = clamp(i0 + o, vec2<i32>(0), lsz - 1);
        let tr = textureLoad(traced, q, 0);
        let tp = vec4<f32>(tr.rgb * tr.a, tr.a);
        let l = textureLoad(low, q, 0);
        let bw = select(1.0 - f.x, f.x, o.x == 1) * select(1.0 - f.y, f.y, o.y == 1);
        let d = r - l;
        let w = bw * (exp(-dot(d, d) / (t.y * t.y)) + 1e-4);
        acc += w * (tp - l);
        wsum += w;
    }
    let lit = clamp(r + acc / max(wsum, 1e-8), vec4<f32>(0.0), vec4<f32>(1.0));
    let o = mix(r, lit, t.x);
    return vec4<f32>(min(o.rgb, vec3<f32>(o.a)), o.a);
}
"#;

const UNDER: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// The pass [`TRANSFER_WGSL`] runs in, and the picture it leaves.
pub struct Transfer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    out: Option<((u32, u32), wgpu::TextureView)>,
}

impl Transfer {
    /// Build the pipeline.
    pub fn new(device: &wgpu::Device) -> Self {
        let tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer transfer"),
            entries: &[
                tex(0),
                tex(1),
                tex(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer transfer"),
            source: wgpu::ShaderSource::Wgsl(TRANSFER_WGSL.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer transfer"),
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("viewer transfer"),
                    bind_group_layouts: &[Some(&layout)],
                    ..Default::default()
                }),
            ),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(UNDER.into())],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("viewer transfer"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Transfer {
            pipeline,
            layout,
            params,
            out: None,
        }
    }

    /// The last picture made (premultiplied), if any.
    pub fn last(&self) -> Option<&wgpu::TextureView> {
        self.out.as_ref().map(|(_, v)| v)
    }

    /// Lay `traced` (straight alpha, the trace's size) onto `full` (the
    /// raster frame at `size`, premultiplied) through `low` (a raster frame
    /// at the trace's size), adding `share` of the difference.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        traced: &wgpu::TextureView,
        low: &wgpu::TextureView,
        full: &wgpu::TextureView,
        size: (u32, u32),
        share: f32,
        tolerance: f32,
    ) -> &wgpu::TextureView {
        if self.out.as_ref().is_none_or(|(s, _)| *s != size) {
            let view = device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("viewer transfer"),
                    size: wgpu::Extent3d {
                        width: size.0,
                        height: size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: UNDER,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&Default::default());
            self.out = Some((size, view));
        }
        queue.write_buffer(
            &self.params,
            0,
            bytemuck::cast_slice(&[share, tolerance, 0.0, 0.0]),
        );
        let entry = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("viewer transfer"),
            layout: &self.layout,
            entries: &[
                entry(0, traced),
                entry(1, low),
                entry(2, full),
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        let out = &self.out.as_ref().expect("just made").1;
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer transfer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: out,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit(Some(encoder.finish()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_raster_shaders_validate() {
        use kosm_render::gpu::wgpu::naga;
        let source = format!(
            "const RINGS: u32 = {DOME_RINGS}u;\nconst SEGMENTS: u32 = {DOME_SEGMENTS}u;\n{WGSL}"
        );
        for (name, src) in [("raster", source.as_str()), ("blur", BLUR_WGSL)] {
            let module = naga::front::wgsl::parse_str(src)
                .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        }
    }
}
