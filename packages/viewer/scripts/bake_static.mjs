#!/usr/bin/env node

/**
 * Bake a static body (no joints) for @vcad/viewer from a GLB: the scene an arm is mounted on with
 * `viewer.addBody` (see ../README.md, "More than one arm").
 *
 *   node packages/viewer/scripts/bake_static.mjs IN.glb OUT_DIR \
 *     [--loon PARTS.loon] [--drop REGEX] [--mounts MOUNTS.json] [--name NAME] [--bake PATH/TO/bake_instanced]
 *
 * - IN.glb: millimetres, Z up (what `vcad export` writes). Each node's mesh is taken with its node transform.
 * - --loon: the loon file the GLB was exported from. Its `[part "<name>" ... "<material>"]` and
 *   `[material "<name>" r g b metallic roughness]` give each node (named "<part>_i") its material, which
 *   `vcad export` does not carry into the GLB. Without it, the GLB's own materials are used.
 * - --drop: nodes whose name matches are left out (say the humanoid's own arms: `_(la|ra)_i$`).
 * - --mounts: { "<name>": { "origin": [x, y, z] mm, "rotation": 3 rows (arm base frame -> body), "pose": {...} } },
 *   copied into scene.json `mounts`, where `viewer.bodyMount` and `placeArm(id, { mount })` read them.
 * - --bake: the packer, `cargo build --release -p vcad-kernel-raytrace --features gpu --example bake_instanced`
 *   (default: target/release/examples/bake_instanced in this checkout).
 *
 * Writes OUT_DIR/{scene.json, nodes.bin.gz, triangles.bin.gz}: one link, one instance per material.
 */

import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../../..');
const args = process.argv.slice(2);
const flag = (name, dflt) => {
  const i = args.indexOf(name);
  if (i < 0) return dflt;
  const v = args[i + 1];
  args.splice(i, 2);
  return v;
};
const loonPath = flag('--loon');
const dropSrc = flag('--drop');
const dropRe = dropSrc ? new RegExp(dropSrc) : null;
const mountsPath = flag('--mounts');
const name = flag('--name', 'body');
const bake = flag('--bake', join(root, 'target/release/examples/bake_instanced'));
const [glbPath, outDir] = args;
if (!glbPath || !outDir) {
  console.error('usage: bake_static.mjs IN.glb OUT_DIR [--loon F] [--drop REGEX] [--mounts F] [--name N] [--bake BIN]');
  process.exit(2);
}

// ---- GLB
const buf = readFileSync(glbPath);
const ab = buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength);
const dv = new DataView(ab);
if (dv.getUint32(0, true) !== 0x46546c67) throw new Error(`${glbPath}: not a GLB`);
let doc = null;
let bin = null;
for (let at = 12; at < ab.byteLength; ) {
  const len = dv.getUint32(at, true);
  const type = dv.getUint32(at + 4, true);
  if (type === 0x4e4f534a) doc = JSON.parse(new TextDecoder().decode(new Uint8Array(ab, at + 8, len)));
  else if (type === 0x004e4942) bin = ab.slice(at + 8, at + 8 + len);
  at += 8 + len;
}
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
const unit = (v) => {
  const l = Math.hypot(v[0], v[1], v[2]) || 1;
  return [v[0] / l, v[1] / l, v[2] / l];
};

// ---- materials: the loon's (by part name) or the GLB's
const loon = loonPath ? readFileSync(loonPath, 'utf8') : null;
const loonMats = new Map();
const partMat = new Map();
if (loon) {
  for (const m of loon.matchAll(/\[material "([^"]+)"((?:\s+[-\d.eE]+)+)\]/g)) loonMats.set(m[1], m[2].trim().split(/\s+/).map(Number));
  for (const m of loon.matchAll(/\[part "([^"]+)"[^\n]*"([^"]+)"\]/g)) partMat.set(m[1], m[2]);
}
const matNames = [];
const matRows = [];
const matIndex = (key, row) => {
  let k = matNames.indexOf(key);
  if (k < 0) {
    k = matNames.length;
    matNames.push(key);
    matRows.push(row);
  }
  return k;
};
const glbRow = (mi) => {
  const m = doc.materials?.[mi];
  const pbr = m?.pbrMetallicRoughness ?? {};
  const [r, g, b] = pbr.baseColorFactor ?? [0.6, 0.6, 0.6];
  return [r, g, b, pbr.metallicFactor ?? 0, pbr.roughnessFactor ?? 0.5, 0, 0, 0];
};
const loonRow = (key) => {
  const v = loonMats.get(key) ?? loonMats.get(key.replace(/^cx:/, ''));
  if (!v) return [0.5, 0.5, 0.5, 0, 0.5, 0, 0, 0];
  const [r, g, b, metallic = 0, roughness = 0.5] = v;
  return [r, g, b, metallic, roughness, 0, 0, 0];
};

// ---- triangles per material: 18 f32 each (corners, then a shading normal per corner)
const groups = new Map(); // material index -> number[]
let kept = 0;
let dropped = 0;
const walk = (k, parent) => {
  const nd = doc.nodes[k];
  const m = mul4(parent, local(nd));
  const nm = nd.name ?? `node${k}`;
  if (nd.mesh != null) {
    if (dropRe && dropRe.test(nm)) dropped++;
    else {
      kept++;
      const part = nm.replace(/_i$/, '');
      for (const prim of doc.meshes[nd.mesh].primitives) {
        if ((prim.mode ?? 4) !== 4) continue;
        const key = loon ? (partMat.get(part) ?? 'unknown') : `glb${prim.material ?? -1}`;
        const mi = matIndex(key, loon ? loonRow(key) : glbRow(prim.material));
        const P = access(prim.attributes.POSITION);
        const N = prim.attributes.NORMAL != null ? access(prim.attributes.NORMAL) : null;
        const I = prim.indices != null ? access(prim.indices) : (i) => i;
        const count = prim.indices != null ? doc.accessors[prim.indices].count : doc.accessors[prim.attributes.POSITION].count;
        const out = groups.get(mi) ?? [];
        groups.set(mi, out);
        for (let t = 0; t + 2 < count; t += 3) {
          const c = [0, 1, 2].map((e) => xf(m, P(I(t + e)), 1));
          const e1 = [c[1][0] - c[0][0], c[1][1] - c[0][1], c[1][2] - c[0][2]];
          const e2 = [c[2][0] - c[0][0], c[2][1] - c[0][1], c[2][2] - c[0][2]];
          const flat = unit([e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2], e1[0] * e2[1] - e1[1] * e2[0]]);
          if (!Number.isFinite(flat[0]) || (flat[0] === 0 && flat[1] === 0 && flat[2] === 0)) continue;
          const n = [0, 1, 2].map((e) => (N ? unit(xf(m, N(I(t + e)), 0)) : flat));
          out.push(...c[0], ...c[1], ...c[2], ...n[0], ...n[1], ...n[2]);
        }
      }
    }
  }
  for (const ch of nd.children ?? []) walk(ch, m);
};
const ident = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
for (const k of doc.scenes?.[doc.scene ?? 0]?.nodes ?? doc.nodes.map((_, i) => i)) walk(k, ident);
console.log(`[bake_static] ${kept} meshes kept, ${dropped} dropped, ${matNames.length} materials`);

