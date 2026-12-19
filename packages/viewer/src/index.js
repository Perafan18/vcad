// @vcad/viewer: vcad's WebGPU path tracer in a canvas.
//
// A baked scene (scene.json + two gzip'd slabs, see ../README.md) is traced
// by kosm-render's GPU tier compiled to wasm. There is no CAD kernel here:
// posing a joint, swapping a tool and changing a colourway are each a
// partial write of a few hundred bytes into buffers already on the GPU.
//
// `glue` is the wasm-bindgen module, inlined above this file by
// scripts/build.mjs so the whole viewer ships as viewer.js + viewer_bg.wasm.

/* global glue */

const DEG = Math.PI / 180;

// Samples per pixel the quick settle is accumulated to: only a bridge to
// the refine, which is sharper and is shown from REFINE_SHOWN_FROM.
const SETTLE_SAMPLES = 16;
// How long after the last change (and with the pointer up) settling starts.
const SETTLE_DELAY_MS = 100;
// Full-resolution passes traced before the first one is shown: the draft
// stays on screen rather than flashing to a 1-sample image.
const SETTLE_HIDDEN_PASSES = 4;
// While the pointer is held still, the draft keeps accumulating up to this.
const DRAFT_SAMPLES = 12;
const DRAFT_BURST = 4; // samples in a draft frame when no pointer is down
// While things move each frame shown is traced fresh from this many samples
// and denoised on its own: nothing is carried from frame to frame, so
// nothing trails.
const MOVING_SAMPLES = 2;
// What a draft pass should cost, and what settling should cost in all.
const DRAFT_BUDGET_MS = 26;
const SETTLE_BUDGET_MS = 600;
const SETTLE_TICK_MS = 48; // how long a batch of settle passes may hold the queue
const MIN_DRAFT_PIXELS = 30_000;
const MIN_SETTLE_PIXELS = 110_000;
const MAX_SETTLE_PIXELS = 700_000;
// Later passes trace deeper paths than the first; measured, not derived.
const SETTLE_COST_OVER_DRAFT = 1.7;
// Refine: once settled, the picture is traced again nearer the canvas's own
// resolution (the settle is sized for speed and stretched), hidden until it
// has as many samples as the settle had, then shown as it goes on to
// REFINE_SAMPLES. Its size is the largest whose one pass costs about
// REFINE_PASS_MS, so an interaction never waits on more than that.
const REFINE_SAMPLES = 256;
const REFINE_PASS_MS = 200;
// The refine replaces the settle once it has this many samples: with every
// frame denoised, a sharper picture at 8 beats a softer one at 16.
const REFINE_SHOWN_FROM = 8;
// With the raster tier drawing motion, the tracer works only at rest, at
// the canvas's own size, in bands of about this many pixels: a band is a
// short pass, so a drag that starts mid-frame waits for one band, not a
// frame. Every whole frame is shown, laid over the raster frame it replaces
// by (samples / REST_TAKEOVER)^1.5, so the picture slides from one to the
// other as samples land instead of cutting; it stops at REST_SAMPLES.
const TILE_PIXELS = 400_000;
// Before that, the light: a trace at 1/LIGHT_SCALE of the canvas's size
// (LIGHT_SCALE² times cheaper a sample) shown as light laid onto the sharp
// raster frame, traced on to LIGHT_SAMPLES; then the full-size trace refines
// it. Its share starts after the first sample, which reads dark however it
// is filtered, and rises to all of it by LIGHT_TAKEOVER samples, by when it
// is within a level or two of where it settles.
const LIGHT_SCALE = 2;
const LIGHT_TAKEOVER = 4;
const LIGHT_SAMPLES = 8;
const REST_TAKEOVER = 6;
const REST_SAMPLES = 96;
const ORBIT_DEG_PER_PX = 0.35;

// ---------------------------------------------------------------- boot

let boot = null;
let lost = null;
const live = new Set();

function ensure() {
  if (lost) return Promise.reject(new Error(lost));
  if (!boot) {
    boot = (async () => {
      if (typeof navigator === 'undefined' || !navigator.gpu) {
        throw new Error('WebGPU is not available in this browser');
      }
      await glue.default({ module_or_path: new URL('viewer_bg.wasm', import.meta.url) });
      glue.setErrorHandler((kind, message) => {
        if (kind === 'lost') lost = `the GPU device was lost (${message})`;
        for (const v of [...live]) v._fail(new Error(kind === 'lost' ? lost : `GPU error: ${message}`));
      });
      await glue.init();
    })();
    // A failed boot is not cached: the page may retry (e.g. after the user
    // enables hardware acceleration), and init() is safe to call again.
    boot.catch(() => {
      boot = null;
    });
  }
  return boot;
}

/** True only if WebGPU is there and an adapter and a device come up. */
export async function supported() {
  try {
    await ensure();
    return !lost;
  } catch {
    return false;
  }
}

// ---------------------------------------------------------------- loading

async function fetchBytes(url) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  let bytes = new Uint8Array(await res.arrayBuffer());
  // The slabs are stored gzip'd and decoded here, because a static host
  // does not compress application/octet-stream. If a server already decoded
  // them (Content-Encoding), the magic is gone and this is skipped.
  if (bytes.length > 2 && bytes[0] === 0x1f && bytes[1] === 0x8b) {
    const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream('gzip'));
    bytes = new Uint8Array(await new Response(stream).arrayBuffer());
  }
  return bytes;
}

// Undo the bake's byte shuffle: byte plane b of every `stride`-byte record
// was stored together, which is what makes float records compress.
function unshuffle(bytes, stride) {
  const n = bytes.length / stride;
  const out = new Uint8Array(bytes.length);
  for (let b = 0; b < stride; b++) {
    const plane = b * n;
    for (let i = 0, o = b; i < n; i++, o += stride) out[o] = bytes[plane + i];
  }
  return out;
}

async function fetchChunk(base, part) {
  let bytes = await fetchBytes(new URL(part.url, base));
  if (part.filter === 'shuffle') bytes = unshuffle(bytes, part.stride);
  if (bytes.length !== part.bytes) {
    throw new Error(`${part.url}: ${bytes.length} bytes, expected ${part.bytes}`);
  }
  return bytes;
}

async function fetchScene(url) {
  const base = new URL(url, document.baseURI);
  const res = await fetch(base);
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  const manifest = await res.json();
  if (manifest.format !== 'vcad-viewer-scene' || manifest.version !== 1) {
    throw new Error(`${url}: not a vcad-viewer-scene v1 manifest`);
  }
  return { base, manifest };
}

// ---------------------------------------------------------------- composite scenes
//
// More than one baked scene in one picture (a second arm, a body to mount one on) without touching the wasm: the
// parts' slabs are packed back to back into one instanced scene here, and the wasm traces it like any other.
// Each part's slab is `[header][2n instance records][its BLASes]`, BLAS child indices absolute; the composite is
// `[header][2N records][part 0's BLASes][part 1's]...`, so every part's BLAS nodes move by a node delta (child
// indices with them), its triangle leaves by a triangle base, and its triangles' instance and material words by
// an instance base and a material map. The primary part comes first and its deltas are all zero, so alone it is
// the bake's bytes. The header and records are left zero here: the rig writes them from the instance table.

const NODE_BYTES = 48;
const NODE_LEAF_FACES = 1;
const NODE_LEAF_TRIANGLES = 3;

// Copy BVH nodes `src` into `dst` at byte `at`, moving child indices by `nodeDelta` and triangle leaves by
// `triBase`. Zero nodes (room kept for tools) stay zero.
function relocNodes(src, dst, at, nodeDelta, triBase) {
  dst.set(src, at);
  if (!nodeDelta && !triBase) return;
  const u = new Uint32Array(dst.buffer, dst.byteOffset + at, src.length / 4);
  for (let o = 0; o < u.length; o += NODE_BYTES / 4) {
    const leaf = u[o + 10];
    if (leaf === 0) {
      if (u[o + 8] || u[o + 9]) (u[o + 8] += nodeDelta), (u[o + 9] += nodeDelta);
    } else if (leaf === NODE_LEAF_TRIANGLES) u[o + 8] += triBase;
    else if (leaf === NODE_LEAF_FACES) throw new Error('composite: a B-rep face leaf in a baked mesh slab');
  }
}

// Copy 64-byte triangles `src` into `dst` at byte `at`, their instance word moved by `instBase` and material word
// mapped through `matBase` (added).
function relocTris(src, dst, at, instBase, matBase) {
  dst.set(src, at);
  if (!instBase && !matBase) return;
  const u = new Uint32Array(dst.buffer, dst.byteOffset + at, src.length / 4);
  for (let o = 0; o < u.length; o += TRI_BYTES / 4) {
    u[o + 12] += matBase;
    u[o + 13] += instBase;
  }
}

// Where each part lands in the composite: { nodes, tris } byte sizes, and per part its instance, link, material,
// node and triangle bases. `parts`: [{ manifest, matCount }] in order, primary first.
function compositeLayout(parts) {
  const N = parts.reduce((a, p) => a + p.manifest.instances.length, 0);
  let node = 1 + 2 * N;
  let tri = 0;
  let inst = 0;
  let link = 0;
  let mat = 0;
  const at = parts.map((p) => {
    const m = p.manifest;
    const front = 1 + 2 * m.instances.length;
    const out = { instBase: inst, linkBase: link, matBase: mat, nodeDelta: node - front, triBase: tri / TRI_BYTES };
    node += m.slabs.nodes.capacity / NODE_BYTES - front;
    tri += m.slabs.triangles.capacity;
    inst += m.instances.length;
    link += m.links.length;
    mat += p.matCount;
    return out;
  });
  return { at, nodes: node * NODE_BYTES, tris: tri, instances: N, links: link };
}

// A rigid motion from a rotation given as 3 rows (or 9 numbers, row-major) and a translation.
function rigid(rotation, t) {
  const r = rotation ? rotation.flat() : IDENT.r;
  return { r: r.slice(0, 9), t: (t ?? [0, 0, 0]).slice(0, 3).concat([0, 0, 0]).slice(0, 3) };
}

