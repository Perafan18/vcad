"""Bake the Lymb arms into scenes @vcad/viewer loads (see ../README.md, "Baking").

    uv run -q --with numpy --with scipy --with trimesh --with manifold3d --with fast-simplification --with rtree \\
        python packages/viewer/bake/bake_lymb.py OUT [--only pro mini] [--work DIR] [--ar-only]

OUT gets pro/ and mini/, each a scene.json with its slabs beside it and one pair of chunks per tool:

    OUT/pro/scene.json  nodes.bin.gz  triangles.bin.gz
    OUT/pro/tools/knub.nodes.bin.gz  knub.triangles.bin.gz  gryp.nodes.bin.gz  gryp.triangles.bin.gz
    OUT/mini/tools/knub.*  gryp-mini.*
    OUT/<arm>/ar/<colourway>.glb      phone AR (see AR); --ar-only bakes just these (no gryp, no packer)

What it does, per arm:
  1. Asks the arm's own generator (rose: arm/rose_fork.py + skin_v10.py, read-only, run from a copy) for the arm at
     q = 0 split into rigid links, the FK table, and the joint ranges; and the tool generators (arm/tool/gen_chuk.py
     for the chuk and the knub, gryp4.py for the gryp and gryp mini), placed on the J7 output face in the tool link's frame.
  2. Tessellates every part with `vcad export` (GLB, one mesh per root, so each keeps its material).
  3. Welds each mesh and gives every corner a crease-angle shading normal.
  4. Packs one BLAS per link, plus the desk, the bare flange and each tool, with vcad-kernel-raytrace's
     `bake_instanced` example, and cuts the tool BLASes off the end of both slabs into their own files.
  5. Byte-shuffles and gzips the slabs, and writes scene.json.

Inputs (override with env): LYMB_ARM_DIR, LYMB_TOOL_DIR, LYMB_GRYP_DIR (rose checkouts), VCAD (the vcad CLI), BAKE_INSTANCED (the
packer); the last two default to this repo's target/release. Nothing is written outside OUT and --work.
"""
import gzip
import hashlib
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, '..', '..', '..'))
ARM = os.environ.get('LYMB_ARM_DIR', os.path.expanduser('~/Developer/rose/.claude/worktrees/lymb-mini/arm'))
TOOL = os.environ.get('LYMB_TOOL_DIR', os.path.expanduser('~/Developer/rose/.claude/worktrees/gryp-nub/arm/tool'))
# gryp D "wrist" (gryp4.py): Cam's pick for the gryp's look, 2026-12-16. The chuk still comes from TOOL.
GRYP = os.environ.get('LYMB_GRYP_DIR', os.path.expanduser('~/Developer/rose/.claude/worktrees/gryp-beauty-618404/arm/tool'))
VCAD = os.environ.get('VCAD', os.path.join(REPO, 'target', 'release', 'vcad'))
PACKER = os.environ.get('BAKE_INSTANCED', os.path.join(REPO, 'target', 'release', 'examples', 'bake_instanced'))

# name: (ROSE_ARM, or {env var: value} for the arm's generator (ROSE_ARM among them), colourways, gen_chuk --arm,
#        {tool id: knub ball diameter, or (gryp4 size, mm between the fingertips)})
ARMS = {
    'pro': ('v10', ('black', 'white'), 'rs00', {'knub': 72, 'gryp': ('gryp', 80.0)}),
    'mini': ('lymb-mini', ('black', 'white'), 'el05', {'knub': 64, 'gryp-mini': ('mini', 50.0)}),
    # lymb max (rose 954d659): the Pro's v10 kinematics with the twin J2, kit frame (its 51 mm tube follows), the
    # wrist an RS02 proxy; the Pro's chuk and gryp, a 84 mm knub.
    'max': (dict(ROSE_ARM='v10', ROSE_ARM_TWIN_SH='1', LYMB_SKIN='plastic'), ('black',), 'rs00',
            {'knub': 84, 'gryp': ('gryp', 80.0)}),
}
# Phone AR ("see it on your desk": <model-viewer>, iOS Quick Look, Android Scene Viewer): one GLB per arm and sold
# colourway, OUT/<arm>/ar/<colourway>.glb. Metres, Y up, the pedestal's foot on the ground at the origin, the arm in
# the scene's home pose (POSE, the viewer's rest) with AR_TOOL on the chuk. Colourways here need not be the scene's:
# any the skin generator knows (LYMB_CW) bakes. A new arm: its ARMS entry, then its sold colourways here.
AR = {'pro': ('black', 'white'), 'mini': ('black', 'white'), 'max': ('black',)}
AR_TOOL = 'knub'
# The pose the arm is shown in: render_v10.DESK_POSES['ready'] (read from the arm's code at bake time).
POSE = 'ready'
# Desk slab, mm, top at z = 0 (the pedestal's foot stands on it): render_v10.scene_desk2's.
DESK = ((-330.0, -420.0, -30.0), (570.0, 420.0, 0.0))
DESK_MATERIAL = ('desk', [0.032, 0.03, 0.028, 0.0, 0.5])     # a dark stage (the stills' desk is 0.80 0.79 0.76, 0.62)
# Matte black for the black shells (Cam, 2026-12-17): the generator's 0.071 / 0.55 read as charcoal on the page.
# The gryp's shell is black in every colourway; the joints follow the skin (white on the white colourway, Cam).
MATTE_BLACK = [0.025, 0.025, 0.027, 0.0, 0.8]
# White moulded plastic (Cam, 2026-12-17): real white ABS/PC sits near 0.8, a touch warm, satin (the generator's
# 0.925 / 0.55 read as chalk).
WHITE_PLASTIC = [0.80, 0.79, 0.77, 0.0, 0.3]
# name: (material, colourways it applies in, None for every one)
OVERRIDES = {'skin': [(MATTE_BLACK, {'black'}), (WHITE_PLASTIC, {'white'})],
             'joint': [(MATTE_BLACK, {'black'}), (WHITE_PLASTIC, {'white'})],
             'drum': [(WHITE_PLASTIC, {'white'})], 'puck': [(WHITE_PLASTIC, {'white'})],   # the base, white too
             'tool_g_shell': [(MATTE_BLACK, None)],
             'insert': [(MATTE_BLACK, {'black'})]}
# Parts given a material of their own, so a colourway override on the shared one leaves them be: the fork's slot
# inserts are `joint` in the arm, but stay dark on the white colourway (they start as the arm's own `joint` value).
RENAME = {'ls_insert_': ('joint', 'insert')}
# Surface grain, the viewer's raster tier (a material row's eighth float, 1 = the shader's full grain). None on
# the arm: the shells are vapour-smoothed MJF PA12, no visible texture; the drums turned and anodised, not blasted
# (lymb's finish table, LYMB-SKIN-DFM.md, 2026-12-18; Cam: "bead blasted isn't right"). Only raw prints are
# grained, and their 0.1 mm grain is below a pixel here.
GRAIN = {}
# Turned finish (a negative eighth float, its size the anisotropy): the drums and their caps are turned 6061, anodised,
# ~0.1 mm pitch, barely there, only drawing the highlight out across the turning (lymb). Metal drums only: on the
# white colourway the drum is white plastic.
TURNED = {'drum': 1.0}
# Comparison variants, baked as extra colourways "<colourway>~<variant>" when listed: b = cap rings in the accent
# orange (now the default), split = satin drums, bead-blast links/base, one colour.
VARIANTS = ()           # none baked now: Cam picked accent B + single finish (2026-12-18); was ('b', 'split', 'b+split')
SPLIT_SATIN_MATS = ('drum', 'joint')       # the puck-J* drums are `drum`; the joint faces `joint`
SPLIT_SATIN = 0.22                         # drum roughness: satin, below the single finish's (white 0.3 -> 0.22,
                                           # black 0.8 -> 0.45: never more than 0.35 glossier)
