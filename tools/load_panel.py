#!/usr/bin/env python3
"""One-time load of the stock panel into the basket database (SQLite file by default, MySQL when DB_BACKEND=mysql).

  python tools/load_panel.py [DIR]     DIR defaults to seed/panel and holds meta.json, models.json and panel.npz or its parts panel.npz.00, .01, ...

Nothing is loaded when the daily table already has rows. Takes one to three minutes for about 13.5 million rows."""
import io, json, os, sys, time, glob
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'app'))
import combo_core as cc
np = cc.np


def read_npz(src):
    one = os.path.join(src, 'panel.npz')
    if os.path.exists(one):
        return np.load(one)
    parts = sorted(glob.glob(os.path.join(src, 'panel.npz.[0-9][0-9]')))
    if not parts:
        sys.exit(f'no panel.npz and no panel.npz.NN parts in {src}')
    buf = io.BytesIO()
    for p in parts:
        with open(p, 'rb') as f:
            buf.write(f.read())
    buf.seek(0); print('joined', len(parts), 'parts,', round(buf.getbuffer().nbytes / 1e6, 1), 'MB', flush=True)
    return np.load(buf)


def main():
    src = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, 'seed', 'panel')
    c = cc.connect(); t0 = time.time()
    if cc.q(c, 'select count(*) from daily')[0][0]:
        print('daily is not empty, nothing loaded:', cc.q(c, 'select count(*),min(date),max(date) from daily')[0]); return
    m = json.load(open(os.path.join(src, 'meta.json'), encoding='utf-8')); z = read_npz(src); dates, codes = m['dates'], m['codes']
    di, ci = z['di'], z['ci']; cols = [z[x] for x in ('close', 'pre_close', 'amount', 'adj_close', 'adj_open')]; n = len(di)
    srcs = z['src'] if 'src' in z.files else None; local_last = m.get('local_last', '')
    print('rows', n, dates[0], '..', dates[-1], flush=True)
    lite = getattr(c, 'backend', '') == 'sqlite'
    with c.cursor() as k:
        if not lite:
            k.execute('set unique_checks=0')
        for a in range(0, n, 200000):
            b = min(a + 200000, n); d_, c_ = di[a:b].tolist(), ci[a:b].tolist()
            v = [[None if x != x else x for x in col[a:b].tolist()] for col in cols]            # NaN -> NULL
            sv = [chr(x) for x in srcs[a:b].tolist()] if srcs is not None else [('r' if dates[j] <= local_last else 't') for j in d_]
            k.executemany('insert into daily values(%s,%s,%s,%s,%s,%s,%s,%s)', [(dates[d_[j]], codes[c_[j]], v[0][j], v[1][j], v[2][j], v[3][j], v[4][j], sv[j]) for j in range(b - a)])
            c.commit()
            if a % 2000000 == 0:
                print(' ', a, 'rows', round(time.time() - t0), 's', flush=True)
        if not lite:
            k.execute('set unique_checks=1')
    cc.many(c, 'insert ignore into st_flag values(%s,%s)', [(dates[a], codes[b]) for a, b in zip(m['st_di'], m['st_ci'])], 20000)
    ld = np.full(len(codes), -1); la = np.full(len(codes), np.nan); ld[ci] = di; la[ci] = cols[3]      # rows are in date order: the last write per code is its latest row
    uni = set(m['universe']); names = m['names']
    rows = [(codes[j], names[j], int('ST' in names[j] or '退' in names[j]), int(codes[j] in uni), dates[ld[j]] if ld[j] >= 0 else None,
             None if ld[j] < 0 or la[j] != la[j] else float(la[j])) for j in range(len(codes))]
    cc.many(c, 'replace into stock values(%s,%s,%s,%s,%s,%s,now())', rows)
    mp = os.path.join(src, 'models.json')
    if os.path.exists(mp):
        for M in json.load(open(mp, encoding='utf-8')):
            cc.put_model(c, M, M['half'])
    else:                                                                                       # the first export had one model without its half
        M = json.load(open(os.path.join(src, 'model.json'), encoding='utf-8')); M['half'] = cc.half_of(M['refit']); M.setdefault('solver', 'sklearn lbfgs (fitted in the research tree)'); cc.put_model(c, M, M['half'])
    print('daily', cc.q(c, 'select count(*),min(date),max(date) from daily')[0], '| st', cc.q(c, 'select count(*) from st_flag')[0][0], '| stock', cc.q(c, 'select count(*),sum(active),sum(st) from stock')[0],
          '| model', cc.q(c, 'select half,refit,train_rows from model'), '|', round(time.time() - t0), 's')


if __name__ == '__main__':
    main()