// ---- pack
const work = mkdtempSync(join(tmpdir(), 'vcad-bake-static-'));
let parts = '';
const instNames = [];
for (const [mi, soup] of groups) {
  if (!soup.length) continue;
  const inst = `${name}-${matNames[mi].replace(/[^\w-]/g, '_')}`;
  instNames.push(inst);
  writeFileSync(join(work, `${inst}.tri`), Buffer.from(new Float32Array(soup).buffer));
  parts += `instance ${inst}\nmesh ${inst}.tri ${mi}\n`;
}
writeFileSync(join(work, 'parts.txt'), parts);
const r = spawnSync(bake, [work], { encoding: 'utf8' });
if (r.status !== 0) {
  console.error(r.stdout, r.stderr);
  process.exit(1);
}
const layout = readFileSync(join(work, 'layout.txt'), 'utf8').trim().split('\n').map((l) => {
  const w = l.split(/\s+/);
  const at = (k) => w.indexOf(k);
  return {
    name: w[1],
    root: Number(w[at('root') + 1]),
    triangles: Number(w[at('tris') + 2]),
    bounds: [w.slice(at('lo') + 1, at('lo') + 4).map(Number), w.slice(at('hi') + 1, at('hi') + 4).map(Number)],
  };
});
const shuffle = (bytes, stride) => {
  const n = bytes.length / stride;
  const out = Buffer.alloc(bytes.length);
  for (let b = 0; b < stride; b++) for (let i = 0; i < n; i++) out[b * n + i] = bytes[i * stride + b];
  return out;
};
mkdirSync(outDir, { recursive: true });
const slab = (file, stride) => {
  const bytes = readFileSync(join(work, file));
  const gz = gzipSync(shuffle(bytes, stride), { level: 9 });
  writeFileSync(join(outDir, `${file}.gz`), gz);
  return { url: `${file}.gz`, bytes: bytes.length, stride, filter: 'shuffle', wire: gz.length, capacity: bytes.length };
};
const nodes = slab('nodes.bin', 48);
const triangles = slab('triangles.bin', 64);
rmSync(work, { recursive: true, force: true });

const lo = [Infinity, Infinity, Infinity];
const hi = [-Infinity, -Infinity, -Infinity];
for (const l of layout) for (let k = 0; k < 3; k++) (lo[k] = Math.min(lo[k], l.bounds[0][k])), (hi[k] = Math.max(hi[k], l.bounds[1][k]));
const centre = lo.map((v, k) => (v + hi[k]) / 2);
const diag = Math.hypot(hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]);
const scene = {
  format: 'vcad-viewer-scene',
  version: 1,
  name,
  units: 'mm',
  source: { glb: glbPath.split('/').pop(), loon: loonPath?.split('/').pop() ?? null, dropped: dropSrc ?? null },
  slabs: { nodes, triangles },
  links: [{ name, origin: [0, 0, 0] }],
  joints: [],
  instances: layout.map((l) => ({ name: l.name, link: 0, root: l.root, bounds: l.bounds, triangles: l.triangles })),
  materials: matNames,
  colorways: { default: matRows },
  defaultColorway: 'default',
  tools: {},
  mounts: mountsPath ? JSON.parse(readFileSync(mountsPath, 'utf8')) : {},
  camera: { target: centre, distance: diag * 1.4, fov: 34, aspect: 1.2, azimuth: -35, elevation: 12, elevationRange: [0, 70] },
  look: { theme: 1, background: 0, ground: true, maxDepth: 6, fireflyClamp: 12 },
};
writeFileSync(join(outDir, 'scene.json'), JSON.stringify(scene, null, 1));
console.log(`[bake_static] ${outDir}: ${layout.length} instances, nodes ${nodes.wire} B, triangles ${triangles.wire} B on the wire`);