SPLIT_MATTE = 0.6                          # roughness floor for bead-blast skin (black stays at its 0.8)
# Decimation: a root denser than THIN_OVER triangles is reduced as far as its sampled deviation from the original
# stays under THIN_TOL mm (the skin generator's merged shells came out at ~0.5 mm edges: 112k triangles for the
# turret cover alone). Off with LYMB_THIN=0.
THIN = os.environ.get('LYMB_THIN', '1') != '0'
THIN_OVER = 6000
THIN_TOL = 0.05
THIN_STEPS = (0.95, 0.92, 0.9, 0.85, 0.8, 0.7, 0.6, 0.5)
CHUK_FACE = -6.0                           # gen_chuk's interface plane (-T_AD), where a tool's chuk plate top sits
GRID = 128.0                               # positions snap to 1/128 mm
CREASE_DEG = 38.0                          # corners sharper than this stay sharp
# One camera for every arm, so switching scenes keeps the picture comparable: it looks at the centre of the Pro's
# ready-pose bounds (with the gryp on) from far enough to leave room round it on a 6:5 canvas.
CAMERA = dict(target=[150.0, -40.0, 185.0], distance=1180.0, fov=34.0, aspect=1.2,
              azimuth=-35.0, elevation=20.0, elevationRange=[4.0, 70.0])
# A dark stage: one big box overhead, a rim from behind the arm's far side (where no flat cap mirrors it at
# the camera). Radiance is linear; the rectangles are {center, u, v} half-extents in mm, lit side u x v.
LOOK = dict(
    theme=0, background=1, ground=False, maxDepth=6, fireflyClamp=12.0,
    environment=dict(zenith=[0.008, 0.008, 0.009], horizon=[0.035, 0.034, 0.032], ground=[0.012, 0.012, 0.011], intensity=1.0),
    lights=[
        dict(center=[-100.0, -250.0, 1500.0], u=[650.0, 0.0, 0.0], v=[0.0, -650.0, 0.0], emission=[6.0, 5.85, 5.7]),
        dict(center=[900.0, 1100.0, 800.0], u=[-400.0, 330.0, 0.0], v=[0.0, 0.0, 350.0], emission=[3.2, 3.3, 3.4]),
        # a cooler kicker from behind-left: it draws the black arm's far edge out of the dark backdrop
        dict(center=[-700.0, 900.0, 700.0], u=[259.0, 234.5, 0.0], v=[76.5, -84.3, 279.9], emission=[2.4, 2.5, 2.7]),
    ],
)


def log(*a):
    print(*a, flush=True)


# ---------------------------------------------------------------- child: runs inside the arm's own python modules
def child(spec):
    """Emit one arm at q = 0, split into rigid links. Prints JSON. Runs with ROSE_ARM etc. set, cwd = the copy."""
    sys.path.insert(0, spec['src'])
    import render_v10 as R
    import rose_fork as F
    import scenarios as SC
    import skin_clash as C
    import skin_v10 as S
    out = spec['out']
    at = (0.0, 0.0, F.PED_H if F.PEDESTAL else 0.0)      # the pedestal's foot on z = 0
    names = [l[0] for l in F.LINKS]
    mats = {}
    for block in (SC.PHOTO_MATERIALS, F.MATERIALS, S.SKIN_MATS):   # earlier definitions win, as in the stills' loon
        for m in re.finditer(r'\[material "([^"]+)" ([-\d.eE ]+)\]', block):
            mats.setdefault(m.group(1), [float(v) for v in m.group(2).split()])
    links, parts = [], []
    for name, joint, parent, axis, o in F.LINKS:
        others = set(n for n in names if n != name) | {'cable'}
        skip = others | ({('tool', 'sheet'), ('tool', 'nub')} if name == 'tool' else set())
        src = S.frag({}, at=at, prefix='l', outdir=out, skin=True, skip=skip, stl_tag='skin')
        for a, b in SC.PHOTO_RENAME.items():
            src = src.replace(a, b)
        fn = '%s.loon' % name
        open(os.path.join(out, fn), 'w').write(src)
        parts.append(dict(name=name, link=name, loon=fn))
        fixed = joint is None or (F.NO_J5 and joint == 'J5_fore_roll')
        links.append(dict(name=name, joint=None if fixed else joint, parent=parent, axis=None if fixed else list(axis),
                          origin=[(c + a) * 1e3 for c, a in zip(o, at)]))
    # The bare flange: the two prims a mounted tool replaces (the chuk adapter bolts on in their place).
    keep = {('tool', 'sheet'), ('tool', 'nub')}
    drop = set(n for n in names if n != 'tool') | {('tool', p[1]) for p in F.build() if p[0] == 'tool' and ('tool', p[1]) not in keep}
    src = F.world_loon({}, at=at, prefix='b', header=False, skip=drop, cable=False)
    src = src.replace('"sheet"]', '"sheet_dark"]').replace('"nub"]', '"sheet_dark"]')   # the 6061 blank, anodized like its plate
    open(os.path.join(out, 'bare.loon'), 'w').write(src)
    parts.append(dict(name='bare', link='tool', loon='bare.loon', tool=None))

    # Joint ranges, each joint alone: the contiguous range round 0 the skin allows (skin_clash.ranges(), which
    # only prints), inside the structure's (skin_clash.LIM).
    skin = S.skin_meshes()
    ranges = {}
    for j, (lo, hi, _) in C.LIM.items():
        rel = [(a, b) for a, b in C.itertools.combinations(skin, 2) if a[1] != b[1] and j in C.chain(a[1], b[1])]

        def ok(d):
            T = F.fk({j: math.radians(d)})
            return all((C.posed(a[2], a[1], T) ^ C.posed(b[2], b[1], T)).volume() <= 1.0 for a, b in rel)
        a_ = 0
        while a_ - 5 >= lo and ok(a_ - 5):
            a_ -= 5
        b_ = 0
        while b_ + 5 <= hi and ok(b_ + 5):
            b_ += 5
        ranges[j] = [a_, b_]
    if spec['soft']:       # the controller's own table (soft_limits.RANGES, written for this arm): never wider than it
        import soft_limits as L
        ranges = {j: [max(r[0], L.RANGES[j][0]), min(r[1], L.RANGES[j][1])] for j, r in ranges.items()}
    pose = dict(R.DESK_POSES[spec['pose']])
    # The J7 output face centre in the tool link's rest frame (m): where the chuk's z = 0 sits.
    mount = [F.stations()['xt'] + at[0], at[1], F.Z_SH + at[2]]
    # The motor at each joint (rose_fork's J<n>M, the same dict as RS04 etc.), named for the page's labels. EDU05 is
    # RobStride's EduLite 05, sold as EL05.
    motors = {id(v): k.replace('EDU', 'EL') for k, v in vars(F).items() if re.fullmatch(r'(RS|EDU)\d\d', k) and isinstance(v, dict)}
    actuators = []
    for l in links:
        n = re.match(r'J(\d+)', l['joint'] or '')
        model = motors.get(id(getattr(F, 'J%sM' % n.group(1), None))) if n else None
        if model:
            actuators.append(dict(name='J%s %s' % (n.group(1), model), joint=l['joint'], model=model))
    json.dump(dict(links=links, parts=parts, materials=mats, ranges=ranges, pose=pose, mount=mount, at=list(at),
                   actuators=actuators), sys.stdout)


