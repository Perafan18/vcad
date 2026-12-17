"""Emit the lymb v10 arm at q=0, one loon per rigid link, plus links.json (FK table, mm)."""
import json, os, sys
HERE = os.path.expanduser('~/Developer/rose/arm')
sys.path.insert(0, HERE)
import rose_fork as F
import skin_v10 as S
out = sys.argv[1]
names = [l[0] for l in F.LINKS]
table = []
for name, joint, parent, axis, o in F.LINKS:
    skip = set(n for n in names if n != name) | {'cable'}
    src = S.frag({}, at=(0.0, 0.0, 0.0), prefix='l', outdir=out, skin=True, skip=skip, stl_tag='skin')
    src = F.MATERIALS + '\n' + src + S.SKIN_MATS
    open(os.path.join(out, '%s.loon' % name), 'w').write(src)
    table.append(dict(name=name, joint=joint, parent=parent, axis=axis, origin_mm=[c * 1e3 for c in o],
                      roots=src.count('[root ')))
json.dump(table, open(os.path.join(out, 'links.json'), 'w'), indent=1)
print(json.dumps(table, indent=1))