// Rotation (row-major 9) <-> unit quaternion [x, y, z, w], for easing a base frame along the shortest turn.
function quatOf(r) {
  const [m00, m01, m02, m10, m11, m12, m20, m21, m22] = r;
  const tr = m00 + m11 + m22;
  let q;
  if (tr > 0) {
    const s = Math.sqrt(tr + 1) * 2;
    q = [(m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, s / 4];
  } else if (m00 > m11 && m00 > m22) {
    const s = Math.sqrt(1 + m00 - m11 - m22) * 2;
    q = [s / 4, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s];
  } else if (m11 > m22) {
    const s = Math.sqrt(1 + m11 - m00 - m22) * 2;
    q = [(m01 + m10) / s, s / 4, (m12 + m21) / s, (m02 - m20) / s];
  } else {
    const s = Math.sqrt(1 + m22 - m00 - m11) * 2;
    q = [(m02 + m20) / s, (m12 + m21) / s, s / 4, (m10 - m01) / s];
  }
  const l = Math.hypot(...q) || 1;
  return q.map((v) => v / l);
}

function rotOfQuat([x, y, z, w]) {
  return [
    1 - 2 * (y * y + z * z), 2 * (x * y - z * w), 2 * (x * z + y * w),
    2 * (x * y + z * w), 1 - 2 * (x * x + z * z), 2 * (y * z - x * w),
    2 * (x * z - y * w), 2 * (y * z + x * w), 1 - 2 * (x * x + y * y),
  ];
}

function slerp(a, b, t) {
  let d = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
  if (d < 0) (b = b.map((v) => -v)), (d = -d);
  if (d > 0.9995) {
    const q = a.map((v, i) => v + (b[i] - v) * t);
    const l = Math.hypot(...q);
    return q.map((v) => v / l);
  }
  const th = Math.acos(d);
  const s = Math.sin(th);
  const ka = Math.sin((1 - t) * th) / s;
  const kb = Math.sin(t * th) / s;
  return a.map((v, i) => ka * v + kb * b[i]);
}

// The studio look's themes, numbered as the wasm takes them.
const STUDIO_THEMES = { dark: 1, light: 2 };
// Panel strength per theme, against the Blender match (1). Half keeps a dark colourway dark and a white one
// shaded rather than pressed flat against white; the dark page goes lower again, a night shot.
const STUDIO_EXPOSURE = { dark: 0.3, light: 0.5 };
// Set dressing the studio look leaves out: the desk, anything not on the arm and not a tool.
const isSet = (n) => n.name === 'desk';

// ---------------------------------------------------------------- kinematics
//
// The rig on the CPU side too: the wasm poses the instances, this answers
// "where is the tool" and "which angles put it there". Rigid motions are
// { r: row-major 3x3 as 9 numbers, t: [x, y, z] }, millimetres.

const IDENT = { r: [1, 0, 0, 0, 1, 0, 0, 0, 1], t: [0, 0, 0] };

const IK_MAX_STEP = 3 * (Math.PI / 180); // the most a joint turns per drag event
const IK_YAW_WEIGHT = 60; // mm/rad: the bearing pull (see ik)
const IK_REACH_OK = 120; // mm/rad: below this the arm is near a singular pose and the IK damps harder

function aboutAxis(axis, origin, angle) {
  const len = Math.hypot(axis[0], axis[1], axis[2]);
  if (!len || !angle) return IDENT;
  const [x, y, z] = axis.map((v) => v / len);
  const s = Math.sin(angle);
  const c = Math.cos(angle);
  const k = 1 - c;
  const r = [c + x * x * k, x * y * k - z * s, x * z * k + y * s, y * x * k + z * s, c + y * y * k, y * z * k - x * s, z * x * k - y * s, z * y * k + x * s, c + z * z * k];
  const ro = mulVec(r, origin);
  return { r, t: [origin[0] - ro[0], origin[1] - ro[1], origin[2] - ro[2]] };
}

function mulVec(r, v) {
  return [r[0] * v[0] + r[1] * v[1] + r[2] * v[2], r[3] * v[0] + r[4] * v[1] + r[5] * v[2], r[6] * v[0] + r[7] * v[1] + r[8] * v[2]];
}

// a after b: p -> a(b(p))
function after(a, b) {
  const r = new Array(9);
  for (let i = 0; i < 3; i++) for (let j = 0; j < 3; j++) r[i * 3 + j] = a.r[i * 3] * b.r[j] + a.r[i * 3 + 1] * b.r[3 + j] + a.r[i * 3 + 2] * b.r[6 + j];
  const t = mulVec(a.r, b.t);
  return { r, t: [t[0] + a.t[0], t[1] + a.t[1], t[2] + a.t[2]] };
}

const apply = (m, p) => {
  const v = mulVec(m.r, p);
  return [v[0] + m.t[0], v[1] + m.t[1], v[2] + m.t[2]];
};
const sub = (a, b) => [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
const add = (a, b) => [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
const scale = (a, k) => [a[0] * k, a[1] * k, a[2] * k];
const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const cross = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
const norm = (a) => scale(a, 1 / (Math.hypot(a[0], a[1], a[2]) || 1));

// Solve the small symmetric positive system A x = b (Gaussian elimination, A is n x n row-major).
function solve(A, b, n) {
  const M = A.slice();
  const x = b.slice();
  for (let c = 0; c < n; c++) {
    let p = c;
    for (let r = c + 1; r < n; r++) if (Math.abs(M[r * n + c]) > Math.abs(M[p * n + c])) p = r;
    if (p !== c) {
      for (let k = 0; k < n; k++) [M[c * n + k], M[p * n + k]] = [M[p * n + k], M[c * n + k]];
      [x[c], x[p]] = [x[p], x[c]];
    }
    const d = M[c * n + c] || 1e-12;
    for (let r = c + 1; r < n; r++) {
      const f = M[r * n + c] / d;
      if (!f) continue;
      for (let k = c; k < n; k++) M[r * n + k] -= f * M[c * n + k];
      x[r] -= f * x[c];
    }
  }
  for (let c = n - 1; c >= 0; c--) {
    let v = x[c];
    for (let k = c + 1; k < n; k++) v -= M[c * n + k] * x[k];
    x[c] = v / (M[c * n + c] || 1e-12);
  }
  return x;
}

class Kinematics {
  constructor(manifest) {
    this.links = manifest.links.map((l) => ({
      parent: l.parent ?? -1,
      axis: l.axis ?? [0, 0, 0],
      origin: l.origin,
      lo: (l.range?.[0] ?? 0) * DEG,
      hi: (l.range?.[1] ?? 0) * DEG,
    }));
    this.q = new Array(this.links.length).fill(0);
    // Per link, a world translation riding down the chain (the exploded view; the wasm rig has the same).
    this.slides = this.links.map(() => [0, 0, 0]);
    this.mount = manifest.mount; // { link, origin, rotation }
    this.reach = 40; // mm from the mount face out along the tool to the point that is grabbed
    // Joints the hand moves: every actuated one but the last (the tool's own roll).
    const joints = manifest.joints.map((j) => j.link);
    this.ikJoints = joints.filter((k) => k !== this.mount?.link);
    // The home pose: where the scene was baked.
    this.home = Object.fromEntries(manifest.joints.map((j) => [j.link, (j.value ?? 0) * DEG]));
  }

  clamp(k, v) {
    const l = this.links[k];
    return l.lo === l.hi ? v : Math.min(l.hi, Math.max(l.lo, v));
  }

  fk(q = this.q, slides = this.slides) {
    const out = [];
    this.links.forEach((l, i) => {
      const local = aboutAxis(l.axis, l.origin, q[i]);
      const m = l.parent < 0 ? local : after(out[l.parent], local);
      const s = slides?.[i];
      out.push(s && (s[0] || s[1] || s[2]) ? { r: m.r, t: add(m.t, s) } : m);
    });
    return out;
  }

  // The grab point and the tool's axis (unit, pointing out of the flange), world frame.
  tool(q = this.q) {
    if (!this.mount) return null;
    const m = this.fk(q)[this.mount.link];
    // The tool hangs along the mount's -Z: (0, 0, -1) through the mount rotation, i.e. its third column negated.
    const R = this.mount.rotation;
    const local = [-R[0][2], -R[1][2], -R[2][2]];
    const o = this.mount.origin;
    const tipRest = add(o, scale(local, this.reach));
    const p = apply(m, tipRest);
    const a = norm(sub(apply(m, add(o, local)), apply(m, o)));
    return { p, a };
  }

  // Damped least squares toward `target` (mm), the tool's axis drawn toward `axis` and every joint
  // drawn softly toward the home pose, so a drag gives a natural arm rather than any arm that reaches.
  // Continuous by construction, singular poses included (the tool passing over the base, the arm at full
  // stretch, the wrist lined up): seeded from the angles now and drawn toward them, damping that rises as
  // the arm loses a direction of motion, and no joint moving more than `maxStep` per call. Where the
  // target needs a flip the tool lags behind the hand instead of the arm jumping. Returns the new angles
  // (clamped), not applied.
  ik(target, { iterations = 8, lambda = 30, axisWeight = 120, postureWeight = 10, stayWeight = 40, maxStep = IK_MAX_STEP, axis = [0, 0, -1], tol = 0.5 } = {}) {
    const q0 = this.q.slice();
    const q = q0.slice();
    const J = this.ikJoints;
    const n = J.length;
    // Over the base the tool's position no longer says which way to turn the base joint (its gradient
    // vanishes on the axis): a soft pull of the tool's bearing round the vertical axis toward the target's
    // swings the arm round, a few degrees a step, instead of leaving it stuck on the near side.
    const [ox, oy] = this.links[J[0]]?.origin ?? [0, 0, 0];
    const bearing = (p) => Math.atan2(p[1] - oy, p[0] - ox);
    const wrap = (a) => Math.atan2(Math.sin(a), Math.cos(a));
    const far = Math.hypot(target[0] - ox, target[1] - oy);
    const yawW = IK_YAW_WEIGHT * Math.min(1, far / 80);
    const err = (qq) => {
      const t = this.tool(qq);
      const e = sub(target, t.p);
      const ea = scale(sub(axis, t.a), axisWeight);
      return [
        ...e,
        ...ea,
        yawW * wrap(bearing(target) - bearing(t.p)),
        ...J.map((k) => postureWeight * (this.home[k] - qq[k])),
        ...J.map((k) => stayWeight * (q0[k] - qq[k])),
      ];
    };
    const m = 7 + 2 * n;
    for (let it = 0; it < iterations; it++) {
      const e0 = err(q);
      if (Math.hypot(e0[0], e0[1], e0[2]) < tol) break;
      // Numerical Jacobian of the error: column k = d(err)/dq_k (negated: err = target - f).
      const h = 1e-4;
      const cols = J.map((k) => {
        const qq = q.slice();
        qq[k] += h;
        const e1 = err(qq);
        return e1.map((v, i) => -(v - e0[i]) / h);
      });
      // How well the arm can still move the tool in every direction: the position rows' J J^T, its
      // determinant's cube root (mm per radian), small near a singular pose. Damp harder there.
      const P = [0, 1, 2].map((r) => [0, 1, 2].map((c) => cols.reduce((v, col) => v + col[r] * col[c], 0)));
      const det = P[0][0] * (P[1][1] * P[2][2] - P[1][2] * P[2][1]) - P[0][1] * (P[1][0] * P[2][2] - P[1][2] * P[2][0]) + P[0][2] * (P[1][0] * P[2][1] - P[1][1] * P[2][0]);
      const reach = Math.cbrt(Math.sqrt(Math.max(det, 0)));
      const lam = lambda * (1 + 3 * Math.max(0, 1 - reach / IK_REACH_OK));
      // dq = (J^T J + l^2 I)^-1 J^T e, with J m x n.
      const A = new Array(n * n).fill(0);
      const b = new Array(n).fill(0);
      for (let a = 0; a < n; a++) {
        for (let c = 0; c < n; c++) {
          let v = 0;
          for (let i = 0; i < m; i++) v += cols[a][i] * cols[c][i];
          A[a * n + c] = v + (a === c ? lam * lam : 0);
        }
        for (let i = 0; i < m; i++) b[a] += cols[a][i] * e0[i];
      }
      const dq = solve(A, b, n);
      J.forEach((k, c) => {
        let d = dq[c];
        d = Math.max(-0.12, Math.min(0.12, d));
        q[k] = this.clamp(k, q[k] + d);
      });
    }
    // No joint moves more than maxStep in one call, whatever the solve asked for.
    for (const k of J) q[k] = this.clamp(k, q0[k] + Math.max(-maxStep, Math.min(maxStep, q[k] - q0[k])));
    return q;
  }
}

// ---------------------------------------------------------------- motions
//
// A motion is a loop of poses, joint name -> degrees as offsets from the
// baked pose; the arm eases from one to the next at an unhurried pace and
// holds each long enough for the picture to settle sharp.

const MOTIONS = {
  // The default stage loop: look around the desk, reach, come home.
  showcase: [
    {},
    { J1: 30, J2: -8, J4: -12, J6: 18 },
    { J1: 50, J2: 12, J4: -30, J6: 10 },
    { J1: -20, J2: -10, J4: 8, J6: -10 },
    { J1: -45, J2: 15, J4: -25, J6: 20 },
  ],
};
const MOVE_DEG_PER_S = 38; // the fastest joint's speed through a move
const MIN_MOVE_MS = 1400;
const HOLD_MS = 6000; // the most a pose is held; it moves on sooner once the picture has settled
const HOLD_AFTER_SETTLE_MS = 1500;
const RESUME_MS = 3000; // after a hand lets go, before the loop picks up again
const FIT_EASE_OUT_MS = 70; // 'product' fit: time constant backing off (the arm reaching out)
const FIT_EASE_IN_MS = 320; // and closing in
// A content change (a tool swapped on, a prop shown or carried) reframes on a critically damped spring instead:
// it starts from rest and settles in about 0.8 s, so the camera never jumps out.
const FIT_SOFT_RATE = 7; // 1/s
const GRAB_RADIUS_PX = 56; // how close to the tool a press grabs it (CSS px)

const ease = (t) => 0.5 - 0.5 * Math.cos(Math.PI * Math.min(1, Math.max(0, t)));

// ---------------------------------------------------------------- stage extras
//
// Opt-in set dressing for the product page (all raster tier, studio look):
// a bench, a scale reference, a reach shell; and the exploded view and a
// lens-mount tool swap, which move the rig itself and so show in both tiers.

const EXPLODE_GAP = 0.035; // the gap opened at each joint at t = 1, a share of the arm's rest diagonal
const MUG_FADE_T = 0.3; // the scale reference has faded out by this explode t
const EXPLODE_CLEAR = 0.02; // a motor can's clearance from the body it slides out of, same share
const SWAP_MS = 1400; // a swapTool's default length
const SWAP_TWIST = 45 * DEG; // the lens-mount turn
const SWAP_BACK = 0.45; // how far a tool backs off its mount, a share of its own length
const STAGE_FADE_MS = 450; // bench / reach fade
// Page colours per studio theme, with the bench's and the reach shell's defaults (display-encoded rgb).
const BENCH_COLOR = { dark: [0.11, 0.097, 0.084], light: [0.855, 0.825, 0.77] };
const REACH_STYLE = { dark: { color: [0.96, 0.92, 0.86], opacity: 0.16 }, light: { color: [0.2, 0.17, 0.14], opacity: 0.13 } };
// Props: objects on the floor for scale (setScaleRef) or for the tool to carry (placeProp, grabProp). A scene lists
// its own in scene.json `props` (id -> { url } of a GLB beside it, or { builtin }); the built-in one is a plain mug,
// modelled here (mm, Z up, standing on the floor at the origin), which a scene without `props` gets.
const BUILTIN_PROPS = { mug: { diameter: 82, height: 95, material: [0.72, 0.71, 0.69, 0, 0.32, 0.25, 0.08, 0] } };
const PROP_FADE_MS = 400; // a prop shown or taken away fades this long
const PROP_SETTLE_MS = 160; // a released prop above the floor eases down this long per 10 mm (at least)
// Where a scale reference stands, from the base's axis: beside its foot, toward the default camera.
const SCALE_REF_AT = [-70, -215];
const TRI_BYTES = 64;
// The room the raster tier keeps for props (raster.rs PROP_TRIANGLES, PROP_MATERIALS).
const PROP_ROOM = { triangles: 8192, materials: 8 };

function hexRgb(c) {
  if (Array.isArray(c)) return c.slice(0, 3);
  const m = /^#?([0-9a-f]{6})$/i.exec(String(c ?? ''));
  if (!m) return null;
  const n = parseInt(m[1], 16);
  return [(n >> 16) / 255, ((n >> 8) & 255) / 255, (n & 255) / 255];
}

// A unit normal to the 32-bit octahedral code the raster shader decodes (snorm16 x 2).
function octBits(n) {
  const l = Math.abs(n[0]) + Math.abs(n[1]) + Math.abs(n[2]) || 1;
  let x = n[0] / l;
  let y = n[1] / l;
  if (n[2] < 0) [x, y] = [(1 - Math.abs(y)) * (x >= 0 ? 1 : -1), (1 - Math.abs(x)) * (y >= 0 ? 1 : -1)];
  const q = (v) => Math.round(Math.max(-1, Math.min(1, v)) * 32767) & 0xffff;
  return (q(x) | (q(y) << 16)) >>> 0;
}

// Triangles of a plain mug, Ø`diameter` x `height`, as [p0, n0, p1, n1, p2, n2] lists: a lathed wall (outer,
// rounded rim, inner, cavity floor, foot) and a D handle swept round the side.
function mugTriangles({ diameter, height }) {
  const R = diameter / 2;
  const wall = 3.6;
  const floor = 7;
  const lip = wall / 2;
  // The profile, outside up over the rim and down inside: [r, z] with the outward normal's [nr, nz].
  const prof = [];
  const P = (r, z, nr, nz) => prof.push([r, z, nr, nz]);
  P(0, 0, 0, -1);
  P(R - 4, 0, 0, -1);
  for (let k = 0; k <= 4; k++) {
    const a = -Math.PI / 2 + (k / 4) * (Math.PI / 2);
    P(R - 4 + 4 * Math.cos(a), 4 + 4 * Math.sin(a), Math.cos(a), Math.sin(a));
  }
  P(R, height - lip, 1, 0);
  for (let k = 0; k <= 6; k++) {
    const a = (k / 6) * Math.PI;
    P(R - lip + lip * Math.cos(a), height - lip + lip * Math.sin(a), Math.cos(a), Math.sin(a));
  }
  P(R - wall, floor + 3, -1, 0);
  for (let k = 0; k <= 3; k++) {
    const a = (k / 3) * (Math.PI / 2);
    P(R - wall - 3 + 3 * Math.cos(a), floor + 3 - 3 * Math.sin(a), -Math.cos(a), Math.sin(a));
  }
  P(0, floor, 0, 1);
  const tris = [];
  const seg = 72;
  const ring = (k, j) => {
    const [r, z, nr, nz] = prof[k];
    const a = (j / seg) * 2 * Math.PI;
    const c = Math.cos(a);
    const s = Math.sin(a);
    return [[r * c, r * s, z], [nr * c, nr * s, nz]];
  };
  for (let k = 0; k + 1 < prof.length; k++) {
    for (let j = 0; j < seg; j++) {
      const a = ring(k, j);
      const b = ring(k, j + 1);
      const c = ring(k + 1, j + 1);
      const d = ring(k + 1, j);
      // Wound so the outward side faces out (the raster shades both sides; this keeps culling honest).
      tris.push([a, b, c], [a, c, d]);
    }
  }
  // The handle: a tube of radius 5.5 swept round a D in the xz plane, on the +x side.
  const tube = 5.5;
  const path = [];
  const top = height * 0.78;
  const bot = height * 0.24;
  const mid = (top + bot) / 2;
  const reach = R * 0.62;
  for (let k = 0; k <= 24; k++) {
    const a = -Math.PI / 2 + (k / 24) * Math.PI;
    path.push([R - 1.5 + reach * Math.cos(a), 0, mid + ((top - bot) / 2) * Math.sin(a)]);
  }
  const around = 18;
  const frame = (k) => {
    const p = path[k];
    const q = path[Math.min(path.length - 1, k + 1)];
    const o = path[Math.max(0, k - 1)];
    const t = norm(sub(q, o));
    const b = [0, 1, 0];
    const nrm = cross(b, t);
    return { p, b, n: nrm };
  };
  const tubePt = (k, j) => {
    const f = frame(k);
    const a = (j / around) * 2 * Math.PI;
    const d = add(scale(f.n, Math.cos(a)), scale(f.b, Math.sin(a)));
    return [add(f.p, scale(d, tube)), d];
  };
  for (let k = 0; k + 1 < path.length; k++) {
    for (let j = 0; j < around; j++) {
      const a = tubePt(k, j);
      const b = tubePt(k, j + 1);
      const c = tubePt(k + 1, j + 1);
      const d = tubePt(k + 1, j);
      tris.push([a, c, b], [a, d, c]);
    }
  }
  return tris;
}

// A GLB's triangles in the viewer's frame (glTF's Y-up metres -> Z-up mm): { groups: [{ tris, material }],
// materials: [colourway rows] }. Plain glTF 2.0: triangle primitives with float positions (normals optional,
// else flat), any index type, node transforms, metallic-roughness materials (+ clearcoat). No compression.
function readGlb(buf) {
  const dv = new DataView(buf);
  if (dv.getUint32(0, true) !== 0x46546c67) throw new Error('not a GLB');
  let json = null;
  let bin = null;
  for (let at = 12; at < buf.byteLength; ) {
    const len = dv.getUint32(at, true);
    const type = dv.getUint32(at + 4, true);
    if (type === 0x4e4f534a) json = JSON.parse(new TextDecoder().decode(new Uint8Array(buf, at + 8, len)));
    else if (type === 0x004e4942) bin = buf.slice(at + 8, at + 8 + len);
    at += 8 + len;
  }
  const doc = json;
  const access = (k) => {
    const a = doc.accessors[k];
    const v = doc.bufferViews[a.bufferView];
    const n = { SCALAR: 1, VEC3: 3 }[a.type];
    const T = { 5121: Uint8Array, 5123: Uint16Array, 5125: Uint32Array, 5126: Float32Array }[a.componentType];
    const off = (v.byteOffset ?? 0) + (a.byteOffset ?? 0);
    const stride = v.byteStride ? v.byteStride / T.BYTES_PER_ELEMENT : n;
    const src = new T(bin, off, (a.count - 1) * stride + n);
    return (i) => (n === 1 ? src[i * stride] : [src[i * stride], src[i * stride + 1], src[i * stride + 2]]);
  };
  // Column-major 4x4s, as glTF writes them.
  const mul4 = (a, b) => {
    const o = new Array(16).fill(0);
    for (let c = 0; c < 4; c++) for (let r = 0; r < 4; r++) for (let k = 0; k < 4; k++) o[c * 4 + r] += a[k * 4 + r] * b[c * 4 + k];
    return o;
  };
  const local = (nd) => {
    if (nd.matrix) return nd.matrix;
    const [x, y, z, w] = nd.rotation ?? [0, 0, 0, 1];
    const [sx, sy, sz] = nd.scale ?? [1, 1, 1];
    const [tx, ty, tz] = nd.translation ?? [0, 0, 0];
    return [
      (1 - 2 * (y * y + z * z)) * sx, 2 * (x * y + z * w) * sx, 2 * (x * z - y * w) * sx, 0,
      2 * (x * y - z * w) * sy, (1 - 2 * (x * x + z * z)) * sy, 2 * (y * z + x * w) * sy, 0,
      2 * (x * z + y * w) * sz, 2 * (y * z - x * w) * sz, (1 - 2 * (x * x + y * y)) * sz, 0,
      tx, ty, tz, 1,
    ];
  };
  const xf = (m, p, w) => [0, 1, 2].map((r) => m[r] * p[0] + m[4 + r] * p[1] + m[8 + r] * p[2] + w * m[12 + r]);
  // glTF (x, y, z) m -> viewer (x, -z, y) mm
  const toV = (p, k) => [p[0] * k, -p[2] * k, p[1] * k];
  const groups = new Map();
  const walk = (k, parent) => {
    const nd = doc.nodes[k];
    const m = mul4(parent, local(nd));
    for (const prim of nd.mesh != null ? doc.meshes[nd.mesh].primitives : []) {
      if ((prim.mode ?? 4) !== 4) continue;
      const P = access(prim.attributes.POSITION);
      const N = prim.attributes.NORMAL != null ? access(prim.attributes.NORMAL) : null;
      const I = prim.indices != null ? access(prim.indices) : (i) => i;
      const count = prim.indices != null ? doc.accessors[prim.indices].count : doc.accessors[prim.attributes.POSITION].count;
      const tris = groups.get(prim.material ?? -1) ?? [];
      groups.set(prim.material ?? -1, tris);
      for (let t = 0; t + 2 < count; t += 3) {
        const c = [0, 1, 2].map((e) => toV(xf(m, P(I(t + e)), 1), 1000));
        const flat = norm(cross(sub(c[1], c[0]), sub(c[2], c[0])));
        tris.push(c.map((p, e) => [p, N ? norm(toV(xf(m, N(I(t + e)), 0), 1)) : flat]));
      }
    }
    for (const ch of nd.children ?? []) walk(ch, m);
  };
  const ident = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
  for (const k of doc.scenes?.[doc.scene ?? 0]?.nodes ?? doc.nodes.map((_, i) => i)) walk(k, ident);
  const keys = [...groups.keys()];
  const materials = keys.map((mi) => {
    const m = doc.materials?.[mi];
    const pbr = m?.pbrMetallicRoughness ?? {};
    const cc = m?.extensions?.KHR_materials_clearcoat ?? {};
    const [r, g, b] = pbr.baseColorFactor ?? [0.7, 0.7, 0.7];
    return [r, g, b, pbr.metallicFactor ?? 1, pbr.roughnessFactor ?? 1, cc.clearcoatFactor ?? 0, cc.clearcoatRoughnessFactor ?? 0, 0];
  });
  return { groups: keys.map((mi, k) => ({ tris: groups.get(mi), material: k })), materials };
}

// A prop's bounds ([lo, hi], mm, its own frame) from its triangle groups.
function propBounds(groups) {
  const lo = [Infinity, Infinity, Infinity];
  const hi = [-Infinity, -Infinity, -Infinity];
  for (const g of groups) for (const t of g.tris) for (const [p] of t) for (let k = 0; k < 3; k++) (lo[k] = Math.min(lo[k], p[k])), (hi[k] = Math.max(hi[k], p[k]));
  return [lo, hi];
}

// A rigid motion's inverse.
function invert(m) {
  const r = [m.r[0], m.r[3], m.r[6], m.r[1], m.r[4], m.r[7], m.r[2], m.r[5], m.r[8]];
  const t = mulVec(r, m.t);
  return { r, t: [-t[0], -t[1], -t[2]] };
}

// Triangle records (the slab's 64-byte layout) for prop `instance`, material `material` of the props' table.
function propRecords(tris, instance, material) {
  const buf = new ArrayBuffer(tris.length * TRI_BYTES);
  const f = new Float32Array(buf);
  const u = new Uint32Array(buf);
  tris.forEach((t, i) => {
    const o = i * 16;
    for (let c = 0; c < 3; c++) {
      f.set(t[c][0], o + c * 4);
      u[o + c * 4 + 3] = octBits(t[c][1]);
    }
    u[o + 12] = material;
    u[o + 13] = instance;
    u[o + 14] = 3; // shading normals | the props' own material table
    u[o + 15] = 0;
  });
  return new Uint8Array(buf);
}

// A rigid motion as the 12 row-major floats the wasm takes.
const rows12 = (m) => [m.r[0], m.r[1], m.r[2], m.t[0], m.r[3], m.r[4], m.r[5], m.t[1], m.r[6], m.r[7], m.r[8], m.t[2]];

// ---------------------------------------------------------------- viewer

class Viewer {
  constructor(canvas, opts) {
    this.canvas = canvas;
    this.orbit = opts.orbit !== false;
    this.listeners = { ready: new Set(), settled: new Set(), error: new Set(), interact: new Set(), grab: new Set(), release: new Set() };
    this.isReady = false; // a frame of the current scene is on the canvas
    this.dead = false;
    this.renderer = null;
    this.scene = null; // { base, manifest, tools: Map(id -> 'loading' | 'ready') }
    this.colorway = opts.colorway ?? null;
    // A comparison variant baked beside each colourway as "<colourway>~<variant>" (the scene's `variants`).
    // `?variant=` on the page picks one too, so a page that embeds the viewer can be compared without changing it.
    this.variant = opts.variant ?? (typeof location !== 'undefined' ? new URLSearchParams(location.search).get('variant') : null);
    this.tool = opts.tool ?? null;
    this.wanted = this.tool; // the last tool asked for, shown or still loading
    this.view = null; // { azimuth, elevation } in degrees
    this.loadToken = 0;
    this.toolToken = 0;

    // The render loop's state.
    this.phase = 'idle'; // 'draft' | 'settle' | 'refine' | 'idle'
    this.frame = 0;
    this.changed = false;
    this.lastChange = 0;
    this.running = false;
    this.pointer = null;
    this.motion = false; // frames shown are being blended
    this.timer = 0;
    this.msPerPixel = 0; // smoothed cost of one draft pass, per pixel
    this.passes = 0;
    this.batch = 1; // settle passes per tick
    this.renderSize = [0, 0];
    this.settleStart = 0;
    this.stats = { draftMs: 0, draftSize: [0, 0], settleMs: 0, settleSize: [0, 0], samples: 0 };

    // Stage behaviour: a motion loop the arm plays on its own, and a hand that can grab the tool.
    this.grabbable = !!opts.grab;
    // Framing: 'scene' (the scene's camera, backing off on a narrow canvas) or 'product' (the arm, its tool and the
    // showcase loop's reach fitted to the canvas whatever its shape, `fitMargin` of it left clear on each side).
    this.fit = opts.fit === 'product' ? 'product' : 'scene';
    this.fitMargin = opts.fitMargin ?? 0.06;
    // CSS px at each side of the canvas the 'product' fit keeps the arm out of (page text over a full-bleed canvas).
    this.fitInset = { left: opts.fitInset?.left ?? 0, right: opts.fitInset?.right ?? 0 };
    this._fitCur = null; // the framing drawn: { target, d }, easing toward the pose's
    // The studio look: the product on the page colour, rig turning with the camera, shadow-only floor.
    this.studio = STUDIO_THEMES[opts.studio] ? opts.studio : null;
    // A number for every theme, or omitted for each theme's own (STUDIO_EXPOSURE).
    this.studioExposure = opts.studioExposure ?? null;
    // HDR: on an extended-range display, an rgba16float canvas whose
    // highlights reach past SDR white (`hdr: false` keeps SDR, a number sets
    // the headroom; 'auto' asks the display).
    const hdrWanted = opts.hdr ?? 'auto';
    const highRange = typeof matchMedia === 'function' && matchMedia('(dynamic-range: high)').matches;
    this.hdrHeadroom = hdrWanted === false ? 0
      : typeof hdrWanted === 'number' ? hdrWanted
      : highRange ? 2 : 0;
    // Still frames are denoised edge-aware before they are shown (`denoise: false` shows the bare average).
    this.denoise = opts.denoise !== false;
    // Frames are rasterized at the canvas's own resolution, moving or not:
    // a still picture is the last moving frame, so nothing changes when
    // things stop. `trace: true` has the tracer take over at rest;
    // `raster: false` traces motion too.
    this.raster = opts.raster !== false;
    this.trace = !this.raster || opts.trace === true;
    // Stage extras (see setBench, setScaleRef, setReach, setExplode, swapTool, setFitScale).
    this.bench = null; // { on, opts, k (shown share, eased) }
    this.scaleRef = null; // { id, k }
    this.reachState = null; // { radius, opts, k, on }
    this.explodeT = 0;
    this.swapToken = 0;
    this.swapping = null; // { touched: Set(instance) } while a swapTool runs
    this.fitLock = null; // { mmPerPx } | { auto: true, refs: Map(url -> { manifest, kin }) }
    this._fades = new Map(); // name -> { from, to, t0, ms }
    this._offsets = new Map(); // instance -> its own-frame offset (a tool mid-swap, an exploded actuator)
    this.kin = null; // Kinematics for the current scene
    this.player = null; // { name, poses, k, from, to, t0, dur, holdUntil, pausedUntil }
    this.hand = null; // { id, plane point, offset } while the tool is held
    this.slideQ = new Map(); // sliding joint name -> its value (mm), where the page has set it
    // Extra parts packed into the same scene (addArm, addBody): id -> { id, kind, manifest, kin, place, tool, ... }.
    this.extras = new Map();
    this._baked = new Map(); // absolute scene URL -> Promise({ base, manifest, nodes, tris }), so a second arm is not refetched
    this.extraProps = new Map(); // prop id -> its GLB's URL, added with loadProp (kept across scenes)
    this.propDefs = new Map(); // prop id -> { groups, materials, bounds } for the current scene
    this.propK = new Map(); // prop id -> how far faded in (0..1)
    this.propLast = new Map(); // prop id -> its last shown pose (where it fades out)
    this.propAt = new Map(); // prop id -> its world pose ({ r, t }), where the page placed or let go of it
    this.carry = null; // { id, rel: its pose in the tool link's frame } while the tool carries a prop
    this.moveToken = 0;
    this.cam = null; // { eye, f, r, u, tan, aspect } as last applied
    this.interacted = false;
    this._saved = { touchAction: canvas.style.touchAction, cursor: canvas.style.cursor };
    this._onDown = (e) => this._pointerDown(e);
    this._onMove = (e) => this._pointerMove(e);
    this._onUp = (e) => this._pointerUp(e);
    if (this.orbit) {
      // Horizontal drags orbit; vertical touch drags still scroll the page.
      canvas.style.touchAction = 'pan-y';
      canvas.style.cursor = 'grab';
      canvas.addEventListener('pointerdown', this._onDown);
      canvas.addEventListener('pointermove', this._onMove);
      canvas.addEventListener('pointerup', this._onUp);
      canvas.addEventListener('pointercancel', this._onUp);
    }
    // A touch that starts on the tool must not scroll the page: only a non-passive touchstart can stop that.
    this._onTouch = (e) => {
      const t = e.touches[0];
      if (t && e.touches.length === 1 && this._hitsTool(t.clientX, t.clientY)) e.preventDefault();
    };
    if (this.grabbable) canvas.addEventListener('touchstart', this._onTouch, { passive: false });
    // The motion loop only runs while the canvas can be seen.
    this.onscreen = true;
    if (typeof IntersectionObserver !== 'undefined') {
      this._io = new IntersectionObserver((es) => (this.onscreen = es[es.length - 1].isIntersecting));
      this._io.observe(canvas);
    }
    this._observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => this.resize());
    this._observer?.observe(canvas);
    // True scale across scenes (setFitScale), from the start.
    if (opts.fitScale != null) this.setFitScale(opts.fitScale, opts.fitScenes);
  }

  // ---- events

  emit(type, payload) {
    for (const fn of [...this.listeners[type]]) {
      try {
        fn(payload);
      } catch (e) {
        console.error(e);
      }
    }
  }

  // A problem the viewer survives (a tool that would not load): say so and carry on.
  _warn(error) {
    error.fatal = false;
    this.emit('error', error);
  }

  // The end of this viewer: stop, blank the canvas, say why. Never throws.
  _fail(error) {
    if (this.dead) return;
    error.fatal = true;
    this._teardown();
    this.emit('error', error);
  }

  _teardown() {
    this.dead = true;
    live.delete(this);
    clearTimeout(this.timer);
    const c = this.canvas;
    c.removeEventListener('pointerdown', this._onDown);
    c.removeEventListener('pointermove', this._onMove);
    c.removeEventListener('pointerup', this._onUp);
    c.removeEventListener('pointercancel', this._onUp);
    c.removeEventListener('touchstart', this._onTouch);
    this._io?.disconnect();
    cancelAnimationFrame(this._playRaf);
    c.style.touchAction = this._saved.touchAction;
    c.style.cursor = this._saved.cursor;
    this._observer?.disconnect();
    try {
      this.renderer?.free();
    } catch {
      /* the device may already be gone */
    }
    this.renderer = null;
    // Resizing a canvas drops its drawing buffer: this is what blanks it.
    try {
      c.width = c.width; // eslint-disable-line no-self-assign
    } catch {
      /* nothing to blank */
    }
  }

  // ---- scenes

  async load(url) {
    const token = ++this.loadToken;
    this._cancelSwap();
    const { base, manifest } = await fetchScene(url);
    const tool = this._toolFor(manifest, this.wanted);
    const [nodes, triangles, chunk, props] = await Promise.all([
      fetchChunk(base, manifest.slabs.nodes),
      fetchChunk(base, manifest.slabs.triangles),
      tool ? this._fetchTool(base, manifest.tools[tool]) : null,
      this._fetchProps(base, manifest),
    ]);
    if (this.dead || token !== this.loadToken) return false;

    if (!this.renderer) {
      const format = this.hdrHeadroom > 1 ? 'rgba16float' : navigator.gpu.getPreferredCanvasFormat();
      this.renderer = new glue.Renderer(this.canvas, format);
      this.renderer.setHdr(Math.max(this.hdrHeadroom, 1));
      this.renderer.setDenoise(this.denoise);
      this._sizeCanvas();
    }
    const part = { manifest, nodes, tris: triangles, chunks: new Map() };
    if (tool) part.chunks.set(tool, chunk);
    this._baked.set(new URL(url, document.baseURI).href, Promise.resolve({ base, manifest: structuredClone(manifest), nodes, tris: triangles }));
    this.scene = {
      base,
      manifest,
      tools: new Map(),
      part,
      // The scene's own material table, before any extra part's rows are appended (see _upload).
      own: { count: manifest.materials.length },
    };
    this._upload();
    const look = manifest.look ?? {};
    this.renderer.setLook(look.theme ?? 1, look.background ?? 0, !!look.ground, look.maxDepth ?? 6, look.fireflyClamp ?? 12);
    const env = look.environment;
    if (env) this.renderer.setEnvironment(new Float32Array([...env.zenith, ...env.horizon, ...env.ground]), env.intensity);

    this.sceneUrl = url;
    this._offsets = new Map();
    this._explodeSigns = null;
    this._cans = null;
    this.isReady = false;
    if (tool) this.scene.tools.set(tool, 'ready');
    this.tool = tool;
    this._showTool();
    this._applySlides();
    this._applyStudio();
    if (!(this.colorway in manifest.colorways)) this.colorway = manifest.defaultColorway ?? Object.keys(manifest.colorways)[0];
    this.renderer.setMaterialBase(Object.keys(manifest.colorways).indexOf(this._way()) * manifest.materials.length);
    this.kin = new Kinematics(manifest);
    this._fitCur = null;
    // A move or a hand from the old rig means nothing on this one; a carried prop stays where it was.
    this.hand = null;
    this.moveToken++;
    if (this.carry) this._dropCarry();
    if (this.player) this.player.from = null;
    for (const j of manifest.joints) this.kin.q[j.link] = this.renderer.setAngle(j.link, (j.value ?? 0) * DEG);
    this._reach();
    if (this.fitLock?.auto) this._addFitRef(url, manifest);
    this._loadProps(props);
    this._applyExplode();
    this._restoreExtras();
    this._applyStage();
    // The camera's direction is the viewer's, kept across scenes; where it
    // looks and from how far is the scene's.
    const cam = manifest.camera;
    this.view ??= { azimuth: cam.azimuth, elevation: cam.elevation };
    this._clampView();
    this._invalidate();
    return true;
  }

  // The tool to show in `manifest` when `wanted` was asked for.
  _toolFor(manifest, wanted) {
    return wanted != null && manifest.tools && wanted in manifest.tools ? wanted : null;
  }

  async _fetchTool(base, tool) {
    const [nodes, triangles] = await Promise.all([fetchChunk(base, tool.nodes), fetchChunk(base, tool.triangles)]);
    return { nodes, triangles };
  }

  // Write a tool's chunk into the composite where its part lands (the primary scene's, or extra part `x`'s), and
  // keep it so a rebuild of the composite carries it.
  _writeTool(tool, chunk, id, x = null) {
    const part = x ?? this.scene.part;
    part.chunks.set(id, chunk);
    const at = (x ?? this.scene).at;
    const n = new Uint8Array(chunk.nodes.length);
    relocNodes(chunk.nodes, n, 0, at.nodeDelta, at.triBase);
    const t = new Uint8Array(chunk.triangles.length);
    relocTris(chunk.triangles, t, 0, at.instBase, at.matBase);
    this.renderer.writeChunk(false, tool.nodes.offset + at.nodeDelta * NODE_BYTES, n);
    this.renderer.writeChunk(true, tool.triangles.offset + at.triBase * TRI_BYTES, t);
  }

  // ---- composite: the primary scene plus extra parts (addArm, addBody)

  // Every instance the wasm holds (props are numbered after them).
  _instanceCount() {
    let n = this.scene?.manifest.instances.length ?? 0;
    for (const x of this.extras.values()) n += x.manifest.instances.length;
    return n;
  }

  // Pack the primary scene and every extra part into one instanced scene and hand it to the wasm (see
  // compositeLayout). The primary's material table grows by each extra part's rows, namespaced "<id>:<name>",
  // per colourway: the part's own colourway of the same name (or the one it was added with, else its default).
  _upload() {
    const sc = this.scene;
    const m = sc.manifest;
    const xs = [...this.extras.values()];
    const ways = Object.keys(m.colorways);
    // The primary's own rows (finish edits kept), then each extra's.
    m.materials.length = sc.own.count;
    for (const w of ways) m.colorways[w].length = sc.own.count;
    for (const x of xs) {
      const xm = x.manifest;
      x.matCount = xm.materials.length;
      for (const name of xm.materials) m.materials.push(`${x.id}:${name}`);
      for (const w of ways) {
        const base = w.split('~')[0];
        const from = x.colorway && x.colorway in xm.colorways ? x.colorway
          : w in xm.colorways ? w : base in xm.colorways ? base : (xm.defaultColorway ?? Object.keys(xm.colorways)[0]);
        m.colorways[w].push(...xm.colorways[from].map((r) => r.slice()));
      }
    }
    const L = compositeLayout([{ manifest: m, matCount: sc.own.count }, ...xs]);
    sc.at = L.at[0];
    xs.forEach((x, k) => (x.at = L.at[k + 1]));
    const nodes = new Uint8Array(L.nodes);
    const tris = new Uint8Array(L.tris);
    const links = new Float32Array(L.links * 9);
    const instances = new Float32Array(L.instances * 9);
    [sc.part, ...xs].forEach((part, k) => {
      const pm = part.manifest;
      const at = L.at[k];
      const front = 1 + 2 * pm.instances.length;
      const have = new Uint32Array(part.nodes.buffer, part.nodes.byteOffset, 12)[8];
      if (have !== pm.instances.length) throw new Error(`composite: node slab says ${have} instances, scene.json ${pm.instances.length}`);
      relocNodes(part.nodes.subarray(front * NODE_BYTES), nodes, (front + at.nodeDelta) * NODE_BYTES, at.nodeDelta, at.triBase);
      relocTris(part.tris, tris, at.triBase * TRI_BYTES, at.instBase, at.matBase);
      for (const [id, c] of part.chunks) {
        const t = pm.tools[id];
        relocNodes(c.nodes, nodes, t.nodes.offset + at.nodeDelta * NODE_BYTES, at.nodeDelta, at.triBase);
        relocTris(c.triangles, tris, t.triangles.offset + at.triBase * TRI_BYTES, at.instBase, at.matBase);
      }
      pm.links.forEach((l, i) => {
        const [lo, hi] = l.range ?? [0, 0];
        const parent = l.parent == null || l.parent < 0 ? -1 : l.parent + at.linkBase;
        links.set([parent, ...(l.axis ?? [0, 0, 0]), ...l.origin, lo * DEG, hi * DEG], (at.linkBase + i) * 9);
      });
      pm.instances.forEach((n, i) => {
        const link = n.link == null ? -1 : n.link + at.linkBase;
        instances.set([link, n.root + at.nodeDelta, ...n.bounds[0], ...n.bounds[1], 0], (at.instBase + i) * 9);
      });
    });
    const per = m.materials.length;
    const materials = new Float32Array(ways.length * per * 8);
    ways.forEach((id, w) => m.colorways[id].forEach((row, k) => materials.set(row, (w * per + k) * 8)));
    const look = m.look ?? {};
    const lights = new Float32Array((look.lights ?? []).flatMap((l) => [...l.center, ...l.u, ...l.v, ...l.emission]));
    const [w, h] = this._draftSize(DRAFT_BURST);
    this.renderer.loadScene(nodes, tris, links, instances, materials, lights, w, h);
    this.renderSize = [w, h];
  }

  // After the composite was rebuilt (a part added or taken away): everything the wasm forgot, put back as it was.
  _rebuild() {
    this._cancelSwap();
    const keep = { k: new Map(this.propK), want: this._propWant && new Map(this._propWant) };
    this._upload();
    this._showTool();
    this._applySlides();
    for (const [i, off] of this._offsets) this.renderer.setInstanceOffset(i, rows12(off));
    this._applyColorway();
    this.kin.q.forEach((v, i) => this.renderer.setAngle(i, v));
    this.kin.slides.forEach((v, i) => (v[0] || v[1] || v[2]) && this.renderer.setLinkSlide(i, v[0], v[1], v[2]));
    this._loadProps(this.propDefs);
    this.propK = keep.k;
    this._propWant = keep.want;
    this._restoreExtras();
    this._applyStudio();
    this._applyStage();
    this._fitSoft();
    this._invalidate();
  }

  // Every extra part's angles, visibility and placement to the wasm.
  _restoreExtras() {
    for (const x of this.extras.values()) {
      x.kin.q.forEach((v, i) => (x.kin.q[i] = this.renderer.setAngle(x.at.linkBase + i, v)));
      this._showExtra(x);
      this._poseExtra(x);
    }
  }

  // An extra arm shows its own tool's instances (or its bare flange); set dressing (a desk) never.
  _showExtra(x) {
    x.manifest.instances.forEach((n, i) => {
      const on = !isSet(n) && !x.hidden.has(n.name.split('#')[0]) && (n.tool === undefined || n.tool === (x.tool ?? null));
      this.renderer.setVisible(x.at.instBase + i, on);
    });
  }

  // An extra part is placed by its instances' own-frame offsets, so the wasm needs no new links: the wasm poses
  // instance i at fk(link) * offset, and fk(link)^-1 * place * fk(link) * own makes that place * fk(link) * own
  // (own: a sliding joint's offset). Called after every change to the part's angles, slides or place.
  _poseExtra(x) {
    const T = x.kin.fk();
    x.manifest.instances.forEach((n, i) => {
      const own = this._slideOffset(i, x);
      const L = n.link == null ? IDENT : T[n.link];
      let off = after(x.place, own ? after(L, own) : L);
      off = after(invert(L), off);
      this.renderer.setInstanceOffset(x.at.instBase + i, rows12(off));
    });
  }

  // Instance i of extra part x, posed in the world now.
  _extraInstancePose(x, n, i, T = x.kin.fk()) {
    const own = this._slideOffset(i, x);
    const L = n.link == null ? IDENT : T[n.link];
    return after(x.place, own ? after(L, own) : L);
  }

  // Exactly one end-of-arm instance is visible: the active tool's, or the
  // bare flange when there is none.
  _showTool() {
    this.scene.manifest.instances.forEach((n, i) => {
      const on = n.tool === undefined ? !(this.studio && isSet(n)) : n.tool === (this.tool ?? null);
      this.renderer.setVisible(i, on);
    });
  }

  // The studio rig, sized and centred for this scene: on the product's bbox centre, scaled by its
  // rest bounds (not its pose, so the lights hold still while the arm moves).
  _applyStudio() {
    const m = this.scene.manifest;
    if (!this.studio) return void this.renderer.setStudio(0, 0, 0, 0, 1, 1000, 1);
    const lo = [Infinity, Infinity, Infinity];
    const hi = [-Infinity, -Infinity, -Infinity];
    for (const n of m.instances) {
      if (isSet(n) || (n.tool !== undefined && n.tool !== (this.tool ?? null))) continue;
      if (this.tool && n.name === 'bare') continue; // the bare flange is under the tool
      for (let k = 0; k < 3; k++) {
        lo[k] = Math.min(lo[k], n.bounds[0][k]);
        hi[k] = Math.max(hi[k], n.bounds[1][k]);
      }
    }
    // Extra parts by their rest bounds where they are placed (re-read when a part comes, goes or lands).
    for (const x of this.extras.values()) {
      for (const n of x.manifest.instances) {
        if (isSet(n) || n.tool !== undefined) continue;
        for (let c = 0; c < 8; c++) {
          const p = apply(x.place, [n.bounds[c & 1][0], n.bounds[(c >> 1) & 1][1], n.bounds[(c >> 2) & 1][2]]);
          for (let k = 0; k < 3; k++) (lo[k] = Math.min(lo[k], p[k])), (hi[k] = Math.max(hi[k], p[k]));
        }
      }
    }
    const diag = Math.hypot(hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]);
    const perMetre = { mm: 1000, cm: 100, m: 1 }[m.units] ?? 1000;
    // On the product's centre, as the Blender studio does, not the camera target.
    const [cx, cy, cz] = [0, 1, 2].map((k) => (lo[k] + hi[k]) / 2);
    this.renderer.setStudio(STUDIO_THEMES[this.studio], cx, cy, cz, diag, perMetre, this.studioExposure ?? STUDIO_EXPOSURE[this.studio]);
  }

  setStudio(theme) {
    if (this.dead || !this.scene) return;
    this.studio = STUDIO_THEMES[theme] ? theme : null;
    this._showTool();
    this._applyStudio();
    this._applyStage();
    this._invalidate();
  }

  // ---- the contract

  /** The material table drawn: the colourway's variant when the scene bakes one, else the colourway itself. */
  _way() {
    const v = `${this.colorway}~${this.variant}`;
    return this.variant && v in this.scene.manifest.colorways ? v : this.colorway;
  }

  _applyColorway() {
    const ways = Object.keys(this.scene.manifest.colorways);
    this.renderer.setMaterialBase(ways.indexOf(this._way()) * this.scene.manifest.materials.length);
    this._invalidate();
  }

  setColorway(id) {
    if (this.dead || !this.scene) return;
    if (!(id in this.scene.manifest.colorways)) return console.warn(`[vcad-viewer] this scene has no colourway "${id}"`);
    this.colorway = id;
    this._applyColorway();
  }

  /**
   * A material's surface finish in the raster tier (the tracer ignores it):
   * positive a moulded grain (1 full), negative turned, its highlight drawn
   * out across grooves round the nearest joint axis (-1 full), 0 smooth.
   * Applies to `colorway` (an id, or a list), or every colourway when
   * left out. Returns the finish now set in the shown colourway.
   */
  setFinish(material, value, colorway) {
    if (this.dead || !this.scene) return;
    const { manifest } = this.scene;
    const k = manifest.materials.indexOf(material);
    if (k < 0) return console.warn(`[vcad-viewer] this scene has no material "${material}"`);
    const ways = Object.keys(manifest.colorways);
    const want = colorway == null ? ways : [colorway].flat();
    const finish = Math.max(-2, Math.min(2, Number(value) || 0));
    for (const id of want) {
      const w = ways.indexOf(id);
      if (w < 0) {
        console.warn(`[vcad-viewer] this scene has no colourway "${id}"`);
        continue;
      }
      manifest.colorways[id][k][7] = finish;
      this.renderer.setFinish(w * manifest.materials.length + k, finish);
      // The same material on the extra parts (their rows are namespaced "<id>:<name>").
      for (const x of this.extras.values()) {
        const kx = manifest.materials.indexOf(`${x.id}:${material}`);
        if (kx < 0) continue;
        manifest.colorways[id][kx][7] = finish;
        this.renderer.setFinish(w * manifest.materials.length + kx, finish);
        const xk = x.manifest.materials.indexOf(material);
        for (const row of Object.values(x.manifest.colorways)) if (row[xk]) row[xk][7] = finish;
      }
    }
    this._invalidate();
    return this.getFinish(material);
  }

  /** A material's finish in the shown colourway (see setFinish). */
  getFinish(material) {
    const m = this.scene?.manifest;
    const k = m ? m.materials.indexOf(material) : -1;
    return k < 0 ? undefined : (m.colorways[this._way()][k][7] ?? 0);
  }

  setVariant(id) {
    if (this.dead || !this.scene) return;
    this.variant = id || null;
    this._applyColorway();
  }

  async setTool(id, opts = {}) {
    if (this.dead || !this.scene) return;
    if (opts?.arm != null && opts.arm !== 'main') return this._setExtraTool(opts.arm, id);
    this._cancelSwap();
    const scene = this.scene;
    id = id ?? null;
    if (id !== null && !(scene.manifest.tools && id in scene.manifest.tools)) {
      return console.warn(`[vcad-viewer] this scene has no tool "${id}"`);
    }
    const token = ++this.toolToken;
    this.wanted = id;
    if (id !== null && scene.tools.get(id) !== 'ready') {
      try {
        const chunk = await this._fetchTool(scene.base, scene.manifest.tools[id]);
        if (this.dead || this.scene !== scene) return;
        this._writeTool(scene.manifest.tools[id], chunk, id);
        scene.tools.set(id, 'ready');
      } catch (e) {
        if (!this.dead) this._warn(e instanceof Error ? e : new Error(String(e)));
        return;
      }
      if (token !== this.toolToken) return; // a later setTool won
    }
    this.tool = id;
    this._fitKick();
    this._showTool();
    this._applySlides();
    this._fitSoft();
    this._applyStudio();
    this._reach();
    this._invalidate();
  }

  // How far out along the tool the grab point sits: most of the way to the shown tool's tip.
  _reach(A = this._main()) {
    const k = A.kin;
    if (!k?.mount) return;
    const moving = new Set((A.manifest.slides ?? []).flatMap((sl) => sl.moves.map((m) => m.instance)));
    const inst = A.manifest.instances.find((n) => n.tool !== undefined && n.tool === (A.tool ?? null) && !moving.has(n.name.split('#')[0]));
    if (!inst) return void (k.reach = 40);
    // Bounds are in the rest frame; the tool runs out along the mount's -Z (rest +x for these arms).
    const R = k.mount.rotation;
    const dir = [-R[0][2], -R[1][2], -R[2][2]];
    const o = k.mount.origin;
    const far = Math.max(...[0, 1].flatMap((i) => [0, 1].flatMap((j) => [0, 1].map((l) => {
      const p = [inst.bounds[i][0], inst.bounds[j][1], inst.bounds[l][2]];
      return dot(sub(p, o), dir);
    }))));
    k.reach = Math.max(30, far * 0.8);
  }

  _setAngles(q) {
    q.forEach((v, k) => {
      if (v !== this.kin.q[k]) this.kin.q[k] = this.renderer.setAngle(k, v);
    });
    if (this.explodeT) this._applyExplode();
    if (this.carry) {
      this._applyProps();
      this._fitSoft();
    }
    this._fitKick();
  }

  async loadScene(url) {
    if (this.dead) return false;
    try {
      return await this.load(url);
    } catch (e) {
      if (!this.dead) this._warn(e instanceof Error ? e : new Error(String(e)));
      return false;
    }
  }

  setView(azimuthDeg, elevationDeg) {
    if (this.dead || !this.view) return;
    if (Number.isFinite(azimuthDeg)) this.view.azimuth = azimuthDeg;
    if (Number.isFinite(elevationDeg)) this.view.elevation = elevationDeg;
    this._clampView();
    this._invalidate();
  }

  setJoint(name, degrees, opts = {}) {
    if (this.dead || !this.scene || !Number.isFinite(degrees)) return undefined;
    if (opts?.arm != null && opts.arm !== 'main') return this._setExtraJoint(opts.arm, name, degrees);
    const joint = this.scene.manifest.joints.find((j) => j.name === name || j.name.split('_')[0] === name);
    if (!joint && this._slide(name)) return this._setSlide(name, degrees);
    if (!joint) {
      console.warn(`[vcad-viewer] this scene has no joint "${name}"`);
      return undefined;
    }
    // A pose the page sets wins over the motion loop: it stops (play() starts it again).
    this.stop();
    this.moveToken++;
    const rad = this.renderer.setAngle(joint.link, degrees * DEG);
    this.kin.q[joint.link] = rad;
    if (this.explodeT) this._applyExplode();
    if (this.carry) {
      this._applyProps();
      this._fitSoft();
    }
    this._fitKick();
    this._invalidate();
    return rad / DEG;
  }

  /** Where the arm is now, motion loop included: the camera's direction and every joint in degrees, by short name. */
  getPose(opts = {}) {
    if (this.dead || !this.scene) return undefined;
    if (opts?.arm != null && opts.arm !== 'main') {
      const x = this._extra(opts.arm);
      if (!x) return undefined;
      return { view: this.view ? [this.view.azimuth, this.view.elevation] : null, joints: this._armJoints(x), place: { position: x.place.t.slice(), rotation: x.place.r.slice() } };
    }
    const joints = {};
    for (const j of this.scene.manifest.joints) joints[j.name.split('_')[0]] = (this.kin.q[j.link] ?? 0) / DEG;
    for (const sl of this._slides()) if (this._slideShown(sl)) joints[sl.name] = this.slideQ.get(sl.name) ?? sl.value;
    return { view: this.view ? [this.view.azimuth, this.view.elevation] : null, joints };
  }

  // ---- sliding joints, carried props, moving the tool

  // The scene's sliding joints (scene.json `slides`): each { name, range, value, moves: [{ instance, axis }] }, an
  // instance (by name) moving `axis` (its link's rest frame, mm per unit of the joint) times (value - the baked value).
  _slides() {
    return this.scene?.manifest.slides ?? [];
  }

  _slide(name) {
    return this._slides().find((sl) => sl.name === name) ?? null;
  }

  // A slide counts while something it moves is shown (a tool's slide while that tool is mounted).
  _slideShown(sl) {
    const m = this.scene.manifest;
    return sl.moves.some((mv) => {
      const n = m.instances.find((x) => x.name.split('#')[0] === mv.instance);
      return n && (n.tool === undefined || n.tool === (this.tool ?? null));
    });
  }

  _setSlide(name, value) {
    const sl = this._slide(name);
    const v = Math.min(sl.range[1], Math.max(sl.range[0], value));
    this.slideQ.set(name, v);
    this._applySlides();
    this._fitKick();
    this._invalidate();
    return v;
  }

  // Instance `i`'s own-frame offset from the sliding joints, or null (of extra arm `x` when given).
  _slideOffset(i, x = null) {
    const name = (x ?? this.scene).manifest.instances[i].name.split('#')[0];
    let t = null;
    for (const sl of x ? (x.manifest.slides ?? []) : this._slides()) {
      const d = ((x ?? this).slideQ.get(sl.name) ?? sl.value) - sl.value;
      if (!d) continue;
      for (const mv of sl.moves) if (mv.instance === name) t = add(t ?? [0, 0, 0], scale(mv.axis, d));
    }
    return t ? { r: IDENT.r, t } : null;
  }

  _applySlides() {
    if (!this.renderer || !this.scene || !this._slides().length) return;
    const names = new Set(this._slides().flatMap((sl) => sl.moves.map((mv) => mv.instance)));
    this.scene.manifest.instances.forEach((n, i) => {
      if (!names.has(n.name.split('#')[0]) || this.swapping?.touched.has(i)) return;
      const off = this._slideOffset(i);
      if (off) this._offsets.set(i, off);
      else this._offsets.delete(i);
      this.renderer.setInstanceOffset(i, off ? rows12(off) : []);
    });
  }

  // The shown tool's centre point in the tool link's rest frame: the scene's `tools[id].tcp`, else the grab point.
  _gripRest(A = this._main()) {
    const tcp = A.tool != null && A.manifest.tools?.[A.tool]?.tcp;
    if (tcp) return tcp;
    const M = A.kin.mount;
    const R = M.rotation;
    return add(M.origin, scale([-R[0][2], -R[1][2], -R[2][2]], A.kin.reach));
  }

  // World grip point and tool axis (out of the flange) for angles `q`, and the link's transform (arm `A`, placed).
  _toolFrame(q, A = this._main()) {
    q ??= A.kin.q;
    const T = after(A.place, A.kin.fk(q)[A.kin.mount.link]);
    const R = A.kin.mount.rotation;
    const out = [-R[0][2], -R[1][2], -R[2][2]];
    return { p: apply(T, this._gripRest(A)), a: norm(mulVec(T.r, out)), T };
  }

  // The primary arm as the arm-generic code sees it (an extra part has the same fields).
  _main() {
    return { id: null, primary: true, manifest: this.scene.manifest, kin: this.kin, tool: this.tool, place: IDENT, slideQ: this.slideQ };
  }

  // `opts.arm` -> the arm it names (null / 'main': the primary), or null with a warning.
  _armOf(opts) {
    const id = opts?.arm;
    if (id == null || id === 'main') return this._main();
    const x = this._extra(id);
    if (x && !x.kin.mount) return void console.warn(`[vcad-viewer] "${id}" has no tool mount`) ?? null;
    return x;
  }

  _extra(id) {
    const x = this.extras.get(id);
    if (!x) console.warn(`[vcad-viewer] no arm or body "${id}" (have: ${['main', ...this.extras.keys()].join(', ')})`);
    return x ?? null;
  }

  // Arm `A`'s joints in degrees and its shown sliding joints, by short name.
  _armJoints(A, q = A.kin.q) {
    const out = {};
    for (const j of A.manifest.joints) out[j.name.split('_')[0]] = q[j.link] / DEG;
    for (const sl of A.manifest.slides ?? []) {
      const shown = sl.moves.some((mv) => {
        const n = A.manifest.instances.find((x) => x.name.split('#')[0] === mv.instance);
        return n && (n.tool === undefined || n.tool === (A.tool ?? null));
      });
      if (shown) out[sl.name] = A.slideQ.get(sl.name) ?? sl.value;
    }
    return out;
  }

  // World pose of arm `A`'s link `k` (its place after its own forward kinematics).
  _linkWorld(A, k, q = A.kin.q) {
    return after(A.place, A.kin.fk(q)[k]);
  }

  _setExtraJoint(id, name, degrees) {
    const x = this._extra(id);
    if (!x) return undefined;
    const joint = x.manifest.joints.find((j) => j.name === name || j.name.split('_')[0] === name);
    const sl = !joint && (x.manifest.slides ?? []).find((s) => s.name === name);
    if (!joint && !sl) return void console.warn(`[vcad-viewer] "${id}" has no joint "${name}"`);
    x.moveToken++;
    let out;
    if (sl) {
      out = Math.min(sl.range[1], Math.max(sl.range[0], degrees));
      x.slideQ.set(name, out);
    } else {
      x.kin.q[joint.link] = this.renderer.setAngle(x.at.linkBase + joint.link, degrees * DEG);
      out = x.kin.q[joint.link] / DEG;
    }
    this._extraMoved(x);
    return out;
  }

  _setExtraAngles(x, q) {
    q.forEach((v, k) => {
      if (v !== x.kin.q[k]) x.kin.q[k] = this.renderer.setAngle(x.at.linkBase + k, v);
    });
    this._extraMoved(x);
  }

  _extraMoved(x) {
    this._poseExtra(x);
    if (this.carry?.arm === x.id) {
      this._applyProps();
      this._fitSoft();
    }
    this._fitKick();
    this._invalidate();
  }

  /**
   * Where the tool is now, world mm: `position` the tool centre point (the scene's `tools[id].tcp`, between the
   * gryp's pads; the grab point for a tool without one), `axis` the tool's axis out of the flange, and `slides`:
   * for each sliding joint of the shown tool, the world direction its first moving part goes as the value rises.
   */
  toolPose(opts = {}) {
    if (this.dead || !this.scene || !this.kin?.mount) return null;
    const A = this._armOf(opts);
    if (!A) return null;
    const f = this._toolFrame(null, A);
    const slides = {};
    const joints = this._armJoints(A);
    for (const sl of A.manifest.slides ?? []) {
      if (!(sl.name in joints)) continue;
      const n = A.manifest.instances.find((x) => x.name.split('#')[0] === sl.moves[0].instance);
      const L = n.link == null ? A.place : this._linkWorld(A, n.link);
      slides[sl.name] = norm(mulVec(L.r, sl.moves[0].axis));
    }
    return { position: f.p, axis: f.a, slides };
  }

  // Angles that put the grip point at `target` with the tool's axis along `axis`, from `q0`: the drag's damped
  // least squares, iterated to convergence.
  _solve(target, axis, q0, rounds = 120, A = this._main()) {
    // In the arm's own frame (its place taken off), where its kinematics live.
    const inv = invert(A.place);
    target = apply(inv, target);
    axis = mulVec(inv.r, axis);
    A = { ...A, place: IDENT };
    const k = A.kin;
    const reach = k.reach;
    const M = k.mount;
    const R = M.rotation;
    const out = [-R[0][2], -R[1][2], -R[2][2]];
    // kin.tool() measures `reach` along the axis from the mount: point it at the grip (its offset off the axis is
    // carried by the target instead, exactly, since the axis is held).
    const g = this._gripRest(A);
    const along = dot(sub(g, M.origin), out);
    const side = sub(sub(g, M.origin), scale(out, along));
    const saved = k.q;
    k.reach = along;
    k.q = q0.slice();
    let q = k.q;
    try {
      for (let i = 0; i < rounds; i++) {
        const T = k.fk(q)[M.link];
        const t = sub(target, mulVec(T.r, side));
        // A light pull toward the baked pose picks the arm's branch; then none, so it lands exactly (five joints
        // for five constraints: the pull would only bias the answer).
        const postureWeight = rounds > 40 && i < rounds * 0.6 ? 2 : 0;
        q = k.ik(t, { axis, maxStep: 0.25, iterations: 6, postureWeight, stayWeight: 0, tol: 0 });
        k.q = q;
        const f = this._toolFrame(q, A);
        if (Math.hypot(...sub(target, f.p)) < 0.05 && Math.acos(Math.min(1, dot(f.a, axis))) < 0.02 * DEG) break;
      }
    } finally {
      k.q = saved;
      k.reach = reach;
    }
    const f = this._toolFrame(q, A);
    return { q, error: Math.hypot(...sub(target, f.p)), tilt: Math.acos(Math.min(1, dot(f.a, norm(axis)))) / DEG };
  }

  _jointsOf(q) {
    const out = {};
    for (const j of this.scene.manifest.joints) out[j.name.split('_')[0]] = q[j.link] / DEG;
    return out;
  }

  /**
   * Joint angles (degrees, by short name) that put the grip point (see toolPose) at `position` (world mm) with the
   * tool's axis along `opts.axis` (default straight down), solved from the pose now (or `opts.from`, a getPose()
   * joints object). Not applied. `error` (mm) and `tilt` (degrees off the axis) say how close it got: an
   * unreachable point comes back as the nearest the arm gets, so check them.
   */
  solveTool(position, opts = {}) {
    if (this.dead || !this.scene || !this.kin?.mount) return null;
    const A = this._armOf(opts);
    if (!A) return null;
    const q0 = A.kin.q.slice();
    if (opts.from) {
      for (const j of A.manifest.joints) {
        const v = opts.from[j.name.split('_')[0]] ?? opts.from[j.name];
        if (Number.isFinite(v)) q0[j.link] = A.kin.clamp(j.link, v * DEG);
      }
    }
    const r = this._solve(position, norm(opts.axis ?? [0, 0, -1]), q0, 400, A);
    const joints = {};
    for (const j of A.manifest.joints) joints[j.name.split('_')[0]] = r.q[j.link] / DEG;
    return { joints, error: r.error, tilt: r.tilt };
  }

  /**
   * Move the grip point in a straight line to `position` (world mm), easing over `opts.ms` (default 1200), the
   * tool's axis held along `opts.axis` (default straight down) the whole way: a carried prop stays level. Stops
   * the motion loop. Resolves true when there, false when a later moveTool, setJoint or loadScene took over or the
   * arm could not follow (the move stops where the arm could get to).
   */
  moveTool(position, opts = {}) {
    if (this.dead || !this.scene || !this.kin?.mount) return Promise.resolve(false);
    const A = this._armOf(opts);
    if (!A) return Promise.resolve(false);
    const x = A.primary ? null : this.extras.get(A.id);
    if (!x) this.stop();
    const owner = x ?? this;
    const token = ++owner.moveToken;
    const axis = norm(opts.axis ?? [0, 0, -1]);
    const from = this._toolFrame(null, A).p;
    const ms = this._reducedMotion() ? 0 : (opts.ms ?? 1200);
    const t0 = performance.now();
    return new Promise((resolve) => {
      const tick = () => {
        if (token !== owner.moveToken || this.dead || (x && this.extras.get(x.id) !== x)) return resolve(false);
        const p = ms > 0 ? Math.min(1, (performance.now() - t0) / ms) : 1;
        const target = add(from, scale(sub(position, from), ease(p)));
        const r = this._solve(target, axis, (x ?? A).kin.q, p >= 1 ? 120 : 12, x ?? this._main());
        if (x) this._setExtraAngles(x, r.q);
        else this._setAngles(r.q);
        this._invalidate();
        if (r.error > 2 || r.tilt > 1) {
          owner.moveToken++;
          return resolve(false);
        }
        if (p >= 1) resolve(true);
        else requestAnimationFrame(tick);
      };
      tick();
    });
  }

  // A prop's world pose now ({ r, t }) and whether it shows: carried, placed by the page, or the scale reference.
  _propPose(id) {
    if (this.carry?.id === id) return { pose: after(this._carrierLink(), this.carry.rel), shown: true };
    if (this.propAt.has(id)) return { pose: this.propAt.get(id), shown: true };
    const shown = this.scaleRef?.id === id;
    const [x, y] = (shown && this.scaleRef.opts.at) || SCALE_REF_AT;
    // Turned so the handle points away from the base.
    const a = Math.atan2(y, x);
    const [c, s] = [Math.cos(a), Math.sin(a)];
    return { pose: { r: [c, -s, 0, s, c, 0, 0, 0, 1], t: [x, y, 0] }, shown };
  }

  /**
   * Stand prop `id` (one of the scene's props; 'mug' is built in) on the floor at `at` [x, y] mm, turned
   * `yaw` degrees about its vertical axis (0: a mug's handle along +x), or `null` to take it away (a scale
   * reference set with setScaleRef shows again where it stood). It fades in and out. Raster tier only. A carried
   * prop is let go first.
   */
  placeProp(id, place) {
    if (this.dead || !this.scene) return;
    if (!this.propDefs.has(id)) return console.warn(`[vcad-viewer] no prop "${id}" (have: ${[...this.propDefs.keys()].join(', ')})`);
    if (this.carry?.id === id) this.carry = null;
    if (place == null) this.propAt.delete(id);
    else {
      const [x, y] = place.at ?? [0, 0];
      const a = (place.yaw ?? 0) * DEG;
      const [c, s] = [Math.cos(a), Math.sin(a)];
      this.propAt.set(id, { r: [c, -s, 0, s, c, 0, 0, 0, 1], t: [x, y, place.z ?? 0] });
    }
    this._fitSoft();
    this._applyProps();
    this._fitKick();
    this._invalidate();
  }

  /**
   * Prop `id`'s pose now: `position` (world mm, its foot's centre), `rotation` (3x3 row-major, 9 numbers),
   * `carried`, `shown`. Null for an unknown prop.
   */
  propPose(id) {
    if (this.dead || !this.scene || !this.propDefs.has(id)) return null;
    const { pose, shown } = this._propPose(id);
    return { position: pose.t.slice(), rotation: pose.r.slice(), carried: this.carry?.id === id, shown };
  }

  /**
   * Fix prop `id` to the tool where it is now (call it once the jaws have closed on it): it rides with the tool
   * from here, exactly as it sat, with no jump. The prop must be shown. Returns true when it is carried.
   */
  grabProp(id, opts = {}) {
    if (this.dead || !this.scene || !this.kin?.mount) return false;
    const A = this._armOf(opts);
    if (!A) return false;
    if (!this.propDefs.has(id)) return void console.warn(`[vcad-viewer] no prop "${id}"`) ?? false;
    const { pose, shown } = this._propPose(id);
    if (!shown) return void console.warn(`[vcad-viewer] grabProp: "${id}" is not shown (placeProp or setScaleRef it first)`) ?? false;
    if (this.carry && this.carry.id !== id) this._dropCarry();
    this.carry = { id, arm: A.id, rel: after(invert(this._linkWorld(A, A.kin.mount.link)), pose) };
    this._fitSoft();
    return true;
  }

  /**
   * Let go of the carried prop where it is: it stays exactly as posed, so set it down first. If its foot is above
   * the floor it eases down onto it (keeping its turn; a tilt eases level). Returns the prop's id, or null.
   */
  releaseProp() {
    if (this.dead || !this.scene || !this.carry) return null;
    return this._dropCarry();
  }

  _dropCarry() {
    const id = this.carry.id;
    const pose = after(this._carrierLink(), this.carry.rel);
    this.carry = null;
    this.propAt.set(id, pose);
    const up = pose.r[8];
    if (pose.t[2] > 0.5 || up < 0.9999) this._settleProp(id, pose);
    this._applyProps();
    this._invalidate();
    return id;
  }

  // The world pose of the tool link carrying the carried prop (the primary's, or the extra arm's that grabbed it).
  _carrierLink() {
    const x = this.carry?.arm != null ? this.extras.get(this.carry.arm) : null;
    const A = x ?? this._main();
    return this._linkWorld(A, A.kin.mount.link);
  }

  // Ease a let-go prop down onto the floor, level, keeping where it points.
  _settleProp(id, from) {
    const yaw = Math.atan2(from.r[3], from.r[0]);
    const [c, s] = [Math.cos(yaw), Math.sin(yaw)];
    const to = { r: [c, -s, 0, s, c, 0, 0, 0, 1], t: [from.t[0], from.t[1], 0] };
    const ms = this._reducedMotion() ? 0 : Math.max(PROP_SETTLE_MS, (PROP_SETTLE_MS * from.t[2]) / 10);
    const t0 = performance.now();
    const tick = () => {
      if (this.dead || this.propAt.get(id) === undefined || this.carry?.id === id) return;
      const p = ms > 0 ? Math.min(1, (performance.now() - t0) / ms) : 1;
      const e = p * p; // falling: it speeds up
      const r = from.r.map((v, i) => v + (to.r[i] - v) * e);
      // Re-orthonormalise the blended rotation (its columns).
      const x = norm([r[0], r[3], r[6]]);
      const z0 = [r[2], r[5], r[8]];
      const y = norm(cross(z0, x));
      const z = cross(x, y);
      this.propAt.set(id, { r: [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]], t: from.t.map((v, i) => v + (to.t[i] - v) * e) });
      this._applyProps();
      this._fitKick();
      this._invalidate();
      if (p < 1) requestAnimationFrame(tick);
    };
    tick();
  }

  // ---- more than one arm: extra parts in the same scene

  /**
   * Add a second (third, ...) arm: another baked scene (the same as the primary, or another) packed into this
   * picture as its own instance, posable on its own. `opts`: `at` [x, y, z] mm and `yaw` degrees for its base (or
   * `frame: { position, rotation }`, or `mount` + `body`: a named mount of a body, see addBody), `tool`, `colorway`
   * (default: follow the primary's), `joints` (degrees by short name, from its baked pose). Replaces an arm of the
   * same id. Resolves true once it is drawn; false (and a non-fatal error) if it could not be loaded.
   */
  addArm(id, url, opts = {}) {
    return this._addPart(id, url, opts, 'arm');
  }

  /** A static body (a baked scene with no joints, say Rose) to stand in the picture and to mount arms on. As addArm. */
  addBody(id, url, opts = {}) {
    return this._addPart(id, url, opts, 'body');
  }

  async _addPart(id, url, opts, kind) {
    if (this.dead || !this.scene) return false;
    if (id == null || id === 'main') return void console.warn('[vcad-viewer] an extra part needs an id other than "main"') ?? false;
    const scene = this.scene;
    const key = new URL(url, document.baseURI).href;
    try {
      if (!this._baked.has(key)) {
        const p = (async () => {
          const { base, manifest } = await fetchScene(url);
          const [nodes, tris] = await Promise.all([fetchChunk(base, manifest.slabs.nodes), fetchChunk(base, manifest.slabs.triangles)]);
          return { base, manifest, nodes, tris };
        })();
        this._baked.set(key, p);
        p.catch(() => this._baked.get(key) === p && this._baked.delete(key));
      }
      const b = await this._baked.get(key);
      const manifest = structuredClone(b.manifest);
      const tool = kind === 'arm' ? this._toolFor(manifest, opts.tool ?? null) : null;
      if (opts.tool && !tool) console.warn(`[vcad-viewer] "${url}" has no tool "${opts.tool}"`);
      const chunk = tool ? await this._fetchTool(b.base, manifest.tools[tool]) : null;
      if (this.dead || this.scene !== scene) return false;
      const x = {
        id,
        kind,
        primary: false,
        url: key,
        base: b.base,
        manifest,
        nodes: b.nodes,
        tris: b.tris,
        chunks: new Map(),
        kin: new Kinematics(manifest),
        place: IDENT,
        tool,
        colorway: opts.colorway ?? null,
        slideQ: new Map(),
        moveToken: 0,
        toolToken: 0,
        hidden: new Set(opts.hide ?? []), // instance names not drawn (say the base, inside a body it is mounted on)
      };
      if (chunk) x.chunks.set(tool, chunk);
      for (const j of manifest.joints) x.kin.q[j.link] = x.kin.clamp(j.link, (j.value ?? 0) * DEG);
      this._jointsInto(x, opts.joints, x.kin.q);
      x.place = this._placeOf(opts, id) ?? IDENT;
      this._reach(x);
      if (this.carry?.arm === id) this._dropCarry();
      this.extras.delete(id);
      this.extras.set(id, x);
      this._rebuild();
      return true;
    } catch (e) {
      if (!this.dead) this._warn(new Error(`${kind} "${id}": ${e.message ?? e}`));
      return false;
    }
  }

  /** Take an extra arm or body away. */
  removeArm(id) {
    if (this.dead || !this.scene || !this.extras.has(id)) return false;
    if (this.carry?.arm === id) this._dropCarry();
    this.extras.get(id).moveToken++;
    this.extras.delete(id);
    this._rebuild();
    return true;
  }

  /** The extra parts: `[{ id, kind: 'arm' | 'body', url, tool, mounts }]`. */
  getArms() {
    return [...this.extras.values()].map((x) => ({ id: x.id, kind: x.kind, url: x.url, tool: x.tool, mounts: Object.keys(x.manifest.mounts ?? {}) }));
  }

  /**
   * Where body `id`'s mount `name` is in the world now: `{ position, rotation, pose }` (rotation 3x3 row-major as 9
   * numbers: the arm base frame's axes in the world; `pose` the joints the scene suggests for an arm mounted there).
   */
  bodyMount(id, name) {
    if (this.dead || !this.scene) return null;
    const x = id == null || id === 'main' ? { id: 'main', manifest: this.scene.manifest, place: IDENT } : this._extra(id);
    const m = x?.manifest.mounts?.[name];
    if (!m) return void (x && console.warn(`[vcad-viewer] "${id}" has no mount "${name}" (have: ${Object.keys(x.manifest.mounts ?? {}).join(', ')})`)) ?? null;
    const f = after(x.place, rigid(m.rotation, m.origin));
    return { position: f.t, rotation: f.r, pose: m.pose ?? null };
  }

  // Degrees by short name (or a sliding joint's own unit) into angles `q` of arm x (and its slides).
  _jointsInto(x, joints, q) {
    for (const [name, v] of Object.entries(joints ?? {})) {
      if (!Number.isFinite(v)) continue;
      const j = x.manifest.joints.find((jj) => jj.name === name || jj.name.split('_')[0] === name);
      if (j) q[j.link] = x.kin.clamp(j.link, v * DEG);
      else {
        const sl = (x.manifest.slides ?? []).find((s) => s.name === name);
        if (sl) x.slideQ.set(name, Math.min(sl.range[1], Math.max(sl.range[0], v)));
      }
    }
  }

  // A base frame from { at, yaw } | { frame: { position, rotation } } | { mount, body }: a rigid motion, or null.
  _placeOf(place, self) {
    if (!place) return null;
    if (place.mount != null) {
      const body = place.body ?? this._bodyWith(place.mount, self);
      const f = body != null && this.bodyMount(body, place.mount);
      return f ? { r: f.rotation, t: f.position } : null;
    }
    if (place.frame) return rigid(place.frame.rotation, place.frame.position);
    const [x, y, z] = place.at ?? [0, 0, 0];
    const a = (place.yaw ?? 0) * DEG;
    const [c, s] = [Math.cos(a), Math.sin(a)];
    return { r: [c, -s, 0, s, c, 0, 0, 0, 1], t: [x ?? 0, y ?? 0, z ?? 0] };
  }

  /**
   * Move extra arm (or body) `id`'s base to `place` ({ at, yaw } | { frame } | { mount, body }, as addArm), easing
   * over `opts.ms` (0: at once): the base frame turns along the shortest rotation and travels a straight line,
   * lifted by `opts.lift` mm at the middle (an arc, so it swings over things), while the joints ease to
   * `opts.joints` (degrees by short name; for a mount the scene's suggested `pose` when omitted). Resolves true when
   * there, false when a later placeArm / moveTool / setJoint on that arm took over.
   */
  placeArm(id, place, opts = {}) {
    const x = this._extra(id);
    if (!x || this.dead) return Promise.resolve(false);
    const to = this._placeOf(place, id);
    if (!to) return void console.warn('[vcad-viewer] placeArm: no such place') ?? Promise.resolve(false);
    const token = ++x.moveToken;
    const q0 = x.kin.q.slice();
    const q1 = q0.slice();
    const s0 = new Map(x.slideQ);
    const joints = opts.joints ?? (place.mount != null ? this.bodyMount(place.body ?? this._bodyWith(place.mount, id), place.mount)?.pose : null);
    this._jointsInto(x, joints, q1);
    const s1 = new Map(x.slideQ);
    x.slideQ = new Map(s0);
    const from = x.place;
    const [qa, qb] = [quatOf(from.r), quatOf(to.r)];
    const lift = opts.lift ?? 0;
    const ms = this._reducedMotion() || (typeof document !== 'undefined' && document.hidden) ? 0 : (opts.ms ?? 0);
    const t0 = performance.now();
    this._fitSoft(ms + 300);
    // Whole while it travels; `opts.hide` (instance names) is hidden once it is there.
    if (x.hidden.size) (x.hidden = new Set()), this._showExtra(x);
    return new Promise((resolve) => {
      const tick = () => {
        if (token !== x.moveToken || this.dead || this.extras.get(id) !== x) return resolve(false);
        const p = ms > 0 ? Math.min(1, (performance.now() - t0) / ms) : 1;
        const e = ease(p);
        const t = add(add(from.t, scale(sub(to.t, from.t), e)), [0, 0, lift * Math.sin(Math.PI * e)]);
        x.place = p >= 1 ? to : { r: rotOfQuat(slerp(qa, qb, e)), t };
        for (const [k, v] of s1) x.slideQ.set(k, (s0.get(k) ?? v) + (v - (s0.get(k) ?? v)) * e);
        this._setExtraAngles(x, q0.map((v, i) => v + (q1[i] - v) * e));
        if (p < 1) return void requestAnimationFrame(tick);
        if (opts.hide?.length) (x.hidden = new Set(opts.hide)), this._showExtra(x);
        this._applyStudio();
        this._applyStage();
        resolve(true);
      };
      tick();
    });
  }

  // The body that has mount `mount`: an extra body, else the primary scene when it has one.
  _bodyWith(mount, self) {
    const b = [...this.extras.values()].find((x) => x.kind === 'body' && x.id !== self && mount in (x.manifest.mounts ?? {}));
    return b?.id ?? (mount in (this.scene.manifest.mounts ?? {}) ? 'main' : undefined);
  }

  async _setExtraTool(armId, id) {
    const x = this._extra(armId);
    if (!x) return;
    id = id ?? null;
    if (id !== null && !(x.manifest.tools && id in x.manifest.tools)) return console.warn(`[vcad-viewer] "${armId}" has no tool "${id}"`);
    const token = ++x.toolToken;
    if (id !== null && !x.chunks.has(id)) {
      try {
        const chunk = await this._fetchTool(x.base, x.manifest.tools[id]);
        if (this.dead || this.extras.get(armId) !== x) return;
        this._writeTool(x.manifest.tools[id], chunk, id, x);
      } catch (e) {
        if (!this.dead) this._warn(e instanceof Error ? e : new Error(String(e)));
        return;
      }
      if (token !== x.toolToken) return;
    }
    x.tool = id;
    this._reach(x);
    this._showExtra(x);
    this._poseExtra(x);
    this._fitSoft();
    this._invalidate();
  }

  // Corners of every shown instance of the extra parts, posed in the world now (the 'product' fit holds them).
  _extraPoints() {
    const pts = [];
    for (const x of this.extras.values()) {
      const T = x.kin.fk();
      x.manifest.instances.forEach((n, i) => {
        if (isSet(n) || x.hidden.has(n.name.split('#')[0]) || (n.tool !== undefined && n.tool !== (x.tool ?? null))) return;
        const M = this._extraInstancePose(x, n, i, T);
        for (let c = 0; c < 8; c++) pts.push(apply(M, [n.bounds[c & 1][0], n.bounds[(c >> 1) & 1][1], n.bounds[(c >> 2) & 1][2]]));
      });
    }
    return pts;
  }

  // ---- stage extras

  // The arm's rest bounds: every instance but the set dressing and the tools.
  _armBounds(manifest = this.scene.manifest) {
    const lo = [Infinity, Infinity, Infinity];
    const hi = [-Infinity, -Infinity, -Infinity];
    for (const n of manifest.instances) {
      if (isSet(n) || n.tool !== undefined) continue;
      for (let k = 0; k < 3; k++) (lo[k] = Math.min(lo[k], n.bounds[0][k])), (hi[k] = Math.max(hi[k], n.bounds[1][k]));
    }
    return [lo, hi];
  }

  _armDiag() {
    const [lo, hi] = this._armBounds();
    return Math.hypot(hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]) || 600;
  }

  _reducedMotion() {
    return typeof matchMedia !== 'undefined' && matchMedia('(prefers-reduced-motion: reduce)').matches;
  }

  // Ease `name` from `from` to `to` over `ms`, calling set(v) each frame (a newer fade of the same name wins).
  _fade(name, from, to, ms, set) {
    const f = { t0: performance.now(), from, to, ms };
    this._fades.set(name, f);
    const instant = !(ms > 0) || this._reducedMotion() || (typeof document !== 'undefined' && document.hidden);
    const tick = () => {
      if (this.dead || this._fades.get(name) !== f) return;
      const p = instant ? 1 : Math.min(1, (performance.now() - f.t0) / ms);
      set(from + (to - from) * ease(p));
      this._applyStage();
      this._fitKick();
      this._invalidate();
      if (p < 1) requestAnimationFrame(tick);
      else this._fades.delete(name);
    };
    tick();
  }

  /**
   * A faint desk top under the arm, in the studio look only (raster tier): it catches the arm's shadow and fades
   * out toward its edges, so the page stays full bleed. `opts`: `color` (hex or [r, g, b] display-encoded; the
   * theme's own by default), `strength` (0..1, default 1), `feather` (mm), `ms` (fade, default 450).
   */
  setBench(on = true, opts = {}) {
    if (this.dead || !this.scene) return;
    on = !!on;
    if (on && !this.studio) console.warn('[vcad-viewer] setBench: the bench shows in the studio look only');
    const b = (this.bench ??= { k: 0, opts: {} });
    b.on = on;
    if (on) b.opts = opts ?? {};
    this._fade('bench', b.k, on ? 1 : 0, opts?.ms ?? STAGE_FADE_MS, (k) => (b.k = k));
  }

  /**
   * One everyday object beside the base for scale (raster tier): a prop's id (`'mug'`, a plain mug, Ø82 x 95 mm,
   * is built in), or `null`. It fades in and out.
   * `opts.at`: [x, y] mm on the floor from the base's axis (beside its foot by default).
   */
  setScaleRef(id, opts = {}) {
    if (this.dead || !this.scene) return;
    if (id != null && !this.propDefs.has(id)) return console.warn(`[vcad-viewer] no prop "${id}" (have: ${[...this.propDefs.keys()].join(', ')})`);
    this.scaleRef = id == null ? null : { id, opts: opts ?? {} };
    this._fitSoft();
    this._applyStage();
    this._fitKick();
    this._invalidate();
  }

  /**
   * A see-through shell about J2's axis showing how far the arm reaches (raster tier): `radiusMm` (a design
   * figure the page passes; `'auto'` reads the scene's `reach` if it has one), or `null` to fade it out.
   * `opts`: `color`, `opacity` (at the rim), `soft` (mm it fades in over above the floor, default 60),
   * `center` (a joint name, default 'J2', or [x, y, z] mm), `fit` (true: the 'product' fit keeps the whole shell in
   * frame; default false), `ms` (fade, default 450).
   */
  setReach(radiusMm, opts = {}) {
    if (this.dead || !this.scene) return;
    if (radiusMm === 'auto') {
      const r = this.scene.manifest.reach;
      radiusMm = typeof r === 'number' ? r : r?.mm;
      if (!(radiusMm > 0)) return console.warn('[vcad-viewer] setReach("auto"): this scene has no reach figure; pass the radius');
    }
    const on = Number.isFinite(radiusMm) && radiusMm > 0;
    const r = (this.reachState ??= { k: 0, radius: 0, opts: {} });
    r.on = on;
    if (on) (r.radius = radiusMm), (r.opts = opts ?? {});
    this._fade('reach', r.k, on ? 1 : 0, opts?.ms ?? STAGE_FADE_MS, (k) => (r.k = k));
  }

  _reachCentre() {
    const c = this.reachState?.opts?.center ?? 'J2';
    if (Array.isArray(c)) return c;
    const j = this.scene.manifest.joints.find((x) => x.name === c || x.name.split('_')[0] === c);
    if (!j) return [0, 0, 0];
    return apply(this.kin.fk()[j.link], this.kin.links[j.link].origin);
  }

  // Bench, reach shell and scale reference, from the state above to the wasm.
  _applyStage() {
    const R = this.renderer;
    if (!R || !this.scene || !this.kin) return;
    const theme = this.studio ?? 'dark';
    const b = this.bench;
    if (b && b.k > 0 && this.studio) {
      // The scene's desk where it has one (the stills' desk), else room round the arm.
      const desk = this.scene.manifest.instances.find(isSet);
      const [alo, ahi] = this._armBounds();
      for (const x of this.extras.values()) {
        if (x.kind !== 'arm') continue;
        const [xl, xh] = this._armBounds(x.manifest);
        for (let c = 0; c < 8; c++) {
          const p = apply(x.place, [c & 1 ? xh[0] : xl[0], c & 2 ? xh[1] : xl[1], c & 4 ? xh[2] : xl[2]]);
          for (let k = 0; k < 3; k++) (alo[k] = Math.min(alo[k], p[k])), (ahi[k] = Math.max(ahi[k], p[k]));
        }
      }
      const [lo, hi] = desk ? desk.bounds : [[alo[0] - 200, alo[1] - 300], [ahi[0] + 200, ahi[1] + 300]];
      const feather = b.opts.feather ?? 0.35 * Math.min(hi[0] - lo[0], hi[1] - lo[1]);
      const color = hexRgb(b.opts.color) ?? BENCH_COLOR[theme];
      const strength = Math.max(0, Math.min(1, b.opts.strength ?? 1)) * b.k;
      // Grown by half the feather, so the part at full strength is about the desk's own size.
      const hx = (hi[0] - lo[0]) / 2 + feather / 2;
      const hy = (hi[1] - lo[1]) / 2 + feather / 2;
      R.setBench((lo[0] + hi[0]) / 2, (lo[1] + hi[1]) / 2, hx, hy, feather, feather, color[0], color[1], color[2], strength);
    } else R.setBench(0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    const r = this.reachState;
    if (r && r.k > 0 && r.radius > 0) {
      const c = this._reachCentre();
      const style = REACH_STYLE[theme];
      const color = hexRgb(r.opts.color) ?? style.color;
      const opacity = (r.opts.opacity ?? style.opacity) * r.k;
      R.setReach(c[0], c[1], c[2], r.radius, color[0], color[1], color[2], opacity, r.opts.soft ?? 60);
    } else R.setReach(0, 0, 0, 0, 0, 0, 0, 0, 0);
    this._applyProps();
  }

  // Every prop's pose to the wasm: carried, placed or the scale reference, fading in when it comes and out
  // (where it last stood) when it goes.
  _applyProps() {
    const R = this.renderer;
    if (!R || !this.scene || !this.kin) return;
    (this.props ?? []).forEach((id, k) => {
      const { pose, shown } = this._propPose(id);
      const was = this.propK.get(id) ?? 0;
      const fading = this._fades.has('prop:' + id);
      if (shown) this.propLast.set(id, pose);
      if (shown !== (this._propWant?.get(id) ?? false)) {
        (this._propWant ??= new Map()).set(id, shown);
        this._fade('prop:' + id, was, shown ? 1 : 0, PROP_FADE_MS, (v) => this.propK.set(id, v));
        return; // the fade's first tick has drawn it
      }
      const kk = this.propK.get(id) ?? 0;
      const at = shown ? pose : (this.propLast.get(id) ?? pose);
      R.setPropPose(k, new Float32Array(rows12(at)), kk > 0 || (shown && fading));
      // Out of the way of the exploded view: gone by a third of the way open.
      R.setPropOpacity?.(k, this._propOpacity() * kk);
    });
  }

  // The props' meshes for a scene: its `props` (GLBs beside it, or built in), the mug when it names none, and any
  // added with loadProp. -> Map(id -> { groups, materials, bounds }); one that fails to load is warned and left out.
  async _fetchProps(base, manifest) {
    const want = new Map(Object.entries(manifest.props ?? { mug: { builtin: 'mug' } }));
    for (const [id, url] of this.extraProps) want.set(id, { url, absolute: true });
    const out = new Map();
    await Promise.all([...want].map(async ([id, spec]) => {
      // A bare string: a built-in prop's name, else a URL beside the scene.
      if (typeof spec === 'string') spec = spec in BUILTIN_PROPS ? { builtin: spec } : { url: spec };
      try {
        if (spec.builtin) {
          const b = BUILTIN_PROPS[spec.builtin];
          if (!b) throw new Error(`no built-in prop "${spec.builtin}"`);
          const groups = [{ tris: mugTriangles(b), material: 0 }];
          out.set(id, { groups, materials: [b.material], bounds: propBounds(groups) });
          return;
        }
        const url = spec.absolute ? new URL(spec.url, location.href) : new URL(spec.url, base);
        const res = await fetch(url);
        if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
        const glb = readGlb(await res.arrayBuffer());
        out.set(id, { ...glb, bounds: propBounds(glb.groups) });
      } catch (e) {
        this._warn(new Error(`prop "${id}": ${e.message ?? e}`));
      }
    }));
    // In the order the scene lists them, so a prop keeps its slot.
    return new Map([...want.keys()].filter((id) => out.has(id)).map((id) => [id, out.get(id)]));
  }

  // The props' triangles, after the scene's (the raster tier drops props when a scene loads). The raster tier keeps
  // fixed room for them (PROP_ROOM): props are taken in order while they fit, and one that would not fit is left
  // out with a warning (and dropped from loadProp's list), so one oversized GLB never takes the others with it.
  _loadProps(defs) {
    const fit = new Map();
    let tris = 0;
    let nmat = 0;
    for (const [id, d] of defs) {
      const t = d.groups.reduce((a, g) => a + g.tris.length, 0);
      if (tris + t > PROP_ROOM.triangles || nmat + d.materials.length > PROP_ROOM.materials) {
        this._warn(new Error(`prop "${id}": ${t} triangles in ${d.materials.length} materials do not fit the room left for props (${PROP_ROOM.triangles - tris} triangles, ${PROP_ROOM.materials - nmat} materials); left out`));
        this.extraProps.delete(id);
        continue;
      }
      tris += t;
      nmat += d.materials.length;
      fit.set(id, d);
    }
    defs = fit;
    this.propDefs = defs;
    const n = this._instanceCount();
    const ids = [...defs.keys()];
    const parts = [];
    const mats = [];
    ids.forEach((id, k) => {
      const d = defs.get(id);
      for (const g of d.groups) parts.push(propRecords(g.tris, n + k, mats.length + g.material));
      mats.push(...d.materials);
    });
    const bytes = new Uint8Array(parts.reduce((a, p) => a + p.length, 0));
    let at = 0;
    for (const p of parts) bytes.set(p, at), (at += p.length);
    const ok = ids.length > 0 && this.renderer.setProps(bytes, new Float32Array(mats.flat()), ids.length);
    if (ids.length && !ok) this._warn(new Error(`props: ${bytes.length / TRI_BYTES} triangles in ${mats.length} materials do not fit the room kept for them`));
    this.props = ok ? ids : [];
    this._propWant = null;
    this.propK = new Map();
    if (this.carry && !ok) this.carry = null;
  }

  /**
   * Add (or replace) prop `id` from a GLB at `url` (glTF's Y-up metres, its foot's centre at the origin), for this
   * scene and the ones loaded after. Resolves true once it can be placed, false (with a warning) if it would not load.
   */
  async loadProp(id, url) {
    if (this.dead || !this.scene) return false;
    this.extraProps.set(id, url);
    const scene = this.scene;
    const defs = await this._fetchProps(scene.base, scene.manifest);
    if (this.dead || this.scene !== scene) return false;
    if (!defs.has(id)) {
      this.extraProps.delete(id);
      return false;
    }
    this._loadProps(defs);
    this._applyProps();
    this._invalidate();
    return this.propDefs.has(id);
  }

  // Points the 'product' fit keeps in frame besides the arm: a shown scale reference, and the reach shell
  // when asked to.
  _propOpacity() {
    return Math.max(0, 1 - this.explodeT / MUG_FADE_T);
  }

  _stagePoints() {
    const pts = [];
    if (this._propOpacity() > 0) {
      for (const id of this.props ?? []) {
        const { pose, shown } = this._propPose(id);
        if (!shown) continue;
        const [lo, hi] = this.propDefs.get(id).bounds;
        for (let c = 0; c < 8; c++) pts.push(apply(pose, [c & 1 ? hi[0] : lo[0], c & 2 ? hi[1] : lo[1], c & 4 ? hi[2] : lo[2]]));
      }
    }
    const rs = this.reachState;
    if (rs?.on && rs.opts.fit && rs.radius > 0) {
      const c = this._reachCentre();
      const R = rs.radius;
      for (let k = 0; k < 8; k++) pts.push([c[0] + (k & 1 ? R : -R), c[1] + (k & 2 ? R : -R), k & 4 ? c[2] + R : 0]);
    }
    return pts;
  }

  /**
   * The exploded view: `t` 0..1 opens a gap at every joint along the chain, each link sliding away from its
   * parent along the line between their joints (as posed now). Set straight from the page's scroll: no motion of
   * its own, and 0 is exactly the assembled arm. The tool can't be grabbed while t > 0.
   */
  setExplode(t) {
    if (this.dead || !this.scene) return;
    t = Math.max(0, Math.min(1, Number(t) || 0));
    if (t === this.explodeT) return;
    this.explodeT = t;
    if (t > 0 && this.hand) this.hand = null;
    this._fitSnap = true; // the framing follows t as set (the page's scroll is already smooth)
    this._applyExplode();
    this._fitKick();
    this._invalidate();
  }

  _applyExplode() {
    const k = this.kin;
    if (!k || !this.renderer) return;
    const t = this.explodeT;
    const was = k.slides.some((v) => v[0] || v[1] || v[2]) || this._cans?.some((c) => c.s);
    if (!t && !was) return;
    if (!t) this._explodeSigns = null;
    const plan = this._explodePlan();
    k.links.forEach((l, i) => {
      const v = scale(plan.sep[i], plan.gap[i] * t);
      k.slides[i] = v;
      this.renderer.setLinkSlide(i, v[0], v[1], v[2]);
    });
    for (const c of plan.cans) {
      if (this.swapping?.touched.has(c.i)) continue;
      const m = { r: IDENT.r, t: scale(c.dir, c.s * t) };
      if (t) this._offsets.set(c.i, m);
      else this._offsets.delete(c.i);
      this.renderer.setInstanceOffset(c.i, t ? rows12(m) : []);
    }
    this._cans = plan.cans.map((c) => ({ ...c, s: c.s * t }));
    if (this.props?.length) this._applyStage();
  }

  // The exploded view at t = 1, posed as the arm is now: per link the direction it slides (world, away from its
  // parent's body) and how far; per motor can, its own-frame direction and distance. The base stays put; every
  // joint opens the same modest gap, plus room for a can that slides out along the chain into it (J1, the rolls).
  _explodePlan() {
    const k = this.kin;
    const m = this.scene.manifest;
    const diag = this._armDiag();
    const g = EXPLODE_GAP * diag;
    const clear = EXPLODE_CLEAR * diag;
    const T0 = k.fk(k.q, null);
    // Each link's own body (no cans), rest frame.
    const body = k.links.map(() => [[Infinity, Infinity, Infinity], [-Infinity, -Infinity, -Infinity]]);
    m.instances.forEach((n) => {
      if (n.link == null || n.actuator || isSet(n) || (n.tool !== undefined && n.tool !== (this.tool ?? null))) return;
      const [lo, hi] = body[n.link];
      for (let q = 0; q < 3; q++) (lo[q] = Math.min(lo[q], n.bounds[0][q])), (hi[q] = Math.max(hi[q], n.bounds[1][q]));
    });
    const has = (b) => b[0][0] <= b[1][0];
    const centre = (b) => scale(add(b[0], b[1]), 0.5);
    const corners = (b) => Array.from({ length: 8 }, (_, c) => [b[c & 1][0], b[(c >> 1) & 1][1], b[(c >> 2) & 1][2]]);
    const posed = k.links.map((l, i) => apply(T0[i], has(body[i]) ? centre(body[i]) : l.origin));
    const sep = k.links.map((l, i) => {
      if (l.parent < 0) return [0, 0, 0];
      let d = sub(posed[i], posed[l.parent]);
      if (Math.hypot(...d) < 1e-6) d = sub(apply(T0[i], l.origin), apply(T0[l.parent], k.links[l.parent].origin));
      return Math.hypot(...d) < 1e-6 ? [0, 0, 1] : norm(d);
    });
    const gap = k.links.map((l) => (l.parent < 0 ? 0 : g));
    const signs = (this._explodeSigns ??= new Map());
    const cans = [];
    m.instances.forEach((n, i) => {
      if (!n.actuator || n.link == null) return;
      const a = m.actuators?.find((x) => x.name === n.actuator);
      const jl = m.joints.find((j) => j.name === a?.joint)?.link;
      const axis = jl != null ? k.links[jl].axis : null;
      if (!axis) return;
      const ax = norm(axis);
      const cc = centre(n.bounds);
      const ext = sub(n.bounds[1], n.bounds[0]);
      const len = Math.abs(ax[0]) * ext[0] + Math.abs(ax[1]) * ext[1] + Math.abs(ax[2]) * ext[2];
      const P = n.link;
      const aw = sub(apply(T0[P], add(cc, ax)), apply(T0[P], cc));
      // Along the chain (J1 under the turret, the roll joints): into the joint's own gap, opened wider to fit it.
      const axial = jl !== P && Math.abs(dot(aw, sep[jl])) > 0.8;
      if (!signs.has(i)) {
        const eye = this.cam?.eye;
        const toward = axial ? dot(aw, sep[jl]) : eye ? dot(aw, sub(eye, apply(T0[P], cc))) : 1;
        signs.set(i, toward >= 0 ? 1 : -1);
      }
      const dir = scale(ax, signs.get(i));
      const reach = (b) => Math.max(...corners(b).map((c) => dot(sub(c, cc), dir)));
      // Clear of its own link and the links either side (a turret drum or a joint cover can wrap a neighbour's
      // can), except the one it slides into along the chain.
      const near = k.links.map((l, q) => q).filter((q) => has(body[q]) && q !== (axial ? jl : -1)
        && (q === P || q === k.links[P].parent || k.links[q].parent === P));
      const out = Math.max(0, ...near.map((q) => reach(body[q])));
      const s = out + clear + len / 2;
      if (axial && has(body[jl])) {
        const face = Math.min(...corners(body[jl]).map((c) => dot(sub(c, cc), dir)));
        gap[jl] = Math.max(gap[jl], out + 2 * clear + len - face);
      }
      const perp = [0, 1, 2].filter((q) => Math.abs(ax[q]) < 0.5).map((q) => ext[q] / 2);
      cans.push({ i, name: n.actuator, dir, s, r: perp.length ? Math.max(...perp) : len / 2 });
    });
    return { sep, gap, cans };
  }

  /**
   * The actuators the page can label: the scene's `actuators` (name, joint, model) when it lists them, else one
   * per joint, named by the joint's short name, with `model` null.
   */
  getParts() {
    const m = this.scene?.manifest;
    if (!m) return [];
    if (Array.isArray(m.actuators)) return m.actuators.map((a) => ({ name: a.name, joint: a.joint ?? null, model: a.model ?? null }));
    return m.joints.map((j) => ({ name: j.name.split('_')[0], joint: j.name, model: null }));
  }

  // A world point for `name`, and a radius (mm) when it is a motor can: an actuator (its can when the scene
  // bakes one, else its joint's axis), a joint (on its axis), or an instance / link (its posed bounds' centre);
  // exploded and posed as drawn now.
  _partPoint(name) {
    const m = this.scene.manifest;
    const k = this.kin;
    const T = k.fk();
    const short = (j) => j?.split('_')[0];
    const a = m.actuators?.find((x) => x.name === name || x.joint === name || short(x.joint) === name);
    const joint = m.joints.find((j) => j.name === (a?.joint ?? name) || short(j.name) === (a ? short(a.joint) : name));
    const own = a ? m.instances.map((n, i) => [n, i]).filter(([n]) => n.actuator === a.name) : [];
    const named = own.length ? own : a || joint ? [] : m.instances.map((n, i) => [n, i]).filter(([n]) => (
      n.name === name || n.name.split('#')[0] === name || (n.link != null && m.links[n.link]?.name === name)
    ) && (n.tool === undefined || n.tool === (this.tool ?? null)));
    if (named.length) {
      const lo = [Infinity, Infinity, Infinity];
      const hi = [-Infinity, -Infinity, -Infinity];
      for (const [n, i] of named) {
        const M = this._instancePose(n, i, T);
        for (let c = 0; c < 8; c++) {
          const p = apply(M, [n.bounds[c & 1][0], n.bounds[(c >> 1) & 1][1], n.bounds[(c >> 2) & 1][2]]);
          for (let q = 0; q < 3; q++) (lo[q] = Math.min(lo[q], p[q])), (hi[q] = Math.max(hi[q], p[q]));
        }
      }
      let r = 0;
      if (own.length) {
        // The can's radius: its rest bounds across its joint's axis.
        const ax = norm(m.links[joint?.link]?.axis ?? [0, 0, 1]);
        for (const [n] of own) {
          const e = sub(n.bounds[1], n.bounds[0]);
          for (let q = 0; q < 3; q++) if (Math.abs(ax[q]) < 0.5) r = Math.max(r, e[q] / 2);
        }
      }
      return { p: scale(add(lo, hi), 0.5), r };
    }
    if (joint) return { p: apply(T[joint.link], k.links[joint.link].origin), r: 0 };
    return null;
  }

  /**
   * Where part `name` is on the canvas, in CSS px within it: `[x, y, r]`, the centre and, for a motor can, its
   * radius on screen (0 for anything else), so a leader line can start at the can's edge. `name` is an actuator
   * from getParts() (its can when the scene bakes one, else its joint's axis), a joint ('J2'), an instance or a
   * link. Null if there is no such part or it is behind the eye. Follows the pose, the explode and the camera.
   */
  partScreen(name) {
    if (this.dead || !this.scene || !this.cam) return null;
    const q = this._partPoint(name);
    const c = q && this._project(q.p);
    if (!c) return null;
    const e = q.r ? this._project(add(q.p, scale(this.cam.u, q.r))) : null;
    return [c[0], c[1], e ? Math.hypot(e[0] - c[0], e[1] - c[1]) : 0];
  }

  /** How far part `name` is from the eye along the view, mm (smaller is nearer), or null. For label priority. */
  partDepth(name) {
    if (this.dead || !this.scene || !this.cam) return null;
    const q = this._partPoint(name);
    return q ? dot(sub(q.p, this.cam.eye), this.cam.f) : null;
  }

  // An instance's world pose: its link's (exploded) pose after its own offset.
  _instancePose(n, i, T = this.kin.fk()) {
    const L = n.link == null ? IDENT : T[n.link];
    const off = this._offsets.get(i);
    return off ? after(L, off) : L;
  }

  _toolInstances(id) {
    const out = [];
    this.scene.manifest.instances.forEach((n, i) => n.tool !== undefined && n.tool === id && out.push(i));
    return out;
  }

  /**
   * Change tools as the lens mount does: the mounted tool turns -45° about its axis, backs off along it and fades;
   * then the new one comes in along the axis, turns +45° and seats. `opts.ms` is the whole change (default 1400).
   * Resolves true when the new tool is seated, false if it could not load or a later setTool / swapTool /
   * loadScene took over (the tools are left as that call says). Never rejects. Under reduced motion or in a
   * hidden tab it is setTool. `setTool` stays instant.
   */
  async swapTool(id, { ms = SWAP_MS } = {}) {
    if (this.dead || !this.scene) return false;
    id = id ?? null;
    const scene = this.scene;
    if (id !== null && !(scene.manifest.tools && id in scene.manifest.tools)) {
      console.warn(`[vcad-viewer] this scene has no tool "${id}"`);
      return false;
    }
    if (id === this.tool && !this.swapping) return true;
    this._cancelSwap();
    const token = ++this.swapToken;
    ++this.toolToken; // an earlier setTool still loading loses to this
    if (this._reducedMotion() || document.hidden || !(ms > 0) || !this.kin.mount) {
      await this.setTool(id);
      return this.tool === id;
    }
    // The new tool's chunk first, so the motion never waits on the network.
    if (id !== null && scene.tools.get(id) !== 'ready') {
      try {
        const chunk = await this._fetchTool(scene.base, scene.manifest.tools[id]);
        if (this.dead || this.scene !== scene) return false;
        this._writeTool(scene.manifest.tools[id], chunk, id);
        scene.tools.set(id, 'ready');
      } catch (e) {
        if (!this.dead) this._warn(e instanceof Error ? e : new Error(String(e)));
        return false;
      }
    }
    if (token !== this.swapToken || this.dead || this.scene !== scene) return false;
    this.wanted = id;
    this.hand = null;
    const M = this.kin.mount;
    const o = M.origin;
    const dir = norm([-M.rotation[0][2], -M.rotation[1][2], -M.rotation[2][2]]);
    const length = (insts) => Math.max(20, ...insts.flatMap((i) => {
      const b = scene.manifest.instances[i].bounds;
      return [0, 1, 2, 3, 4, 5, 6, 7].map((c) => dot(sub([b[c & 1][0], b[(c >> 1) & 1][1], b[(c >> 2) & 1][2]], o), dir));
    }));
    const from = this.tool === null ? [] : this._toolInstances(this.tool);
    const to = id === null ? [] : this._toolInstances(id);
    const bare = this._toolInstances(null);
    this.swapping = { token, touched: new Set([...from, ...to]) };
    this._fitSoft();
    const place = (insts, twist, back, opacity) => {
      const m = aboutAxis(dir, o, twist);
      const swap = { r: m.r, t: add(m.t, scale(dir, back)) };
      for (const i of insts) {
        const slide = this._slideOffset(i);
        const off = slide ? after(swap, slide) : swap;
        this._offsets.set(i, off);
        this.renderer.setInstanceOffset(i, rows12(off));
        this.renderer.setInstanceOpacity(i, opacity);
      }
    };
    const show = (insts, on) => insts.forEach((i) => this.renderer.setVisible(i, on));
    const run = (dur, f) => new Promise((resolve) => {
      const t0 = performance.now();
      const tick = () => {
        if (token !== this.swapToken || this.dead) return resolve(false);
        const p = Math.min(1, (performance.now() - t0) / dur);
        f(ease(p));
        this._fitKick();
        this._invalidate();
        if (p >= 1) resolve(true);
        else requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    });
    const quarter = ms / 4;
    if (from.length) {
      const back = SWAP_BACK * length(from);
      if (!(await run(quarter, (e) => place(from, -SWAP_TWIST * e, 0, 1)))) return false;
      show(bare, true);
      if (!(await run(quarter, (e) => place(from, -SWAP_TWIST, back * e, 1 - e)))) return false;
    }
    // Over to the new tool: the old one gone, the bare flange shown until the new one seats.
    this.tool = id;
    this._showTool();
    this._applyStudio();
    this._reach();
    if (to.length) {
      const back = SWAP_BACK * length(to);
      place(to, -SWAP_TWIST, back, 0);
      show(bare, true);
      if (!(await run(quarter, (e) => place(to, -SWAP_TWIST, back * (1 - e), e)))) return false;
      show(bare, false);
      if (!(await run(quarter, (e) => place(to, -SWAP_TWIST * (1 - e), 0, 1)))) return false;
    }
    this._endSwap();
    return true;
  }

  _cancelSwap() {
    if (!this.swapping) return;
    this.swapToken++;
    this._endSwap();
  }

  // Every tool back at its mount, whole, and exactly one end-of-arm instance shown.
  _endSwap() {
    const sw = this.swapping;
    this.swapping = null;
    if (!sw || !this.renderer || !this.scene) return;
    for (const i of sw.touched) {
      this._offsets.delete(i);
      this.renderer.setInstanceOffset(i, []);
      this.renderer.setInstanceOpacity(i, 1);
    }
    this._showTool();
    this._applySlides();
    this._fitKick();
    this._invalidate();
  }

  /**
   * True scale across scenes for the 'product' fit. A number: millimetres per CSS pixel at the framing's centre,
   * as a floor (the camera still backs off if the arm would clip). `'auto'`: fit every scene this viewer has
   * loaded since, plus `scenes` (scene.json URLs, fetched now), posed alike, so Mini, Pro and Max share one
   * framing and the bigger arm reads bigger: the largest never clips. `null` turns it off.
   */
  setFitScale(value, scenes = []) {
    if (this.dead) return;
    if (value == null || value === false) this.fitLock = null;
    else if (value === 'auto') {
      this.fitLock = { auto: true, refs: new Map() };
      if (this.scene) this._addFitRef(this.sceneUrl, this.scene.manifest);
      for (const url of scenes ?? []) {
        fetchScene(url)
          .then(({ manifest }) => this.fitLock?.auto && this._addFitRef(url, manifest))
          .catch((e) => !this.dead && this._warn(e instanceof Error ? e : new Error(String(e))));
      }
    } else if (Number(value) > 0) this.fitLock = { mmPerPx: Number(value) };
    else return console.warn(`[vcad-viewer] setFitScale: ${value} is not a scale`);
    if (this.scene) {
      this._fitKick();
      this._invalidate();
    }
  }

  /** Millimetres per CSS pixel at the framing's centre, as drawn now (null before a frame). */
  getFitScale() {
    if (!this.cam || !this._camD) return null;
    return (2 * this._camD * this.cam.tan) / Math.max(1, this.canvas.clientHeight);
  }

  _addFitRef(url, manifest) {
    if (!this.fitLock?.auto || !url) return;
    const key = new URL(url, document.baseURI).href;
    if (this.fitLock.refs.has(key)) return;
    this.fitLock.refs.set(key, { manifest, kin: new Kinematics(manifest) });
    this._fitKick();
    this._invalidate();
  }

  // A fit reference's points, posed as the shown arm is (by joint short name), with all of its tools.
  _refPoints(ref) {
    const m = ref.manifest;
    const k = ref.kin;
    const q = k.q.slice();
    const cur = this.scene.manifest.joints;
    for (const j of m.joints) {
      const c = cur.find((x) => x.name.split('_')[0] === j.name.split('_')[0]);
      q[j.link] = c ? k.clamp(j.link, this.kin.q[c.link] ?? 0) : (j.value ?? 0) * DEG;
    }
    const T = k.fk(q, null);
    const pts = [];
    // Every tool it has, so the shared scale holds whichever tool (or none) is shown.
    for (const n of m.instances) {
      if (isSet(n)) continue;
      const M = n.link == null ? IDENT : T[n.link];
      for (let c = 0; c < 8; c++) pts.push(apply(M, [n.bounds[c & 1][0], n.bounds[(c >> 1) & 1][1], n.bounds[(c >> 2) & 1][2]]));
    }
    return pts;
  }

  // Whether the tracer may take over at rest: not while the raster-only set dressing is out.
  _tracing() {
    // Props are raster only too: a placed or carried one would vanish under the tracer.
    return this.trace && !(this.bench?.k > 0 || this.scaleRef || this.reachState?.k > 0 || this.propAt.size || this.carry);
  }

  // ---- motion

  play(name = 'showcase') {
    if (this.dead || !this.scene) return false;
    const poses = MOTIONS[name];
    if (!poses) return console.warn(`[vcad-viewer] no motion "${name}"`), false;
    if (typeof matchMedia !== 'undefined' && matchMedia('(prefers-reduced-motion: reduce)').matches) return false;
    this.player = { name, poses, k: 0, from: null, to: null, t0: 0, dur: 0, holdUntil: performance.now() + HOLD_MS, pausedUntil: 0, settling: true };
    this._playLoop();
    return true;
  }

  stop() {
    this.player = null;
    cancelAnimationFrame(this._playRaf);
  }

  // The pose `poses[k]` as absolute angles: offsets from the baked pose, by joint-name prefix.
  // Offsets are pulled back toward the baked pose until the tool stays well inside the frame,
  // whatever the canvas shape or the scene's camera.
  _poseAngles(pose) {
    // The 'product' fit follows the arm wherever it goes: nothing to pull back.
    for (let k = 1; k > 0.05; k *= 0.7) {
      const q = this.kin.q.slice();
      for (const j of this.scene.manifest.joints) {
        if (j.link === this.kin.mount?.link) continue;
        const short = j.name.split('_')[0];
        q[j.link] = this.kin.clamp(j.link, this.kin.home[j.link] + k * (pose[short] ?? 0) * DEG);
      }
      if (this.fit === 'product' || this._inFrame(q)) return q;
    }
    return null;
  }

  _inFrame(q, margin = 0.12) {
    const t = this.cam && this.kin.tool(q);
    const s = t && this._project(t.p);
    if (!s) return !this.cam;
    const w = this.canvas.clientWidth;
    const h = this.canvas.clientHeight;
    return s[0] > w * margin && s[0] < w * (1 - margin) && s[1] > h * margin && s[1] < h * (1 - margin);
  }

  // Where the tool's grab point is on the canvas, in CSS px (null when there is no tool or it is behind the eye).
  toolScreen() {
    if (!this.cam || !this.kin?.mount) return null;
    const t = this.kin.tool();
    return t ? this._project(t.p) : null;
  }

  _playLoop() {
    cancelAnimationFrame(this._playRaf);
    const tick = () => {
      const p = this.player;
      if (!p || this.dead) return;
      this._playRaf = requestAnimationFrame(tick);
      const now = performance.now();
      if (this.hand || now < p.pausedUntil || document.hidden || !this.onscreen) {
        // Held, just let go, or out of sight: the loop waits, then moves on from wherever the arm is.
        p.from = null;
        p.holdUntil = 0;
        return;
      }
      if (!p.from) {
        if (now < p.holdUntil) return;
        p.k = (p.k + 1) % p.poses.length;
        const to = this._poseAngles(p.poses[p.k]);
        if (!to) return; // no version of this pose keeps the tool in frame: on to the next
        p.from = this.kin.q.slice();
        p.to = to;
        const most = Math.max(...p.to.map((v, i) => Math.abs(v - p.from[i]))) / DEG;
        p.dur = Math.max(MIN_MOVE_MS, (most / MOVE_DEG_PER_S) * 1000);
        p.t0 = now;
      }
      const t = ease((now - p.t0) / p.dur);
      this._setAngles(p.from.map((a, i) => a + (p.to[i] - a) * t));
      this._invalidate();
      if (now - p.t0 >= p.dur) {
        p.from = null;
        p.holdUntil = now + HOLD_MS;
        p.settling = true;
      }
    };
    this._playRaf = requestAnimationFrame(tick);
  }

  resize() {
    if (this.dead || !this.renderer) return;
    if (this._sizeCanvas()) this._invalidate();
  }

  destroy() {
    if (this.dead) return;
    this._teardown();
  }

  on(type, fn) {
    this.listeners[type]?.add(fn);
    // `ready` is a state as much as an event: a listener added after the first frame still hears it.
    if (type === 'ready' && this.isReady) queueMicrotask(() => this.listeners.ready.has(fn) && !this.dead && fn({ ...this.stats }));
    return () => this.listeners[type]?.delete(fn);
  }

  // ---- sizes

  // Match the canvas's backing store to its box, in device pixels (a phone's
  // 3x is capped at 2x: the tracer cannot fill it and the blit only costs).
  _sizeCanvas() {
    const c = this.canvas;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const w = Math.max(1, Math.round(c.clientWidth * dpr));
    const h = Math.max(1, Math.round(c.clientHeight * dpr));
    if (c.width === w && c.height === h && this._sized) return false;
    c.width = w;
    c.height = h;
    this.renderer.setCanvasSize(w, h);
    this._sized = true;
    return true;
  }

  // The canvas's shape at about `pixels` pixels, never more than the canvas has.
  _fit(pixels) {
    const { width, height } = this.canvas;
    const k = Math.min(1, Math.sqrt(pixels / (width * height)));
    // Even sizes, and coarse steps so a small change in the budget does not reallocate.
    const snap = (v) => Math.max(16, Math.round((v * k) / 16) * 16);
    return k === 1 ? [width, height] : [snap(width), snap(height)];
  }

  // The draft size for frames of `n` samples. A size within a quarter of the
  // current one is kept, so a drag does not reallocate on every wobble of
  // the estimate.
  _draftSize(n) {
    // Priced from the last settle's cost per pixel-sample once there is one:
    // a draft pass's own timing carries fixed per-frame costs (denoise, blit,
    // present) that read as dearer pixels the smaller the frame gets.
    const [sw, sh] = this.stats.settleSize ?? [0, 0];
    const perSample = this.stats.settleMs && sw ? this.stats.settleMs / (SETTLE_SAMPLES * sw * sh) : this.msPerPixel;
    const guess = perSample ? DRAFT_BUDGET_MS / (perSample * n) : 110_000 / n;
    const want = Math.max(MIN_DRAFT_PIXELS, Math.min(guess, MAX_SETTLE_PIXELS));
    const have = this.renderSize[0] * this.renderSize[1];
    if (have && Math.abs(want - have) < have * 0.25) return this.renderSize;
    return this._fit(want);
  }

  _settlePixels() {
    if (!this.msPerPixel) return MIN_SETTLE_PIXELS * 2;
    const affordable = SETTLE_BUDGET_MS / (SETTLE_SAMPLES * this.msPerPixel * SETTLE_COST_OVER_DRAFT);
    return Math.max(MIN_SETTLE_PIXELS, Math.min(affordable, MAX_SETTLE_PIXELS));
  }

  // The refine size: one pass near REFINE_PASS_MS, never past the canvas.
  // Priced from the settle just run (the same depth, measured whole), not
  // from draft passes, which carry start-up costs.
  _refinePixels() {
    const [w, h] = this.stats.settleSize;
    if (!this.stats.settleMs || !w) return 0;
    const perPixel = this.stats.settleMs / (SETTLE_SAMPLES * w * h);
    return REFINE_PASS_MS / perPixel;
  }

  _setRenderSize([w, h]) {
    if (this.renderSize[0] === w && this.renderSize[1] === h) return;
    this.renderer.setRenderSize(w, h);
    this.renderSize = [w, h];
  }

  // ---- camera

  _clampView() {
    const [lo, hi] = this.scene?.manifest.camera.elevationRange ?? [0, 80];
    this.view.elevation = Math.min(hi, Math.max(lo, this.view.elevation));
    this.view.azimuth = ((((this.view.azimuth + 180) % 360) + 360) % 360) - 180;
  }

  // World points the 'product' fit keeps in frame: the corners of every arm instance and the shown tool's, posed as
  // the arm is now (rest-frame bounds through each link's transform).
  _productPoints() {
    const m = this.scene.manifest;
    const qs = [this.kin.q];
    // Mid-swap, both tools (the outgoing one backing off) count.
    const swapped = this.swapping?.touched;
    const shown = m.instances.filter((n, i) => !isSet(n) && (n.tool === undefined || n.tool === (this.tool ?? null) || swapped?.has(i)));
    const pts = [];
    for (const q of qs) {
      const T = this.kin.fk(q);
      for (const n of shown) {
        const M = this._instancePose(n, m.instances.indexOf(n), T);
        for (let c = 0; c < 8; c++) pts.push(apply(M, [n.bounds[c & 1][0], n.bounds[(c >> 1) & 1][1], n.bounds[(c >> 2) & 1][2]]));
      }
    }
    return pts.concat(this._stagePoints(), this._extraPoints());
  }

  // Target and distance that fit `pts` in the frustum looking along `f` (unit) with right `r` and up `u`.
  _fitPoints(pts, f, r, u, tan, aspect) {
    if (this.fitInset.left || this.fitInset.right) return this._fitBand(pts, f, r, u, tan, aspect);
    const k = 1 - 2 * this.fitMargin;
    const tx = tan * aspect * k;
    const ty = tan * k;
    const lo = [Infinity, Infinity, Infinity];
    const hi = [-Infinity, -Infinity, -Infinity];
    for (const p of pts) for (let i = 0; i < 3; i++) (lo[i] = Math.min(lo[i], p[i])), (hi[i] = Math.max(hi[i], p[i]));
    let target = scale(add(lo, hi), 0.5);
    let d = 0;
    // Two rounds: fit about the bbox centre, then re-centre on what the frame actually holds and fit again.
    for (let round = 0; round < 2; round++) {
      d = 0;
      for (const p of pts) {
        const v = sub(p, target);
        const z = dot(v, f);
        d = Math.max(d, Math.abs(dot(v, r)) / tx - z, Math.abs(dot(v, u)) / ty - z);
      }
      if (round) break;
      const eye = sub(target, scale(f, d));
      let [x0, x1, y0, y1] = [Infinity, -Infinity, Infinity, -Infinity];
      for (const p of pts) {
        const v = sub(p, eye);
        const z = dot(v, f);
        const x = dot(v, r) / z;
        const y = dot(v, u) / z;
        (x0 = Math.min(x0, x)), (x1 = Math.max(x1, x)), (y0 = Math.min(y0, y)), (y1 = Math.max(y1, y));
      }
      // Slide the camera sideways so the projected extents sit in the middle of the frame.
      target = add(target, add(scale(r, ((x0 + x1) / 2) * d), scale(u, ((y0 + y1) / 2) * d)));
    }
    return { target, d };
  }

  // As _fitPoints, inside a horizontal band: the frame less the insets, less the margin on each side.
  _fitBand(pts, f, r, u, tan, aspect) {
    const k = 1 - 2 * this.fitMargin;
    const ty = tan * k;
    // The band as x/z.
    const W = this.canvas.clientWidth || 1;
    const a = tan * aspect;
    const bandLo = -a * (1 - (2 * this.fitInset.left) / W) + a * (1 - k);
    const bandHi = a * (1 - (2 * this.fitInset.right) / W) - a * (1 - k);
    const h = Math.max(1e-3, (bandHi - bandLo) / 2);
    const xc = (bandLo + bandHi) / 2;
    const lo = [Infinity, Infinity, Infinity];
    const hi = [-Infinity, -Infinity, -Infinity];
    for (const p of pts) for (let i = 0; i < 3; i++) (lo[i] = Math.min(lo[i], p[i])), (hi[i] = Math.max(hi[i], p[i]));
    let target = scale(add(lo, hi), 0.5);
    let d = 0;
    // A symmetric fit to start, then rounds that slide the camera so the projected extents sit in the middle of
    // the band and scale the distance so they fill it; the band can sit off to one side of the frame.
    for (const p of pts) {
      const v = sub(p, target);
      const z = dot(v, f);
      d = Math.max(d, Math.abs(dot(v, r)) / h - z, Math.abs(dot(v, u)) / ty - z);
    }
    target = sub(target, scale(r, xc * d));
    for (let round = 0; round < 6; round++) {
      const eye = sub(target, scale(f, d));
      let [x0, x1, y0, y1] = [Infinity, -Infinity, Infinity, -Infinity];
      for (const p of pts) {
        const v = sub(p, eye);
        const z = Math.max(1e-3, dot(v, f));
        const x = dot(v, r) / z;
        const y = dot(v, u) / z;
        (x0 = Math.min(x0, x)), (x1 = Math.max(x1, x)), (y0 = Math.min(y0, y)), (y1 = Math.max(y1, y));
      }
      target = add(target, add(scale(r, ((x0 + x1) / 2 - xc) * d), scale(u, ((y0 + y1) / 2) * d)));
      const k2 = Math.max((x1 - x0) / 2 / h, (y1 - y0) / 2 / ty);
      // The last rounds only back off, so what's drawn never clips.
      d *= round < 4 ? k2 : Math.max(1, k2 * 1.01);
    }
    return { target, d };
  }

  // The 'product' fit's goal, at true scale when setFitScale asks for it: every reference arm posed alike and
  // fitted together, and a set scale as a floor on the distance. Either way the shown arm never clips.
  _lockedFit(f, r, u, tan, aspect) {
    let pts = this._productPoints();
    const lock = this.fitLock;
    if (lock?.refs) for (const ref of lock.refs.values()) pts = pts.concat(this._refPoints(ref));
    const goal = this._fitPoints(pts, f, r, u, tan, aspect);
    if (lock?.mmPerPx) goal.d = Math.max(goal.d, (lock.mmPerPx * this.canvas.clientHeight) / (2 * tan));
    return goal;
  }

  // Reframe softly for the next `ms` (and until settled): content changed rather than a hand moving the arm.
  _fitSoft(ms = 300) {
    this._fitSoftOn = true;
    this._fitSoftUntil = Math.max(this._fitSoftUntil ?? 0, performance.now() + ms);
    this._fitKick();
  }

  // Another eased framing step next frame (the 'product' fit), while the framing is still on its way.
  _fitKick() {
    if (this.fit !== 'product' || this._fitRaf || this.dead) return;
    this._fitRaf = requestAnimationFrame(() => {
      this._fitRaf = 0;
      if (this.dead || !this.scene) return;
      this._applyCamera();
      this._invalidate();
    });
  }

  /** CSS px at the canvas's sides the 'product' fit keeps the arm out of: `{ left, right }`. */
  setFitInset(inset = {}) {
    if (this.dead) return;
    this.fitInset = { left: inset.left ?? 0, right: inset.right ?? 0 };
    this._fitKick();
    this._invalidate();
  }

  setFit(mode) {
    if (this.dead) return;
    this.fit = mode === 'product' ? 'product' : 'scene';
    this._fitCur = null;
    if (this.scene) {
      this._applyCamera();
      this._invalidate();
    }
  }

  _applyCamera() {
    const cam = this.scene.manifest.camera;
    const az = this.view.azimuth * DEG;
    const el = this.view.elevation * DEG;
    const aspect = this.canvas.width / this.canvas.height;
    const tan = Math.tan((cam.fov * DEG) / 2);
    const back = [Math.cos(el) * Math.cos(az), Math.cos(el) * Math.sin(az), Math.sin(el)];
    let target = cam.target;
    // The scene's distance frames it at the scene's own aspect; a narrower
    // canvas backs off so the same width still fits.
    let d = cam.distance * Math.max(1, (cam.aspect ?? aspect) / aspect);
    if (this.fit === 'product' && this.kin) {
      const f0 = scale(back, -1);
      const r0 = norm(cross(f0, [0, 0, 1]));
      // Held still while the tool is in the hand: the drag plane is the camera's, so it must not move under it.
      const goal = this.hand && this._fitCur ? this._fitCur : this._lockedFit(f0, r0, cross(r0, f0), tan, aspect);
      // Ease toward the pose's framing, backing off quicker than closing in so a move clips for a frame at most.
      const now = performance.now();
      let cur = this._fitCur;
      const snap = this._fitSnap;
      this._fitSnap = false;
      if (!cur || snap) (cur = goal), (this._fitVel = null);
      else if (this._fitSoftOn && !this.hand && !this.pointer) {
        // Critically damped: x'' = w^2 (goal - x) - 2 w x', stepped in short sub-steps.
        const w = FIT_SOFT_RATE;
        let v = this._fitVel ?? { t: [0, 0, 0], d: 0 };
        let x = { t: cur.target, d: cur.d };
        for (let left = Math.min(100, now - this._fitT) / 1000; left > 0; left -= 0.008) {
          const h = Math.min(0.008, left);
          const at = sub(scale(sub(goal.target, x.t), w * w), scale(v.t, 2 * w));
          const ad = w * w * (goal.d - x.d) - 2 * w * v.d;
          v = { t: add(v.t, scale(at, h)), d: v.d + ad * h };
          x = { t: add(x.t, scale(v.t, h)), d: x.d + v.d * h };
        }
        this._fitVel = v;
        cur = { target: x.t, d: x.d };
        const off = Math.abs(goal.d - cur.d) + Math.hypot(...sub(goal.target, cur.target));
        if (off < 0.2 && Math.abs(v.d) + Math.hypot(...v.t) < 1 && now > this._fitSoftUntil) this._fitSoftOn = false;
      } else {
        this._fitVel = null;
        this._fitSoftOn = false;
        const dt = Math.min(100, now - this._fitT);
        const a = 1 - Math.exp(-dt / (goal.d > cur.d ? FIT_EASE_OUT_MS : FIT_EASE_IN_MS));
        cur = { target: add(cur.target, scale(sub(goal.target, cur.target), a)), d: cur.d + (goal.d - cur.d) * a };
      }
      this._fitT = now;
      this._fitCur = cur;
      ({ target, d } = cur);
      const off = Math.abs(goal.d - cur.d) + Math.hypot(...sub(goal.target, cur.target));
      if (off > 0.2 || this._fitSoftOn) this._fitKick();
    }
    const [tx, ty, tz] = target;
    this._camD = d;
    const eye = [tx + d * back[0], ty + d * back[1], tz + d * back[2]];
    this.renderer.setCamera(eye[0], eye[1], eye[2], tx, ty, tz, cam.fov * DEG);
    const f = norm(sub(target, eye));
    const r = norm(cross(f, [0, 0, 1]));
    this.cam = { eye, f, r, u: cross(r, f), tan, aspect };
    // The reach shell follows the shoulder (it moves in the exploded view).
    if (this.reachState?.k > 0) this._applyStage();
  }

  // World point -> CSS pixels in the canvas box.
  _project(p) {
    const c = this.cam;
    const v = sub(p, c.eye);
    const z = dot(v, c.f);
    if (z <= 0) return null;
    const x = dot(v, c.r) / z / (c.tan * c.aspect);
    const y = dot(v, c.u) / z / c.tan;
    return [(x * 0.5 + 0.5) * this.canvas.clientWidth, (0.5 - y * 0.5) * this.canvas.clientHeight];
  }

  // CSS pixels -> a ray direction from the eye.
  _ray(px, py) {
    const c = this.cam;
    const x = ((px / this.canvas.clientWidth) * 2 - 1) * c.tan * c.aspect;
    const y = (1 - (py / this.canvas.clientHeight) * 2) * c.tan;
    return norm(add(c.f, add(scale(c.r, x), scale(c.u, y))));
  }

  _hitsTool(clientX, clientY) {
    if (!this.grabbable || !this.cam || !this.kin?.mount || this.explodeT > 0 || this.swapping) return false;
    const t = this.kin.tool();
    const s = t && this._project(t.p);
    if (!s) return false;
    const box = this.canvas.getBoundingClientRect();
    return Math.hypot(clientX - box.left - s[0], clientY - box.top - s[1]) < GRAB_RADIUS_PX;
  }

  // ---- pointer

  _pointerDown(e) {
    if (this.dead || !this.view || (e.pointerType === 'mouse' && e.button !== 0)) return;
    this._interacted();
    if (this._hitsTool(e.clientX, e.clientY)) {
      const t = this.kin.tool();
      const box = this.canvas.getBoundingClientRect();
      const ray = this._ray(e.clientX - box.left, e.clientY - box.top);
      // Drag in the plane through the grab point facing the camera; keep the offset from where it was caught.
      const k = dot(sub(t.p, this.cam.eye), this.cam.f) / dot(ray, this.cam.f);
      const hit = add(this.cam.eye, scale(ray, k));
      this.hand = { id: e.pointerId, point: t.p, offset: sub(t.p, hit), axis: t.a };
      this.canvas.setPointerCapture?.(e.pointerId);
      this.canvas.style.cursor = 'grabbing';
      if (this.player) this.player.pausedUntil = Infinity;
      this.emit('grab', {});
      return;
    }
    this.pointer = { id: e.pointerId, x: e.clientX, y: e.clientY };
    this.canvas.setPointerCapture?.(e.pointerId);
    this.canvas.style.cursor = 'grabbing';
  }

  _pointerMove(e) {
    if (this.hand && this.hand.id === e.pointerId && !this.dead) {
      const box = this.canvas.getBoundingClientRect();
      const ray = this._ray(e.clientX - box.left, e.clientY - box.top);
      const k = dot(sub(this.hand.point, this.cam.eye), this.cam.f) / dot(ray, this.cam.f);
      const target = add(add(this.cam.eye, scale(ray, k)), this.hand.offset);
      target[2] = Math.max(target[2], 25); // not through the desk
      this.hand.target = target;
      if (!this._followRaf) this._followRaf = requestAnimationFrame(() => this._follow());
      return;
    }
    if (!this.pointer && this.grabbable && e.pointerType === 'mouse') {
      this.canvas.style.cursor = this._hitsTool(e.clientX, e.clientY) ? 'grab' : this.orbit ? 'grab' : '';
    }
    const p = this.pointer;
    if (!p || p.id !== e.pointerId || this.dead) return;
    const dx = e.clientX - p.x;
    const dy = e.clientY - p.y;
    if (!dx && !dy) return;
    p.x = e.clientX;
    p.y = e.clientY;
    this.view.azimuth -= dx * ORBIT_DEG_PER_PX;
    this.view.elevation += dy * ORBIT_DEG_PER_PX;
    this._clampView();
    this._invalidate();
  }

  // One IK step a frame toward the hand, for as long as the tool still trails it: the IK turns no joint
  // more than a few degrees a step, so the arm stays continuous and catches up after a quick move.
  _follow() {
    this._followRaf = 0;
    const h = this.hand;
    if (!h?.target || this.dead) return;
    const before = this.kin.q.slice();
    this._setAngles(this.kin.ik(h.target, { axis: h.axis }));
    this._invalidate();
    const moved = Math.max(...this.kin.q.map((v, i) => Math.abs(v - before[i])));
    if (moved > 1e-4) this._followRaf = requestAnimationFrame(() => this._follow());
  }

  _pointerUp(e) {
    if (this.hand && this.hand.id === e.pointerId) {
      this.hand = null;
      this.canvas.style.cursor = 'grab';
      if (this.player) this.player.pausedUntil = performance.now() + RESUME_MS;
      this.lastChange = performance.now();
      this.emit('release', {});
      this._kick();
      return;
    }
    if (!this.pointer || this.pointer.id !== e.pointerId) return;
    this.pointer = null;
    if (this.dead) return;
    this.canvas.style.cursor = 'grab';
    this.lastChange = performance.now();
    this._kick();
  }

  _interacted() {
    if (this.interacted) return;
    this.interacted = true;
    this.emit('interact', {});
  }

  // ---- the loop
  //
  // draft:  1 sample per pass at a size that keeps a pass near
  //         DRAFT_BUDGET_MS, restarted by every change.
  // settle: once nothing has changed for SETTLE_DELAY_MS and the pointer is
  //         up, accumulate SETTLE_SAMPLES at the settle size.
  // refine: then the same again nearer canvas resolution, shown once it has
  //         REFINE_SHOWN_FROM, on to REFINE_SAMPLES.
  // idle:   nothing is scheduled at all until the next change.

  _invalidate() {
    this.changed = true;
    // Changes arriving in a stream (a joint on a slider) are treated like a drag.
    this.stream = performance.now() - this.lastChange < 300;
    this.lastChange = performance.now();
    this._kick();
  }

  _kick() {
    if (this.running || this.dead || !this.scene) return;
    clearTimeout(this.timer);
    this.running = true;
    requestAnimationFrame(() => this._tick());
  }

  async _tick() {
    try {
      const again = await this._step();
      this.running = false;
      // `changed`: something was set while this pass was finishing (from a `settled` handler, say).
      if (again === true || this.changed) this._kick();
      else if (typeof again === 'number' && !this.dead) {
        this.timer = setTimeout(() => this._kick(), again);
      }
    } catch (e) {
      this.running = false;
      this._fail(e instanceof Error ? e : new Error(String(e)));
    }
  }

  // One pass. Returns true to run again next frame, a delay in ms to look
  // again later, or false when there is nothing left to do.
  async _step() {
    if (this.dead || !this.scene) return false;
    if (this.canvas.clientWidth === 0 || this.canvas.clientHeight === 0) return false;
    if (this.changed) {
      this.changed = false;
      if (this.phase === 'rest' || this.phase === 'light') {
        this.renderer.setTile(0, 0, 0, 0);
        this.renderer.setTraceMix(1);
        this.renderer.setLightTransfer(false);
      }
      this.phase = 'draft';
      this.frame = 0;
    }
    const still = !this.pointer && !this.hand && performance.now() - this.lastChange >= SETTLE_DELAY_MS;
    // (A settle needs a measured draft pass to size itself: the first few after start-up are waited for.)
    if (this.phase === 'draft' && still && this.frame > 0 && this.raster && !this._tracing()) {
      // The raster frame is the picture: settled as soon as it is drawn.
      this.phase = 'idle';
      this.stats.settleMs = 0;
      this.stats.settleSize = [this.canvas.width, this.canvas.height];
      this.stats.samples = 0;
      if (this.player?.settling) {
        this.player.settling = false;
        this.player.holdUntil = Math.min(this.player.holdUntil, performance.now() + HOLD_AFTER_SETTLE_MS);
      }
      this.emit('settled', { ...this.stats });
      return false;
    }
    if (this.phase === 'draft' && still && this.frame > 0 && this.raster) {
      this.phase = 'light';
      this.frame = 0;
      this.band = 0;
      this.restShown = false;
      this.settleStart = performance.now();
      if (this.motion) this.renderer.setMotion((this.motion = false));
      const [cw, ch] = [this.canvas.width, this.canvas.height];
      this._setRenderSize([Math.max(1, Math.round(cw / LIGHT_SCALE)), Math.max(1, Math.round(ch / LIGHT_SCALE))]);
      this.renderer.setLightTransfer(true);
    }

    if (this.phase === 'light') {
      const [w, h] = this.renderSize;
      const bands = Math.max(1, Math.ceil((w * h) / TILE_PIXELS));
      const bh = Math.ceil(h / bands);
      this._applyCamera();
      while (this.frame < LIGHT_SAMPLES || this.band > 0) {
        if (this.band === 0) this.frame++;
        const y = this.band * bh;
        const last = this.band === bands - 1;
        const done = this.frame - 1 + (this.band + 1) / bands;
        const share = Math.min(1, Math.max(0, (done - 1) / (LIGHT_TAKEOVER - 1)) ** 1.5);
        this.renderer.setTraceMix(share);
        this.renderer.setTile(0, y, w, Math.min(bh, h - y));
        await this.renderer.render(this.frame, share > 0);
        if (this.dead) return false;
        this.band = last ? 0 : this.band + 1;
        if (this.changed || this.pointer) return true;
      }
      this.stats.lightMs = performance.now() - this.settleStart;
      this.renderer.setLightTransfer(false);
      this.phase = 'rest';
      this.frame = 0;
      this.band = 0;
      this._setRenderSize([this.canvas.width, this.canvas.height]);
    } else if (this.phase === 'draft' && still && this.frame > 0 && (this.msPerPixel || this.frame >= 3)) {
      this.phase = 'settle';
      this.frame = 0;
      this.settleStart = performance.now();
    }

    if (this.phase === 'rest') {
      const [w, h] = this.renderSize;
      const bands = Math.max(1, Math.ceil((w * h) / TILE_PIXELS));
      const bh = Math.ceil(h / bands);
      this._applyCamera();
      while (this.frame < REST_SAMPLES || this.band > 0) {
        if (this.band === 0) this.frame++;
        const y = this.band * bh;
        const last = this.band === bands - 1;
        // Every band is shown as it lands, so the light fills in at the
        // band rate rather than a frame at a time. The bands above this one
        // hold a sample more than those below: the share goes by the mean,
        // and starts after the first sample, which reads darkest.
        const done = this.frame - 1 + (this.band + 1) / bands;
        const mix = Math.min(1, Math.max(0, (done - 1) / (REST_TAKEOVER - 1)) ** 1.5);
        const show = mix > 0;
        this.renderer.setTraceMix(mix);
        this.renderer.setTile(0, y, w, Math.min(bh, h - y));
        await this.renderer.render(this.frame, show);
        if (this.dead) return false;
        this.band = last ? 0 : this.band + 1;
        if (last && mix >= 1 && !this.restShown) {
          this.restShown = true;
          this.stats.settleMs = performance.now() - this.settleStart;
          this.stats.settleSize = [w, h];
          this.stats.samples = this.frame;
          if (this.player?.settling) {
            this.player.settling = false;
            this.player.holdUntil = Math.min(this.player.holdUntil, performance.now() + HOLD_AFTER_SETTLE_MS);
          }
          this.emit('settled', { ...this.stats });
        }
        // Input lands between bands: hand the GPU back to the raster tier.
        if (this.changed || this.pointer) return true;
      }
      this.renderer.setTile(0, 0, 0, 0);
      this.renderer.setTraceMix(1);
      this.phase = 'idle';
      this.stats.samples = this.frame;
      this.stats.refineSize = [w, h];
      return false;
    }

    if (this.phase === 'draft' && this.raster) {
      // One raster frame per change; nothing more to do until the next.
      if (this.frame >= 1) return this.pointer ? false : SETTLE_DELAY_MS;
      this._applyCamera();
      const t0 = performance.now();
      await this.renderer.renderRaster(this.canvas.width, this.canvas.height);
      if (this.dead) return false;
      this.frame = 1;
      this.stats.draftMs = performance.now() - t0;
      this.stats.draftSize = [this.canvas.width, this.canvas.height];
      if (!this.isReady) {
        this.isReady = true;
        this.emit('ready', { ...this.stats });
      }
      return true;
    }

    if (this.phase === 'draft') {
      if (this.frame >= DRAFT_SAMPLES) {
        // Held still with the pointer down: wait for it, burning nothing.
        return this.pointer ? false : SETTLE_DELAY_MS;
      }
      const moving = !!(this.pointer || this.hand || this.stream);
      // While moving, each frame is MOVING_SAMPLES fresh samples, denoised. A
      // change made from outside (a tool, a colour, a joint) has no such
      // hurry: a few more go into the first frame it shows.
      const n = moving ? MOVING_SAMPLES : Math.min(DRAFT_BURST, DRAFT_SAMPLES - this.frame);
      // Sized for a moving frame whatever this one is, so letting go does not
      // drop to a smaller picture for the passes before the settle.
      if (this.frame === 0) this._setRenderSize(this._draftSize(MOVING_SAMPLES));
      this._applyCamera();
      const t0 = performance.now();
      let last;
      for (let i = 0; i < n; i++) last = this.renderer.render(++this.frame, i === n - 1);
      await last;
      if (this.dead) return false;
      const ms = (performance.now() - t0) / n;
      // The first pass a device ever runs pays for pipeline warm-up: it says
      // nothing about the steady cost, so it is not measured.
      if (this.passes++ > 0) {
        const per = ms / (this.renderSize[0] * this.renderSize[1]);
        // A hitch (a busy main thread, a throttled tab) must not shrink the picture for good.
        const seen = this.msPerPixel ? Math.min(per, this.msPerPixel * 2) : per;
        this.msPerPixel = this.msPerPixel ? this.msPerPixel * 0.7 + seen * 0.3 : seen;
      }
      this.stats.draftMs = ms;
      this.stats.draftSize = [...this.renderSize];
      this.stats.msPerPixel = this.msPerPixel;
      if (!this.isReady) {
        this.isReady = true;
        this.emit('ready', { ...this.stats });
      }
      return true;
    }

    if (this.phase === 'settle') {
      if (this.frame === 0) {
        if (this.motion) this.renderer.setMotion((this.motion = false));
        this._setRenderSize(this._fit(this._settlePixels()));
        this.batch = 1;
      }
      this._applyCamera();
      // Several passes a tick, shown once: the queue takes them back to
      // back, where one pass per animation frame would leave the GPU idle
      // most of the time.
      const n = Math.min(this.batch, SETTLE_SAMPLES - this.frame);
      const t0 = performance.now();
      let last;
      for (let i = 0; i < n; i++) {
        ++this.frame;
        // Under a raster frame the settle stays hidden: the refine replaces it.
        const show = i === n - 1 && this.frame > SETTLE_HIDDEN_PASSES && !this.raster;
        last = this.renderer.render(this.frame, show);
      }
      await last;
      const ms = performance.now() - t0;
      if (ms < SETTLE_TICK_MS * 0.6) this.batch = Math.min(this.batch + 1, 16);
      else if (ms > SETTLE_TICK_MS * 1.5) this.batch = Math.max(1, this.batch >> 1);
      if (this.dead || this.changed) return !this.dead;
      if (this.frame < SETTLE_SAMPLES) return true;
      this.phase = 'idle';
      this.stats.settleMs = performance.now() - this.settleStart;
      this.stats.settleSize = [...this.renderSize];
      this.stats.samples = this.frame;
      // The motion loop holds a pose until its picture is sharp, then a little longer.
      if (this.player?.settling) {
        this.player.settling = false;
        this.player.holdUntil = Math.min(this.player.holdUntil, performance.now() + HOLD_AFTER_SETTLE_MS);
      }
      this.emit('settled', { ...this.stats });
      // Refine when a bigger picture is affordable; otherwise go on adding
      // samples to this one, shown as they land.
      const size = this._fit(this._refinePixels());
      this.refineFresh = size[0] * size[1] > this.renderSize[0] * this.renderSize[1] * 1.2;
      if (this.refineFresh) {
        this._setRenderSize(size);
        this.frame = 0;
      }
      this.phase = 'refine';
      this.batch = 1;
      return true;
    }

    if (this.phase === 'refine') {
      this._applyCamera();
      const n = Math.min(this.batch, REFINE_SAMPLES - this.frame);
      const t0 = performance.now();
      let last;
      for (let i = 0; i < n; i++) {
        ++this.frame;
        // Hidden until it is no noisier than the settle it replaces.
        const show = i === n - 1 && (!this.refineFresh || this.frame >= REFINE_SHOWN_FROM);
        last = this.renderer.render(this.frame, show);
      }
      await last;
      const ms = performance.now() - t0;
      if (ms < SETTLE_TICK_MS * 0.6) this.batch = Math.min(this.batch + 1, 16);
      else if (ms > SETTLE_TICK_MS * 1.5) this.batch = Math.max(1, this.batch >> 1);
      if (this.dead || this.changed) return !this.dead;
      if (this.frame < REFINE_SAMPLES) return true;
      this.phase = 'idle';
      this.stats.samples = this.frame;
      this.stats.refineSize = [...this.renderSize];
      return false;
    }
    return false;
  }
}

/**
 * Trace `opts.scene` (the URL of a scene.json) into `canvas`.
 *
 * Rejects if WebGPU is missing, no device comes up, or the scene cannot be
 * loaded. After it resolves nothing throws: problems arrive as `error` events.
 */
export async function createViewer(canvas, opts = {}) {
  if (!canvas || !opts.scene) throw new Error('createViewer(canvas, { scene }) needs a canvas and a scene URL');
  await ensure();
  // One viewer per canvas: a second takes it over from the first.
  for (const old of [...live]) if (old.canvas === canvas) old._teardown();
  const v = new Viewer(canvas, opts);
  live.add(v);
  try {
    await v.load(opts.scene);
  } catch (e) {
    v._teardown();
    throw e;
  }
  return {
    setColorway: (id) => v.setColorway(id),
    setVariant: (id) => v.setVariant(id),
    setFinish: (material, value, colorway) => v.setFinish(material, value, colorway),
    getFinish: (material) => v.getFinish(material),
    setTool: (id, opts) => v.setTool(id, opts),
    loadScene: (url) => v.loadScene(url),
    setView: (az, el) => v.setView(az, el),
    setJoint: (name, degrees, opts) => v.setJoint(name, degrees, opts),
    setFit: (mode) => v.setFit(mode),
    setFitInset: (inset) => v.setFitInset(inset),
    getPose: (opts) => v.getPose(opts),
    play: (name) => v.play(name),
    setStudio: (theme) => v.setStudio(theme),
    toolScreen: () => v.toolScreen(),
    setBench: (on, opts) => v.setBench(on, opts),
    setScaleRef: (id, opts) => v.setScaleRef(id, opts),
    setReach: (radiusMm, opts) => v.setReach(radiusMm, opts),
    setFitScale: (value, scenes) => v.setFitScale(value, scenes),
    getFitScale: () => v.getFitScale(),
    setExplode: (t) => v.setExplode(t),
    getParts: () => v.getParts(),
    partScreen: (name) => v.partScreen(name),
    partDepth: (name) => v.partDepth(name),
    swapTool: (id, opts) => v.swapTool(id, opts),
    toolPose: (opts) => v.toolPose(opts),
    addArm: (id, url, opts) => v.addArm(id, url, opts),
    addBody: (id, url, opts) => v.addBody(id, url, opts),
    removeArm: (id) => v.removeArm(id),
    getArms: () => v.getArms(),
    placeArm: (id, place, opts) => v.placeArm(id, place, opts),
    bodyMount: (id, name) => v.bodyMount(id, name),
    solveTool: (position, opts) => v.solveTool(position, opts),
    moveTool: (position, opts) => v.moveTool(position, opts),
    placeProp: (id, place) => v.placeProp(id, place),
    propPose: (id) => v.propPose(id),
    loadProp: (id, url) => v.loadProp(id, url),
    grabProp: (id, opts) => v.grabProp(id, opts),
    releaseProp: () => v.releaseProp(),
    stop: () => v.stop(),
    resize: () => v.resize(),
    destroy: () => v.destroy(),
    on: (type, fn) => v.on(type, fn),
    /** Not part of the contract: what the loop measured, for demos and reports. */
    get stats() {
      return { ...v.stats, phase: v.phase, samples: v.frame, colorway: v.colorway, variant: v.variant, tool: v.tool, view: { ...v.view } };
    },
  };
}