def run_child(src, env, spec):
    r = subprocess.run([sys.executable, '-B', os.path.abspath(__file__), '--child', json.dumps(spec)],
                       env=dict(os.environ, PYTHONDONTWRITEBYTECODE='1', **env), capture_output=True, text=True, cwd=src)
    if r.returncode:
        raise SystemExit(r.stderr[-4000:])
    return json.loads(r.stdout[r.stdout.index('{'):])


# ---------------------------------------------------------------- tools: [assembly] loon -> placed let/root
def _match(s, i):
    d = 0
    for j in range(i, len(s)):
        if s[j] == '[':
            d += 1
        elif s[j] == ']':
            d -= 1
            if d == 0:
                return j + 1
    raise ValueError('unbalanced loon')


def parse_assembly(src):
    """-> (materials {name: [r g b metallic roughness]}, parts [(name, solid, material)], joints)."""
    mats = {m.group(1): [float(v) for v in m.group(2).split()]
            for m in re.finditer(r'\[material "([^"]+)" ([-\d.eE ]+)\]', src)}
    parts, i = [], 0
    while True:
        i = src.find('[part "', i)
        if i < 0:
            break
        e = _match(src, i)
        body = src[i + 1:e - 1]
        name = re.match(r'part "([^"]+)" ', body).group(1)
        k = body.index('[')
        ke = _match(body, k)
        parts.append((name, body[k:ke], re.search(r'"([^"]+)"\s*$', body[ke:]).group(1)))
        i = e
    joints = []
    for m in re.finditer(r'\[(fixed|revolute|prismatic)-joint ([^\]]*)\]', src):
        t = re.findall(r'"[^"]*"|[-\d.eE]+', m.group(2))
        joints.append((m.group(1), [x.strip('"') if x.startswith('"') else float(x) for x in t]))
    return mats, parts, joints


def gen(script, *args):
    """Run a tool generator with stdout captured (its build.sh is not run: that writes into the checkout)."""
    r = subprocess.run([sys.executable, '-B', os.path.join(TOOL, script)] + [str(a) for a in args],
                       capture_output=True, text=True, cwd=os.environ.get('TMPDIR', '/tmp'),
                       env=dict(os.environ, PYTHONDONTWRITEBYTECODE='1'))
    if r.returncode:
        raise SystemExit(r.stderr[-2000:])
    return r.stdout


def posed_parts(src, state):
    """Flatten an assembly: each part's solid wrapped in its joint chain's transform (assembly frame, mm).
    The joints here only translate, except a revolute (the gryp's pinion)."""
    mats, parts, joints = parse_assembly(src)
    up = {}
    for kind, t in joints:
        if kind == 'fixed':        # name parent px py pz child cx cy cz
            par, p, ch, c = t[1], t[2:5], t[5], t[6:9]
            up[ch] = (par, [p[k] - c[k] for k in range(3)], None)
        else:                      # name ax ay az lo hi parent px py pz child cx cy cz
            name, ax, par, p, ch, c = t[0], t[1:4], t[6], t[7:10], t[10], t[11:14]
            q = state.get(name, 0.0)
            if kind == 'prismatic':
                up[ch] = (par, [p[k] - c[k] + ax[k] * q for k in range(3)], None)
            else:
                up[ch] = (par, [p[k] - c[k] for k in range(3)], [a * q for a in ax])
    out = []
    for name, solid, mat in parts:
        off, n, body = [0.0, 0.0, 0.0], name, solid
        while n in up:
            par, d, rot = up[n]
            if rot and n == name:
                body = '[rotate %.4f %.4f %.4f %s]' % (rot[0], rot[1], rot[2], body)
            off = [off[k] + d[k] for k in range(3)]
            n = par
        if any(abs(v) > 1e-9 for v in off):
            body = '[translate %.4f %.4f %.4f %s]' % (off[0], off[1], off[2], body)
        out.append((name, body, mat))
    return mats, out


def csg_mesh(solid):
    """Evaluate a loon CSG solid (cylinder / cube / sphere / translate / rotate-about-z / union / difference) with
    manifold. [difference A B] is B - A. For the knub ball only: its sphere-shell boolean stalls vcad's kernel."""
    import numpy as np
    from manifold3d import Manifold
    tk = re.findall(r'\[|\]|[^\s\[\]]+', solid)
    pos = [0]

    def ev():
        assert tk[pos[0]] == '['
        op = tk[pos[0] + 1]
        pos[0] += 2
        nums = []
        while tk[pos[0]] not in '[]':
            nums.append(float(tk[pos[0]]))
            pos[0] += 1
        kids = []
        while tk[pos[0]] == '[':
            kids.append(ev())
        pos[0] += 1
        if op == 'cylinder':
            return Manifold.cylinder(nums[1], nums[0], nums[0], 96)
        if op == 'cube':
            return Manifold.cube(nums)
        if op == 'sphere':
            return Manifold.sphere(nums[0], 128)
        if op == 'translate':
            return kids[0].translate(nums)
        if op == 'rotate':
            return kids[0].rotate(nums[:3])      # degrees, X then Y then Z: loon's rotate_xyz order
        if op == 'union':
            return kids[0] + kids[1]
        if op == 'difference':
            return kids[1] - kids[0]
        raise ValueError(op)
    m = ev().to_mesh()
    return np.asarray(m.vert_properties)[:, :3].astype(float), np.asarray(m.tri_verts)


# chuk frame -> tool link: X -> +z, Y -> +y, Z -> -x (tools hang chuk -Z, out along the arm). Row-major.
MOUNT_R = ((0.0, 0.0, -1.0), (0.0, 1.0, 0.0), (1.0, 0.0, 0.0))


