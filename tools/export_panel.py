#!/usr/bin/env python3
"""MAINTAINER tool: write the basket database back out as the seed (seed/panel/), in parts small enough for git.

  python tools/export_panel.py

Files: meta.json (dates, codes, names, universe, ST flags), models.json (every stored half-year model), panel.npz.NN and SHA256SUMS."""
import glob, hashlib, io, json, os, sys
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__))); sys.path.insert(0, os.path.join(ROOT, 'app'))
import combo_core as cc
np = cc.np
PART = 45 * 1024 * 1024
out = os.path.join(ROOT, 'seed', 'panel'); os.makedirs(out, exist_ok=True); c = cc.connect()
dates = [str(r[0]) for r in cc.q(c, 'select distinct date from daily order by date')]; st = cc.q(c, 'select code,name,active from stock order by code')
codes = [r[0] for r in st]; di = {d: i for i, d in enumerate(dates)}; ci = {x: i for i, x in enumerate(codes)}
k = cc.stream(c); k.execute('select date,code,close,pre_close,amount,adj_close,adj_open,src from daily order by date,code'); A = {n: [] for n in ('di', 'ci', 'close', 'pre_close', 'amount', 'adj_close', 'adj_open', 'src')}
while True:
    rows = k.fetchmany(500000)
    if not rows:
        break
    A['di'].append(np.array([di[str(r[0])] for r in rows], np.int32)); A['ci'].append(np.array([ci[r[1]] for r in rows], np.int32)); A['src'].append(np.array([ord(r[7] or 'r') for r in rows], np.uint8))
    for j, n in enumerate(('close', 'pre_close', 'amount', 'adj_close', 'adj_open')):
        A[n].append(np.array([np.nan if r[2 + j] is None else r[2 + j] for r in rows], float))
k.close(); A = {n: np.concatenate(v) for n, v in A.items()}; buf = io.BytesIO(); np.savez_compressed(buf, **A); b = buf.getvalue()
for f in glob.glob(os.path.join(out, 'panel.npz*')) + glob.glob(os.path.join(out, 'model.json')):
    os.remove(f)
sums = []
for i in range(0, len(b), PART):
    nm = f'panel.npz.{i // PART:02d}'; open(os.path.join(out, nm), 'wb').write(b[i:i + PART]); sums.append((hashlib.sha256(b[i:i + PART]).hexdigest(), nm))
sf = [(dates.index(str(d)), ci[x]) for d, x in cc.q(c, 'select date,code from st_flag order by date,code') if x in ci and str(d) in di]
meta = dict(dates=dates, codes=codes, names=[r[1] or '' for r in st], universe=[r[0] for r in st if r[2]], st_di=[a for a, _ in sf], st_ci=[b_ for _, b_ in sf])
mb = json.dumps(meta, ensure_ascii=False).encode('utf-8'); open(os.path.join(out, 'meta.json'), 'wb').write(mb); sums.append((hashlib.sha256(mb).hexdigest(), 'meta.json'))
models = [json.loads(r[0]) for r in cc.q(c, 'select body from model order by half')]; jb = json.dumps(models, ensure_ascii=False, indent=1).encode('utf-8'); open(os.path.join(out, 'models.json'), 'wb').write(jb); sums.append((hashlib.sha256(jb).hexdigest(), 'models.json'))
open(os.path.join(out, 'SHA256SUMS'), 'w', newline='\n').write(''.join(f'{h}  {n}\n' for h, n in sums))
print('rows', len(A['di']), dates[0], '..', dates[-1], '| stocks', len(codes), '| ST flags', len(sf), '| models', [m.get('half') for m in models], '| parts', len(sums) - 2, round(len(b) / 1e6, 1), 'MB')
