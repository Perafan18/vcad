"""Re-pack an already-baked lymb scene with each motor can as its own instance, as bake_lymb.py now does at bake
time (split_motors), for scenes baked before it did. Needs the packer (target/release/examples/bake_instanced).
usage: uv run --with numpy --with scipy python packages/viewer/bake/resplit_actuators.py SRC_SCENE_DIR OUT_DIR"""
import json, gzip, os, sys, shutil, subprocess, importlib.util, numpy as np
HERE = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..', '..'))
spec = importlib.util.spec_from_file_location('b', HERE + '/packages/viewer/bake/bake_lymb.py'); b = importlib.util.module_from_spec(spec); spec.loader.exec_module(b)
src, out = sys.argv[1], sys.argv[2]
m = json.load(open(os.path.join(src, 'scene.json')))
assert not any('actuator' in n for n in m['instances']), 'already split'

def unshuf(path, stride):
    raw = gzip.open(path).read()
    return np.frombuffer(raw, np.uint8).reshape(stride, -1).T.copy()

def oct_dec(bits):
    x = ((bits & 0xFFFF).astype(np.uint16).view(np.int16)).astype(np.float32) / 32767
    y = (((bits >> 16) & 0xFFFF).astype(np.uint16).view(np.int16)).astype(np.float32) / 32767
    z = 1 - abs(x) - abs(y); t = np.maximum(-z, 0)
    x = x + np.where(x >= 0, -t, t); y = y + np.where(y >= 0, -t, t)
    n = np.stack([x, y, z], 1); return n / np.linalg.norm(n, axis=1, keepdims=True)

def soups(a):
    u = a.view(np.uint32).reshape(-1, 16); f = a.view(np.float32).reshape(-1, 16)
    P = f[:, [0, 1, 2, 4, 5, 6, 8, 9, 10]]
    N = np.concatenate([oct_dec(u[:, 3]), oct_dec(u[:, 7]), oct_dec(u[:, 11])], 1)
    return np.concatenate([P, N], 1).astype(np.float32), u[:, 12], u[:, 13]

base = unshuf(os.path.join(src, m['slabs']['triangles']['url']), 64)
S, MAT, INST = soups(base)
tool_tris = {}
for t, e in (m.get('tools') or {}).items():
    s, mt, ins = soups(unshuf(os.path.join(src, e['triangles']['url']), 64))
    tool_tris[t] = (s, mt, ins)
names = [l['name'] for l in m['links']]
links = [dict(name=l['name'], parent=names[l['parent']] if l['parent'] is not None else None, joint=l.get('joint'), origin=l['origin']) for l in m['links']]
ai = m['materials'].index('actuator')
# group triangles by base instance name
order, parts = [], {}
def add(name, link, tool, s, mt):
    if name not in parts:
        order.append(name); parts[name] = dict(name=name, link=link, meshes={}, **({'tool': tool} if tool is not ... else {}))
    for k in np.unique(mt):
        parts[name]['meshes'].setdefault(int(k), []).append(s[mt == k])
for i, n in enumerate(m['instances']):
    nm = n['name'].split('#')[0]
    if n.get('tool', ...) is not ... and n['tool'] is not None:
        s, mt, ins = tool_tris[n['tool']]; sel = ins == i
    else:
        sel = INST == i; s, mt = S, MAT
    add(nm, n['link'], n.get('tool', ...), s[sel], mt[sel])
motors = []
for nm in order:
    p = parts[nm]
    if p['link'] is None or 'tool' in p or ai not in p['meshes']: continue
    keep = []
    for act, sp in b.split_motors(np.concatenate(p['meshes'].pop(ai)), links, names[p['link']], m['actuators']):
        if act is None: keep.append(sp)
        else: motors.append(dict(name='%s-%s' % (nm, act.split()[0]), link=p['link'], actuator=act, meshes={ai: [sp]}))
    if keep: p['meshes'][ai] = keep
first_extra = next(k for k, nm in enumerate(order) if parts[nm]['link'] is None or 'tool' in parts[nm])
insts = [parts[nm] for nm in order[:first_extra]] + motors + [parts[nm] for nm in order[first_extra:]]
work = out + '.pack'; shutil.rmtree(work, ignore_errors=True); os.makedirs(work)
lines = []
for inst in insts:
    lines.append('instance %s' % inst['name'])
    for k, (mi, v) in enumerate(inst['meshes'].items()):
        fn = '%s-%d.tri' % (inst['name'], k); np.concatenate(v).astype('<f4').tofile(os.path.join(work, fn)); lines.append('mesh %s %d' % (fn, mi))
open(os.path.join(work, 'parts.txt'), 'w').write('\n'.join(lines) + '\n')
r = subprocess.run([HERE + '/target/release/examples/bake_instanced', work], capture_output=True, text=True)
if r.returncode: sys.exit(r.stderr[-2000:])
layout = []
for ln in open(os.path.join(work, 'layout.txt')):
    t = ln.split()
    layout.append(dict(name=t[1], root=int(t[3]), nodes=(int(t[5]), int(t[6])), tris=(int(t[8]), int(t[9])), lo=[float(v) for v in t[11:14]], hi=[float(v) for v in t[15:18]]))
by = {i['name']: i for i in insts}
insts = [by[l['name'].split('#')[0]] for l in layout]
n_base = next((k for k, i in enumerate(insts) if 'tool' in i and i['tool'] is not None), len(insts))
nodes = open(os.path.join(work, 'nodes.bin'), 'rb').read(); tris = open(os.path.join(work, 'triangles.bin'), 'rb').read()
shutil.rmtree(out, ignore_errors=True); os.makedirs(os.path.join(out, 'tools'))
NB, TB = 48, 64
cutn = layout[n_base]['nodes'][0] * NB if n_base < len(layout) else len(nodes)
cutt = layout[n_base]['tris'][0] * TB if n_base < len(layout) else len(tris)
for key, raw, stride, cut in (('nodes', nodes, NB, cutn), ('triangles', tris, TB, cutt)):
    e = b.write_slab(os.path.join(out, key + '.bin.gz'), raw[:cut], stride); e.update(url=key + '.bin.gz', capacity=len(raw)); m['slabs'][key] = e
for t in (m.get('tools') or {}):
    lays = [l for i, l in zip(insts, layout) if i.get('tool') == t]; entry = {}
    for key, raw, stride, k in (('nodes', nodes, NB, 'nodes'), ('triangles', tris, TB, 'tris')):
        f0, end = lays[0][k][0], lays[-1][k][0] + lays[-1][k][1]
        fn = 'tools/%s.%s.bin.gz' % (t, key); e = b.write_slab(os.path.join(out, fn), raw[f0 * stride:end * stride], stride); e.update(url=fn, offset=f0 * stride); entry[key] = e
    m['tools'][t] = entry
io = []
for inst, lay in zip(insts, layout):
    e = dict(name=lay['name'], link=inst['link'], root=lay['root'], bounds=[lay['lo'], lay['hi']], triangles=lay['tris'][1])
    if 'tool' in inst: e['tool'] = inst['tool']
    if 'actuator' in inst: e['actuator'] = inst['actuator']
    io.append(e)
m['instances'] = io
json.dump(m, open(os.path.join(out, 'scene.json'), 'w'), separators=(',', ':'))
shutil.rmtree(work)
print(out, [(i['name'], i.get('actuator')) for i in io])