GRYP4 = """
import sys
import numpy   # before the path insert: that folder's numbers.py shadows the stdlib module numpy needs
sys.path.insert(0, sys.argv[1])
import gryp3, gryp4
g = gryp4.Gryp4(sys.argv[2], float(sys.argv[3]), detail=False)      # detail=False, as gryp's own renders: no teeth
z = %r - g.seat()
print(gryp3.MATS)
print(';; jaw %%r %%r' %% (g.q, g.TRAVEL))     # half the opening as posed, and its most
print(g.loon(sys.argv[4], prefix='g', tag='bake-' + sys.argv[2], t=(0.0, 0.0, z), skip=('chuk_tool_plate',),
             place=lambda b: '[translate 0 0 %%.4f %%s]' %% (z, b)))
""" % CHUK_FACE


def gryp4_parts(size, opening, work):
    """gryp4, posed open, its chuk plate top on the chuk's interface plane. Its shell, jaws and pads are meshes, which
    it writes as STLs into `work` (the loon imports them by name). Its own plain chuk plate gives way to gen_chuk's."""
    r = subprocess.run([sys.executable, '-B', '-c', GRYP4, GRYP, size, str(opening), work], capture_output=True, text=True,
                       cwd=work, env=dict(os.environ, PYTHONDONTWRITEBYTECODE='1'))
    if r.returncode:
        raise SystemExit(r.stderr[-2000:])
    src = r.stdout
    mats = {m.group(1): [float(v) for v in m.group(2).split()]
            for m in re.finditer(r'\[material "([^"]+)" ([-\d.eE ]+)\]', src)}
    lets, i = {}, 0
    while True:
        i = src.find('[let ', i)
        if i < 0:
            break
        e = _match(src, i)
        key, rest = src[i + 5:e - 1].split(' ', 1)
        lets[key] = rest.strip()
        i = e
    items = [(key[2:], lets[key], mat) for key, mat in re.findall(r'\[root (\S+) "([^"]+)"\]', src)]
    q, travel = (float(v) for v in re.search(r';; jaw (\S+) (\S+)', src).groups())
    return mats, items, dict(q=q, travel=travel)


def tool_parts(tool, spec, chuk_arm, work):
    """The chuk + tool in the chuk frame (mm). -> (materials, [(name, loon solid, material)], jaw or None), jaw the
    gryp's opening as posed (gryp4_parts)."""
    if not isinstance(spec, tuple):
        return posed_parts(gen('gen_chuk.py', '--arm', chuk_arm, '--tool', '--locked', '--knub', spec), {}) + (None,)
    mats, items = posed_parts(gen('gen_chuk.py', '--arm', chuk_arm, '--tool', '--locked'), {})
    m, ps, jaw = gryp4_parts(spec[0], spec[1], work)
    mats.update(m)
    return mats, items + ps, jaw


# The gryp's moving parts, one set per side (gryp4: each translates along its X by -q on the l side, +q on the r):
# baked as instances of their own so the viewer can open and close the jaws.
JAW_PART = re.compile(r'(rack|carrier|finger|jaw|pad)_([lr])$')


# ---------------------------------------------------------------- meshes
def export_glb(loon_path):
    """vcad export -> {root name: (V mm (n,3), F (m,3))}."""
    import trimesh
    glb = loon_path[:-5] + '.glb'
    r = subprocess.run([VCAD, 'export', loon_path, glb], capture_output=True, text=True, cwd=os.path.dirname(loon_path))
    if r.returncode or not os.path.exists(glb):
        raise SystemExit('vcad export %s failed:\n%s' % (loon_path, (r.stderr or r.stdout)[-3000:]))
    scene = trimesh.load(glb, process=False)
    import numpy as np
    out = {}
    for node in scene.graph.nodes_geometry:      # a node is named for its root; their order is not the roots'
        T, g = scene.graph[node]
        m = scene.geometry[g]
        V = np.asarray(m.vertices, dtype=np.float64)
        out[node] = (V @ T[:3, :3].T + T[:3, 3], np.asarray(m.faces))
    return out


def thin(V, F, label=''):
    """Quadric decimation, as far as THIN_STEPS goes with the max distance from 20k points sampled on the original
    surface to the result under THIN_TOL mm. Small or already-lean meshes come back unchanged."""
    if not THIN or len(F) <= THIN_OVER:
        return V, F
    import numpy as np
    import trimesh
    import fast_simplification as fs
    m = trimesh.Trimesh(V, F, process=True)            # welded: quadric collapse needs shared vertices
    pts = m.sample(20000)
    for r in THIN_STEPS:
        if len(m.faces) * (1 - r) < 1000:
            continue
        V2, F2 = fs.simplify(m.vertices.astype(np.float32), m.faces.astype(np.int32), target_reduction=r)
        _, dist, _ = trimesh.proximity.closest_point(trimesh.Trimesh(V2, F2, process=False), pts)
        if dist.max() <= THIN_TOL:
            log('    thin %-16s %7d -> %6d triangles, max dev %.3f mm' % (label, len(F), len(F2), dist.max()))
            return np.asarray(V2, np.float64), np.asarray(F2)
    return V, F


def split_motors(soup_, links, link_name, actuators):
    """Split a link's motor-can soup ('actuator' material) into one soup per actuator: each connected piece goes to
    the nearest joint origin among the link's own joint and its children's (the joints whose motors it can hold).
    -> [(actuator name, soup)]; pieces with no named actuator near them stay with the link (key None)."""
    import numpy as np
    by_joint = {a['joint']: a['name'] for a in actuators}
    cands = [(l['joint'], np.array(l['origin'])) for l in links
             if l.get('joint') in by_joint and (l['name'] == link_name or l['parent'] == link_name)]
    if not cands or not len(soup_):
        return [(None, soup_)]
    P = soup_[:, :9].reshape(-1, 3, 3)
    # Connected pieces: triangles sharing a corner (welded at 1 um).
    _, weld = np.unique(np.round(P.reshape(-1, 3) * 1e3).astype(np.int64), axis=0, return_inverse=True)
    weld = weld.reshape(-1, 3)
    parent = list(range(int(weld.max()) + 1))

    def find(x):
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x
    for a, b, c in weld:
        ra, rb, rc = find(a), find(b), find(c)
        parent[rb] = ra
        parent[find(rc)] = ra
    piece = np.array([find(a) for a in weld[:, 0]])
    out = {}
    for pc in np.unique(piece):
        sel = piece == pc
        c = P[sel].reshape(-1, 3).mean(0)
        j = min(cands, key=lambda jc: np.linalg.norm(c - jc[1]))[0]
        out.setdefault(by_joint[j], []).append(soup_[sel])
    return [(k, np.concatenate(v)) for k, v in out.items()]


def soup(V, F, crease_deg=CREASE_DEG):
    """Triangle soup with a shading normal per corner: (n, 18) float32, nine position floats then nine normal.
    Vertices are welded by position first; a corner's normal is the angle-weighted mean of the faces round its
    vertex that lie within `crease_deg` of its own face, so curved skins shade smooth and plate edges stay sharp."""
    import numpy as np
    from scipy import sparse
    P = np.round(V[F] * GRID) / GRID      # low mantissa bits cleared: far smaller on the wire
    fn = np.cross(P[:, 1] - P[:, 0], P[:, 2] - P[:, 0])
    a2 = np.linalg.norm(fn, axis=1)
    keep = a2 > 1e-9
    P, fn, a2, F = P[keep], fn[keep], a2[keep], F[keep]
    n = len(P)
    if n == 0:
        return np.zeros((0, 18), np.float32)
    fn /= a2[:, None]
    _, weld = np.unique(np.round(P.reshape(-1, 3) * 1e3).astype(np.int64), axis=0, return_inverse=True)
    weld = weld.reshape(-1)                                  # corner -> welded vertex
    e = [P[:, (k + 1) % 3] - P[:, k] for k in range(3)]
    ang = np.empty((n, 3))
    for k in range(3):
        u, w = e[k], -e[(k + 2) % 3]
        c = np.einsum('ij,ij->i', u, w) / (np.linalg.norm(u, axis=1) * np.linalg.norm(w, axis=1) + 1e-30)
        ang[:, k] = np.arccos(np.clip(c, -1.0, 1.0))
    ang = ang.reshape(-1)
    corners = np.arange(3 * n)
    inc = sparse.csr_matrix((np.ones(3 * n, np.float32), (corners, weld)), shape=(3 * n, int(weld.max()) + 1))
    pairs = (inc @ inc.T).tocoo()                            # corners sharing a welded vertex
    i, j = pairs.row, pairs.col
    fi, fj = i // 3, j // 3
    ok = np.einsum('ij,ij->i', fn[fi], fn[fj]) >= math.cos(math.radians(crease_deg))
    N = np.zeros((3 * n, 3))
    np.add.at(N, i[ok], fn[fj[ok]] * ang[j[ok], None])
    ln = np.linalg.norm(N, axis=1)
    flat = np.repeat(fn, 3, axis=0)
    N = np.where(ln[:, None] > 1e-9, N / np.maximum(ln, 1e-30)[:, None], flat)
    return np.concatenate([P.reshape(n, 9), N.reshape(n, 9)], axis=1).astype(np.float32)


def box_soup(lo, hi):
    import numpy as np
    c = lambda i: [(hi if i >> k & 1 else lo)[k] for k in range(3)]
    quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]]
    V = np.array([c(i) for i in range(8)], dtype=np.float64)
    F = np.array([[q[a], q[b], q[d]] for q in quads for a, b, d in ((0, 1, 2), (0, 2, 3))])
    return soup(V, F)


# ---------------------------------------------------------------- slabs
def shuffle(raw, stride):
    """Byte-plane transpose: byte b of every record together. Float records gzip far better this way."""
    import numpy as np
    return np.frombuffer(raw, np.uint8).reshape(-1, stride).T.tobytes()


def write_slab(path, raw, stride):
    data = gzip.compress(shuffle(raw, stride), 9, mtime=0)
    open(path, 'wb').write(data)
    return dict(url=None, bytes=len(raw), stride=stride, filter='shuffle', wire=len(data))


def fk(links, q):
    """The viewer's Kinematics.fk: each joint turns its link about its rest-pose axis through its rest-pose origin
    (mm), parent first. q: {link index: radians}. -> [(R 3x3, t 3)] per link, world frame."""
    import numpy as np
    out = []
    for i, l in enumerate(links):
        R, t = np.eye(3), np.zeros(3)
        a = np.array(l['axis'] or (0.0, 0.0, 0.0), float)
        if np.linalg.norm(a) and q.get(i):
            x, y, z = a / np.linalg.norm(a)
            s, c = math.sin(q[i]), math.cos(q[i])
            k = 1 - c
            R = np.array([[c + x * x * k, x * y * k - z * s, x * z * k + y * s],
                          [y * x * k + z * s, c + y * y * k, y * z * k - x * s],
                          [z * x * k - y * s, z * y * k + x * s, c + z * z * k]])
            o = np.array(l['origin'], float)
            t = o - R @ o
        if l['parent'] is not None:
            Rp, tp = out[l['parent']]
            R, t = Rp @ R, Rp @ t + tp
        out.append((R, t))
    return out


# Z-up mm -> glTF's Y-up metres: (x, y, z) -> (x, z, -y), a rotation (no mirror, so winding holds).
GLTF_R = ((1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, -1.0, 0.0))


def write_glb(path, prims, materials, name):
    """prims: [(soup (n, 18) float32 in glTF metres, material index)]; materials: [(name, row)] with the scene's
    row layout [r g b metallic roughness clearcoat clearcoat_roughness finish] (linear). Plain glTF 2.0: indexed
    float positions and normals (16-bit indices), metallic-roughness PBR, clearcoat as an optional extension. No compression."""
    import numpy as np
    bin_, views, accs, gprims = bytearray(), [], [], []

    def view(arr, target):
        while len(bin_) % 4:
            bin_.append(0)
        views.append(dict(buffer=0, byteOffset=len(bin_), byteLength=arr.nbytes, target=target))
        bin_.extend(arr.tobytes())
        return len(views) - 1
    def indexed(s):
        """Weld a soup's corners into (V (k, 6), uint16 indices), split into as many pieces as keep k < 65536:
        16-bit indices take a third off the file against 32-bit, still plain glTF."""
        corners = s.reshape(-1, 2, 3, 3).transpose(0, 2, 1, 3).reshape(-1, 6)    # per corner: position, normal
        V, idx = np.unique(corners, axis=0, return_inverse=True)
        if len(V) < 65536:
            return [(V, idx.reshape(-1).astype('<u2'))]
        h = len(s) // 2
        return indexed(s[:h]) + indexed(s[h:])
    for V, I, mi in [(V, I, mi) for s, mi in prims for V, I in indexed(s)]:
        P, N = np.ascontiguousarray(V[:, :3], '<f4'), V[:, 3:]
        N = np.ascontiguousarray(N / np.maximum(np.linalg.norm(N, axis=1), 1e-12)[:, None], '<f4')
        a = len(accs)
        accs.append(dict(bufferView=view(P, 34962), componentType=5126, count=len(P), type='VEC3',
                         min=P.min(0).tolist(), max=P.max(0).tolist()))
        accs.append(dict(bufferView=view(N, 34962), componentType=5126, count=len(N), type='VEC3'))
        accs.append(dict(bufferView=view(I, 34963), componentType=5123,
                         count=len(I), type='SCALAR'))
        gprims.append(dict(attributes=dict(POSITION=a, NORMAL=a + 1), indices=a + 2, material=mi, mode=4))
    mats, used = [], set()
    for mname, r in materials:
        m = dict(name=mname, pbrMetallicRoughness=dict(baseColorFactor=[r[0], r[1], r[2], 1.0],
                                                      metallicFactor=r[3], roughnessFactor=r[4]))
        if len(r) > 5 and r[5] > 0:
            m['extensions'] = dict(KHR_materials_clearcoat=dict(clearcoatFactor=r[5], clearcoatRoughnessFactor=r[6]))
            used.add('KHR_materials_clearcoat')
        mats.append(m)
    doc = dict(asset=dict(version='2.0', generator='vcad bake_lymb.py'), scene=0, scenes=[dict(nodes=[0])],
               nodes=[dict(name=name, mesh=0)], meshes=[dict(name=name, primitives=gprims)], materials=mats,
               accessors=accs, bufferViews=views, buffers=[dict(byteLength=len(bin_))])
    if used:
        doc['extensionsUsed'] = sorted(used)          # never required: a viewer without it draws the base layer
    js = json.dumps(doc, separators=(',', ':')).encode()
    js += b' ' * (-len(js) % 4)
    while len(bin_) % 4:
        bin_.append(0)
    with open(path, 'wb') as f:
        f.write(struct.pack('<III', 0x46546C67, 2, 12 + 8 + len(js) + 8 + len(bin_)))
        f.write(struct.pack('<II', len(js), 0x4E4F534A) + js)
        f.write(struct.pack('<II', len(bin_), 0x004E4942) + bytes(bin_))


def bake_ar(name, out, info, instances, mat_names, table_for):
    """OUT/<arm>/ar/<colourway>.glb: the links and AR_TOOL posed in the home pose, the desk and bare flange left out."""
    import numpy as np
    links = info['links']
    idx = {l['name']: i for i, l in enumerate(links)}
    q = {}
    for i, l in enumerate(links):
        if l['joint']:
            lo, hi = info['ranges'].get(l['joint'], (-1e9, 1e9))
            q[i] = math.radians(min(max(float(info['pose'].get(l['joint'], 0.0)), lo), hi))
    T = fk([dict(axis=l['axis'], origin=l['origin'], parent=idx[l['parent']] if l['parent'] else None) for l in links], q)
    G = np.array(GLTF_R)
    groups = {}
    for inst in instances:
        if inst['link'] is None or inst.get('tool', AR_TOOL) != AR_TOOL:     # the desk; the bare flange, other tools
            continue
        R, t = T[idx[inst['link']]]
        for s, mi in inst['meshes']:
            P = s[:, :9].reshape(-1, 3).astype(np.float64) @ R.T + t
            N = s[:, 9:].reshape(-1, 3).astype(np.float64) @ R.T
            tri = P.reshape(-1, 3, 3)
            vol = np.einsum('ij,ij->i', tri[:, 0], np.cross(tri[:, 1], tri[:, 2])).sum() / 6e9   # litres
            if vol < 0:
                log('[%s] ar: %s material %s encloses %.4f L (inside out?)' % (name, inst['name'], mat_names[mi], vol))
            P, N = P @ G.T * 1e-3, N @ G.T
            groups.setdefault(mi, []).append(np.concatenate([P.reshape(-1, 9), N.reshape(-1, 9)], axis=1))
    prims = [(np.concatenate(v).astype(np.float32), mi) for mi, v in sorted(groups.items())]
    used = [mi for _, mi in prims]
    prims = [(s, used.index(mi)) for s, mi in prims]
    allP = np.concatenate([s[:, :9].reshape(-1, 3) for s, _ in prims])
    lo, hi = allP.min(0), allP.max(0)
    log('[%s] ar: %d triangles, %.0f x %.0f x %.0f mm (x, depth, height), lowest point %+.2f mm'
        % (name, sum(len(s) for s, _ in prims), (hi[0] - lo[0]) * 1e3, (hi[2] - lo[2]) * 1e3, (hi[1] - lo[1]) * 1e3, lo[1] * 1e3))
    d = os.path.join(out, 'ar')
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    for cw in AR[name]:
        t = table_for(cw)
        p = os.path.join(d, '%s.glb' % cw)
        write_glb(p, prims, [(mat_names[mi], t[mat_names[mi]]) for mi in used], 'lymb-%s-%s' % (name, cw))
        log('[%s] ar: %s %.2f MB' % (name, p, os.path.getsize(p) / 1e6))


def bake(name, out_root, work_root, ar_only=False):
    import numpy as np
    arm_env, colourways, chuk_arm, tools = ARMS[name]
    arm_env = dict(ROSE_ARM=arm_env) if isinstance(arm_env, str) else dict(arm_env)
    rose_arm = arm_env['ROSE_ARM']
    if ar_only:      # only the tool AR shows: no gryp generator, no packer
        tools = {k: v for k, v in tools.items() if k == AR_TOOL}
    work = os.path.join(work_root, name)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    # The arm's generator, from a copy: importing it must not write into the checkout it is read from.
    src = os.path.join(work_root, 'src', 'arm')
    if not os.path.isdir(src):
        for d in (ARM, os.path.join(ARM, '..', 'sizing')):     # arm/ imports ../sizing
            dst = os.path.join(work_root, 'src', os.path.basename(d))
            os.makedirs(dst)
            for f in os.listdir(d):
                if os.path.isfile(os.path.join(d, f)) and not f.endswith(('.png', '.jpg', '.webp', '.mp4', '.glb', '.stl')):
                    shutil.copy(os.path.join(d, f), dst)
    env = dict({'ROSE_ARM_TOOL': 'nub', 'ROSE_ARM_BARE': '0'}, **arm_env)
    spec = dict(src=src, out=work, pose=POSE, soft=rose_arm == 'v10')
    info = run_child(src, dict(env, LYMB_CW=colourways[0]), spec)
    log('[%s] links: %s' % (name, ' '.join(l['name'] for l in info['links'])))
    log('[%s] ranges: %s' % (name, info['ranges']))

    # Materials: one table per colourway, same names in the same order.
    tables = {colourways[0]: info['materials']}
    for cw in [c for c in colourways + AR.get(name, ()) if c != colourways[0]]:
        if cw in tables:
            continue
        tables[cw] = run_child(src, dict(env, LYMB_CW=cw), dict(spec, out=os.path.join(work, 'cw-' + cw)))['materials']
    mat_names = []

    def mat_index(m):
        if m not in mat_names:
            mat_names.append(m)
        return mat_names.index(m)

    # ---- geometry: one instance per link, then the desk, the bare flange, and each tool
    instances = []      # dict(name, link, tool?, actuator?, meshes=[(soup, material index)])
    motors = []         # the motor cans, packed after the links
    for part in info['parts']:
        loon_path = os.path.join(work, part['loon'])
        text = open(loon_path).read()
        roots = re.findall(r'\[root (\S+) "([^"]+)"\]', text)
        if not roots:          # a link with nothing of its own (the tool link, once its flange is its own instance)
            continue
        meshes = export_glb(loon_path)
        if sorted(meshes) != sorted(r for r, _ in roots):
            raise SystemExit('%s: meshes %s for roots %s' % (part['loon'], sorted(meshes), sorted(r for r, _ in roots)))
        groups = {}
        for root, mat in roots:
            mat = next((new for pre, (old, new) in RENAME.items() if root.startswith(pre) and mat == old), mat)
            groups.setdefault(mat, []).append(soup(*thin(*meshes[root], label=root)))
        # Motor cans ride as instances of their own, so the exploded view can slide each out of its link.
        cans = {}
        if 'actuator' in groups and 'tool' not in part:
            keep = []
            for act, sp in split_motors(np.concatenate(groups.pop('actuator')), info['links'], part['link'],
                                        info.get('actuators', [])):
                if act is None:
                    keep.append(sp)
                else:
                    cans[act] = sp
            if keep:
                groups['actuator'] = keep
        inst = dict(name=part['name'], link=part['link'], meshes=[(np.concatenate(v), mat_index(m)) for m, v in groups.items()])
        if 'tool' in part:
            inst['tool'] = part['tool']
        instances.append(inst)
        for act, sp in cans.items():
            motors.append(dict(name='%s-%s' % (part['name'], act.split()[0]), link=part['link'], actuator=act,
                               meshes=[(sp, mat_index('actuator'))]))
        log('[%s] %-7s %7d triangles  %s' % (name, part['name'], sum(len(s) for s, _ in inst['meshes']), ' '.join(sorted(groups))))
    bare = instances.pop()
    instances.extend(motors)
    desk_mat = mat_index(DESK_MATERIAL[0])
    instances.append(dict(name='desk', link=None, meshes=[(box_soup(*DESK), desk_mat)]))
    instances.append(bare)
    n_base = len(instances)

    Rm = np.array(MOUNT_R)
    tm = np.array(info['mount']) * 1e3
    tool_mats = {}
    jaws = {}           # tool id -> its jaw joint (manifest tools[id].jaw)
    for tool, spec_t in tools.items():
        mats, items, jaw = tool_parts(tool, spec_t, chuk_arm, work)
        tool_mats.update({'tool_' + k: v for k, v in mats.items()})
        lets, roots, groups = [], [], {}
        side_groups = {'l': {}, 'r': {}}      # the jaws' parts, when the tool has jaws
        pads = {}
        for pname, body, mat in items:
            if pname == 'knub_ball':
                V, F = csg_mesh(body)
                groups.setdefault('tool_' + mat, []).append(soup(V @ Rm.T + tm, F))
                continue
            lets.append('[let t_%s %s]' % (pname, body))
            roots.append((pname, 'tool_' + mat))
        loon_path = os.path.join(work, 'tool-%s.loon' % tool)
        open(loon_path, 'w').write('\n'.join('[material "%s" 0.5 0.5 0.5 0.0 0.5]' % m for m in sorted(set(m for _, m in roots))) + '\n'
                                   + '\n'.join(lets) + '\n' + '\n'.join('[root t_%s "%s"]' % r for r in roots) + '\n')
        meshes = export_glb(loon_path)
        if sorted(meshes) != sorted('t_' + r for r, _ in roots):
            raise SystemExit('tool %s: meshes %s for roots %s' % (tool, sorted(meshes), sorted(r for r, _ in roots)))
        for pname, mat in roots:
            V, F = meshes['t_' + pname]
            V = V @ Rm.T + tm                                             # chuk frame -> tool link's rest frame
            side = JAW_PART.match(pname) if jaw else None
            if side and side.group(1) == 'pad':
                pads[side.group(2)] = (V.min(0), V.max(0))
            (side_groups[side.group(2)] if side else groups).setdefault(mat, []).append(soup(V, F))
        instances.append(dict(name='tool-' + tool, link='tool', tool=tool,
                              meshes=[(np.concatenate(v), mat_index(m)) for m, v in groups.items()]))
        log('[%s] tool %-5s %7d triangles  %s' % (name, tool, sum(len(s) for s, _ in instances[-1]['meshes']), ' '.join(sorted(groups))))
        if jaw:
            # The jaw joint, in the tool link's rest frame: gryp X (the jaws' travel) is MOUNT_R's first column. Its
            # value is the gap between the pads' faces (mm), which is what closes on a part.
            axis = Rm[:, 0]
            (ll, lh), (rl, rh) = pads['l'], pads['r']
            lo_l, hi_r = float(lh @ axis), float(rl @ axis)                # l moves -axis, r +axis as it opens
            gap = hi_r - lo_l
            grip = (lh + rl) / 2                                         # between the pads' inner faces, mid height
            grip = [(float(ll[k]) + float(rh[k])) / 2 if abs(axis[k]) < 0.5 else float(grip[k]) for k in range(3)]
            jaws[tool] = dict(name='jaw', axis=[float(v) for v in axis], value=round(gap, 3),
                              range=[round(gap - 2 * jaw['q'], 3), round(gap + 2 * (jaw['travel'] - jaw['q']), 3)],
                              grip=[round(v, 3) for v in grip])
            for sd, sign in (('l', -1), ('r', 1)):
                instances.append(dict(name='tool-%s-jaw_%s' % (tool, sd), link='tool', tool=tool, jaw=sign,
                                      meshes=[(np.concatenate(v), mat_index(m)) for m, v in side_groups[sd].items()]))
            log('[%s] tool %-5s jaw: pads %.1f mm apart (range %s), grip at %s'
                % (name, tool, gap, jaws[tool]['range'], jaws[tool]['grip']))

    def table(cw):
        t = dict(tables[cw])
        t.update(tool_mats)
        t[DESK_MATERIAL[0]] = DESK_MATERIAL[1]
        for old, new in RENAME.values():
            if old in t:
                t[new] = t[old]
        for m, rules in OVERRIDES.items():
            for value, ways in rules:
                if m in t and (ways is None or cw in ways):
                    t[m] = value
        if 'capring' in t and 'accent' in t:   # every drum cap ringed in the accent orange (Cam's pick, round 3: B)
            t['capring'] = t['accent']
        return t

    out = os.path.join(out_root, name)
    if ar_only:
        os.makedirs(out, exist_ok=True)
        bake_ar(name, out, info, instances, mat_names, table)
        return None

    # ---- pack
    pack = os.path.join(work, 'pack')
    os.makedirs(pack)
    lines = []
    for inst in instances:
        lines.append('instance %s' % inst['name'])
        for k, (s, mi) in enumerate(inst['meshes']):
            fn = '%s-%d.tri' % (inst['name'], k)
            s.astype('<f4').tofile(os.path.join(pack, fn))
            lines.append('mesh %s %d' % (fn, mi))
    open(os.path.join(pack, 'parts.txt'), 'w').write('\n'.join(lines) + '\n')
    r = subprocess.run([PACKER, pack], capture_output=True, text=True)
    if r.returncode:
        raise SystemExit('bake_instanced failed:\n' + (r.stderr or r.stdout)[-3000:])
    layout = []
    for ln in open(os.path.join(pack, 'layout.txt')):
        t = ln.split()
        layout.append(dict(name=t[1], root=int(t[3]), nodes=(int(t[5]), int(t[6])), tris=(int(t[8]), int(t[9])),
                           lo=[float(v) for v in t[11:14]], hi=[float(v) for v in t[15:18]]))
    # The packer splits a BLAS that came out too deep into several ("fore", "fore#1"): one instance each.
    by_name = {i['name']: i for i in instances}
    instances = [by_name[l['name'].split('#')[0]] for l in layout]
    n_base = next((k for k, i in enumerate(instances) if i.get('tool')), len(instances))
    nodes = open(os.path.join(pack, 'nodes.bin'), 'rb').read()
    tris = open(os.path.join(pack, 'triangles.bin'), 'rb').read()

    # ---- write
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(os.path.join(out, 'tools'))
    NB, TB = 48, 64
    base_nodes = layout[n_base]['nodes'][0] * NB if n_base < len(layout) else len(nodes)
    base_tris = layout[n_base]['tris'][0] * TB if n_base < len(layout) else len(tris)
    slabs = {}
    for key, raw, stride, cut, total in (('nodes', nodes, NB, base_nodes, len(nodes)), ('triangles', tris, TB, base_tris, len(tris))):
        e = write_slab(os.path.join(out, key + '.bin.gz'), raw[:cut], stride)
        e.update(url=key + '.bin.gz', capacity=total)
        slabs[key] = e
    tools_out = {}
    for t in tools:
        lays = [l for i, l in zip(instances, layout) if i.get('tool') == t]
        entry = {}
        for key, raw, stride in (('nodes', nodes, NB), ('triangles', tris, TB)):
            k = 'nodes' if key == 'nodes' else 'tris'
            first, end = lays[0][k][0], lays[-1][k][0] + lays[-1][k][1]
            fn = 'tools/%s.%s.bin.gz' % (t, key)
            e = write_slab(os.path.join(out, fn), raw[first * stride:end * stride], stride)
            e.update(url=fn, offset=first * stride)
            entry[key] = e
        if t in jaws:
            entry['jaw'] = jaws[t]
        tools_out[t] = entry

    link_names = [l['name'] for l in info['links']]
    links = []
    for l in info['links']:
        rng = info['ranges'].get(l['joint']) if l['joint'] else None
        e = dict(name=l['name'], parent=link_names.index(l['parent']) if l['parent'] else None, origin=l['origin'])
        if l['joint']:
            e.update(joint=l['joint'], axis=l['axis'], range=rng)
        links.append(e)
    joints = [dict(name=l['joint'], link=i, range=l['range'], value=float(info['pose'].get(l['joint'], 0.0)))
              for i, l in enumerate(links) if l.get('joint')]
    for j in joints:
        j['value'] = min(max(j['value'], j['range'][0]), j['range'][1])
    inst_out = []
    for inst, lay in zip(instances, layout):
        e = dict(name=lay['name'], link=link_names.index(inst['link']) if inst['link'] else None, root=lay['root'],
                 bounds=[lay['lo'], lay['hi']], triangles=lay['tris'][1])
        if 'tool' in inst:
            e['tool'] = inst['tool']
        if 'actuator' in inst:
            e['actuator'] = inst['actuator']
        if 'jaw' in inst:
            e['jaw'] = inst['jaw']
        inst_out.append(e)

    def row(t):
        out = []
        for m in mat_names:
            r = [round(v, 4) for v in t[m]][:7]
            r += [0.0] * (7 - len(r))
            finish = GRAIN.get(m, 0.0)
            if m in TURNED and r[3] >= 0.3:
                finish = -TURNED[m]
            out.append(r + [finish])
        return out

    def variant(t, v):
        """Comparison variants (Cam, round 3): accent B rings every drum cap in the accent orange; the split finish
        makes the drums satin and the links/base bead-blast, all one colour (the skin's)."""
        t = dict(t)
        if 'b' in v and 'capring' in t and 'accent' in t:
            t['capring'] = t['accent']
        if 'split' in v and 'skin' in t:
            rgb, rough = t['skin'][:3], t['skin'][4]
            t['skin'] = rgb + [0.0, max(rough, SPLIT_MATTE)] + t['skin'][5:]
            for m in SPLIT_SATIN_MATS:
                if m in t:
                    t[m] = rgb + [0.0, max(SPLIT_SATIN, rough - 0.35)] + t[m][5:]
        return t

    ways = {}
    for cw in colourways:
        t = table(cw)
        ways[cw] = row(t)
        for v in VARIANTS:
            ways[cw + '~' + v] = row(variant(t, v.split('+')))

    def git(path):
        r = subprocess.run(['git', '-C', path, 'rev-parse', '--short', 'HEAD'], capture_output=True, text=True)
        return r.stdout.strip() or None
    manifest = dict(
        format='vcad-viewer-scene', version=1, name='lymb-' + name, units='mm',
        source=dict(arm=git(ARM), tools=git(TOOL), gryp=git(GRYP), vcad=git(REPO), rose_arm=rose_arm, pose=POSE,
                    **({'env': arm_env} if len(arm_env) > 1 else {})),
        slabs=slabs, links=links, joints=joints, instances=inst_out,
        materials=mat_names, colorways=ways, defaultColorway=colourways[0], variants=list(VARIANTS),
        tools=tools_out, actuators=info.get('actuators', []),
        mount=dict(link=link_names.index('tool'), origin=[round(v, 4) for v in tm], rotation=[list(r) for r in MOUNT_R]),
        camera=CAMERA, look=LOOK,
    )
    json.dump(manifest, open(os.path.join(out, 'scene.json'), 'w'), separators=(',', ':'))
    if name in AR:
        bake_ar(name, out, info, list(by_name.values()), mat_names, table)
    return manifest


def report(out_root, name, manifest):
    out = os.path.join(out_root, name)
    size = lambda p: os.path.getsize(os.path.join(out, p))
    arm = size('scene.json') + size('nodes.bin.gz') + size('triangles.bin.gz')
    tri = sum(i['triangles'] for i in manifest['instances'] if 'tool' not in i or i['tool'] is None)
    raw = manifest['slabs']['nodes']['bytes'] + manifest['slabs']['triangles']['bytes']
    log('[%s] arm: %d triangles, %.2f MB resident, %.2f MB on the wire (scene.json %d + nodes %d + triangles %d)'
        % (name, tri, raw / 1e6, arm / 1e6, size('scene.json'), size('nodes.bin.gz'), size('triangles.bin.gz')))
    for t, e in manifest['tools'].items():
        w = size(e['nodes']['url']) + size(e['triangles']['url'])
        log('[%s] tool %s: %d triangles, %.0f KB on the wire' % (name, t, e['triangles']['bytes'] // 64, w / 1e3))


def main():
    a = sys.argv[1:]
    if a and a[0] == '--child':
        return child(json.loads(a[1]))
    if not a:
        raise SystemExit(__doc__)
    out_root = os.path.abspath(a[0])
    opt = lambda k, d: a[a.index(k) + 1] if k in a else d
    work_root = os.path.abspath(opt('--work', os.path.join(out_root, '.work')))
    names = [n for n in (a[a.index('--only') + 1:] if '--only' in a else list(ARMS)) if n in ARMS]
    ar_only = '--ar-only' in a
    for tool in (VCAD,) if ar_only else (VCAD, PACKER):
        if not os.path.exists(tool):
            raise SystemExit('%s is missing: cargo build --release -p vcad --bin vcad && cargo build --release '
                             '-p vcad-kernel-raytrace --features gpu --example bake_instanced' % tool)
    os.makedirs(work_root, exist_ok=True)
    shutil.rmtree(os.path.join(work_root, 'src'), ignore_errors=True)   # a reused --work must not keep an older arm
    done = {n: bake(n, out_root, work_root, ar_only) for n in names}
    for n, m in done.items():
        if m:
            report(out_root, n, m)


if __name__ == '__main__':
    main()
